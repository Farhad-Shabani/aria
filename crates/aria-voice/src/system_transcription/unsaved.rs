//! Transcripts no history entry names yet: sessions run with history off or
//! full. Each waits in Aria's own `~/.aria/unsaved` folder until the person
//! saves or discards it.

use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use aria_primitives::error_chain;
use aria_settings::rpc::RpcErrorCode;
use sha2::{Digest as _, Sha256};

use super::{FolderError, OutputError, TranscriptFile, TranscriptFolders};
use crate::history::{HistoryError, OwnedFiles, Store, TranscriptRead};
use crate::transcript_file::{self, OpenError, ReadError, Removal};

/// Under the home folder, beside Aria's other data.
pub(crate) const DIRECTORY: &str = ".aria/unsaved";

/// The unsaved folder, with what history owns there. While history is
/// open, no file it owns is offered, read or removed.
///
/// `open(home, Some(store))` → every method. `open(home, None)` → `list`
/// and `get` only, and `list` removes nothing.
pub struct UnsavedFolder {
    folders: TranscriptFolders,
    /// `None` while history can't open.
    owned: Option<OwnedFiles>,
    history_full: bool,
}

impl UnsavedFolder {
    pub fn open(home: &Path, history: Option<&Store>) -> Result<Self, UnsavedError> {
        let owned = history.map(Store::owned_files).transpose()?;
        let history_full = history
            .map(Store::is_history_full)
            .transpose()?
            .unwrap_or(false);
        if history.is_none() {
            tracing::warn!("unsaved transcripts reached without history");
        }
        Ok(Self {
            folders: TranscriptFolders::at(home),
            owned,
            history_full,
        })
    }

    /// Every unsaved transcript but those in `writing`, oldest first. It removes
    /// blank ones first, since a session a crash ended before it heard
    /// anything leaves nothing to offer. A folder check that can't run, as
    /// while a linked drive is away, keeps blank ones.
    ///
    /// `list(&[running])` → `[2026-11-25T10-00-00Z-1a2b3c4d.txt]`, without the
    /// running session's file or a blank one.
    pub fn list(&self, writing: &[PathBuf]) -> Result<UnsavedTranscriptList, UnsavedError> {
        match self.folders.check() {
            Ok(()) => self.remove_blank(writing)?,
            Err(FolderError::Unchecked(error)) => {
                tracing::warn!(error = %error_chain(&error), "unsaved transcripts listed without a folder check");
            }
            Err(error) => return Err(error.into()),
        }
        Ok(UnsavedTranscriptList {
            transcripts: self.transcripts(writing)?,
            history_full: self.history_full,
            unsaved_dir: self.folders.unsaved().to_path_buf(),
        })
    }

    /// The unsaved transcript called `name`, unless history owns its file.
    ///
    /// `get("2026-11-25T10-00-00Z-1a2b3c4d.txt")` → that transcript, or `Missing`
    /// once it's gone.
    pub fn get(&self, name: &str) -> Result<UnsavedTranscript, UnsavedError> {
        let started_at_ms =
            transcript_file::session_start(name).ok_or(UnsavedError::InvalidName)?;
        let path = self.folders.unsaved().join(name);
        if self
            .owned
            .as_ref()
            .is_some_and(|owned| owned.contains(&path))
        {
            return Err(UnsavedError::Owned);
        }
        let metadata = transcript_file::inspect(&path)?;
        let duration_ms = transcript_file::modified_ms(&metadata)
            .map_or(0, |modified| modified.saturating_sub(started_at_ms));
        Ok(UnsavedTranscript {
            name: name.to_owned(),
            path,
            started_at_ms,
            duration_ms,
        })
    }

    /// Checks that `name` can be discarded, even once its file is gone. Refuses
    /// while a session writes it. Also refuses while history can't open, since
    /// only history knows the files it names.
    pub fn discardable(
        &self,
        name: &str,
        writing: &[PathBuf],
    ) -> Result<Discardable, UnsavedError> {
        self.folders.check()?;
        if self.owned.is_none() {
            return Err(UnsavedError::History(HistoryError::Unavailable));
        }
        match self.get(name) {
            Ok(transcript) if writing.contains(&transcript.path) => Err(UnsavedError::Busy),
            Ok(_) | Err(UnsavedError::Missing) => Ok(Discardable {
                path: self.folders.unsaved().join(name),
            }),
            Err(error) => Err(error),
        }
    }

