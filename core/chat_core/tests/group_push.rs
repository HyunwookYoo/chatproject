#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! A new text of a group shows on a member's phone that has no session, once, with who wrote it, and
//! nothing else of the group does (M9 design 9.4).
include!("support/group_people.rs");
include!("support/push_proxy.rs");
include!("support/queue_server.rs");
use chat_core::NotifyItem;
use chat_core::account::ServiceSettings;
use chat_core::push::ios_state::{PUSH_DIR, decode_state, state_file_name};
use chat_core::push::{PushItemKind, PushOutcome, ReceivedPush, Tag};
use chat_core::storage_fixture::{nse_preview, pushed_form};
use std::path::Path;

const WAIT: Duration = Duration::from_secs(25);

/// One item the proxy was asked to push.
#[derive(Clone)]
struct Pushed {
    /// The device, as its token names it.
    to: usize,
    tag: Tag,
    kind: PushItemKind,
}
impl Pushed {
    fn ciphertext(&self) -> Vec<u8> {
        match &self.kind {
            PushItemKind::Cipher { e } => BASE64URL_NOPAD.decode(e.as_bytes()).unwrap(),
            _ => panic!("no ciphertext"),
        }
    }
}
fn pushed(proxy: &FakePushProxy) -> Vec<Pushed> {
    let items = proxy.push_requests().into_iter().flat_map(|r| r.items);
    let pushed = items.map(|item| {
        let handle = BASE64URL_NOPAD.decode(item.handle.as_bytes()).unwrap();
        let plain = proxy.open(&handle);
        Pushed {
            to: plain.token.parse().unwrap(),
            tag: plain.tag,
            kind: item.kind,
        }
    });
    pushed.collect()
}
/// To which devices something was pushed, one for each item.
fn to(proxy: &FakePushProxy) -> Vec<usize> {
    let mut to: Vec<_> = pushed(proxy).iter().map(|pushed| pushed.to).collect();
    to.sort();
    to
}

