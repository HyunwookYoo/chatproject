//! MLS decrypt for the iOS notification service extension (M7 spec 5.6, design 12.3). MLS only.
//!
//! A thin UniFFI wrapper: the app writes one state file per conversation a push can name
//! (`chat_core::push::ios_state`), and `chat_core` does the decrypting. Nothing is written:
//! OpenMLS's writes during decrypt (it re-saves the message secrets, spike B) land in an
//! in-memory copy that is dropped on return. This crate has no HTTP client and no network code
//! (`chat_core` without its `push-http` feature).

use std::fs::File;
use std::io::Read as _;
use std::path::Path;

use chat_core::mls::nse;
use chat_core::push::ios_state::{ERASE_MARK, decode_state, state_file_name};
use push_wire::{BASE64URL_NOPAD, PUSH_CIPHER_MAX, Tag};

// `nse_open` catches a panic and returns the generic notice, so the extension still shows
// "새 메시지" (its Swift binding cannot throw: UniFFI lifts it with `try!`). Catching needs
// panics to unwind; with `panic = "abort"` the extension would die instead, so the build
// refuses it.
#[cfg(not(panic = "unwind"))]
compile_error!("chat_nse needs panic = \"unwind\"; do not set panic = \"abort\" in a profile");

uniffi::setup_scaffolding!();

/// A state file larger than this is refused before it is read. The extension is a ~15 MB
/// process; one conversation's rows are far smaller (the 200-leaf probe group is about
/// 0.4 MB), so 8 MiB is a ceiling for a corrupt file, not a target.
const MAX_STATE_FILE: u64 = 8 << 20;

/// What a notification shows when the text cannot be: the app's `NEW_MSG`.
const GENERIC: &str = "새 메시지";

/// The title for a contact without a name: the app's `contactName`.
const UNNAMED: &str = "이름 없음";

/// What the notification of one push shows.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct NseNotice {
    /// The contact's alias, "이름 없음" for a contact without one, or the group's name. "새 메시지" when
    /// the file does not say. Empty with `body`: show nothing.
    pub title: String,
    /// The start of the text (at most 48 bytes, whole characters), in a group after the name of who
    /// wrote it, or "새 메시지". Empty: the tag names no conversation of this device (withdrawn, or
    /// the conversation is gone), and nothing is shown.
    pub body: String,
    /// The body is the text.
    pub decrypted: bool,
}

impl std::fmt::Debug for NseNotice {
    /// Never prints a name or the text.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NseNotice")
            .field("decrypted", &self.decrypted)
            .finish_non_exhaustive()
    }
}

impl NseNotice {
    fn silent() -> Self {
        Self {
            title: String::new(),
            body: String::new(),
            decrypted: false,
        }
    }

    fn generic(alias: &str) -> Self {
        Self {
            title: title_of(alias),
            body: GENERIC.to_owned(),
            decrypted: false,
        }
    }
}

fn title_of(alias: &str) -> String {
    if alias.is_empty() { GENERIC } else { alias }.to_owned()
}

fn too_large() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, "state file too large")
}

fn read_state(path: &Path) -> std::io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    if size > MAX_STATE_FILE {
        return Err(too_large());
    }
    let mut bytes = Vec::with_capacity(size as usize);
    // A file that grows after the check still stops at the limit.
    file.take(MAX_STATE_FILE + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_STATE_FILE {
        return Err(too_large());
    }
    Ok(bytes)
}

/// The notification of one push: `tag_b64` is its `t`, `stripped_b64` its `e` (empty for a
/// wake push), both base64url without padding; `push_dir` is `<App Group>/push`.
///
/// * The account is being erased: nothing is shown.
/// * No state file for the tag: nothing is shown (`title` and `body` empty).
/// * A bad tag, a state file that cannot be read (before the first unlock, for one) or
///   decoded, no `e`, or a ciphertext that does not open against the state (the state is older
///   than the message or on another branch of the group, it is not a text, or its sender's device is not in
///   the group): "새 메시지", with the alias or the group's name as the title if the file has one.
/// * Otherwise that title and the start of the text, in a group as "name: text" like the app's.
///
/// Reads one file, writes nothing, and never fails: a panic inside is caught and shows the
/// generic notice ("새 메시지").
#[uniffi::export]
pub fn nse_open(push_dir: String, tag_b64: String, stripped_b64: String) -> NseNotice {
    guarded(|| open(&push_dir, &tag_b64, &stripped_b64))
}

