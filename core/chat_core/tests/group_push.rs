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
        // No device waits any more for others to be linked after its start.
        self.go_on(6).await;
        (group, proxy)
    }
    /// No more than this many seconds go by.
    async fn just(&self, seconds: usize) {
        for _ in 0..seconds {
            tokio::time::sleep(Duration::from_millis(100)).await;
            self.advance(1_000);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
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
    // What was written before is not pushed when it is on again.
    net.set(0, |on| on.push_send = true).await;
    net.go_on(30).await;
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
            // The next text does not wait until this device asks that phone again, and gets no answer.
            net.text(0, group, 2, "b").await;
            let next = net.until(async || pushed(&proxy).len() == 2);
            let next = tokio::time::timeout(Duration::from_secs(4), next).await;
            pause.release();
            assert!(push.is_ok() && next.is_ok(), "{push:?} {next:?}");
        }
        net.until(async || pushed(&proxy).len() == 2).await;
        net.go_on(60).await;
        assert_eq!(to(&proxy), [1, 1], "{goes}");
        assert_eq!(net.texts(2, group).await.len(), 2);
    }
}

/// The writer's app is suspended or killed before it learns that the phone does not answer.
#[tokio::test]
async fn a_text_that_nobody_answered_for_is_pushed_after_the_app_is_back() {
    for killed in [false, true] {
        let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
        let (group, proxy) = net.with_phones(&[1]).await;
        let slow = Duration::from_secs(3);
        net.core(0).account.group_test_slow(slow).await.unwrap();
        net.text(0, group, 1, "a").await;
        net.until(async || net.store(0).group_look(group).await.unwrap().own_texts == 1)
            .await;
        if killed {
            net.stop(0).await;
            net.stop(1).await;
            net.open(0).await;
            net.desktops(&[0]);
        } else {
            net.core(0).account.request_suspend();
            let phone = &mut net.cores[1];
            phone.dir = Some(stop(phone.on.take().unwrap()));
            net.core(0).account.request_resume();
        }
        net.go_on(60).await;
        assert_eq!(to(&proxy), [1], "killed: {killed}");
        net.go_on(10).await;
        assert_eq!(to(&proxy), [1], "killed: {killed}");
    }
}

/// The write for the pushes does not keep the text from whoever is on.
#[tokio::test]
async fn a_text_goes_to_whoever_is_on_before_pushes_are_decided() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (group, proxy) = net.with_phones(&[2]).await;
    net.asleep(2).await;
    let before = net.trace(0).await.sent.len();
    net.text(0, group, 1, "a").await;
    net.pass_until(async || !pushed(&proxy).is_empty()).await;
    let trace = net.trace(0).await;
    assert!(*trace.pushes.last().unwrap() > before, "{:?}", trace.pushes);
}

/// The phone is there again when the writer's app is.
#[tokio::test]
async fn a_text_that_a_session_brings_after_the_app_is_back_is_not_pushed() {
    for killed in [true, false] {
        let mut net = GroupNet::new(&[&[0], &[1]]).await;
        let (group, proxy) = net.with_phones(&[1]).await;
        let slow = Duration::from_secs(5);
        net.core(0).account.group_test_slow(slow).await.unwrap();
        net.text(0, group, 1, "a").await;
        net.until(async || net.store(0).group_look(group).await.unwrap().own_texts == 1)
            .await;
        if killed {
            net.stop(0).await;
            net.open(0).await;
            net.desktops(&[0]);
        } else {
            let account = net.core(0).account.clone();
            account.request_suspend();
            net.until(async || account.lifecycle_status() != 1).await;
            account.request_resume();
            net.until(async || account.lifecycle_status() != 1).await;
            online(net.core(0)).await;
            let gone = net.id(0).installation;
            net.core(1).account.mls_test_close_session(gone).await.unwrap();
            net.core(0).account.group_test_slow(Duration::ZERO).await.unwrap();
        }
        net.link(0, 1).await;
        net.until(async || {
            net.advance(20);
            net.texts(1, group).await == ["a"]
        })
        .await;
        net.go_on(60).await;
        assert_eq!(to(&proxy), [0usize; 0], "killed: {killed}");
    }
}