impl GroupNet {
    /// These devices are phones that take pushes. The token is the number.
    async fn phones(&self, cores: &[usize]) {
        for n in cores {
            android(self.core(*n), &n.to_string()).await;
        }
    }
    /// This one is an iPhone with the extension's folder.
    async fn iphone(&self, n: usize, dir: &Path) {
        let account = &self.core(n).account;
        account
            .push_configure(PushConfig {
                proxy_url: Some(PROXY_URL.into()),
                platform: Some(Platform::Apns),
                snapshot_dir: Some(dir.into()),
            })
            .unwrap();
        let token = account.push_set_token(Platform::Apns, n.to_string());
        token.await.unwrap();
    }
    /// These devices push, and take none themselves.
    fn desktops(&self, cores: &[usize]) {
        for n in cores {
            self.core(*n).account.push_configure(config(None)).unwrap();
        }
    }
    /// The handle on the card that `n` has of `whom`.
    async fn card_push(&self, n: usize, group: GroupId, whom: usize) -> Option<Vec<u8>> {
        let look = self.store(n).group_queues(group).await.unwrap();
        let mut cards = look.cards.into_iter();
        cards.find(|card| card.device == self.id(whom))?.push
    }
    /// Until all of `cores` have the handles that these phones have now.
    async fn know_phones(&self, group: GroupId, cores: &[usize], phones: &[usize]) {
        self.pass_until(async || {
            for whom in phones {
                let Some(handle) = own_tag_handle(self.core(*whom), group).await else {
                    return false;
                };
                for n in cores {
                    if self.card_push(*n, group, *whom).await.as_ref() != Some(&handle) {
                        return false;
                    }
                }
            }
            true
        })
        .await;
        self.settle_after(200).await;
    }
    /// A group of all cores, which are linked. These of them are phones, and the others know that.
    async fn with_phones(&self, phones: &[usize]) -> (GroupId, Arc<FakePushProxy>) {
        let proxy = proxy(&self.backend);
        let all = Vec::from_iter(0..self.cores.len());
        let group = self.found(&all).await;
        for n in &all {
            if !phones.contains(n) {
                self.desktops(&[*n]);
            }
        }
        self.phones(phones).await;
        self.link_all().await;
        self.know_phones(group, &all, phones).await;
        (group, proxy)
    }
    /// The phone's app ends. The others know it as a phone that has no session.
    async fn asleep(&mut self, n: usize) {
        self.stop(n).await;
        self.settle().await;
    }
    /// The app of a sleeping phone starts for a push, and nobody can be reached.
    async fn awake(&mut self, n: usize) {
        self.open(n).await;
        self.core(n)
            .account
            .push_configure(config(Some(Platform::Fcm)))
            .unwrap();
    }
    async fn text(&self, n: usize, group: GroupId, id: u8, body: &str) -> MessageKey {
        let groups = self.core(n).account.groups();
        let view = groups.send_text(group, MessageId([id; 16]), body.into());
        view.await.unwrap().key
    }
    async fn set(&self, n: usize, change: impl FnOnce(&mut ServiceSettings)) {
        let account = &self.core(n).account;
        let mut settings = account.queue_state().await.unwrap().services;
        change(&mut settings);
        account.set_service_settings(settings).await.unwrap();
    }
    async fn read(&self, n: usize, group: GroupId, lamport: u64) {
        let groups = self.core(n).account.groups();
        groups.mark_read(group, lamport).await.unwrap();
    }
    async fn receive(&self, n: usize, pushed: &Pushed) -> PushOutcome {
        let tag = pushed.tag;
        let push = match &pushed.kind {
            PushItemKind::Wake => ReceivedPush::Wake { tag },
            _ => ReceivedPush::Cipher {
                tag,
                ciphertext: pushed.ciphertext(),
            },
        };
        self.core(n)
            .account
            .push_received(push, WAIT)
            .await
            .unwrap()
    }
    /// What `n` was notified of in the conversation, oldest first.
    fn notices(&self, n: usize, group: GroupId) -> Vec<NotifyItem> {
        let events = self.core(n).events.0.lock().unwrap();
        let items = events.iter().filter_map(|event| match event {
            CoreEvent::Notify { items } => Some(items.clone()),
            _ => None,
        });
        let items = items.flatten().filter(|item| item.conversation == group);
        items.collect()
    }
    /// How many new texts it was notified of.
    fn alerts(&self, n: usize, group: GroupId) -> u32 {
        let notices = self.notices(n, group);
        notices.iter().map(|item| item.new_messages).sum()
    }
    /// The tag that `n` has for the group now, whether it has a handle or not.
    async fn tag(&self, n: usize, group: GroupId) -> Option<Tag> {
        let tags = push_state(self.core(n)).await.tags;
        Some(tags.iter().find(|tag| tag.conversation == group)?.tag)
    }
}
/// The state files in the extension's folder.
fn state_files(dir: &Path) -> Vec<String> {
    let Ok(files) = std::fs::read_dir(dir.join(PUSH_DIR)) else {
        return Vec::new();
    };
    let names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
    let mut names: Vec<_> = names.collect();
    names.sort();
    names
}
/// The title, and the text that the extension shows of a pushed ciphertext, if it can.
fn extension(dir: &Path, tag: &Tag, ciphertext: &[u8]) -> (String, Option<String>) {
    let file = std::fs::read(dir.join(PUSH_DIR).join(state_file_name(tag))).unwrap();
    let title = decode_state(&file).unwrap().alias.to_owned();
    (title, nse_preview(&file, ciphertext))
}

// Sending

#[tokio::test]
async fn an_unreached_member_gets_one_push() {
    // Core 1 is a second device of the writer, 2 has a session, and 3 and 4 are one person's.
    let mut net = GroupNet::new(&[&[0, 1], &[2], &[3, 4]]).await;
    let (group, proxy) = net.with_phones(&[1, 2, 3, 4]).await;
    for n in [1, 3, 4] {
        net.asleep(n).await;
    }
    net.text(0, group, 1, "9 am?").await;
    net.pass_until(async || pushed(&proxy).len() == 2).await;
    assert_eq!(to(&proxy), [3, 4]);
    let mut requests = proxy.push_requests().into_iter();
    assert_eq!(
        requests.next().unwrap().items.len(),
        2,
        "one request for both"
    );
    // Nobody pushes for somebody else, and nothing is tried again.
    net.go_on(60).await;
    assert_eq!(net.texts(2, group).await, ["9 am?"]);
    assert_eq!(to(&proxy), [3, 4]);
    net.text(2, group, 1, "yes").await;
    net.pass_until(async || pushed(&proxy).len() == 5).await;
    net.go_on(10).await;
    assert_eq!(to(&proxy), [1, 3, 3, 4, 4]);
}