    /// Opens `name` to read, for a copy the caller writes at
    /// `destination`: a file of the person's outside `~/.aria` that no
    /// session is writing. Refused while history can't open, since only
    /// history knows the files it names.
    ///
    /// `open_to_export(name, "/Users/me/Documents/meeting.txt", &[])` → the
    /// transcript, open to read from its start.
    pub fn open_to_export(
        &self,
        name: &str,
        destination: &Path,
        writing: &[PathBuf],
    ) -> Result<File, UnsavedError> {
        self.folders.check()?;
        let Some(owned) = &self.owned else {
            return Err(UnsavedError::History(HistoryError::Unavailable));
        };
        let transcript = self.get(name)?;
        let writes = |path: &Path| {
            writing
                .iter()
                .any(|written| transcript_file::is_same_path(path, written))
        };
        if writes(&transcript.path) || writes(destination) {
            return Err(UnsavedError::Busy);
        }
        self.folders.check_destination(destination, Some(owned))?;
        Ok(transcript_file::open(&transcript.path)?)
    }

    /// Every unsaved transcript but those in `writing` and those history owns,
    /// oldest first.
    fn transcripts(&self, writing: &[PathBuf]) -> Result<Vec<UnsavedTranscript>, UnsavedError> {
        let entries = match fs::read_dir(self.folders.unsaved()) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(UnsavedError::Io(error)),
        };
        let mut found = Vec::new();
        for entry in entries {
            let entry = entry.map_err(UnsavedError::Io)?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let transcript = match self.get(&name) {
                Ok(transcript) => transcript,
                Err(
                    UnsavedError::InvalidName
                    | UnsavedError::Missing
                    | UnsavedError::Foreign
                    | UnsavedError::Owned,
                ) => {
                    continue;
                }
                Err(error) => return Err(error),
            };
            if !writing.contains(&transcript.path) {
                found.push(transcript);
            }
        }
        found.sort_by(|a, b| (a.started_at_ms, &a.name).cmp(&(b.started_at_ms, &b.name)));
        Ok(found)
    }

    /// Removes every blank unsaved transcript but those in `writing`. Removes
    /// nothing while history can't say what it owns.
    fn remove_blank(&self, writing: &[PathBuf]) -> Result<(), UnsavedError> {
        if self.owned.is_none() {
            return Ok(());
        }
        for transcript in self.transcripts(writing)? {
            remove_if_blank(&transcript.path)?;
        }
        Ok(())
    }
}

/// One file in the unsaved folder: a regular file the current user owns,
/// named as a session names its file. Only [`UnsavedFolder`] finds one.
#[derive(Debug, PartialEq, Eq)]
pub struct UnsavedTranscript {
    name: String,
    path: PathBuf,
    started_at_ms: u64,
    duration_ms: u64,
}

impl UnsavedTranscript {
    /// The file's name, which says when the session started.
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn started_at_ms(&self) -> u64 {
        self.started_at_ms
    }

    /// How long the session wrote to it: until its end, unless it still runs.
    pub fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    pub fn read(&self) -> Result<UnsavedText, UnsavedError> {
        let mut file = transcript_file::open(&self.path)?;
        let (text, read) = TranscriptRead::of(transcript_file::read_file(&mut file)?);
        Ok(UnsavedText { text, read })
    }
}

/// An unsaved transcript [`UnsavedFolder::discardable`] lets go. The file can
/// be gone already, while a session still has its text and audio.
pub struct Discardable {
    path: PathBuf,
}