/// The writer has its app open for 4 s at a time, which is shorter than devices get to be linked.
#[tokio::test]
async fn a_text_of_an_app_that_is_open_for_seconds_is_pushed() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (group, proxy) = net.with_phones(&[2]).await;
    net.asleep(2).await;
    net.asleep(0).await;
    for n in 0..4 {
        net.open(0).await;
        net.desktops(&[0]);
        net.link(0, 1).await;
        if n == 0 {
            net.text(0, group, 1, "short").await;
        }
        net.just(4).await;
        net.stop(0).await;
        assert_eq!(to(&proxy), [2], "open {n}");
    }
}

/// The app ended before it was clear whether the session brings the text, and the phone is off now.
#[tokio::test]
async fn only_a_text_of_the_last_minute_waits_for_the_sessions_after_a_start() {
    // In the last case the clock was set back, and the text is from later than now.
    for (ago, back, waits) in [(30_000, false, true), (61_000, false, false), (0, true, true)] {
        let mut net = GroupNet::new(&[&[0], &[1]]).await;
        let (group, proxy) = net.with_phones(&[1]).await;
        let slow = Duration::from_secs(5);
        net.core(0).account.group_test_slow(slow).await.unwrap();
        net.text(0, group, 1, "a").await;
        net.until(async || net.store(0).group_look(group).await.unwrap().own_texts == 1)
            .await;
        net.stop(0).await;
        net.stop(1).await;
        net.advance(ago);
        if back {
            net.start(0).await;
        } else {
            net.open(0).await;
        }
        net.desktops(&[0]);
        net.just(3).await;
        let at_once = if waits { vec![] } else { vec![1] };
        assert_eq!(to(&proxy), at_once, "{ago} ms ago, back: {back}");
        net.go_on(6).await;
        assert_eq!(to(&proxy), [1], "{ago} ms ago, back: {back}");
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

/// 1 was off while 3 came in, and has pushed its text to 2 before it hears of that. The text goes out
/// again when 1 is where the others are, also in a state that only a Welcome brings it to. Now the phone
/// of 3 shows it too, and that of 2 does not show it twice.
#[tokio::test]
async fn a_text_that_is_sealed_again_is_pushed_to_whoever_came_in_between() {
    for (apart, name) in [((0, 0), "behind"), ((1, 3), "switch"), ((7, 12), "rejoin")] {
        let mut net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
        let proxy = proxy(&net.backend);
        let group = net.found(&[0, 1, 2]).await;
        net.desktops(&[0, 1]);
        net.phones(&[2]).await;
        for (a, b) in [(0, 1), (0, 2), (1, 2)] {
            net.link(a, b).await;
        }
        net.know_phones(group, &[0, 1], &[2]).await;
        net.go_on(6).await;
        net.asleep(2).await;
        net.cut(0, 1).await;
        let commits = async |n: usize, commits: usize| {
            for _ in 0..commits {
                let store = net.store(n);
                let made = store.group_make(group, None, &[], &[], &[], WALL).await;
                made.unwrap();
            }
            net.reread(group, &[n]).await;
        };
        commits(1, apart.0).await;
        net.text(1, group, 1, "for all").await;
        net.pass_until(async || pushed(&proxy).len() == 1).await;
        assert_eq!(to(&proxy), [2], "{name}");

        net.admit(group, 0, &[3]).await;
        commits(0, apart.1).await;
        net.reread(group, &[3]).await;
        net.link(0, 3).await;
        net.phones(&[3]).await;
        net.know_phones(group, &[0], &[3]).await;
        net.asleep(3).await;
        net.link(0, 1).await;
        let sealed = async || net.store(1).group_look(group).await.unwrap().own_texts;
        net.pass_until(async || sealed().await == 2).await;
        net.go_on(30).await;
        assert_eq!(net.texts(0, group).await, ["for all"], "{name}");
        assert_eq!(to(&proxy), [2, 3], "{name}");
        net.awake(3).await;
        let last = pushed(&proxy).pop().unwrap();
        net.receive(3, &last).await;
        // The Commit that let 1 in again is not here yet.
        if name == "rejoin" {
            net.link(0, 3).await;
            net.go_on(12).await;
        }
        assert_eq!(net.texts(3, group).await, ["for all"], "{name}");
        assert_eq!(net.alerts(3, group), 1, "{name}");
    }
}

/// 3 is in and has no leaf yet when 1 writes. The phone of 2 is off, and shows the text that is pushed at
/// once. It is told nothing of the one that is sealed again for 3. Nobody has the handle of 3 by then, so 3
/// gets no push either: the text is there as soon as its app is on and the others are.
#[tokio::test]
async fn a_text_that_waits_for_a_newcomer_is_pushed_once() {
    for asleep in [false, true] {
        let mut net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
        let proxy = proxy(&net.backend);
        let group = net.found(&[0, 1, 2]).await;
        net.desktops(&[0, 1]);
        net.phones(&[2, 3]).await;
        for (a, b) in [(0, 1), (0, 2), (1, 2)] {
            net.link(a, b).await;
        }
        net.know_phones(group, &[0, 1], &[2]).await;
        net.go_on(6).await;
        net.asleep(2).await;
        for n in [0, 1] {
            net.never_commit(n, true).await;
        }
        net.come(group, 0, &[3]).await;
        net.text(1, group, 1, "welcome").await;
        net.pass_until(async || !pushed(&proxy).is_empty()).await;
        net.go_on(30).await;
        assert_eq!(to(&proxy), [2], "3 is asleep: {asleep}");

        if asleep {
            net.asleep(3).await;
        } else {
            net.link(0, 3).await;
            net.link(1, 3).await;
        }
        let sealed = async || net.store(1).group_look(group).await.unwrap().own_texts;
        assert_eq!(sealed().await, 1);
        net.never_commit(0, false).await;
        net.pass_until(async || sealed().await == 2).await;
        net.go_on(30).await;
        assert_eq!(to(&proxy), [2], "3 is asleep: {asleep}");
        if asleep {
            net.awake(3).await;
            net.link(0, 3).await;
            net.go_on(12).await;
        }
        let texts = net.texts(3, group).await;
        assert_eq!(texts, ["welcome"], "3 is asleep: {asleep}");
        assert_eq!(net.alerts(3, group), 1, "3 is asleep: {asleep}");

        net.awake(2).await;
        net.receive(2, &pushed(&proxy)[0]).await;
        assert_eq!(net.alerts(2, group), 1);
        net.link(0, 2).await;
        net.go_on(12).await;
        assert_eq!(net.texts(2, group).await, ["welcome"]);
        assert_eq!(net.alerts(2, group), 1);
        assert_eq!(to(&proxy), [2], "3 is asleep: {asleep}");
    }
}

/// 0 and 1 each let 2 in, on branches of their own. 0 has pushed its text to 2 when its branch loses. On
/// the other one the leaf of 2 is new to 0, but 2 has shown the text.
#[tokio::test]
async fn a_text_is_pushed_once_to_whoever_came_in_on_both_branches() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let proxy = proxy(&net.backend);
    let group = net.found(&[0, 1]).await;
    net.desktops(&[0, 1]);
    let (guest, first) = (net.person(2), StayId(group.0));
    let accept = guest.accept(group, "person 2", &net.person(0), first, &[]);
    let record = guest.published(&net.records[&net.cores[2].account]);
    let ask = net.store(2).group_ask(group, WALL).await.unwrap();
    for n in [0, 1] {
        let store = net.store(n);
        for entry in [&accept.entry, &record.entry, &ask] {
            let taken = store.group_take(group, net.id(n), entry, WALL).await;
            taken.unwrap();
        }
        let made = store.group_commit(group, false, WALL).await;
        let made = made.unwrap().unwrap();
        if n == 0 {
            carry(group, &store, &net.store(2), WALL).await.unwrap();
            let first = &made.entries[..1];
            store.group_handed(group, first, net.id(2)).await.unwrap();
        }
    }
    for _ in 0..3 {
        let made = net.store(1).group_make(group, None, &[], &[], &[], WALL).await;
        made.unwrap();
    }
    net.reread(group, &[0, 1, 2]).await;
    net.phones(&[2]).await;
    net.settle().await;
    net.link(0, 2).await;
    net.know_phones(group, &[0], &[2]).await;
    net.asleep(2).await;
    net.text(0, group, 1, "once").await;
    net.pass_until(async || pushed(&proxy).len() == 1).await;
    let look = async || net.store(0).group_look(group).await.unwrap();

    net.link(0, 1).await;
    net.pass_until(async || look().await.own_texts == 2).await;
    net.go_on(30).await;
    assert_eq!(net.texts(1, group).await, ["once"]);
    assert_eq!(to(&proxy), [2]);
}

/// The phone never answers, and before that shows the text goes to it sealed anew.
#[tokio::test]
async fn a_text_that_is_sealed_again_before_the_phone_is_given_up_is_pushed_once() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (group, proxy) = net.with_phones(&[2]).await;
    net.asleep(0).await;
    net.open(0).await;
    let make = async |n: usize| {
        let store = net.store(n);
        let made = store.group_make(group, None, &[], &[], &[], WALL).await;
        made.unwrap().entries
    };
    make(1).await;
    net.reread(group, &[1]).await;
    net.settle().await;
    let account = &net.core(1).account;
    let slow = Duration::from_secs(5);
    account.group_test_slow(slow).await.unwrap();
    net.text(1, group, 1, "again").await;
    let sealed = async || net.store(1).group_look(group).await.unwrap().own_texts;
    net.until(async || sealed().await == 1).await;
    for _ in 0..3 {
        for entry in make(0).await {
            let entry = net.store(0).group_bodies(group, net.id(1), &[entry]).await;
            net.change(1, group, &entry.unwrap()[0]).await;
        }
    }
    net.reread(group, &[1]).await;
    net.until(async || sealed().await == 2).await;
    assert!(pushed(&proxy).is_empty());
    net.stop(2).await;
    net.pass_until(async || !pushed(&proxy).is_empty()).await;
    net.go_on(30).await;
    assert_eq!(to(&proxy), [2]);
}