#[tokio::test]
async fn only_texts_are_pushed() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (group, proxy) = net.with_phones(&[1, 2]).await;
    let key = net.text(1, group, 1, "hi").await;
    net.pass_until(async || net.texts(0, group).await == ["hi"])
        .await;
    net.settle().await;
    net.asleep(2).await;
    net.set(0, |on| on.share_read = true).await;
    let lamport = message(net.core(0), key).await.unwrap().lamport;
    net.read(0, group, lamport).await;
    let look = async || net.store(0).group_look(group).await.unwrap();
    net.pass_until(async || look().await.own_reads == 1).await;
    let groups = net.core(0).account.groups();
    groups.rename(group, "skiing".into()).await.unwrap();
    net.store(0).group_commit(group, true, WALL).await.unwrap();
    let relay = net
        .store(0)
        .group_card(group, u64::MAX / 2, "https://r.test./")
        .await
        .unwrap();
    net.change(0, group, &relay).await;
    net.reread(group, &[0]).await;
    net.go_on(60).await;
    assert!(pushed(&proxy).is_empty());
}

#[tokio::test]
async fn push_off_sends_nothing() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (group, proxy) = net.with_phones(&[1, 2]).await;
    let asked = proxy.handle_requests().len();
    // One switch is for what this device sends, the other for what it takes too.
    net.set(0, |on| on.push_send = false).await;
    net.core(1).account.push_set_enabled(false).await.unwrap();
    // The others learn that there is nothing to push to.
    net.pass_until(async || net.card_push(0, group, 1).await.is_none())
        .await;
    net.asleep(2).await;
    net.text(0, group, 1, "a").await;
    net.text(1, group, 2, "b").await;
    net.go_on(30).await;
    assert_eq!(net.texts(1, group).await.len(), 2);
    assert!(pushed(&proxy).is_empty());
    net.core(1)
        .account
        .push_renew_due(WALL + 30 * DAY)
        .await
        .unwrap();
    assert_eq!(proxy.handle_requests().len(), asked);
}

#[tokio::test]
async fn a_phone_that_stopped_answering_gets_a_push() {
    // Its session goes, or it stands and nothing comes back.
    for goes in [true, false] {
        let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
        let (group, proxy) = net.with_phones(&[1, 2]).await;
        if goes {
            // The first text is asked for and the second waits behind it.
            net.core(0)
                .account
                .group_test_slow(Duration::from_secs(3))
                .await
                .unwrap();
            net.text(0, group, 1, "a").await;
            net.text(0, group, 2, "b").await;
            net.until(async || net.store(0).group_look(group).await.unwrap().own_texts == 2)
                .await;
            net.stop(1).await;
        } else {
            let pause = net.store(1).pause().await;
            pause.wait_entered().await;
            net.text(0, group, 1, "a").await;
            let push = net.until(async || !pushed(&proxy).is_empty());
            let push = tokio::time::timeout(Duration::from_secs(30), push).await;
            pause.release();
            assert!(push.is_ok(), "no push");
        }
        let texts = if goes { 2 } else { 1 };
        net.until(async || pushed(&proxy).len() == texts).await;
        net.go_on(60).await;
        assert_eq!(to(&proxy), vec![1; texts], "{goes}");
        assert_eq!(net.texts(2, group).await.len(), texts);
    }
}

/// Whoever writes on a branch that loses seals the text again. The phone has shown it.
#[tokio::test]
async fn a_text_that_is_sealed_again_is_pushed_once() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (group, proxy) = net.with_phones(&[2]).await;
    net.asleep(2).await;
    // 0 and 1 do not reach each other any more.
    net.asleep(0).await;
    net.open(0).await;
    net.desktops(&[0]);
    let commit = async |n: usize| {
        let store = net.store(n);
        store
            .group_make(group, None, &[], &[], &[], WALL)
            .await
            .unwrap();
        net.reread(group, &[n]).await;
    };
    commit(1).await;
    net.text(1, group, 1, "again").await;
    net.pass_until(async || pushed(&proxy).len() == 1).await;
    for _ in 0..3 {
        commit(0).await;
    }
    net.link(0, 1).await;
    let sealed = async || net.store(1).group_look(group).await.unwrap().own_texts;
    net.pass_until(async || sealed().await == 2).await;
    net.go_on(30).await;
    assert_eq!(net.texts(0, group).await, ["again"]);
    assert_eq!(to(&proxy), [2]);
}

#[tokio::test]
async fn whoever_is_out_gets_no_push() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (group, proxy) = net.with_phones(&[1, 2]).await;
    net.asleep(1).await;
    net.asleep(2).await;
    net.core(0)
        .account
        .groups()
        .remove(group, net.id(1).peer)
        .await
        .unwrap();
    net.text(0, group, 1, "a").await;
    net.pass_until(async || !pushed(&proxy).is_empty()).await;
    net.go_on(30).await;
    assert_eq!(to(&proxy), [2]);
}

