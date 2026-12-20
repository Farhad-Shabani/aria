use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use aria_kit::cancel::{CancelToken, Deadline};
use aria_platform::volume::{self, Mounts};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags};
use unicode_normalization::UnicodeNormalization;

use super::collection::{Collector, Error};
use super::content::{self, ContentScan, MAX_FILE_BYTES};
use super::extract::{Extractor, TextInput};
use super::project::{Forbidden, Identity, is_repo};
use super::scan::{MAX_CANDIDATES, MAX_SOURCE_BYTES, MAX_TERMS};
use super::select;
use super::{Candidate, Completeness, Coverage, Discovery, Source, SourceKind};

const MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;
const MAX_IGNORE_BYTES: usize = 64 * 1024;
const MAX_ENTRIES: usize = 20_000;
const DIRECTORY_ENTRIES: usize = 4096;
const MAX_DEPTH: usize = 16;
const WORK_BYTES: usize = 4096;

pub struct LocalCollector<E> {
    extractor: E,
    /// The walk never enters it.
    home: PathBuf,
}

impl<E: Extractor> LocalCollector<E> {
    pub fn new(extractor: E, home: PathBuf) -> Self {
        Self { extractor, home }
    }
}

impl<E: Extractor> Collector for LocalCollector<E> {
    type Error = E::Error;

    fn collect(
        &mut self,
        selected: &aria_settings::Directory,
        deadline: Deadline,
        cancel: &CancelToken,
    ) -> Result<Discovery, Error<Self::Error>> {
        scan(
            selected.as_path(),
            &mut self.extractor,
            &self.home,
            Mounts::load()?,
            deadline,
            cancel,
        )
    }
}

/// Lists file and folder names and extracts terms from readable text files
/// breadth-first until `deadline`. A limit, the deadline, or an unreadable
/// folder shortens the result and marks it partial. Cancellation, a failing
/// extractor, a `home` it can't identify, or a missing or replaced selected
/// folder fails it. It never reads `home`, a volume root or a network volume,
/// so selecting one fails it too.
pub fn scan<E: Extractor>(
    selected: &Path,
    extractor: &mut E,
    home: &Path,
    mounts: Mounts,
    deadline: Deadline,
    cancel: &CancelToken,
) -> Result<Discovery, Error<E::Error>> {
    check_cancelled(cancel)?;
    if !selected.is_absolute() || selected.as_os_str().len() > 4096 {
        return Err(Error::InvalidDirectory);
    }
    let root = match mounts.canonicalize(selected) {
        Ok(root) => root,
        Err(volume::Error::Network) => return Err(Error::Network),
        Err(volume::Error::Io(error)) => return Err(error.into()),
    };
    let forbidden = Forbidden::load(home, mounts)?;
    check_cancelled(cancel)?;
    let directory = open_directory(&root)?;
    let identity = Identity::from(&directory.metadata()?);
    if forbidden.holds(&root, identity) {
        return Err(Error::Forbidden);
    }
    let mut scanner = Scanner {
        cancel,
        extractor,
        root: &root,
        uid: rustix::process::getuid().as_raw(),
        forbidden,
        deadline,
        coverage: Coverage::default(),
        term_count: 0,
        sources: Vec::new(),
        folders: HashMap::new(),
        content: ContentScan::default(),
        retained_bytes: 0,
        stopped: false,
    };
    if let Some(name) = root.file_name().and_then(OsStr::to_str) {
        scanner.input(Path::new("."), SourceKind::DirectoryName, &composed(name))?;
    }
    scanner.walk(&directory)?;
    check_cancelled(cancel)?;
    let root_now = open_directory(&root)?.metadata()?;
    if Identity::from(&root_now) != identity {
        return Err(Error::Unstable);
    }
    check_cancelled(cancel)?;
    let Scanner {
        sources,
        folders,
        content,
        mut coverage,
        ..
    } = scanner;
    let repo_name = root.file_name().and_then(OsStr::to_str).unwrap_or("");
    let outcome = content.finish(repo_name, cancel).ok_or(Error::Cancelled)?;
    if outcome.truncated {
        coverage.completeness = coverage.completeness.max(Completeness::Partial);
    }
    Ok(Discovery {
        root,
        identity,
        sources,
        folders,
        content_terms: outcome.terms,
        coverage,
    })
}

struct Scanner<'a, E: Extractor> {
    cancel: &'a CancelToken,
    extractor: &'a mut E,
    /// Canonical, so a folder's path below it is canonical too: the walk
    /// follows no symlink.
    root: &'a Path,
    uid: u32,
    forbidden: Forbidden,
    deadline: Deadline,
    coverage: Coverage,
    term_count: usize,
    sources: Vec<Source>,
    folders: HashMap<String, usize>,
    content: ContentScan,
    retained_bytes: usize,
    /// A walk-wide limit was reached; what was found so far stays.
    stopped: bool,
}

/// A folder waiting to be listed, with the `.gitignore` rules above it.
struct Pending {
    path: PathBuf,
    depth: usize,
    ignores: Vec<Rc<Gitignore>>,
}

/// A folder's entry names in byte order.
struct Listing {
    names: Vec<OsString>,
    /// The walk's entry budget ran out within this folder.
    budget_spent: bool,
}

pub(crate) enum Rules {
    Absent,
    Present(Gitignore),
    Unreadable,
    /// Reading them spent a walk-wide budget.
    Stopped,
}