/// A phone that has a session and does not take the text now sleeps again before it asks for it.
#[tokio::test]
async fn a_phone_that_does_not_take_a_text_gets_a_push() {
    for busy in [true, false] {
        let net = GroupNet::new(&[&[0], &[1]]).await;
        let (group, proxy) = net.with_phones(&[1]).await;
        if busy {
            let account = &net.core(1).account;
            account.group_test_busy_after(0).await.unwrap();
        } else {
            // Its group is over, and so it refuses.
            net.store(1).group_phase(group, 2).await.unwrap();
        }
        // The second one waits behind the first.
        net.text(0, group, 1, "a").await;
        net.text(0, group, 2, "b").await;
        net.go_on(20).await;
        assert_eq!(to(&proxy), [1, 1], "busy: {busy}");
    }
}

/// What a device said that it has is over, also for an app that starts again.
#[tokio::test]
async fn a_text_that_arrived_is_not_pushed_after_the_app_is_back() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let (group, proxy) = net.with_phones(&[1]).await;
    let key = net.text(0, group, 1, "a").await;
    let sent = async || message(net.core(0), key).await.unwrap().state;
    net.pass_until(async || sent().await == DeliveryState::SentDirect)
        .await;
    net.settle().await;
    net.stop(1).await;
    net.stop(0).await;
    net.open(0).await;
    net.desktops(&[0]);
    net.go_on(30).await;
    assert!(pushed(&proxy).is_empty());
}