impl Discardable {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// With `copied`, only that text goes.
    pub fn discard(self, copied: Option<&CopiedText>) -> Result<(), UnsavedError> {
        if let Some(copied) = copied
            && copied.is_at(&self.path).map_err(UnsavedError::Io)? == Some(false)
        {
            return Err(UnsavedError::Changed);
        }
        match transcript_file::unlink(&self.path).map_err(UnsavedError::Io)? {
            Removal::Removed | Removal::Missing | Removal::Unavailable => Ok(()),
            Removal::Foreign => Err(UnsavedError::Foreign),
        }
    }
}

/// The text a client copied before it discards the transcript, as its SHA-256.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CopiedText(pub [u8; 32]);

impl CopiedText {
    pub(crate) fn is(self, text: &[u8]) -> bool {
        Sha256::digest(text).as_slice() == self.0
    }

    /// Whether the file at `path` has it. `None` when no file is there.
    pub(crate) fn is_at(self, path: &Path) -> io::Result<Option<bool>> {
        let mut file = match transcript_file::open(path) {
            Ok(file) => file,
            Err(OpenError::Missing) => return Ok(None),
            Err(OpenError::Foreign) => return Err(io::ErrorKind::PermissionDenied.into()),
            Err(OpenError::Io(error)) => return Err(error),
        };
        let mut text = Vec::new();
        file.read_to_end(&mut text)?;
        Ok(Some(self.is(&text)))
    }
}

pub struct UnsavedTranscriptList {
    pub transcripts: Vec<UnsavedTranscript>,
    /// Whether Mac Audio history is full, which is why a session with
    /// history on runs unsaved. False while history can't open.
    pub history_full: bool,
    pub unsaved_dir: PathBuf,
}

/// An unsaved transcript's text, as much as one read returns.
pub struct UnsavedText {
    pub text: String,
    /// `Whole` or `Truncated`.
    pub read: TranscriptRead,
}

/// The file a session writes in the unsaved folder.
pub struct UnsavedSession {
    path: PathBuf,
}

