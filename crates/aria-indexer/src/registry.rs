use super::finder::{FinderThread, LOOKUP_BUDGET, ProjectFinder};
use super::names::{Lists, ProjectNames, ScanError};
use super::project::{self, Identity, Project, ProjectResolver, ProjectRoot};
use super::{
    Activity, Completeness, Failure, List, MatchError, PersonalRules, Status, VocabularyMatcher,
    branches,
    collection::{self, Collector},
    dictionary::{AddWordOutcome, Dictionary, DictionaryError, RemoveWordOutcome, Stamp},
    discover::LocalCollector,
    extract::LocalExtractor,
    select,
};
use aria_kit::cancel::{CancelToken, Deadline};
use aria_platform::sqlite::{AtRest, AtRestError};
use aria_primitives::Cause;
use aria_primitives::error_chain;
use aria_primitives::thread::lower_scheduling_class;
use aria_settings::rpc::RpcErrorCode;
use aria_settings::{Directory, SettingsStore};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Projects the registry holds (K2).
const MAX_PROJECTS: usize = 64;
/// Folders whose first build the registry remembers past a forget: every
/// list and group it can hold, twice over.
const MAX_FIRST_BUILDS: usize = 4 * MAX_PROJECTS;
/// Scans waiting or running (K2). A full queue drops the one queued first.
const MAX_QUEUED_SCANS: usize = 64;
// A group's press holds and queues the group and every member at once, so
// a smaller bound would drop the group's own parts (P4a, S6).
const _: () = assert!(MAX_PROJECTS > project::MAX_MEMBERS);
const _: () = assert!(MAX_QUEUED_SCANS > project::MAX_MEMBERS);
// Each held list and group keeps its record, so some record is always free
// to drop.
const _: () = assert!(MAX_FIRST_BUILDS > 2 * MAX_PROJECTS);
const REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const WORKER_POLL: Duration = Duration::from_millis(20);
/// How often an idle worker checks the personal sources for a save, as the
/// settings file is checked.
const SOURCES_POLL: Duration = Duration::from_secs(1);
/// How long a read of memory's pairs that failed waits to be tried again,
/// doubling each time it fails, up to the most.
const PAIRS_RETRY: Duration = Duration::from_secs(1);
const MAX_PAIRS_RETRY: Duration = Duration::from_secs(60);
const LIVE_BYTES: usize = 128 * 1024 * 1024;
const REFRESH_BUDGET: Duration = Duration::from_secs(2);
// The scan stops here, leaving the rest of the refresh budget for selection
// and compilation.
const SCAN_BUDGET: Duration = Duration::from_secs(1);

type Reply = mpsc::Sender<Result<Status, Error>>;

/// A request waiting on a refresh, and the project its reply reports on.
struct Requester {
    project: Project,
    reply: Reply,
}
type Key = Box<dyn Fn() -> Result<Arc<AtRest>, AtRestError> + Send>;
type Learned = Box<dyn Fn(&AtRest, &CancelToken) -> Result<Vec<(String, String)>, Cause> + Send>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("vocabulary worker is busy")]
    Busy,
    #[error("vocabulary request was cancelled")]
    Cancelled,
    #[error("vocabulary worker is unavailable")]
    Unavailable(#[source] Option<Cause>),
    #[error("vocabulary exceeds its resource limit")]
    TooLarge,
    #[error("vocabulary refresh requires a persistent daemon")]
    Unsupported,
    #[error("select a vocabulary directory first")]
    NoDirectory,
    #[error("that folder belongs to no project")]
    NoProject,
    #[error("the folder's project lookup failed")]
    Resolve(#[source] project::Error),
    #[error(transparent)]
    InvalidWord(DictionaryError),
}

impl Error {
    fn unavailable(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Unavailable(Some(Box::new(error)))
    }
}

impl From<&Error> for RpcErrorCode {
    fn from(error: &Error) -> Self {
        match error {
            Error::Busy => Self::Busy,
            Error::Cancelled => Self::Cancelled,
            Error::Unavailable(_) => Self::Internal,
            Error::Unsupported => Self::Unsupported,
            Error::TooLarge => Self::PayloadTooLarge,
            Error::NoDirectory | Error::NoProject | Error::InvalidWord(_) => Self::InvalidRequest,
            Error::Resolve(error) => match error {
                project::Error::Cancelled => Self::Cancelled,
                project::Error::OutOfTime => Self::Busy,
                project::Error::NotAFolder => Self::InvalidRequest,
                project::Error::Unreadable(_) => Self::Internal,
            },
        }
    }
}

impl From<DictionaryError> for Error {
    fn from(error: DictionaryError) -> Self {
        match error {
            DictionaryError::InvalidWord => Self::InvalidWord(error),
            DictionaryError::TooLarge => Self::TooLarge,
            DictionaryError::Changed => Self::Busy,
            DictionaryError::Io(_) | DictionaryError::InvalidFile => Self::unavailable(error),
        }
    }
}

impl<E: std::error::Error + Send + Sync + 'static> From<collection::Error<E>> for Error {
    fn from(error: collection::Error<E>) -> Self {
        match error {
            collection::Error::Cancelled => Self::Busy,
            error => Self::unavailable(error),
        }
    }
}

impl From<branches::Error> for Error {
    fn from(error: branches::Error) -> Self {
        match error {
            branches::Error::Cancelled => Self::Busy,
        }
    }
}

impl From<select::Error> for Error {
    fn from(error: select::Error) -> Self {
        tracing::debug!(%error, "vocabulary selection stopped");
        match error {
            select::Error::Cancelled => Self::Busy,
            _ => Self::TooLarge,
        }
    }
}

impl<E: std::error::Error + Send + Sync + 'static> From<ScanError<E>> for Error {
    fn from(error: ScanError<E>) -> Self {
        match error {
            ScanError::Collection(error) => error.into(),
            ScanError::Selection(error) => error.into(),
            ScanError::Branches(error) => error.into(),
            ScanError::RootChanged => Self::Unavailable(None),
            ScanError::Unreadable(error) => Self::unavailable(error),
        }
    }
}

impl From<MatchError> for Error {
    fn from(error: MatchError) -> Self {
        match error {
            MatchError::TooLarge => Self::TooLarge,
            MatchError::Cancelled => Self::Busy,
            MatchError::InvalidName => Self::Unavailable(None),
        }
    }
}

/// A compiled list and what status reports about it.
#[derive(Clone)]
struct Prepared {
    names: ProjectNames,
    matcher: Arc<VocabularyMatcher>,
}

/// The list dictation uses for a project.
struct Live {
    prepared: Prepared,
    /// The personal rules revision it was compiled with.
    personal_revision: u64,
    /// Moves on only when a scan gives other names, so an unchanged rescan
    /// leaves every group matcher holding them current.
    revision: u64,
    /// The generation it was built at, and the one its project's first
    /// names were built at.
    built: u64,
    born: u64,
}

/// The registry as a press found it when it started. Names built later
/// reach it only as its project's first names (U1a).
#[derive(Clone, Copy)]
pub(crate) struct Since {
    generation: u64,
    personal_revision: u64,
}

impl Since {
    /// `dropped` is the generation the registry last dropped a first-build
    /// record at. A press older than it can't tell a first build from a
    /// rebuild, so it takes neither.
    fn admits(self, personal_revision: u64, built: u64, born: u64, dropped: u64) -> bool {
        personal_revision == self.personal_revision
            && (built <= self.generation || (built == born && self.generation >= dropped))
    }

    fn admits_live(self, live: &Live, dropped: u64) -> bool {
        self.admits(live.personal_revision, live.built, live.born, dropped)
    }
}

impl Live {
    fn list(&self, personal_revision: u64) -> List {
        List {
            terms: self.prepared.matcher.term_count(),
            found: self.prepared.names.found(),
            completeness: self.prepared.names.completeness(),
            is_stale: self.personal_revision != personal_revision,
        }
    }
}

struct Entry {
    live: Option<Live>,
    /// How its last refresh or recompile failed, if it did. Whether one runs
    /// now is `pending`'s to say.
    failure: Option<Failure>,
    used: Instant,
}

/// A group a press used: its members then, its matcher, and its last
/// failed build. Its own names are an entry like any project's.
struct Group {
    members: Vec<ProjectRoot>,
    /// The last press in it. Its matcher counts as used then (K2, K3).
    used: Instant,
    matcher: Option<GroupMatcher>,
    failed: Option<BuildFailure>,
    /// The generation its first matcher was built at.
    born: Option<u64>,
}

impl Group {
    fn has_part(&self, group: &ProjectRoot, root: &ProjectRoot) -> bool {
        root == group || self.members.contains(root)
    }
}

/// The parts a build took, each at its names revision, and the personal
/// rules it ran under.
struct Parts {
    /// In the order the group admits them.
    parts: Vec<(ProjectRoot, u64)>,
    personal_revision: u64,
}

impl Parts {
    /// Whether these are exactly `ready`, under `personal_revision`.
    fn are(&self, ready: &[(ProjectRoot, u64)], personal_revision: u64) -> bool {
        self.personal_revision == personal_revision
            && self.parts.len() == ready.len()
            && ready.iter().all(|part| self.parts.contains(part))
    }
}

/// One matcher for a group's ready parts (U2a).
struct GroupMatcher {
    /// Each part ready when it was built.
    from: Parts,
    held: Held,
    /// When its budget cut the build short, if it did. It builds again
    /// `REFRESH_INTERVAL` later, since a quieter machine may fit more.
    cut: Option<Instant>,
    built: u64,
    born: u64,
}

/// A group build that failed. The group builds again only once its ready
/// parts or the personal rules differ from these, or, for one short of
/// room, after `REFRESH_INTERVAL`: room depends on what other presses hold
/// (K3).
struct BuildFailure {
    from: Parts,
    failure: Failure,
    at: Instant,
}

impl BuildFailure {
    fn holds_off(&self) -> bool {
        self.failure != Failure::Limit || self.at.elapsed() < REFRESH_INTERVAL
    }
}

/// Which of a group matcher's parts it holds: the first ones, as many as fit
/// one matcher (U2c).
enum Held {
    /// Only the first part fits, so the group serves that part's own matcher.
    First,
    Parts {
        count: usize,
        matcher: Arc<VocabularyMatcher>,
    },
}

impl GroupMatcher {
    fn held(&self) -> &[(ProjectRoot, u64)] {
        let count = match &self.held {
            Held::First => 1,
            Held::Parts { count, .. } => *count,
        };
        &self.from.parts[..count]
    }

    fn holds(&self, root: &ProjectRoot) -> bool {
        self.held().iter().any(|(part, _)| part == root)
    }

    fn is_partial(&self) -> bool {
        self.held().len() < self.from.parts.len()
    }

    fn builds_again(&self) -> bool {
        self.cut.is_some_and(|at| at.elapsed() >= REFRESH_INTERVAL)
    }
}

/// What one group build made, and when its budget cut it short, if it did.
struct Fitted {
    held: Held,
    cut: Option<Instant>,
}

/// What dropping names takes with it. It drops once the lock is let go.
#[derive(Default)]
struct Removed {
    _entry: Option<Entry>,
    lists: Vec<Live>,
    matchers: Vec<GroupMatcher>,
}

impl Removed {
    fn is_empty(&self) -> bool {
        self._entry.is_none() && self.lists.is_empty() && self.matchers.is_empty()
    }
}

/// What a press uses: a matcher, and the parts whose names it holds.
struct Serving {
    matcher: Arc<VocabularyMatcher>,
    parts: Vec<ProjectRoot>,
    /// Whether the group has ready parts the matcher leaves out (U2c).
    is_partial: bool,
}

/// A group's ready parts, read under the lock for a build outside it.
struct Offer {
    personal_revision: u64,
    /// In the order the group admits them.
    parts: Vec<OfferedPart>,
    /// How many parts the group's matcher from these parts holds, so a
    /// retry starts past them.
    held: usize,
}

impl Offer {
    fn tried(&self) -> Parts {
        Parts {
            parts: self
                .parts
                .iter()
                .map(|part| (part.root.clone(), part.revision))
                .collect(),
            personal_revision: self.personal_revision,
        }
    }
}

struct OfferedPart {
    root: ProjectRoot,
    revision: u64,
    names: ProjectNames,
}

/// How a group's build ended.
#[derive(Debug, PartialEq, Eq)]
enum Combined {
    Published,
    /// A part or the personal rules moved on during the build, so it was
    /// dropped.
    Stale,
    /// Its matcher is already built from the parts ready now, or fewer than
    /// two are ready.
    Unchanged,
}

/// A scan in the queue. `None` is personal words only.
struct Queued {
    cancel: Arc<AtomicBool>,
    /// The worker takes the oldest first, and a full queue drops it.
    order: u64,
    turn: Turn,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Turn {
    /// Waits for the worker to take it. A full queue may drop it.
    Waiting,
    /// The worker holds it: a request sent it, or the worker took it from
    /// the queue.
    Taken,
}

/// What a folder's first build made.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Built {
    List,
    Group,
}

struct Registry {
    entries: HashMap<ProjectRoot, Entry>,
    pending: HashMap<Option<ProjectRoot>, Queued>,
    next_order: u64,
    last_attempt: HashMap<Option<ProjectRoot>, Instant>,
    groups: HashMap<ProjectRoot, Group>,
    /// Groups whose matcher waits for a build, or is being built. The worker
    /// builds them once no scan waits.
    marked: HashMap<ProjectRoot, Queued>,
    next_revision: u64,
    /// Moves on with every list or group matcher built.
    generation: u64,
    /// The generation of each folder's first list or group matcher. It
    /// outlives a forget or a drop, so names rebuilt during a press never
    /// count as its project's first (U1a). Keyed by identity, so no path
    /// outlives a forget.
    first_builds: HashMap<(Identity, Built), u64>,
    /// The generation it last dropped one of `first_builds` at.
    dropped_first_build: u64,
    personal: Arc<VocabularyMatcher>,
    personal_revision: u64,
    /// The worker's own copy of the personal rules, which no matcher in
    /// `live` counts.
    personal_bytes: usize,
    live: Vec<(Weak<VocabularyMatcher>, usize)>,
    /// Counted apart from `live`: a recompiled list keeps its names while
    /// recordings may still hold the matcher it replaced.
    live_lists: Vec<(Weak<Lists>, usize)>,
    retired: Vec<Removed>,
}

impl Registry {
    /// Counts `matcher` once, however many lists hold it.
    fn track(&mut self, matcher: &Arc<VocabularyMatcher>) {
        self.live
            .retain(|(snapshot, _)| snapshot.strong_count() != 0);
        let snapshot = Arc::downgrade(matcher);
        if !self.live.iter().any(|(live, _)| live.ptr_eq(&snapshot)) {
            self.live.push((snapshot, matcher.estimated_bytes()));
        }
    }

    /// The project's matcher, when its live list gives the same names under
    /// the current personal rules, so a rescan needs no build.
    fn matcher_for(
        &self,
        root: &ProjectRoot,
        names: &ProjectNames,
    ) -> Option<Arc<VocabularyMatcher>> {
        let live = self.entries.get(root)?.live.as_ref()?;
        (live.personal_revision == self.personal_revision
            && live.prepared.names.gives_same_names(names))
        .then(|| Arc::clone(&live.prepared.matcher))
    }

    /// Counts `lists` once, however many entries hold them.
    fn track_lists(&mut self, lists: &Arc<Lists>) {
        self.live_lists
            .retain(|(lists, _)| lists.strong_count() != 0);
        if self.added_by_lists(lists) != 0 {
            self.live_lists
                .push((Arc::downgrade(lists), lists.estimated_bytes()));
        }
    }

    /// The bytes `lists` add once published: none when an entry already
    /// holds them.
    fn added_by_lists(&self, lists: &Arc<Lists>) -> usize {
        let held = Arc::downgrade(lists);
        if self.live_lists.iter().any(|(live, _)| live.ptr_eq(&held)) {
            0
        } else {
            lists.estimated_bytes()
        }
    }

    /// The project's entry while `from` is still its list and no refresh or
    /// removal has taken the project over.
    fn untouched(
        &mut self,
        root: &ProjectRoot,
        from: &Arc<VocabularyMatcher>,
    ) -> Option<&mut Entry> {
        if self.pending.contains_key(&Some(root.clone())) {
            return None;
        }
        self.entries.get_mut(root).filter(|entry| {
            entry
                .live
                .as_ref()
                .is_some_and(|live| Arc::ptr_eq(&live.prepared.matcher, from))
        })
    }

    fn live_bytes(&mut self) -> usize {
        self.live
            .retain(|(snapshot, _)| snapshot.strong_count() != 0);
        self.live_lists
            .retain(|(lists, _)| lists.strong_count() != 0);
        self.live.iter().map(|(_, bytes)| bytes).sum::<usize>()
            + self
                .live_lists
                .iter()
                .map(|(_, bytes)| bytes)
                .sum::<usize>()
    }

    /// What K3 counts: every live matcher and list, and the worker's rules.
    fn used(&mut self) -> usize {
        self.personal_bytes + self.live_bytes()
    }

    /// The bytes `matcher` adds once published: none when a list or group
    /// already holds it.
    fn added_by(&self, matcher: &Arc<VocabularyMatcher>) -> usize {
        let held = Arc::downgrade(matcher);
        if self.live.iter().any(|(live, _)| live.ptr_eq(&held)) {
            0
        } else {
            matcher.estimated_bytes()
        }
    }

    /// The bytes freeing `matcher` would give back: none while a press, or
    /// anything else, holds it besides the registry.
    fn freed_by(matcher: &Arc<VocabularyMatcher>) -> usize {
        if Arc::strong_count(matcher) == 1 {
            matcher.estimated_bytes()
        } else {
            0
        }
    }

    /// The bytes freeing `lists` would give back: none while a group build
    /// holds them too.
    fn freed_lists(lists: &Arc<Lists>) -> usize {
        if Arc::strong_count(lists) == 1 {
            lists.estimated_bytes()
        } else {
            0
        }
    }

    /// The bytes taking out `live` would give back: its matcher and its
    /// names. None while a press holds its matcher, since a list a press
    /// uses never goes (K3).
    fn reclaimable(live: &Live) -> usize {
        match Self::freed_by(&live.prepared.matcher) {
            0 => 0,
            matcher => matcher + Self::freed_lists(live.prepared.names.lists()),
        }
    }

    /// The matcher a group serves on its own, while only the registry holds
    /// it.
    fn evictable_group(group: &Group) -> Option<&Arc<VocabularyMatcher>> {
        match group.matcher.as_ref().map(|matcher| &matcher.held) {
            Some(Held::Parts { matcher, .. }) if Arc::strong_count(matcher) == 1 => Some(matcher),
            _ => None,
        }
    }

    /// The bytes making room could free: every group matcher and list no
    /// press holds, but those `protected` names.
    fn evictable(&self, protected: &[ProjectRoot]) -> usize {
        let groups = self
            .groups
            .iter()
            .filter(|(root, _)| !protected.contains(root))
            .filter_map(|(_, group)| Self::evictable_group(group))
            .map(|matcher| matcher.estimated_bytes());
        let lists = self
            .entries
            .iter()
            .filter(|(root, _)| !protected.contains(root))
            .filter_map(|(_, entry)| entry.live.as_ref())
            .map(Self::reclaimable);
        groups.chain(lists).sum()
    }

    /// The most one more matcher may take, once room is made: what K3 leaves
    /// beside everything that stays, counting `releasing` as gone.
    fn room(&mut self, releasing: usize, protected: &[ProjectRoot]) -> usize {
        let staying = self
            .used()
            .saturating_sub(releasing)
            .saturating_sub(self.evictable(protected));
        LIVE_BYTES.saturating_sub(staying)
    }

    /// Makes room for `bytes` more, counting `releasing` as gone, by taking
    /// out what was used longest ago: a group's matcher or a project's list,
    /// never one a press holds or one `protected` names (K3). It takes
    /// nothing when even all of that would leave too little, and is
    /// `TooLarge` unless `bytes` fits once it is done. What it takes comes
    /// back, to drop once the lock is let go.
    fn make_room_for(
        &mut self,
        bytes: usize,
        releasing: usize,
        protected: &[ProjectRoot],
    ) -> Result<Removed, Error> {
        if bytes > self.room(releasing, protected) {
            return Err(Error::TooLarge);
        }
        let mut removed = Removed::default();
        let mut used = self.used().saturating_sub(releasing);
        while !fits(used, bytes) {
            let oldest_group = self
                .groups
                .iter()
                .filter(|(root, group)| {
                    !protected.contains(root) && Self::evictable_group(group).is_some()
                })
                .min_by_key(|(_, group)| group.used)
                .map(|(root, group)| (group.used, root.clone()));
            let oldest_entry = self
                .entries
                .iter()
                .filter(|(root, entry)| {
                    !protected.contains(root)
                        && entry
                            .live
                            .as_ref()
                            .is_some_and(|live| Self::reclaimable(live) > 0)
                })
                .min_by_key(|(_, entry)| entry.used)
                .map(|(root, entry)| (entry.used, root.clone()));
            // On a tie the group's matcher goes, since it costs a build to
            // replace and a list costs a scan.
            let oldest_group = oldest_group.filter(|(group_used, _)| {
                oldest_entry
                    .as_ref()
                    .is_none_or(|(entry_used, _)| group_used <= entry_used)
            });
            let freed = if let Some((_, root)) = oldest_group {
                self.take_group_matcher(&root, &mut removed)
            } else if let Some((_, root)) = oldest_entry {
                self.evict_list(&root, &mut removed)
            } else {
                break;
            };
            used = used.saturating_sub(freed);
        }
        if !fits(used, bytes) {
            self.retired.push(removed);
            return Err(Error::TooLarge);
        }
        Ok(removed)
    }

    /// What replacing the group's matcher gives back.
    fn releasing_group(&self, root: &ProjectRoot) -> usize {
        self.groups
            .get(root)
            .and_then(Self::evictable_group)
            .map_or(0, |matcher| matcher.estimated_bytes())
    }

    fn take_group_matcher(&mut self, root: &ProjectRoot, removed: &mut Removed) -> usize {
        let Some(matcher) = self
            .groups
            .get_mut(root)
            .and_then(|group| group.matcher.take())
        else {
            return 0;
        };
        let freed = match &matcher.held {
            Held::Parts { matcher, .. } => Self::freed_by(matcher),
            Held::First => 0,
        };
        removed.matchers.push(matcher);
        freed
    }

    /// Takes out `root`'s list, and every group matcher holding it. Its
    /// entry stays, to report the eviction.
    fn evict_list(&mut self, root: &ProjectRoot, removed: &mut Removed) -> usize {
        let Some(live) = self.entries.get_mut(root).and_then(|entry| {
            entry.failure = Some(Failure::Evicted);
            entry.live.take()
        }) else {
            return 0;
        };
        let mut freed = Self::reclaimable(&live);
        removed.lists.push(live);
        for matcher in self.retire_matchers_holding(root) {
            if let Held::Parts { matcher, .. } = &matcher.held {
                freed += Self::freed_by(matcher);
            }
            removed.matchers.push(matcher);
        }
        self.last_attempt.remove(&Some(root.clone()));
        freed
    }

    /// A group refreshes while any part's scan waits or runs, or while its
    /// matcher waits for a build.
    fn status(&self, project: &Project) -> Status {
        let root = project.root();
        let entry = self.entries.get(root);
        let scanning = std::iter::once(root)
            .chain(project.members())
            .any(|part| self.pending.contains_key(&Some(part.clone())));
        let activity = if scanning || self.marked.contains_key(root) {
            Activity::Refreshing
        } else {
            entry
                .and_then(|entry| entry.failure)
                .map_or(Activity::Idle, Activity::Failed)
        };
        // A group reports the matcher its presses use, and its build's
        // failure on the parts ready now (U2c).
        let activity = match (activity, self.group_failure(root)) {
            (Activity::Idle, Some(failure)) => Activity::Failed(failure),
            (activity, _) => activity,
        };
        let matcher = self
            .groups
            .get(root)
            .and_then(|group| group.matcher.as_ref());
        // With nothing ready, a list stale under new rules still reports.
        let list = match self.serving(root, project.members(), matcher, self.since()) {
            Some(serving) => Some(self.list(&serving)),
            None => entry
                .and_then(|entry| entry.live.as_ref())
                .map(|live| live.list(self.personal_revision)),
        };
        Status::Folder {
            project_root: Some(root.as_path().to_path_buf()),
            list,
            activity,
        }
    }

    fn group_failure(&self, root: &ProjectRoot) -> Option<Failure> {
        let group = self.groups.get(root)?;
        let failed = group.failed.as_ref()?;
        let ready = self.ready_parts(root, group);
        failed
            .from
            .are(&ready, self.personal_revision)
            .then_some(failed.failure)
    }

    fn new_revision(&mut self) -> u64 {
        self.next_revision += 1;
        self.next_revision
    }

    fn new_generation(&mut self) -> u64 {
        self.generation += 1;
        self.generation
    }

    /// The generation `root`'s first `kind` was built at, remembering
    /// `built` when this is it.
    fn born(&mut self, root: &ProjectRoot, kind: Built, built: u64) -> u64 {
        let key = (root.identity(), kind);
        if let Some(&born) = self.first_builds.get(&key) {
            return born;
        }
        if self.first_builds.len() >= MAX_FIRST_BUILDS {
            // A folder it still holds keeps its record, so a forget and
            // rebuild during a press still reads as a rebuild (U1a).
            let held: HashSet<(Identity, Built)> = self
                .entries
                .keys()
                .map(|root| (root.identity(), Built::List))
                .chain(
                    self.groups
                        .keys()
                        .map(|root| (root.identity(), Built::Group)),
                )
                .collect();
            if let Some(oldest) = self
                .first_builds
                .iter()
                .filter(|(key, _)| !held.contains(key))
                .min_by_key(|(_, born)| **born)
                .map(|(key, _)| *key)
            {
                self.first_builds.remove(&oldest);
                self.dropped_first_build = self.generation;
            }
        }
        self.first_builds.insert(key, built);
        built
    }

    fn since(&self) -> Since {
        Since {
            generation: self.generation,
            personal_revision: self.personal_revision,
        }
    }

    /// Whether a press that started at `since` may use `matcher`: it, and
    /// every part it holds, built as `since` admits.
    fn admits_group(&self, matcher: &GroupMatcher, since: Since) -> bool {
        since.admits(
            matcher.from.personal_revision,
            matcher.built,
            matcher.born,
            self.dropped_first_build,
        ) && matcher.held().iter().all(|(part, _)| {
            self.ready(part)
                .is_some_and(|live| since.admits_live(live, self.dropped_first_build))
        })
    }

    /// A part's names revision, while the registry holds its names.
    fn revision(&self, root: &ProjectRoot) -> Option<u64> {
        self.entries
            .get(root)?
            .live
            .as_ref()
            .map(|live| live.revision)
    }

    /// A part's list, while its own matcher is built under the current
    /// personal rules.
    fn ready(&self, root: &ProjectRoot) -> Option<&Live> {
        self.entries
            .get(root)?
            .live
            .as_ref()
            .filter(|live| live.personal_revision == self.personal_revision)
    }