/// An app that comes back after days pushes nothing of what it wrote before.
#[tokio::test]
async fn an_old_text_is_not_pushed() {
    for (days, pushes) in [(0, 1), (2, 0)] {
        let mut net = GroupNet::new(&[&[0], &[1]]).await;
        let (group, proxy) = net.with_phones(&[1]).await;
        let slow = Duration::from_secs(5);
        net.core(0).account.group_test_slow(slow).await.unwrap();
        net.text(0, group, 1, "a").await;
        net.until(async || net.store(0).group_look(group).await.unwrap().own_texts == 1)
            .await;
        net.stop(0).await;
        net.stop(1).await;
        net.advance(days * DAY);
        net.open(0).await;
        net.desktops(&[0]);
        net.go_on(30).await;
        assert_eq!(pushed(&proxy).len(), pushes, "{days}");
    }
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

/// The phone has a session, and somebody who is off has the phone's handle on its card.
#[tokio::test]
async fn a_text_that_went_to_a_handle_does_not_go_there_again() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (group, proxy) = net.with_phones(&[1]).await;
    let handle = net.card_push(0, group, 1).await.unwrap();
    let other = net.store(2);
    let card = other.group_push_card(group, u64::MAX / 2, &handle).await;
    net.asleep(2).await;
    let take = net.store(0);
    take.group_take(group, net.id(2), &card.unwrap(), WALL)
        .await
        .unwrap();
    let slow = Duration::from_secs(3);
    net.core(0).account.group_test_slow(slow).await.unwrap();
    net.text(0, group, 1, "a").await;
    net.until(async || !pushed(&proxy).is_empty()).await;
    net.stop(1).await;
    net.go_on(30).await;
    assert_eq!(pushed(&proxy).len(), 1);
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
    assert_eq!(shows(0), shown("\u{2068}민수\u{2069}: 9시에 봐요"));
    // The name that this person gave to the contact, not the one in the group.
    assert_eq!(shows(1), shown("\u{2068}remote\u{2069}: ok"));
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
    assert_eq!(shown, ("hiking".into(), Some("\u{2068}person 2\u{2069}: let me in".into())));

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

/// A removed device may still have its keys, and what it sealed before may still be on its way.
#[tokio::test]
async fn a_text_of_a_device_that_was_removed_shows_the_group_name_only() {
    let dir = tempfile::tempdir().unwrap();
    let mut net = GroupNet::new(&[&[0], &[1], &[2, 3]]).await;
    let _proxy = proxy(&net.backend);
    net.link(2, 3).await;
    let group = net.found(&[0, 1, 2, 3]).await;
    net.desktops(&[0, 2, 3]);
    net.iphone(1, dir.path()).await;
    net.link_all().await;
    net.know_phones(group, &[0, 2, 3], &[1]).await;
    let tag = net.tag(1, group).await.unwrap();
    net.asleep(3).await;
    net.open(3).await;
    let seal = async |n: usize| {
        let store = net.store(n);
        let sealed = store.group_seal(group, "let me in").await.unwrap();
        let sealed = store.group_bodies(group, net.id(1), &[sealed]).await;
        pushed_form(group, &sealed.unwrap()[0])
    };
    let (kept, gone) = (seal(2).await, seal(3).await);
    let shown = |ciphertext: &[u8]| extension(dir.path(), &tag, ciphertext).1;
    let text = Some("\u{2068}person 2\u{2069}: let me in".to_owned());
    assert_eq!((shown(&kept), shown(&gone)), (text.clone(), text.clone()));

    let (person, device) = (net.id(2).peer, net.id(3).installation);
    net.core(2).account.revoke_device(device).await.unwrap();
    for n in [0, 1] {
        net.core(n).account.refresh_record(person).await.unwrap();
    }
    net.pass_until(async || {
        let status = net.store(1).group_status(group).await.unwrap();
        !status.roster.allows(net.id(3))
    })
    .await;
    net.settle().await;
    assert_eq!((shown(&kept), shown(&gone)), (text, None));
}

/// The file of a large group is some 300 KB.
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
    assert_eq!(shown, ("hiking".into(), Some("\u{2068}founder\u{2069}: 9 am?".into())));
}