impl<E: Extractor> Scanner<'_, E> {
    fn walk(&mut self, root: &File) -> Result<(), Error<E::Error>> {
        let mut queue = VecDeque::from([Pending {
            path: PathBuf::from("."),
            depth: 0,
            ignores: Vec::new(),
        }]);
        let mut opened = Opened::default();
        while let Some(pending) = queue.pop_front() {
            check_cancelled(self.cancel)?;
            self.stop_if_late();
            if self.stopped {
                break;
            }
            let Ok(directory) = opened.open(root, &pending.path) else {
                self.skip_unreadable();
                continue;
            };
            // The folder may have become a checkout or a mount since it was
            // queued.
            if pending.depth > 0
                && (self.is_forbidden_opened(&directory, &pending.path)
                    || !self.is_own_folder(&directory, Path::new(".")))
            {
                continue;
            }
            self.list(&directory, pending, &mut queue)?;
        }
        check_cancelled(self.cancel)
    }

    fn list(
        &mut self,
        directory: &File,
        pending: Pending,
        queue: &mut VecDeque<Pending>,
    ) -> Result<(), Error<E::Error>> {
        let mut ignores = pending.ignores;
        match Rules::read(
            directory,
            &pending.path,
            || check_cancelled(self.cancel),
            &mut self.coverage.ignore_bytes,
            &mut self.retained_bytes,
        )? {
            Rules::Absent => {}
            Rules::Present(rules) => ignores.push(Rc::new(rules)),
            Rules::Unreadable => {
                self.skip_unreadable();
                return Ok(());
            }
            Rules::Stopped => {
                self.stop();
                return Ok(());
            }
        }
        let Some(Listing {
            names,
            budget_spent,
        }) = self.entries(directory)?
        else {
            self.skip_unreadable();
            return Ok(());
        };
        for name in names {
            check_cancelled(self.cancel)?;
            self.stop_if_late();
            if self.stopped {
                return Ok(());
            }
            let name = name.as_os_str();
            let hidden = name.as_bytes().starts_with(b".");
            if hidden {
                let allow_dotfolder = pending.depth == 0
                    && name.to_str().is_some_and(content::is_safe_config_dotfolder);
                if !allow_dotfolder {
                    self.coverage.hidden += 1;
                    continue;
                }
            }
            let path = join_relative(&pending.path, name);
            // Reading a mount point would already reach its volume, which
            // may hang.
            if self.forbidden.holds_path(&self.root.join(&path)) {
                self.coverage.forbidden += 1;
                continue;
            }
            // An entry removed since the listing is skipped; the next refresh drops it.
            let Ok(metadata) = rustix::fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)
            else {
                continue;
            };
            check_cancelled(self.cancel)?;
            let kind = FileType::from_raw_mode(metadata.st_mode);
            if hidden && kind != FileType::Directory {
                self.coverage.hidden += 1;
                continue;
            }
            if ignores
                .iter()
                .rev()
                .map(|rules| rules.matched(&path, kind == FileType::Directory))
                .find(|matched| !matched.is_none())
                .is_some_and(|matched| matched.is_ignore())
            {
                continue;
            }
            match kind {
                FileType::Directory => {
                    // Forbidden first, so a home's `.git` is never looked up.
                    if self.is_forbidden(&path, device(&metadata), metadata.st_ino)
                        || !self.is_own_folder(directory, Path::new(name))
                    {
                        continue;
                    }
                    self.content.record_path(&path);
                    if let Some(text) = name.to_str() {
                        self.input(&path, SourceKind::DirectoryName, &composed(text))?;
                        if !self.name_folder(text, &path) {
                            return Ok(());
                        }
                    }
                    if pending.depth == MAX_DEPTH {
                        self.mark(Completeness::Partial);
                        continue;
                    }
                    queue.push_back(Pending {
                        path,
                        depth: pending.depth + 1,
                        ignores: ignores.clone(),
                    });
                }
                FileType::RegularFile | FileType::Symlink => {
                    if kind == FileType::Symlink {
                        self.coverage.symlinks += 1;
                    }
                    self.content.record_path(&path);
                    if let Some(text) = name.to_str() {
                        self.input(&path, SourceKind::FileName, &composed(text))?;
                        if kind == FileType::RegularFile
                            && metadata.st_size >= 0
                            && (metadata.st_size as u64) <= MAX_FILE_BYTES as u64
                            && content::is_readable_file(&path, text)
                        {
                            self.read_file_content(directory, name, &path)?;
                        }
                    }
                }
                _ => self.coverage.unsupported += 1,
            }
        }
        // Stops only after this folder, so names counted against the entry
        // budget are kept.
        if budget_spent {
            self.stop();
        }
        Ok(())
    }

    /// The folder's listing, or `None` when it can't be read.
    fn entries(&mut self, directory: &File) -> Result<Option<Listing>, Error<E::Error>> {
        let Ok(reader) = Dir::read_from(directory) else {
            return Ok(None);
        };
        let remaining = MAX_ENTRIES - self.coverage.entries;
        let limit = remaining.min(DIRECTORY_ENTRIES);
        // Keeps the smallest names, so a cut listing doesn't depend on the
        // order the file system returns entries in.
        let mut names = BinaryHeap::new();
        let mut cut = false;
        for entry in reader {
            check_cancelled(self.cancel)?;
            self.stop_if_late();
            if self.stopped {
                break;
            }
            let Ok(entry) = entry else {
                self.coverage.unreadable += 1;
                self.mark(Completeness::Partial);
                break;
            };
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            if limit == 0 {
                cut = true;
                break;
            }
            let name = OsString::from_vec(name.to_vec());
            if names.len() < limit {
                names.push(name);
                continue;
            }
            cut = true;
            if names.peek().is_some_and(|largest| name < *largest) {
                names.pop();
                names.push(name);
            }
        }
        let budget_spent = cut && remaining <= DIRECTORY_ENTRIES;
        if cut {
            self.mark(Completeness::Partial);
        }
        self.coverage.entries += names.len();
        Ok(Some(Listing {
            names: names.into_sorted_vec(),
            budget_spent,
        }))
    }
}