/// `notice()`, or the generic notice if it panics: no panic crosses the FFI boundary.
fn guarded(notice: impl FnOnce() -> NseNotice) -> NseNotice {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(notice))
        .unwrap_or_else(|_| NseNotice::generic(""))
}

fn open(push_dir: &str, tag_b64: &str, stripped_b64: &str) -> NseNotice {
    let Some(tag) = BASE64URL_NOPAD
        .decode(tag_b64.as_bytes())
        .ok()
        .and_then(|tag| Tag::try_from(tag).ok())
    else {
        return NseNotice::generic("");
    };
    if Path::new(push_dir).join(ERASE_MARK).exists() {
        return NseNotice::silent();
    }
    let bytes = match read_state(&Path::new(push_dir).join(state_file_name(&tag))) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return NseNotice::silent(),
        Err(_) => return NseNotice::generic(""),
    };
    let Some(state) = decode_state(&bytes) else {
        return NseNotice::generic("");
    };
    let name = match state.alias.trim().is_empty() && !state.group {
        true => UNNAMED,
        false => state.alias,
    };
    let ciphertext = match BASE64URL_NOPAD.decode(stripped_b64.as_bytes()) {
        Ok(ciphertext) if !ciphertext.is_empty() && ciphertext.len() <= PUSH_CIPHER_MAX => {
            ciphertext
        }
        _ => return NseNotice::generic(name),
    };
    match nse::decrypt_state(&state, &ciphertext) {
        Ok(preview) => NseNotice {
            title: title_of(name),
            body: preview.body(),
            decrypted: true,
        },
        Err(_) => NseNotice::generic(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chat_core::mls::nse::fixture::{Fixture, build_full, stripped};
    use chat_core::account::{InstallationId, PeerId};
    use chat_core::push::ios_state::{Writer, encode_group_state, encode_state};

    const TAG: Tag = [3; 16];

    fn b64(bytes: &[u8]) -> String {
        BASE64URL_NOPAD.encode(bytes)
    }

    /// A push folder holding `bytes` as the state file of `TAG`.
    fn folder(bytes: &[u8]) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(state_file_name(&TAG)), bytes).unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        (dir, path)
    }

    fn fixture() -> Fixture {
        build_full(3, 2, 0)
    }

    /// The state file of a contact with this name, who wrote the texts of `fixture`.
    fn state(alias: &str, fixture: &Fixture, snapshot: &[u8]) -> Vec<u8> {
        let (person, device) = fixture.sender;
        let contact = Writer { person, name: "".into(), devices: vec![device] };
        encode_state(alias, &contact, snapshot)
    }

    #[test]
    fn state_file_opens_with_nse_open() {
        let fixture = fixture();
        let (_dir, push) = folder(&state("앨리스", &fixture, &fixture.snapshot));
        for (seq, ciphertext) in fixture.ciphertexts.iter().enumerate() {
            let notice = nse_open(push.clone(), b64(&TAG), b64(&stripped(ciphertext)));
            assert!(notice.decrypted, "{notice:?}");
            assert_eq!(notice.title, "앨리스");
            assert!(notice.body.starts_with(&format!("M1b probe message {seq} ")));
            assert_eq!(notice.body.len(), 48);
        }
        // Without an alias the title says so.
        let (_dir, push) = folder(&state("", &fixture, &fixture.snapshot));
        let notice = nse_open(push, b64(&TAG), b64(&stripped(&fixture.ciphertexts[0])));
        assert!(notice.decrypted);
        assert_eq!(notice.title, UNNAMED);
        let (_dir, push) = folder(&encode_group_state("", &[], &fixture.snapshot));
        assert_eq!(nse_open(push, b64(&TAG), String::new()), NseNotice::generic(""));
    }

    #[test]
    fn a_push_during_an_erase_is_silent() {
        let fixture = fixture();
        let (_dir, push) = folder(&state("앨리스", &fixture, &fixture.snapshot));
        let open = || nse_open(push.clone(), b64(&TAG), b64(&stripped(&fixture.ciphertexts[0])));
        assert!(open().decrypted);
        std::fs::write(Path::new(&push).join(ERASE_MARK), b"").unwrap();
        assert_eq!(open(), NseNotice::silent());
    }

    /// What an app before the groups wrote, byte by byte.
    #[test]
    fn a_cnp1_file_still_opens() {
        let fixture = fixture();
        let old = [b"CNP1\x00\x06".as_slice(), "민수".as_bytes(), &fixture.snapshot].concat();
        let (_dir, push) = folder(&old);
        let notice = nse_open(push, b64(&TAG), b64(&stripped(&fixture.ciphertexts[0])));
        assert!(notice.decrypted);
        assert_eq!(notice.title, "민수");
        assert!(notice.body.starts_with("M1b probe message 0 "));
    }

    /// The state still has the keys of a device that the contact took out, or somebody has them whom
    /// the contact's own device let in.
    #[test]
    fn a_contacts_text_shows_only_from_a_device_it_has() {
        let fixture = fixture();
        let e = b64(&stripped(&fixture.ciphertexts[0]));
        let (person, device) = fixture.sender;
        let (stranger, other) = (PeerId([9; 32]), InstallationId([9; 32]));
        let shown = |person, devices: &[InstallationId]| {
            let contact = Writer { person, name: "".into(), devices: devices.to_vec() };
            let (_dir, push) = folder(&encode_state("민수", &contact, &fixture.snapshot));
            nse_open(push, b64(&TAG), e.clone())
        };
        assert!(shown(person, &[other, device]).decrypted);
        for (person, devices) in [(person, &[other][..]), (person, &[]), (stranger, &[device])] {
            assert_eq!(shown(person, devices), NseNotice::generic("민수"));
        }
    }

    /// The same state as a group's with these people.
    fn group_folder(fixture: &Fixture, writers: &[Writer<'_>]) -> (tempfile::TempDir, String) {
        folder(&encode_group_state("주말 등산", writers, &fixture.snapshot))
    }

    #[test]
    fn a_group_shows_who_wrote_the_text() {
        let fixture = fixture();
        let e = b64(&stripped(&fixture.ciphertexts[0]));
        let (person, device) = fixture.sender;
        let (stranger, other) = (PeerId([9; 32]), InstallationId([9; 32]));
        let writer = |person, name, devices: &[InstallationId]| Writer {
            person,
            name: std::borrow::Cow::Borrowed(name),
            devices: devices.to_vec(),
        };
        let writers = [writer(stranger, "지영", &[other]), writer(person, "민수", &[other, device])];
        let (_dir, push) = group_folder(&fixture, &writers);
        let notice = nse_open(push.clone(), b64(&TAG), e.clone());
        assert!(notice.decrypted);
        assert_eq!(notice.title, "주말 등산");
        assert!(notice.body.starts_with("\u{2068}민수\u{2069}: M1b probe message 0 "), "{notice:?}");
        // Another epoch, or no text at all.
        for e in [b64(&stripped(&fixture.next)), String::new()] {
            assert_eq!(nse_open(push.clone(), b64(&TAG), e), NseNotice::generic("주말 등산"));
        }
        // Somebody without a name.
        let (_dir, push) = group_folder(&fixture, &[writer(person, "", &[device])]);
        let notice = nse_open(push, b64(&TAG), e.clone());
        assert!(notice.decrypted && notice.body.starts_with("M1b probe message 0 "));
        // Somebody who is not in the group, a device that its person does not have any more, and one that
        // somebody else has too.
        for writers in [
            vec![writers[0].clone()],
            vec![writer(person, "민수", &[other])],
            vec![writer(stranger, "지영", &[device]), writer(person, "민수", &[])],
        ] {
            let (_dir, push) = group_folder(&fixture, &writers);
            assert_eq!(nse_open(push, b64(&TAG), e.clone()), NseNotice::generic("주말 등산"));
        }
    }

    #[test]
    fn nse_open_without_state_is_silent() {
        let dir = tempfile::tempdir().unwrap();
        let push = dir.path().to_string_lossy().into_owned();
        assert_eq!(nse_open(push.clone(), b64(&TAG), b64(b"anything")), NseNotice::silent());
        assert_eq!(nse_open(push, b64(&TAG), String::new()), NseNotice::silent());
        let missing = dir.path().join("no-such-folder").to_string_lossy().into_owned();
        assert_eq!(nse_open(missing, b64(&TAG), String::new()), NseNotice::silent());
    }

    #[test]
    fn nse_open_stale_state_is_generic() {
        let fixture = fixture();
        let (_dir, push) = folder(&state("앨리스", &fixture, &fixture.snapshot));
        let generic = NseNotice::generic("앨리스");
        assert_eq!(generic.body, GENERIC);
        assert_eq!(generic.title, "앨리스");
        // A text of an epoch the state has not reached, or of one it no longer holds.
        for other in [&fixture.next, &fixture.stale] {
            assert_eq!(nse_open(push.clone(), b64(&TAG), b64(&stripped(other))), generic);
        }
        // No `e` (a wake push), bad base64, an oversized or a tampered ciphertext.
        let mut tampered = stripped(&fixture.ciphertexts[0]);
        *tampered.last_mut().unwrap() ^= 0xFF;
        for e in [
            String::new(),
            "not base64!".to_owned(),
            b64(&vec![0; PUSH_CIPHER_MAX + 1]),
            b64(&tampered),
        ] {
            assert_eq!(nse_open(push.clone(), b64(&TAG), e), generic);
        }
        // A file that is not a state file, a bare snapshot, a state of no group.
        for bytes in [b"NOPE".to_vec(), fixture.snapshot.clone(), state("x", &fixture, b"CNS2")] {
            let (_dir, push) = folder(&bytes);
            let notice = nse_open(push, b64(&TAG), b64(&stripped(&fixture.ciphertexts[0])));
            assert!(!notice.decrypted && notice.body == GENERIC, "{notice:?}");
        }
        // A tag that is not 16 bytes of unpadded base64url.
        for tag in [String::new(), b64(&[3; 15]), "AwMDAwMDAwMDAwMDAwMDAw==".to_owned()] {
            assert_eq!(nse_open(push.clone(), tag, String::new()), NseNotice::generic(""));
        }
        // The state is only read: a text still opens after all that.
        let again = nse_open(push, b64(&TAG), b64(&stripped(&fixture.ciphertexts[1])));
        assert!(again.decrypted);
    }

    #[test]
    fn an_oversized_state_file_is_refused_unread() {
        let dir = tempfile::tempdir().unwrap();
        let file = File::create(dir.path().join(state_file_name(&TAG))).unwrap();
        file.set_len(MAX_STATE_FILE + 1).unwrap();
        drop(file);
        let push = dir.path().to_string_lossy().into_owned();
        assert_eq!(nse_open(push, b64(&TAG), String::new()), NseNotice::generic(""));
    }

    /// A panic inside `nse_open` shows the generic notice instead of crossing into Swift, whose
    /// binding lifts the result with `try!` and would crash the extension.
    #[test]
    fn a_panic_shows_the_generic_notice() {
        assert_eq!(guarded(|| panic!("inside the decrypt")), NseNotice::generic(""));
        let fine = NseNotice::silent();
        assert_eq!(guarded(|| fine.clone()), fine);
    }

    /// Catching a panic needs unwinding: the build refuses `panic = "abort"` (see the top of
    /// this file), and a profile setting it is caught here as well, because cargo's test
    /// profile ignores it.
    #[test]
    fn panic_unwind_is_kept() {
        assert!(std::panic::catch_unwind(|| panic!("caught")).is_err());
        let manifest = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.toml")).unwrap();
        for line in manifest.lines() {
            let line = line.split('#').next().unwrap().replace(' ', "");
            assert!(!line.starts_with("panic="), "the workspace sets {line}");
        }
    }
}