/// A phone that slept gets them from its queue.
#[tokio::test]
async fn many_texts_from_the_queue_do_not_write_the_file_each_time() {
    let dir = tempfile::tempdir().unwrap();
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let (_proxy, _server) = (proxy(&net.backend), queue_server(&net.backend));
    let group = net.found(&[0, 1]).await;
    for n in [0, 1] {
        configure(net.core(n), QUEUE_URL);
        let account = &net.core(n).account;
        account.set_queue_mode(QueueMode::Always).await.unwrap();
    }
    net.iphone(1, dir.path()).await;
    net.link_all().await;
    let look = async || net.store(0).group_queues(group).await.unwrap();
    net.pass_until(async || {
        let mut cards = look().await.cards.into_iter();
        cards.any(|card| card.device == net.id(1) && card.queue.is_some())
    })
    .await;
    net.settle_after(200).await;
    net.stop(1).await;
    for n in 0..16 {
        net.text(0, group, n, "a").await;
    }
    let look = async || net.store(0).group_queues(group).await.unwrap();
    net.pass_until(async || {
        let own_texts = net.store(0).group_look(group).await.unwrap().own_texts;
        own_texts == 16 && look().await.waiting.is_empty()
    })
    .await;
    net.stop(0).await;
    net.open(1).await;
    net.iphone(1, dir.path()).await;
    net.settle().await;
    let before = net.store(1).push_files();
    // It fetches from here on.
    configure(net.core(1), QUEUE_URL);
    net.pass_until(async || net.texts(1, group).await.len() == 16)
        .await;
    net.settle().await;
    let written = net.store(1).push_files() - before;
    assert!((1..=6).contains(&written), "{written}");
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
            ("hiking", Some("\u{2068}founder\u{2069}: 9 am?"))
        );
        assert_eq!((last.peer, last.unread), (None, 1));
        // Read here already: nothing is shown any more.
        net.read(1, group, u64::MAX).await;
        let before = net.notices(1, group).len();
        assert_eq!(net.receive(1, &pushed).await, PushOutcome::Nothing);
        assert_eq!(net.notices(1, group).len(), before);
    }
}

