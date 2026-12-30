#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! Where the first texts of a device that just came into a group stand for everybody: below what was
//! there before it, as any new text (M9 design 10.3).
include!("support/group_people.rs");

impl GroupNet {
    /// 0 and 1 are in a group and wrote ten texts. 0 knows the `guests`, and nobody else met anybody.
    async fn with_ten_texts(devices: &[&[usize]], guests: &[usize]) -> (Self, GroupId) {
        let net = Self::new(devices).await;
        for late in 2..net.cores.len() {
            for n in [0, 1] {
                net.cut(n, late).await;
            }
        }
        for guest in [&[1], guests].concat() {
            net.meet(0, guest).await;
        }
        let group = net.create(0, &[]).await;
        net.invited(group, 1).await;
        net.enters(group, 1).await;
        for id in 1..=10 {
            net.text(usize::from(id % 2), group, id, &format!("old {id}")).await;
            net.settle_after(500).await;
        }
        (net, group)
    }
    /// 2 is a new device of the person of 1.
    async fn links_new(&self) {
        self.link(1, 2).await;
        self.link(0, 2).await;
        for n in [1, 2] {
            self.core(n).account.mailbox_sync_now().await.unwrap();
        }
    }
    /// 0 invites `guest`, who accepts.
    async fn invited(&self, group: GroupId, guest: usize) {
        let before = self.invites(guest, 0).await.len();
        let groups = self.core(0).account.groups();
        groups.invite(group, vec![self.id(guest).peer]).await.unwrap();
        self.pass_until(async || self.invites(guest, 0).await.len() > before).await;
        let key = self.invites(guest, 0).await[0];
        self.accept(guest, key).await;
    }
    async fn enters(&self, group: GroupId, guest: usize) {
        self.all_in(group, &[guest]).await;
        self.settle_after(500).await;
    }
    async fn text(&self, n: usize, group: GroupId, id: u8, body: &str) -> MessageKey {
        let groups = self.core(n).account.groups();
        let view = groups.send_text(group, MessageId([id; 16]), body.into());
        view.await.unwrap().key
    }
    async fn read(&self, n: usize, group: GroupId, lamport: u64) {
        let groups = self.core(n).account.groups();
        groups.mark_read(group, lamport).await.unwrap();
    }
    async fn share_read(&self, n: usize) {
        let account = &self.core(n).account;
        let mut settings = account.queue_state().await.unwrap().services;
        settings.share_read = true;
        account.set_service_settings(settings).await.unwrap();
    }
    async fn door(&self, open: bool) {
        for n in [0, 1] {
            self.never_commit(n, !open).await;
        }
    }
    /// What `n` shows in the group from top to bottom, without who came and went.
    async fn shown(&self, n: usize, group: GroupId) -> Vec<String> {
        let mut shown = page(self.core(n), group).await;
        shown.reverse();
        let lines = shown.into_iter().filter_map(|m| match m.kind {
            MessageKind::Text => Some(m.body),
            MessageKind::Start => Some("start".into()),
            _ => None,
        });
        lines.collect()
    }
    /// 0 and 1 show these below the old texts, and nothing else.
    async fn at_the_bottom(&self, group: GroupId, texts: &[&str]) {
        for n in [0, 1] {
            // 1 came in too, before the first of them.
            let above = 10 + n;
            self.pass_until(async || self.shown(n, group).await.len() == above + texts.len()).await;
            let shown = self.shown(n, group).await;
            assert_eq!(shown[above..], *texts, "{n}: {shown:?}");
        }
    }
}

/// What was seen on 2026-12-30: 2 joins and writes at once.
#[tokio::test]
async fn the_first_texts_of_a_newcomer_stand_below_the_old_ones() {
    let (net, group) = GroupNet::with_ten_texts(&[&[0], &[1], &[2]], &[2]).await;
    net.invited(group, 2).await;
    net.enters(group, 2).await;
    net.text(2, group, 20, "hello").await;
    net.text(2, group, 21, "it is me").await;
    net.at_the_bottom(group, &["hello", "it is me"]).await;
    assert_eq!(net.shown(2, group).await, ["start", "hello", "it is me"]);
}