#[tokio::test]
async fn a_handle_of_somebody_else_or_of_nobody_is_pushed_to_once() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
    let (group, proxy) = net.with_phones(&[1]).await;
    let handle = net.card_push(0, group, 1).await.unwrap();
    // One member has the phone's handle on its card, and one has bytes that no proxy gave.
    net.asleep(1).await;
    for (n, push) in [(2, &handle[..]), (3, b"no handle")] {
        let card = net
            .store(n)
            .group_push_card(group, u64::MAX / 2, push)
            .await
            .unwrap();
        net.asleep(n).await;
        net.store(0)
            .group_take(group, net.id(n), &card, WALL)
            .await
            .unwrap();
        assert_eq!(net.card_push(0, group, n).await.as_deref(), Some(push));
    }
    let items = || {
        let requests = proxy.push_requests().into_iter();
        requests.map(|r| r.items.len()).collect::<Vec<_>>()
    };
    net.text(0, group, 1, "a").await;
    net.pass_until(async || !items().is_empty()).await;
    net.go_on(10).await;
    assert_eq!(items(), [2]);
    // The proxy said that nobody has the second one.
    net.text(0, group, 2, "b").await;
    net.pass_until(async || items().len() == 2).await;
    net.go_on(10).await;
    assert_eq!(items(), [2, 1]);
}

// The iOS extension

#[tokio::test]
async fn the_extension_shows_group_and_sender() {
    let dir = tempfile::tempdir().unwrap();
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let proxy = proxy(&net.backend);
    net.desktops(&[0, 2]);
    net.iphone(1, dir.path()).await;
    let group = net
        .store(0)
        .group_create("주말 등산", "민수", WALL)
        .await
        .unwrap();
    net.admit(group, 0, &[1, 2]).await;
    net.reread(group, &[0, 1, 2]).await;
    net.link_all().await;
    net.know_phones(group, &[0, 2], &[1]).await;
    // This person now has the third one as a contact.
    net.meet(1, 2).await;
    net.settle().await;
    net.asleep(1).await;
    net.text(0, group, 1, "9시에 봐요").await;
    net.pass_until(async || pushed(&proxy).len() == 1).await;
    net.text(2, group, 2, "ok").await;
    net.pass_until(async || pushed(&proxy).len() == 2).await;
    let shows = |n: usize| {
        let pushed = &pushed(&proxy)[n];
        extension(dir.path(), &pushed.tag, &pushed.ciphertext())
    };
    let shown = |text: &str| ("주말 등산".to_owned(), Some(text.to_owned()));
    assert_eq!(shows(0), shown("민수: 9시에 봐요"));
    // The name that this person gave to the contact, not the one in the group.
    assert_eq!(shows(1), shown("remote: ok"));
}

#[tokio::test]
async fn a_branch_the_file_does_not_know_shows_the_group_name_only() {
    let dir = tempfile::tempdir().unwrap();
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let proxy = proxy(&net.backend);
    let group = net.found(&[0, 1]).await;
    net.desktops(&[0]);
    net.iphone(1, dir.path()).await;
    net.link_all().await;
    net.know_phones(group, &[0], &[1]).await;
    net.asleep(1).await;
    net.store(0)
        .group_make(group, None, &[], &[], &[], WALL)
        .await
        .unwrap();
    net.reread(group, &[0]).await;
    net.text(0, group, 1, "hi").await;
    net.pass_until(async || pushed(&proxy).len() == 1).await;
    let pushed = &pushed(&proxy)[0];
    let shown = extension(dir.path(), &pushed.tag, &pushed.ciphertext());
    assert_eq!(shown, ("hiking".into(), None));
}

/// The file of a large group is some 300 KB.
/// Each one is a file for iOS, and a founder can bring about a new one every ten minutes.
#[tokio::test]
async fn a_group_has_no_more_than_two_old_tags() {
    let dir = tempfile::tempdir().unwrap();
    let net = GroupNet::new(&[&[0], &[1], &[2], &[3], &[4]]).await;
    let _proxy = proxy(&net.backend);
    let group = net.found(&[0, 1, 2, 3, 4]).await;
    net.desktops(&[0]);
    net.iphone(1, dir.path()).await;
    net.link_all().await;
    net.know_phones(group, &[0], &[1]).await;
    let mut tags = vec![net.tag(1, group).await.unwrap()];
    for gone in [2, 3, 4] {
        let person = net.id(gone).peer;
        net.core(0)
            .account
            .groups()
            .remove(group, person)
            .await
            .unwrap();
        net.pass_until(async || net.tag(1, group).await != tags.last().copied())
            .await;
        net.know_phones(group, &[0], &[1]).await;
        tags.push(net.tag(1, group).await.unwrap());
        net.advance(600_000);
    }
    let mut files: Vec<_> = tags[1..].iter().map(state_file_name).collect();
    files.sort();
    assert_eq!(state_files(dir.path()), files);
}

