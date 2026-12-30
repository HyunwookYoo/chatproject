//! The iOS notification extension's state files (M7 spec 5.6, Task 11).
//!
//! The extension never writes group state. The app keeps one file per conversation that a push
//! of this device can name, in `<snapshot_dir>/push/<hex(tag)>.state`, formatted
//! `b"CNP3" | alias_len u16be | alias UTF-8 | count u16be | count * (account id 32 | name_len u16be |
//! name | devices u16be | devices * installation id 32) | export_snapshot bytes`. The extension reads it
//! (`decode_state`) and decrypts one pushed ciphertext against the snapshot. The list has the contact
//! and the devices it has now: a device that is out keeps the keys of the last epochs. A group (M9 9.4)
//! has the same with `CNP2`, its title and its other people. An app before that wrote
//! `b"CNP1" | alias_len u16be | alias | export_snapshot bytes` for a contact.
//!
//! * A file exists exactly for the conversations a received push's tag names (the current
//!   handle is set and the group exists, as `PushDbOp::Tagged` looks them up), and only while
//!   the configured platform is APNs with a snapshot directory. A tag that a group gave up a while
//!   ago (`push_old_tag`) has the same file as the one it has now.
//! * The storage writer records which conversations an operation changed: `KvStore::flush`
//!   (`changed`) for the MLS state, the group being dropped, a handle being stored, and
//!   `changed_all` when every handle went at once (push off, a token or platform change). After
//!   the operation it rewrites or removes those files (`refresh`). No file is written for an
//!   operation that changed no conversation's state. The file of a large group is some 300 KB, so the
//!   writer waits with it while entries come one after the other (`MessageDbOp::has_more`).
//! * At every start (`push_configure` with a snapshot directory) files of tags that are not
//!   current are removed, and a current tag without a file, or with a `CNP1` one, gets one (`sync_all`).
//! * A file is replaced atomically (a temporary file, then a rename), so the extension reads the
//!   old or the new state, never a mix. It is not synced to disk: it is derived from the
//!   database and written again with the conversation's next change; a file torn by a power
//!   loss decodes as a bad state, and the extension shows "새 메시지".
//! * Files are created with the app's default data protection class
//!   (`NSFileProtectionCompleteUntilFirstUserAuthentication`): the extension can read them on a
//!   locked phone after the first unlock, never `NSFileProtectionNone`.
//! * The folder is excluded from backups, and with it every file in it: the app (Swift
//!   `PushHost.pushDir`) makes and marks it at launch and before Dart gets the snapshot
//!   directory, which Dart does not pass when that fails (no file is written then).
//! * A failed write keeps the old file (or none); it never fails the database operation, which
//!   is committed already.
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::Path;

use data_encoding::HEXLOWER;
use push_wire::Tag;

use crate::account::{InstallationId, PeerId};

/// First bytes of a state file.
pub const STATE_MAGIC: [u8; 4] = *b"CNP3";
/// First bytes of one from an app that did not say whose texts may be shown.
const OLD_MAGIC: [u8; 4] = *b"CNP1";
/// First bytes of a group's.
pub const GROUP_MAGIC: [u8; 4] = *b"CNP2";
/// The folder under the snapshot directory (the App Group container) with the state files and
/// the extension's inbox (`inbox.jsonl`).
pub const PUSH_DIR: &str = "push";
/// The notification extension's inbox: one JSON object per line, `{"t": tag, "e": ciphertext}`,
/// both base64url without padding.
pub const INBOX: &str = "inbox.jsonl";
/// The inbox while it is ingested. Taken by renaming, so the extension's next line starts a
/// new inbox; one left by an ingest that did not end is ingested first.
pub const INBOX_TAKEN: &str = "inbox.taken.jsonl";
/// The account is being erased (`storage::erase`): the extension shows nothing.
pub const ERASE_MARK: &str = "account.erase";
const STATE_SUFFIX: &str = ".state";
const TEMP_SUFFIX: &str = ".tmp";

/// The file name of a tag's state: `<32 lower-case hex digits>.state`.
pub fn state_file_name(tag: &Tag) -> String {
    format!("{}{STATE_SUFFIX}", HEXLOWER.encode(tag))
}