    /// The group's parts ready now, its own names first.
    fn ready_parts(&self, root: &ProjectRoot, group: &Group) -> Vec<(ProjectRoot, u64)> {
        std::iter::once(root)
            .chain(&group.members)
            .filter_map(|part| self.ready(part).map(|live| (part.clone(), live.revision)))
            .collect()
    }

    /// Whether every part `matcher` holds is still one of the group's
    /// `members` or its own, at the revision it was built from, under the
    /// same personal rules (U2b).
    fn is_current(
        &self,
        root: &ProjectRoot,
        members: &[ProjectRoot],
        matcher: &GroupMatcher,
    ) -> bool {
        matcher.from.personal_revision == self.personal_revision
            && matcher.held().iter().all(|(part, revision)| {
                (part == root || members.contains(part)) && self.revision(part) == Some(*revision)
            })
    }

    /// What a group matcher serves while it is current. `None` once the
    /// part it reuses has no matcher under the current rules.
    fn served(
        &self,
        root: &ProjectRoot,
        members: &[ProjectRoot],
        matcher: &GroupMatcher,
    ) -> Option<Arc<VocabularyMatcher>> {
        if !self.is_current(root, members, matcher) {
            return None;
        }
        match &matcher.held {
            Held::First => self
                .ready(&matcher.from.parts.first()?.0)
                .map(|live| Arc::clone(&live.prepared.matcher)),
            Held::Parts { matcher, .. } => Some(Arc::clone(matcher)),
        }
    }

    /// What a press in the project at `root` uses: the group's `matcher`
    /// while it serves, else its largest ready part's own (U2a, U2b). A
    /// repo is its own one part.
    fn serving(
        &self,
        root: &ProjectRoot,
        members: &[ProjectRoot],
        matcher: Option<&GroupMatcher>,
        since: Since,
    ) -> Option<Serving> {
        let admitted = matcher.filter(|matcher| self.admits_group(matcher, since));
        let current = admitted.and_then(|matcher| {
            Some(Serving {
                matcher: self.served(root, members, matcher)?,
                parts: matcher
                    .held()
                    .iter()
                    .map(|(part, _)| part.clone())
                    .collect(),
                is_partial: matcher.is_partial(),
            })
        });
        // `max_by_key` keeps the last of equals, so reversed, ties go to
        // the group's own names, then members in name order.
        current.or_else(|| {
            std::iter::once(root)
                .chain(members)
                .filter_map(|part| {
                    self.ready(part)
                        .filter(|live| since.admits_live(live, self.dropped_first_build))
                        .map(|live| (part, live))
                })
                .rev()
                .max_by_key(|(_, live)| live.prepared.matcher.term_count())
                .map(|(part, live)| Serving {
                    matcher: Arc::clone(&live.prepared.matcher),
                    parts: vec![part.clone()],
                    is_partial: false,
                })
        })
    }

    /// What status reports for what a press uses: the names of the parts
    /// it holds.
    fn list(&self, serving: &Serving) -> List {
        let lives = || {
            serving
                .parts
                .iter()
                .filter_map(|part| self.entries.get(part)?.live.as_ref())
        };
        let completeness = if serving.is_partial {
            Completeness::Partial
        } else {
            lives()
                .map(|live| live.prepared.names.completeness())
                .max()
                .unwrap_or_default()
        };
        List {
            terms: serving.matcher.term_count(),
            found: lives().map(|live| live.prepared.names.found()).sum(),
            completeness,
            is_stale: false,
        }
    }

    /// The matcher a press uses, else none: a miss. A group takes its
    /// current matcher, else its largest ready part's (U2a, U2b). Each part
    /// it serves counts as used (K2). What it no longer serves comes back to
    /// drop after the lock.
    fn serve(
        &mut self,
        project: &Project,
        now: Instant,
        since: Since,
    ) -> (Option<Arc<VocabularyMatcher>>, Removed) {
        let root = project.root();
        if let Some(entry) = self.entries.get_mut(root) {
            entry.used = now;
        }
        if project.members().is_empty() {
            let own = self.serving(root, &[], None, since);
            return (own.map(|own| own.matcher), Removed::default());
        }
        let (mut group, mut removed) = self.take_group(project, now);
        if group
            .matcher
            .as_ref()
            .is_some_and(|matcher| self.served(root, &group.members, matcher).is_none())
        {
            removed.matchers.extend(group.matcher.take());
        }
        let serving = self.serving(root, &group.members, group.matcher.as_ref(), since);
        self.groups.insert(root.clone(), group);
        let (matcher, parts) = serving
            .map(|serving| (serving.matcher, serving.parts))
            .unzip();
        for part in parts.iter().flatten() {
            if let Some(entry) = self.entries.get_mut(part) {
                entry.used = now;
            }
        }
        self.mark(root);
        (matcher, removed)
    }

    /// Holds a project with members as a group, so each part that
    /// publishes marks the group's build, as a press does.
    fn hold_group(&mut self, project: &Project) {
        if project.members().is_empty() {
            return;
        }
        let retired = self.keep_group(project, Instant::now());
        if !retired.is_empty() {
            self.retired.push(retired);
        }
    }

    fn keep_group(&mut self, project: &Project, now: Instant) -> Removed {
        let (group, removed) = self.take_group(project, now);
        self.groups.insert(project.root().clone(), group);
        self.mark(project.root());
        removed
    }

    /// The group a press used, out of the map until the press puts it back,
    /// with the members the press resolved. A new group past `MAX_PROJECTS`
    /// makes the one used longest ago go.
    fn take_group(&mut self, project: &Project, now: Instant) -> (Group, Removed) {
        let mut removed = Removed::default();
        let mut group = match self.groups.remove(project.root()) {
            Some(group) => group,
            None => {
                if self.groups.len() >= MAX_PROJECTS {
                    let oldest = self
                        .groups
                        .iter()
                        .min_by_key(|(_, group)| group.used)
                        .map(|(key, _)| key.clone());
                    if let Some(oldest) = oldest {
                        if let Some(queued) = self.marked.remove(&oldest) {
                            queued.cancel.store(true, Ordering::Release);
                        }
                        removed
                            .matchers
                            .extend(self.groups.remove(&oldest).and_then(|group| group.matcher));
                    }
                }
                Group {
                    members: Vec::new(),
                    used: now,
                    matcher: None,
                    failed: None,
                    born: None,
                }
            }
        };
        if group.members.as_slice() != project.members() {
            group.members = project.members().to_vec();
        }
        group.used = now;
        (group, removed)
    }

    /// Queues the group's build, unless one is queued or none is needed.
    fn mark(&mut self, root: &ProjectRoot) {
        if self.marked.contains_key(root) {
            return;
        }
        if self.needs_build(root).is_none() {
            return;
        }
        let order = self.next_order;
        self.next_order += 1;
        self.marked.insert(
            root.clone(),
            Queued {
                cancel: Arc::new(AtomicBool::new(false)),
                order,
                turn: Turn::Waiting,
            },
        );
    }

    /// The group's ready parts, while two or more are and no build, done or
    /// failed, took them. One part needs no build: it serves its own matcher.
    fn needs_build(&self, root: &ProjectRoot) -> Option<Vec<(ProjectRoot, u64)>> {
        let group = self.groups.get(root)?;
        let ready = self.ready_parts(root, group);
        let tried = |from: &Parts| from.are(&ready, self.personal_revision);
        let built = group
            .matcher
            .as_ref()
            .is_some_and(|matcher| tried(&matcher.from) && !matcher.builds_again());
        let failed = group
            .failed
            .as_ref()
            .is_some_and(|failed| tried(&failed.from) && failed.holds_off());
        (ready.len() >= 2 && !built && !failed).then_some(ready)
    }

    /// Marks each group used in the last `REFRESH_INTERVAL` that `root` is
    /// a part of, once its names or its own matcher changed.
    fn mark_groups_holding(&mut self, root: &ProjectRoot) {
        let groups: Vec<ProjectRoot> = self
            .groups
            .iter()
            .filter(|(group, record)| {
                record.has_part(group, root) && record.used.elapsed() < REFRESH_INTERVAL
            })
            .map(|(group, _)| group.clone())
            .collect();
        for group in groups {
            self.mark(&group);
        }
    }

    /// Drops `root`'s names, with every group matcher holding them.
    fn remove_names(&mut self, root: &ProjectRoot) -> Removed {
        Removed {
            _entry: self.entries.remove(root),
            lists: Vec::new(),
            matchers: self.retire_matchers_holding(root),
        }
    }

    fn forget(&mut self, project: &Project) -> Vec<Removed> {
        let mut removed: Vec<Removed> = std::iter::once(project.root())
            .chain(project.members())
            .map(|part| {
                let key = Some(part.clone());
                if let Some(queued) = self.pending.remove(&key) {
                    queued.cancel.store(true, Ordering::Release);
                }
                self.last_attempt.remove(&key);
                let holding: Vec<ProjectRoot> = self
                    .groups
                    .iter()
                    .filter(|(group, record)| record.has_part(group, part))
                    .map(|(group, _)| group.clone())
                    .collect();
                for group in holding {
                    if let Some(queued) = self.marked.remove(&group) {
                        queued.cancel.store(true, Ordering::Release);
                    }
                }
                self.remove_names(part)
            })
            .collect();
        if let Some(group) = self.groups.remove(project.root()) {
            removed.push(Removed {
                matchers: group.matcher.into_iter().collect(),
                ..Removed::default()
            });
        }
        removed
    }

    fn retire_matchers_holding(&mut self, root: &ProjectRoot) -> Vec<GroupMatcher> {
        self.groups
            .values_mut()
            .filter(|group| {
                group
                    .matcher
                    .as_ref()
                    .is_some_and(|matcher| matcher.holds(root))
            })
            .filter_map(|group| group.matcher.take())
            .collect()
    }

    /// Makes room for `root`'s entry: past `MAX_PROJECTS`, the project used
    /// longest ago goes, whether a repo, a group or a member (K2).
    fn make_room(&mut self, root: &ProjectRoot) -> Removed {
        if self.entries.len() < MAX_PROJECTS || self.entries.contains_key(root) {
            return Removed::default();
        }
        let oldest = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.used)
            .map(|(key, _)| key.clone());
        oldest.map_or_else(Removed::default, |oldest| {
            // Its next press misses, and S6 has that miss scan it again.
            self.last_attempt.remove(&Some(oldest.clone()));
            self.remove_names(&oldest)
        })
    }

    /// The parts a marked group's build takes, unless its matcher is built
    /// from them already. Its own names come first, then members by most
    /// recent use, then by name (U2c).
    fn offer(&self, root: &ProjectRoot) -> Option<Offer> {
        let ready = self.needs_build(root)?;
        let held = self
            .groups
            .get(root)
            .and_then(|group| group.matcher.as_ref())
            .filter(|matcher| matcher.from.are(&ready, self.personal_revision))
            .map_or(1, |matcher| matcher.held().len());
        let (own, mut members): (Vec<_>, Vec<_>) = ready
            .into_iter()
            .filter_map(|(part, revision)| {
                let entry = self.entries.get(&part)?;
                let live = entry.live.as_ref()?;
                let offered = OfferedPart {
                    names: live.prepared.names.clone(),
                    root: part,
                    revision,
                };
                Some((entry.used, offered))
            })
            .partition(|(_, part)| &part.root == root);
        members.sort_by(|(used, part), (other_used, other)| {
            other_used
                .cmp(used)
                .then_with(|| part.root.as_path().cmp(other.root.as_path()))
        });
        Some(Offer {
            personal_revision: self.personal_revision,
            parts: own
                .into_iter()
                .chain(members)
                .map(|(_, part)| part)
                .collect(),
            held,
        })
    }
}

pub struct Runtime {
    registry: Mutex<Registry>,
    /// Refreshes with a reply.
    requests: mpsc::SyncSender<Command>,
    /// Wakes the worker for a request or a queued scan. One signal waiting
    /// says all there is to say, so a full channel loses nothing.
    wake: mpsc::SyncSender<()>,
    stopping: Arc<AtomicBool>,
    persistent: bool,
    /// Names the folder a request leaves unnamed, and whether vocabulary is on.
    settings: Arc<SettingsStore>,
    resolver: ProjectResolver,
    dictionary: Arc<Dictionary>,
    /// Where each press asks for its project.
    pub(crate) finder: ProjectFinder,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Refresh {
    IfDue,
    Now,
}

struct Command {
    root: Option<ProjectRoot>,
    cancel: Arc<AtomicBool>,
    requester: Option<Requester>,
}

pub struct Worker<C: Collector> {
    collector: C,
    runtime: Arc<Runtime>,
    requests: mpsc::Receiver<Command>,
    wake: mpsc::Receiver<()>,
    key: Key,
    sources: PersonalSources,
    personal: PersonalRules,
    /// The sources `personal` was read from. `None` before the first read.
    stamp: Option<SourcesStamp>,
    next_poll: Instant,
    /// When memory's pairs, left out of `personal`, are read again.
    pairs_retry: Option<Retry>,
}

#[derive(Clone, Copy)]
struct Retry {
    at: Instant,
    wait: Duration,
}

impl Retry {
    /// The next try after `last`, waiting twice as long.
    fn after(last: Option<Self>) -> Self {
        let wait = last.map_or(PAIRS_RETRY, |last| (last.wait * 2).min(MAX_PAIRS_RETRY));
        Self {
            at: Instant::now() + wait,
            wait,
        }
    }
}

/// Whether memory's pairs made it into the personal rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pairs {
    Read,
    LeftOut,
}

/// Where personal rules come from: your dictionary, and the pairs memory
/// learned.
pub struct PersonalSources {
    dictionary: Arc<Dictionary>,
    /// The files a commit to memory's pairs lands in.
    learned_files: Vec<PathBuf>,
    learned: Learned,
}

/// What any save to a personal source changes, read without opening one.
#[derive(Clone, PartialEq, Eq)]
struct SourcesStamp {
    dictionary: Option<Stamp>,
    learned: Vec<Option<Stamp>>,
}

impl PersonalSources {
    pub fn new<F>(dictionary: Arc<Dictionary>, learned_files: Vec<PathBuf>, learned: F) -> Self
    where
        F: Fn(&AtRest, &CancelToken) -> Result<Vec<(String, String)>, Cause> + Send + 'static,
    {
        Self {
            dictionary,
            learned_files,
            learned: Box::new(learned),
        }
    }

    fn stamp(&self) -> SourcesStamp {
        SourcesStamp {
            dictionary: self.dictionary.stamp(),
            learned: self
                .learned_files
                .iter()
                .map(|file| Stamp::read(file))
                .collect(),
        }
    }

    /// No dictionary file means no rules, whatever memory learned. Without
    /// the storage key, or when memory's pairs can't be read, your words
    /// still apply without those pairs.
    fn rules(
        &self,
        key: &Key,
        cancel: &CancelToken,
    ) -> Result<(PersonalRules, Pairs), PersonalError> {
        let Some(words) = self.dictionary.words()? else {
            return Ok((PersonalRules::default(), Pairs::Read));
        };
        let learned = match key() {
            Ok(at_rest) => (self.learned)(&at_rest, cancel).map_err(|error| {
                tracing::warn!(error = %error_chain(&*error), "memory's pairs are left out, since they could not be read");
            }),
            Err(error) => {
                tracing::warn!(error = %error_chain(&error), "memory's pairs are left out without the storage key");
                Err(())
            }
        };
        let pairs = if learned.is_ok() {
            Pairs::Read
        } else {
            Pairs::LeftOut
        };
        let rules = PersonalRules::from_stored(words, learned.unwrap_or_default(), cancel)?;
        Ok((rules, pairs))
    }
}