/// The phone still has the keys from before the removal, and a push may still name the old tag.
#[tokio::test]
async fn a_text_of_whoever_was_removed_shows_the_group_name_only() {
    let dir = tempfile::tempdir().unwrap();
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let _proxy = proxy(&net.backend);
    let group = net.found(&[0, 1, 2]).await;
    net.desktops(&[0, 2]);
    net.iphone(1, dir.path()).await;
    net.link_all().await;
    net.know_phones(group, &[0, 2], &[1]).await;
    let tag = net.tag(1, group).await.unwrap();
    net.asleep(2).await;
    net.open(2).await;
    let out = net.store(2);
    let sealed = out.group_seal(group, "let me in").await.unwrap();
    let sealed = out.group_bodies(group, net.id(1), &[sealed]).await.unwrap();
    let ciphertext = pushed_form(group, &sealed[0]);
    let shown = extension(dir.path(), &tag, &ciphertext);
    assert_eq!(shown, ("hiking".into(), Some("person 2: let me in".into())));

    let person = net.id(2).peer;
    net.core(0)
        .account
        .groups()
        .remove(group, person)
        .await
        .unwrap();
    net.pass_until(async || net.members(1, group).await.len() == 2)
        .await;
    net.settle().await;
    let shown = extension(dir.path(), &tag, &ciphertext);
    assert_eq!(shown, ("hiking".into(), None));
    let push = ReceivedPush::Cipher { tag, ciphertext };
    let outcome = net.core(1).account.push_received(push, WAIT).await.unwrap();
    assert_eq!(outcome, PushOutcome::Notified);
    let last = net.notices(1, group).pop().unwrap();
    assert_eq!((last.title.as_str(), last.preview), ("hiking", None));
    assert_eq!(net.texts(1, group).await, [""; 0]);
}

#[tokio::test]
async fn many_texts_at_once_do_not_write_the_file_each_time() {
    let dir = tempfile::tempdir().unwrap();
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let proxy = proxy(&net.backend);
    let group = net.found(&[0, 1]).await;
    net.desktops(&[0]);
    net.iphone(1, dir.path()).await;
    net.link_all().await;
    net.know_phones(group, &[0], &[1]).await;
    net.asleep(1).await;
    for n in 0..64 {
        net.text(0, group, n, "a").await;
    }
    net.pass_until(async || pushed(&proxy).len() == 64).await;
    net.open(1).await;
    net.iphone(1, dir.path()).await;
    net.settle().await;
    let before = net.store(1).push_files();
    net.link(0, 1).await;
    net.pass_until(async || net.texts(1, group).await.len() == 64)
        .await;
    net.settle().await;
    let written = net.store(1).push_files() - before;
    assert!((1..=16).contains(&written), "{written}");
    // The last one counts.
    net.asleep(1).await;
    net.text(0, group, 64, "9 am?").await;
    net.pass_until(async || pushed(&proxy).len() == 65).await;
    let last = &pushed(&proxy)[64];
    let shown = extension(dir.path(), &last.tag, &last.ciphertext());
    assert_eq!(shown, ("hiking".into(), Some("founder: 9 am?".into())));
}