impl Rules {
    pub(crate) fn read<E>(
        directory: &File,
        scope: &Path,
        check: impl Fn() -> Result<(), E>,
        ignore_bytes: &mut usize,
        retained_bytes: &mut usize,
    ) -> Result<Self, E> {
        check()?;
        let descriptor = match rustix::fs::openat(
            directory,
            ".gitignore",
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(descriptor) => descriptor,
            // Git doesn't follow a symlinked `.gitignore` either.
            Err(rustix::io::Errno::NOENT | rustix::io::Errno::LOOP) => return Ok(Self::Absent),
            Err(_) => return Ok(Self::Unreadable),
        };
        let mut file = File::from(descriptor);
        match file.metadata() {
            Ok(metadata) if !metadata.is_file() => return Ok(Self::Absent),
            Ok(metadata) if metadata.len() <= MAX_IGNORE_BYTES as u64 => {}
            _ => return Ok(Self::Unreadable),
        }
        let mut contents = Vec::new();
        let mut buffer = [0; WORK_BYTES];
        loop {
            check()?;
            let Ok(count) = file.read(&mut buffer) else {
                return Ok(Self::Unreadable);
            };
            *ignore_bytes += count;
            if *ignore_bytes > MAX_TOTAL_BYTES {
                return Ok(Self::Stopped);
            }
            if contents.len() + count > MAX_IGNORE_BYTES {
                return Ok(Self::Unreadable);
            }
            if count == 0 {
                break;
            }
            contents.extend_from_slice(&buffer[..count]);
        }
        let text = String::from_utf8_lossy(&contents);
        let path = join_relative(scope, OsStr::new(".gitignore"));
        let mut builder = GitignoreBuilder::new(scope);
        for line in text.trim_start_matches('\u{feff}').lines() {
            check()?;
            *retained_bytes += 512 + 2 * line.len();
            if *retained_bytes > MAX_SOURCE_BYTES {
                return Ok(Self::Stopped);
            }
            // Git skips a pattern it can't parse and applies the rest.
            let _ = builder.add_line(Some(path.clone()), line);
        }
        let Ok(rules) = builder.build() else {
            return Ok(Self::Unreadable);
        };
        check()?;
        Ok(Self::Present(rules))
    }
}

impl<E: Extractor> Scanner<'_, E> {
    fn read_file_content(
        &mut self,
        directory: &File,
        name: &OsStr,
        relative_path: &Path,
    ) -> Result<(), Error<E::Error>> {
        if self.coverage.content_bytes == content::MAX_TOTAL_BYTES {
            self.mark(Completeness::Partial);
            return Ok(());
        }
        check_cancelled(self.cancel)?;
        let descriptor = match rustix::fs::openat(
            directory,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(descriptor) => descriptor,
            Err(rustix::io::Errno::NOENT | rustix::io::Errno::LOOP) => return Ok(()),
            Err(_) => {
                self.skip_unreadable();
                return Ok(());
            }
        };
        let mut file = File::from(descriptor);
        let Ok(metadata) = file.metadata() else {
            self.skip_unreadable();
            return Ok(());
        };
        if !metadata.is_file()
            || metadata.uid() != self.uid
            || metadata.len() > MAX_FILE_BYTES as u64
        {
            return Ok(());
        }
        let limit = MAX_FILE_BYTES.min(content::MAX_TOTAL_BYTES - self.coverage.content_bytes);
        let mut buf = Vec::with_capacity((metadata.len() as usize).min(limit));
        let mut chunk = [0u8; WORK_BYTES];
        while buf.len() < limit {
            check_cancelled(self.cancel)?;
            self.stop_if_late();
            if self.stopped {
                return Ok(());
            }
            let remaining = WORK_BYTES.min(limit - buf.len());
            let Ok(n) = file.read(&mut chunk[..remaining]) else {
                self.skip_unreadable();
                return Ok(());
            };
            if n == 0 {
                break;
            }
            self.coverage.content_bytes += n;
            if chunk[..n].contains(&0) {
                return Ok(());
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        if buf.len() == limit && !file.metadata().is_ok_and(|m| m.len() == limit as u64) {
            self.mark(Completeness::Partial);
            return Ok(());
        }
        let Ok(text) = std::str::from_utf8(&buf) else {
            return Ok(());
        };
        if text.contains("-----BEGIN ")
            && (text.contains("PRIVATE KEY-----") || text.contains("PRIVATE KEY BLOCK-----"))
        {
            return Ok(());
        }
        self.coverage.content_files += 1;
        if !self.content.ingest(relative_path, text, self.cancel) {
            return Err(Error::Cancelled);
        }
        Ok(())
    }

    fn input(&mut self, path: &Path, kind: SourceKind, text: &str) -> Result<(), Error<E::Error>> {
        check_cancelled(self.cancel)?;
        let result = self
            .extractor
            .extract(TextInput { kind, text }, MAX_CANDIDATES, self.cancel);
        check_cancelled(self.cancel)?;
        let spans = result.map_err(Error::Extractor)?;
        if spans.len() > MAX_CANDIDATES {
            return Err(Error::InvalidOutput);
        }
        let mut seen = HashSet::new();
        for span in &spans {
            check_cancelled(self.cancel)?;
            if span.start >= span.end || span.len() > 256 {
                return Err(Error::InvalidOutput);
            }
            let canonical = text.get(span.clone()).ok_or(Error::InvalidOutput)?;
            if !super::select::eligible(canonical) || !seen.insert(canonical) {
                return Err(Error::InvalidOutput);
            }
        }
        if spans.is_empty() {
            return Ok(());
        }
        let bytes = 512
            + 2 * path.as_os_str().len()
            + spans.iter().map(|span| 256 + 2 * span.len()).sum::<usize>();
        if !self.retain(bytes, spans.len()) {
            return Ok(());
        }
        let mut candidates = Vec::with_capacity(spans.len());
        for span in spans {
            check_cancelled(self.cancel)?;
            candidates.push(Candidate {
                canonical: text[span.clone()].to_owned(),
                span,
            });
        }
        self.sources.push(Source {
            relative_path: path.to_path_buf(),
            kind,
            candidates,
        });
        Ok(())
    }

    /// Whether a source of `bytes` holding `terms` names still fits.
    fn retain(&mut self, bytes: usize, terms: usize) -> bool {
        if self.term_count + terms > MAX_TERMS || !self.reserve(bytes) {
            self.stop();
            return false;
        }
        self.term_count += terms;
        true
    }

    /// Keeps `name` at its shallowest depth. Only a name not kept yet spends
    /// budget, so a repeated or ineligible name costs nothing.
    fn name_folder(&mut self, name: &str, path: &Path) -> bool {
        if !select::is_folder_name(name) {
            return true;
        }
        let depth = path.components().count();
        if let Some(shallowest) = self.folders.get_mut(name) {
            *shallowest = (*shallowest).min(depth);
            return true;
        }
        if !self.reserve(64 + 2 * name.len()) {
            return false;
        }
        self.folders.insert(name.to_owned(), depth);
        true
    }

    fn reserve(&mut self, bytes: usize) -> bool {
        if self.retained_bytes + bytes > MAX_SOURCE_BYTES {
            self.stop();
            return false;
        }
        self.retained_bytes += bytes;
        true
    }

    fn stop_if_late(&mut self) {
        if !self.stopped && self.deadline.expired() {
            self.stop();
            self.mark(Completeness::OutOfTime);
        }
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.mark(Completeness::Partial);
    }

    fn mark(&mut self, completeness: Completeness) {
        self.coverage.completeness = self.coverage.completeness.max(completeness);
    }

    /// Whether `folder` belongs to this project. A nested repo doesn't. Nor
    /// does a folder whose `.git` can't be looked up, since it may be a repo.
    fn is_own_folder(&mut self, parent: &File, folder: &Path) -> bool {
        match is_repo(parent, folder) {
            Ok(false) => true,
            Ok(true) => {
                self.coverage.repos += 1;
                false
            }
            Err(_) => {
                self.skip_unreadable();
                false
            }
        }
    }

    /// Whether the folder at `path`, below the root, is one no project
    /// takes in.
    fn is_forbidden(&mut self, path: &Path, dev: u64, ino: u64) -> bool {
        let forbidden = self.forbidden.contains(&self.root.join(path), dev, ino);
        if forbidden {
            self.coverage.forbidden += 1;
        }
        forbidden
    }

    fn is_forbidden_opened(&mut self, directory: &File, path: &Path) -> bool {
        match directory.metadata() {
            Ok(metadata) => self.is_forbidden(path, metadata.dev(), metadata.ino()),
            Err(_) => {
                self.skip_unreadable();
                true
            }
        }
    }

    fn skip_unreadable(&mut self) {
        self.coverage.unreadable += 1;
        self.mark(Completeness::Partial);
    }
}

#[allow(
    clippy::unnecessary_cast,
    reason = "`st_dev` is an `i32` on macOS and a `u64` on Linux. `MetadataExt::dev` casts it the same way"
)]
fn device(metadata: &rustix::fs::Stat) -> u64 {
    metadata.st_dev as u64
}