/// The phone got the text from somebody else, and its writer is out by the time that the push comes.
#[tokio::test]
async fn a_late_push_of_a_text_that_was_read_shows_nothing() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (group, proxy) = net.with_phones(&[1]).await;
    net.asleep(1).await;
    net.text(2, group, 1, "9 am?").await;
    net.pass_until(async || pushed(&proxy).len() == 1).await;
    let late = pushed(&proxy).remove(0);
    net.settle().await;
    net.awake(1).await;
    net.link(0, 1).await;
    net.pass_until(async || net.texts(1, group).await == ["9 am?"])
        .await;
    net.read(1, group, u64::MAX).await;
    let writer = net.id(2).peer;
    let groups = net.core(0).account.groups();
    groups.remove(group, writer).await.unwrap();
    net.pass_until(async || net.members(1, group).await.len() == 2)
        .await;
    net.go_on(10).await;
    let before = net.notices(1, group).len();
    assert_eq!(net.receive(1, &late).await, PushOutcome::Nothing);
    assert_eq!(net.notices(1, group).len(), before);
}

/// Whatever a member sealed, what the extension kept after it still comes in.
#[tokio::test]
async fn one_bad_push_does_not_stop_the_ones_behind_it() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let (group, proxy) = net.with_phones(&[1]).await;
    net.asleep(1).await;
    net.text(0, group, 1, "9 am?").await;
    net.pass_until(async || pushed(&proxy).len() == 1).await;
    let (tag, good) = (pushed(&proxy)[0].tag, pushed(&proxy)[0].ciphertext());
    net.awake(1).await;
    let mut inbox = Vec::new();
    // The epoch is the eight bytes from the fifth on.
    for at in 0..good.len().min(40) {
        for bit in [0x01, 0x80] {
            let mut bad = good.clone();
            bad[at] ^= bit;
            inbox.push((tag, bad));
        }
    }
    inbox.extend([(tag, Vec::new()), (tag, vec![0xff; 60_000]), (tag, good)]);
    let stored = net.core(1).account.push_ingest_inbox(inbox).await;
    assert_eq!(stored.unwrap(), 1);
    assert_eq!(net.texts(1, group).await, ["9 am?"]);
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
            .starts_with("\u{2068}founder\u{2069}: aaa")
    );
    assert_eq!(net.alerts(1, group), 1);
}