#[tokio::test]
async fn leaving_removes_the_state_file() {
    let dir = tempfile::tempdir().unwrap();
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let proxy = proxy(&net.backend);
    let (group, other) = (net.found(&[0, 1, 2]).await, net.found(&[0, 1]).await);
    net.desktops(&[0, 2]);
    net.iphone(1, dir.path()).await;
    net.link_all().await;
    net.know_phones(group, &[0, 2], &[1]).await;
    net.know_phones(other, &[0], &[1]).await;
    let file = async |group| state_file_name(&net.tag(1, group).await.unwrap());
    let (one, two) = (file(group).await, file(other).await);
    assert_eq!(state_files(dir.path()).len(), 2);
    assert!(state_files(dir.path()).contains(&one));
    // While the others do not know it yet, nothing is shown either.
    net.never_commit(0, true).await;
    net.never_commit(2, true).await;
    net.core(1).account.groups().leave(group).await.unwrap();
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Leaving));
    assert_eq!(state_files(dir.path()), [two]);
    net.never_commit(0, false).await;
    net.never_commit(2, false).await;
    net.pass_until(async || net.phase(1, group).await == Some(GroupPhase::Left))
        .await;
    net.settle_after(500).await;
    assert_eq!(net.tag(1, group).await, None);
    net.core(1).account.push_set_enabled(false).await.unwrap();
    assert!(state_files(dir.path()).is_empty());
    let _ = proxy;
}
#[tokio::test]
async fn a_removed_device_loses_its_state_files() {
    let dir = tempfile::tempdir().unwrap();
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    let _proxy = proxy(&net.backend);
    net.link(1, 2).await;
    let group = net.found(&[0, 1, 2]).await;
    net.desktops(&[0, 1]);
    net.iphone(2, dir.path()).await;
    net.link_all().await;
    net.know_phones(group, &[0, 1], &[2]).await;
    assert_ne!(state_files(dir.path()), Vec::<String>::new());
    let gone = net.id(2).installation;
    net.core(1).account.revoke_device(gone).await.unwrap();
    // Nobody tells it, but it looks for its account's record from time to time.
    let me = net.id(1).peer;
    net.core(1).account.refresh_record(me).await.unwrap();
    assert!(net.core(2).account.refresh_record(me).await.is_err());
    net.pass_until(async || state_files(dir.path()).is_empty())
        .await;
    net.go_on(20).await;
    assert_eq!(state_files(dir.path()), Vec::<String>::new());
}

// Receiving

#[tokio::test]
async fn push_queue_and_sync_alert_once() {
    // Which way the text comes first, second and third.
    for (id, ways) in (1..).zip([
        ["push", "queue", "sync"],
        ["queue", "push", "sync"],
        ["sync", "push", "queue"],
    ]) {
        let mut net = GroupNet::new(&[&[0], &[1]]).await;
        let (group, proxy) = net.with_phones(&[1]).await;
        net.asleep(1).await;
        net.text(0, group, id, "9 am?").await;
        net.pass_until(async || pushed(&proxy).len() == 1).await;
        let pushed = pushed(&proxy).remove(0);
        let hash = net
            .store(0)
            .group_look(group)
            .await
            .unwrap()
            .newest_text
            .unwrap();
        let entry = net
            .store(0)
            .group_bodies(group, net.id(1), &[hash])
            .await
            .unwrap();
        net.awake(1).await;
        for way in ways {
            match way {
                "push" => {
                    let outcome = net.receive(1, &pushed).await;
                    let first = ways[0] == "push";
                    let new = [PushOutcome::Updated, PushOutcome::Notified][usize::from(first)];
                    assert_eq!(outcome, new, "{ways:?}");
                }
                "queue" => {
                    let account = &net.core(1).account;
                    account
                        .group_test_queued(group, net.id(0), entry[0].clone())
                        .await
                        .unwrap();
                }
                _ => net.link(0, 1).await,
            }
            net.go_on(10).await;
            assert_eq!(net.texts(1, group).await, ["9 am?"], "{ways:?} {way}");
            assert_eq!(net.alerts(1, group), 1, "{ways:?} {way}");
        }
        let last = net.notices(1, group).pop().unwrap();
        assert_eq!(
            (last.title.as_str(), last.preview.as_deref()),
            ("hiking", Some("founder: 9 am?"))
        );
        assert_eq!((last.peer, last.unread), (None, 1));
        // Read here already: nothing is shown any more.
        net.read(1, group, u64::MAX).await;
        let before = net.notices(1, group).len();
        assert_eq!(net.receive(1, &pushed).await, PushOutcome::Nothing);
        assert_eq!(net.notices(1, group).len(), before);
    }
}