/// A name in NFC, the form dictation writes. A file system may store it
/// decomposed, as `e` followed by a combining accent.
fn composed(name: &str) -> String {
    name.nfc().collect()
}

/// The folders open along the last path listed. The walk visits siblings
/// one after another, so the next folder usually opens from its parent here
/// instead of from the root, and at most `MAX_DEPTH` handles stay open.
#[derive(Default)]
struct Opened {
    chain: Vec<(OsString, File)>,
}

impl Opened {
    fn open(&mut self, root: &File, path: &Path) -> io::Result<File> {
        let mut names = Vec::new();
        for component in path.components() {
            match component {
                Component::CurDir => {}
                Component::Normal(name) => names.push(name),
                _ => return Err(io::Error::other("invalid relative project path")),
            }
        }
        let shared = self
            .chain
            .iter()
            .zip(&names)
            .take_while(|((open, _), name)| open.as_os_str() == **name)
            .count();
        self.chain.truncate(shared);
        for name in &names[shared..] {
            let parent = self.chain.last().map_or(root, |(_, directory)| directory);
            let child = open_child_directory(parent, name)?;
            self.chain.push((name.to_os_string(), child));
        }
        self.chain
            .last()
            .map_or(root, |(_, directory)| directory)
            .try_clone()
    }
}

fn check_cancelled<E: std::error::Error + 'static>(cancel: &CancelToken) -> Result<(), Error<E>> {
    if cancel.is_cancelled() {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

pub(crate) fn open_directory(path: &Path) -> Result<File, io::Error> {
    if !path.is_absolute() {
        return Err(io::Error::other("expected an absolute directory"));
    }
    let root = rustix::fs::open(
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    open_beneath(&File::from(root), path.strip_prefix("/").unwrap_or(path))
}

/// Opens the directory at `path` under `root`, refusing a symlink at every step.
fn open_beneath(root: &File, path: &Path) -> Result<File, io::Error> {
    let mut current = root.try_clone()?;
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => current = open_child_directory(&current, name)?,
            _ => return Err(io::Error::other("invalid relative project path")),
        }
    }
    Ok(current)
}

fn open_child_directory(parent: &File, name: &OsStr) -> Result<File, io::Error> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    Ok(File::from(rustix::fs::openat(
        parent,
        name,
        flags,
        Mode::empty(),
    )?))
}

fn join_relative(scope: &Path, name: &OsStr) -> PathBuf {
    if scope == Path::new(".") {
        PathBuf::from(name)
    } else {
        scope.join(name)
    }
}

#[cfg(test)]
mod tests {
    use super::super::extract::LocalExtractor;
    use super::*;
    use std::fs;
    use std::ops::Range;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::Duration;