/// The contact, or one of the other people in a group. Only a text of these devices is shown.
#[derive(Clone, PartialEq, Eq)]
pub struct Writer<'a> {
    pub person: PeerId,
    /// In a group as this person knows them, empty without a name.
    pub name: Cow<'a, str>,
    pub devices: Vec<InstallationId>,
}
impl std::fmt::Debug for Writer<'_> {
    /// Never prints an id or a name.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Writer")
            .field("devices", &self.devices.len())
            .finish_non_exhaustive()
    }
}

/// One state file's contents.
#[derive(PartialEq, Eq)]
pub struct StateFile<'a> {
    /// The contact's alias or the group's title; empty without one.
    pub alias: &'a str,
    pub group: bool,
    /// Whoever is not here may not write there. `None` in an old file, which does not say it.
    pub writers: Option<Vec<Writer<'a>>>,
    /// `mls::nse::export_snapshot` of the conversation.
    pub snapshot: &'a [u8],
}
impl std::fmt::Debug for StateFile<'_> {
    /// Never prints an id, a name or a key.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateFile")
            .field("group", &self.group)
            .field("writers", &self.writers.as_ref().map(Vec::len))
            .field("snapshot", &self.snapshot.len())
            .finish_non_exhaustive()
    }
}

/// The state file bytes. An alias longer than `u16::MAX` bytes is cut at a character boundary.
pub fn encode_state(alias: &str, contact: &Writer<'_>, snapshot: &[u8]) -> Vec<u8> {
    encode(STATE_MAGIC, alias, std::slice::from_ref(contact), snapshot)
}
/// The same for a group. Its people and their devices are far fewer than `u16::MAX`.
pub fn encode_group_state(title: &str, writers: &[Writer<'_>], snapshot: &[u8]) -> Vec<u8> {
    encode(GROUP_MAGIC, title, writers, snapshot)
}
fn encode(magic: [u8; 4], title: &str, writers: &[Writer<'_>], snapshot: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + title.len() + writers.len() * 96 + snapshot.len());
    out.extend_from_slice(&magic);
    put_text(&mut out, title);
    for writer in put_count(&mut out, writers) {
        out.extend_from_slice(&writer.person.0);
        put_text(&mut out, &writer.name);
        for device in put_count(&mut out, &writer.devices) {
            out.extend_from_slice(&device.0);
        }
    }
    out.extend_from_slice(snapshot);
    out
}
/// Writes how many follow, and returns those.
fn put_count<'a, T>(out: &mut Vec<u8>, all: &'a [T]) -> &'a [T] {
    let count = u16::try_from(all.len()).unwrap_or(u16::MAX);
    out.extend_from_slice(&count.to_be_bytes());
    &all[..usize::from(count)]
}
fn put_text(out: &mut Vec<u8>, text: &str) {
    let mut end = text.len().min(usize::from(u16::MAX));
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    out.extend_from_slice(&(end as u16).to_be_bytes());
    out.extend_from_slice(&text.as_bytes()[..end]);
}

/// The parts of a state file; `None` for anything that is not one.
pub fn decode_state(bytes: &[u8]) -> Option<StateFile<'_>> {
    let (magic, mut rest) = bytes.split_first_chunk::<4>()?;
    let alias = take_text(&mut rest)?;
    let writers = match *magic {
        OLD_MAGIC => None,
        STATE_MAGIC | GROUP_MAGIC => {
            // A file torn by a power loss may say any count, so nothing is set aside for it.
            let mut writers = Vec::new();
            for _ in 0..take_u16(&mut rest)? {
                let (person, name) = (PeerId(take_id(&mut rest)?), take_text(&mut rest)?);
                let mut devices = Vec::new();
                for _ in 0..take_u16(&mut rest)? {
                    devices.push(InstallationId(take_id(&mut rest)?));
                }
                writers.push(Writer {
                    person,
                    name: name.into(),
                    devices,
                });
            }
            Some(writers)
        }
        _ => return None,
    };
    Some(StateFile {
        alias,
        group: *magic == GROUP_MAGIC,
        writers,
        snapshot: rest,
    })
}
fn take_u16(rest: &mut &[u8]) -> Option<u16> {
    let (number, after) = rest.split_first_chunk::<2>()?;
    *rest = after;
    Some(u16::from_be_bytes(*number))
}
fn take_id(rest: &mut &[u8]) -> Option<[u8; 32]> {
    let (id, after) = rest.split_first_chunk::<32>()?;
    *rest = after;
    Some(*id)
}
fn take_text<'a>(rest: &mut &'a [u8]) -> Option<&'a str> {
    let length = usize::from(take_u16(rest)?);
    let (text, after) = rest.split_at_checked(length)?;
    *rest = after;
    std::str::from_utf8(text).ok()
}