#[tokio::test]
async fn what_is_no_text_of_a_member_shows_the_group_name_only() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (group, proxy) = net.with_phones(&[1]).await;
    let tag = net.tag(1, group).await.unwrap();
    let (founder, other) = (net.store(0), net.store(2));
    net.asleep(1).await;
    let entry = async |store: &SqlFixture, hash| {
        let bodies = store.group_bodies(group, net.id(1), &[hash]).await.unwrap();
        pushed_form(group, &bodies[0])
    };
    let read = founder.group_seal_read(group, 1).await.unwrap();
    let read = entry(&founder, read).await;
    let unknown = founder.group_seal_unknown(group).await.unwrap();
    let unknown = entry(&founder, unknown).await;
    // Sealed by a member that is out in the next epoch, and by nobody.
    let ahead = other
        .group_make(group, None, &[], &[], &[], WALL)
        .await
        .unwrap();
    let commit = entry(&other, ahead.entries[0]).await;
    let ahead = other.group_seal(group, "from another epoch").await.unwrap();
    let ahead = entry(&other, ahead).await;
    let mut torn = read.clone();
    *torn.last_mut().unwrap() ^= 1;

    net.awake(1).await;
    let look = async || {
        let look = net.store(1).group_look(group).await.unwrap();
        (look.entries, look.messages)
    };
    let before = look().await;
    let mut first = true;
    for bytes in [Vec::new(), vec![0; 40], vec![7; 3_000], commit, torn, ahead] {
        let ciphertext = bytes;
        let outcome = net
            .core(1)
            .account
            .push_received(ReceivedPush::Cipher { tag, ciphertext }, WAIT);
        let shown = if first {
            PushOutcome::Notified
        } else {
            PushOutcome::Updated
        };
        assert_eq!(outcome.await.unwrap(), shown);
        first = false;
        let last = net.notices(1, group).pop().unwrap();
        assert_eq!((last.title.as_str(), last.preview), ("hiking", None));
        // Nothing of it stays.
        assert_eq!(look().await, before);
    }
    assert_eq!(net.alerts(1, group), 1);
    // A member that pushes something else that opens shows nothing.
    let notices = net.notices(1, group).len();
    for ciphertext in [read, unknown] {
        let push = ReceivedPush::Cipher { tag, ciphertext };
        let outcome = net.core(1).account.push_received(push, WAIT).await.unwrap();
        assert_eq!(outcome, PushOutcome::Nothing);
    }
    assert_eq!(net.notices(1, group).len(), notices);
    let push = ReceivedPush::Wake { tag: [9; 16] };
    let outcome = net.core(1).account.push_received(push, WAIT).await.unwrap();
    assert_eq!(outcome, PushOutcome::UnknownTag);
    let _ = proxy;
}

#[tokio::test]
async fn a_long_text_wakes_the_phone() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let (group, proxy) = net.with_phones(&[1]).await;
    net.asleep(1).await;
    let long = "a".repeat(4_000);
    net.text(0, group, 1, &long).await;
    net.pass_until(async || !pushed(&proxy).is_empty()).await;
    let pushed = pushed(&proxy).remove(0);
    assert!(matches!(pushed.kind, PushItemKind::Wake));
    net.awake(1).await;
    link(net.core(0), net.core(1)).await;
    let (account, tag) = (net.core(1).account.clone(), pushed.tag);
    let push = ReceivedPush::Wake { tag };
    let woken = tokio::spawn(async move { account.push_received(push, WAIT).await });
    // The notification that there is something comes first, and the text when it reached somebody.
    net.until(async || !net.notices(1, group).is_empty()).await;
    net.core(1).account.group_test_dials(true).await.unwrap();
    net.pass_until(async || woken.is_finished()).await;
    assert_eq!(woken.await.unwrap().unwrap(), PushOutcome::Notified);
    assert_eq!(net.texts(1, group).await, [long]);
    assert_eq!(net.core(1).account.push_test_fetches(), [(true, true)]);
    let notices = net.notices(1, group);
    assert_eq!(
        (notices[0].title.as_str(), &notices[0].preview),
        ("hiking", &None)
    );
    assert!(
        notices
            .last()
            .unwrap()
            .preview
            .as_ref()
            .unwrap()
            .starts_with("founder: aaa")
    );
    assert_eq!(net.alerts(1, group), 1);
}