/// 2 is a member and has no keys yet when it writes.
#[tokio::test]
async fn texts_from_before_the_newcomer_has_keys_stand_below_the_old_ones() {
    let (net, group) = GroupNet::with_ten_texts(&[&[0], &[1], &[2]], &[2]).await;
    net.door(false).await;
    net.invited(group, 2).await;
    let person = net.id(2).peer;
    net.pass_until(async || {
        let view = net.view(2, group).await.unwrap();
        view.members.iter().any(|member| member.peer == person)
    })
    .await;
    net.text(2, group, 20, "hello").await;
    net.text(2, group, 21, "it is me").await;
    assert!(!net.is_in(2, group).await);
    net.door(true).await;
    net.enters(group, 2).await;
    net.text(2, group, 22, "am I in?").await;
    net.at_the_bottom(group, &["hello", "it is me", "am I in?"]).await;
    assert_eq!(net.shown(2, group).await, ["start", "hello", "it is me", "am I in?"]);
}

/// 2 was in the group before and left. Its device kept the old texts and the number of the last one.
#[tokio::test]
async fn the_first_text_after_a_return_stands_below_the_old_ones() {
    let (net, group) = GroupNet::with_ten_texts(&[&[0], &[1], &[2]], &[2]).await;
    net.invited(group, 2).await;
    net.enters(group, 2).await;
    net.core(2).account.groups().leave(group).await.unwrap();
    net.pass_until(async || net.phase(2, group).await == Some(GroupPhase::Left)).await;
    for id in 11..=15 {
        net.text(0, group, id, "without 2").await;
        net.settle_after(500).await;
    }
    net.invited(group, 2).await;
    net.enters(group, 2).await;
    net.text(2, group, 20, "back").await;
    net.at_the_bottom(group, &[&["without 2"; 5][..], &["back"]].concat()).await;
    assert_eq!(net.shown(2, group).await, ["start", "start", "back"]);
}

/// 0 has an app that does not know the place, or is far behind: 2 goes on from its own number.
#[tokio::test]
async fn whoever_returns_goes_on_from_its_own_place_if_that_is_further() {
    let (net, group) = GroupNet::with_ten_texts(&[&[0], &[1], &[2]], &[2]).await;
    net.invited(group, 2).await;
    net.enters(group, 2).await;
    let before = net.text(2, group, 20, "hello").await;
    let before = message(net.core(2), before).await.unwrap().lamport;
    net.core(2).account.groups().leave(group).await.unwrap();
    net.pass_until(async || net.phase(2, group).await == Some(GroupPhase::Left)).await;
    net.never_commit(1, true).await;
    net.older_app(0, group).await;
    net.invited(group, 2).await;
    net.enters(group, 2).await;
    let back = net.text(2, group, 21, "back").await;
    let back = message(net.core(2), back).await.unwrap().lamport;
    assert!(back > before, "{back} {before}");
    net.at_the_bottom(group, &["hello", "back"]).await;
}

/// The person of 1 types the phrase into a new device, which is 2, and is invited again.
#[tokio::test]
async fn the_first_text_of_a_recovered_account_stands_below_the_old_ones() {
    let (mut net, group) = GroupNet::with_ten_texts(&[&[0], &[1]], &[]).await;
    let person = net.id(1).peer;
    net.stop(1).await;
    let new = recovered(2, &[102], 1);
    net.add_core(2, &new).await;
    assert!(net.core(0).account.refresh_record(person).await.is_err());
    let hash = chat_core::account::record_hash(&new);
    net.core(0).account.confirm_remote_record(person, hash).await.unwrap();
    let alone = BTreeSet::from([net.id(0)]);
    net.pass_until(async || net.leaves(0, group).await == alone).await;
    net.meet(0, 2).await;
    net.invited(group, 2).await;
    net.enters(group, 2).await;
    net.text(2, group, 20, "hello").await;
    net.pass_until(async || net.shown(0, group).await.len() == 11).await;
    assert_eq!(net.shown(0, group).await[10], "hello");
}