/// The conversations one storage operation changed, as far as the state files go.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Changes {
    pub conversations: BTreeSet<[u8; 32]>,
    /// Tags that name nothing any more.
    pub gone: BTreeSet<Tag>,
    /// Every handle may have changed.
    pub all: bool,
}
impl Changes {
    pub fn add(&mut self, more: Changes) {
        self.conversations.extend(more.conversations);
        self.gone.extend(more.gone);
        self.all |= more.all;
    }
}

thread_local! {
    /// Set while the storage writer records one operation (`recording`).
    static CHANGES: RefCell<Option<Changes>> = const { RefCell::new(None) };
}

/// The conversation's MLS state, group or handle changed. Recorded only inside `recording`.
pub(crate) fn changed(conversation: [u8; 32]) {
    CHANGES.with(|changes| {
        if let Some(changes) = changes.borrow_mut().as_mut() {
            changes.conversations.insert(conversation);
        }
    });
}

/// The tag names nothing any more. Recorded only inside `recording`.
pub(crate) fn gone(tag: Tag) {
    CHANGES.with(|changes| {
        if let Some(changes) = changes.borrow_mut().as_mut() {
            changes.gone.insert(tag);
        }
    });
}

/// Every handle changed at once. Recorded only inside `recording`.
pub(crate) fn changed_all() {
    CHANGES.with(|changes| {
        if let Some(changes) = changes.borrow_mut().as_mut() {
            changes.all = true;
        }
    });
}

/// Runs `operation` and returns what it changed (`changed`, `changed_all` on this thread).
pub(crate) fn recording<T>(operation: impl FnOnce() -> T) -> (T, Changes) {
    struct Stop;
    impl Drop for Stop {
        fn drop(&mut self) {
            CHANGES.with(|changes| *changes.borrow_mut() = None);
        }
    }
    CHANGES.with(|changes| *changes.borrow_mut() = Some(Changes::default()));
    let stop = Stop;
    let result = operation();
    let changes = CHANGES
        .with(|changes| changes.borrow_mut().take())
        .unwrap_or_default();
    drop(stop);
    (result, changes)
}

/// What a state file needs from the database and the account (the SQL is in `push_store`).
pub(crate) trait StateSource {
    /// The conversation's tags, each with whether a push of it names the conversation now.
    fn targets(&self, conversation: [u8; 32]) -> Vec<(Tag, bool)>;
    /// Every tag a push can name now, with its conversation.
    fn live(&self) -> Option<Vec<([u8; 32], Tag)>>;
    /// The state file bytes of the conversation (alias and snapshot).
    fn contents(&self, conversation: [u8; 32]) -> Option<Vec<u8>>;
}

/// Brings the files of what changed up to date in `dir` (`<snapshot_dir>/push`).
pub(crate) fn refresh(source: &dyn StateSource, dir: &Path, changes: &Changes) {
    if changes.all {
        sync_all(source, dir);
    }
    for tag in &changes.gone {
        remove_state(dir, tag);
    }
    for conversation in &changes.conversations {
        let mut contents = None;
        for (tag, live) in source.targets(*conversation) {
            if !live {
                remove_state(dir, &tag);
            } else if let Some(bytes) =
                contents.get_or_insert_with(|| source.contents(*conversation))
            {
                let _ = write_state(dir, &tag, bytes);
            }
        }
    }
}