#[derive(Debug, thiserror::Error)]
enum PersonalError {
    #[error(transparent)]
    Dictionary(#[from] DictionaryError),
    #[error(transparent)]
    Rules(#[from] MatchError),
}

impl Runtime {
    /// A runtime that finds and scans projects on this machine, under
    /// `home`.
    pub fn new(
        persistent: bool,
        key: impl Fn() -> Result<Arc<AtRest>, AtRestError> + Send + 'static,
        sources: PersonalSources,
        settings: Arc<SettingsStore>,
        home: PathBuf,
    ) -> (Arc<Self>, Worker<LocalCollector<LocalExtractor>>) {
        Self::new_with(
            persistent,
            key,
            sources,
            settings,
            ProjectResolver::new(home.clone()),
            LocalCollector::new(LocalExtractor, home),
        )
    }

    pub fn new_with<C: Collector>(
        persistent: bool,
        key: impl Fn() -> Result<Arc<AtRest>, AtRestError> + Send + 'static,
        sources: PersonalSources,
        settings: Arc<SettingsStore>,
        resolver: ProjectResolver,
        collector: C,
    ) -> (Arc<Self>, Worker<C>) {
        let (requests, receiver) = mpsc::sync_channel(MAX_QUEUED_SCANS);
        let (wake, woken) = mpsc::sync_channel(1);
        let dictionary = Arc::clone(&sources.dictionary);
        let empty = Arc::new(VocabularyMatcher::default());
        let personal = PersonalRules::default();
        let runtime = Arc::new(Self {
            registry: Mutex::new(Registry {
                entries: HashMap::new(),
                pending: HashMap::new(),
                next_order: 0,
                last_attempt: HashMap::new(),
                groups: HashMap::new(),
                marked: HashMap::new(),
                next_revision: 0,
                generation: 0,
                first_builds: HashMap::new(),
                dropped_first_build: 0,
                personal: Arc::clone(&empty),
                personal_revision: 0,
                personal_bytes: personal.estimated_bytes(),
                live: Vec::new(),
                live_lists: Vec::new(),
                retired: Vec::new(),
            }),
            requests,
            wake,
            stopping: Arc::new(AtomicBool::new(false)),
            persistent,
            settings,
            resolver,
            dictionary,
            finder: ProjectFinder::default(),
        });
        let worker = Worker {
            collector,
            runtime: Arc::clone(&runtime),
            requests: receiver,
            wake: woken,
            key: Box::new(key),
            sources,
            personal,
            stamp: None,
            next_poll: Instant::now(),
            pairs_retry: None,
        };
        (runtime, worker)
    }

    fn registry(&self) -> MutexGuard<'_, Registry> {
        self.registry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Finds each press's project on its own thread until the returned
    /// handle drops. A press asked before it runs gets none.
    pub fn spawn_finder(self: &Arc<Self>) -> std::io::Result<FinderThread> {
        self.finder.spawn(self.resolver.clone())
    }

    /// The project finder, reading folders with `lookup`.
    #[cfg(test)]
    pub(crate) fn spawn_finder_with(
        &self,
        lookup: impl Fn(
            Option<&aria_platform::delivery::Destination>,
            Instant,
            &CancelToken,
        ) -> Option<PathBuf>
        + Send
        + 'static,
    ) -> FinderThread {
        self.finder
            .spawn_with(self.resolver.clone(), Box::new(lookup))
            .unwrap()
    }

    /// The project's names, else personal words only. A project's press
    /// queues the scans that are due: the project's, and a group's members'.
    pub fn names(&self, project: Option<&Project>) -> Arc<VocabularyMatcher> {
        let since = self.registry().since();
        let (served, personal) = self.serve(project, since);
        served.unwrap_or(personal)
    }

    /// Where a press starts: the registry as it is now, and the personal
    /// words it corrects with until its project's names are ready.
    pub(crate) fn press_start(&self) -> (Since, Arc<VocabularyMatcher>) {
        let registry = self.registry();
        (registry.since(), Arc::clone(&registry.personal))
    }

    /// The project's names a press that started at `since` may use, beside
    /// personal words now, as `names` gives them.
    pub(crate) fn serve(
        &self,
        project: Option<&Project>,
        since: Since,
    ) -> (Option<Arc<VocabularyMatcher>>, Arc<VocabularyMatcher>) {
        let mut registry = self.registry();
        let (matcher, retired) = match project {
            Some(project) => registry.serve(project, Instant::now(), since),
            None => (None, Removed::default()),
        };
        let personal = Arc::clone(&registry.personal);
        let queued = project.map_or(Ok(()), |project| {
            self.enqueue_project(&mut registry, project, None, Refresh::IfDue, Refresh::IfDue)
        });
        // Freeing a matcher can take a while, so the worker does it, not
        // the press. The wake below reaches it.
        if !retired.is_empty() {
            registry.retired.push(retired);
        }
        drop(registry);
        if let Err(error) = queued {
            tracing::debug!(%error, "vocabulary recording refresh not queued");
        }
        // The press may have marked its group's build without queueing a scan.
        if project.is_some()
            && let Err(error) = self.wake()
        {
            tracing::debug!(%error, "vocabulary worker not woken");
        }
        (matcher, personal)
    }

    /// `folder`'s project, found by walking the disk until `deadline`, or
    /// none for a forbidden folder.
    pub fn resolve(
        &self,
        folder: &Directory,
        deadline: Deadline,
        cancel: &CancelToken,
    ) -> Result<Option<Project>, Error> {
        self.resolver
            .resolve(folder.as_path(), deadline, cancel)
            .map_err(Error::Resolve)
    }

    /// Adds `word` to your dictionary, then queues the personal rules'
    /// recompile.
    pub fn add_word(&self, word: &str) -> Result<AddWordOutcome, Error> {
        let added = self.dictionary.add(word)?;
        if added == AddWordOutcome::Added {
            self.rebuild_personal();
        }
        Ok(added)
    }

    /// Removes `word` from your dictionary, then queues the personal rules'
    /// recompile.
    pub fn remove_word(&self, word: &str) -> Result<RemoveWordOutcome, Error> {
        let removed = self.dictionary.remove(word)?;
        if removed == RemoveWordOutcome::Removed {
            self.rebuild_personal();
        }
        Ok(removed)
    }

    pub fn list_words(&self) -> Result<Vec<String>, Error> {
        Ok(self.dictionary.words()?.unwrap_or_default())
    }

    /// Queues the project's scan now, and its members' that are due.
    pub fn prepare(&self, project: &Project) {
        let mut registry = self.registry();
        let queued =
            self.enqueue_project(&mut registry, project, None, Refresh::Now, Refresh::IfDue);
        if queued.is_ok() {
            registry.hold_group(project);
        }
        drop(registry);
        if let Err(error) = queued.and_then(|()| self.wake()) {
            tracing::debug!(%error, "vocabulary preparation not queued");
        }
    }

    /// Queues the personal rules' rebuild, for a change to their sources.
    pub fn rebuild_personal(&self) {
        let queued = self.enqueue(&mut self.registry(), None, None, Refresh::Now, None);
        if let Err(error) = queued.and_then(|()| self.wake()) {
            tracing::debug!(%error, "personal vocabulary rebuild not queued");
        }
    }

    /// Queues the project's scan as `kind` says, and each member's as
    /// `members` says (S6). A project that can't queue queues no member. A
    /// member that can't queue leaves the rest to.
    fn enqueue_project(
        &self,
        registry: &mut Registry,
        project: &Project,
        requester: Option<Requester>,
        kind: Refresh,
        members: Refresh,
    ) -> Result<(), Error> {
        let kept = Some(project);
        self.enqueue(
            registry,
            Some(project.root().clone()),
            requester,
            kind,
            kept,
        )?;
        for member in project.members() {
            if let Err(error) = self.enqueue(registry, Some(member.clone()), None, members, kept) {
                tracing::debug!(%error, "vocabulary member scan not queued");
            }
        }
        Ok(())
    }

    /// What a client sees for the folder it names, else the configured one:
    /// disabled while the setting is off, whatever the registry holds. A
    /// folder with no project has no list.
    pub fn status(
        &self,
        requested: Option<Directory>,
        cancel: &CancelToken,
    ) -> Result<Status, Error> {
        let settings = self
            .settings
            .snapshot()
            .map_err(Error::unavailable)?
            .settings;
        let directory = requested.or(settings.vocabulary_dir);
        if !settings.vocabulary_enabled {
            return Ok(Status::Disabled);
        }
        let Some(directory) = directory else {
            return Ok(Status::Disabled);
        };
        Ok(
            match self.resolve(&directory, Deadline::after(LOOKUP_BUDGET), cancel)? {
                Some(project) => self.registry().status(&project),
                None => Status::Folder {
                    project_root: None,
                    list: None,
                    activity: Activity::Idle,
                },
            },
        )
    }

    /// The project a change applies to: the named folder's, else the
    /// configured folder's.
    fn selected(
        &self,
        requested: Option<Directory>,
        cancel: &CancelToken,
    ) -> Result<Project, Error> {
        let directory = match requested {
            Some(directory) => directory,
            None => self
                .settings
                .snapshot()
                .map_err(Error::unavailable)?
                .settings
                .vocabulary_dir
                .ok_or(Error::NoDirectory)?,
        };
        self.resolve(&directory, Deadline::after(LOOKUP_BUDGET), cancel)?
            .ok_or(Error::NoProject)
    }

    /// Scans the project now, a group's members too, and replies once its
    /// own names are done.
    pub fn refresh(
        &self,
        requested: Option<Directory>,
        cancel: &CancelToken,
    ) -> Result<Status, Error> {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let project = self.selected(requested, cancel)?;
        if !self.persistent {
            return Err(Error::Unsupported);
        }
        let (reply, response) = mpsc::channel();
        {
            let mut registry = self.registry();
            let requester = Requester {
                project: project.clone(),
                reply,
            };
            self.enqueue_project(
                &mut registry,
                &project,
                Some(requester),
                Refresh::Now,
                Refresh::Now,
            )?;
            registry.hold_group(&project);
        }
        self.wake()?;
        await_reply(response, cancel)
    }

    /// Removes the project's names, a group's members' too, and every group
    /// matcher holding them. Other projects keep theirs. Their scans and the
    /// builds of groups holding them, queued or running, end and publish
    /// nothing.
    pub fn forget(
        &self,
        requested: Option<Directory>,
        cancel: &CancelToken,
    ) -> Result<Status, Error> {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let project = self.selected(requested, cancel)?;
        let retired = self.registry().forget(&project);
        drop(retired);
        Ok(Status::Folder {
            project_root: Some(project.root().as_path().to_path_buf()),
            list: None,
            activity: Activity::Idle,
        })
    }

    fn publish(
        &self,
        root: &ProjectRoot,
        prepared: Prepared,
        cancel: &AtomicBool,
    ) -> Result<(), Error> {
        let mut registry = self.registry();
        self.halted(cancel)?;
        if !registry
            .pending
            .get(&Some(root.clone()))
            .is_some_and(|queued| std::ptr::eq(queued.cancel.as_ref(), cancel))
        {
            return Err(Error::Unavailable(None));
        }
        let bytes =
            registry.added_by(&prepared.matcher) + registry.added_by_lists(prepared.names.lists());
        let releasing = registry
            .entries
            .get(root)
            .and_then(|entry| entry.live.as_ref())
            .map_or(0, |live| {
                let matcher = if Arc::ptr_eq(&live.prepared.matcher, &prepared.matcher) {
                    0
                } else {
                    Registry::freed_by(&live.prepared.matcher)
                };
                let lists = if Arc::ptr_eq(live.prepared.names.lists(), prepared.names.lists()) {
                    0
                } else {
                    Registry::freed_lists(live.prepared.names.lists())
                };
                matcher + lists
            });
        let made_room = registry.make_room_for(bytes, releasing, std::slice::from_ref(root))?;
        let personal_revision = registry.personal_revision;
        registry.track(&prepared.matcher);
        registry.track_lists(prepared.names.lists());
        let revision = match registry
            .entries
            .get(root)
            .and_then(|entry| entry.live.as_ref())
        {
            Some(live) if live.prepared.names.gives_same_names(&prepared.names) => live.revision,
            _ => registry.new_revision(),
        };
        // Only a press uses a project, so a rescan keeps its last use (K2,
        // U2c).
        let used = registry
            .entries
            .get(root)
            .map_or_else(Instant::now, |entry| entry.used);
        let live = registry
            .entries
            .get(root)
            .and_then(|entry| entry.live.as_ref());
        // A rescan that reuses the matcher builds nothing, so a press that
        // started before it still takes it (U1a).
        let reused = live
            .filter(|live| {
                Arc::ptr_eq(&live.prepared.matcher, &prepared.matcher)
                    && live.personal_revision == personal_revision
            })
            .map(|live| live.built);
        let previous_born = live.map(|live| live.born);
        let built = match reused {
            Some(built) => built,
            None => registry.new_generation(),
        };
        let born = match previous_born {
            Some(born) => born,
            None => registry.born(root, Built::List, built),
        };
        let evicted = registry.make_room(root);
        let retired = registry.entries.insert(
            root.clone(),
            Entry {
                live: Some(Live {
                    prepared,
                    personal_revision,
                    revision,
                    built,
                    born,
                }),
                failure: None,
                used,
            },
        );
        registry.mark_groups_holding(root);
        drop(registry);
        drop(retired);
        drop(evicted);
        drop(made_room);
        Ok(())
    }

    /// Drops a project whose root is gone or moved, with its names and every
    /// matcher holding them (K6).
    fn drop_gone(&self, root: &ProjectRoot) {
        let retired = self.registry().remove_names(root);
        drop(retired);
        tracing::debug!("vocabulary project is gone; its names are dropped");
    }

    /// Swaps in `matcher`, compiled from the project's own terms, unless the
    /// project changed since `from` was its list or a refresh for it waits.
    /// Its use and activity stay as they were.
    fn republish(
        &self,
        root: &ProjectRoot,
        from: &Arc<VocabularyMatcher>,
        matcher: Arc<VocabularyMatcher>,
        token: &CancelToken,
    ) -> Result<(), Error> {
        let mut registry = self.registry();
        if token.is_cancelled() {
            return Err(Error::Busy);
        }
        if registry.untouched(root, from).is_none() {
            return Ok(());
        }
        // `from` is still the caller's, so it frees nothing here.
        let bytes = registry.added_by(&matcher);
        let made_room = registry.make_room_for(bytes, 0, std::slice::from_ref(root))?;
        let personal_revision = registry.personal_revision;
        let built = registry.new_generation();
        let retired = registry
            .untouched(root, from)
            .and_then(|entry| entry.live.as_mut())
            .map(|live| {
                live.personal_revision = personal_revision;
                live.built = built;
                std::mem::replace(&mut live.prepared.matcher, Arc::clone(&matcher))
            });
        registry.track(&matcher);
        registry.mark_groups_holding(root);
        drop(registry);
        drop(retired);
        drop(made_room);
        Ok(())
    }

    /// A job that was cancelled, or whose worker is stopping, publishes
    /// nothing.
    fn halted(&self, cancel: &AtomicBool) -> Result<(), Error> {
        // A stop cancels every job too, so it is checked first.
        if self.stopping.load(Ordering::Acquire) {
            Err(Error::Unavailable(None))
        } else if cancel.load(Ordering::Acquire) {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Queues the project's scan, or sends a request's refresh. A full queue
    /// drops the scan queued first, but never one of the `kept` project's:
    /// its own or a member's. The caller wakes the worker once it lets go of
    /// the registry.
    fn enqueue(
        &self,
        registry: &mut Registry,
        root: Option<ProjectRoot>,
        requester: Option<Requester>,
        kind: Refresh,
        kept: Option<&Project>,
    ) -> Result<(), Error> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(Error::Unavailable(None));
        }
        if registry.pending.contains_key(&root) {
            return if requester.is_some() {
                Err(Error::Busy)
            } else {
                Ok(())
            };
        }
        if kind == Refresh::IfDue
            && registry
                .last_attempt
                .get(&root)
                .is_some_and(|at| at.elapsed() < REFRESH_INTERVAL)
        {
            return Ok(());
        }
        let dropped = if registry.pending.len() >= MAX_QUEUED_SCANS {
            Some(oldest_queued(registry, kept)?)
        } else {
            None
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let turn = match requester {
            Some(requester) => {
                self.requests
                    .try_send(Command {
                        root: root.clone(),
                        cancel: Arc::clone(&cancel),
                        requester: Some(requester),
                    })
                    .map_err(send_error)?;
                Turn::Taken
            }
            None => Turn::Waiting,
        };
        if let Some(dropped) = dropped {
            drop_queued(registry, &dropped);
        }
        let order = registry.next_order;
        registry.next_order += 1;
        registry.pending.insert(
            root,
            Queued {
                cancel,
                order,
                turn,
            },
        );
        Ok(())
    }

    /// The group marked first, now the worker's to build.
    fn take_marked(&self) -> Option<(ProjectRoot, Arc<AtomicBool>)> {
        let mut registry = self.registry();
        let (root, queued) = registry
            .marked
            .iter_mut()
            .filter(|(_, queued)| queued.turn == Turn::Waiting)
            .min_by_key(|(_, queued)| queued.order)?;
        queued.turn = Turn::Taken;
        Some((root.clone(), Arc::clone(&queued.cancel)))
    }

    /// Publishes a group's matcher if every part it holds is still current
    /// (U2b). One that a forget or a stop ended never publishes.
    fn publish_group(
        &self,
        root: &ProjectRoot,
        offer: Offer,
        fitted: Fitted,
        cancel: &AtomicBool,
    ) -> Result<Combined, Error> {
        // Declared before the lock, so they drop after it on every path: the
        // names may be a forgotten part's last handle (Gap 4).
        let (parts, names): (Vec<_>, Vec<_>) = offer
            .parts
            .into_iter()
            .map(|part| ((part.root, part.revision), part.names))
            .unzip();
        let mut built = GroupMatcher {
            from: Parts {
                parts,
                personal_revision: offer.personal_revision,
            },
            held: fitted.held,
            cut: fitted.cut,
            built: 0,
            born: 0,
        };
        let mut registry = self.registry();
        self.halted(cancel)?;
        if !registry
            .marked
            .get(root)
            .is_some_and(|queued| std::ptr::eq(queued.cancel.as_ref(), cancel))
        {
            return Err(Error::Unavailable(None));
        }
        let current = registry
            .groups
            .get(root)
            .is_some_and(|group| registry.is_current(root, &group.members, &built));
        if !current {
            return Ok(Combined::Stale);
        }
        // A retry that holds fewer parts than the matcher it would replace
        // keeps that one, and waits out another interval.
        if let Some(held) = registry
            .groups
            .get_mut(root)
            .and_then(|group| group.matcher.as_mut())
            .filter(|held| {
                held.from
                    .are(&built.from.parts, built.from.personal_revision)
                    && held.held().len() > built.held().len()
            })
        {
            held.cut = built.cut;
            return Ok(Combined::Unchanged);
        }
        let bytes = match &built.held {
            Held::Parts { matcher, .. } => registry.added_by(matcher),
            Held::First => 0,
        };
        let releasing = registry.releasing_group(root);
        // Its own matcher counts as releasing, so it can't also be evicted.
        let protected: Vec<ProjectRoot> = std::iter::once(root)
            .chain(built.from.parts.iter().map(|(part, _)| part))
            .cloned()
            .collect();
        let made_room = registry.make_room_for(bytes, releasing, &protected)?;
        if let Held::Parts { matcher, .. } = &built.held {
            registry.track(matcher);
        }
        built.built = registry.new_generation();
        built.born = match registry.groups.get(root).and_then(|group| group.born) {
            Some(born) => born,
            None => registry.born(root, Built::Group, built.built),
        };
        let retired = registry.groups.get_mut(root).and_then(|group| {
            group.failed = None;
            group.born = Some(built.born);
            group.matcher.replace(built)
        });
        drop(registry);
        drop(retired);
        drop(made_room);
        drop(names);
        Ok(Combined::Published)
    }

    /// Ends the group's build. One that found its parts moved on marks the
    /// group again, as their publish would have. One that failed records
    /// the parts it `tried`, so it doesn't run again until they change.
    fn finish_group(
        &self,
        root: &ProjectRoot,
        cancel: &AtomicBool,
        result: Result<Combined, Error>,
        tried: Option<Parts>,
    ) {
        let mut registry = self.registry();
        if !registry
            .marked
            .get(root)
            .is_some_and(|queued| std::ptr::eq(queued.cancel.as_ref(), cancel))
        {
            return;
        }
        registry.marked.remove(root);
        if cancel.load(Ordering::Acquire) {
            return;
        }
        match result {
            Ok(Combined::Stale) => registry.mark_groups_holding(root),
            Ok(Combined::Published | Combined::Unchanged) => {}
            Err(error) => {
                let failure = if matches!(error, Error::TooLarge) {
                    Failure::Limit
                } else {
                    Failure::Refresh
                };
                if let Some(from) = tried
                    && let Some(group) = registry.groups.get_mut(root)
                {
                    group.failed = Some(BuildFailure {
                        from,
                        failure,
                        at: Instant::now(),
                    });
                }
                drop(registry);
                tracing::warn!(
                    error = %error_chain(&error),
                    "vocabulary group matcher not built; its presses use one part"
                );
            }
        }
    }

    /// The oldest queued scan, now the worker's.
    fn take_queued(&self) -> Option<Command> {
        let mut registry = self.registry();
        let (root, queued) = registry
            .pending
            .iter_mut()
            .filter(|(_, queued)| queued.turn == Turn::Waiting)
            .min_by_key(|(_, queued)| queued.order)?;
        queued.turn = Turn::Taken;
        Some(Command {
            root: root.clone(),
            cancel: Arc::clone(&queued.cancel),
            requester: None,
        })
    }

    /// Never blocks: a full channel already holds a signal that wakes the
    /// worker for this as well.
    fn wake(&self) -> Result<(), Error> {
        match self.wake.try_send(()) {
            Ok(()) | Err(mpsc::TrySendError::Full(())) => Ok(()),
            Err(mpsc::TrySendError::Disconnected(())) => Err(Error::Unavailable(None)),
        }
    }

    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        let registry = self.registry();
        for queued in registry.pending.values().chain(registry.marked.values()) {
            queued.cancel.store(true, Ordering::Release);
        }
        drop(registry);
        if let Err(error) = self.wake() {
            tracing::debug!(%error, "vocabulary worker already stopped");
        }
    }
}

/// The scan queued first that the worker hasn't taken, which a full queue
/// drops to make room.
fn oldest_queued(
    registry: &Registry,
    kept: Option<&Project>,
) -> Result<Option<ProjectRoot>, Error> {
    let is_kept = |root: &Option<ProjectRoot>| {
        kept.zip(root.as_ref()).is_some_and(|(project, root)| {
            project.root() == root || project.members().contains(root)
        })
    };
    registry
        .pending
        .iter()
        .filter(|(root, queued)| queued.turn == Turn::Waiting && !is_kept(root))
        .min_by_key(|(_, queued)| queued.order)
        .map(|(root, _)| root.clone())
        .ok_or(Error::Busy)
}

fn drop_queued(registry: &mut Registry, key: &Option<ProjectRoot>) {
    registry.pending.remove(key);
    // Its project's next press queues it again, however soon, since the
    // dropped scan never ran.
    registry.last_attempt.remove(key);
}

/// Runs one job. A panic fails only that job, and the worker serves the next.
fn contained<T>(job: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).unwrap_or_else(|_| {
        tracing::error!("vocabulary job panicked");
        Err(Error::Unavailable(None))
    })
}

/// The worker's thread. Dropping it stops the worker and waits for it.
pub struct WorkerThread {
    runtime: Arc<Runtime>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for WorkerThread {
    fn drop(&mut self) {
        self.runtime.stop();
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("vocabulary worker terminated unexpectedly");
        }
    }
}

/// Returning on `cancel` drops `response`, so the worker sees its
/// requester gone and logs a failure itself. A failure that arrives after
/// the requester left is logged here, since nobody else will.
fn await_reply(
    response: mpsc::Receiver<Result<Status, Error>>,
    cancel: &CancelToken,
) -> Result<Status, Error> {
    loop {
        match response.recv_timeout(WORKER_POLL) {
            Ok(Err(error)) if cancel.is_cancelled() => {
                tracing::warn!(
                    error = %error_chain(&error),
                    "vocabulary request failed; requester gone"
                );
                return Err(Error::Cancelled);
            }
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Error::Unavailable(None)),
            Err(mpsc::RecvTimeoutError::Timeout) if cancel.is_cancelled() => {
                return Err(Error::Cancelled);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn send_error<T>(error: mpsc::TrySendError<T>) -> Error {
    match error {
        mpsc::TrySendError::Full(_) => Error::Busy,
        mpsc::TrySendError::Disconnected(_) => Error::Unavailable(None),
    }
}

/// A job its deadline cut short ran past its budget. One that finished
/// keeps its result, however late, so its work is not thrown away.
fn within_budget<T>(result: Result<T, Error>, deadline: Deadline) -> Result<T, Error> {
    match result {
        Err(Error::Busy) if deadline.expired() => Err(Error::TooLarge),
        result => result,
    }
}

/// Whether `bytes` more fits the budget beside `used`.
fn fits(used: usize, bytes: usize) -> bool {
    LIVE_BYTES
        .checked_sub(bytes)
        .is_some_and(|room| used <= room)
}

impl<C: Collector> Worker<C> {
    pub fn initialize_personal(&mut self) -> Result<(), Error> {
        self.refresh_personal()
    }

    /// Runs the worker on its own thread until the returned handle drops.
    /// It runs below the default class, so a press's decode gets the CPU
    /// first and the worker never has to pause for one.
    pub fn spawn(self) -> std::io::Result<WorkerThread> {
        let runtime = Arc::clone(&self.runtime);
        let thread = std::thread::Builder::new()
            .name("aria-vocabulary".into())
            .spawn(move || {
                lower_scheduling_class();
                self.run();
            })?;
        Ok(WorkerThread {
            runtime,
            thread: Some(thread),
        })
    }

    fn run(mut self) {
        let mut deferred: VecDeque<Command> = VecDeque::new();
        // Nothing was left to do, so the worker sleeps until a request, a
        // queued scan or the next dictionary check wakes it.
        let mut caught_up = false;
        while !self.runtime.stopping.load(Ordering::Acquire) {
            if caught_up {
                let check = self.next_poll.saturating_duration_since(Instant::now());
                if let Err(mpsc::RecvTimeoutError::Disconnected) = self.wake.recv_timeout(check) {
                    break;
                }
            }
            while let Ok(command) = self.requests.try_recv() {
                deferred.push_back(command);
            }
            deferred.retain(|command| match self.runtime.halted(&command.cancel) {
                Ok(()) => true,
                Err(error) => {
                    if let Some(requester) = &command.requester {
                        let _ = requester.reply.send(Err(error));
                    }
                    false
                }
            });
            let _ = contained(|| {
                self.follow_sources();
                Ok(())
            });
            let retired = std::mem::take(&mut self.runtime.registry().retired);
            drop(retired);
            if let Some(command) = self.runtime.take_queued() {
                deferred.push_back(command);
            }
            // Every scan, then every stale list, runs before a group's build,
            // so parts that change together cost the group one build.
            let Some(command) = deferred.pop_front() else {
                caught_up = !self.recompile_stale() && !self.combine_marked();
                continue;
            };
            caught_up = false;
            let Command {
                root,
                cancel,
                requester,
            } = command;
            if let Err(error) = self.runtime.halted(&cancel) {
                if let Some(requester) = requester {
                    let _ = requester.reply.send(Err(error));
                }
                continue;
            }
            let deadline = Deadline::after(REFRESH_BUDGET);
            let scan = Deadline::after(SCAN_BUDGET);
            let token = self.control(Arc::clone(&cancel), deadline);
            let result = contained(|| match root.as_ref() {
                Some(root) => self.refresh_project(root, scan, &cancel, &token),
                None => self.refresh_personal(),
            });
            let result = within_budget(result, deadline);
            self.conclude(root.as_ref(), &cancel, result, requester);
        }
    }

    /// Ends a job on a forget or an eviction (`cancel`), the worker
    /// stopping, or `deadline`. Nothing else stops one.
    fn control(&self, cancel: Arc<AtomicBool>, deadline: Deadline) -> CancelToken {
        let runtime = Arc::clone(&self.runtime);
        CancelToken::from_fn(move || {
            cancel.load(Ordering::Acquire)
                || runtime.stopping.load(Ordering::Acquire)
                || deadline.expired()
        })
    }

    /// Builds the group marked first. `false` when none was.
    fn combine_marked(&self) -> bool {
        let Some((root, cancel)) = self.runtime.take_marked() else {
            return false;
        };
        let mut tried = None;
        let result = contained(|| self.combine(&root, &cancel, &mut tried));
        self.runtime.finish_group(&root, &cancel, result, tried);
        true
    }

    /// Builds one matcher from a group's ready parts, and says which parts
    /// it `tried`.
    fn combine(
        &self,
        root: &ProjectRoot,
        cancel: &Arc<AtomicBool>,
        tried: &mut Option<Parts>,
    ) -> Result<Combined, Error> {
        let deadline = Deadline::after(REFRESH_BUDGET);
        let token = self.control(Arc::clone(cancel), deadline);
        let Some(offer) = self.runtime.registry().offer(root) else {
            return Ok(Combined::Unchanged);
        };
        *tried = Some(offer.tried());
        let room = {
            // Its own matcher counts as releasing, so it can't also be evicted.
            let protected: Vec<ProjectRoot> = std::iter::once(root)
                .chain(offer.parts.iter().map(|part| &part.root))
                .cloned()
                .collect();
            let mut registry = self.runtime.registry();
            let releasing = registry.releasing_group(root);
            registry.room(releasing, &protected)
        };
        let fitted = within_budget(self.build(&offer, room, &token), deadline)?;
        self.runtime.publish_group(root, offer, fitted, cancel)
    }

    /// Compiles the most parts, from the first, that fit one matcher in
    /// `room` and build before `token` ends the job. Only the compile can
    /// tell, since parts that share names merge. With none past the first,
    /// the first serves its own matcher, which is ready already (U2c).
    fn build(&self, offer: &Offer, room: usize, token: &CancelToken) -> Result<Fitted, Error> {
        let compile = |count: usize| {
            let parts: Vec<&ProjectNames> = offer.parts[..count]
                .iter()
                .map(|part| &part.names)
                .collect();
            self.compile_within(&parts, room, token)
        };
        // Doubling from the smallest group keeps a build its budget cuts
        // short to the most parts built by then. More parts never fit where
        // fewer didn't, so halving the range between the most that fit and
        // the fewest too large then finds the count.
        let all = offer.parts.len();
        let mut fits = 1;
        let mut too_large = all + 1;
        let mut built = None;
        let mut cut = None;
        let mut count = all.min(2 * offer.held.max(1));
        while count > fits {
            match compile(count) {
                Ok(matcher) => {
                    fits = count;
                    built = Some(matcher);
                }
                Err(Error::TooLarge) => too_large = count,
                Err(Error::Busy) if token.is_cancelled() => {
                    cut = Some(Instant::now());
                    break;
                }
                Err(error) => return Err(error),
            }
            count = if too_large > all {
                all.min(fits * 2)
            } else {
                fits + (too_large - fits) / 2
            };
        }
        let held = match built {
            Some(matcher) => Held::Parts {
                count: fits,
                matcher,
            },
            None => Held::First,
        };
        Ok(Fitted { held, cut })
    }

    /// Picks up a save to a personal source, from an editor, the CLI or
    /// anything else, once a `SOURCES_POLL`.
    fn follow_sources(&mut self) {
        if Instant::now() < self.next_poll {
            return;
        }
        self.next_poll = Instant::now() + SOURCES_POLL;
        self.check_sources();
    }

    /// Queues the personal rebuild once a source changed since the last
    /// one read them. It reads no file, only their stamps.
    fn check_sources(&self) {
        let retry_due = self
            .pairs_retry
            .is_some_and(|retry| Instant::now() >= retry.at);
        if retry_due || self.stamp.as_ref() != Some(&self.sources.stamp()) {
            self.runtime.rebuild_personal();
        }
    }

    /// A failed rebuild keeps the stamp, so the poll waits for the next save
    /// rather than failing every second. Pairs left out are read again on
    /// their own, since no save may come to bring them back.
    fn refresh_personal(&mut self) -> Result<(), Error> {
        let stamp = self.sources.stamp();
        let result = self.compile_personal();
        self.stamp = Some(stamp);
        self.pairs_retry = match result {
            Ok(Pairs::LeftOut) => Some(Retry::after(self.pairs_retry)),
            _ => None,
        };
        result.map(drop)
    }

    fn compile_personal(&mut self) -> Result<Pairs, Error> {
        let cancel = self.control(Arc::new(AtomicBool::new(false)), Deadline::never());
        let (rules, pairs) = self
            .sources
            .rules(&self.key, &cancel)
            .map_err(Error::unavailable)?;
        if rules == self.personal {
            return Ok(pairs);
        }
        let matcher = Arc::new(VocabularyMatcher::compile_with(
            &[],
            rules.clone(),
            &cancel,
        )?);
        let mut registry = self.runtime.registry();
        let bytes = registry.added_by(&matcher) + rules.estimated_bytes();
        let releasing = Registry::freed_by(&registry.personal) + registry.personal_bytes;
        let made_room = registry.make_room_for(bytes, releasing, &[])?;
        registry.track(&matcher);
        registry.personal_bytes = rules.estimated_bytes();
        let retired = std::mem::replace(&mut registry.personal, matcher);
        registry.personal_revision = registry.personal_revision.wrapping_add(1);
        drop(registry);
        drop(retired);
        drop(made_room);
        self.personal = rules;
        Ok(pairs)
    }

    /// Recompiles one project whose list predates the personal rules, from the
    /// terms it already has. It runs only while no request waits and holds no
    /// queue slot, so a refresh asked for meanwhile replaces it. `false` when
    /// no project was stale.
    fn recompile_stale(&self) -> bool {
        let stale = {
            let mut registry = self.runtime.registry();
            let used = registry.used();
            // It evicts no other project's list. One that can't fit stays
            // stale until its own refresh.
            registry.entries.iter().find_map(|(root, entry)| {
                let live = entry.live.as_ref()?;
                (entry.failure.is_none()
                    && live.personal_revision != registry.personal_revision
                    && !registry.pending.contains_key(&Some(root.clone()))
                    && fits(used, live.prepared.matcher.estimated_bytes()))
                .then(|| (root.clone(), live.prepared.clone()))
            })
        };
        let Some((root, prepared)) = stale else {
            return false;
        };
        let deadline = Deadline::after(REFRESH_BUDGET);
        let token = self.control(Arc::new(AtomicBool::new(false)), deadline);
        // New rules can grow a list past the size it was admitted at, so
        // the build itself stops at the room left beside the live lists.
        let used = self.runtime.registry().used();
        let result = contained(|| {
            let compiled =
                self.compile_within(&[&prepared.names], LIVE_BYTES.saturating_sub(used), &token);
            if deadline.expired() {
                return Err(Error::TooLarge);
            }
            self.runtime
                .republish(&root, &prepared.matcher, compiled?, &token)
        });
        // Only the worker's stop cuts it short. That is no failure of the
        // list, which stays stale.
        let Err(error) = result else { return true };
        if matches!(error, Error::Busy) {
            return true;
        }
        tracing::warn!(
            error = %error_chain(&error),
            "vocabulary recompile failed; retaining available snapshot"
        );
        if let Some(entry) = self.runtime.registry().untouched(&root, &prepared.matcher) {
            entry.failure = Some(if matches!(error, Error::TooLarge) {
                Failure::Limit
            } else {
                Failure::Refresh
            });
        }
        true
    }

    /// Walks `root` until `scan`, then publishes its names. `token` ends the
    /// job, and a cancelled one publishes nothing.
    fn refresh_project(
        &mut self,
        root: &ProjectRoot,
        scan: Deadline,
        cancel: &AtomicBool,
        token: &CancelToken,
    ) -> Result<(), Error> {
        self.runtime.halted(cancel)?;
        if root.is_gone().map_err(Error::unavailable)? {
            self.runtime.drop_gone(root);
            return Ok(());
        }
        if !self.runtime.persistent {
            return Ok(());
        }
        let (names, coverage) = match ProjectNames::scan(root, &mut self.collector, scan, token) {
            Ok(scanned) => scanned,
            // Only the root itself says whether it's gone. One that can't be
            // read for now keeps its names, and the failure is reported.
            Err(error) => {
                if root.is_gone().map_err(Error::unavailable)? {
                    self.runtime.drop_gone(root);
                    return Ok(());
                }
                return Err(error.into());
            }
        };
        let unchanged = self.runtime.registry().matcher_for(root, &names);
        let matcher = match unchanged {
            Some(matcher) => matcher,
            None => self.compile(&names, token)?,
        };
        tracing::debug!(
            entries = coverage.entries,
            hidden = coverage.hidden,
            symlinks = coverage.symlinks,
            unsupported = coverage.unsupported,
            repos = coverage.repos,
            forbidden = coverage.forbidden,
            unreadable = coverage.unreadable,
            completeness = ?coverage.completeness,
            ignore_bytes = coverage.ignore_bytes,
            found = names.found(),
            "vocabulary collection completed"
        );
        self.runtime
            .publish(root, Prepared { names, matcher }, cancel)?;
        Ok(())
    }

    fn compile(
        &self,
        names: &ProjectNames,
        token: &CancelToken,
    ) -> Result<Arc<VocabularyMatcher>, Error> {
        self.compile_within(&[names], usize::MAX, token)
    }

    fn compile_within(
        &self,
        parts: &[&ProjectNames],
        limit: usize,
        token: &CancelToken,
    ) -> Result<Arc<VocabularyMatcher>, Error> {
        if token.is_cancelled() {
            return Err(Error::Busy);
        }
        // The matcher keeps its own copy of the rules, so a copy that
        // cannot fit is never made.
        if self.personal.estimated_bytes() > limit {
            return Err(Error::TooLarge);
        }
        let matcher = ProjectNames::compile(parts, self.personal.clone(), limit, token)?;
        let matcher = Arc::new(matcher);
        if token.is_cancelled() {
            return Err(Error::Busy);
        }
        Ok(matcher)
    }

    /// A handler that asked logs its own failure, so only a background
    /// refresh's, or one whose requester left, is logged here. The reply
    /// reports the project as the job left it.
    fn conclude(
        &self,
        root: Option<&ProjectRoot>,
        cancel: &AtomicBool,
        result: Result<(), Error>,
        requester: Option<Requester>,
    ) {
        let current = self.finished(root, cancel, &result);
        match (requester, result) {
            (Some(Requester { project, reply }), result) => {
                let result = result.map(|()| self.runtime.registry().status(&project));
                if let Err(mpsc::SendError(Err(error))) = reply.send(result) {
                    tracing::warn!(
                        error = %error_chain(&error),
                        "vocabulary refresh failed; requester gone"
                    );
                }
            }
            (None, Err(error)) if current => tracing::warn!(
                error = %error_chain(&error),
                "vocabulary refresh failed; retaining available snapshot"
            ),
            (None, _) => {}
        }
    }

    /// Whether `result` is still the project's latest.
    fn finished(
        &self,
        root: Option<&ProjectRoot>,
        cancel: &AtomicBool,
        result: &Result<(), Error>,
    ) -> bool {
        let mut evicted = Removed::default();
        {
            let mut registry = self.runtime.registry();
            let key = root.cloned();
            if !registry
                .pending
                .get(&key)
                .is_some_and(|queued| std::ptr::eq(queued.cancel.as_ref(), cancel))
            {
                return false;
            }
            registry.pending.remove(&key);
            // A root dropped as gone keeps no mark, so a press at its new
            // path scans it at once (S6).
            let dropped = result.is_ok()
                && root.is_some_and(|root| !registry.entries.contains_key(root))
                && self.runtime.persistent;
            if dropped {
                registry.last_attempt.remove(&key);
            } else if registry.last_attempt.len() >= MAX_PROJECTS
                && !registry.last_attempt.contains_key(&key)
                && let Some(oldest) = registry
                    .last_attempt
                    .iter()
                    .min_by_key(|(_, at)| **at)
                    .map(|(key, _)| key.clone())
            {
                registry.last_attempt.remove(&oldest);
            }
            if !dropped {
                registry.last_attempt.insert(key, Instant::now());
            }
            if let Err(error) = result
                && let Some(root) = root
            {
                let failure = if matches!(error, Error::TooLarge) {
                    Failure::Limit
                } else {
                    Failure::Refresh
                };
                if let Some(entry) = registry.entries.get_mut(root) {
                    entry.failure = Some(failure);
                } else {
                    evicted = registry.make_room(root);
                    registry.entries.insert(
                        root.clone(),
                        Entry {
                            live: None,
                            failure: Some(failure),
                            used: Instant::now(),
                        },
                    );
                }
            }
        }
        drop(evicted);
        true
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::extract::LocalExtractor;
    use crate::project::Identity;
    use crate::{
        Candidate, Coverage, Discovery, Source, SourceKind, Term, discover::LocalCollector,
    };
    use aria_kit::transcription::Writing;
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;

    fn key() -> impl Fn() -> Result<Arc<AtRest>, AtRestError> + Send + 'static {
        || Ok(Arc::new(AtRest::for_tests()))
    }

    /// Your dictionary in `directory`, with no pairs learned.
    fn personal(directory: &Path) -> PersonalSources {
        PersonalSources::new(
            Arc::new(Dictionary::new(directory.join("dictionary.txt"))),
            Vec::new(),
            |_, _| Ok(Vec::new()),
        )
    }

    /// Captures only this thread's logs.
    struct CapturedLogs {
        bytes: Arc<Mutex<Vec<u8>>>,
        _subscriber: tracing::subscriber::DefaultGuard,
        // With one dispatcher, the first thread at a callsite caches its
        // interest for every thread. A second keeps tracing asking each thread.
        _second: tracing::Dispatch,
    }

    impl CapturedLogs {
        fn start() -> Self {
            let bytes = Arc::new(Mutex::new(Vec::new()));
            let sink = Sink(Arc::clone(&bytes));
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || sink.clone())
                .with_max_level(tracing::Level::TRACE)
                .with_ansi(false)
                .finish();
            Self {
                bytes,
                _subscriber: tracing::subscriber::set_default(subscriber),
                _second: tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()),
            }
        }

        fn text(&self) -> String {
            String::from_utf8(self.bytes.lock().unwrap().clone()).unwrap()
        }
    }

    #[derive(Clone)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    pub(crate) fn directory(path: &Path) -> Directory {
        Directory::new(path.to_path_buf()).unwrap()
    }

    /// A home folder beside the test's projects.
    fn home(base: &Path) -> PathBuf {
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        home
    }

    fn resolver(base: &Path) -> ProjectResolver {
        ProjectResolver::new(home(base))
    }

    fn found(runtime: &Runtime, folder: &Directory) -> Project {
        runtime
            .resolve(folder, Deadline::never(), &CancelToken::never())
            .unwrap()
            .expect("a project")
    }

    fn root_of(runtime: &Runtime, folder: &Directory) -> ProjectRoot {
        found(runtime, folder).root().clone()
    }

    /// A press's names, taken as dictation takes them.
    fn press(runtime: &Runtime, folder: Option<&Directory>) -> Arc<VocabularyMatcher> {
        let project = folder.map(|folder| found(runtime, folder));
        runtime.names(project.as_ref())
    }

    /// A settings file under `home` with the given vocabulary section.
    fn settings_with(home: &Path, vocabulary: &str) -> Arc<SettingsStore> {
        let path = home.join("settings.toml");
        std::fs::write(&path, format!("[dictation.vocabulary]\n{vocabulary}\n")).unwrap();
        let cache = aria_settings::SettingsCache::open(path, home.to_path_buf()).unwrap();
        Arc::new(SettingsStore::new(Arc::new(cache)))
    }

    fn settings(home: &Path) -> Arc<SettingsStore> {
        settings_with(home, "enabled = true")
    }

    pub(crate) fn local_runtime(
        root: &Path,
    ) -> (Arc<Runtime>, Worker<LocalCollector<LocalExtractor>>) {
        Runtime::new_with(
            true,
            key(),
            personal(root),
            settings(root),
            resolver(root),
            LocalCollector::new(LocalExtractor, home(root)),
        )
    }

    /// Names no entry holds, to stand for bytes something else keeps live.
    fn filler() -> Arc<Lists> {
        let matcher = Arc::new(VocabularyMatcher::default());
        Arc::clone(prepared(&matcher).names.lists())
    }

    fn prepared(matcher: &Arc<VocabularyMatcher>) -> Prepared {
        let names = ProjectNames::select::<std::convert::Infallible>(
            &std::fs::File::open("/").unwrap(),
            &[],
            &HashMap::new(),
            Completeness::Whole,
            &CancelToken::never(),
        )
        .unwrap();
        Prepared {
            names,
            matcher: Arc::clone(matcher),
        }
    }

    /// A folder whose current list dictation uses.
    fn is_ready(status: &Status) -> bool {
        matches!(
            status,
            Status::Folder { list: Some(list), activity: Activity::Idle, .. } if !list.is_stale
        )
    }

    fn unlisted(folder: &Directory, activity: Activity) -> Status {
        Status::Folder {
            project_root: Some(canonical(folder)),
            list: None,
            activity,
        }
    }

    fn list(status: &Status) -> &List {
        match status {
            Status::Folder {
                list: Some(list), ..
            } => list,
            other => panic!("no list in {other:?}"),
        }
    }

    pub(crate) fn project(base: &Path, name: &str) -> Directory {
        let path = base.join(name);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("notes.txt"), "URLSession vex16").unwrap();
        directory(&path)
    }