/// 1 writes while 0, who has no link to it, lets 2 in. Everybody ends with the same order.
#[tokio::test]
async fn a_newcomer_and_somebody_who_writes_meanwhile_agree() {
    let (net, group) = GroupNet::with_ten_texts(&[&[0], &[1], &[2]], &[2]).await;
    net.cut(0, 1).await;
    net.text(1, group, 20, "meanwhile").await;
    net.invited(group, 2).await;
    net.enters(group, 2).await;
    net.text(2, group, 21, "hello").await;
    net.link(0, 1).await;
    net.pass_until(async || net.shown(1, group).await.len() == 13).await;
    net.pass_until(async || net.shown(2, group).await.len() == 3).await;
    let shown = net.shown(1, group).await;
    net.at_the_bottom(group, &shown[11..].iter().map(|text| &**text).collect::<Vec<_>>()).await;
    assert_eq!(net.shown(2, group).await[1..], shown[11..]);
    let last = BTreeSet::from_iter(shown[11..].iter().map(|text| &**text));
    assert_eq!(last, BTreeSet::from(["meanwhile", "hello"]));
}

/// Whoever lets 2 in says a number that is far too high. 2 takes it for no more than a text's.
#[tokio::test]
async fn a_place_that_is_far_too_high_is_cut() {
    let (net, group) = GroupNet::with_ten_texts(&[&[0], &[1], &[2]], &[2]).await;
    net.never_commit(1, true).await;
    let far = "UPDATE conversation SET lamport_max=5000000000 WHERE kind=2";
    net.store(0).sql(far).await.unwrap();
    net.invited(group, 2).await;
    net.enters(group, 2).await;
    let key = net.text(2, group, 20, "hello").await;
    let lamport = message(net.core(2), key).await.unwrap().lamport;
    // The line over its texts has the first place.
    assert_eq!(lamport, 1 + 1_000_000 + 1);
    net.at_the_bottom(group, &["hello"]).await;
}

/// 0 reads the old texts only when 2 is in. That is no read of what 2 wrote.
#[tokio::test]
async fn a_read_of_the_old_texts_is_none_of_the_newcomers_first_one() {
    let (net, group) = GroupNet::with_ten_texts(&[&[0], &[1], &[2]], &[2]).await;
    net.share_read(0).await;
    net.invited(group, 2).await;
    net.enters(group, 2).await;
    let old = page(net.core(0), group).await.into_iter();
    let old = old.filter(|m| m.kind == MessageKind::Text).map(|m| m.lamport).max().unwrap();
    let key = net.text(2, group, 20, "hello").await;
    net.at_the_bottom(group, &["hello"]).await;
    let read_by = async || message(net.core(2), key).await.unwrap().read_by;
    net.read(0, group, old).await;
    net.go_on(12).await;
    assert_eq!(read_by().await, 0);
    let first = message(net.core(0), key).await.unwrap().lamport;
    net.read(0, group, first).await;
    net.pass_until(async || read_by().await == 1).await;
}

/// 2 is another device of the person of 1, and nobody hands the old texts over to it.
#[tokio::test]
async fn the_first_text_of_an_own_new_device_stands_below_the_old_ones() {
    let (net, group) = GroupNet::with_ten_texts(&[&[0], &[1, 2]], &[]).await;
    net.links_new().await;
    net.enters(group, 2).await;
    net.text(2, group, 20, "hello").await;
    net.at_the_bottom(group, &["hello"]).await;
}