/// Removes every file of a tag that is not current (and leftover temporary files), and writes
/// the file of a current tag that has none or an old one.
pub(crate) fn sync_all(source: &dyn StateSource, dir: &Path) {
    // An erase that ended without this folder: iOS may have moved it.
    if dir.join(ERASE_MARK).exists() {
        let _ = clear(dir);
    }
    let Some(live) = source.live() else { return };
    let names: BTreeSet<String> = live.iter().map(|(_, tag)| state_file_name(tag)).collect();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let stale = name.ends_with(TEMP_SUFFIX) && name.contains(STATE_SUFFIX)
                || name.ends_with(STATE_SUFFIX) && !names.contains(name);
            if stale {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    for (conversation, tag) in &live {
        if !is_written(&dir.join(state_file_name(tag)))
            && let Some(bytes) = source.contents(*conversation)
        {
            let _ = write_state(dir, tag, &bytes);
        }
    }
}

/// Whether there is a file that this app would not write in another way.
fn is_written(path: &Path) -> bool {
    let mut magic = [0; 4];
    let read = fs::File::open(path).and_then(|mut file| file.read_exact(&mut magic));
    read.is_ok() && magic != OLD_MAGIC
}

/// Replaces the tag's file: written to a temporary file next to it, then renamed over it.
fn write_state(dir: &Path, tag: &Tag, bytes: &[u8]) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let name = state_file_name(tag);
    let temporary = dir.join(format!("{name}{TEMP_SUFFIX}"));
    let written = (|| {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        options.open(&temporary)?.write_all(bytes)?;
        fs::rename(&temporary, dir.join(&name))
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// The account is about to be erased. Without the folder there is nothing to hide.
pub(crate) fn mark_erase(dir: &Path) -> io::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    fs::File::create(dir.join(ERASE_MARK))?.sync_all()
}
/// The account stays after all.
pub(crate) fn unmark_erase(dir: &Path) {
    let _ = fs::remove_file(dir.join(ERASE_MARK));
}
/// Removes every file the app and the extension write in `dir`, the mark last.
pub(crate) fn clear(dir: &Path) -> io::Result<()> {
    let gone = |removed: io::Result<()>| match removed {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    };
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => return gone(Err(e)),
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(is_state_name) {
            gone(fs::remove_file(entry.path()))?;
        }
    }
    for name in [INBOX, INBOX_TAKEN, ERASE_MARK] {
        gone(fs::remove_file(dir.join(name)))?;
    }
    Ok(())
}
/// The name of a tag's state file, or of the temporary one it is written to.
fn is_state_name(name: &str) -> bool {
    name.strip_suffix(TEMP_SUFFIX)
        .unwrap_or(name)
        .strip_suffix(STATE_SUFFIX)
        .and_then(|tag| HEXLOWER.decode(tag.as_bytes()).ok())
        .is_some_and(|tag| tag.len() == size_of::<Tag>())
}

fn remove_state(dir: &Path, tag: &Tag) {
    let _ = fs::remove_file(dir.join(state_file_name(tag)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// The contact of a 1:1 conversation.
    fn contact() -> Writer<'static> {
        Writer {
            person: PeerId([1; 32]),
            name: "".into(),
            devices: vec![InstallationId([4; 32])],
        }
    }

    #[test]
    fn state_bytes_round_trip_and_bad_ones_are_refused() {
        let bytes = encode_state("앨리스", &contact(), b"snapshot");
        assert_eq!(&bytes[..4], b"CNP3");
        assert_eq!(&bytes[4..6], &9u16.to_be_bytes());
        let mut state = StateFile {
            alias: "앨리스",
            group: false,
            writers: Some(vec![contact()]),
            snapshot: b"snapshot",
        };
        assert_eq!(decode_state(&bytes).as_ref(), Some(&state));
        // What an app wrote that did not name the devices.
        let old = [b"CNP1\x00\x09".as_slice(), "앨리스".as_bytes(), b"snapshot"].concat();
        state.writers = None;
        assert_eq!(decode_state(&old), Some(state));
        assert_eq!(decode_state(&encode_state("", &contact(), b"")).unwrap().alias, "");
        for bad in [
            &b""[..],
            b"CNP",
            b"CNS2\0\0",
            b"CNP1\0",
            b"CNP1\0\x05abc",
            b"CNP1\0\x01\xff",
        ] {
            assert_eq!(decode_state(bad), None, "{bad:?}");
        }
        let long = "가".repeat(30_000); // 90,000 bytes
        let cut = encode_state(&long, &contact(), b"s");
        let decoded = decode_state(&cut).unwrap();
        assert_eq!(decoded.alias, "가".repeat(21_845));
        assert_eq!(decoded.snapshot, b"s");
    }

    #[test]
    fn a_group_file_has_its_peoples_names_and_devices() {
        let of = |n: u8, name: &str, devices: &[u8]| Writer {
            person: PeerId([n; 32]),
            name: name.to_owned().into(),
            devices: devices.iter().map(|n| InstallationId([*n; 32])).collect(),
        };
        let long = "가".repeat(30_000);
        let people = [of(1, "민수", &[4]), of(2, "", &[]), of(3, &long, &[5, 6])];
        let bytes = encode_group_state("주말 등산", &people, b"snapshot");
        assert_eq!(&bytes[..4], b"CNP2");
        let state = decode_state(&bytes).unwrap();
        assert_eq!((state.alias, state.snapshot), ("주말 등산", &b"snapshot"[..]));
        let cut = [&people[..2], &[of(3, &"가".repeat(21_845), &[5, 6])]].concat();
        assert_eq!(state.writers.as_ref(), Some(&cut));
        let said = format!("{state:?} {people:?}");
        assert!(!said.contains("민수") && !said.contains("등산"), "{said}");
        let nobody = encode_group_state("", &[], b"");
        assert_eq!(decode_state(&nobody).unwrap().writers, Some(Vec::new()));

        // Torn anywhere before its snapshot, or with zeros from there on, as after a power loss.
        let people = &people[..2];
        let bytes = encode_group_state("등산", people, b"snapshot");
        let front = bytes.len() - b"snapshot".len();
        for at in 0..front {
            assert_eq!(decode_state(&bytes[..at]), None, "{at}");
            let mut torn = bytes.clone();
            torn[at..].fill(0);
            let _ = decode_state(&torn);
        }
        // A count or a length that says more than there is, or a name that is no text.
        let count = 4 + 2 + "등산".len();
        let name = count + 2 + 32;
        let devices = name + 2 + "민수".len();
        for at in [count, 4, name, name + 2, devices] {
            let mut bad = bytes.clone();
            bad[at] = 0xFF;
            assert_eq!(decode_state(&bad), None, "{at}");
        }
    }

    #[test]
    fn file_name_is_the_hex_tag() {
        let mut tag = [0u8; 16];
        tag[0] = 0xab;
        tag[15] = 0x01;
        assert_eq!(
            state_file_name(&tag),
            "ab000000000000000000000000000001.state"
        );
    }

    #[test]
    fn changes_are_recorded_only_while_recording() {
        changed([1; 32]);
        changed_all();
        let ((), changes) = recording(|| {
            changed([2; 32]);
            changed([2; 32]);
        });
        assert_eq!(changes.conversations, BTreeSet::from([[2; 32]]));
        assert!(!changes.all);
        let ((), changes) = recording(changed_all);
        assert!(changes.all && changes.conversations.is_empty());
        changed([3; 32]);
        let ((), changes) = recording(|| {});
        assert_eq!(changes, Changes::default());
    }

    struct Source {
        tags: BTreeMap<[u8; 32], (Tag, bool)>,
    }
    impl StateSource for Source {
        fn targets(&self, conversation: [u8; 32]) -> Vec<(Tag, bool)> {
            self.tags.get(&conversation).copied().into_iter().collect()
        }
        fn live(&self) -> Option<Vec<([u8; 32], Tag)>> {
            Some(
                self.tags
                    .iter()
                    .filter(|(_, (_, live))| *live)
                    .map(|(c, (tag, _))| (*c, *tag))
                    .collect(),
            )
        }
        fn contents(&self, conversation: [u8; 32]) -> Option<Vec<u8>> {
            Some(encode_state("a", &contact(), &conversation))
        }
    }

    #[test]
    fn refresh_writes_live_files_and_removes_others() {
        let dir = tempfile::tempdir().unwrap();
        let push = dir.path().join(PUSH_DIR);
        let mut source = Source {
            tags: BTreeMap::from([([1; 32], ([1; 16], true)), ([2; 32], ([2; 16], false))]),
        };
        let mut changes = Changes {
            conversations: BTreeSet::from([[1; 32], [2; 32], [3; 32]]),
            ..Changes::default()
        };
        refresh(&source, &push, &changes);
        let one = push.join(state_file_name(&[1; 16]));
        assert_eq!(fs::read(&one).unwrap(), encode_state("a", &contact(), &[1; 32]));
        assert!(!push.join(state_file_name(&[2; 16])).exists());
        source.tags.insert([1; 32], ([1; 16], false));
        refresh(&source, &push, &changes);
        assert!(!one.exists());
        // The tag of a conversation that is not there any more.
        fs::write(&one, b"x").unwrap();
        (changes.conversations, changes.gone) = (BTreeSet::new(), BTreeSet::from([[1; 16]]));
        refresh(&source, &push, &changes);
        assert!(!one.exists());
    }

    #[test]
    fn sync_all_prunes_stale_files_and_writes_missing_ones() {
        let dir = tempfile::tempdir().unwrap();
        let push = dir.path().join(PUSH_DIR);
        fs::create_dir_all(&push).unwrap();
        let stale = push.join(state_file_name(&[9; 16]));
        let temporary = push.join(format!("{}{TEMP_SUFFIX}", state_file_name(&[1; 16])));
        let inbox = push.join("inbox.jsonl");
        for path in [&stale, &temporary, &inbox] {
            fs::write(path, b"x").unwrap();
        }
        let kept = push.join(state_file_name(&[3; 16]));
        fs::write(&kept, b"CNP2").unwrap();
        let outdated = push.join(state_file_name(&[4; 16]));
        fs::write(&outdated, b"CNP1\0\0").unwrap();
        let cut_off = push.join(state_file_name(&[5; 16]));
        fs::write(&cut_off, b"CNP").unwrap();
        let source = Source {
            tags: [1, 3, 4, 5].map(|n| ([n; 32], ([n; 16], true))).into(),
        };
        sync_all(&source, &push);
        assert!(!stale.exists() && !temporary.exists());
        assert!(inbox.exists(), "the extension's inbox is not a state file");
        assert_eq!(
            fs::read(push.join(state_file_name(&[1; 16]))).unwrap(),
            encode_state("a", &contact(), &[1; 32])
        );
        assert_eq!(fs::read(&outdated).unwrap(), encode_state("a", &contact(), &[4; 32]));
        assert_eq!(fs::read(&cut_off).unwrap(), encode_state("a", &contact(), &[5; 32]));
        assert_eq!(fs::read(&kept).unwrap(), b"CNP2", "an existing file is left");

        // The mark of an erase that did not reach this folder: all that is here is of that account.
        mark_erase(&push).unwrap();
        sync_all(&source, &push);
        assert!(!push.join(ERASE_MARK).exists() && !inbox.exists());
        assert_eq!(fs::read(&kept).unwrap(), encode_state("a", &contact(), &[3; 32]));
    }

    #[test]
    fn clear_takes_only_what_the_app_and_the_extension_write() {
        let dir = tempfile::tempdir().unwrap();
        clear(&dir.path().join("none")).unwrap();
        let state = state_file_name(&[1; 16]);
        let temporary = format!("{state}{TEMP_SUFFIX}");
        for name in [&state, &temporary, INBOX, INBOX_TAKEN, ERASE_MARK, "photo.state", "note.txt"] {
            fs::write(dir.path().join(name), b"x").unwrap();
        }
        clear(dir.path()).unwrap();
        let left: BTreeSet<_> = fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, BTreeSet::from(["note.txt".into(), "photo.state".into()]));
    }
}