#[tokio::test]
async fn an_invite_says_so_and_only_the_first_answer_is_pushed() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let proxy = proxy(&net.backend);
    net.meet(0, 1).await;
    let direct = net.direct(0, 1).await;
    net.phones(&[0, 1]).await;
    net.pass_until(async || {
        let (a, b) = (net.id(0).installation, net.id(1).installation);
        let known = peer_handle(net.core(0), direct, b)
            .await
            .flatten()
            .is_some();
        known
            && peer_handle(net.core(1), direct, a)
                .await
                .flatten()
                .is_some()
    })
    .await;
    net.asleep(1).await;
    let group = net.create(0, &[1]).await;
    net.pass_until(async || pushed(&proxy).len() == 1).await;
    let invite = pushed(&proxy).remove(0);
    net.awake(1).await;
    assert_eq!(net.receive(1, &invite).await, PushOutcome::Notified);
    let notice = net.notices(1, direct).pop().unwrap();
    assert_eq!(notice.preview.as_deref(), Some("그룹 초대: hiking"));
    assert_eq!((notice.peer, notice.unread), (Some(net.id(0).peer), 1));

    // The founder is away. The guest accepts, and then does not want to any more.
    let key = net.invites(1, 0).await[0];
    net.asleep(0).await;
    net.accept(1, key).await;
    net.pass_until(async || pushed(&proxy).len() == 2).await;
    net.core(1).account.groups().leave(group).await.unwrap();
    net.go_on(60).await;
    assert_eq!(to(&proxy), [0, 1]);
    let answer = pushed(&proxy).remove(1);
    net.awake(0).await;
    assert_eq!(net.receive(0, &answer).await, PushOutcome::Nothing);
    assert_eq!(net.notices(0, direct), []);
}

#[tokio::test]
async fn reading_a_group_clears_it_on_my_other_phone() {
    // The same as in 1:1: a device that does not share what is read tells nobody.
    for shares in [true, false] {
        let mut net = GroupNet::new(&[&[0, 1], &[2]]).await;
        let (group, proxy) = net.with_phones(&[1]).await;
        net.pass_until(async || push_state(net.core(1)).await.own_handle.is_some())
            .await;
        net.go_on(5).await;
        net.set(0, |on| on.share_read = shares).await;
        net.asleep(1).await;
        net.text(2, group, 1, "hi").await;
        net.pass_until(async || !pushed(&proxy).is_empty()).await;
        let text = pushed(&proxy).remove(0);
        net.pass_until(async || net.texts(0, group).await == ["hi"])
            .await;
        net.awake(1).await;
        assert_eq!(net.receive(1, &text).await, PushOutcome::Notified);
        net.read(0, group, u64::MAX).await;
        net.go_on(10).await;
        let clears = pushed(&proxy).split_off(1);
        assert_eq!(clears.len(), usize::from(shares));
        net.link(0, 1).await;
        for clear in clears {
            assert!(matches!(clear.kind, PushItemKind::Read));
            let (account, tag) = (net.core(1).account.clone(), clear.tag);
            let push = ReceivedPush::ReadClear { tag };
            let woken = tokio::spawn(async move { account.push_received(push, WAIT).await });
            net.pass_until(async || woken.is_finished()).await;
            assert_eq!(woken.await.unwrap().unwrap(), PushOutcome::Updated);
            let last = net.notices(1, group).pop().unwrap();
            assert_eq!((last.unread, last.new_messages), (0, 0));
        }
    }
}

// Whom the tag belongs to

#[tokio::test]
async fn a_smaller_group_changes_handle_and_tag() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (group, proxy) = net.with_phones(&[1]).await;
    let serial = async || {
        let look = net.store(0).group_queues(group).await.unwrap();
        look.cards
            .into_iter()
            .find(|c| c.device == net.id(1))
            .unwrap()
            .serial
    };
    let (tag, known, before) = (
        net.tag(1, group).await.unwrap(),
        net.card_push(0, group, 1).await.unwrap(),
        serial().await,
    );
    net.core(0)
        .account
        .groups()
        .remove(group, net.id(2).peer)
        .await
        .unwrap();
    net.pass_until(async || net.tag(1, group).await != Some(tag))
        .await;
    net.know_phones(group, &[0], &[1]).await;
    assert_ne!(net.card_push(0, group, 1).await.unwrap(), known);
    assert!(serial().await > before);
    // Whoever has only the old card still reaches the phone for a week.
    let old = push_state(net.core(1)).await.old_tags;
    assert_eq!(old.len(), 1);
    assert_eq!((old[0].0, old[0].1), (group, tag));
    let until = old[0].2;
    assert!(until >= WALL + 7 * DAY && until < WALL + 8 * DAY);
    let wake = || {
        net.core(1)
            .account
            .push_received(ReceivedPush::Wake { tag }, Duration::ZERO)
    };
    assert_eq!(wake().await.unwrap(), PushOutcome::Notified);
    assert_eq!(net.notices(1, group).pop().unwrap().title, "hiking");
    net.core(1).account.push_renew_due(until).await.unwrap();
    assert_eq!(wake().await.unwrap(), PushOutcome::UnknownTag);
    let _ = proxy;
}