    /// A home folder above every test root, so no walk reaches it.
    fn outside() -> &'static Path {
        Path::new("/")
    }

    fn write(root: &Path, path: &str, contents: impl AsRef<[u8]>) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn scan_with<E: Extractor>(
        root: &Path,
        extractor: &mut E,
    ) -> Result<Discovery, Error<E::Error>> {
        super::scan(
            root,
            extractor,
            outside(),
            Mounts::load().unwrap(),
            Deadline::never(),
            &CancelToken::never(),
        )
    }

    fn scan(root: &Path) -> Discovery {
        super::scan(
            root,
            &mut LocalExtractor,
            outside(),
            Mounts::load().unwrap(),
            Deadline::never(),
            &CancelToken::never(),
        )
        .unwrap()
    }

    fn scan_with_home(
        root: &Path,
        home: &Path,
    ) -> Result<Discovery, Error<<LocalExtractor as Extractor>::Error>> {
        super::scan(
            root,
            &mut LocalExtractor,
            home,
            Mounts::load().unwrap(),
            Deadline::never(),
            &CancelToken::never(),
        )
    }

    fn paths(discovery: &Discovery) -> HashSet<&Path> {
        discovery
            .sources
            .iter()
            .map(|source| source.relative_path.as_path())
            .collect()
    }

    fn names(discovery: &Discovery) -> HashSet<&str> {
        discovery
            .sources
            .iter()
            .flat_map(|source| &source.candidates)
            .map(|candidate| candidate.canonical.as_str())
            .collect()
    }

    /// A sayable name per index: `item-aaaa.rs`, `item-aaab.rs`, …
    fn item(mut index: usize) -> String {
        let mut letters = [b'a'; 4];
        for letter in letters.iter_mut().rev() {
            *letter += (index % 26) as u8;
            index /= 26;
        }
        format!("item-{}.rs", std::str::from_utf8(&letters).unwrap())
    }

    #[derive(Default)]
    struct RecordingExtractor {
        inputs: Vec<(SourceKind, String)>,
    }

    impl Extractor for RecordingExtractor {
        type Error = io::Error;
        fn extract(
            &mut self,
            input: TextInput<'_>,
            _: usize,
            _: &CancelToken,
        ) -> Result<Vec<Range<usize>>, Self::Error> {
            self.inputs.push((input.kind, input.text.to_owned()));
            Ok(LocalExtractor
                .extract(input, MAX_CANDIDATES, &CancelToken::never())
                .unwrap())
        }
    }

    #[test]
    fn binary_reads_count_and_a_short_budget_never_indexes_a_file_prefix() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(root, "a.bin", [0; WORK_BYTES - 1]);
        let bytes = vec![0xff; MAX_FILE_BYTES];
        for index in 1..content::MAX_TOTAL_BYTES / MAX_FILE_BYTES {
            write(root, &format!("b{index}"), &bytes);
        }
        write(root, "c.md", "Try `Kokoro`.");
        let mut last = b"Try `Kokoro`.".to_vec();
        last.resize(MAX_FILE_BYTES, b' ');
        write(root, "d.md", last);

        let result = scan(root);
        assert_eq!(result.coverage.content_bytes, content::MAX_TOTAL_BYTES);
        assert_eq!(result.coverage.completeness, Completeness::Partial);
        assert!(!result.content_terms.iter().any(|term| term == "Kokoro"));
    }

    #[test]
    fn armored_keys_do_not_contribute_terms_under_unrecognized_filenames() {
        let temp = tempfile::tempdir().unwrap();
        for (file, label) in [
            ("one.asc", "PGP PRIVATE KEY BLOCK"),
            ("two.txt", "OPENSSH PRIVATE KEY"),
        ] {
            write(
                temp.path(),
                file,
                format!("-----BEGIN {label}-----\n`Kokoro`\n"),
            );
        }
        let result = scan(temp.path());
        assert_eq!(result.coverage.content_files, 0);
        assert!(result.content_terms.is_empty());
    }

    #[test]
    fn file_contents_never_yield_names() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), "notes.txt", "Use ledger-api and URLSession.\n");
        let result = scan(temp.path());
        assert!(names(&result).contains("notes.txt"));
        assert!(!names(&result).contains("ledger-api"));
        assert_eq!(result.coverage.completeness, Completeness::Whole);
    }

    #[test]
    fn a_gitignore_above_the_selected_folder_does_not_apply() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), ".gitignore", "*\n");
        let root = temp.path().join("selected");
        write(&root, "target/generated.txt", "");

        let found = scan(&root);

        assert!(paths(&found).contains(Path::new("target/generated.txt")));
    }

    #[test]
    fn gitignore_prunes_subtrees_by_anchor_negation_and_nesting() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for path in [
            "target/generated.txt",
            "keep.txt",
            "drop.txt",
            "root-only.rs",
            "src/root-only.rs",
            "src/inside.txt",
            "src/blocked/escape.txt",
            "other/inside.txt",
        ] {
            write(root, path, "");
        }
        write(
            root,
            ".gitignore",
            "target/\n*.txt\n!keep.txt\n/root-only.rs\n",
        );
        write(
            root,
            "src/.gitignore",
            "!inside.txt\nblocked/\n!blocked/escape.txt\n",
        );
        let mut deep = root.join("target");
        for _ in 0..=MAX_DEPTH {
            deep.push("nested");
        }
        fs::create_dir_all(deep).unwrap();

        let found = scan(root);

        assert_eq!(found.coverage.completeness, Completeness::Whole);
        let listed = paths(&found);
        for included in ["keep.txt", "src/inside.txt", "src/root-only.rs"] {
            assert!(listed.contains(Path::new(included)), "missing {included}");
        }
        for excluded in [
            "target",
            "target/generated.txt",
            "drop.txt",
            "root-only.rs",
            "src/blocked",
            "src/blocked/escape.txt",
            "other/inside.txt",
        ] {
            assert!(!listed.contains(Path::new(excluded)), "included {excluded}");
        }
    }

    #[test]
    fn unreadable_folders_and_ignore_files_skip_only_their_folder() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(root, "open-name.rs", "");
        write(root, "locked/locked-name.rs", "");
        write(
            root,
            "oversized/.gitignore",
            vec![b'a'; MAX_IGNORE_BYTES + 1],
        );
        write(root, "oversized/oversized-name.rs", "");
        fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
        let result = scan_with(root, &mut LocalExtractor);
        fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o700)).unwrap();
        let result = result.unwrap();
        let found = names(&result);
        assert!(found.contains("open-name.rs"));
        assert!(!found.contains("locked-name.rs"));
        assert!(!found.contains("oversized-name.rs"));
        assert_eq!(result.coverage.unreadable, 2);
        assert_eq!(result.coverage.completeness, Completeness::Partial);
    }

    #[test]
    fn a_folder_whose_git_cannot_be_checked_is_left_out() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(root, "open-name.rs", "");
        write(root, "locked-repo/.git/HEAD", "");
        fs::set_permissions(root.join("locked-repo"), fs::Permissions::from_mode(0o000)).unwrap();
        let result = scan_with(root, &mut LocalExtractor);
        fs::set_permissions(root.join("locked-repo"), fs::Permissions::from_mode(0o700)).unwrap();
        let result = result.unwrap();
        let found = names(&result);
        assert!(found.contains("open-name.rs"));
        assert!(!found.contains("locked-repo"));
        assert_eq!(result.coverage.unreadable, 1);
        assert_eq!(result.coverage.repos, 0);
    }

    #[test]
    fn a_gitignore_is_read_as_git_reads_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(root, ".gitignore", b"a[\n\xff\n*.log\n");
        write(root, "kept-name.rs", "");
        write(root, "dropped-name.log", "");
        write(root, "rules/ignore-all.txt", "*\n");
        write(root, "linked/linked-name.rs", "");
        symlink(
            root.join("rules/ignore-all.txt"),
            root.join("linked/.gitignore"),
        )
        .unwrap();
        let result = scan(root);
        let found = names(&result);
        assert!(found.contains("kept-name.rs"));
        assert!(!found.contains("dropped-name.log"));
        assert!(found.contains("linked-name.rs"));
        assert_eq!(result.coverage.completeness, Completeness::Whole);
    }

    #[test]
    fn only_names_it_can_type_are_kept_and_decomposed_ones_are_composed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(root, "Taxes 2025/Settlement letter.pdf", "");
        write(root, "cafe\u{301}-menu/README", "");
        let result = scan(root);
        assert_eq!(
            paths(&result),
            HashSet::from([Path::new("cafe\u{301}-menu")])
        );
        assert_eq!(names(&result), HashSet::from(["caf\u{e9}-menu"]));
    }

    #[test]
    fn a_folder_is_a_path_name_whatever_its_files_are_named() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(root, "tools/run", "");
        let folder_names = |discovery: &Discovery| {
            super::super::select::terms(
                &discovery.sources,
                &discovery.folders,
                &discovery.content_terms,
                &CancelToken::never(),
            )
            .unwrap()
            .folder_names
        };
        assert_eq!(folder_names(&scan(root)), ["tools"]);
        write(root, "tools/stub.rs", "");
        assert_eq!(folder_names(&scan(root)), ["tools"]);
    }

    #[test]
    fn a_scan_of_home_reads_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        write(&home, "private-home.rs", "");

        let result = scan_with_home(&home, &home);

        assert!(matches!(result, Err(Error::Forbidden)));
    }

    #[test]
    fn a_walk_never_enters_home() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        write(&root, "own-name.rs", "");
        write(&root, "home/private-name.rs", "");
        write(&root, "shared/tools/run", "");

        let result = scan_with_home(&root, &root.join("home")).unwrap();

        let found = names(&result);
        assert!(found.contains("own-name.rs"));
        assert!(!found.contains("home"));
        assert!(!found.contains("private-name.rs"));
        assert!(result.folders.contains_key("shared"));
        assert!(!result.folders.contains_key("home"));
        assert_eq!(result.coverage.forbidden, 1);
    }

    #[test]
    fn a_walk_counts_a_home_that_is_a_repo_as_forbidden() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        write(&root, "own-name.rs", "");
        write(&root, "home/.git/HEAD", "ref: refs/heads/main\n");

        let result = scan_with_home(&root, &root.join("home")).unwrap();

        assert!(names(&result).contains("own-name.rs"));
        assert_eq!(result.coverage.forbidden, 1);
        assert_eq!(result.coverage.repos, 0);
    }

    /// In a container, `/dev` is a volume root itself, and a scan refuses one,
    /// so the test picks a parent that isn't.
    #[test]
    fn a_walk_never_enters_a_volume_root() {
        let mounts = aria_platform::volume::Mounts::load().unwrap();
        let is_root = |path: &Path| mounts.is_mount_point(path);
        let pair = [
            ("/System/Volumes", "Data"),
            ("/dev", "pts"),
            ("/sys/fs", "cgroup"),
        ]
        .into_iter()
        .map(|(parent, mount)| (Path::new(parent), mount))
        .find(|(parent, mount)| is_root(&parent.join(mount)) && !is_root(parent));
        let Some((parent, mount)) = pair else {
            return;
        };

        let result = super::scan(
            parent,
            &mut LocalExtractor,
            outside(),
            Mounts::load().unwrap(),
            Deadline::after(Duration::from_secs(2)),
            &CancelToken::never(),
        )
        .unwrap();

        assert!(result.coverage.forbidden >= 1);
        assert!(
            !result
                .sources
                .iter()
                .any(|source| source.relative_path.starts_with(mount))
        );
        assert!(!result.folders.contains_key(mount));
    }

    /// A symlink sits where the volume is mounted. Reading the entry would
    /// show the symlink, so only a check made before reading skips it.
    #[test]
    fn a_walk_skips_a_mount_point_before_reading_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        write(&root, "own-name.rs", "");
        std::os::unix::fs::symlink("elsewhere", root.join("share")).unwrap();

        let result = super::scan(
            &root,
            &mut LocalExtractor,
            outside(),
            Mounts::from_network([root.join("share")]),
            Deadline::never(),
            &CancelToken::never(),
        )
        .unwrap();

        assert!(names(&result).contains("own-name.rs"));
        assert!(!names(&result).contains("share"));
        assert_eq!(result.coverage.forbidden, 1);
        assert_eq!(result.coverage.symlinks, 0);
    }

    #[test]
    fn nested_folders_with_a_git_folder_are_skipped() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(root, "own-name.rs", "");
        write(root, "nested-repo/.git/HEAD", "ref: refs/heads/main\n");
        write(root, "nested-repo/nested-name.rs", "");
        write(root, "nested-repo/tools/run", "");
        write(
            root,
            "linked-copy/.git",
            "gitdir: /elsewhere/.git/worktrees/copy\n",
        );
        write(root, "linked-copy/copied-name.rs", "");
        let result = scan(root);
        let found = names(&result);
        assert!(found.contains("own-name.rs"));
        assert!(!found.contains("nested-repo"));
        assert!(!found.contains("nested-name.rs"));
        assert!(!found.contains("linked-copy"));
        assert!(!found.contains("copied-name.rs"));
        assert!(result.folders.is_empty());
        assert_eq!(result.coverage.repos, 2);
        assert_eq!(result.coverage.completeness, Completeness::Whole);
    }

    #[test]
    fn symlink_names_are_taken_without_following_them() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), "elsewhere/inner-name.rs", "");
        let selected = temp.path().join("selected");
        fs::create_dir(&selected).unwrap();
        symlink(temp.path().join("elsewhere"), selected.join("linked-tree")).unwrap();
        symlink(
            temp.path().join("elsewhere/inner-name.rs"),
            selected.join("alias-name.rs"),
        )
        .unwrap();
        let result = scan(&selected);
        let found = names(&result);
        assert!(found.contains("linked-tree"));
        assert!(found.contains("alias-name.rs"));
        assert!(!found.contains("inner-name.rs"));
        assert_eq!(result.coverage.symlinks, 2);
    }

    #[test]
    fn hidden_entries_are_skipped_but_a_hidden_selected_folder_is_named() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(".selected");
        write(&root, ".hidden/secret-name.txt", "");
        write(&root, "binary.dat", b"\0\xff");
        let mut extractor = RecordingExtractor::default();
        let result = scan_with(&root, &mut extractor).unwrap();
        assert_eq!(result.coverage.hidden, 1);
        assert_eq!(
            extractor.inputs,
            [
                (SourceKind::DirectoryName, ".selected".into()),
                (SourceKind::FileName, "binary.dat".into()),
            ]
        );
    }

    #[test]
    fn a_scan_past_its_deadline_keeps_what_it_found() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("my-project");
        write(&root, "later-name.rs", "");
        let result = super::scan(
            &root,
            &mut LocalExtractor,
            outside(),
            Mounts::load().unwrap(),
            Deadline::after(Duration::ZERO),
            &CancelToken::never(),
        )
        .unwrap();
        assert_eq!(names(&result), HashSet::from(["my-project"]));
        assert_eq!(result.coverage.completeness, Completeness::OutOfTime);
    }

    #[test]
    fn a_deep_tree_keeps_its_shallow_names() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), "top-name.rs", "");
        let mut deep = temp.path().to_path_buf();
        for _ in 0..=MAX_DEPTH {
            deep.push("nested");
        }
        write(&deep, "deep-name.rs", "");
        let result = scan(temp.path());
        let found = names(&result);
        assert!(found.contains("top-name.rs"));
        assert!(!found.contains("deep-name.rs"));
        assert_eq!(result.coverage.completeness, Completeness::Partial);
    }

    #[test]
    fn a_wide_folder_ends_its_own_listing_only() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir(root.join("wide")).unwrap();
        for index in 0..=DIRECTORY_ENTRIES {
            fs::write(root.join("wide").join(item(index)), "").unwrap();
        }
        write(root, "zeta/after-name.rs", "");
        let result = scan(root);
        let paths = paths(&result);
        assert!(paths.contains(Path::new("zeta/after-name.rs")));
        assert_eq!(
            paths
                .iter()
                .filter(|path| path.parent() == Some(Path::new("wide")))
                .count(),
            DIRECTORY_ENTRIES
        );
        assert!(!paths.contains(Path::new("wide").join(item(DIRECTORY_ENTRIES)).as_path()));
        assert_eq!(result.coverage.completeness, Completeness::Partial);
    }

    #[test]
    fn the_entry_budget_keeps_shallow_names() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(root, "top-name.rs", "");
        write(root, "a/b/deep-name.rs", "");
        let folders = MAX_ENTRIES / DIRECTORY_ENTRIES + 1;
        for folder in 0..folders {
            let folder = root.join(format!("wide{folder}"));
            fs::create_dir(&folder).unwrap();
            for index in 0..DIRECTORY_ENTRIES {
                fs::write(folder.join(item(index)), "").unwrap();
            }
        }
        let result = scan(root);
        let found = names(&result);
        assert!(found.contains("top-name.rs"));
        assert!(!found.contains("deep-name.rs"));
        assert_eq!(result.coverage.entries, MAX_ENTRIES);
        assert_eq!(result.coverage.completeness, Completeness::Partial);
        let last = PathBuf::from(format!("wide{}", folders - 1)).join(item(0));
        assert!(paths(&result).contains(last.as_path()));
    }

    #[test]
    fn folders_spend_budget_only_on_new_eligible_names() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let prefix: PathBuf = ["a", "b", "c", "d"]
            .iter()
            .map(|letter| letter.repeat(220))
            .collect();
        let groups = 5;
        for group in 0..groups {
            for index in 0..3900 {
                let folder = root
                    .join(&prefix)
                    .join(format!("g{group}"))
                    .join(index.to_string());
                fs::create_dir_all(folder).unwrap();
            }
        }
        let last = prefix.join(format!("g{}", groups - 1)).join("zz-top.rs");
        write(root, last.to_str().unwrap(), "");

        let result = scan(root);

        assert!(names(&result).contains("zz-top.rs"));
        let mut folders: Vec<(&str, usize)> = result
            .folders
            .iter()
            .map(|(name, &depth)| (name.as_str(), depth))
            .collect();
        folders.sort_unstable_by_key(|&(_, depth)| depth);
        assert_eq!(folders.len(), 4 + 5);
        assert_eq!(folders[0], ("a".repeat(220).as_str(), 1));
        assert!(
            folders[4..]
                .iter()
                .all(|&(name, depth)| name.starts_with('g') && depth == 5)
        );
    }

    struct InvalidExtractor(Vec<Range<usize>>);
    impl Extractor for InvalidExtractor {
        type Error = io::Error;
        fn extract(
            &mut self,
            _: TextInput<'_>,
            _: usize,
            _: &CancelToken,
        ) -> Result<Vec<Range<usize>>, Self::Error> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn invalid_spans_counts_duplicates_and_ineligible_candidates_fail() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("é-Alpha");
        fs::create_dir(&root).unwrap();
        for spans in [
            std::iter::once(0..0).collect(),
            std::iter::once(0..999).collect(),
            std::iter::once(1..2).collect(),
            std::iter::once(3..8).collect(),
            vec![0..8, 0..8],
            vec![0..8; MAX_CANDIDATES + 1],
        ] {
            let result = scan_with(&root, &mut InvalidExtractor(spans));
            assert!(matches!(result, Err(Error::InvalidOutput)));
        }
    }

    struct MutatingExtractor(PathBuf);
    impl Extractor for MutatingExtractor {
        type Error = io::Error;
        fn extract(
            &mut self,
            input: TextInput<'_>,
            limit: usize,
            cancel: &CancelToken,
        ) -> Result<Vec<Range<usize>>, Self::Error> {
            if self.0.exists() {
                fs::remove_file(&self.0)?;
            }
            Ok(LocalExtractor.extract(input, limit, cancel).unwrap())
        }
    }

    #[test]
    fn a_change_during_the_walk_does_not_stop_it() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), "a-first.rs", "");
        write(temp.path(), "z-gone.rs", "");
        let result = scan_with(
            temp.path(),
            &mut MutatingExtractor(temp.path().join("z-gone.rs")),
        )
        .unwrap();
        let paths = paths(&result);
        assert!(paths.contains(Path::new("a-first.rs")));
        assert!(!paths.contains(Path::new("z-gone.rs")));
    }

    /// Turns `folder` into a checkout as the walk reads its name, after the
    /// walk checked it for a repo and before it lists it.
    struct CheckoutExtractor(PathBuf);
    impl Extractor for CheckoutExtractor {
        type Error = io::Error;
        fn extract(
            &mut self,
            input: TextInput<'_>,
            limit: usize,
            cancel: &CancelToken,
        ) -> Result<Vec<Range<usize>>, Self::Error> {
            if self.0.file_name().and_then(OsStr::to_str) == Some(input.text) {
                fs::create_dir(self.0.join(".git"))?;
            }
            Ok(LocalExtractor.extract(input, limit, cancel).unwrap())
        }
    }

    #[test]
    fn a_folder_that_becomes_a_repo_after_queueing_is_not_listed() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), "the-project/clone-only.rs", "");
        let result = scan_with(
            temp.path(),
            &mut CheckoutExtractor(temp.path().join("the-project")),
        )
        .unwrap();
        assert!(!names(&result).contains("clone-only.rs"));
        assert_eq!(result.coverage.repos, 1);
    }

    #[test]
    fn a_cancelled_scan_fails() {
        let temp = tempfile::tempdir().unwrap();
        let cancel = CancelToken::new();
        cancel.cancel();

        assert!(matches!(
            super::scan(
                temp.path(),
                &mut RecordingExtractor::default(),
                outside(),
                Mounts::load().unwrap(),
                Deadline::never(),
                &cancel
            ),
            Err(Error::Cancelled)
        ));
    }

    #[test]
    fn a_symlink_or_parent_step_is_never_opened() {
        let temp = tempfile::tempdir().unwrap();
        let nested = temp.path().join("nested");
        fs::create_dir(&nested).unwrap();
        let directory = open_directory(&temp.path().canonicalize().unwrap()).unwrap();
        symlink(&nested, temp.path().join("link")).unwrap();
        assert!(open_child_directory(&directory, OsStr::new("link")).is_err());
        assert!(open_beneath(&directory, Path::new("link")).is_err());
        assert!(open_beneath(&directory, Path::new("../outside")).is_err());
    }

    #[test]
    fn safe_config_dotfolders_are_indexed_while_secrets_binaries_and_oversized_files_are_excluded()
    {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(root, ".github/workflows/release.yml", "jobs: [parakeet-rs]");
        write(root, ".cargo/config.toml", "alias = 'parakeet-rs'");
        write(root, ".hidden/nope.yml", "SecretHiddenTerm");
        write(root, ".env", "EnvSecretToken EnvSecretToken");
        write(root, ".env.local", "EnvSecretToken");
        write(root, "cert.pem", "PemSecretToken");
        write(root, "backup.pem", "PemSecretToken");
        write(
            root,
            "src/a.rs",
            "pub struct SileroVad; // SingleFileSecret",
        );
        write(root, "docs/guide.md", "Use `SileroVad` and `Kokoro` here.");
        write(root, "src/b.rs", "fn run() { Kokoro::load(); }");
        fs::write(root.join("blob.dat"), b"\0BinarySecretTerm\0").unwrap();
        fs::write(root.join("blob2.dat"), b"\0BinarySecretTerm\0").unwrap();
        let big = "OversizedTerm ".repeat(12_000);
        write(root, "big1.txt", &big);
        write(root, "big2.txt", &big);

        let result = scan(root);
        let found_names = names(&result);
        assert!(found_names.contains("release.yml"), "{found_names:?}");
        assert!(found_names.contains("config.toml"), "{found_names:?}");
        assert!(!found_names.contains("nope.yml"), "{found_names:?}");

        assert!(
            result.content_terms.contains(&"SileroVad".to_owned()),
            "{:?}",
            result.content_terms
        );
        assert!(
            result.content_terms.contains(&"Kokoro".to_owned()),
            "{:?}",
            result.content_terms
        );
        assert!(
            result.content_terms.contains(&"parakeet-rs".to_owned()),
            "{:?}",
            result.content_terms
        );
        for excluded in [
            "EnvSecretToken",
            "PemSecretToken",
            "SingleFileSecret",
            "BinarySecretTerm",
            "OversizedTerm",
            "SecretHiddenTerm",
        ] {
            assert!(
                !result.content_terms.iter().any(|t| t == excluded),
                "{excluded} leaked into {:?}",
                result.content_terms
            );
        }
    }
}