    pub(crate) fn edit_dictionary(root: &Path, worker: &mut Worker<impl Collector>, words: &str) {
        std::fs::write(root.join("dictionary.txt"), words).unwrap();
        worker.refresh_personal().unwrap();
    }

    /// Whether anything woke the worker since it last looked.
    pub(crate) fn was_woken(worker: &Worker<impl Collector>) -> bool {
        worker.wake.try_recv().is_ok()
    }

    /// Recompiles one list left stale by new personal rules, as the idle
    /// worker does.
    pub(crate) fn recompile_stale(worker: &Worker<impl Collector>) -> bool {
        worker.recompile_stale()
    }

    /// What a press in `folder` types for "tools forward slash run". A path
    /// name glues the slash to it: `tools/run`.
    fn typed_after_tools(runtime: &Runtime, folder: &Directory) -> Option<String> {
        press(runtime, Some(folder))
            .correct_spoken("tools forward slash run", Writing::Commands)
            .map(|result| result.text)
    }

    /// A rescan that finds the same names keeps the matcher it has, and
    /// counts its memory once.
    #[test]
    fn a_rescan_with_the_same_names_reuses_its_matcher() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, mut worker) = local_runtime(temporary.path());
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let root = root_of(&runtime, &selected);
        let (before, bytes) = {
            let mut registry = runtime.registry();
            (live_matcher(&registry, &root), registry.live_bytes())
        };

        refresh_once(&runtime, &mut worker, &selected).unwrap();

        let mut registry = runtime.registry();
        assert!(Arc::ptr_eq(&before, &live_matcher(&registry, &root)));
        assert_eq!(registry.live_bytes(), bytes);
    }

    /// A list built under older personal rules is never reused, though its
    /// names are the same.
    #[test]
    fn a_list_built_under_older_rules_is_not_reused() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, mut worker) = local_runtime(temporary.path());
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let root = root_of(&runtime, &selected);
        let mut registry = runtime.registry();
        let names = registry.entries[&root]
            .live
            .as_ref()
            .unwrap()
            .prepared
            .names
            .clone();
        assert!(registry.matcher_for(&root, &names).is_some());

        // What a personal rules change does.
        registry.personal_revision += 1;

        assert!(registry.matcher_for(&root, &names).is_none());
    }

    fn live_matcher(registry: &Registry, root: &ProjectRoot) -> Arc<VocabularyMatcher> {
        Arc::clone(
            &registry.entries[root]
                .live
                .as_ref()
                .unwrap()
                .prepared
                .matcher,
        )
    }

    struct StaticCollector {
        root: PathBuf,
        fails: bool,
    }

    impl Collector for StaticCollector {
        type Error = std::convert::Infallible;

        fn collect(
            &mut self,
            selected: &Directory,
            deadline: Deadline,
            _cancel: &CancelToken,
        ) -> Result<Discovery, collection::Error<Self::Error>> {
            if self.fails {
                return Err(collection::Error::InvalidOutput);
            }
            Ok(Discovery {
                selected: selected.as_path().to_path_buf(),
                root: self.root.clone(),
                identity: Identity::of(selected.as_path())?,
                sources: vec![Source {
                    relative_path: "aria-kit".into(),
                    kind: SourceKind::DirectoryName,
                    candidates: vec![Candidate {
                        canonical: "aria-kit".into(),
                        span: 0..8,
                    }],
                }],
                folders: HashMap::from([("aria-kit".into(), 1), ("tools".into(), 1)]),
                coverage: Coverage {
                    entries: 1,
                    ignore_bytes: 8,
                    completeness: if deadline.expired() {
                        Completeness::OutOfTime
                    } else {
                        Completeness::Whole
                    },
                    ..Coverage::default()
                },
            })
        }
    }

    #[test]
    fn injected_collection_publishes_corrections() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let root = selected.as_path().canonicalize().unwrap();
        let collector = StaticCollector { root, fails: false };
        let (runtime, mut worker) = Runtime::new_with(
            true,
            key(),
            personal(temporary.path()),
            settings(temporary.path()),
            resolver(temporary.path()),
            collector,
        );
        runtime.prepare(&found(&runtime, &selected));
        let Command { cancel, .. } = runtime.take_queued().unwrap();
        let result = worker.refresh_project(
            &root_of(&runtime, &selected),
            Deadline::never(),
            &cancel,
            &CancelToken::never(),
        );
        worker.finished(Some(&root_of(&runtime, &selected)), &cancel, &result);
        result.unwrap();
        assert!(is_ready(
            &runtime.registry().status(&found(&runtime, &selected))
        ));

        let snapshot = press(&runtime, Some(&selected));
        assert_eq!(
            snapshot.correct("Use ARIA dash kit.").as_deref(),
            Some("Use aria-kit.")
        );
    }

    fn static_runtime(
        base: &Path,
        selected: &Directory,
    ) -> (Arc<Runtime>, Worker<StaticCollector>) {
        let collector = StaticCollector {
            root: selected.as_path().canonicalize().unwrap(),
            fails: false,
        };
        Runtime::new_with(
            true,
            key(),
            personal(base),
            settings(base),
            resolver(base),
            collector,
        )
    }

    /// Panics on its first scan, then scans as `StaticCollector` does.
    struct PanicOnceCollector {
        inner: StaticCollector,
        panicked: bool,
    }

    impl Collector for PanicOnceCollector {
        type Error = std::convert::Infallible;

        fn collect(
            &mut self,
            selected: &Directory,
            deadline: Deadline,
            cancel: &CancelToken,
        ) -> Result<Discovery, collection::Error<Self::Error>> {
            if !self.panicked {
                self.panicked = true;
                panic!("scan failed");
            }
            self.inner.collect(selected, deadline, cancel)
        }
    }

    #[test]
    fn a_job_that_panics_fails_its_reply_and_the_next_one_runs() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let collector = PanicOnceCollector {
            inner: StaticCollector {
                root: selected.as_path().canonicalize().unwrap(),
                fails: false,
            },
            panicked: false,
        };
        let (runtime, worker) = Runtime::new_with(
            true,
            key(),
            personal(temporary.path()),
            settings(temporary.path()),
            resolver(temporary.path()),
            collector,
        );
        let thread = worker.spawn().unwrap();

        let failed = runtime.refresh(Some(selected.clone()), &CancelToken::never());
        let next = runtime.refresh(Some(selected), &CancelToken::never());

        assert!(matches!(failed, Err(Error::Unavailable(None))));
        assert!(is_ready(&next.unwrap()));
        drop(thread);
    }

    /// Sends the QoS class of the thread it scans on, then scans as
    /// `StaticCollector` does.
    #[cfg(target_os = "macos")]
    struct ClassReportingCollector {
        inner: StaticCollector,
        class: mpsc::Sender<u32>,
    }

    #[cfg(target_os = "macos")]
    impl Collector for ClassReportingCollector {
        type Error = std::convert::Infallible;

        #[allow(unsafe_code, reason = "reading the QoS back has no safe binding")]
        fn collect(
            &mut self,
            selected: &Directory,
            deadline: Deadline,
            cancel: &CancelToken,
        ) -> Result<Discovery, collection::Error<Self::Error>> {
            unsafe extern "C" {
                fn qos_class_self() -> u32;
            }
            // SAFETY: the call takes no arguments and only reads the calling
            // thread's QoS class.
            self.class.send(unsafe { qos_class_self() }).unwrap();
            self.inner.collect(selected, deadline, cancel)
        }
    }

    /// The worker runs below the default class, so a decode gets the CPU
    /// first.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_worker_runs_at_utility_priority() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (class_tx, class) = mpsc::channel();
        let (runtime, worker) = Runtime::new_with(
            true,
            key(),
            personal(temporary.path()),
            settings(temporary.path()),
            resolver(temporary.path()),
            ClassReportingCollector {
                inner: StaticCollector {
                    root: selected.as_path().canonicalize().unwrap(),
                    fails: false,
                },
                class: class_tx,
            },
        );
        let thread = worker.spawn().unwrap();

        runtime
            .refresh(Some(selected), &CancelToken::never())
            .unwrap();

        assert_eq!(class.recv().unwrap(), cidre::dispatch::QosClass::UTILITY.0);
        drop(thread);
    }

    pub(crate) fn refresh_once<C: Collector>(
        runtime: &Runtime,
        worker: &mut Worker<C>,
        selected: &Directory,
    ) -> Result<Status, Error> {
        refresh_within(runtime, worker, selected, Deadline::never())
    }

    /// A refresh whose walk stops at `scan`.
    fn refresh_within<C: Collector>(
        runtime: &Runtime,
        worker: &mut Worker<C>,
        selected: &Directory,
        scan: Deadline,
    ) -> Result<Status, Error> {
        runtime.prepare(&found(runtime, selected));
        let Command { cancel, .. } = runtime.take_queued().unwrap();
        let result = worker.refresh_project(
            &root_of(runtime, selected),
            scan,
            &cancel,
            &CancelToken::never(),
        );
        let root = root_of(runtime, selected);
        worker.finished(Some(&root), &cancel, &result);
        result.map(|()| runtime.registry().status(&found(runtime, selected)))
    }

    /// A scan past its deadline keeps the names it found, marked partial,
    /// and publishes them in place of the last list.
    #[test]
    fn a_scan_past_its_deadline_goes_live() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, mut worker) = static_runtime(temporary.path(), &selected);
        refresh_once(&runtime, &mut worker, &selected).unwrap();

        let status = refresh_within(
            &runtime,
            &mut worker,
            &selected,
            Deadline::after(Duration::ZERO),
        )
        .unwrap();

        assert!(is_ready(&status));
        assert_eq!(list(&status).completeness, Completeness::OutOfTime);
        assert_eq!(
            press(&runtime, Some(&selected))
                .correct("Use ARIA dash kit.")
                .as_deref(),
            Some("Use aria-kit.")
        );
    }

    /// Names live only in memory, so a runtime started after one that
    /// scanned a project has none of its names (case 12). A one-off runtime
    /// never scans, so it never has any.
    #[test]
    fn a_restart_starts_empty() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, mut worker) = local_runtime(temporary.path());
        assert!(is_ready(
            &refresh_once(&runtime, &mut worker, &selected).unwrap()
        ));
        drop((runtime, worker));
        let (restarted, mut worker) = Runtime::new_with(
            false,
            key(),
            personal(temporary.path()),
            settings(temporary.path()),
            resolver(temporary.path()),
            LocalCollector::new(LocalExtractor, home(temporary.path())),
        );

        let status = refresh_once(&restarted, &mut worker, &selected).unwrap();

        assert_eq!(status, unlisted(&selected, Activity::Idle));
        assert_eq!(
            press(&restarted, Some(&selected)).correct("notes dot txt"),
            None
        );
    }

    #[test]
    fn a_failed_walk_keeps_the_walked_folder_names() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, mut worker) = static_runtime(temporary.path(), &selected);
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        worker.collector.fails = true;

        refresh_once(&runtime, &mut worker, &selected).unwrap_err();

        assert_eq!(
            typed_after_tools(&runtime, &selected).as_deref(),
            Some("tools/run")
        );
    }

    #[test]
    fn a_poisoned_registry_still_serves_the_next_refresh() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, mut worker) = static_runtime(temporary.path(), &selected);
        let poisoner = Arc::clone(&runtime);
        std::thread::spawn(move || {
            let _registry = poisoner.registry.lock().unwrap();
            panic!("poison the registry");
        })
        .join()
        .unwrap_err();
        assert!(runtime.registry.is_poisoned());

        let result = refresh_once(&runtime, &mut worker, &selected);

        assert!(is_ready(&result.unwrap()));
        assert!(is_ready(
            &runtime
                .status(Some(selected), &CancelToken::never())
                .unwrap()
        ));
    }

    #[test]
    fn a_refresh_whose_requester_left_logs_its_failure() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, worker) = static_runtime(temporary.path(), &selected);
        let (reply, receiver) = mpsc::channel();
        drop(receiver);
        let logs = CapturedLogs::start();

        worker.conclude(
            Some(&root_of(&runtime, &selected)),
            &AtomicBool::new(false),
            Err(Error::Unavailable(None)),
            Some(Requester {
                project: found(&runtime, &selected),
                reply,
            }),
        );

        let log = logs.text();
        assert!(log.contains("requester gone"), "{log}");
    }

    #[test]
    fn a_failure_that_arrives_after_the_requester_left_is_logged() {
        let (reply, response) = mpsc::channel();
        reply.send(Err(Error::TooLarge)).unwrap();
        let cancel = CancelToken::new();
        cancel.cancel();
        let logs = CapturedLogs::start();

        let result = await_reply(response, &cancel);

        assert!(matches!(result, Err(Error::Cancelled)));
        let log = logs.text();
        assert!(log.contains("requester gone"), "{log}");
    }

    #[test]
    fn a_cancelled_wait_leaves_the_worker_without_a_requester() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, worker) = static_runtime(temporary.path(), &selected);
        let left = Arc::new(AtomicBool::new(false));
        let cancel = {
            let left = Arc::clone(&left);
            CancelToken::from_fn(move || left.load(Ordering::Acquire))
        };
        let waiting = {
            let runtime = Arc::clone(&runtime);
            std::thread::spawn(move || runtime.refresh(Some(selected), &cancel))
        };
        let Command {
            requester: Some(Requester { reply, .. }),
            ..
        } = worker.requests.recv().unwrap()
        else {
            panic!("refresh expected")
        };

        left.store(true, Ordering::Release);

        assert!(matches!(waiting.join().unwrap(), Err(Error::Cancelled)));
        assert!(reply.send(Err(Error::Busy)).is_err());
    }

    #[test]
    fn injected_collection_cannot_publish_evidence_from_another_root() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let collector = StaticCollector {
            root: temporary.path().join("other-project"),
            fails: false,
        };
        let (runtime, mut worker) = Runtime::new_with(
            true,
            key(),
            personal(temporary.path()),
            settings(temporary.path()),
            resolver(temporary.path()),
            collector,
        );
        runtime.prepare(&found(&runtime, &selected));
        let Command { cancel, .. } = runtime.take_queued().unwrap();
        let result = worker.refresh_project(
            &root_of(&runtime, &selected),
            Deadline::never(),
            &cancel,
            &CancelToken::never(),
        );
        worker.finished(Some(&root_of(&runtime, &selected)), &cancel, &result);
        assert!(result.is_err());
        assert!(matches!(
            runtime.registry().status(&found(&runtime, &selected)),
            Status::Folder { list: None, .. }
        ));
        assert_eq!(
            press(&runtime, Some(&selected)).correct("aria dash kit"),
            None
        );
    }

    #[test]
    fn a_request_without_a_directory_uses_the_configured_one() {
        let root = tempfile::tempdir().unwrap();
        let configured = project(root.path(), "configured");
        let (runtime, mut worker) = Runtime::new_with(
            true,
            key(),
            personal(root.path()),
            settings_with(
                root.path(),
                &format!("enabled = true\ndir = {:?}", configured.as_path()),
            ),
            resolver(root.path()),
            LocalCollector::new(LocalExtractor, home(root.path())),
        );
        runtime.prepare(&found(&runtime, &configured));
        let Command { cancel, .. } = runtime.take_queued().unwrap();
        let result = worker.refresh_project(
            &root_of(&runtime, &configured),
            Deadline::never(),
            &cancel,
            &CancelToken::never(),
        );
        worker.finished(Some(&root_of(&runtime, &configured)), &cancel, &result);

        let status = runtime.status(None, &CancelToken::never()).unwrap();

        assert!(is_ready(&status));
        assert_eq!(
            status,
            runtime.registry().status(&found(&runtime, &configured))
        );
    }

    #[test]
    fn a_scan_cut_short_publishes_a_ready_partial_list() {
        let root = tempfile::tempdir().unwrap();
        let selected = project(root.path(), "aria-kit");
        std::fs::write(selected.as_path().join("Cargo.toml"), "").unwrap();
        let mut deep = selected.as_path().to_path_buf();
        for _ in 0..17 {
            deep.push("nested");
        }
        std::fs::create_dir_all(&deep).unwrap();
        let (runtime, mut worker) = local_runtime(root.path());
        runtime.prepare(&found(&runtime, &selected));
        let Command { cancel, .. } = runtime.take_queued().unwrap();

        let root = root_of(&runtime, &selected);
        let result =
            worker.refresh_project(&root, Deadline::never(), &cancel, &CancelToken::never());
        worker.finished(Some(&root), &cancel, &result);

        result.unwrap();
        let status = runtime.registry().status(&found(&runtime, &selected));
        assert!(is_ready(&status));
        assert_eq!(list(&status).completeness, Completeness::Partial);
        assert_eq!((list(&status).terms, list(&status).found), (3, 3));
    }

    #[test]
    fn a_lookup_that_fails_fails_status_instead_of_reporting_no_project() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, _worker) = local_runtime(temporary.path());
        let cancelled = CancelToken::new();
        cancelled.cancel();

        let status = runtime.status(Some(selected), &cancelled);

        let error = status.unwrap_err();
        assert!(matches!(error, Error::Resolve(project::Error::Cancelled)));
        assert_eq!(RpcErrorCode::from(&error), RpcErrorCode::Cancelled);
    }

    #[test]
    fn a_failed_lookup_keeps_its_cause_on_the_wire() {
        let unreadable = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        for (error, code) in [
            (project::Error::OutOfTime, RpcErrorCode::Busy),
            (project::Error::NotAFolder, RpcErrorCode::InvalidRequest),
            (
                project::Error::Unreadable(unreadable),
                RpcErrorCode::Internal,
            ),
        ] {
            assert_eq!(RpcErrorCode::from(&Error::Resolve(error)), code);
        }
    }

    #[test]
    fn a_disabled_vocabulary_reports_disabled() {
        let root = tempfile::tempdir().unwrap();
        let selected = project(root.path(), "project");
        let (runtime, _worker) = Runtime::new_with(
            true,
            key(),
            personal(root.path()),
            settings_with(root.path(), "enabled = false"),
            resolver(root.path()),
            LocalCollector::new(LocalExtractor, home(root.path())),
        );

        let status = runtime
            .status(Some(selected), &CancelToken::never())
            .unwrap();

        assert_eq!(status, Status::Disabled);
    }

    #[test]
    fn a_change_without_a_directory_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let (runtime, _worker) = local_runtime(root.path());

        assert!(matches!(
            runtime.refresh(None, &CancelToken::never()),
            Err(Error::NoDirectory)
        ));
        assert!(matches!(
            runtime.forget(None, &CancelToken::never()),
            Err(Error::NoDirectory)
        ));
    }

    /// A project K2 dropped is scanned again on its next press, even
    /// within 30 s of its last scan (S6).
    #[test]
    fn a_press_rescans_a_project_k2_dropped() {
        let temporary = tempfile::tempdir().unwrap();
        let others: Vec<Directory> = (0..MAX_PROJECTS)
            .map(|index| project(temporary.path(), &format!("other-{index}")))
            .collect();
        let dropped = project(temporary.path(), "dropped");
        let (runtime, mut worker) = local_runtime(temporary.path());
        for other in &others[..MAX_PROJECTS - 1] {
            refresh_once(&runtime, &mut worker, other).unwrap();
        }
        // Scanned last, so its scan is the newest, but used longest ago.
        refresh_once(&runtime, &mut worker, &dropped).unwrap();
        for other in &others[..MAX_PROJECTS - 1] {
            drop(press(&runtime, Some(other)));
        }
        refresh_once(&runtime, &mut worker, &others[MAX_PROJECTS - 1]).unwrap();
        let root = root_of(&runtime, &dropped);
        assert!(!runtime.registry().entries.contains_key(&root));

        drop(press(&runtime, Some(&dropped)));

        assert!(runtime.registry().pending.contains_key(&Some(root)));
    }

    #[test]
    fn cold_admission_coalesces_and_bounds_work_without_filesystem_access() {
        let root = tempfile::tempdir().unwrap();
        let (runtime, _worker) = local_runtime(root.path());
        for index in 0..100 {
            let selected = project(root.path(), &format!("cold-{index}"));
            let snapshot = press(&runtime, Some(&selected));
            assert_eq!(snapshot.term_count(), 0);
        }
        let registry = runtime.registry.lock().unwrap();
        assert_eq!(registry.pending.len(), MAX_QUEUED_SCANS);
        assert!(registry.entries.len() <= MAX_PROJECTS);
        assert!(registry.last_attempt.len() <= MAX_PROJECTS);
    }

    #[test]
    fn admitted_snapshots_survive_personal_deletion_and_refresh() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("dictionary.txt"), "db2\n").unwrap();
        let (runtime, mut worker) = local_runtime(root.path());
        worker.initialize_personal().unwrap();
        let admitted = press(&runtime, None);
        assert_eq!(admitted.correct("d b two").as_deref(), Some("db2"));
        std::fs::remove_file(root.path().join("dictionary.txt")).unwrap();

        worker.refresh_personal().unwrap();

        assert_eq!(press(&runtime, None).correct("d b two"), None);
        assert_eq!(admitted.correct("d b two").as_deref(), Some("db2"));
    }

    #[test]
    fn pairs_that_failed_to_read_come_back_with_no_edit() {
        let temporary = tempfile::tempdir().unwrap();
        let dictionary = temporary.path().join("dictionary.txt");
        std::fs::write(&dictionary, "db2\n").unwrap();
        let fails = Arc::new(AtomicBool::new(true));
        let sources = {
            let fails = Arc::clone(&fails);
            PersonalSources::new(
                Arc::new(Dictionary::new(dictionary)),
                Vec::new(),
                move |_, _| {
                    if fails.load(Ordering::Acquire) {
                        return Err("memory is locked".into());
                    }
                    Ok(vec![("deebee".to_owned(), "db2".to_owned())])
                },
            )
        };
        let (runtime, mut worker) = Runtime::new_with(
            true,
            key(),
            sources,
            settings(temporary.path()),
            resolver(temporary.path()),
            LocalCollector::new(LocalExtractor, home(temporary.path())),
        );
        worker.initialize_personal().unwrap();
        let without = worker.personal.clone();

        fails.store(false, Ordering::Release);
        let retry = worker.pairs_retry.expect("a retry for the pairs left out");
        worker.pairs_retry = Some(Retry {
            at: Instant::now(),
            ..retry
        });
        worker.check_sources();
        assert!(runtime.take_queued().is_some());
        worker.refresh_personal().unwrap();

        assert!(worker.personal != without);
        assert!(worker.pairs_retry.is_none());
    }

    #[test]
    fn an_added_word_corrects_after_the_next_refresh() {
        let root = tempfile::tempdir().unwrap();
        let (runtime, mut worker) = local_runtime(root.path());
        assert_eq!(runtime.add_word("db2").unwrap(), AddWordOutcome::Added);
        assert_eq!(
            runtime.add_word("db2").unwrap(),
            AddWordOutcome::AlreadyListed
        );
        assert_eq!(runtime.list_words().unwrap(), ["db2"]);
        let invalid = runtime.add_word("# note").unwrap_err();
        assert_eq!(RpcErrorCode::from(&invalid), RpcErrorCode::InvalidRequest);
        worker.refresh_personal().unwrap();
        assert_eq!(
            press(&runtime, None).correct("d b two").as_deref(),
            Some("db2")
        );
    }

    #[test]
    fn a_removed_word_stops_correcting() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("dictionary.txt"), "db2\n").unwrap();
        let (runtime, mut worker) = local_runtime(root.path());
        worker.initialize_personal().unwrap();
        assert_eq!(
            runtime.remove_word("db2").unwrap(),
            RemoveWordOutcome::Removed
        );
        assert_eq!(
            runtime.remove_word("db2").unwrap(),
            RemoveWordOutcome::NotListed
        );
        assert!(runtime.list_words().unwrap().is_empty());
        worker.refresh_personal().unwrap();
        assert_eq!(press(&runtime, None).correct("d b two"), None);
    }

    #[test]
    fn a_removed_word_stops_correcting_when_memorys_pairs_fail_to_read() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("dictionary.txt"), "db2\n").unwrap();
        let failing = Arc::new(AtomicBool::new(false));
        let sources = PersonalSources::new(
            Arc::new(Dictionary::new(root.path().join("dictionary.txt"))),
            Vec::new(),
            {
                let failing = Arc::clone(&failing);
                move |_, _| {
                    if failing.load(Ordering::Acquire) {
                        Err("memory is unreadable".into())
                    } else {
                        Ok(vec![("vexy".into(), "db2".into())])
                    }
                }
            },
        );
        let (runtime, mut worker) = Runtime::new_with(
            true,
            key(),
            sources,
            settings(root.path()),
            resolver(root.path()),
            LocalCollector::new(LocalExtractor, home(root.path())),
        );
        worker.initialize_personal().unwrap();
        assert_eq!(
            press(&runtime, None).correct("vexy").as_deref(),
            Some("db2")
        );
        failing.store(true, Ordering::Release);

        runtime.remove_word("db2").unwrap();
        worker.refresh_personal().unwrap();

        let matcher = press(&runtime, None);
        assert_eq!(matcher.correct("d b two"), None);
        assert_eq!(matcher.correct("vexy"), None);
    }

    /// Memory's pairs as the CLI and the backlog keep them: a SQLite
    /// database holding one pair, for `db2`.
    fn memory_with_pair(directory: &Path) -> PathBuf {
        let database = directory.join("memory.db");
        rusqlite::Connection::open(&database)
            .unwrap()
            .execute_batch(
                "CREATE TABLE derived_pairs (misheard TEXT, correct TEXT);
                 INSERT INTO derived_pairs VALUES ('vexy', 'db2');",
            )
            .unwrap();
        database
    }

    /// Your dictionary in `directory`, and the pairs in `database`, read as
    /// memory reads them. `reads` counts each read of the pairs.
    fn personal_with_memory(
        directory: &Path,
        database: &Path,
        reads: &Arc<AtomicUsize>,
    ) -> PersonalSources {
        let reads = Arc::clone(reads);
        let pairs = database.to_owned();
        PersonalSources::new(
            Arc::new(Dictionary::new(directory.join("dictionary.txt"))),
            aria_platform::sqlite::stored_files(database).into(),
            move |_, _| {
                reads.fetch_add(1, Ordering::AcqRel);
                let connection = rusqlite::Connection::open(&pairs)?;
                let mut statement =
                    connection.prepare("SELECT misheard, correct FROM derived_pairs")?;
                let pairs = statement
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(pairs)
            },
        )
    }

    /// Every commit to memory's database changes the personal sources'
    /// stamp: in place in rollback mode, in the write-ahead log in WAL
    /// mode, and after a checkpoint resets that log, when the next commit
    /// writes it again from its start at the same length.
    #[test]
    fn each_commit_to_memory_changes_the_sources_stamp() {
        for (journal, checkpoint) in [
            ("DELETE", None),
            ("WAL", None),
            ("WAL", Some("PASSIVE")),
            ("WAL", Some("RESTART")),
            ("WAL", Some("TRUNCATE")),
        ] {
            let temporary = tempfile::tempdir().unwrap();
            let database = memory_with_pair(temporary.path());
            let sources =
                personal_with_memory(temporary.path(), &database, &Arc::new(AtomicUsize::new(0)));
            let connection = rusqlite::Connection::open(&database).unwrap();
            connection
                .pragma_update(None, "journal_mode", journal)
                .unwrap();
            for commit in 0..200 {
                let before = sources.stamp();
                // The same length each time, so only the write itself shows.
                let correct = if commit % 2 == 0 { "db3" } else { "db2" };
                connection
                    .execute("UPDATE derived_pairs SET correct = ?1", [correct])
                    .unwrap();

                assert!(
                    sources.stamp() != before,
                    "{journal} {checkpoint:?}: commit {commit} left the stamp"
                );
                if let Some(checkpoint) = checkpoint {
                    connection
                        .query_row(&format!("PRAGMA wal_checkpoint({checkpoint})"), [], |_| {
                            Ok(())
                        })
                        .unwrap();
                }
            }
        }
    }

    /// The personal rules rebuild once per change to a source: a dictionary
    /// edit, an editor's rename-save, and a pair the CLI forgot. A check
    /// with no change queues nothing, and reads no source (section 4).
    #[test]
    fn the_personal_rules_rebuild_once_per_source_change() {
        let temporary = tempfile::tempdir().unwrap();
        let dictionary = temporary.path().join("dictionary.txt");
        std::fs::write(&dictionary, "db2\n").unwrap();
        let database = memory_with_pair(temporary.path());
        let reads = Arc::new(AtomicUsize::new(0));
        let (runtime, mut worker) = Runtime::new_with(
            true,
            key(),
            personal_with_memory(temporary.path(), &database, &reads),
            settings(temporary.path()),
            resolver(temporary.path()),
            LocalCollector::new(LocalExtractor, home(temporary.path())),
        );
        worker.initialize_personal().unwrap();
        assert_eq!(
            press(&runtime, None).correct("vexy").as_deref(),
            Some("db2")
        );
        let rebuilt = |worker: &mut Worker<_>| {
            let Some(Command {
                root: None, cancel, ..
            }) = runtime.take_queued()
            else {
                return false;
            };
            let result = worker.refresh_personal();
            worker.finished(None, &cancel, &result);
            result.unwrap();
            true
        };
        let unchanged = |worker: &mut Worker<_>| {
            worker.check_sources();
            !rebuilt(worker)
        };
        assert!(unchanged(&mut worker));
        assert_eq!(reads.load(Ordering::Acquire), 1);

        std::fs::write(&dictionary, "db2\nvex16\n").unwrap();
        worker.check_sources();
        assert!(rebuilt(&mut worker));
        assert!(unchanged(&mut worker));
        assert_eq!(reads.load(Ordering::Acquire), 2);
        assert_eq!(
            press(&runtime, None).correct("vex sixteen").as_deref(),
            Some("vex16")
        );

        let saved = temporary.path().join("dictionary.txt.saving");
        std::fs::write(&saved, "db2\n").unwrap();
        std::fs::rename(&saved, &dictionary).unwrap();
        worker.check_sources();
        assert!(rebuilt(&mut worker));
        assert!(unchanged(&mut worker));
        assert_eq!(reads.load(Ordering::Acquire), 3);
        assert_eq!(press(&runtime, None).correct("vex sixteen"), None);

        rusqlite::Connection::open(&database)
            .unwrap()
            .execute("DELETE FROM derived_pairs", [])
            .unwrap();
        worker.check_sources();
        assert!(rebuilt(&mut worker));
        assert!(unchanged(&mut worker));
        assert_eq!(reads.load(Ordering::Acquire), 4);
        assert_eq!(press(&runtime, None).correct("vexy"), None);
    }

    /// A scan reads no personal source, and a press with no project queues
    /// no rebuild: only a change to a source does.
    #[test]
    fn scans_and_presses_leave_the_personal_sources_unread() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        std::fs::write(temporary.path().join("dictionary.txt"), "db2\n").unwrap();
        let database = memory_with_pair(temporary.path());
        let reads = Arc::new(AtomicUsize::new(0));
        let (runtime, mut worker) = Runtime::new_with(
            true,
            key(),
            personal_with_memory(temporary.path(), &database, &reads),
            settings(temporary.path()),
            resolver(temporary.path()),
            LocalCollector::new(LocalExtractor, home(temporary.path())),
        );
        worker.initialize_personal().unwrap();
        drop(press(&runtime, None));
        assert!(runtime.registry().pending.is_empty());
        let thread = worker.spawn().unwrap();

        runtime
            .refresh(Some(selected), &CancelToken::never())
            .unwrap();

        drop(thread);
        assert_eq!(reads.load(Ordering::Acquire), 1);
    }

    #[test]
    fn a_dictionary_edit_recompiles_each_ready_folder_without_rescanning() {
        let root = tempfile::tempdir().unwrap();
        let [first, second] = ["Aria-Kit", "Other-Kit"].map(|name| project(root.path(), name));
        let crates = first.as_path().join("crates");
        std::fs::create_dir(&crates).unwrap();
        std::fs::write(crates.join("lib.rs"), "").unwrap();
        let heads = first.as_path().join(".git/refs/heads/feature");
        std::fs::create_dir_all(&heads).unwrap();
        std::fs::write(heads.join("login"), "0\n").unwrap();
        let (runtime, worker) = local_runtime(root.path());
        let thread = worker.spawn().unwrap();
        let never = CancelToken::never();
        let first_ready = runtime.refresh(Some(first.clone()), &never).unwrap();
        let second_ready = runtime.refresh(Some(second.clone()), &never).unwrap();
        assert_eq!(runtime.add_word("db2").unwrap(), AddWordOutcome::Added);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            {
                let registry = runtime.registry();
                let revision = registry.personal_revision;
                if revision > 0
                    && registry.entries.values().all(|entry| {
                        entry
                            .live
                            .as_ref()
                            .is_some_and(|live| live.personal_revision == revision)
                    })
                {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "the folders were never recompiled"
            );
            std::thread::yield_now();
        }
        let corrected = |folder: &Directory, said: &str| {
            let snapshot = press(&runtime, Some(folder));
            let text = snapshot
                .correct_spoken(said, Writing::Commands)
                .map(|result| result.text);
            (runtime.registry().status(&found(&runtime, folder)), text)
        };
        let folder = corrected(&first, "crates forward slash aria");
        let branch = corrected(&first, "feature forward slash login");
        let first = corrected(&first, "use aria dash kit with d b two");
        let second = corrected(&second, "use other dash kit with d b two");
        drop(thread);
        assert_eq!(folder.1.as_deref(), Some("crates/aria"));
        assert_eq!(branch.1.as_deref(), Some("feature/login"));
        assert_eq!(first, (first_ready, Some("use Aria-Kit with db2".into())));
        assert_eq!(
            second,
            (second_ready, Some("use Other-Kit with db2".into()))
        );
    }

    #[test]
    fn a_dictionary_edit_leaves_the_queue_and_folder_use_to_requests() {
        let root = tempfile::tempdir().unwrap();
        let [first, second] = ["Aria-Kit", "Other-Kit"].map(|name| project(root.path(), name));
        let (runtime, mut worker) = local_runtime(root.path());
        let second_ready = refresh_once(&runtime, &mut worker, &second).unwrap();
        refresh_once(&runtime, &mut worker, &first).unwrap();
        let used = |folder: &Directory| {
            let root = root_of(&runtime, folder);
            runtime.registry().entries[&root].used
        };
        let second_used = used(&second);

        edit_dictionary(root.path(), &mut worker, "db2\n");

        assert!(matches!(
            runtime.registry().status(&found(&runtime, &first)),
            Status::Folder {
                activity: Activity::Idle,
                ..
            }
        ));
        let (reply, _response) = mpsc::channel();
        let requester = Requester {
            project: found(&runtime, &first),
            reply,
        };
        runtime
            .enqueue(
                &mut runtime.registry(),
                Some(root_of(&runtime, &first)),
                Some(requester),
                Refresh::Now,
                None,
            )
            .unwrap();
        worker.recompile_stale();
        worker.recompile_stale();
        assert_eq!(
            runtime.registry().status(&found(&runtime, &second)),
            second_ready
        );
        assert_eq!(used(&second), second_used);
        assert!(list(&runtime.registry().status(&found(&runtime, &first))).is_stale);
    }

    #[test]
    fn a_recompiled_list_counts_its_shared_terms_once() {
        let root = tempfile::tempdir().unwrap();
        let selected = project(root.path(), "Aria-Kit");
        let (runtime, mut worker) = local_runtime(root.path());
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let project_root = root_of(&runtime, &selected);
        // A recording still holds the list being replaced.
        let held = live_matcher(&runtime.registry(), &project_root);
        let before = runtime.registry().live_bytes();
        edit_dictionary(root.path(), &mut worker, "db2\n");
        let personal = runtime.registry().personal.estimated_bytes();

        worker.recompile_stale();

        let mut registry = runtime.registry();
        let matcher = live_matcher(&registry, &project_root);
        assert!(!Arc::ptr_eq(&matcher, &held));
        assert_eq!(
            registry.live_bytes(),
            before + personal + matcher.estimated_bytes()
        );
    }

    #[test]
    fn a_background_recompile_evicts_no_other_list() {
        let root = tempfile::tempdir().unwrap();
        let folders = ["Aria-Kit", "Other-Kit"].map(|name| project(root.path(), name));
        let (runtime, mut worker) = local_runtime(root.path());
        for folder in &folders {
            refresh_once(&runtime, &mut worker, folder).unwrap();
        }
        edit_dictionary(root.path(), &mut worker, "db2\n");
        // Leave the budget one byte short of any recompile.
        let filler = filler();
        {
            let mut registry = runtime.registry();
            let used = worker.personal.estimated_bytes() + registry.live_bytes();
            let smallest = registry
                .entries
                .values()
                .map(|entry| {
                    entry
                        .live
                        .as_ref()
                        .unwrap()
                        .prepared
                        .matcher
                        .estimated_bytes()
                })
                .min()
                .unwrap();
            registry
                .live_lists
                .push((Arc::downgrade(&filler), LIVE_BYTES - used - smallest + 1));
        }

        worker.recompile_stale();
        worker.recompile_stale();

        for folder in &folders {
            let status = runtime.registry().status(&found(&runtime, folder));
            assert!(
                matches!(&status, Status::Folder { list: Some(list), activity: Activity::Idle, .. } if list.is_stale),
                "{status:?}"
            );
        }
    }

    #[test]
    fn a_recompile_grown_past_the_budget_is_not_published() {
        let root = tempfile::tempdir().unwrap();
        let selected = project(root.path(), "Aria-Kit");
        let (runtime, mut worker) = local_runtime(root.path());
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let words: String = (100..300).map(|n| format!("vex{n}\n")).collect();
        edit_dictionary(root.path(), &mut worker, &words);
        let project_root = root_of(&runtime, &selected);
        // Leave exactly the room the list took before the rules grew it.
        let filler = filler();
        {
            let mut registry = runtime.registry();
            let used = worker.personal.estimated_bytes() + registry.live_bytes();
            let admitted = live_matcher(&registry, &project_root).estimated_bytes();
            registry
                .live_lists
                .push((Arc::downgrade(&filler), LIVE_BYTES - used - admitted));
        }

        worker.recompile_stale();

        let used = worker.personal.estimated_bytes() + runtime.registry().live_bytes();
        assert!(used <= LIVE_BYTES, "{used} bytes live");
        let status = runtime.registry().status(&found(&runtime, &selected));
        assert!(
            matches!(&status, Status::Folder { list: Some(list), activity: Activity::Failed(Failure::Limit), .. } if list.is_stale),
            "{status:?}"
        );
    }

    #[test]
    fn a_recompile_gives_way_to_a_refresh_that_waits() {
        let root = tempfile::tempdir().unwrap();
        let selected = project(root.path(), "Aria-Kit");
        let (runtime, mut worker) = local_runtime(root.path());
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let root = root_of(&runtime, &selected);
        let mut registry = runtime.registry();
        let from = live_matcher(&registry, &root);
        assert!(registry.untouched(&root, &from).is_some());

        runtime
            .enqueue(&mut registry, Some(root.clone()), None, Refresh::Now, None)
            .unwrap();

        assert!(registry.untouched(&root, &from).is_none());
    }

    /// Makes room as a publish does, and drops what it took once the lock
    /// is let go.
    fn make_room(runtime: &Runtime, bytes: usize, protected: &[ProjectRoot]) -> Result<(), Error> {
        let made = runtime.registry().make_room_for(bytes, 0, protected);
        made.map(drop)
    }

    /// A scan makes room for its matcher's real size, so another project's
    /// list stays while that fits beside it (K3).
    #[test]
    fn a_scan_takes_no_list_while_its_matcher_fits() {
        let temporary = tempfile::tempdir().unwrap();
        let [first, second] =
            ["first-kit", "other-kit"].map(|name| project(temporary.path(), name));
        let (runtime, mut worker) = local_runtime(temporary.path());
        refresh_once(&runtime, &mut worker, &first).unwrap();
        let _filler = leave_room(&runtime, &worker, 1024 * 1024);

        let status = refresh_once(&runtime, &mut worker, &second).unwrap();

        assert!(is_ready(&status));
        assert!(is_ready(
            &runtime.registry().status(&found(&runtime, &first))
        ));
    }

    /// A scan whose matcher doesn't fit makes its room by the list used
    /// longest ago (K3).
    #[test]
    fn a_scan_makes_room_for_its_matcher_from_the_list_used_longest_ago() {
        let temporary = tempfile::tempdir().unwrap();
        let [first, second] =
            ["first-kit", "other-kit"].map(|name| project(temporary.path(), name));
        // The first list outweighs the second's matcher, so its room is enough.
        for name in ["vex-tool.rs", "aria-stt.rs", "URLSession.swift"] {
            std::fs::write(first.as_path().join(name), "").unwrap();
        }
        let (runtime, mut worker) = local_runtime(temporary.path());
        refresh_once(&runtime, &mut worker, &first).unwrap();
        let _filler = leave_room(&runtime, &worker, 0);

        let status = refresh_once(&runtime, &mut worker, &second).unwrap();

        assert!(is_ready(&status));
        assert_eq!(
            runtime.registry().status(&found(&runtime, &first)),
            unlisted(&first, Activity::Failed(Failure::Evicted))
        );
    }

    #[test]
    fn room_past_the_budget_is_too_large() {
        let root = tempfile::tempdir().unwrap();
        let (runtime, _worker) = local_runtime(root.path());
        assert!(matches!(
            make_room(&runtime, LIVE_BYTES + 1, &[]),
            Err(Error::TooLarge)
        ));
    }

    /// A scan makes room for its list's terms as well as its matcher, so
    /// its publish never leaves the registry past K3.
    #[test]
    fn a_scan_makes_room_for_its_terms_too() {
        let files = ["vex-tool.rs", "aria-stt.rs", "URLSession.swift"];
        let measured = tempfile::tempdir().unwrap();
        let twin = project(measured.path(), "twin-kit");
        for name in files {
            std::fs::write(twin.as_path().join(name), "").unwrap();
        }
        let (runtime, mut worker) = local_runtime(measured.path());
        refresh_once(&runtime, &mut worker, &twin).unwrap();
        let root = root_of(&runtime, &twin);
        let (matcher, terms) = {
            let registry = runtime.registry();
            let live = registry.entries[&root].live.as_ref().unwrap();
            (
                live.prepared.matcher.estimated_bytes(),
                live.prepared.names.lists().estimated_bytes(),
            )
        };
        let temporary = tempfile::tempdir().unwrap();
        let [first, second] = ["first-kit", "twin-kit"].map(|name| project(temporary.path(), name));
        for name in files {
            std::fs::write(second.as_path().join(name), "").unwrap();
        }
        let (runtime, mut worker) = local_runtime(temporary.path());
        refresh_once(&runtime, &mut worker, &first).unwrap();
        // Room for the matcher, but not for its terms beside it.
        let _filler = leave_room(&runtime, &worker, matcher + terms / 2);

        let status = refresh_once(&runtime, &mut worker, &second).unwrap();

        assert!(is_ready(&status));
        assert!(runtime.registry().used() <= LIVE_BYTES);
        assert_eq!(
            runtime.registry().status(&found(&runtime, &first)),
            unlisted(&first, Activity::Failed(Failure::Evicted))
        );
    }

    /// A personal rebuild makes room for its larger rules, so it never
    /// leaves the registry past K3.
    #[test]
    fn a_personal_rebuild_makes_room_for_its_rules() {
        let temporary = tempfile::tempdir().unwrap();
        let dictionary = temporary.path().join("dictionary.txt");
        std::fs::write(&dictionary, "db2\n").unwrap();
        let first = project(temporary.path(), "first-kit");
        let (runtime, mut worker) = local_runtime(temporary.path());
        worker.initialize_personal().unwrap();
        refresh_once(&runtime, &mut worker, &first).unwrap();
        let _filler = leave_room(&runtime, &worker, 0);
        std::fs::write(&dictionary, "db2\nvex16\nkubectl\n").unwrap();

        worker.refresh_personal().unwrap();

        assert!(runtime.registry().used() <= LIVE_BYTES);
        assert_eq!(
            runtime.registry().status(&found(&runtime, &first)),
            unlisted(&first, Activity::Failed(Failure::Evicted))
        );
    }

    /// A press that finds its group's matcher stale leaves freeing it to
    /// the worker, so the press pays nothing for it.
    #[test]
    fn a_press_leaves_a_stale_group_matcher_to_the_worker() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        drop(press(&runtime, Some(&fixture.group)));
        assert!(worker.combine_marked());
        let built = Arc::downgrade(&press(&runtime, Some(&fixture.group)));
        std::fs::write(fixture.alpha.as_path().join("vex-tool.rs"), "").unwrap();
        refresh_once(&runtime, &mut worker, &fixture.alpha).unwrap();

        drop(press(&runtime, Some(&fixture.group)));

        assert!(built.upgrade().is_some());
        drop(std::mem::take(&mut runtime.registry().retired));
        assert!(built.upgrade().is_none());
    }

    /// A job that finished past its deadline keeps its result. Only one
    /// the deadline cut short is over its budget.
    #[test]
    fn a_job_past_its_deadline_keeps_a_finished_result() {
        let late = Deadline::after(Duration::ZERO);

        assert!(matches!(within_budget(Ok(()), late), Ok(())));
        assert!(matches!(
            within_budget::<()>(Err(Error::Busy), late),
            Err(Error::TooLarge)
        ));
        assert!(matches!(
            within_budget::<()>(Err(Error::Busy), Deadline::never()),
            Err(Error::Busy)
        ));
    }

    /// Scans as `LocalCollector` does until `fails` is set.
    struct FailingCollector {
        inner: LocalCollector<LocalExtractor>,
        fails: Arc<AtomicBool>,
    }

    impl Collector for FailingCollector {
        type Error = crate::extract::Error;

        fn collect(
            &mut self,
            selected: &Directory,
            deadline: Deadline,
            cancel: &CancelToken,
        ) -> Result<Discovery, collection::Error<Self::Error>> {
            if self.fails.load(Ordering::Acquire) {
                return Err(collection::Error::InvalidOutput);
            }
            self.inner.collect(selected, deadline, cancel)
        }
    }

    #[test]
    fn a_failed_refresh_keeps_the_last_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let a = project(root.path(), "aria-stt");
        let fails = Arc::new(AtomicBool::new(false));
        let (runtime, worker) = Runtime::new_with(
            true,
            key(),
            personal(root.path()),
            settings(root.path()),
            resolver(root.path()),
            FailingCollector {
                inner: LocalCollector::new(LocalExtractor, home(root.path())),
                fails: Arc::clone(&fails),
            },
        );
        let thread = worker.spawn().unwrap();
        let never = CancelToken::never();
        assert!(is_ready(&runtime.refresh(Some(a.clone()), &never).unwrap()));
        fails.store(true, Ordering::Release);

        assert!(runtime.refresh(Some(a.clone()), &never).is_err());

        let status = runtime.registry().status(&found(&runtime, &a));
        assert!(matches!(
            status,
            Status::Folder {
                list: Some(_),
                activity: Activity::Failed(Failure::Refresh),
                ..
            }
        ));
        assert_eq!(
            press(&runtime, Some(&a))
                .correct("aria dash stt")
                .as_deref(),
            Some("aria-stt")
        );
        drop(thread);
    }

    /// A forget finishes while a press still holds the names it removes,
    /// and that press keeps them (U1a).
    #[test]
    fn a_forget_during_a_press_finishes_without_waiting_for_it() {
        let root = tempfile::tempdir().unwrap();
        let child = project(root.path(), "aria-kit");
        let (runtime, worker) = local_runtime(root.path());
        let thread = worker.spawn().unwrap();
        let never = CancelToken::never();
        runtime.refresh(Some(child.clone()), &never).unwrap();
        let pinned = press(&runtime, Some(&child));

        runtime.forget(Some(child), &never).unwrap();

        assert_eq!(pinned.correct("aria dash kit").as_deref(), Some("aria-kit"));
        drop(thread);
    }

    /// A held project keeps its first-build record however many other
    /// builds follow, so its rebuild after a forget skips a running press
    /// (U1a).
    #[test]
    fn a_held_projects_first_build_outlasts_other_builds() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, mut worker) = static_runtime(temporary.path(), &selected);
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let held = found(&runtime, &selected);
        let since = runtime.registry().since();
        for index in 0..MAX_FIRST_BUILDS {
            let other = root_of(
                &runtime,
                &project(temporary.path(), &format!("other-{index:03}")),
            );
            let mut registry = runtime.registry();
            let built = registry.new_generation();
            registry.born(&other, Built::List, built);
        }
        runtime
            .forget(Some(selected.clone()), &CancelToken::never())
            .unwrap();

        refresh_once(&runtime, &mut worker, &selected).unwrap();

        let (served, _) = runtime.serve(Some(&held), since);
        assert!(served.is_none());
    }

    /// A press that started before a first-build record was dropped takes
    /// no first build, since the one dropped may have been its project's
    /// (U1a).
    #[test]
    fn a_press_older_than_a_dropped_first_build_takes_no_first_names() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, mut worker) = static_runtime(temporary.path(), &selected);
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let held = found(&runtime, &selected);
        let born = |name: String| {
            let other = root_of(&runtime, &project(temporary.path(), &name));
            let mut registry = runtime.registry();
            let built = registry.new_generation();
            registry.born(&other, Built::List, built);
        };
        for index in 1..MAX_FIRST_BUILDS {
            born(format!("other-{index:03}"));
        }
        let since = runtime.registry().since();
        runtime
            .forget(Some(selected.clone()), &CancelToken::never())
            .unwrap();
        born("unrelated".into());

        refresh_once(&runtime, &mut worker, &selected).unwrap();

        let (served, _) = runtime.serve(Some(&held), since);
        assert!(served.is_none());
    }

    #[test]
    fn expired_deadline_cancels_backend_work() {
        let root = tempfile::tempdir().unwrap();
        let (_, worker) = local_runtime(root.path());
        let token = worker.control(
            Arc::new(AtomicBool::new(false)),
            Deadline::after(Duration::ZERO),
        );
        assert!(token.is_cancelled());
    }

    #[test]
    fn a_list_built_before_a_rules_change_reads_as_stale() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, mut worker) = static_runtime(temporary.path(), &selected);
        refresh_once(&runtime, &mut worker, &selected).unwrap();

        runtime.registry().personal_revision += 1;

        let status = runtime.registry().status(&found(&runtime, &selected));
        assert!(list(&status).is_stale);
        assert!(!is_ready(&status));
    }

    #[test]
    fn an_evicted_list_reports_no_names() {
        let root = tempfile::tempdir().unwrap();
        let selected = project(root.path(), "project");
        let (runtime, worker) = local_runtime(root.path());
        let root = root_of(&runtime, &selected);
        runtime.prepare(&found(&runtime, &selected));
        let Command { cancel, .. } = runtime.take_queued().unwrap();
        let matcher = Arc::new(VocabularyMatcher::compile(&[], PersonalRules::default()).unwrap());
        let prepared = prepared(&matcher);
        drop(matcher);
        runtime.publish(&root, prepared, &cancel).unwrap();
        worker.finished(Some(&root), &cancel, &Ok(()));

        let room = runtime.registry().room(0, &[]);
        make_room(&runtime, room, &[]).unwrap();

        let status = runtime
            .status(Some(selected.clone()), &CancelToken::never())
            .unwrap();
        assert_eq!(
            status,
            unlisted(&selected, Activity::Failed(Failure::Evicted))
        );
    }

    /// A list whose matcher a press holds gives nothing back, so room only
    /// it could make is too large, and the list stays (K3).
    #[test]
    fn room_only_a_held_list_could_make_is_too_large() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "first-kit");
        let (runtime, mut worker) = local_runtime(temporary.path());
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let held = press(&runtime, Some(&selected));
        let _filler = leave_room(&runtime, &worker, 0);

        assert!(matches!(make_room(&runtime, 1, &[]), Err(Error::TooLarge)));

        assert!(is_ready(
            &runtime.registry().status(&found(&runtime, &selected))
        ));
        drop(held);
    }

    /// A publish counts its path names beside its terms, so they count
    /// toward K3.
    #[test]
    fn a_publish_counts_its_path_names() {
        let counted = |branch: Option<&str>| {
            let temporary = tempfile::tempdir().unwrap();
            let selected = project(temporary.path(), "kit");
            let refs = selected.as_path().join(".git/refs/heads");
            std::fs::create_dir_all(&refs).unwrap();
            if let Some(branch) = branch {
                std::fs::create_dir_all(refs.join(branch)).unwrap();
                std::fs::write(refs.join(branch).join("main"), "0\n").unwrap();
            }
            let (runtime, mut worker) = local_runtime(temporary.path());
            refresh_once(&runtime, &mut worker, &selected).unwrap();
            let mut registry = runtime.registry();
            registry
                .live_lists
                .retain(|(lists, _)| lists.strong_count() != 0);
            registry
                .live_lists
                .iter()
                .map(|(_, bytes)| bytes)
                .sum::<usize>()
        };

        let plain = counted(None);
        let branched = counted(Some("team"));

        assert!(branched >= plain + "team".len(), "{branched} ≥ {plain} + 4");
    }

    #[test]
    fn room_that_cannot_be_made_keeps_the_protected_list() {
        let root = tempfile::tempdir().unwrap();
        let selected = project(root.path(), "project");
        let (runtime, _worker) = local_runtime(root.path());
        let root = root_of(&runtime, &selected);
        runtime.prepare(&found(&runtime, &selected));
        let Command { cancel, .. } = runtime.take_queued().unwrap();
        let matcher = Arc::new(
            VocabularyMatcher::compile(
                &[Term {
                    canonical: "aria-stt".into(),
                    priority: 1,
                }],
                PersonalRules::default(),
            )
            .unwrap(),
        );
        runtime.publish(&root, prepared(&matcher), &cancel).unwrap();

        assert!(matches!(
            make_room(&runtime, LIVE_BYTES, std::slice::from_ref(&root)),
            Err(Error::TooLarge)
        ));

        assert_eq!(
            press(&runtime, Some(&selected))
                .correct("aria dash stt")
                .as_deref(),
            Some("aria-stt")
        );
    }

    #[test]
    fn a_superseded_refresh_cannot_publish() {
        let root = tempfile::tempdir().unwrap();
        let selected = project(root.path(), "project");
        let (runtime, _worker) = local_runtime(root.path());
        let root = root_of(&runtime, &selected);
        runtime.prepare(&found(&runtime, &selected));
        let Command { cancel, .. } = runtime.take_queued().unwrap();
        let matcher = Arc::new(
            VocabularyMatcher::compile(
                &[Term {
                    canonical: "aria-stt".into(),
                    priority: 1,
                }],
                PersonalRules::default(),
            )
            .unwrap(),
        );
        runtime.publish(&root, prepared(&matcher), &cancel).unwrap();
        runtime.registry.lock().unwrap().pending.clear();

        assert!(matches!(
            runtime.publish(&root, prepared(&matcher), &cancel),
            Err(Error::Unavailable(None))
        ));
    }

    /// A folder inside a repo uses the repo's names (P1, case 17).
    #[test]
    fn a_folder_inside_a_repo_uses_the_repo_names() {
        let temporary = tempfile::tempdir().unwrap();
        let repo = project(temporary.path(), "aria");
        std::fs::create_dir(repo.as_path().join(".git")).unwrap();
        std::fs::create_dir_all(repo.as_path().join("crates/aria-kit")).unwrap();
        let crates = directory(&repo.as_path().join("crates"));
        let (runtime, worker) = local_runtime(temporary.path());
        let thread = worker.spawn().unwrap();

        runtime
            .refresh(Some(crates.clone()), &CancelToken::never())
            .unwrap();

        assert_eq!(found(&runtime, &crates), found(&runtime, &repo));
        assert_eq!(
            press(&runtime, Some(&repo))
                .correct("aria dash kit")
                .as_deref(),
            Some("aria-kit")
        );
        drop(thread);
    }

    /// Status names the project a folder resolves to, and no project for a
    /// folder that belongs to none.
    #[test]
    fn status_reports_the_project_a_folder_resolves_to() {
        let temporary = tempfile::tempdir().unwrap();
        let repo = project(temporary.path(), "repo");
        std::fs::create_dir(repo.as_path().join(".git")).unwrap();
        let inside = project(repo.as_path(), "src");
        let (runtime, _worker) = local_runtime(temporary.path());
        let never = CancelToken::never();

        let status = runtime.status(Some(inside), &never).unwrap();
        let none = runtime
            .status(Some(directory(&home(temporary.path()))), &never)
            .unwrap();

        assert_eq!(status, unlisted(&repo, Activity::Idle));
        assert_eq!(
            none,
            Status::Folder {
                project_root: None,
                list: None,
                activity: Activity::Idle
            }
        );
    }

    /// A scan that finds its project's root gone drops its names (K6).
    #[test]
    fn a_scan_that_finds_its_root_gone_drops_its_names() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "aria-kit");
        let (runtime, mut worker) = local_runtime(temporary.path());
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let held = found(&runtime, &selected);
        assert_eq!(
            runtime
                .names(Some(&held))
                .correct("aria dash kit")
                .as_deref(),
            Some("aria-kit")
        );
        std::fs::remove_dir_all(selected.as_path()).unwrap();

        runtime.prepare(&held);
        let Command { cancel, .. } = runtime.take_queued().unwrap();
        let result = worker.refresh_project(
            held.root(),
            Deadline::never(),
            &cancel,
            &CancelToken::never(),
        );
        worker.finished(Some(held.root()), &cancel, &result);

        result.unwrap();
        assert!(!runtime.registry().entries.contains_key(held.root()));
        assert_eq!(runtime.names(Some(&held)).correct("aria dash kit"), None);
    }

    struct MovingCollector {
        inner: LocalCollector<LocalExtractor>,
        moves: Arc<AtomicBool>,
    }

    impl Collector for MovingCollector {
        type Error = crate::extract::Error;

        fn collect(
            &mut self,
            selected: &Directory,
            deadline: Deadline,
            cancel: &CancelToken,
        ) -> Result<Discovery, collection::Error<Self::Error>> {
            let discovery = self.inner.collect(selected, deadline, cancel)?;
            if self.moves.load(Ordering::Acquire) {
                let path = selected.as_path();
                std::fs::rename(path, path.with_file_name("moved")).unwrap();
                std::fs::create_dir(path).unwrap();
            }
            Ok(discovery)
        }
    }

    /// How a scan fails as it reopens its root.
    #[derive(Clone, Copy)]
    enum Reopen {
        Opens,
        /// The root is still there but can't be read for now.
        Refused,
        /// The root was renamed away, with nothing in its place.
        RenamedAway,
    }

    struct ReopeningCollector {
        inner: LocalCollector<LocalExtractor>,
        reopen: Arc<Mutex<Reopen>>,
    }

    impl Collector for ReopeningCollector {
        type Error = crate::extract::Error;

        fn collect(
            &mut self,
            selected: &Directory,
            deadline: Deadline,
            cancel: &CancelToken,
        ) -> Result<Discovery, collection::Error<Self::Error>> {
            let discovery = self.inner.collect(selected, deadline, cancel)?;
            match *self.reopen.lock().unwrap() {
                Reopen::Opens => Ok(discovery),
                Reopen::Refused => Err(collection::Error::Unstable),
                Reopen::RenamedAway => {
                    let path = selected.as_path();
                    std::fs::rename(path, path.with_file_name("renamed")).unwrap();
                    Err(std::io::Error::from(std::io::ErrorKind::NotFound).into())
                }
            }
        }
    }

    /// A refresh of `selected` whose reopen goes as `reopen` says.
    fn reopened(
        base: &Path,
        selected: &Directory,
        reopen: Reopen,
    ) -> (Arc<Runtime>, Project, Result<(), Error>) {
        let state = Arc::new(Mutex::new(Reopen::Opens));
        let (runtime, mut worker) = Runtime::new_with(
            true,
            key(),
            personal(base),
            settings(base),
            resolver(base),
            ReopeningCollector {
                inner: LocalCollector::new(LocalExtractor, home(base)),
                reopen: Arc::clone(&state),
            },
        );
        refresh_once(&runtime, &mut worker, selected).unwrap();
        let held = found(&runtime, selected);
        *state.lock().unwrap() = reopen;
        runtime.prepare(&held);
        let Command { cancel, .. } = runtime.take_queued().unwrap();
        let result = worker.refresh_project(
            held.root(),
            Deadline::never(),
            &cancel,
            &CancelToken::never(),
        );
        worker.finished(Some(held.root()), &cancel, &result);
        (runtime, held, result)
    }

    #[test]
    fn a_root_whose_parent_became_a_file_drops_its_names() {
        let temporary = tempfile::tempdir().unwrap();
        let parent = temporary.path().join("work");
        let selected = project(&parent, "aria-kit");
        let (runtime, mut worker) = local_runtime(temporary.path());
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let held = found(&runtime, &selected);

        std::fs::rename(&parent, temporary.path().join("moved")).unwrap();
        std::fs::write(&parent, "").unwrap();
        runtime.prepare(&held);
        let Command { cancel, .. } = runtime.take_queued().unwrap();
        let result = worker.refresh_project(
            held.root(),
            Deadline::never(),
            &cancel,
            &CancelToken::never(),
        );
        worker.finished(Some(held.root()), &cancel, &result);

        result.unwrap();
        assert!(!runtime.registry().entries.contains_key(held.root()));
    }

    #[test]
    fn a_root_that_cannot_be_read_for_now_keeps_its_names_and_fails_its_refresh() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "aria-kit");

        let (runtime, held, result) = reopened(temporary.path(), &selected, Reopen::Refused);

        assert!(result.is_err());
        assert_eq!(
            runtime
                .names(Some(&held))
                .correct("aria dash kit")
                .as_deref(),
            Some("aria-kit")
        );
    }

    #[test]
    fn a_root_renamed_away_drops_its_names_and_rescans_at_its_next_press() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "aria-kit");

        let (runtime, held, result) = reopened(temporary.path(), &selected, Reopen::RenamedAway);

        result.unwrap();
        assert!(!runtime.registry().entries.contains_key(held.root()));
        let renamed = directory(&temporary.path().join("renamed"));
        let moved = found(&runtime, &renamed);
        assert_eq!(runtime.names(Some(&moved)).correct("aria dash kit"), None);
        assert!(
            runtime
                .registry()
                .pending
                .contains_key(&Some(moved.root().clone()))
        );
    }

    #[test]
    fn a_root_moved_during_its_scan_stops_serving_its_names() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "aria-kit");
        let moves = Arc::new(AtomicBool::new(false));
        let (runtime, mut worker) = Runtime::new_with(
            true,
            key(),
            personal(temporary.path()),
            settings(temporary.path()),
            resolver(temporary.path()),
            MovingCollector {
                inner: LocalCollector::new(LocalExtractor, home(temporary.path())),
                moves: Arc::clone(&moves),
            },
        );
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let held = found(&runtime, &selected);
        assert_eq!(
            runtime
                .names(Some(&held))
                .correct("aria dash kit")
                .as_deref(),
            Some("aria-kit")
        );
        moves.store(true, Ordering::Release);

        runtime.prepare(&held);
        let Command { cancel, .. } = runtime.take_queued().unwrap();
        let result = worker.refresh_project(
            held.root(),
            Deadline::never(),
            &cancel,
            &CancelToken::never(),
        );
        worker.finished(Some(held.root()), &cancel, &result);

        result.unwrap();
        assert!(!runtime.registry().entries.contains_key(held.root()));
        assert_eq!(runtime.names(Some(&held)).correct("aria dash kit"), None);
    }

    /// A forget leaves another project's queued scan to run.
    #[test]
    fn a_forget_keeps_another_projects_scan_queued() {
        let temporary = tempfile::tempdir().unwrap();
        let forgotten = project(temporary.path(), "forgotten");
        let queued = project(temporary.path(), "queued");
        let (runtime, _worker) = local_runtime(temporary.path());
        runtime.prepare(&found(&runtime, &queued));

        runtime
            .forget(Some(forgotten), &CancelToken::never())
            .unwrap();

        assert_eq!(
            runtime
                .status(Some(queued.clone()), &CancelToken::never())
                .unwrap(),
            unlisted(&queued, Activity::Refreshing)
        );
    }

    /// Forgetting a folder inside another project leaves that project's names.
    #[test]
    fn a_forget_hides_only_its_project() {
        let temporary = tempfile::tempdir().unwrap();
        let parent = project(temporary.path(), "parent");
        let child = project(parent.as_path(), "aria-kit");
        let (runtime, worker) = local_runtime(temporary.path());
        let thread = worker.spawn().unwrap();
        let never = CancelToken::never();
        runtime.refresh(Some(parent.clone()), &never).unwrap();
        runtime.refresh(Some(child.clone()), &never).unwrap();

        runtime.forget(Some(child.clone()), &never).unwrap();

        assert_eq!(
            press(&runtime, Some(&parent))
                .correct("aria dash kit")
                .as_deref(),
            Some("aria-kit")
        );
        assert_eq!(
            runtime.status(Some(child.clone()), &never).unwrap(),
            unlisted(&child, Activity::Idle)
        );
        drop(thread);
    }

    /// Scans, presses, lookups and failures log no project path (H2).
    #[test]
    fn no_log_line_carries_a_project_path() {
        const NAME: &str = "Hidden-Project-Name";
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), NAME);
        let logs = CapturedLogs::start();
        let (runtime, mut worker) = local_runtime(temporary.path());
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let held = found(&runtime, &selected);
        drop(press(&runtime, Some(&selected)));
        let (other, mut failing) = static_runtime(temporary.path(), &selected);
        failing.collector.fails = true;
        other.prepare(&held);
        let Command { cancel, .. } = other.take_queued().unwrap();
        let result = failing.refresh_project(
            held.root(),
            Deadline::never(),
            &cancel,
            &CancelToken::never(),
        );
        failing.conclude(Some(held.root()), &cancel, result, None);
        failing.collector.fails = false;
        failing.collector.root = temporary.path().join("elsewhere");
        assert!(refresh_once(&other, &mut failing, &selected).is_err());
        std::fs::remove_dir_all(selected.as_path()).unwrap();
        runtime.prepare(&held);
        let Command { cancel, .. } = runtime.take_queued().unwrap();
        let result = worker.refresh_project(
            held.root(),
            Deadline::never(),
            &cancel,
            &CancelToken::never(),
        );
        worker.conclude(Some(held.root()), &cancel, result, None);

        let log = logs.text();
        for expected in [
            "vocabulary collection completed",
            "retaining available snapshot",
            "changed during discovery",
            "is gone",
        ] {
            assert!(log.contains(expected), "{expected} missing from {log}");
        }
        assert!(!log.contains(NAME), "{log}");
        assert!(!log.contains(temporary.path().to_str().unwrap()), "{log}");
    }

    /// Holds its first scan until the test says go, then scans as
    /// `StaticCollector` does.
    struct ScriptedCollector {
        inner: StaticCollector,
        entered: mpsc::Sender<()>,
        go: mpsc::Receiver<()>,
        calls: Arc<AtomicUsize>,
    }

    impl Collector for ScriptedCollector {
        type Error = std::convert::Infallible;

        fn collect(
            &mut self,
            selected: &Directory,
            deadline: Deadline,
            cancel: &CancelToken,
        ) -> Result<Discovery, collection::Error<Self::Error>> {
            if self.calls.fetch_add(1, Ordering::AcqRel) == 0 {
                self.entered.send(()).unwrap();
                self.go.recv().unwrap();
            }
            self.inner.collect(selected, deadline, cancel)
        }
    }

    /// The test's side of a `ScriptedCollector`.
    struct Script {
        entered: mpsc::Receiver<()>,
        go: mpsc::Sender<()>,
        calls: Arc<AtomicUsize>,
    }

    fn scripted_runtime(
        base: &Path,
        selected: &Directory,
    ) -> (Arc<Runtime>, Worker<ScriptedCollector>, Script) {
        let (entered_tx, entered) = mpsc::channel();
        let (go, go_rx) = mpsc::channel();
        let calls = Arc::new(AtomicUsize::new(0));
        let collector = ScriptedCollector {
            inner: StaticCollector {
                root: selected.as_path().canonicalize().unwrap(),
                fails: false,
            },
            entered: entered_tx,
            go: go_rx,
            calls: Arc::clone(&calls),
        };
        let (runtime, worker) = Runtime::new_with(
            true,
            key(),
            personal(base),
            settings(base),
            resolver(base),
            collector,
        );
        let script = Script { entered, go, calls };
        (runtime, worker, script)
    }

    fn refreshing(
        runtime: &Arc<Runtime>,
        selected: &Directory,
    ) -> std::thread::JoinHandle<Result<Status, Error>> {
        let runtime = Arc::clone(runtime);
        let selected = selected.clone();
        std::thread::spawn(move || runtime.refresh(Some(selected), &CancelToken::never()))
    }

    const WAIT: Duration = Duration::from_secs(5);

    /// A scan runs on through a press and publishes, with no restart. The
    /// press takes its names without waiting on the scan, and keeps them
    /// once the scan publishes (case 35, Gap 4, U1a).
    #[test]
    fn a_scan_runs_on_through_a_press_and_publishes_once() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, worker, script) = scripted_runtime(temporary.path(), &selected);
        let thread = worker.spawn().unwrap();
        let refresh = refreshing(&runtime, &selected);
        script.entered.recv().unwrap();
        let pressed = press(&runtime, Some(&selected));

        script.go.send(()).unwrap();

        assert!(is_ready(&refresh.join().unwrap().unwrap()));
        assert_eq!(script.calls.load(Ordering::Acquire), 1);
        assert_eq!(pressed.term_count(), 0);
        assert_eq!(
            press(&runtime, Some(&selected))
                .correct("Use ARIA dash kit.")
                .as_deref(),
            Some("Use aria-kit.")
        );
        drop(thread);
    }

    /// A forget needs no worker: it returns while the worker still scans
    /// the project, and that scan publishes nothing.
    #[test]
    fn a_forget_returns_at_once_and_its_running_scan_publishes_nothing() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, worker, script) = scripted_runtime(temporary.path(), &selected);
        let thread = worker.spawn().unwrap();
        let refresh = refreshing(&runtime, &selected);
        script.entered.recv_timeout(WAIT).unwrap();
        let (forgot, forgotten) = mpsc::channel();
        {
            let runtime = Arc::clone(&runtime);
            let selected = selected.clone();
            std::thread::spawn(move || {
                forgot
                    .send(runtime.forget(Some(selected), &CancelToken::never()))
                    .unwrap();
            });
        }

        let forgot_in_time = forgotten.recv_timeout(WAIT);
        script.go.send(()).unwrap();

        let status = forgot_in_time.unwrap().unwrap();
        let idle = unlisted(&selected, Activity::Idle);
        assert_eq!(status, idle);
        assert!(refresh.join().unwrap().is_err());
        assert_eq!(
            runtime
                .status(Some(selected.clone()), &CancelToken::never())
                .unwrap(),
            idle
        );
        drop(thread);
        assert_eq!(
            press(&runtime, Some(&selected)).correct("Use ARIA dash kit."),
            None
        );
    }

    #[test]
    fn a_forgotten_refresh_waiting_behind_a_scan_is_cancelled() {
        let temporary = tempfile::tempdir().unwrap();
        let scanned = project(temporary.path(), "scanned");
        let waiting = project(temporary.path(), "waiting");
        let (runtime, worker, script) = scripted_runtime(temporary.path(), &scanned);
        let thread = worker.spawn().unwrap();
        let scan = refreshing(&runtime, &scanned);
        script.entered.recv_timeout(WAIT).unwrap();
        let (reply, response) = mpsc::channel();
        let requester = Requester {
            project: found(&runtime, &waiting),
            reply,
        };
        runtime
            .enqueue(
                &mut runtime.registry(),
                Some(root_of(&runtime, &waiting)),
                Some(requester),
                Refresh::Now,
                None,
            )
            .unwrap();
        runtime.wake().unwrap();
        runtime
            .forget(Some(waiting), &CancelToken::never())
            .unwrap();

        script.go.send(()).unwrap();

        let replied = await_reply(response, &CancelToken::never());
        assert!(matches!(replied, Err(Error::Cancelled)), "{replied:?}");
        assert!(is_ready(&scan.join().unwrap().unwrap()));
        drop(thread);
    }

    /// Sends each scanned root, after scanning as `LocalCollector` does.
    struct RecordingCollector {
        inner: LocalCollector<LocalExtractor>,
        scanned: mpsc::Sender<PathBuf>,
    }

    impl Collector for RecordingCollector {
        type Error = crate::extract::Error;

        fn collect(
            &mut self,
            selected: &Directory,
            deadline: Deadline,
            cancel: &CancelToken,
        ) -> Result<Discovery, collection::Error<Self::Error>> {
            let discovery = self.inner.collect(selected, deadline, cancel)?;
            self.scanned.send(discovery.root.clone()).unwrap();
            Ok(discovery)
        }
    }

    fn recording_runtime(
        base: &Path,
    ) -> (
        Arc<Runtime>,
        Worker<RecordingCollector>,
        mpsc::Receiver<PathBuf>,
    ) {
        let (scanned_tx, scanned) = mpsc::channel();
        let (runtime, worker) = Runtime::new_with(
            true,
            key(),
            personal(base),
            settings(base),
            resolver(base),
            RecordingCollector {
                inner: LocalCollector::new(LocalExtractor, home(base)),
                scanned: scanned_tx,
            },
        );
        (runtime, worker, scanned)
    }

    fn canonical(folder: &Directory) -> PathBuf {
        folder.as_path().canonicalize().unwrap()
    }

    /// Scans queued while the worker sleeps wake it, though the channel held
    /// one signal for both (S6). The worker's only other wake is the
    /// sources check, about `SOURCES_POLL` after the refresh before
    /// them, so a lost wake shows as that wait.
    #[test]
    fn scans_queued_while_the_worker_sleeps_run_at_once() {
        let temporary = tempfile::tempdir().unwrap();
        let [first, second, third] =
            ["alpha", "beta", "gamma"].map(|name| project(temporary.path(), name));
        let (runtime, worker, scanned) = recording_runtime(temporary.path());
        let thread = worker.spawn().unwrap();
        runtime
            .refresh(Some(first.clone()), &CancelToken::never())
            .unwrap();
        assert_eq!(scanned.recv_timeout(WAIT).unwrap(), canonical(&first));

        let queued = Instant::now();
        drop(press(&runtime, Some(&second)));
        drop(press(&runtime, Some(&third)));

        let mut roots = [
            scanned.recv_timeout(WAIT).unwrap(),
            scanned.recv_timeout(WAIT).unwrap(),
        ];
        let waited = queued.elapsed();
        roots.sort();
        assert_eq!(roots, [canonical(&second), canonical(&third)]);
        assert!(waited < SOURCES_POLL / 2, "waited {waited:?}");
        drop(thread);
    }

    /// A scan queued into a full queue still runs, with no press after it
    /// (S6, case 36).
    #[test]
    fn a_scan_queued_into_a_full_queue_runs_without_another_press() {
        let temporary = tempfile::tempdir().unwrap();
        let folders: Vec<Directory> = (0..=MAX_QUEUED_SCANS)
            .map(|index| project(temporary.path(), &format!("project-{index:02}")))
            .collect();
        let (runtime, mut worker, scanned) = recording_runtime(temporary.path());
        worker.initialize_personal().unwrap();
        for folder in &folders {
            drop(press(&runtime, Some(folder)));
        }

        let thread = worker.spawn().unwrap();

        // The worker takes the oldest first, so the newest scan runs last.
        let last = canonical(&folders[MAX_QUEUED_SCANS]);
        let ran = scanned.iter().position(|root| root == last).unwrap();
        drop(thread);
        assert_eq!(ran, MAX_QUEUED_SCANS - 1);
    }

    /// Many quick presses across as many projects as the registry holds:
    /// each project scans at most once in a `REFRESH_INTERVAL`, no scan
    /// starts over, every queued scan runs, and the worker is left with
    /// nothing to do (S5 to S7). One project more would let K2 drop one,
    /// and its next press would rightly scan it again.
    #[test]
    fn many_quick_presses_scan_each_project_at_most_once() {
        const FOLDERS: usize = MAX_PROJECTS;
        const PRESSES: usize = 200;
        let temporary = tempfile::tempdir().unwrap();
        let folders: Vec<Directory> = (0..FOLDERS)
            .map(|index| project(temporary.path(), &format!("project-{index:02}")))
            .collect();
        let sentinel = project(temporary.path(), "sentinel");
        let (runtime, mut worker, scanned) = recording_runtime(temporary.path());
        worker.initialize_personal().unwrap();
        let projects: Vec<Project> = folders
            .iter()
            .map(|folder| found(&runtime, folder))
            .collect();
        let thread = worker.spawn().unwrap();

        for project in projects.iter().cycle().take(PRESSES) {
            drop(runtime.names(Some(project)));
        }

        let queued: Vec<PathBuf> = runtime
            .registry()
            .pending
            .keys()
            .flatten()
            .map(|root| root.as_path().to_owned())
            .collect();
        let mut scans: HashMap<PathBuf, usize> = HashMap::new();
        while !queued.iter().all(|root| scans.contains_key(root)) {
            *scans.entry(scanned.recv().unwrap()).or_default() += 1;
        }
        // The worker runs one job at a time, so a request's reply means the
        // scans before it have ended.
        let status = runtime.refresh(Some(sentinel.clone()), &CancelToken::never());
        let left = {
            let registry = runtime.registry();
            (registry.pending.len(), registry.marked.len())
        };
        drop(thread);
        while let Ok(root) = scanned.try_recv() {
            *scans.entry(root).or_default() += 1;
        }

        assert!(is_ready(&status.unwrap()));
        assert_eq!(left, (0, 0));
        assert_eq!(scans.remove(&canonical(&sentinel)), Some(1));
        let repeated: Vec<_> = scans.values().filter(|&&count| count > 1).collect();
        assert!(
            repeated.is_empty(),
            "{repeated:?} of {} projects scanned again",
            scans.len()
        );
    }

    /// A press takes its names while the worker rebuilds the personal
    /// rules, and keeps the rules it took once the rebuild publishes (Gap 4,
    /// U1a). The rebuild waits inside its read of memory's pairs until the
    /// test lets it go.
    #[test]
    fn a_press_takes_its_names_while_the_personal_rules_rebuild() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        std::fs::write(temporary.path().join("dictionary.txt"), "db2\n").unwrap();
        let (entered_tx, entered) = mpsc::channel();
        let (go, go_rx) = mpsc::channel::<()>();
        let parked = Mutex::new(Some((entered_tx, go_rx)));
        let reads = AtomicUsize::new(0);
        let sources = PersonalSources::new(
            Arc::new(Dictionary::new(temporary.path().join("dictionary.txt"))),
            Vec::new(),
            move |_, _| {
                // The first read is the start's, which runs before the test.
                if reads.fetch_add(1, Ordering::AcqRel) == 1
                    && let Some((entered, go)) = parked.lock().unwrap().take()
                {
                    entered.send(()).unwrap();
                    go.recv().unwrap();
                }
                Ok(vec![("vexy".into(), "db2".into())])
            },
        );
        let (runtime, mut worker) = Runtime::new_with(
            true,
            key(),
            sources,
            settings(temporary.path()),
            resolver(temporary.path()),
            LocalCollector::new(LocalExtractor, home(temporary.path())),
        );
        worker.initialize_personal().unwrap();
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let thread = worker.spawn().unwrap();
        assert_eq!(runtime.add_word("vex16").unwrap(), AddWordOutcome::Added);
        entered.recv().unwrap();

        let personal = press(&runtime, None);
        let named = press(&runtime, Some(&selected));

        // The rebuild goes on before any assertion can unwind, since the
        // worker's join waits for it.
        go.send(()).unwrap();
        // The worker runs one job at a time, so this reply means the rebuild
        // has published.
        let refreshed = runtime.refresh(Some(selected), &CancelToken::never());
        drop(thread);
        refreshed.unwrap();
        assert_eq!(personal.correct("vexy").as_deref(), Some("db2"));
        assert!(named.term_count() > 0);
        assert_eq!(personal.correct("vex sixteen"), None);
        assert_eq!(
            press(&runtime, None).correct("vex sixteen").as_deref(),
            Some("vex16")
        );
    }

    /// A scan a full queue dropped never ran, so its project's next press
    /// queues it again, however soon (S6). Requests the worker already holds
    /// fill the rest of the queue, so the scan dropped is that press's.
    #[test]
    fn a_dropped_scan_queues_again_on_its_next_press() {
        let temporary = tempfile::tempdir().unwrap();
        let (runtime, _worker) = local_runtime(temporary.path());
        let mut replies = Vec::new();
        for index in 1..MAX_QUEUED_SCANS {
            let folder = project(temporary.path(), &format!("requested-{index:02}"));
            let (reply, response) = mpsc::channel();
            let requester = Requester {
                project: found(&runtime, &folder),
                reply,
            };
            runtime
                .enqueue(
                    &mut runtime.registry(),
                    Some(root_of(&runtime, &folder)),
                    Some(requester),
                    Refresh::Now,
                    None,
                )
                .unwrap();
            replies.push(response);
        }
        let [dropped, newer] = ["dropped", "newer"].map(|name| project(temporary.path(), name));
        drop(press(&runtime, Some(&dropped)));
        drop(press(&runtime, Some(&newer)));
        let root = root_of(&runtime, &dropped);
        assert!(!runtime.registry().pending.contains_key(&Some(root.clone())));

        drop(press(&runtime, Some(&dropped)));

        assert!(runtime.registry().pending.contains_key(&Some(root)));
    }

    #[test]
    fn a_scan_that_waited_in_the_queue_is_not_due_right_after_it_ends() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, mut worker) = local_runtime(temporary.path());
        drop(press(&runtime, Some(&selected)));
        let key = Some(root_of(&runtime, &selected));
        // The interval passes while the scan waits.
        let long_ago = Instant::now().checked_sub(REFRESH_INTERVAL * 2).unwrap();
        runtime
            .registry()
            .last_attempt
            .insert(key.clone(), long_ago);
        let command = runtime.take_queued().unwrap();
        work(&mut worker, command);

        drop(press(&runtime, Some(&selected)));

        assert!(!runtime.registry().pending.contains_key(&key));
    }

    #[test]
    fn a_refused_refresh_drops_no_waiting_scan() {
        let temporary = tempfile::tempdir().unwrap();
        let (runtime, _worker) = local_runtime(temporary.path());
        let forgotten = project(temporary.path(), "forgotten");
        for _ in 0..MAX_QUEUED_SCANS {
            let (reply, _response) = mpsc::channel();
            let requester = Requester {
                project: found(&runtime, &forgotten),
                reply,
            };
            runtime
                .enqueue(
                    &mut runtime.registry(),
                    Some(root_of(&runtime, &forgotten)),
                    Some(requester),
                    Refresh::Now,
                    None,
                )
                .unwrap();
            runtime
                .forget(Some(forgotten.clone()), &CancelToken::never())
                .unwrap();
        }
        let waiting: Vec<Directory> = (0..MAX_QUEUED_SCANS)
            .map(|index| project(temporary.path(), &format!("waiting-{index:02}")))
            .collect();
        for folder in &waiting {
            drop(press(&runtime, Some(folder)));
        }
        let refreshed = project(temporary.path(), "refreshed");

        let refresh = runtime.refresh(Some(refreshed), &CancelToken::never());

        assert!(matches!(refresh, Err(Error::Busy)), "{refresh:?}");
        let Command { root, .. } = runtime.take_queued().unwrap();
        assert!(root == Some(root_of(&runtime, &waiting[0])));
    }

    #[test]
    fn a_refused_group_refresh_queues_no_member() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, _worker) = local_runtime(temporary.path());
        let group = root_of(&runtime, &fixture.group);
        runtime
            .enqueue(
                &mut runtime.registry(),
                Some(group.clone()),
                None,
                Refresh::Now,
                None,
            )
            .unwrap();
        let waiting: Vec<ProjectRoot> = (1..MAX_QUEUED_SCANS)
            .map(|index| {
                let folder = project(temporary.path(), &format!("waiting-{index:02}"));
                drop(press(&runtime, Some(&folder)));
                root_of(&runtime, &folder)
            })
            .collect();

        let refresh = runtime.refresh(Some(fixture.group), &CancelToken::never());

        assert!(matches!(refresh, Err(Error::Busy)), "{refresh:?}");
        let registry = runtime.registry();
        assert_eq!(registry.pending.len(), MAX_QUEUED_SCANS);
        for root in std::iter::once(&group).chain(&waiting) {
            assert!(registry.pending.contains_key(&Some(root.clone())));
        }
    }

    /// A queued scan reports the project refreshing, and one dropped unrun
    /// leaves the last refresh's failure as it was.
    #[test]
    fn a_failure_outlasts_a_scan_that_never_ran() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, mut worker) = static_runtime(temporary.path(), &selected);
        worker.collector.fails = true;
        refresh_once(&runtime, &mut worker, &selected).unwrap_err();
        let project = found(&runtime, &selected);
        let failed = unlisted(&selected, Activity::Failed(Failure::Refresh));
        assert_eq!(runtime.registry().status(&project), failed);

        runtime.prepare(&project);
        assert_eq!(
            runtime.registry().status(&project),
            unlisted(&selected, Activity::Refreshing)
        );
        let mut registry = runtime.registry();
        let oldest = oldest_queued(&registry, None).unwrap();
        drop_queued(&mut registry, &oldest);
        drop(registry);

        assert_eq!(runtime.registry().status(&project), failed);
    }

    /// A full queue drops the scan queued first, so the newest still runs
    /// (S6, K2).
    #[test]
    fn a_full_queue_drops_the_scan_queued_first() {
        let temporary = tempfile::tempdir().unwrap();
        let (runtime, _worker) = local_runtime(temporary.path());
        let folders: Vec<Directory> = (0..=MAX_QUEUED_SCANS)
            .map(|index| project(temporary.path(), &format!("project-{index:02}")))
            .collect();

        for folder in &folders {
            drop(press(&runtime, Some(folder)));
        }

        let first = root_of(&runtime, &folders[0]);
        let last = root_of(&runtime, &folders[MAX_QUEUED_SCANS]);
        let registry = runtime.registry();
        assert_eq!(registry.pending.len(), MAX_QUEUED_SCANS);
        assert!(!registry.pending.contains_key(&Some(first)));
        assert!(registry.pending.contains_key(&Some(last)));
    }

    /// The spec's `fixture`: a group folder holding two member repos. Each
    /// part's folder name is a term only that part gives.
    struct Fixture {
        group: Directory,
        alpha: Directory,
        beta: Directory,
    }

    const SAID: [&str; 3] = ["fixture dash hub", "aria dash kit", "other dash stt"];

    fn fixture(base: &Path) -> Fixture {
        let group = project(base, "Fixture-Hub");
        let [alpha, beta] = ["aria-kit", "other-stt"].map(|name| {
            let member = project(group.as_path(), name);
            std::fs::create_dir(member.as_path().join(".git")).unwrap();
            member
        });
        Fixture { group, alpha, beta }
    }

    /// Which of the fixture's parts a press in `folder` corrects: the
    /// group's own names, `alpha`'s, then `beta`'s.
    fn corrected_parts(runtime: &Runtime, folder: &Directory) -> [bool; 3] {
        let matcher = press(runtime, Some(folder));
        SAID.map(|said| matcher.correct(said).is_some())
    }

    /// Scans each part, members first, so each scan takes its own job.
    fn ready_fixture<C: Collector>(
        runtime: &Runtime,
        worker: &mut Worker<C>,
        parts: &[&Directory],
    ) {
        for part in parts {
            refresh_once(runtime, worker, part).unwrap();
        }
    }

    /// A part's own matcher's size, without the personal rules.
    fn part_bytes(runtime: &Runtime, folder: &Directory) -> usize {
        let registry = runtime.registry();
        live_matcher(&registry, &root_of(runtime, folder)).estimated_bytes()
            - registry.personal.estimated_bytes()
    }

    /// What one matcher of `parts` would take, by their own sizes.
    fn room_for_parts(runtime: &Runtime, parts: &[&Directory]) -> usize {
        let base = runtime.registry().personal.estimated_bytes();
        base + parts
            .iter()
            .map(|part| part_bytes(runtime, part))
            .sum::<usize>()
    }

    /// What one matcher of `parts` takes once their shared names merge.
    fn merged_bytes<C: Collector>(
        runtime: &Runtime,
        worker: &Worker<C>,
        parts: &[&Directory],
    ) -> usize {
        let roots: Vec<ProjectRoot> = parts.iter().map(|part| root_of(runtime, part)).collect();
        let names: Vec<ProjectNames> = {
            let registry = runtime.registry();
            roots
                .iter()
                .map(|root| {
                    let live = registry.entries[root].live.as_ref().unwrap();
                    live.prepared.names.clone()
                })
                .collect()
        };
        let names: Vec<&ProjectNames> = names.iter().collect();
        worker
            .compile_within(&names, LIVE_BYTES, &CancelToken::never())
            .unwrap()
            .estimated_bytes()
    }

    /// Leaves K3 `room` bytes, held by a list no eviction can drop, while
    /// the returned handle lives.
    fn leave_room<C: Collector>(runtime: &Runtime, worker: &Worker<C>, room: usize) -> Arc<Lists> {
        let filler = filler();
        let mut registry = runtime.registry();
        let used = worker.personal.estimated_bytes() + registry.live_bytes();
        registry
            .live_lists
            .push((Arc::downgrade(&filler), LIVE_BYTES - used - room));
        filler
    }

    /// The fixture's group build, offered as the worker would take it.
    fn offered(runtime: &Runtime, fixture: &Fixture) -> (ProjectRoot, Offer) {
        drop(press(runtime, Some(&fixture.group)));
        let (root, _) = runtime.take_marked().unwrap();
        let offer = runtime.registry().offer(&root).unwrap();
        (root, offer)
    }

    /// Scans as `LocalCollector` does, but parks the scan of `blocked` until
    /// the test lets it go.
    struct BlockingCollector {
        inner: LocalCollector<LocalExtractor>,
        blocked: PathBuf,
        entered: mpsc::Sender<()>,
        go: mpsc::Receiver<()>,
    }

    impl Collector for BlockingCollector {
        type Error = crate::extract::Error;

        fn collect(
            &mut self,
            selected: &Directory,
            deadline: Deadline,
            cancel: &CancelToken,
        ) -> Result<Discovery, collection::Error<Self::Error>> {
            if selected.as_path() == self.blocked {
                self.entered.send(()).unwrap();
                self.go.recv().unwrap();
            }
            self.inner.collect(selected, deadline, cancel)
        }
    }

    /// A group's press uses its own names and each member's (U2a, case 7).
    #[test]
    fn a_group_press_uses_its_own_and_each_members_names() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        drop(press(&runtime, Some(&fixture.group)));

        assert!(worker.combine_marked());

        assert_eq!(
            corrected_parts(&runtime, &fixture.group),
            [true, true, true]
        );
    }

    /// A group of 40 members, cold, scans every part and builds one matcher
    /// of them all, with no part dropped to make room (P4a, K2).
    #[test]
    fn a_cold_group_of_forty_members_holds_every_part() {
        let temporary = tempfile::tempdir().unwrap();
        let group = project(temporary.path(), "workspace");
        for index in 0..40 {
            let member = project(group.as_path(), &format!("member-{index:02}"));
            std::fs::create_dir(member.as_path().join(".git")).unwrap();
        }
        let (runtime, mut worker) = local_runtime(temporary.path());
        worker.initialize_personal().unwrap();
        drop(press(&runtime, Some(&group)));
        while let Some(Command { root, cancel, .. }) = runtime.take_queued() {
            let root = root.unwrap();
            let result =
                worker.refresh_project(&root, Deadline::never(), &cancel, &CancelToken::never());
            worker.finished(Some(&root), &cancel, &result);
        }
        drop(press(&runtime, Some(&group)));

        assert!(worker.combine_marked());

        let registry = runtime.registry();
        assert_eq!(registry.entries.len(), 41);
        let matcher = registry.groups[&root_of(&runtime, &group)]
            .matcher
            .as_ref()
            .unwrap();
        assert_eq!(matcher.held().len(), 41);
    }

    /// Members that fill the queue never drop their group's own scan, on
    /// any press. The member that finds no room waits for a later one (S6).
    #[test]
    fn a_groups_members_never_drop_its_own_scan() {
        let temporary = tempfile::tempdir().unwrap();
        let group = project(temporary.path(), "workspace");
        for index in 0..40 {
            let member = project(group.as_path(), &format!("member-{index:02}"));
            std::fs::create_dir(member.as_path().join(".git")).unwrap();
        }
        let (runtime, _worker) = local_runtime(temporary.path());
        let mut replies = Vec::new();
        for index in 0..24 {
            let folder = project(temporary.path(), &format!("asked-{index:02}"));
            let (reply, response) = mpsc::channel();
            replies.push(response);
            let requester = Requester {
                project: found(&runtime, &folder),
                reply,
            };
            let root = root_of(&runtime, &folder);
            runtime
                .enqueue(
                    &mut runtime.registry(),
                    Some(root),
                    Some(requester),
                    Refresh::Now,
                    None,
                )
                .unwrap();
        }
        let root = root_of(&runtime, &group);
        drop(press(&runtime, Some(&group)));

        drop(press(&runtime, Some(&group)));

        let registry = runtime.registry();
        assert_eq!(registry.pending.len(), MAX_QUEUED_SCANS);
        assert!(registry.pending.contains_key(&Some(root)));
    }

    /// A member still scanning is left out, and the rest serve (U2a, case 20).
    #[test]
    fn a_group_press_leaves_out_a_member_still_scanning() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(&runtime, &mut worker, &[&fixture.alpha, &fixture.group]);
        let beta = root_of(&runtime, &fixture.beta);
        drop(press(&runtime, Some(&fixture.group)));

        assert!(worker.combine_marked());

        assert!(runtime.registry().pending.contains_key(&Some(beta)));
        assert_eq!(
            corrected_parts(&runtime, &fixture.group),
            [true, true, false]
        );
    }

    /// A member a press inside it warmed serves the group's first press,
    /// before the group's own scan (U2a, U2b, case 26).
    #[test]
    fn a_warm_member_serves_the_groups_first_press() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(&runtime, &mut worker, &[&fixture.alpha]);

        let parts = corrected_parts(&runtime, &fixture.group);

        assert_eq!(parts, [false, true, false]);
    }

    /// A press neither builds nor queues a build for a group whose matcher
    /// is built from the parts ready now.
    #[test]
    fn a_second_group_press_reuses_its_matcher() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(&runtime, &mut worker, &[&fixture.alpha, &fixture.group]);
        drop(press(&runtime, Some(&fixture.group)));
        assert!(worker.combine_marked());
        let first = press(&runtime, Some(&fixture.group));

        let second = press(&runtime, Some(&fixture.group));

        assert!(Arc::ptr_eq(&first, &second));
        assert!(!worker.combine_marked());
    }

    /// A member's rescan with new names stops its group's matcher serving,
    /// and the group's next build holds them. One with the same names
    /// leaves the matcher current (U2b).
    #[test]
    fn a_members_rescan_reaches_the_groups_next_press() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        drop(press(&runtime, Some(&fixture.group)));
        assert!(worker.combine_marked());
        let built = press(&runtime, Some(&fixture.group));
        refresh_once(&runtime, &mut worker, &fixture.alpha).unwrap();
        assert!(Arc::ptr_eq(&built, &press(&runtime, Some(&fixture.group))));
        assert!(!worker.combine_marked());
        std::fs::write(fixture.alpha.as_path().join("vex-tool.rs"), "").unwrap();

        refresh_once(&runtime, &mut worker, &fixture.alpha).unwrap();

        let fallback = press(&runtime, Some(&fixture.group));
        assert_eq!(
            fallback.correct("vex dash tool dot rs").as_deref(),
            Some("vex-tool.rs")
        );
        assert!(worker.combine_marked());
        let rebuilt = press(&runtime, Some(&fixture.group));
        assert_eq!(
            rebuilt.correct("vex dash tool dot rs").as_deref(),
            Some("vex-tool.rs")
        );
        assert_eq!(rebuilt.correct(SAID[0]).as_deref(), Some("Fixture-Hub"));
    }

    /// A removed personal word never reaches a group press after the
    /// change (U2b at serve).
    #[test]
    fn a_removed_word_leaves_the_groups_matcher() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        std::fs::write(temporary.path().join("dictionary.txt"), "db2\n").unwrap();
        let (runtime, mut worker) = local_runtime(temporary.path());
        worker.initialize_personal().unwrap();
        ready_fixture(&runtime, &mut worker, &[&fixture.alpha, &fixture.group]);
        drop(press(&runtime, Some(&fixture.group)));
        assert!(worker.combine_marked());
        let built = press(&runtime, Some(&fixture.group));
        assert_eq!(built.correct("d b two").as_deref(), Some("db2"));

        edit_dictionary(temporary.path(), &mut worker, "\n");

        assert_eq!(
            press(&runtime, Some(&fixture.group)).correct("d b two"),
            None
        );
    }

    /// A build whose rules moved on while it ran is dropped, not published
    /// (U2b at publish).
    #[test]
    fn a_build_that_outlived_its_rules_is_not_published() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(&runtime, &mut worker, &[&fixture.alpha, &fixture.group]);
        drop(press(&runtime, Some(&fixture.group)));
        let (root, cancel) = runtime.take_marked().unwrap();
        let offer = runtime.registry().offer(&root).unwrap();
        let held = worker
            .build(&offer, LIVE_BYTES, &CancelToken::never())
            .unwrap();
        edit_dictionary(temporary.path(), &mut worker, "db2\n");

        let published = runtime.publish_group(&root, offer, held, &cancel);

        assert_eq!(published.unwrap(), Combined::Stale);
        assert!(runtime.registry().groups[&root].matcher.is_none());
    }

    /// A group too large for one matcher holds its own names, then members
    /// by most recent use, and status reports it partial (U2c, case 34).
    /// What K3 leaves stands in for the matcher limit, which no test-sized
    /// part reaches.
    #[test]
    fn a_group_too_large_for_one_matcher_holds_a_subset() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        drop(press(&runtime, Some(&fixture.group)));
        drop(press(&runtime, Some(&fixture.beta)));
        let room = usize::midpoint(
            merged_bytes(&runtime, &worker, &[&fixture.group, &fixture.beta]),
            merged_bytes(
                &runtime,
                &worker,
                &[&fixture.group, &fixture.beta, &fixture.alpha],
            ),
        );
        let _filler = leave_room(&runtime, &worker, room);

        assert!(worker.combine_marked());

        assert_eq!(
            corrected_parts(&runtime, &fixture.group),
            [true, false, true]
        );
        let status = runtime
            .status(Some(fixture.group.clone()), &CancelToken::never())
            .unwrap();
        assert_eq!(list(&status).completeness, Completeness::Partial);
    }

    /// A group's press queues its own scan and each member's that is
    /// missing or stale, not one scanned just now (S6).
    #[test]
    fn a_group_press_queues_each_missing_member() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(&runtime, &mut worker, &[&fixture.alpha]);

        drop(press(&runtime, Some(&fixture.group)));

        let registry = runtime.registry();
        for (folder, queued) in [
            (&fixture.group, true),
            (&fixture.alpha, false),
            (&fixture.beta, true),
        ] {
            let root = Some(root_of(&runtime, folder));
            assert_eq!(registry.pending.contains_key(&root), queued);
        }
    }

    /// Parts that publish one after another mark their group once, so it
    /// builds once, from the latest names.
    #[test]
    fn parts_that_publish_together_mark_their_group_once() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        drop(press(&runtime, Some(&fixture.group)));
        assert!(runtime.registry().marked.is_empty());

        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.group, &fixture.alpha, &fixture.beta],
        );

        assert_eq!(runtime.registry().marked.len(), 1);
        assert!(worker.combine_marked());
        assert!(!worker.combine_marked());
    }

    /// Forgetting a member removes its names from its group's next press
    /// (U2b, case 33). The group then builds without it.
    #[test]
    fn a_forgotten_member_leaves_its_groups_presses() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        drop(press(&runtime, Some(&fixture.group)));
        assert!(worker.combine_marked());
        let root = root_of(&runtime, &fixture.group);
        let beta = root_of(&runtime, &fixture.beta);

        runtime
            .forget(Some(fixture.beta.clone()), &CancelToken::never())
            .unwrap();

        assert!(runtime.registry().groups[&root].matcher.is_none());
        assert!(!corrected_parts(&runtime, &fixture.group)[2]);
        assert!(worker.combine_marked());
        assert!(
            !runtime.registry().groups[&root]
                .matcher
                .as_ref()
                .unwrap()
                .holds(&beta)
        );
        assert_eq!(
            corrected_parts(&runtime, &fixture.group),
            [true, true, false]
        );
    }

    #[test]
    fn forgetting_a_group_drops_every_part() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        drop(press(&runtime, Some(&fixture.group)));
        assert!(worker.combine_marked());

        runtime
            .forget(Some(fixture.group.clone()), &CancelToken::never())
            .unwrap();

        assert_eq!(
            runtime
                .status(Some(fixture.group.clone()), &CancelToken::never())
                .unwrap(),
            unlisted(&fixture.group, Activity::Idle)
        );
        assert_eq!(
            corrected_parts(&runtime, &fixture.group),
            [false, false, false]
        );
    }

    /// A forget drops the queued builds of groups holding it, and leaves
    /// another group's build queued.
    #[test]
    fn a_forget_drops_only_the_builds_holding_it() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let other = project(temporary.path(), "Other-Hub");
        let member = project(other.as_path(), "vex-cli");
        std::fs::create_dir(member.as_path().join(".git")).unwrap();
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[
                &fixture.alpha,
                &fixture.beta,
                &fixture.group,
                &member,
                &other,
            ],
        );
        drop(press(&runtime, Some(&fixture.group)));
        drop(press(&runtime, Some(&other)));

        runtime
            .forget(Some(fixture.beta.clone()), &CancelToken::never())
            .unwrap();

        let (marked, _) = runtime.take_marked().unwrap();
        assert!(marked == root_of(&runtime, &other));
        assert!(runtime.take_marked().is_none());
    }

    /// A forget ends a running build of a group holding it.
    #[test]
    fn a_forget_cancels_a_running_build_holding_it() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        drop(press(&runtime, Some(&fixture.group)));
        let (root, cancel) = runtime.take_marked().unwrap();

        runtime
            .forget(Some(fixture.beta.clone()), &CancelToken::never())
            .unwrap();

        assert!(cancel.load(Ordering::Acquire));
        let result = worker.combine(&root, &cancel, &mut None);
        assert!(result.is_err());
        runtime.finish_group(&root, &cancel, result, None);
        assert!(runtime.registry().groups[&root].matcher.is_none());
    }

    /// Each part a group press serves counts as used, so eviction takes the
    /// project used longest ago, not a member a group just used (K2).
    #[test]
    fn the_members_a_group_press_uses_stay_in_memory() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        let others: Vec<Directory> = (0..=MAX_PROJECTS - 3)
            .map(|index| project(temporary.path(), &format!("other-{index:02}")))
            .collect();
        for other in &others[..MAX_PROJECTS - 3] {
            refresh_once(&runtime, &mut worker, other).unwrap();
        }
        drop(press(&runtime, Some(&fixture.group)));
        assert!(worker.combine_marked());
        drop(press(&runtime, Some(&fixture.group)));

        refresh_once(&runtime, &mut worker, &others[MAX_PROJECTS - 3]).unwrap();

        let registry = runtime.registry();
        assert_eq!(registry.entries.len(), MAX_PROJECTS);
        for part in [&fixture.group, &fixture.alpha, &fixture.beta] {
            assert!(registry.entries.contains_key(&root_of(&runtime, part)));
        }
        assert!(
            !registry
                .entries
                .contains_key(&root_of(&runtime, &others[0]))
        );
    }

    /// Of a group's matcher and the lists its last press used with it, the
    /// matcher goes first, since a build costs less than a scan (K3).
    #[test]
    fn making_room_drops_a_group_matcher_before_the_lists_used_with_it() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        drop(press(&runtime, Some(&fixture.group)));
        assert!(worker.combine_marked());
        drop(press(&runtime, Some(&fixture.group)));
        let root = root_of(&runtime, &fixture.group);
        let bytes = {
            let mut registry = runtime.registry();
            let Some(Held::Parts { matcher, .. }) = registry.groups[&root]
                .matcher
                .as_ref()
                .map(|matcher| &matcher.held)
            else {
                panic!("a built group matcher")
            };
            let group = matcher.estimated_bytes();
            LIVE_BYTES - worker.personal.estimated_bytes() - registry.live_bytes() + group
        };

        make_room(&runtime, bytes, &[]).unwrap();

        let registry = runtime.registry();
        assert!(registry.groups[&root].matcher.is_none());
        for part in [&fixture.group, &fixture.alpha, &fixture.beta] {
            assert!(registry.entries[&root_of(&runtime, part)].live.is_some());
        }
    }

    /// One LRU orders group matchers and lists, so a list older than a group
    /// matcher's last press goes before it (K3).
    #[test]
    fn making_room_keeps_a_group_matcher_used_since_an_older_list() {
        let temporary = tempfile::tempdir().unwrap();
        let older = project(temporary.path(), "Older-Kit");
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&older, &fixture.alpha, &fixture.beta, &fixture.group],
        );
        drop(press(&runtime, Some(&fixture.group)));
        assert!(worker.combine_marked());
        drop(press(&runtime, Some(&fixture.group)));
        let root = root_of(&runtime, &fixture.group);
        let older_root = root_of(&runtime, &older);
        let bytes = {
            let mut registry = runtime.registry();
            let freed = live_matcher(&registry, &older_root).estimated_bytes();
            LIVE_BYTES - worker.personal.estimated_bytes() - registry.live_bytes() + freed
        };

        make_room(&runtime, bytes, &[]).unwrap();

        let registry = runtime.registry();
        assert!(registry.groups[&root].matcher.is_some());
        assert!(registry.entries[&older_root].live.is_none());
    }

    /// A failed build isn't repeated by the next press, only once a part
    /// changes, and status reports it (U2c).
    #[test]
    fn a_failed_group_build_waits_for_its_parts_to_change() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        let (root, offer) = offered(&runtime, &fixture);
        let cancel = Arc::clone(&runtime.registry().marked[&root].cancel);

        runtime.finish_group(&root, &cancel, Err(Error::TooLarge), Some(offer.tried()));

        drop(press(&runtime, Some(&fixture.group)));
        assert!(runtime.registry().marked.is_empty());
        let status = runtime
            .status(Some(fixture.group.clone()), &CancelToken::never())
            .unwrap();
        assert!(matches!(
            status,
            Status::Folder {
                activity: Activity::Failed(Failure::Limit),
                ..
            }
        ));
        std::fs::write(fixture.alpha.as_path().join("vex-tool.rs"), "").unwrap();
        refresh_once(&runtime, &mut worker, &fixture.alpha).unwrap();
        assert!(runtime.registry().marked.contains_key(&root));
    }

    /// A build short of room tries again once `REFRESH_INTERVAL` passed,
    /// though its parts are the same: the room may be free by then (K3).
    #[test]
    fn a_group_build_short_of_room_tries_again_later() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        let (root, offer) = offered(&runtime, &fixture);
        let cancel = Arc::clone(&runtime.registry().marked[&root].cancel);
        runtime.finish_group(&root, &cancel, Err(Error::TooLarge), Some(offer.tried()));
        let mut registry = runtime.registry();
        let group = registry.groups.get_mut(&root).unwrap();
        group.failed.as_mut().unwrap().at -= REFRESH_INTERVAL;
        drop(registry);

        drop(press(&runtime, Some(&fixture.group)));

        assert!(runtime.registry().marked.contains_key(&root));
    }

    /// A rescan leaves a member's last use as its last press set it, so
    /// U2c admits members by use, not by scan.
    #[test]
    fn a_rescan_leaves_a_members_last_use_to_presses() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        drop(press(&runtime, Some(&fixture.group)));
        drop(press(&runtime, Some(&fixture.beta)));

        refresh_once(&runtime, &mut worker, &fixture.alpha).unwrap();

        let room = usize::midpoint(
            merged_bytes(&runtime, &worker, &[&fixture.group, &fixture.beta]),
            merged_bytes(
                &runtime,
                &worker,
                &[&fixture.group, &fixture.beta, &fixture.alpha],
            ),
        );
        let _filler = leave_room(&runtime, &worker, room);
        assert!(worker.combine_marked());
        assert_eq!(
            corrected_parts(&runtime, &fixture.group),
            [true, false, true]
        );
    }

    /// A build too large for every part holds the most parts that fit
    /// (U2c).
    #[test]
    fn a_build_too_large_for_every_part_holds_the_most_that_fit() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        let (_, offer) = offered(&runtime, &fixture);
        let compiled = |count: usize| {
            let parts: Vec<&ProjectNames> = offer.parts[..count]
                .iter()
                .map(|part| &part.names)
                .collect();
            let matcher = worker.compile_within(&parts, LIVE_BYTES, &CancelToken::never());
            matcher.unwrap().estimated_bytes()
        };
        let room = usize::midpoint(compiled(2), compiled(3));

        let held = worker
            .build(&offer, room, &CancelToken::never())
            .unwrap()
            .held;

        assert!(matches!(held, Held::Parts { count: 2, .. }));
    }

    /// Members that give the same names merge in one matcher, so they all
    /// fit a room their own matchers' sizes add up past (U2c).
    #[test]
    fn members_that_share_names_fit_by_what_they_merge_to() {
        let temporary = tempfile::tempdir().unwrap();
        let group = project(temporary.path(), "workspace");
        let members: Vec<Directory> = ["first-tree", "second-tree", "third-tree"]
            .map(|name| {
                let member = project(group.as_path(), name);
                std::fs::create_dir(member.as_path().join(".git")).unwrap();
                for index in 0..100 {
                    std::fs::write(member.as_path().join(format!("shared_part_{index}.rs")), "")
                        .unwrap();
                }
                member
            })
            .into();
        let (runtime, mut worker) = local_runtime(temporary.path());
        let parts: Vec<&Directory> = members.iter().chain([&group]).collect();
        ready_fixture(&runtime, &mut worker, &parts);
        drop(press(&runtime, Some(&group)));
        let (root, _) = runtime.take_marked().unwrap();
        let offer = runtime.registry().offer(&root).unwrap();
        let every: Vec<&ProjectNames> = offer.parts.iter().map(|part| &part.names).collect();
        let merged = worker
            .compile_within(&every, LIVE_BYTES, &CancelToken::never())
            .unwrap()
            .estimated_bytes();
        let room = merged + merged / 10;
        assert!(room_for_parts(&runtime, &parts) > room);

        let held = worker
            .build(&offer, room, &CancelToken::never())
            .unwrap()
            .held;

        assert!(matches!(held, Held::Parts { count: 4, .. }));
    }

    /// A build cut short before any compile still serves the first part,
    /// which is ready, so the group reads partial rather than failed (U2c).
    #[test]
    fn a_group_build_cut_before_any_compile_serves_its_first_part() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        drop(press(&runtime, Some(&fixture.group)));
        let root = root_of(&runtime, &fixture.group);
        let offer = runtime.registry().offer(&root).unwrap();

        let held = worker
            .build(&offer, LIVE_BYTES, &CancelToken::from_fn(|| true))
            .unwrap()
            .held;

        assert!(matches!(held, Held::First));
    }

    /// A build its budget cuts short holds the most parts it built by then,
    /// so the group reads partial rather than one part (U2c, case 34).
    #[test]
    fn a_group_build_cut_short_holds_the_most_parts_built_in_time() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        drop(press(&runtime, Some(&fixture.group)));
        let root = root_of(&runtime, &fixture.group);
        let offer = runtime.registry().offer(&root).unwrap();
        assert_eq!(offer.parts.len(), 3);

        let held = worker
            .build(&offer, LIVE_BYTES, &cut_after_two(&worker, &offer))
            .unwrap()
            .held;

        assert!(matches!(held, Held::Parts { count: 2, .. }));
    }

    /// A budget that ends a build once it compiled the offer's first two
    /// parts.
    fn cut_after_two<C: Collector>(worker: &Worker<C>, offer: &Offer) -> CancelToken {
        let two: Vec<&ProjectNames> = offer.parts[..2].iter().map(|part| &part.names).collect();
        let checks = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&checks);
        let counting = CancelToken::from_fn(move || {
            counted.fetch_add(1, Ordering::Relaxed);
            false
        });
        worker.compile_within(&two, LIVE_BYTES, &counting).unwrap();
        let budget = checks.load(Ordering::Relaxed);
        let calls = AtomicUsize::new(0);
        CancelToken::from_fn(move || calls.fetch_add(1, Ordering::Relaxed) >= budget)
    }

    /// The fixture's group, published as a build its budget cut short at
    /// two of its three parts.
    fn cut_group<C: Collector>(
        runtime: &Runtime,
        worker: &Worker<C>,
        fixture: &Fixture,
    ) -> ProjectRoot {
        let (root, offer) = offered(runtime, fixture);
        let cancel = Arc::clone(&runtime.registry().marked[&root].cancel);
        let fitted = worker
            .build(&offer, LIVE_BYTES, &cut_after_two(worker, &offer))
            .unwrap();
        let published = runtime.publish_group(&root, offer, fitted, &cancel);
        runtime.finish_group(&root, &cancel, published, None);
        root
    }

    fn backdate_cut(runtime: &Runtime, root: &ProjectRoot) {
        let mut registry = runtime.registry();
        let matcher = registry.groups.get_mut(root).unwrap().matcher.as_mut();
        *matcher.unwrap().cut.as_mut().unwrap() -= REFRESH_INTERVAL;
    }

    /// A group its budget cut short builds again once `REFRESH_INTERVAL`
    /// passed, though its parts are the same (U2c).
    #[test]
    fn a_group_cut_short_builds_again_later() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        let root = cut_group(&runtime, &worker, &fixture);
        drop(press(&runtime, Some(&fixture.group)));
        assert!(!runtime.registry().marked.contains_key(&root));
        backdate_cut(&runtime, &root);

        drop(press(&runtime, Some(&fixture.group)));

        assert!(runtime.registry().marked.contains_key(&root));
    }

    /// A retry cut shorter than the build before it keeps that build's
    /// parts (U2c).
    #[test]
    fn a_shorter_retry_keeps_the_parts_held() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        let root = cut_group(&runtime, &worker, &fixture);
        backdate_cut(&runtime, &root);
        let (_, offer) = offered(&runtime, &fixture);
        let cancel = Arc::clone(&runtime.registry().marked[&root].cancel);
        let fitted = worker
            .build(&offer, LIVE_BYTES, &CancelToken::from_fn(|| true))
            .unwrap();

        let published = runtime.publish_group(&root, offer, fitted, &cancel);

        assert!(matches!(published, Ok(Combined::Unchanged)));
        let registry = runtime.registry();
        let matcher = registry.groups[&root].matcher.as_ref().unwrap();
        assert_eq!(matcher.held().len(), 2);
        assert!(!matcher.builds_again());
    }

    #[test]
    fn a_group_build_past_the_budget_without_its_own_names_is_too_large() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        drop(press(&runtime, Some(&fixture.group)));
        let root = root_of(&runtime, &fixture.group);
        let mut evicted = Removed::default();
        runtime.registry().evict_list(&root, &mut evicted);
        drop(evicted);
        assert!(worker.combine_marked());
        std::fs::write(fixture.alpha.as_path().join("vex-tool.rs"), "").unwrap();
        refresh_once(&runtime, &mut worker, &fixture.alpha).unwrap();
        let (marked, cancel) = runtime.take_marked().unwrap();
        assert!(marked == root);
        let offer = runtime.registry().offer(&root).unwrap();
        let fitted = worker
            .build(&offer, LIVE_BYTES, &CancelToken::never())
            .unwrap();
        let Held::Parts { matcher, .. } = &fitted.held else {
            panic!("one matcher of both members")
        };
        let releasing = runtime.registry().releasing_group(&root);
        let _filler = leave_room(&runtime, &worker, matcher.estimated_bytes() - 1 - releasing);

        let published = runtime.publish_group(&root, offer, fitted, &cancel);

        assert!(matches!(published, Err(Error::TooLarge)));
        assert!(runtime.registry().used() <= LIVE_BYTES);
    }

    #[test]
    fn a_group_build_without_its_own_names_keeps_to_the_real_room() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        drop(press(&runtime, Some(&fixture.group)));
        let root = root_of(&runtime, &fixture.group);
        let mut evicted = Removed::default();
        runtime.registry().evict_list(&root, &mut evicted);
        drop(evicted);
        assert!(worker.combine_marked());
        std::fs::write(fixture.alpha.as_path().join("vex-tool.rs"), "").unwrap();
        refresh_once(&runtime, &mut worker, &fixture.alpha).unwrap();
        let (marked, cancel) = runtime.take_marked().unwrap();
        assert!(marked == root);
        let offer = runtime.registry().offer(&root).unwrap();
        let whole = match worker.build(&offer, LIVE_BYTES, &CancelToken::never()) {
            Ok(Fitted {
                held: Held::Parts { count: 2, matcher },
                ..
            }) => matcher.estimated_bytes(),
            _ => panic!("one matcher of both members"),
        };
        drop(offer);
        let releasing = runtime.registry().releasing_group(&root);
        let _filler = leave_room(&runtime, &worker, whole - 1 - releasing);

        let result = worker.combine(&root, &cancel, &mut None);

        assert!(matches!(result, Ok(Combined::Published)));
        let registry = runtime.registry();
        let held = registry.groups[&root]
            .matcher
            .as_ref()
            .map(|built| &built.held);
        assert!(matches!(held, Some(Held::First)));
    }

    /// The fixture's parts and an older list, each scanned, and the group's
    /// build taken. Returns the group's root and the real size of one
    /// matcher holding every part.
    fn group_beside_older<C: Collector>(
        runtime: &Runtime,
        worker: &mut Worker<C>,
        older: &Directory,
        fixture: &Fixture,
    ) -> (ProjectRoot, usize) {
        ready_fixture(
            runtime,
            worker,
            &[older, &fixture.alpha, &fixture.beta, &fixture.group],
        );
        let (root, offer) = offered(runtime, fixture);
        let parts: Vec<&ProjectNames> = offer.parts.iter().map(|part| &part.names).collect();
        let whole = worker.compile_within(&parts, LIVE_BYTES, &CancelToken::never());
        (root, whole.unwrap().estimated_bytes())
    }

    /// Builds the group `offered` took, as the worker does. `true` once it
    /// published.
    fn combine_offered<C: Collector>(
        runtime: &Runtime,
        worker: &Worker<C>,
        root: &ProjectRoot,
    ) -> bool {
        let cancel = Arc::clone(&runtime.registry().marked[root].cancel);
        let result = worker.combine(root, &cancel, &mut None);
        let published = matches!(result, Ok(Combined::Published));
        runtime.finish_group(root, &cancel, result, None);
        published
    }

    /// A group build makes room for its matcher's real size, not for its
    /// parts' own sizes, so an older list stays while the real matcher fits
    /// beside it (K3).
    #[test]
    fn a_group_build_takes_no_list_its_matcher_fits_beside() {
        let temporary = tempfile::tempdir().unwrap();
        let older = project(temporary.path(), "Older-Kit");
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        let (root, whole) = group_beside_older(&runtime, &mut worker, &older, &fixture);
        let all = [&fixture.group, &fixture.alpha, &fixture.beta];
        let room = room_for_parts(&runtime, &all) - 1;
        assert!(whole <= room, "one matcher takes {whole} of {room} bytes");
        let _filler = leave_room(&runtime, &worker, room);

        assert!(combine_offered(&runtime, &worker, &root));

        assert_eq!(
            corrected_parts(&runtime, &fixture.group),
            [true, true, true]
        );
        assert!(
            runtime.registry().entries[&root_of(&runtime, &older)]
                .live
                .is_some()
        );
    }

    /// A group build counts the room it can make, so an older list doesn't
    /// leave the group partial. Its publish takes that list once the real
    /// matcher needs the room (K3, U2c).
    #[test]
    fn a_group_build_makes_room_for_all_its_parts() {
        let temporary = tempfile::tempdir().unwrap();
        let older = project(temporary.path(), "Older-Kit");
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        let (root, whole) = group_beside_older(&runtime, &mut worker, &older, &fixture);
        let all = [&fixture.group, &fixture.alpha, &fixture.beta];
        let room = whole - 1;
        let makeable = room + part_bytes(&runtime, &older);
        let own = room_for_parts(&runtime, &all);
        assert!(
            makeable >= own,
            "{makeable} bytes can't admit parts of {own}"
        );
        let _filler = leave_room(&runtime, &worker, room);

        assert!(combine_offered(&runtime, &worker, &root));

        assert_eq!(
            corrected_parts(&runtime, &fixture.group),
            [true, true, true]
        );
        assert!(
            runtime.registry().entries[&root_of(&runtime, &older)]
                .live
                .is_none()
        );
    }

    /// A group evicted past `MAX_PROJECTS` takes its queued build with it,
    /// so the builds stay bounded by the groups.
    #[test]
    fn an_evicted_group_drops_its_queued_build() {
        let temporary = tempfile::tempdir().unwrap();
        let (runtime, _worker) = local_runtime(temporary.path());
        let roots: Vec<ProjectRoot> = (0..MAX_PROJECTS)
            .map(|index| {
                root_of(
                    &runtime,
                    &project(temporary.path(), &format!("group-{index:02}")),
                )
            })
            .collect();
        let fixture = fixture(temporary.path());
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let start = Instant::now();
            let mut registry = runtime.registry();
            for (index, root) in roots.iter().enumerate() {
                let group = Group {
                    members: Vec::new(),
                    used: start + Duration::from_millis(index as u64),
                    matcher: None,
                    failed: None,
                    born: None,
                };
                registry.groups.insert(root.clone(), group);
            }
            let queued = Queued {
                cancel: Arc::clone(&cancel),
                order: 0,
                turn: Turn::Waiting,
            };
            registry.marked.insert(roots[0].clone(), queued);
        }

        drop(press(&runtime, Some(&fixture.group)));

        assert!(!runtime.registry().marked.contains_key(&roots[0]));
        assert!(cancel.load(Ordering::Acquire));
    }

    /// The worker runs a scan queued before a group's build first, so the
    /// build takes that part's names too.
    #[test]
    fn a_group_builds_only_after_the_scans_queued_before_it() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (entered_tx, entered) = mpsc::channel();
        let (go, go_rx) = mpsc::channel();
        let (runtime, mut worker) = Runtime::new_with(
            true,
            key(),
            personal(temporary.path()),
            settings(temporary.path()),
            resolver(temporary.path()),
            BlockingCollector {
                inner: LocalCollector::new(LocalExtractor, home(temporary.path())),
                blocked: canonical(&fixture.beta),
                entered: entered_tx,
                go: go_rx,
            },
        );
        ready_fixture(&runtime, &mut worker, &[&fixture.alpha, &fixture.group]);
        drop(press(&runtime, Some(&fixture.group)));
        let root = root_of(&runtime, &fixture.group);
        assert!(runtime.registry().marked.contains_key(&root));

        let thread = worker.spawn().unwrap();

        entered.recv_timeout(WAIT).unwrap();
        let built_first = runtime.registry().groups[&root].matcher.is_some();
        // The scan parks until `go`, and the worker's join waits for it, so
        // the scan goes before any assertion can unwind.
        go.send(()).unwrap();
        drop(thread);
        assert!(!built_first);
    }

    /// A press's names never wait on a group's build (Gap 4). The test's
    /// token parks the compile until the press has its names.
    #[test]
    fn a_press_takes_its_names_while_a_group_builds() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        let (_, offer) = offered(&runtime, &fixture);
        let (entered_tx, entered) = mpsc::channel();
        let (go, go_rx) = mpsc::channel::<()>();
        let parked = Mutex::new(Some((entered_tx, go_rx)));
        let token = CancelToken::from_fn(move || {
            if let Some((entered, go)) = parked.lock().unwrap().take() {
                entered.send(()).unwrap();
                go.recv().unwrap();
            }
            false
        });
        let building =
            std::thread::spawn(move || worker.build(&offer, LIVE_BYTES, &token).map(drop));
        entered.recv_timeout(WAIT).unwrap();

        let (named, names) = mpsc::channel();
        let pressing = {
            let runtime = Arc::clone(&runtime);
            let project = found(&runtime, &fixture.group);
            std::thread::spawn(move || {
                named
                    .send(runtime.names(Some(&project)).term_count())
                    .unwrap();
            })
        };

        assert!(names.recv_timeout(WAIT).is_ok());
        pressing.join().unwrap();
        go.send(()).unwrap();
        building.join().unwrap().unwrap();
    }

    /// A group's refresh reports what its status does: the matcher its
    /// presses use (U2c).
    #[test]
    fn a_groups_refresh_reports_its_group_matcher() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        drop(press(&runtime, Some(&fixture.group)));
        assert!(worker.combine_marked());
        let combined = press(&runtime, Some(&fixture.group)).term_count();
        let root = root_of(&runtime, &fixture.group);
        runtime.prepare(&found(&runtime, &fixture.group));
        let Command { cancel, .. } = runtime.take_queued().unwrap();
        let result =
            worker.refresh_project(&root, Deadline::never(), &cancel, &CancelToken::never());
        let (reply, response) = mpsc::channel();
        let requester = Requester {
            project: found(&runtime, &fixture.group),
            reply,
        };

        worker.conclude(Some(&root), &cancel, result, Some(requester));

        let status = response.recv().unwrap().unwrap();
        assert_eq!(list(&status).terms, combined);
    }

    /// Runs one job as the worker's loop does.
    fn work<C: Collector>(worker: &mut Worker<C>, command: Command) {
        let Command {
            root,
            cancel,
            requester,
        } = command;
        let token = worker.control(Arc::clone(&cancel), Deadline::never());
        let result = match root.as_ref() {
            Some(root) => worker.refresh_project(root, Deadline::never(), &cancel, &token),
            None => worker.refresh_personal(),
        };
        worker.conclude(root.as_ref(), &cancel, result, requester);
    }

    #[test]
    fn a_group_prepared_at_start_builds_its_matcher_for_the_first_press() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        runtime.prepare(&found(&runtime, &fixture.group));
        while let Some(command) = runtime.take_queued() {
            work(&mut worker, command);
        }

        assert!(worker.combine_marked());

        assert_eq!(
            corrected_parts(&runtime, &fixture.group),
            [true, true, true]
        );
    }

    #[test]
    fn a_cold_groups_refresh_builds_its_matcher_for_the_first_press() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        let refresh = refreshing(&runtime, &fixture.group);
        let request = worker.requests.recv().unwrap();
        work(&mut worker, request);
        refresh.join().unwrap().unwrap();
        while let Some(command) = runtime.take_queued() {
            work(&mut worker, command);
        }
        let status = || {
            runtime
                .status(Some(fixture.group.clone()), &CancelToken::never())
                .unwrap()
        };
        assert!(
            matches!(
                status(),
                Status::Folder {
                    activity: Activity::Refreshing,
                    ..
                }
            ),
            "{:?}",
            status()
        );

        assert!(worker.combine_marked());

        assert!(is_ready(&status()), "{:?}", status());
        assert_eq!(
            corrected_parts(&runtime, &fixture.group),
            [true, true, true]
        );
    }

    /// A group's refresh scans every part. Its reply says it refreshes while
    /// a part's scan waits, and once the worker is done, the group is idle
    /// and its next press has a member's new name.
    #[test]
    fn a_groups_refresh_scans_every_part() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        drop(press(&runtime, Some(&fixture.group)));
        assert!(worker.combine_marked());
        let alpha = fixture.alpha.as_path();
        std::fs::rename(alpha.join("notes.txt"), alpha.join("vex-tool.rs")).unwrap();
        let refresh = refreshing(&runtime, &fixture.group);

        let request = worker.requests.recv().unwrap();
        work(&mut worker, request);

        let replied = refresh.join().unwrap().unwrap();
        assert!(
            matches!(
                replied,
                Status::Folder {
                    activity: Activity::Refreshing,
                    ..
                }
            ),
            "{replied:?}"
        );
        while let Some(command) = runtime.take_queued() {
            work(&mut worker, command);
        }
        while worker.combine_marked() {}
        let status = runtime
            .status(Some(fixture.group.clone()), &CancelToken::never())
            .unwrap();
        assert!(is_ready(&status), "{status:?}");
        assert_eq!(
            press(&runtime, Some(&fixture.group))
                .correct("vex dash tool dot rs")
                .as_deref(),
            Some("vex-tool.rs")
        );
    }
}