/// The phone's own computer tells it of the open invite as well (design 8.2).
#[tokio::test]
async fn an_invite_by_push_and_from_an_own_device_alerts_once() {
    for push_first in [true, false] {
        let mut net = GroupNet::new(&[&[0], &[1, 2]]).await;
        let proxy = proxy(&net.backend);
        net.link(1, 2).await;
        net.meet(0, 1).await;
        let direct = net.direct(0, 1).await;
        net.desktops(&[0, 1]);
        net.phones(&[2]).await;
        let phone = net.id(2).installation;
        net.pass_until(async || {
            let handle = peer_handle(net.core(0), direct, phone).await;
            handle.flatten().is_some()
        })
        .await;
        net.asleep(2).await;
        net.create(0, &[1]).await;
        net.pass_until(async || pushed(&proxy).len() == 1).await;
        let invite = pushed(&proxy).remove(0);
        net.invite_at(1, 0).await;
        net.awake(2).await;
        if push_first {
            assert_eq!(net.receive(2, &invite).await, PushOutcome::Notified);
        }
        net.link(1, 2).await;
        net.pass_until(async || {
            let asked = net.asked(1, 2).await;
            asked.iter().any(|f| matches!(f, GroupFrame::Offers(_)))
        })
        .await;
        net.go_on(10).await;
        if !push_first {
            assert_eq!(net.receive(2, &invite).await, PushOutcome::Updated);
        }
        assert_eq!(net.invites(2, 0).await.len(), 1);
        assert_eq!(net.alerts(2, direct), 1);
        let notice = net.notices(2, direct).pop().unwrap();
        assert_eq!(notice.preview.as_deref(), Some("그룹 초대: \u{2068}hiking\u{2069}"));
        assert_eq!(notice.unread, 1);
    }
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
    assert_eq!(notice.preview.as_deref(), Some("그룹 초대: \u{2068}hiking\u{2069}"));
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
    assert_eq!(net.receive(0, &answer).await, PushOutcome::Notified);
    let notice = net.notices(0, direct).pop().unwrap();
    assert_eq!(notice.preview.as_deref(), Some("그룹 초대를 수락했어요"));
    assert_eq!((notice.peer, notice.unread), (Some(net.id(1).peer), 1));
    // The other answer says it again, and that the guest left.
    net.link(0, 1).await;
    net.go_on(30).await;
    assert_eq!(net.receive(0, &answer).await, PushOutcome::Nothing);
    assert_eq!(net.notices(0, direct), [notice]);
}

#[tokio::test]
async fn whichever_way_an_answer_comes_it_alerts_once() {
    // The first inviter has a second device, which hears of it over a session and then from the first.
    for push_first in [true, false] {
        let mut net = GroupNet::new(&[&[0, 2], &[1]]).await;
        let proxy = proxy(&net.backend);
        net.link(0, 2).await;
        net.meet(0, 1).await;
        let direct = net.direct(0, 1).await;
        net.phones(&[0]).await;
        net.desktops(&[1, 2]);
        let of = net.id(0).installation;
        net.pass_until(async || {
            let known = peer_handle(net.core(1), direct, of).await;
            known.flatten().is_some()
        })
        .await;
        net.create(0, &[1]).await;
        let key = net.invite_at(1, 0).await;
        net.settle().await;
        net.asleep(0).await;
        net.accept(1, key).await;
        net.pass_until(async || !pushed(&proxy).is_empty()).await;
        net.go_on(10).await;
        assert_eq!(to(&proxy), [0]);
        let answer = pushed(&proxy).remove(0);
        net.awake(0).await;
        if push_first {
            assert_eq!(net.receive(0, &answer).await, PushOutcome::Notified);
        }
        // Else it comes from the own device first.
        for other in if push_first { [1, 2] } else { [2, 1] } {
            net.link(0, other).await;
            net.pass_until(async || net.alerts(0, direct) > 0).await;
        }
        net.go_on(30).await;
        if !push_first {
            assert_eq!(net.receive(0, &answer).await, PushOutcome::Nothing);
        }
        for n in [0, 2] {
            let notices = net.notices(n, direct);
            assert_eq!(net.alerts(n, direct), 1, "{push_first} {n}");
            let shown = notices[0].preview.as_deref();
            assert_eq!(shown, Some("그룹 초대를 수락했어요"));
        }
        // It is no message that waits to be read.
        let messages = net.core(0).account.messages();
        let shown = messages.list_conversations(None, 50).await.unwrap();
        assert!(shown.items.iter().all(|c| c.unread == 0));
    }
}