impl UnsavedSession {
    /// A new file in `folder` for a session no entry names.
    pub(crate) fn start(folder: &Path) -> io::Result<(TranscriptFile, Self)> {
        let (sink, path) = TranscriptFile::create(folder)?;
        Ok((sink, Self { path }))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The session's file, unless it heard nothing and the file is removed.
    pub fn finish(self) -> Result<Option<PathBuf>, UnsavedError> {
        Ok(remove_if_blank(&self.path)?.then_some(self.path))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UnsavedError {
    #[error("that isn't an unsaved transcript's name")]
    InvalidName,
    #[error("the unsaved transcript is gone")]
    Missing,
    #[error("the transcript has a newer text than the copy")]
    Changed,
    #[error("the unsaved transcript isn't a regular file of yours")]
    Foreign,
    #[error("the unsaved transcript isn't text")]
    NotText,
    #[error("the transcript is still being written")]
    Busy,
    #[error("history owns that transcript's file")]
    Owned,
    #[error(transparent)]
    Folders(#[from] FolderError),
    #[error(transparent)]
    Destination(#[from] OutputError),
    #[error("the unsaved transcript couldn't be read or moved")]
    Io(#[source] io::Error),
    #[error(transparent)]
    History(#[from] HistoryError),
}

impl From<&UnsavedError> for RpcErrorCode {
    fn from(error: &UnsavedError) -> Self {
        match error {
            UnsavedError::InvalidName | UnsavedError::Owned => Self::InvalidRequest,
            UnsavedError::Missing | UnsavedError::Changed => Self::UnsavedTranscriptMissing,
            UnsavedError::Foreign => Self::PermissionDenied,
            UnsavedError::NotText => Self::HistoryTranscriptUnreadable,
            UnsavedError::Busy => Self::Busy,
            UnsavedError::Folders(error) => error.into(),
            UnsavedError::Destination(error) => error.into(),
            UnsavedError::Io(_) => Self::Internal,
            UnsavedError::History(error) => error.into(),
        }
    }
}

impl From<OpenError> for UnsavedError {
    fn from(error: OpenError) -> Self {
        match error {
            OpenError::Missing => Self::Missing,
            OpenError::Foreign => Self::Foreign,
            OpenError::Io(error) => Self::Io(error),
        }
    }
}

impl From<ReadError> for UnsavedError {
    fn from(error: ReadError) -> Self {
        match error {
            ReadError::Open(error) => error.into(),
            ReadError::NotText => Self::NotText,
            ReadError::Io(error) => Self::Io(error),
        }
    }
}

/// Removes the file at `path` when it holds only whitespace. Returns whether
/// a file stays there.
fn remove_if_blank(path: &Path) -> Result<bool, UnsavedError> {
    let mut file = match transcript_file::open(path) {
        Ok(file) => file,
        Err(OpenError::Missing) => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if !transcript_file::is_blank(&mut file).map_err(UnsavedError::Io)? {
        return Ok(true);
    }
    drop(file);
    transcript_file::unlink(path).map_err(UnsavedError::Io)?;
    Ok(false)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use aria_platform::sqlite::AtRest;

    use super::*;

    fn folder(home: &Path, owned: Option<OwnedFiles>) -> UnsavedFolder {
        UnsavedFolder {
            folders: TranscriptFolders::at(home),
            owned,
            history_full: false,
        }
    }

    fn discard(folder: &UnsavedFolder, name: &str) -> Result<(), UnsavedError> {
        folder.discardable(name, &[])?.discard(None)
    }

    fn written(folder: &UnsavedFolder, name: &str, text: &str) -> PathBuf {
        fs::create_dir_all(folder.folders.unsaved()).unwrap();
        let path = folder.folders.unsaved().join(name);
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    }

    #[test]
    fn blank_ones_go_and_the_running_file_is_neither_listed_nor_removed() {
        let home = tempfile::tempdir().unwrap();
        let folder = folder(home.path(), Some(OwnedFiles::default()));
        let kept = written(
            &folder,
            "2026-11-25T10-00-00Z-0000000a.txt",
            "[00:00:01] heard",
        );
        let running = written(
            &folder,
            "2026-11-25T11-00-00Z-0000000b.txt",
            "[00:00:01] live",
        );
        let blank = written(&folder, "2026-11-25T09-00-00Z-0000000c.txt", " \n");
        let starting = written(&folder, "2026-11-25T12-00-00Z-0000000d.txt", "");

        folder
            .remove_blank(std::slice::from_ref(&starting))
            .unwrap();
        let listed = folder.transcripts(&[running]).unwrap();

        assert_eq!(
            listed
                .iter()
                .map(UnsavedTranscript::path)
                .collect::<Vec<_>>(),
            [kept.as_path(), starting.as_path()]
        );
        assert!(!blank.exists());
    }

    #[test]
    fn the_list_puts_sessions_in_start_order() {
        let home = tempfile::tempdir().unwrap();
        let folder = folder(home.path(), Some(OwnedFiles::default()));
        let last = written(
            &folder,
            "2026-11-25T10-00-02Z-00000001.txt",
            "[00:00:01] last",
        );
        let middle = written(
            &folder,
            "2026-11-25T10-00-01Z-ffffffff.txt",
            "[00:00:01] middle",
        );
        let first = written(
            &folder,
            "2026-11-25T10-00-00Z-80000000.txt",
            "[00:00:01] first",
        );

        let listed = folder.transcripts(&[]).unwrap();

        assert_eq!(
            listed
                .iter()
                .map(UnsavedTranscript::path)
                .collect::<Vec<_>>(),
            [first.as_path(), middle.as_path(), last.as_path()]
        );
    }

    #[test]
    fn a_name_discarded_never_reaches_a_later_session() {
        let home = tempfile::tempdir().unwrap();
        let folder = folder(home.path(), Some(OwnedFiles::default()));
        let (sink, first) = UnsavedSession::start(folder.folders.unsaved()).unwrap();
        drop(sink);
        fs::write(first.path(), "[00:00:01] first").unwrap();
        let stale = first
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        discard(&folder, &stale).unwrap();

        let (sink, second) = UnsavedSession::start(folder.folders.unsaved()).unwrap();
        drop(sink);
        fs::write(second.path(), "[00:00:01] second").unwrap();
        let read = folder.get(&stale);
        discard(&folder, &stale).unwrap();

        assert_ne!(second.path(), first.path());
        let Err(missing) = read else {
            panic!("the stale name still reads")
        };
        assert!(matches!(missing, UnsavedError::Missing));
        assert_eq!(
            RpcErrorCode::from(&missing),
            RpcErrorCode::UnsavedTranscriptMissing
        );
        assert_eq!(
            fs::read_to_string(second.path()).unwrap(),
            "[00:00:01] second"
        );
    }

    #[test]
    fn a_file_history_owns_is_never_offered_however_its_folder_is_spelled() {
        let home = tempfile::tempdir().unwrap();
        let folder = folder(home.path(), None);
        let owed = written(
            &folder,
            "2026-11-25T10-00-00Z-0000000a.txt",
            "[00:00:01] heard",
        );
        let older = home.path().join("Older Folder");
        std::os::unix::fs::symlink(folder.folders.unsaved(), &older).unwrap();

        for owned in [owed, older.join("2026-11-25T10-00-00z-0000000A.TXT")] {
            let listed = self::folder(
                home.path(),
                Some(OwnedFiles::locate(std::collections::HashSet::from([
                    owned.clone()
                ]))),
            )
            .transcripts(&[])
            .unwrap();

            assert!(listed.is_empty(), "{}", owned.display());
        }
    }

    #[test]
    fn a_file_history_names_in_the_unsaved_folder_is_never_listed_or_discarded() {
        let home = tempfile::tempdir().unwrap();
        let history = Store::open(&home.path().join("history"), &AtRest::for_tests()).unwrap();
        let unsaved = home.path().join(DIRECTORY);
        fs::create_dir_all(&unsaved).unwrap();
        let (mut file, saved, id) = history.create_transcript(&unsaved).unwrap();
        io::Write::write_all(&mut file, b"[00:00:01] heard").unwrap();
        history.finish_transcript(id, 1_000, None).unwrap();
        let name = saved.file_name().unwrap().to_str().unwrap().to_owned();

        let folder = UnsavedFolder::open(home.path(), Some(&history)).unwrap();
        let listed = folder.list(&[]).unwrap();
        let discarded = discard(&folder, &name);

        assert!(listed.transcripts.is_empty());
        assert!(discarded.is_err());
        assert!(saved.exists());
    }

    #[test]
    fn opening_to_save_reads_the_whole_transcript_from_its_start() {
        let home = tempfile::tempdir().unwrap();
        let folder = folder(home.path(), Some(OwnedFiles::default()));
        let name = "2026-11-25T10-00-00Z-0000000a.txt";
        let text = "[00:00:01] heard\n".repeat(100_000);
        written(&folder, name, &text);

        let mut source = folder
            .open_to_export(name, &home.path().join("meeting.txt"), &[])
            .unwrap();

        let mut read = String::new();
        io::Read::read_to_string(&mut source, &mut read).unwrap();
        assert_eq!(read, text);
    }

    #[test]
    fn a_save_over_a_file_history_saved_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let destination = home.path().join("Meetings/saved.txt");
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::write(&destination, "[00:00:01] saved").unwrap();
        let owned = OwnedFiles::locate(std::collections::HashSet::from([destination.clone()]));
        let folder = folder(home.path(), Some(owned));
        let name = "2026-11-25T10-00-00Z-0000000a.txt";
        written(&folder, name, "[00:00:01] heard");

        let Err(refused) = folder.open_to_export(name, &destination, &[]).map(drop) else {
            panic!("a file history saved was replaced")
        };

        assert_eq!(RpcErrorCode::from(&refused), RpcErrorCode::InvalidRequest);
        assert_eq!(
            fs::read_to_string(&destination).unwrap(),
            "[00:00:01] saved"
        );
    }

    #[test]
    fn a_link_in_place_of_a_transcript_is_never_opened() {
        let home = tempfile::tempdir().unwrap();
        let folder = folder(home.path(), Some(OwnedFiles::default()));
        let secret = home.path().join("secret.txt");
        fs::write(&secret, "not a transcript").unwrap();
        fs::create_dir_all(folder.folders.unsaved()).unwrap();
        let name = "2026-11-25T10-00-00Z-0000000a.txt";
        std::os::unix::fs::symlink(&secret, folder.folders.unsaved().join(name)).unwrap();
        let destination = home.path().join("meeting.txt");

        let refused = folder.open_to_export(name, &destination, &[]).map(drop);

        assert!(matches!(refused, Err(UnsavedError::Foreign)));
        assert!(!destination.exists());
    }

    #[test]
    fn a_save_of_a_gone_running_or_unchecked_transcript_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let name = "2026-11-25T10-00-00Z-0000000a.txt";
        let destination = home.path().join("meeting.txt");
        let opened = folder(home.path(), Some(OwnedFiles::default()));
        let running = written(&opened, name, "[00:00:01] live");
        let unchecked = folder(home.path(), None);
        // A running `--output` session's file, saved onto under another case.
        let output = home.path().join("Notes.txt");
        fs::write(&output, "[00:00:01] live").unwrap();
        let onto_output = home.path().join("NOTES.TXT");

        for (folder, name, destination, writing, code) in [
            (
                &opened,
                "2026-11-25T11-00-00Z-0000000b.txt",
                &destination,
                &[][..],
                RpcErrorCode::UnsavedTranscriptMissing,
            ),
            (
                &opened,
                name,
                &destination,
                std::slice::from_ref(&running),
                RpcErrorCode::Busy,
            ),
            (
                &opened,
                name,
                &onto_output,
                std::slice::from_ref(&output),
                RpcErrorCode::Busy,
            ),
            (
                &unchecked,
                name,
                &destination,
                &[][..],
                RpcErrorCode::HistoryUnavailable,
            ),
        ] {
            let refused = folder.open_to_export(name, destination, writing).map(drop);

            let Err(error) = refused else {
                panic!("{code:?} was accepted")
            };
            assert_eq!(RpcErrorCode::from(&error), code);
        }
        assert!(!destination.exists());
        assert!(running.exists());
        assert_eq!(fs::read_to_string(&output).unwrap(), "[00:00:01] live");
    }

    #[test]
    fn a_folder_check_that_cant_run_lists_unsaved_files_but_removes_none() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        fs::create_dir_all(home.join(".aria")).unwrap();
        // A link to a drive that's away.
        std::os::unix::fs::symlink(home.join("Away/Drive"), home.join(".aria/transcripts"))
            .unwrap();
        let history = Store::open(&home.join("history"), &AtRest::for_tests()).unwrap();
        let unsaved = home.join(DIRECTORY);
        fs::create_dir_all(&unsaved).unwrap();
        let heard = unsaved.join("2026-11-25T10-00-00Z-0000000a.txt");
        let blank = unsaved.join("2026-11-25T11-00-00Z-0000000b.txt");
        fs::write(&heard, "[00:00:01] heard").unwrap();
        fs::write(&blank, "").unwrap();

        let check = TranscriptFolders::at(home).check();
        let folder = UnsavedFolder::open(home, Some(&history)).unwrap();
        let listed = folder.list(&[]).unwrap();

        assert!(matches!(check, Err(FolderError::Unchecked(_))));
        assert_eq!(listed.transcripts.len(), 2);
        assert!(heard.exists() && blank.exists());
        assert!(
            folder
                .discardable("2026-11-25T11-00-00Z-0000000b.txt", &[])
                .is_err()
        );
    }

    #[test]
    fn a_text_that_changed_after_its_copy_is_not_discarded() {
        let home = tempfile::tempdir().unwrap();
        let folder = folder(home.path(), Some(OwnedFiles::default()));
        let name = "2026-11-25T10-00-00Z-1a2b3c4d.txt";
        let path = written(&folder, name, "newer");
        let discard = |text: &str| {
            let copied = CopiedText(Sha256::digest(text).into());
            folder
                .discardable(name, &[])
                .unwrap()
                .discard(Some(&copied))
        };

        assert!(matches!(discard("older"), Err(UnsavedError::Changed)));
        assert!(path.exists());
        discard("newer").unwrap();
        assert!(!path.exists());
        discard("older").unwrap();
    }
}