#[tokio::test]
async fn only_the_first_answer_that_accepts_alerts() {
    let mut net = GroupNet::new(&[&[0], &[1, 2]]).await;
    net.link(1, 2).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let direct = net.direct(0, 1).await;
    // Each device of the guest answers for itself.
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1, 2]).await;
    net.go_on(30).await;
    assert_eq!(net.alerts(0, direct), 1);

    // The guest does not want to any more before anybody heard of it.
    let group = net.create(0, &[1]).await;
    net.pass_until(async || net.invites(1, 0).await.len() == 2)
        .await;
    let mut invites = net.invites(1, 0).await.into_iter();
    let key = invites.find(|other| *other != key).unwrap();
    net.stop(0).await;
    net.accept(1, key).await;
    net.core(1).account.groups().leave(group).await.unwrap();
    net.open(0).await;
    net.link(0, 1).await;
    net.go_on(30).await;
    assert_eq!(net.alerts(0, direct), 0);
}

/// The answer is no unread message, so nothing is read when the person opens the conversation.
#[tokio::test]
async fn opening_the_conversation_clears_the_notice_of_an_answer_once() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    net.meet(0, 1).await;
    let direct = net.direct(0, 1).await;
    let opened = async |net: &GroupNet| {
        let messages = net.core(0).account.messages();
        messages.mark_read(direct, Vec::new()).await.unwrap();
    };
    opened(&net).await;
    assert!(net.notices(0, direct).is_empty());
    net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.pass_until(async || net.alerts(0, direct) == 1).await;
    // The app may have ended in between.
    net.stop(0).await;
    net.open(0).await;
    opened(&net).await;
    net.until(async || !net.notices(0, direct).is_empty()).await;
    let notices = net.notices(0, direct);
    assert_eq!(notices.len(), 1);
    assert_eq!((notices[0].unread, notices[0].new_messages), (0, 0));
    opened(&net).await;
    net.go_on(5).await;
    assert_eq!(net.notices(0, direct).len(), 1);
    // It never kept a new message quiet.
    let messages = net.core(1).account.messages();
    let me = net.id(0).peer;
    messages.send_text(me, MessageId([7; 16]), "hi".into()).await.unwrap();
    net.link(0, 1).await;
    net.pass_until(async || net.alerts(0, direct) == 1).await;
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

/// The members' devices are dialed for a push of a group, and not for one that says what was read.
#[tokio::test]
async fn only_a_push_of_a_group_dials_its_members() {
    // Only an account with another device takes the second kind.
    let mut net = GroupNet::new(&[&[0], &[1, 2]]).await;
    let (group, _proxy) = net.with_phones(&[1]).await;
    net.pass_until(async || push_state(net.core(1)).await.own_handle.is_some())
        .await;
    net.asleep(2).await;
    net.asleep(1).await;
    net.awake(1).await;
    let account = &net.core(1).account;
    account.group_test_dials(true).await.unwrap();
    // It has tried twice, and may again, but its next look is not due yet.
    for ms in [0, 31_000, 55_000, 10_000] {
        net.settle_after(0).await;
        net.advance(ms);
    }
    net.settle().await;
    link(net.core(0), net.core(1)).await;
    let push = async |push| {
        account
            .push_received(push, Duration::from_millis(500))
            .await
    };
    let tag = push_state(net.core(1)).await.own_tag;
    push(ReceivedPush::ReadClear { tag }).await.unwrap();
    net.settle().await;
    assert!(!net.sees(1, 0).await);
    let tag = net.tag(1, group).await.unwrap();
    push(ReceivedPush::Wake { tag }).await.unwrap();
    net.until(async || net.sees(1, 0).await).await;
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
    assert!((WALL + 7 * DAY..WALL + 8 * DAY).contains(&until));
    let wake = || {
        net.core(1)
            .account
            .push_received(ReceivedPush::Wake { tag }, Duration::ZERO)
    };
    assert_eq!(wake().await.unwrap(), PushOutcome::Notified);
    assert_eq!(net.notices(1, group).pop().unwrap().title, "hiking");
    // It ends though the app did not look after its tags since.
    net.core(1).clock.set_unix_seconds(until / 1000 - 1);
    assert_eq!(wake().await.unwrap(), PushOutcome::Notified);
    net.core(1).clock.set_unix_seconds(until / 1000);
    assert_eq!(wake().await.unwrap(), PushOutcome::UnknownTag);
    net.core(1).account.push_renew_due(until).await.unwrap();
    assert!(push_state(net.core(1)).await.old_tags.is_empty());
    let _ = proxy;
}
