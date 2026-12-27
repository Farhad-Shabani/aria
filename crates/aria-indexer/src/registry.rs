use super::finder::{FinderThread, LOOKUP_BUDGET, ProjectFinder};
use super::names::{ProjectNames, ScanError};
use super::press::Readiness;
use super::project::{self, Project, ProjectResolver, ProjectRoot};
use super::{
    Activity, Failure, List, Parts, Status, branches,
    collection::{self, Collector},
    dictionary::{AddWordOutcome, Dictionary, DictionaryError, RemoveWordOutcome},
    discover::LocalCollector,
    extract::LocalExtractor,
    select,
};
use aria_kit::cancel::{CancelToken, Deadline};
use aria_kit::transcription::FavoredWords;
use aria_kit::transcription::layer::vocabulary::{
    Holders, MatchError, NameTable, PersonalRules, SLOTS, Slot, TableWatch, VocabularyMatcher,
};
use aria_primitives::Cause;
use aria_primitives::error_chain;
use aria_settings::rpc::RpcErrorCode;
use aria_settings::{Directory, SettingsStore};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

mod memory;
mod personal;
mod worker;

use memory::Memory;
pub use personal::PersonalSources;
pub use worker::{Worker, WorkerThread};

const MAX_PROJECTS: usize = SLOTS;
/// Scans waiting or running.
const MAX_QUEUED_SCANS: usize = 64;
// A group's press holds and queues the group and every member at once, so
// a smaller bound would drop the group's own parts.
const _: () = assert!(MAX_PROJECTS > project::MAX_MEMBERS);
const _: () = assert!(MAX_QUEUED_SCANS > project::MAX_MEMBERS);
const REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const WORKER_POLL: Duration = Duration::from_millis(20);
const SOURCES_POLL: Duration = Duration::from_secs(1);
/// How long the worker waits to read personal rules again after a failure
/// no save fixes. The wait doubles after each failure, up to
/// `MAX_PERSONAL_RETRY`.
const PERSONAL_RETRY: Duration = Duration::from_secs(1);
const MAX_PERSONAL_RETRY: Duration = Duration::from_secs(60);
const LIVE_BYTES: usize = 128 * 1024 * 1024;
const TABLE_BUDGET: Duration = Duration::from_secs(2);
const REFRESH_BUDGET: Duration = Duration::from_secs(10);
// The scan stops here, leaving the rest of the refresh budget for selection
// and compilation.
const SCAN_BUDGET: Duration = Duration::from_secs(5);

type Reply = mpsc::Sender<Result<Status, Error>>;

/// A request waiting on a refresh, and the project its reply reports on.
struct Requester {
    project: Project,
    reply: Reply,
}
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
    #[error("vocabulary work ran out of time")]
    OutOfTime,
    #[error("vocabulary names wait for a rebuild under new personal rules")]
    Rebuilding,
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
            Error::Busy | Error::OutOfTime | Error::Rebuilding => Self::Busy,
            Error::Cancelled => Self::Cancelled,
            Error::Unavailable(_) => Self::Internal,
            Error::Unsupported => Self::Unsupported,
            Error::TooLarge => Self::PayloadTooLarge,
            Error::NoDirectory | Error::NoProject | Error::InvalidWord(_) => Self::InvalidRequest,
            Error::Resolve(error) => match error {
                project::Error::Cancelled => Self::Cancelled,
                project::Error::OutOfTime => Self::Busy,
                project::Error::NotAFolder => Self::InvalidRequest,
                project::Error::Network => Self::Unsupported,
                project::Error::MountTable(_) | project::Error::Unreadable(_) => Self::Internal,
            },
        }
    }
}

impl From<&Error> for Failure {
    fn from(error: &Error) -> Self {
        match error {
            Error::TooLarge | Error::OutOfTime => Self::Limit,
            Error::Busy
            | Error::Cancelled
            | Error::Unavailable(_)
            | Error::Rebuilding
            | Error::Unsupported
            | Error::NoDirectory
            | Error::NoProject
            | Error::Resolve(_)
            | Error::InvalidWord(_) => Self::Refresh,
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
            collection::Error::Cancelled => Self::Cancelled,
            error => Self::unavailable(error),
        }
    }
}

impl From<branches::Error> for Error {
    fn from(error: branches::Error) -> Self {
        match error {
            branches::Error::Cancelled => Self::Cancelled,
        }
    }
}

impl From<select::Error> for Error {
    fn from(error: select::Error) -> Self {
        tracing::debug!(error = %error_chain(&error), "vocabulary selection stopped");
        match error {
            select::Error::Cancelled => Self::Cancelled,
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
            error @ ScanError::RootChanged => Self::unavailable(error),
            ScanError::Unreadable(error) => Self::unavailable(error),
        }
    }
}

impl From<MatchError> for Error {
    fn from(error: MatchError) -> Self {
        match error {
            MatchError::TooLarge => Self::TooLarge,
            MatchError::Cancelled => Self::Cancelled,
            MatchError::InvalidName => Self::Unavailable(None),
        }
    }
}

struct Live {
    names: ProjectNames,
    slot: Slot,
}

pub(super) struct Published {
    pub(super) evicted: Vec<Slot>,
    pub(super) stats: PublishStats,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct PublishStats {
    pub(super) table_bytes: usize,
    pub(super) live_bytes: usize,
    pub(super) projects: usize,
    pub(super) evictions: usize,
}

struct Entry {
    live: Option<Live>,
    failure: Option<Failure>,
    used: Instant,
}

#[derive(Clone, PartialEq, Eq)]
enum SlotUse {
    Free,
    /// A project's live slot. The project's entry names the slot.
    Owned,
    /// Out of the table's live slots, with its names still in the table
    /// until the worker clears them.
    Retired,
}

/// The project names one press has, which it keeps while the table lags
/// new personal rules.
#[derive(Default)]
pub(crate) struct PressState {
    names: Option<Arc<VocabularyMatcher>>,
}

enum Served {
    Names(Arc<VocabularyMatcher>),
    /// None of the project's parts is ready.
    Miss,
    /// The table lags the personal rules, so the press keeps what it has.
    Lagging,
}

/// What the registry removes under its lock, dropped once the lock is let go.
#[derive(Default)]
struct Removed {
    _entries: Vec<Entry>,
    _lives: Vec<Live>,
    _tables: Vec<NameTable>,
    _views: Vec<Arc<VocabularyMatcher>>,
}

/// A part's names, and the table update that adds them, planned under the
/// lock and built outside it.
struct Plan {
    slot: Slot,
    /// The table to build from, or none when it holds these names already.
    base: Option<NameTable>,
    /// Slots the build clears first, to take one of them.
    clear: Vec<Slot>,
    /// The project whose slot the build takes, dropped only on publish.
    victim: Option<ProjectRoot>,
    /// What the build may allocate.
    room: usize,
}

struct Queued {
    cancel: Arc<AtomicBool>,
    /// The worker takes the oldest first, and a full queue drops the oldest
    /// waiting one.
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

enum DictionaryState {
    Changed,
    Unconfirmed,
    Current,
}

struct Registry {
    entries: HashMap<ProjectRoot, Entry>,
    /// The `None` key queues the personal rules' rebuild.
    pending: HashMap<Option<ProjectRoot>, Queued>,
    next_order: u64,
    last_attempt: HashMap<ProjectRoot, Instant>,
    dictionary: DictionaryState,
    personal: Arc<VocabularyMatcher>,
    personal_revision: u64,
    /// Every project's names, built under the rules of `table_revision`.
    table: NameTable,
    table_revision: u64,
    /// When rebuilding the table under new rules, or clearing a retired
    /// slot, last failed. Each waits `REFRESH_INTERVAL` to try again.
    rebuild_failed: Option<Instant>,
    clear_failed: Option<Instant>,
    slots: [SlotUse; SLOTS],
    /// One matcher per served set of the current table, so a press reading
    /// the same names twice gets the same matcher.
    views: HashMap<Holders, Arc<VocabularyMatcher>>,
    // The key doesn't track changes to phrases or personal rules.
    favored_views: HashMap<Holders, FavoredWords>,
    memory: Memory,
}

impl Registry {
    /// What `LIVE_BYTES` counts: the table and any older one a press holds,
    /// every list, and the personal rules and matchers.
    fn used(&mut self) -> usize {
        self.memory.used(&self.table, self.table_revision)
    }

    /// The slots whose names a press holds: those of every matcher a press
    /// still has from the current table.
    fn in_use(&self) -> Holders {
        self.views
            .iter()
            .filter(|(_, view)| Arc::strong_count(view) > 1)
            .fold(Holders::NONE, |in_use, (served, _)| in_use.union(*served))
    }

    fn table_in_use(&self) -> bool {
        self.views.values().any(|view| Arc::strong_count(view) > 1)
            || self.memory.holds_view_of(&self.table)
    }

    /// What `used()` gains and what it loses once `next` replaces the
    /// table, or once the table goes with no `next`.
    fn table_change(&self, next: Option<&NameTable>) -> (usize, usize) {
        let before = self.memory.tables(&self.table);
        let after = self
            .memory
            .tables_after(&self.table, next, self.table_in_use());
        (after.saturating_sub(before), before.saturating_sub(after))
    }

    /// What replacing the current rules frees, or 0 while anything else
    /// holds them. The table holds them while it stays, so `table_replaced`
    /// says whether it goes too.
    fn rules_freed(&self, table_replaced: bool) -> usize {
        let table_keeps = self.table_revision == self.personal_revision
            && (!table_replaced || self.table_in_use());
        let kept = table_keeps
            || Arc::strong_count(&self.personal) > 1
            || self
                .memory
                .holds_rules(self.personal_revision, &self.personal);
        if kept { 0 } else { self.memory.rules }
    }

    /// Each project that may go to make room, with when it was used and what
    /// taking it out gives back: the names no other project holds, and its
    /// lists. None that a press holds, or that `protected` names.
    fn reclaimable(&self, protected: &[ProjectRoot]) -> Vec<(Instant, ProjectRoot, usize)> {
        // A press on an older table may share a slot's names with the
        // current one, so taking them out may free nothing.
        let in_use = self.in_use().union(self.memory.in_use_before());
        let exclusive = self.table.exclusive_bytes();
        self.entries
            .iter()
            .filter(|(root, _)| !protected.contains(root))
            .filter_map(|(root, entry)| {
                let live = entry.live.as_ref()?;
                (!in_use.contains(live.slot)).then(|| {
                    let freed =
                        exclusive[live.slot.index()] + Memory::freed_lists(live.names.lists());
                    (entry.used, root.clone(), freed)
                })
            })
            .collect()
    }

    /// The most an update may allocate, once room is made: what `LIVE_BYTES`
    /// leaves beside everything that stays.
    fn room(&mut self, protected: &[ProjectRoot]) -> usize {
        let evictable: usize = self
            .reclaimable(protected)
            .iter()
            .map(|(_, _, bytes)| bytes)
            .sum();
        let staying = self.used().saturating_sub(evictable);
        LIVE_BYTES.saturating_sub(staying)
    }

    /// Makes room for `bytes` more, counting `releasing` as gone, by taking
    /// out the projects used longest ago. It never takes one a press holds
    /// or one `protected` names. It takes nothing when even all of that
    /// would leave too little. The slots it retires come back for the caller to
    /// clear, with what to drop once the lock is let go.
    fn make_room_for(
        &mut self,
        bytes: usize,
        releasing: usize,
        protected: &[ProjectRoot],
    ) -> Result<(Vec<Slot>, Removed), Error> {
        let mut candidates = self.reclaimable(protected);
        let mut used = self.used().saturating_sub(releasing);
        let evictable: usize = candidates.iter().map(|(_, _, bytes)| bytes).sum();
        if !fits(used.saturating_sub(evictable), bytes) {
            return Err(Error::TooLarge);
        }
        candidates.sort_by_key(|(used, _, _)| *used);
        let mut retired = Vec::new();
        let mut removed = Removed::default();
        for (_, root, freed) in candidates {
            if fits(used, bytes) {
                break;
            }
            retired.extend(self.evict(&root, &mut removed));
            used = used.saturating_sub(freed);
        }
        Ok((retired, removed))
    }

    fn set_dictionary(&mut self, state: DictionaryState) {
        self.dictionary = state;
        self.favored_views.clear();
    }

    /// Takes `slot` out of the table's live slots at once, copying nothing.
    /// Its names stay until it is cleared.
    fn retire(&mut self, slot: Slot, removed: &mut Removed) {
        self.table = self.table.retired(slot);
        self.slots[slot.index()] = SlotUse::Retired;
        self.favored_views.clear();
        self.retire_views(self.table.watch(), removed);
    }

    /// Moves the matchers of `table` out, still watched while a press holds
    /// one.
    fn retire_views(&mut self, table: TableWatch, removed: &mut Removed) {
        for (served, view) in self.views.drain() {
            self.memory.watch_view(&view, served, table.clone());
            removed._views.push(view);
        }
    }

    /// Takes out `root`'s names. Its entry stays, to report the eviction.
    fn evict(&mut self, root: &ProjectRoot, removed: &mut Removed) -> Option<Slot> {
        let live = self.entries.get_mut(root).and_then(|entry| {
            entry.failure = Some(Failure::Evicted);
            entry.live.take()
        })?;
        let slot = live.slot;
        self.retire(slot, removed);
        removed._lives.push(live);
        self.last_attempt.remove(root);
        Some(slot)
    }

    fn remove_names(&mut self, root: &ProjectRoot, removed: &mut Removed) -> Option<Slot> {
        let entry = self.entries.remove(root)?;
        let slot = entry.live.as_ref().map(|live| live.slot);
        if let Some(slot) = slot {
            self.retire(slot, removed);
        }
        removed._entries.push(entry);
        slot
    }

    /// Puts `table` in place of the current one. A press holding the old
    /// one keeps it, and it stays counted while it lives. Each retired
    /// slot the new table no longer holds is free again.
    fn install(&mut self, table: NameTable, removed: &mut Removed) {
        let old = std::mem::replace(&mut self.table, table);
        self.memory.replaced(&old, &self.table, self.table_revision);
        self.favored_views.clear();
        self.retire_views(old.watch(), removed);
        removed._tables.push(old);
        for slot in Slot::all() {
            if self.slots[slot.index()] == SlotUse::Retired && !self.table.holds(slot) {
                self.slots[slot.index()] = SlotUse::Free;
            }
        }
    }

    /// `table`, built from an older one, with every slot retired since then
    /// retired in it too, except `own`, which the build gave names.
    fn rebased(&self, mut table: NameTable, own: Option<Slot>) -> NameTable {
        for slot in Slot::all() {
            if Some(slot) != own && table.live().contains(slot) && !self.table.live().contains(slot)
            {
                table = table.retired(slot);
            }
        }
        table
    }

    /// A group refreshes while any part's scan waits or runs.
    fn status(&self, project: &Project) -> Status {
        let root = project.root();
        let entry = self.entries.get(root);
        let activity = if project
            .parts()
            .any(|part| self.pending.contains_key(&Some(part.clone())))
        {
            Activity::Refreshing
        } else {
            entry
                .and_then(|entry| entry.failure)
                .map_or(Activity::Idle, Activity::Failed)
        };
        let lives: Vec<&Live> = project
            .parts()
            .filter_map(|part| self.entries.get(part)?.live.as_ref())
            .collect();
        let list = (!lives.is_empty()).then(|| {
            let served = lives.iter().map(|live| live.slot).collect();
            List {
                terms: self.table.term_count(served),
                found: lives.iter().map(|live| live.names.found()).sum(),
                completeness: lives
                    .iter()
                    .map(|live| live.names.completeness())
                    .max()
                    .unwrap_or_default(),
                is_stale: self.table_revision != self.personal_revision,
                parts: (!project.members().is_empty()).then(|| Parts {
                    ready: lives.len(),
                    total: 1 + project.members().len(),
                }),
            }
        });
        Status::Folder {
            project_root: Some(root.as_path().to_path_buf()),
            list,
            activity,
        }
    }

    /// The project's names ready now: every ready part, from the current
    /// table. Each part it serves counts as used.
    fn serve(&mut self, project: &Project) -> Served {
        let now = Instant::now();
        let root = project.root();
        if let Some(entry) = self.entries.get_mut(root) {
            entry.used = now;
        }
        // Names built under older rules may respell what the new rules
        // don't, so no press switches to them.
        if self.table_revision != self.personal_revision {
            return Served::Lagging;
        }
        let mut served = Holders::NONE;
        for part in project.parts() {
            if let Some(entry) = self.entries.get_mut(part)
                && let Some(live) = &entry.live
            {
                served = served.with(live.slot);
                entry.used = now;
            }
        }
        if served.is_empty() {
            return Served::Miss;
        }
        let table = &self.table;
        Served::Names(Arc::clone(
            self.views
                .entry(served)
                .or_insert_with(|| Arc::new(table.matcher(served))),
        ))
    }

    fn favored_for(&mut self, project: Option<&Project>) -> FavoredWords {
        let personal = match self.dictionary {
            DictionaryState::Current => self.personal.favored(),
            DictionaryState::Changed | DictionaryState::Unconfirmed => FavoredWords::default(),
        };
        let Some(project) = project else {
            return personal;
        };
        let mut served = Holders::NONE;
        for part in project.parts() {
            if let Some(Entry {
                live: Some(live), ..
            }) = self.entries.get(part)
            {
                served = served.with(live.slot);
            }
        }
        if served.is_empty() {
            return personal;
        }
        if let Some(cached) = self.favored_views.get(&served) {
            return cached.clone();
        }
        let project_phrases = self.project_boost_phrases(project, served);
        let favored = if project_phrases.is_empty() {
            personal
        } else {
            personal.with_project(project_phrases)
        };
        self.favored_views.insert(served, favored.clone());
        favored
    }

    fn project_boost_phrases(&self, project: &Project, served: Holders) -> Vec<String> {
        let part_lists: Vec<&[String]> = project
            .parts()
            .filter_map(|part| {
                let live = self.entries.get(part)?.live.as_ref()?;
                Some(live.names.boost_phrases())
            })
            .collect();
        let max_len = part_lists.iter().map(|list| list.len()).max().unwrap_or(0);
        let mut phrases = Vec::new();
        let mut seen = std::collections::HashSet::new();
        // One large repository could otherwise fill the whole list.
        for index in 0..max_len {
            for list in &part_lists {
                if let Some(phrase) = list.get(index)
                    && (part_lists.len() == 1 || !self.table.is_shared_form(phrase, served))
                    && seen.insert(phrase.as_str())
                {
                    phrases.push(phrase.clone());
                    if phrases.len() >= select::MAX_BOOST_PHRASES {
                        return phrases;
                    }
                }
            }
        }
        phrases
    }

    /// A part whose scan failed is settled, with no names, until a later
    /// scan lands. An evicted part rescans on its next read, so it loads.
    fn readiness(&self, project: &Project) -> Readiness {
        let mut found = 0;
        for part in project.parts() {
            match self.entries.get(part) {
                Some(Entry {
                    live: Some(live), ..
                }) => found += live.names.found(),
                Some(Entry {
                    live: None,
                    failure: Some(Failure::Limit | Failure::Refresh),
                    ..
                }) => {}
                _ => return Readiness::Loading,
            }
        }
        if found == 0 {
            Readiness::Empty
        } else {
            Readiness::Ready
        }
    }

    fn forget(&mut self, project: &Project) -> Removed {
        let mut removed = Removed::default();
        for part in project.parts() {
            if let Some(queued) = self.pending.remove(&Some(part.clone())) {
                queued.cancel.store(true, Ordering::Release);
            }
            self.last_attempt.remove(part);
            self.remove_names(part, &mut removed);
        }
        removed
    }

    /// Makes room for `root`'s entry: past `MAX_PROJECTS`, the project used
    /// longest ago goes, whether a repo, a group or a member. Its slot
    /// comes back retired, for the caller to clear.
    fn make_room(&mut self, root: &ProjectRoot, removed: &mut Removed) -> Option<Slot> {
        let oldest = self.over_cap(root)?;
        self.drop_project(&oldest, removed)
    }

    /// Makes room for a new entry that records only a failure. It holds no
    /// names, so it takes the place of the oldest entry with none, never a
    /// project's names. `false` when every entry has names.
    fn make_room_for_failure(&mut self, removed: &mut Removed) -> bool {
        if self.entries.len() < MAX_PROJECTS {
            return true;
        }
        let nameless = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.live.is_none())
            .min_by_key(|(_, entry)| entry.used)
            .map(|(root, _)| root.clone());
        nameless.is_some_and(|root| {
            self.remove_names(&root, removed);
            true
        })
    }

    /// The project used longest ago, when `root`'s entry would pass
    /// `MAX_PROJECTS`.
    fn over_cap(&self, root: &ProjectRoot) -> Option<ProjectRoot> {
        if self.entries.len() < MAX_PROJECTS || self.entries.contains_key(root) {
            return None;
        }
        self.entries
            .iter()
            .min_by_key(|(_, entry)| entry.used)
            .map(|(key, _)| key.clone())
    }

    fn drop_project(&mut self, root: &ProjectRoot, removed: &mut Removed) -> Option<Slot> {
        // Its next press misses, and that miss scans it again.
        self.last_attempt.remove(root);
        self.remove_names(root, removed)
    }

    /// Where `names` go and what builds them. The plan has no `base` when
    /// the table holds them already.
    fn plan(&mut self, root: &ProjectRoot, names: &ProjectNames) -> Result<Plan, Error> {
        // Names added under rules the table wasn't rebuilt with would mix
        // two revisions.
        if self.table_revision != self.personal_revision {
            return Err(Error::Rebuilding);
        }
        let live = self.entries.get(root).and_then(|entry| entry.live.as_ref());
        if let Some(live) = live.filter(|live| live.names.gives_same_names(names)) {
            return Ok(Plan {
                slot: live.slot,
                base: None,
                clear: Vec::new(),
                victim: None,
                room: 0,
            });
        }
        let (slot, clear, victim) = match live {
            Some(live) => (live.slot, Vec::new(), None),
            None => self.free_slot(root)?,
        };
        let protected: Vec<ProjectRoot> = std::iter::once(root.clone())
            .chain(victim.clone())
            .collect();
        Ok(Plan {
            slot,
            base: Some(self.table.clone()),
            clear,
            room: self.room(&protected),
            victim,
        })
    }

    /// What a rebuild may allocate: what `LIVE_BYTES` leaves once it adds
    /// `adding` and frees `releasing`. It replaces the table, which goes
    /// unless a press holds it. Projects it leaves out go, so it takes no
    /// room from them.
    fn rebuild_room(&mut self, adding: usize, releasing: usize) -> usize {
        let used = self.used();
        let (gained, freed) = self.table_change(None);
        LIVE_BYTES.saturating_sub((used + adding + gained).saturating_sub(releasing + freed))
    }

    /// The live slots, the project used most recently first, the order a
    /// rebuild keeps them in.
    fn by_recent_use(&self) -> Vec<Slot> {
        let mut lives: Vec<(Instant, Slot)> = self
            .entries
            .values()
            .filter_map(|entry| Some((entry.used, entry.live.as_ref()?.slot)))
            .collect();
        lives.sort_by_key(|(used, _)| std::cmp::Reverse(*used));
        lives.into_iter().map(|(_, slot)| slot).collect()
    }

    /// Puts in `table`, rebuilt under the current personal rules, and
    /// evicts the projects whose slots it `left_out`.
    fn publish_rebuilt(&mut self, table: NameTable, left_out: &[Slot], removed: &mut Removed) {
        for slot in left_out {
            let owner = self.entries.iter().find_map(|(root, entry)| {
                let live = entry.live.as_ref()?;
                (live.slot == *slot).then(|| root.clone())
            });
            if let Some(root) = owner {
                self.evict(&root, removed);
            }
        }
        let table = self.rebased(table, None);
        self.install(table, removed);
        self.table_revision = self.personal_revision;
        self.rebuild_failed = None;
    }

    /// A slot for a project the table doesn't hold: a free one, else a
    /// retired one its build clears first. With every slot owned, it is the
    /// slot of the project used longest ago, which goes once the build
    /// publishes.
    fn free_slot(
        &self,
        root: &ProjectRoot,
    ) -> Result<(Slot, Vec<Slot>, Option<ProjectRoot>), Error> {
        let find = |wanted: &SlotUse| Slot::all().find(|slot| self.slots[slot.index()] == *wanted);
        if let Some(slot) = find(&SlotUse::Free) {
            return Ok((slot, Vec::new(), None));
        }
        if let Some(slot) = find(&SlotUse::Retired) {
            return Ok((slot, vec![slot], None));
        }
        let victim = self.over_cap(root).ok_or(Error::TooLarge)?;
        let slot = self
            .entries
            .get(&victim)
            .and_then(|entry| entry.live.as_ref())
            .map(|live| live.slot)
            .ok_or(Error::TooLarge)?;
        Ok((slot, vec![slot], Some(victim)))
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

impl Runtime {
    pub fn new(
        persistent: bool,
        sources: PersonalSources,
        settings: Arc<SettingsStore>,
        home: PathBuf,
    ) -> (Arc<Self>, Worker<LocalCollector<LocalExtractor>>) {
        Self::new_with(
            persistent,
            sources,
            settings,
            ProjectResolver::new(home.clone()),
            LocalCollector::new(LocalExtractor, home),
        )
    }

    pub fn new_with<C: Collector>(
        persistent: bool,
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
                dictionary: DictionaryState::Unconfirmed,
                personal: Arc::clone(&empty),
                personal_revision: 0,
                table: NameTable::new(personal.clone()),
                table_revision: 0,
                rebuild_failed: None,
                clear_failed: None,
                slots: std::array::from_fn(|_| SlotUse::Free),
                views: HashMap::new(),
                favored_views: HashMap::new(),
                memory: Memory::new(personal.estimated_bytes()),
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
            sources,
            personal,
            stamp: None,
            next_poll: Instant::now(),
            retry: None,
        };
        (runtime, worker)
    }

    fn registry(&self) -> MutexGuard<'_, Registry> {
        self.registry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Finds each press's project on its own thread until the returned
    /// handle drops. A press that asks before the thread runs gets no
    /// project.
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
        match self.read(project) {
            (Served::Names(names), _) => names,
            (Served::Miss | Served::Lagging, personal) => personal,
        }
    }

    /// The project's names `press` may use now, which it keeps while the
    /// table lags new personal rules. Personal words while none of the
    /// project's parts is ready.
    pub(crate) fn serve(
        &self,
        project: &Project,
        press: &mut PressState,
    ) -> Arc<VocabularyMatcher> {
        let (served, personal) = self.read(Some(project));
        match served {
            Served::Names(names) => press.names = Some(names),
            Served::Miss => press.names = None,
            Served::Lagging => {}
        }
        press.names.clone().unwrap_or(personal)
    }

    /// Where `project`'s names stand for `press`. Unlike a read of its
    /// names, this queues no scan.
    pub(crate) fn readiness(&self, project: &Project, press: &PressState) -> Readiness {
        let registry = self.registry();
        // A press holding no names gets personal words while the table lags
        // the personal rules, as `serve` decides.
        if registry.table_revision != registry.personal_revision && press.names.is_none() {
            return Readiness::Loading;
        }
        registry.readiness(project)
    }

    fn read(&self, project: Option<&Project>) -> (Served, Arc<VocabularyMatcher>) {
        let (served, personal) = {
            let mut registry = self.registry();
            let served = project.map_or(Served::Miss, |project| registry.serve(project));
            (served, Arc::clone(&registry.personal))
        };
        if let Some(project) = project {
            self.queue_due(project);
        }
        (served, personal)
    }

    /// Queues the project's scan, and each member's, where one is due.
    pub(crate) fn queue_due(&self, project: &Project) {
        let queued = self.enqueue_project(
            &mut self.registry(),
            project,
            None,
            Refresh::IfDue,
            Refresh::IfDue,
        );
        if let Err(error) = queued {
            tracing::debug!(error = %error_chain(&error), "vocabulary recording refresh not queued");
        }
        if let Err(error) = self.wake() {
            tracing::debug!(error = %error_chain(&error), "vocabulary worker not woken");
        }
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

    /// Skip the ancestor search when resolving a project root.
    pub fn resolve_root(
        &self,
        folder: &Directory,
        deadline: Deadline,
        cancel: &CancelToken,
    ) -> Result<Option<Project>, Error> {
        self.resolver
            .resolve_root(folder.as_path(), deadline, cancel)
            .map_err(Error::Resolve)
    }

    pub fn project_status(&self, project: &Project) -> Status {
        self.registry().status(project)
    }

    /// `folder`'s project, found within `LOOKUP_BUDGET`. A failed lookup
    /// gives no project, since that costs only the project's names.
    pub fn project_in(&self, folder: &Directory, cancel: &CancelToken) -> Option<Project> {
        self.resolve(folder, Deadline::after(LOOKUP_BUDGET), cancel)
            .unwrap_or_else(|error| {
                tracing::warn!(
                    error = %error_chain(&error),
                    "vocabulary project lookup failed; its names are left out"
                );
                None
            })
    }

    pub fn folder_vocabulary(
        &self,
        folder: Option<&Directory>,
        cancel: &CancelToken,
    ) -> (Arc<VocabularyMatcher>, FavoredWords) {
        let project = folder.and_then(|folder| self.project_in(folder, cancel));
        (
            self.names(project.as_ref()),
            self.favored_for(project.as_ref()),
        )
    }

    pub fn favored_for(&self, project: Option<&Project>) -> FavoredWords {
        self.registry().favored_for(project)
    }

    /// Personal words only, with no project.
    pub fn personal(&self) -> Arc<VocabularyMatcher> {
        Arc::clone(&self.registry().personal)
    }

    /// Adds `word` to the dictionary. A word it adds queues the personal
    /// rules' rebuild.
    pub fn add_word(&self, word: &str) -> Result<AddWordOutcome, Error> {
        let added = self.dictionary.add(word)?;
        if added == AddWordOutcome::Added {
            self.rebuild_personal();
        }
        Ok(added)
    }

    /// Removes `word` from the dictionary. A word it removes queues the
    /// personal rules' rebuild.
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
        drop(registry);
        if let Err(error) = queued.and_then(|()| self.wake()) {
            tracing::debug!(error = %error_chain(&error), "vocabulary preparation not queued");
        }
    }

    /// Queues the personal rules' rebuild, for a change to their sources.
    pub fn rebuild_personal(&self) {
        let mut registry = self.registry();
        registry.set_dictionary(DictionaryState::Changed);
        let queued = self.enqueue(&mut registry, None, None, Refresh::Now, None);
        drop(registry);
        if let Err(error) = queued.and_then(|()| self.wake()) {
            tracing::debug!(error = %error_chain(&error), "personal vocabulary rebuild not queued");
        }
    }

    /// Queues the project's scan as `kind` says, and each member's as
    /// `members` says. A project that can't queue queues no member. A
    /// member that can't queue doesn't stop the rest.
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
                tracing::debug!(error = %error_chain(&error), "vocabulary member scan not queued");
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
        }
        self.wake()?;
        await_reply(response, cancel)
    }

    /// Removes the project's names and a group's members'. Other projects
    /// keep theirs. The removed parts' scans, queued or running, end and
    /// publish nothing.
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
        self.wake()?;
        Ok(Status::Folder {
            project_root: Some(project.root().as_path().to_path_buf()),
            list: None,
            activity: Activity::Idle,
        })
    }

    /// Publishes a part's names, and `built`, the table that adds them, when
    /// the table didn't hold them already. It returns the slots it evicted,
    /// for the worker to clear once the lock is let go.
    fn publish(
        &self,
        root: &ProjectRoot,
        names: ProjectNames,
        built: Option<NameTable>,
        plan: Plan,
        cancel: &AtomicBool,
    ) -> Result<Published, Error> {
        let mut removed = Removed::default();
        let mut registry = self.registry_for(cancel, root)?;
        // Only the worker changes the table's names, so the build's base is
        // still current, but forget may have retired slots since.
        if let Some(base) = &plan.base
            && !base.watch().watches(&registry.table)
        {
            return Err(Error::Busy);
        }
        let lists_freed = registry
            .entries
            .get(root)
            .and_then(|entry| entry.live.as_ref())
            .filter(|live| !Arc::ptr_eq(live.names.lists(), names.lists()))
            .map_or(0, |live| Memory::freed_lists(live.names.lists()));
        let (gained, freed) = match &built {
            Some(table) => registry.table_change(Some(table)),
            None => (0, 0),
        };
        let bytes = registry.memory.added_by_lists(names.lists()) + gained;
        let releasing = lists_freed + freed;
        let protected: Vec<ProjectRoot> = std::iter::once(root.clone())
            .chain(plan.victim.clone())
            .collect();
        let (mut evicted, made_room) = registry.make_room_for(bytes, releasing, &protected)?;
        // The build already cleared the victim's names from its slot.
        let victim_evicted = plan
            .victim
            .as_ref()
            .and_then(|victim| registry.drop_project(victim, &mut removed))
            .is_some();
        evicted.extend(registry.make_room(root, &mut removed));
        let mut built = built.map(|table| registry.rebased(table, Some(plan.slot)));
        if let Some(table) = built.take() {
            registry.install(table, &mut removed);
        }
        registry.memory.track_lists(names.lists());
        registry.slots[plan.slot.index()] = SlotUse::Owned;
        // Only a press uses a project, so a rescan keeps its last use.
        let used = registry
            .entries
            .get(root)
            .map_or_else(Instant::now, |entry| entry.used);
        registry.favored_views.clear();
        let replaced = registry.entries.insert(
            root.clone(),
            Entry {
                live: Some(Live {
                    names,
                    slot: plan.slot,
                }),
                failure: None,
                used,
            },
        );
        let table_bytes = registry.table.estimated_bytes();
        let projects = registry
            .entries
            .values()
            .filter(|entry| entry.live.is_some())
            .count();
        let evictions = evicted.len() + usize::from(victim_evicted);
        drop(registry);
        drop(plan);
        drop(replaced);
        drop(removed);
        drop(made_room);
        // Sample after releasing outgoing tables and lists so live_bytes
        // excludes allocations that only lived until publish returned.
        let live_bytes = self.registry().used();
        Ok(Published {
            evicted,
            stats: PublishStats {
                table_bytes,
                live_bytes,
                projects,
                evictions,
            },
        })
    }

    /// The registry, while `cancel` is still `root`'s queued scan and the
    /// worker runs.
    fn registry_for(
        &self,
        cancel: &AtomicBool,
        root: &ProjectRoot,
    ) -> Result<MutexGuard<'_, Registry>, Error> {
        let registry = self.registry();
        self.halted(cancel)?;
        if !registry
            .pending
            .get(&Some(root.clone()))
            .is_some_and(|queued| std::ptr::eq(queued.cancel.as_ref(), cancel))
        {
            return Err(Error::Unavailable(None));
        }
        Ok(registry)
    }

    /// Drops a project whose root is gone or moved, with its names.
    fn drop_gone(&self, root: &ProjectRoot) {
        let mut removed = Removed::default();
        self.registry().remove_names(root, &mut removed);
        drop(removed);
        tracing::debug!("vocabulary project is gone; its names are dropped");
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
            && root
                .as_ref()
                .and_then(|root| registry.last_attempt.get(root))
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
        for queued in registry.pending.values() {
            queued.cancel.store(true, Ordering::Release);
        }
        drop(registry);
        if let Err(error) = self.wake() {
            tracing::debug!(error = %error_chain(&error), "vocabulary worker already stopped");
        }
    }
}

/// The scan queued first that the worker hasn't taken and that isn't one
/// of `kept`'s parts, which a full queue drops to make room.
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
    if let Some(root) = key {
        registry.last_attempt.remove(root);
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

fn fits(used: usize, bytes: usize) -> bool {
    LIVE_BYTES
        .checked_sub(bytes)
        .is_some_and(|room| used <= room)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::worker::{Retry, within_budget};
    use super::*;
    use crate::extract::LocalExtractor;
    use crate::names::Lists;
    use crate::project::Identity;
    use crate::{
        Candidate, Completeness, Coverage, Discovery, PressVocabulary, Source, SourceKind,
        discover::LocalCollector,
    };
    use aria_kit::transcription::Writing;
    use aria_platform::sqlite::{AtRest, AtRestError};
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;

    fn key() -> impl Fn() -> Result<Arc<AtRest>, AtRestError> + Send + 'static {
        || Ok(Arc::new(AtRest::for_tests()))
    }

    fn personal(directory: &Path) -> PersonalSources {
        PersonalSources::new(
            Arc::new(Dictionary::new(directory.join("dictionary.txt"))),
            key(),
            Vec::new(),
            |_, _| Ok(Vec::new()),
        )
    }

    /// Captures only this thread's logs.
    struct CapturedLogs {
        bytes: Arc<Mutex<Vec<u8>>>,
        _subscriber: tracing::subscriber::DefaultGuard,
        // With one dispatcher, the first thread at a callsite caches its
        // interest for every thread. A second dispatcher makes tracing ask
        // each thread.
        _second: tracing::Dispatch,
    }

    impl CapturedLogs {
        fn start() -> Self {
            Self::start_at(tracing::Level::TRACE)
        }

        fn start_at(level: tracing::Level) -> Self {
            let bytes = Arc::new(Mutex::new(Vec::new()));
            let sink = Sink(Arc::clone(&bytes));
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || sink.clone())
                .with_max_level(level)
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

    fn press(runtime: &Runtime, folder: Option<&Directory>) -> Arc<VocabularyMatcher> {
        let project = folder.map(|folder| found(runtime, folder));
        runtime.names(project.as_ref())
    }

    fn settings_with(home: &Path, vocabulary: &str) -> Arc<SettingsStore> {
        let path = home.join("settings.toml");
        std::fs::write(&path, format!("[dictation.vocabulary]\n{vocabulary}\n")).unwrap();
        let cache = aria_settings::SettingsCache::open(path, home.to_path_buf()).unwrap();
        Arc::new(SettingsStore::new(Arc::new(cache)))
    }

    fn settings(home: &Path) -> Arc<SettingsStore> {
        settings_with(home, "enabled = true")
    }

    fn runtime_with<C: Collector>(base: &Path, collector: C) -> (Arc<Runtime>, Worker<C>) {
        Runtime::new_with(
            true,
            personal(base),
            settings(base),
            resolver(base),
            collector,
        )
    }

    fn runtime_with_personal(
        base: &Path,
        sources: PersonalSources,
    ) -> (Arc<Runtime>, Worker<LocalCollector<LocalExtractor>>) {
        Runtime::new_with(
            true,
            sources,
            settings(base),
            resolver(base),
            LocalCollector::new(LocalExtractor, home(base)),
        )
    }

    pub(crate) fn local_runtime(
        root: &Path,
    ) -> (Arc<Runtime>, Worker<LocalCollector<LocalExtractor>>) {
        runtime_with(root, LocalCollector::new(LocalExtractor, home(root)))
    }

    fn queued(runtime: &Runtime, project: &Project) -> Arc<AtomicBool> {
        runtime.prepare(project);
        let Command { cancel, .. } = runtime.take_queued().unwrap();
        cancel
    }

    fn request(runtime: &Runtime, folder: &Directory) -> mpsc::Receiver<Result<Status, Error>> {
        let (reply, response) = mpsc::channel();
        let requester = Requester {
            project: found(runtime, folder),
            reply,
        };
        let root = root_of(runtime, folder);
        runtime
            .enqueue(
                &mut runtime.registry(),
                Some(root),
                Some(requester),
                Refresh::Now,
                None,
            )
            .unwrap();
        response
    }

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

    fn projects(base: &Path, prefix: &str, count: usize) -> Vec<Directory> {
        (0..count)
            .map(|index| project(base, &format!("{prefix}-{index:02}")))
            .collect()
    }

    pub(crate) fn edit_dictionary(root: &Path, worker: &mut Worker<impl Collector>, words: &str) {
        std::fs::write(root.join("dictionary.txt"), words).unwrap();
        worker.refresh_personal().unwrap();
    }

    pub(crate) fn was_woken(worker: &Worker<impl Collector>) -> bool {
        worker.wake.try_recv().is_ok()
    }

    /// A rescan that finds the same names builds no table, and counts its
    /// memory once.
    #[test]
    fn a_rescan_with_the_same_names_keeps_the_table() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, mut worker) = local_runtime(temporary.path());
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let (before, bytes) = {
            let mut registry = runtime.registry();
            (registry.table.watch(), registry.used())
        };

        refresh_once(&runtime, &mut worker, &selected).unwrap();

        let mut registry = runtime.registry();
        assert!(before.watches(&registry.table));
        assert_eq!(registry.used(), bytes);
    }

    struct StaticCollector {
        root: PathBuf,
        fails: bool,
    }

    impl StaticCollector {
        fn serving(selected: &Directory) -> Self {
            Self {
                root: selected.as_path().canonicalize().unwrap(),
                fails: false,
            }
        }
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
                content_terms: Vec::new(),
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

    fn static_runtime(
        base: &Path,
        selected: &Directory,
    ) -> (Arc<Runtime>, Worker<StaticCollector>) {
        runtime_with(base, StaticCollector::serving(selected))
    }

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
            inner: StaticCollector::serving(&selected),
            panicked: false,
        };
        let (runtime, worker) = runtime_with(temporary.path(), collector);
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
        let (runtime, worker) = runtime_with(
            temporary.path(),
            ClassReportingCollector {
                inner: StaticCollector::serving(&selected),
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
        rescan(
            runtime,
            worker,
            &found(runtime, selected),
            Deadline::never(),
        )
        .map(|()| runtime.registry().status(&found(runtime, selected)))
    }

    fn rescan<C: Collector>(
        runtime: &Runtime,
        worker: &mut Worker<C>,
        held: &Project,
        scan: Deadline,
    ) -> Result<(), Error> {
        let cancel = queued(runtime, held);
        let result = worker.refresh_project(held.root(), scan, &cancel, &CancelToken::never());
        worker.finished(Some(held.root()), &cancel, &result);
        result
    }

    /// A scan past its deadline keeps the names it found, marked partial,
    /// and publishes them in place of the last list.
    #[test]
    fn a_scan_past_its_deadline_goes_live() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, mut worker) = static_runtime(temporary.path(), &selected);
        refresh_once(&runtime, &mut worker, &selected).unwrap();

        let held = found(&runtime, &selected);
        rescan(
            &runtime,
            &mut worker,
            &held,
            Deadline::after(Duration::ZERO),
        )
        .unwrap();
        let status = runtime.registry().status(&held);

        assert!(is_ready(&status));
        assert_eq!(list(&status).completeness, Completeness::OutOfTime);
        assert_eq!(
            press(&runtime, Some(&selected))
                .correct("Use ARIA dash kit.")
                .as_deref(),
            Some("Use aria-kit.")
        );
    }

    #[test]
    fn a_root_resolves_without_the_repo_around_it() {
        let temporary = tempfile::tempdir().unwrap();
        let outer = temporary.path().join("outer");
        std::fs::create_dir_all(outer.join(".git")).unwrap();
        let corpus = project(&outer, "corpus");
        let (runtime, _worker) = local_runtime(temporary.path());

        let root = runtime
            .resolve_root(&corpus, Deadline::never(), &CancelToken::never())
            .unwrap()
            .expect("a project");

        assert_eq!(
            root.root().as_path(),
            corpus.as_path().canonicalize().unwrap()
        );
        assert_eq!(
            found(&runtime, &corpus).root().as_path(),
            outer.canonicalize().unwrap()
        );
    }

    #[test]
    fn a_one_off_runtime_never_scans() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, mut worker) = Runtime::new_with(
            false,
            personal(temporary.path()),
            settings(temporary.path()),
            resolver(temporary.path()),
            LocalCollector::new(LocalExtractor, home(temporary.path())),
        );

        let status = refresh_once(&runtime, &mut worker, &selected).unwrap();

        assert_eq!(status, unlisted(&selected, Activity::Idle));
        assert_eq!(
            press(&runtime, Some(&selected)).correct("notes dot txt"),
            None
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
        let (runtime, mut worker) = runtime_with(temporary.path(), collector);
        assert!(refresh_once(&runtime, &mut worker, &selected).is_err());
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
            personal(root.path()),
            settings_with(
                root.path(),
                &format!("enabled = true\ndir = {:?}", configured.as_path()),
            ),
            resolver(root.path()),
            LocalCollector::new(LocalExtractor, home(root.path())),
        );
        refresh_once(&runtime, &mut worker, &configured).unwrap();

        let status = runtime.status(None, &CancelToken::never()).unwrap();

        assert!(is_ready(&status));
        assert_eq!(
            status,
            runtime.registry().status(&found(&runtime, &configured))
        );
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
            (project::Error::Network, RpcErrorCode::Unsupported),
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

    /// A project `MAX_PROJECTS` dropped is scanned again on its next press,
    /// even within `REFRESH_INTERVAL` of its last scan.
    #[test]
    fn a_press_rescans_a_project_the_cap_dropped() {
        let temporary = tempfile::tempdir().unwrap();
        let others = projects(temporary.path(), "other", MAX_PROJECTS);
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
    fn a_hundred_cold_presses_keep_the_queue_and_attempts_bounded() {
        let root = tempfile::tempdir().unwrap();
        let (runtime, _worker) = local_runtime(root.path());
        for index in 0..100 {
            let selected = project(root.path(), &format!("cold-{index}"));
            let snapshot = press(&runtime, Some(&selected));
            assert_eq!(snapshot.term_count(), 0);
        }
        let registry = runtime.registry.lock().unwrap();
        assert_eq!(registry.pending.len(), MAX_QUEUED_SCANS);
        assert!(registry.last_attempt.len() <= MAX_PROJECTS);
    }

    /// An edit that found no room applies once room frees, with no save to
    /// bring it back.
    #[test]
    fn a_dictionary_edit_without_room_applies_once_room_frees() {
        let temporary = tempfile::tempdir().unwrap();
        let dictionary = temporary.path().join("dictionary.txt");
        std::fs::write(&dictionary, "db2\n").unwrap();
        let (runtime, mut worker) = local_runtime(temporary.path());
        worker.initialize_personal().unwrap();
        let before = worker.personal.clone();
        let filler = leave_room(&runtime, 0);
        std::fs::write(&dictionary, "db2\nvex16\n").unwrap();
        let refreshed = worker.refresh_personal();
        assert!(matches!(refreshed, Err(Error::TooLarge)), "{refreshed:?}");

        drop(filler);
        let retry = worker.retry.expect("a retry for the edit");
        worker.retry = Some(Retry {
            at: Instant::now(),
            ..retry
        });
        worker.check_sources();

        assert!(runtime.take_queued().is_some());
        worker.refresh_personal().unwrap();
        assert!(worker.personal != before);
    }

    #[test]
    fn a_retry_uses_the_saved_project_for_both_spelling_and_recognition() {
        let root = tempfile::tempdir().unwrap();
        let selected = project(root.path(), "project");
        std::fs::write(selected.as_path().join("Cargo.toml"), "").unwrap();
        let (runtime, mut worker) = local_runtime(root.path());
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let cancel = CancelToken::never();
        let (names, favored) = runtime.folder_vocabulary(Some(&selected), &cancel);
        assert_eq!(
            names.correct("cargo dot toml").as_deref(),
            Some("Cargo.toml")
        );
        assert!(
            favored
                .project_iter()
                .any(|phrase| phrase == "cargo dot toml")
        );

        let (names, favored) = runtime.folder_vocabulary(None, &cancel);
        assert_eq!(names.correct("cargo dot toml"), None);
        assert_eq!(favored.project_iter().next(), None);
    }

    #[test]
    fn a_rejected_dictionary_keeps_spellings_but_stops_favoring_words_on_every_press() {
        use std::fmt::Write;

        let root = tempfile::tempdir().unwrap();
        let dictionary = root.path().join("dictionary.txt");
        let selected = project(root.path(), "aria-kit");
        let (runtime, mut worker) = local_runtime(root.path());
        edit_dictionary(root.path(), &mut worker, "vex16\n");
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let mut named =
            PressVocabulary::for_project(Arc::clone(&runtime), found(&runtime, &selected));
        let personal = PressVocabulary::off(Arc::clone(&runtime));
        assert!(named.names().term_count() > 0);
        assert!(named.favored().iter().eq(["vex16"]));

        let mut oversized = String::new();
        for index in 0..100_000 {
            writeln!(oversized, "term{index:05}").unwrap();
        }
        for replacement in ["not\ta word", &oversized] {
            std::fs::write(&dictionary, replacement).unwrap();
            assert!(worker.refresh_personal().is_err());
            assert_eq!(personal.favored().iter().next(), None);
            assert_eq!(named.favored().iter().next(), None);
            assert_eq!(runtime.favored_for(None).iter().next(), None);
            assert_eq!(
                named.names().correct("vex sixteen").as_deref(),
                Some("vex16")
            );

            edit_dictionary(root.path(), &mut worker, "vex16\n");
            assert!(personal.favored().iter().eq(["vex16"]));
            assert!(named.favored().iter().eq(["vex16"]));
        }

        let mut large = String::new();
        for index in 0..10_000 {
            writeln!(large, "db{index}").unwrap();
        }
        edit_dictionary(root.path(), &mut worker, &large);
        assert_eq!(named.favored().iter().next(), Some("db0"));
        assert!(!named.favored().iter().any(|word| word == "vex16"));
    }

    #[test]
    fn a_cancelled_reload_favors_neither_dictionary() {
        let root = tempfile::tempdir().unwrap();
        let (runtime, mut worker) = local_runtime(root.path());
        edit_dictionary(root.path(), &mut worker, "db2\n");
        std::fs::write(root.path().join("dictionary.txt"), "vex16\n").unwrap();
        runtime.stop();

        assert!(matches!(worker.refresh_personal(), Err(Error::Cancelled)));
        let mut press = PressVocabulary::off(runtime);
        assert_eq!(press.favored().iter().next(), None);
        assert_eq!(press.names().correct("d b two").as_deref(), Some("db2"));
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
                key(),
                Vec::new(),
                move |_, _| {
                    if fails.load(Ordering::Acquire) {
                        return Err("memory is locked".into());
                    }
                    Ok(vec![("deebee".to_owned(), "db2".to_owned())])
                },
            )
        };
        let (runtime, mut worker) = runtime_with_personal(temporary.path(), sources);
        worker.initialize_personal().unwrap();
        let without = worker.personal.clone();

        fails.store(false, Ordering::Release);
        let retry = worker.retry.expect("a retry for the pairs left out");
        worker.retry = Some(Retry {
            at: Instant::now(),
            ..retry
        });
        worker.check_sources();
        assert!(runtime.take_queued().is_some());
        worker.refresh_personal().unwrap();

        assert!(worker.personal != without);
        assert!(worker.retry.is_none());
    }

    #[test]
    fn sources_without_memory_count_their_pairs_as_read() {
        let temporary = tempfile::tempdir().unwrap();
        let dictionary = temporary.path().join("dictionary.txt");
        std::fs::write(&dictionary, "db2\n").unwrap();
        let sources = PersonalSources::without_memory(Arc::new(Dictionary::new(dictionary)));
        let logs = CapturedLogs::start();
        let (runtime, mut worker) = runtime_with_personal(temporary.path(), sources);

        worker.initialize_personal().unwrap();

        assert!(worker.retry.is_none());
        assert!(!logs.text().contains("left out"), "{}", logs.text());
        assert_eq!(
            press(&runtime, None).correct("d b two").as_deref(),
            Some("db2")
        );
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
        let names = PressVocabulary::off(Arc::clone(&runtime));
        assert!(names.favored().iter().eq(["db2"]));
        assert_eq!(
            runtime.remove_word("db2").unwrap(),
            RemoveWordOutcome::Removed
        );
        assert_eq!(names.favored().iter().next(), None);
        assert_eq!(
            runtime.remove_word("db2").unwrap(),
            RemoveWordOutcome::NotListed
        );
        assert!(runtime.list_words().unwrap().is_empty());
        worker.refresh_personal().unwrap();
        assert_eq!(names.favored().iter().next(), None);
        assert_eq!(press(&runtime, None).correct("d b two"), None);
    }

    #[test]
    fn a_removed_word_stops_correcting_when_memorys_pairs_fail_to_read() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("dictionary.txt"), "db2\n").unwrap();
        let failing = Arc::new(AtomicBool::new(false));
        let sources = PersonalSources::new(
            Arc::new(Dictionary::new(root.path().join("dictionary.txt"))),
            key(),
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
        let (runtime, mut worker) = runtime_with_personal(root.path(), sources);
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

    /// `reads` counts each read of the pairs.
    fn personal_with_memory(
        directory: &Path,
        database: &Path,
        reads: &Arc<AtomicUsize>,
    ) -> PersonalSources {
        let reads = Arc::clone(reads);
        let pairs = database.to_owned();
        PersonalSources::new(
            Arc::new(Dictionary::new(directory.join("dictionary.txt"))),
            key(),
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
    /// stamp. In rollback mode a commit writes in place, and in WAL mode it
    /// writes the write-ahead log. After a checkpoint resets that log, the
    /// next commit writes it again from its start at the same length.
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
    /// with no change queues nothing, and reads no source.
    #[test]
    fn the_personal_rules_rebuild_once_per_source_change() {
        let temporary = tempfile::tempdir().unwrap();
        let dictionary = temporary.path().join("dictionary.txt");
        std::fs::write(&dictionary, "db2\n").unwrap();
        let database = memory_with_pair(temporary.path());
        let reads = Arc::new(AtomicUsize::new(0));
        let (runtime, mut worker) = runtime_with_personal(
            temporary.path(),
            personal_with_memory(temporary.path(), &database, &reads),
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
        let (runtime, mut worker) = runtime_with_personal(
            temporary.path(),
            personal_with_memory(temporary.path(), &database, &reads),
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
                if revision > 0 && registry.table_revision == revision {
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
        let _response = request(&runtime, &first);
        worker.rebuild_stale_table();
        worker.rebuild_stale_table();
        assert_eq!(
            runtime.registry().status(&found(&runtime, &second)),
            second_ready
        );
        assert_eq!(used(&second), second_used);
        assert!(
            runtime
                .registry()
                .pending
                .contains_key(&Some(root_of(&runtime, &first)))
        );
    }

    /// Every matcher shares the rules it was built under, so `LIVE_BYTES`
    /// counts them once, however many lists hold them.
    #[test]
    fn lists_built_under_one_set_of_rules_count_it_once() {
        let root = tempfile::tempdir().unwrap();
        let folders = ["Aria-Kit", "Other-Kit"].map(|name| project(root.path(), name));
        let (runtime, mut worker) = local_runtime(root.path());
        let words: String = (0..2000).map(|n| format!("vex{n}\n")).collect();
        edit_dictionary(root.path(), &mut worker, &words);
        for folder in &folders {
            refresh_once(&runtime, &mut worker, folder).unwrap();
        }

        let mut registry = runtime.registry();
        let rules = registry.memory.rules;
        assert!(
            registry.used() < 2 * rules,
            "{} of {rules}",
            registry.used()
        );
    }

    fn make_room(runtime: &Runtime, bytes: usize, protected: &[ProjectRoot]) -> Result<(), Error> {
        let mut registry = runtime.registry();
        registry.make_room_for(bytes, 0, protected)?;
        drop(registry);
        Ok(())
    }

    fn names_of(terms: &[&str]) -> ProjectNames {
        let sources: Vec<Source> = terms
            .iter()
            .map(|term| Source {
                relative_path: (*term).into(),
                kind: SourceKind::DirectoryName,
                candidates: vec![Candidate {
                    canonical: (*term).into(),
                    span: 0..term.len(),
                }],
            })
            .collect();
        let folders = HashMap::new();
        let discovered = super::super::names::Discovered {
            sources: &sources,
            folders: &folders,
            content_terms: &[],
            completeness: Completeness::Whole,
        };
        ProjectNames::select::<std::convert::Infallible>(
            &std::fs::File::open("/").unwrap(),
            Path::new("/"),
            &aria_platform::volume::Mounts::load().unwrap(),
            &discovered,
            &CancelToken::never(),
        )
        .unwrap()
    }

    /// Plans, builds and publishes `names`, without clearing the plan's
    /// `clear` slots as the worker does.
    fn publish_names(
        runtime: &Runtime,
        root: &ProjectRoot,
        names: ProjectNames,
        cancel: &AtomicBool,
    ) -> Result<(), Error> {
        let (plan, built) = built(runtime, root, &names)?;
        runtime.publish(root, names, built, plan, cancel).map(drop)
    }

    fn built(
        runtime: &Runtime,
        root: &ProjectRoot,
        names: &ProjectNames,
    ) -> Result<(Plan, Option<NameTable>), Error> {
        let plan = runtime.registry().plan(root, names)?;
        let built = plan
            .base
            .as_ref()
            .map(|base| names.added_to(base, plan.slot, plan.room, &CancelToken::never()))
            .transpose()?;
        Ok((plan, built))
    }

    /// A scan makes room for what its names add to the table, so
    /// another project's list stays while that fits beside it.
    #[test]
    fn a_scan_takes_no_list_while_its_names_fit() {
        let temporary = tempfile::tempdir().unwrap();
        let [first, second] =
            ["first-kit", "other-kit"].map(|name| project(temporary.path(), name));
        let (runtime, mut worker) = local_runtime(temporary.path());
        refresh_once(&runtime, &mut worker, &first).unwrap();
        let _filler = leave_room(&runtime, 1024 * 1024);

        let status = refresh_once(&runtime, &mut worker, &second).unwrap();

        assert!(is_ready(&status));
        assert!(is_ready(
            &runtime.registry().status(&found(&runtime, &first))
        ));
    }

    fn publish_project(runtime: &Runtime, base: &Path, name: &str, terms: &[&str]) -> Directory {
        let folder = project(base, name);
        let root = root_of(runtime, &folder);
        let cancel = queued(runtime, &found(runtime, &folder));
        publish_names(runtime, &root, names_of(terms), &cancel).unwrap();
        folder
    }

    /// An older table a press holds stays counted for what no newer table
    /// shares. That includes parts the next table shared until a later update
    /// replaced them.
    #[test]
    fn an_older_table_a_press_holds_stays_counted_for_what_it_holds_alone() {
        let temporary = tempfile::tempdir().unwrap();
        let (runtime, _worker) = local_runtime(temporary.path());
        let many: Vec<String> = ('a'..='z')
            .flat_map(|first| ('a'..='h').map(move |second| format!("beta-kit{first}{second}")))
            .collect();
        let terms: Vec<&str> = std::iter::once("aria-zero")
            .chain(many.iter().map(String::as_str))
            .collect();
        publish_project(&runtime, temporary.path(), "first", &terms);
        let held = runtime.registry().table.clone();

        publish_project(&runtime, temporary.path(), "second", &["aria-one"]);
        publish_project(&runtime, temporary.path(), "third", &["beta-one"]);

        let mut registry = runtime.registry();
        let alone = registry.table.older_bytes([&held.watch()]);
        let holding = registry.used();
        drop(held);
        assert!(holding - registry.used() >= alone);
    }

    /// A press keeps an older table's names, so a project it serves stays
    /// out of reach of eviction when an unrelated one publishes.
    #[test]
    fn a_project_a_press_holds_stays_after_another_publishes() {
        let temporary = tempfile::tempdir().unwrap();
        let (runtime, _worker) = local_runtime(temporary.path());
        let first = publish_project(&runtime, temporary.path(), "first", &["aria-one"]);
        let held = press(&runtime, Some(&first));

        publish_project(&runtime, temporary.path(), "second", &["beta-one"]);

        let first = root_of(&runtime, &first);
        let reclaimable = runtime.registry().reclaimable(&[]);
        assert!(reclaimable.iter().all(|(_, root, _)| *root != first));
        drop(held);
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

    /// A scan makes room for its list's terms as well as its table entries,
    /// so its publish never leaves the registry past `LIVE_BYTES`.
    #[test]
    fn a_scan_makes_room_for_its_terms_too() {
        let files = ["vex-tool.rs", "aria-stt.rs", "URLSession.swift"];
        let measured = tempfile::tempdir().unwrap();
        let [beside, twin] = ["first-kit", "twin-kit"].map(|name| project(measured.path(), name));
        for name in files {
            std::fs::write(twin.as_path().join(name), "").unwrap();
        }
        let (runtime, mut worker) = local_runtime(measured.path());
        refresh_once(&runtime, &mut worker, &beside).unwrap();
        refresh_once(&runtime, &mut worker, &twin).unwrap();
        let root = root_of(&runtime, &twin);
        let (matcher, terms) = {
            let registry = runtime.registry();
            let live = registry.entries[&root].live.as_ref().unwrap();
            (
                registry.table.exclusive_bytes()[live.slot.index()],
                live.names.lists().estimated_bytes(),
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
        let _filler = leave_room(&runtime, matcher + terms / 2);

        let status = refresh_once(&runtime, &mut worker, &second).unwrap();

        assert!(is_ready(&status));
        assert!(runtime.registry().used() <= LIVE_BYTES);
        assert_eq!(
            runtime.registry().status(&found(&runtime, &first)),
            unlisted(&first, Activity::Failed(Failure::Evicted))
        );
    }

    /// A publish only retires what it evicts. The worker clears those names
    /// afterwards, so no copy of the table is made under the lock.
    #[test]
    fn a_publish_leaves_clearing_what_it_evicted_to_the_worker() {
        let temporary = tempfile::tempdir().unwrap();
        let [first, second] = ["first-kit", "twin-kit"].map(|name| project(temporary.path(), name));
        let (runtime, mut worker) = local_runtime(temporary.path());
        refresh_once(&runtime, &mut worker, &first).unwrap();
        let evicted = slot_of(&runtime, &first);
        let _filler = leave_room(&runtime, 0);
        let root = root_of(&runtime, &second);
        let cancel = queued(&runtime, &found(&runtime, &second));
        let names = names_of(&["aria-stt"]);
        let (plan, built) = built(&runtime, &root, &names).unwrap();

        let retired = runtime
            .publish(&root, names, built, plan, &cancel)
            .unwrap()
            .evicted;

        assert_eq!(retired, [evicted]);
        assert!(runtime.registry().table.holds(evicted));
        worker.clear_evicted(&retired);
        assert!(!runtime.registry().table.holds(evicted));
    }

    /// A personal rebuild makes room for its larger rules, so it never
    /// leaves the registry past `LIVE_BYTES`.
    #[test]
    fn a_personal_rebuild_makes_room_for_its_rules() {
        let temporary = tempfile::tempdir().unwrap();
        let dictionary = temporary.path().join("dictionary.txt");
        std::fs::write(&dictionary, "db2\n").unwrap();
        let first = project(temporary.path(), "first-kit");
        let (runtime, mut worker) = local_runtime(temporary.path());
        worker.initialize_personal().unwrap();
        refresh_once(&runtime, &mut worker, &first).unwrap();
        let _filler = leave_room(&runtime, 0);
        std::fs::write(&dictionary, "db2\nvex16\nkubectl\n").unwrap();

        worker.refresh_personal().unwrap();

        assert!(runtime.registry().used() <= LIVE_BYTES);
        assert_eq!(
            runtime.registry().status(&found(&runtime, &first)),
            unlisted(&first, Activity::Failed(Failure::Evicted))
        );
    }

    /// A press with project lookup off reads no project's names, so it
    /// keeps none from being dropped for room.
    #[test]
    fn a_press_without_lookup_holds_no_project() {
        let temporary = tempfile::tempdir().unwrap();
        let [first, second] =
            ["first-kit", "second-kit"].map(|name| project(temporary.path(), name));
        for index in 0..60 {
            std::fs::write(first.as_path().join(format!("first-module{index}.rs")), "").unwrap();
        }
        let (runtime, mut worker) = local_runtime(temporary.path());
        refresh_once(&runtime, &mut worker, &first).unwrap();
        let _press = crate::press::PressVocabulary::off(Arc::clone(&runtime));
        let _filler = leave_room(&runtime, 0);

        let status = refresh_once(&runtime, &mut worker, &second);

        assert!(status.as_ref().is_ok_and(is_ready), "{status:?}");
    }

    /// Sets `scene` up twice: once to measure what `act` adds to `used()`,
    /// then with one byte less room than that. What `used()` is after the
    /// second `act`.
    fn used_when_one_byte_short<C: Collector, S>(
        base: &Path,
        scene: impl Fn(&Path) -> (Arc<Runtime>, Worker<C>, S),
        act: impl Fn(&Runtime, &mut Worker<C>),
    ) -> usize {
        let growth = {
            let (runtime, mut worker, _held) = scene(base);
            let before = runtime.registry().used();
            act(&runtime, &mut worker);
            runtime.registry().used().saturating_sub(before)
        };
        assert!(growth > 0, "the act adds nothing to measure");
        let (runtime, mut worker, _held) = scene(base);
        let _filler = leave_room(&runtime, growth - 1);
        act(&runtime, &mut worker);
        runtime.registry().used()
    }

    /// A press with personal words only still holds the old rules.
    #[test]
    fn a_personal_rebuild_counts_what_a_press_without_projects_holds() {
        let temporary = tempfile::tempdir().unwrap();
        let dictionary = temporary.path().join("dictionary.txt");

        let used = used_when_one_byte_short(
            temporary.path(),
            |base| {
                std::fs::write(&dictionary, "db2\n").unwrap();
                let (runtime, mut worker) = local_runtime(base);
                worker.initialize_personal().unwrap();
                let press = runtime.names(None);
                (runtime, worker, press)
            },
            |_, worker| {
                std::fs::write(&dictionary, "vex16\n").unwrap();
                let _ = worker.refresh_personal();
            },
        );

        assert!(used <= LIVE_BYTES, "{} over", used - LIVE_BYTES);
    }

    /// A press holding names from an older table holds what that table
    /// shares with the current one, so a rebuild can't count it as freed.
    #[test]
    fn a_personal_rebuild_counts_what_an_older_table_shares() {
        let temporary = tempfile::tempdir().unwrap();
        let dictionary = temporary.path().join("dictionary.txt");
        let first = project(temporary.path(), "first-kit");
        for index in 0..200 {
            std::fs::write(first.as_path().join(format!("first-module{index}.rs")), "").unwrap();
        }
        let fresh = first.as_path().join("fresh-tool.rs");

        let used = used_when_one_byte_short(
            temporary.path(),
            |base| {
                std::fs::write(&dictionary, "db2\n").unwrap();
                let _ = std::fs::remove_file(&fresh);
                let (runtime, mut worker) = local_runtime(base);
                worker.initialize_personal().unwrap();
                refresh_once(&runtime, &mut worker, &first).unwrap();
                let held = press(&runtime, Some(&first));
                std::fs::write(&fresh, "").unwrap();
                refresh_once(&runtime, &mut worker, &first).unwrap();
                (runtime, worker, held)
            },
            |_, worker| {
                std::fs::write(&dictionary, "vex16\n").unwrap();
                let _ = worker.refresh_personal();
            },
        );

        assert!(used <= LIVE_BYTES, "{} over", used - LIVE_BYTES);
    }

    /// Clearing a forgotten project's names takes only the room there is,
    /// since it drops no other project to make more.
    #[test]
    fn clearing_a_forgotten_project_stays_within_the_cap() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());

        let used = used_when_one_byte_short(
            temporary.path(),
            |base| {
                let (runtime, mut worker) = local_runtime(base);
                ready_fixture(
                    &runtime,
                    &mut worker,
                    &[&fixture.alpha, &fixture.beta, &fixture.group],
                );
                let held = press(&runtime, Some(&fixture.alpha));
                runtime
                    .forget(Some(fixture.beta.clone()), &CancelToken::never())
                    .unwrap();
                (runtime, worker, held)
            },
            |_, worker| {
                worker.clear_retired();
            },
        );

        assert!(used <= LIVE_BYTES, "{} over", used - LIVE_BYTES);
    }

    /// A forget leaves the table in place under a press that took it, so
    /// the clear counts both tables. The projects share every name, so only
    /// that count can stop the clear.
    #[test]
    fn clearing_shared_names_under_a_press_stays_within_the_cap() {
        let temporary = tempfile::tempdir().unwrap();
        let shared: Vec<String> = (0..400).map(|index| format!("shared-kit{index}")).collect();
        let shared: Vec<&str> = shared.iter().map(String::as_str).collect();

        let used = used_when_one_byte_short(
            temporary.path(),
            |base| {
                let (runtime, worker) = local_runtime(base);
                let first = publish_project(&runtime, base, "first", &shared);
                let second = publish_project(&runtime, base, "second", &shared);
                let held = press(&runtime, Some(&first));
                runtime.forget(Some(second), &CancelToken::never()).unwrap();
                (runtime, worker, held)
            },
            |_, worker| {
                worker.clear_retired();
            },
        );

        assert!(used <= LIVE_BYTES, "{} over", used - LIVE_BYTES);
    }

    /// The project the cap drops leaves the live slots of the table its
    /// publish installs.
    #[test]
    fn a_publish_past_the_cap_installs_a_table_without_the_dropped_slot() {
        let temporary = tempfile::tempdir().unwrap();
        let base = temporary.path();
        let (runtime, worker) = local_runtime(base);
        let scanned = |index: usize, result: Result<(), Error>| {
            let folder = project(base, &format!("project-{index}"));
            let root = root_of(&runtime, &folder);
            let cancel = queued(&runtime, &found(&runtime, &folder));
            if result.is_ok() {
                let names = names_of(&[&format!("name{index}-kit")]);
                publish_names(&runtime, &root, names, &cancel).unwrap();
            }
            assert!(worker.finished(Some(&root), &cancel, &result));
            folder
        };
        let oldest = scanned(0, Ok(()));
        for index in 1..MAX_PROJECTS - 1 {
            scanned(index, Ok(()));
        }
        // An entry without names leaves a slot free, so the build plans no
        // victim and the cap drops the oldest project at the publish.
        scanned(MAX_PROJECTS - 1, Err(Error::TooLarge));
        let dropped = slot_of(&runtime, &oldest);
        assert!(runtime.registry().table.live().contains(dropped));

        scanned(MAX_PROJECTS, Ok(()));

        let registry = runtime.registry();
        assert!(!registry.entries.contains_key(&root_of(&runtime, &oldest)));
        assert!(!registry.table.live().contains(dropped));
    }

    /// A rebuild under new rules without room for every project keeps the
    /// one a press used last and evicts the other.
    #[test]
    fn a_rebuild_without_room_keeps_the_project_used_last() {
        let temporary = tempfile::tempdir().unwrap();
        let dictionary = temporary.path().join("dictionary.txt");
        std::fs::write(&dictionary, "db2\n").unwrap();
        let [first, second] = ["first-kit", "second-kit"].map(|name| {
            let folder = project(temporary.path(), name);
            for index in 0..60 {
                let file = format!("{name}-module{index}.rs");
                std::fs::write(folder.as_path().join(file), "").unwrap();
            }
            folder
        });
        let (runtime, mut worker) = local_runtime(temporary.path());
        worker.initialize_personal().unwrap();
        refresh_once(&runtime, &mut worker, &first).unwrap();
        refresh_once(&runtime, &mut worker, &second).unwrap();
        drop(press(&runtime, Some(&second)));
        let _filler = leave_room(&runtime, 0);
        std::fs::write(&dictionary, "db2\nvex16\n").unwrap();

        worker.refresh_personal().unwrap();

        let registry = runtime.registry();
        assert_eq!(registry.table_revision, registry.personal_revision);
        assert_eq!(
            registry.status(&found(&runtime, &first)),
            unlisted(&first, Activity::Failed(Failure::Evicted))
        );
        assert!(is_ready(&registry.status(&found(&runtime, &second))));
    }

    /// A job that finished past its deadline keeps its result. Only one
    /// the deadline cut short is over its budget.
    #[test]
    fn a_job_past_its_deadline_keeps_a_finished_result() {
        let late = Deadline::after(Duration::ZERO);

        assert!(matches!(within_budget(Ok(()), late), Ok(())));
        assert!(matches!(
            within_budget::<()>(Err(Error::Cancelled), late),
            Err(Error::OutOfTime)
        ));
        assert!(matches!(
            within_budget::<()>(Err(Error::Cancelled), Deadline::never()),
            Err(Error::Cancelled)
        ));
        assert!(matches!(
            within_budget::<()>(Err(Error::Busy), late),
            Err(Error::Busy)
        ));
    }

    #[test]
    fn a_failed_refresh_keeps_the_last_snapshot() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, mut worker) = static_runtime(temporary.path(), &selected);
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        worker.collector.fails = true;

        refresh_once(&runtime, &mut worker, &selected).unwrap_err();

        let status = runtime.registry().status(&found(&runtime, &selected));
        assert!(matches!(
            status,
            Status::Folder {
                list: Some(_),
                activity: Activity::Failed(Failure::Refresh),
                ..
            }
        ));
        let named = press(&runtime, Some(&selected));
        assert_eq!(named.correct("aria dash kit").as_deref(), Some("aria-kit"));
        // A path name glues the slash to it.
        let typed = named
            .correct_spoken("tools forward slash run", Writing::Commands)
            .map(|result| result.text);
        assert_eq!(typed.as_deref(), Some("tools/run"));
    }

    /// A forget finishes while a press still holds the names it removes,
    /// and the matcher that press holds still corrects with them.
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

    /// While a rebuild under new rules waits out a failure, a scan can't
    /// land. Its refresh fails, and no limit was reached.
    #[test]
    fn a_scan_while_a_rebuild_waits_fails_without_a_limit() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, mut worker) = static_runtime(temporary.path(), &selected);
        {
            let mut registry = runtime.registry();
            registry.personal_revision += 1;
            registry.rebuild_failed = Some(Instant::now());
        }

        assert!(matches!(
            refresh_once(&runtime, &mut worker, &selected),
            Err(Error::Rebuilding)
        ));
        assert_eq!(
            runtime.registry().status(&found(&runtime, &selected)),
            unlisted(&selected, Activity::Failed(Failure::Refresh))
        );
    }

    /// A list whose matcher a press holds gives nothing back, so room only
    /// it could make is too large, and the list stays.
    #[test]
    fn room_only_a_held_list_could_make_is_too_large() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "first-kit");
        let (runtime, mut worker) = local_runtime(temporary.path());
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let held = press(&runtime, Some(&selected));
        let _filler = leave_room(&runtime, 0);

        assert!(matches!(make_room(&runtime, 1, &[]), Err(Error::TooLarge)));

        assert!(is_ready(
            &runtime.registry().status(&found(&runtime, &selected))
        ));
        drop(held);
    }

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
                .memory
                .lists
                .retain(|(lists, _)| lists.strong_count() != 0);
            registry
                .memory
                .lists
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
        let cancel = queued(&runtime, &found(&runtime, &selected));
        publish_names(&runtime, &root, names_of(&["aria-stt"]), &cancel).unwrap();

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
        let cancel = queued(&runtime, &found(&runtime, &selected));
        publish_names(&runtime, &root, names_of(&["aria-stt"]), &cancel).unwrap();
        runtime.registry.lock().unwrap().pending.clear();

        assert!(matches!(
            publish_names(&runtime, &root, names_of(&["aria-stt"]), &cancel),
            Err(Error::Unavailable(None))
        ));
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

        rescan(&runtime, &mut worker, &held, Deadline::never()).unwrap();

        assert!(!runtime.registry().entries.contains_key(held.root()));
        assert_eq!(runtime.names(Some(&held)).correct("aria dash kit"), None);
    }

    #[derive(Clone, Copy)]
    enum Reopen {
        Opens,
        /// The root is still there but can't be read for now.
        Refused,
        /// The root was renamed away, with nothing in its place.
        RenamedAway,
        /// The root was renamed away and a new folder made in its place.
        Replaced,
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
                Reopen::Replaced => {
                    let path = selected.as_path();
                    std::fs::rename(path, path.with_file_name("moved")).unwrap();
                    std::fs::create_dir(path).unwrap();
                    Ok(discovery)
                }
            }
        }
    }

    fn reopened(
        base: &Path,
        selected: &Directory,
        reopen: Reopen,
    ) -> (Arc<Runtime>, Project, Result<(), Error>) {
        let state = Arc::new(Mutex::new(Reopen::Opens));
        let (runtime, mut worker) = runtime_with(
            base,
            ReopeningCollector {
                inner: LocalCollector::new(LocalExtractor, home(base)),
                reopen: Arc::clone(&state),
            },
        );
        refresh_once(&runtime, &mut worker, selected).unwrap();
        let held = found(&runtime, selected);
        *state.lock().unwrap() = reopen;
        let result = rescan(&runtime, &mut worker, &held, Deadline::never());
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
        rescan(&runtime, &mut worker, &held, Deadline::never()).unwrap();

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

        let (runtime, held, result) = reopened(temporary.path(), &selected, Reopen::Replaced);

        result.unwrap();
        assert!(!runtime.registry().entries.contains_key(held.root()));
        assert_eq!(runtime.names(Some(&held)).correct("aria dash kit"), None);
    }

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

    /// Scans, presses, lookups and failures log no project path.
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
        let cancel = queued(&other, &held);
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
        let cancel = queued(&runtime, &held);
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
            "vocabulary scan completed",
            "retaining available snapshot",
            "changed during discovery",
            "is gone",
        ] {
            assert!(log.contains(expected), "{expected} missing from {log}");
        }
        assert!(!log.contains(NAME), "{log}");
        assert!(!log.contains(temporary.path().to_str().unwrap()), "{log}");
    }

    #[test]
    fn an_unchanged_fast_refresh_stays_out_of_info_logs() {
        const NAME: &str = "quiet-refresh-kit";
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), NAME);
        let (runtime, mut worker) = local_runtime(temporary.path());
        let logs = CapturedLogs::start_at(tracing::Level::INFO);

        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let expected_live = runtime.registry().used();
        let first = logs.text();
        assert_eq!(
            first.matches("vocabulary scan completed").count(),
            1,
            "{first}"
        );
        for field in [
            "scan_ms=",
            "build_ms=",
            "entries=",
            "terms=",
            "boost_phrases=",
            "completeness=\"whole\"",
            "rebuilt=true",
            "table_bytes=",
            &format!("live_bytes={expected_live}"),
            "projects=1",
            "evictions=0",
        ] {
            assert!(first.contains(field), "{field} missing from {first}");
        }
        assert!(!first.contains(NAME), "{first}");
        assert!(
            !first.contains(temporary.path().to_str().unwrap()),
            "{first}"
        );

        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let second = logs.text();
        assert_eq!(
            second.matches("vocabulary scan completed").count(),
            1,
            "unchanged fast refresh should not emit INFO: {second}"
        );
    }

    /// Holds its first scan until the test says go, then scans as
    /// `StaticCollector` does.
    struct ScriptedCollector {
        inner: StaticCollector,
        entered: mpsc::Sender<Duration>,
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
                self.entered.send(deadline.timeout()).unwrap();
                self.go.recv().unwrap();
            }
            self.inner.collect(selected, deadline, cancel)
        }
    }

    /// The test's side of a `ScriptedCollector`.
    struct Script {
        entered: mpsc::Receiver<Duration>,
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
            inner: StaticCollector::serving(selected),
            entered: entered_tx,
            go: go_rx,
            calls: Arc::clone(&calls),
        };
        let (runtime, worker) = runtime_with(base, collector);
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
    /// press doesn't wait on the scan: what it read meanwhile is personal
    /// words only.
    #[test]
    fn a_scan_runs_on_through_a_press_and_publishes_once() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, worker, script) = scripted_runtime(temporary.path(), &selected);
        let thread = worker.spawn().unwrap();
        let refresh = refreshing(&runtime, &selected);
        let scan_budget = script.entered.recv().unwrap();
        let pressed = press(&runtime, Some(&selected));

        script.go.send(()).unwrap();

        assert!(is_ready(&refresh.join().unwrap().unwrap()));
        assert_eq!(scan_budget, Duration::from_secs(5));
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
        let response = request(&runtime, &waiting);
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
        let (runtime, worker) = runtime_with(
            base,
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

    /// Scans queued while the worker sleeps wake it, though the wake channel
    /// held one signal for both. Without that wake, the worker would wait for
    /// its next sources check, about `SOURCES_POLL` later.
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

    #[test]
    fn a_scan_queued_into_a_full_queue_runs_without_another_press() {
        let temporary = tempfile::tempdir().unwrap();
        let folders = projects(temporary.path(), "project", MAX_QUEUED_SCANS + 1);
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

    /// Many quick presses across as many projects as the registry holds.
    /// Each project scans at most once in a `REFRESH_INTERVAL`, and no scan
    /// starts over. Every queued scan runs, and the worker is left with
    /// nothing to do. One project more would let `MAX_PROJECTS` drop one,
    /// and its next press would scan it again.
    #[test]
    fn many_quick_presses_scan_each_project_at_most_once() {
        const FOLDERS: usize = MAX_PROJECTS;
        const PRESSES: usize = 200;
        let temporary = tempfile::tempdir().unwrap();
        let folders = projects(temporary.path(), "project", FOLDERS);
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
        let left = runtime.registry().pending.len();
        drop(thread);
        while let Ok(root) = scanned.try_recv() {
            *scans.entry(root).or_default() += 1;
        }

        assert!(is_ready(&status.unwrap()));
        assert_eq!(left, 0);
        assert_eq!(scans.remove(&canonical(&sentinel)), Some(1));
        let repeated: Vec<_> = scans.values().filter(|&&count| count > 1).collect();
        assert!(
            repeated.is_empty(),
            "{repeated:?} of {} projects scanned again",
            scans.len()
        );
    }

    /// A press takes its names while the worker rebuilds the personal
    /// rules, and keeps the rules it took once the rebuild publishes. The
    /// rebuild waits inside its read of memory's pairs until the test lets it
    /// go.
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
            key(),
            Vec::new(),
            move |_, _| {
                // The first read is `initialize_personal`'s, which runs before
                // the test.
                if reads.fetch_add(1, Ordering::AcqRel) == 1
                    && let Some((entered, go)) = parked.lock().unwrap().take()
                {
                    entered.send(()).unwrap();
                    go.recv().unwrap();
                }
                Ok(vec![("vexy".into(), "db2".into())])
            },
        );
        let (runtime, mut worker) = runtime_with_personal(temporary.path(), sources);
        worker.initialize_personal().unwrap();
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let thread = worker.spawn().unwrap();
        assert_eq!(runtime.add_word("vex16").unwrap(), AddWordOutcome::Added);
        entered.recv().unwrap();

        let personal = press(&runtime, None);
        let named = press(&runtime, Some(&selected));
        let removed = runtime.remove_word("db2");

        // The rebuild goes on before any assertion can unwind, since the
        // worker's join waits for it.
        go.send(()).unwrap();
        // The worker runs one job at a time, so this reply means the rebuild
        // has published.
        let refreshed = runtime.refresh(Some(selected), &CancelToken::never());
        drop(thread);
        refreshed.unwrap();
        assert_eq!(removed.unwrap(), RemoveWordOutcome::Removed);
        assert!(!runtime.favored_for(None).iter().any(|word| word == "db2"));
        assert_eq!(personal.correct("vexy").as_deref(), Some("db2"));
        assert!(named.term_count() > 0);
        assert_eq!(personal.correct("vex sixteen"), None);
        assert_eq!(
            press(&runtime, None).correct("vex sixteen").as_deref(),
            Some("vex16")
        );
    }

    /// A scan a full queue dropped never ran, so its project's next press
    /// queues it again, however soon. Requests the worker already holds
    /// fill the rest of the queue, so the scan dropped is that press's.
    #[test]
    fn a_dropped_scan_queues_again_on_its_next_press() {
        let temporary = tempfile::tempdir().unwrap();
        let (runtime, _worker) = local_runtime(temporary.path());
        let mut replies = Vec::new();
        for index in 1..MAX_QUEUED_SCANS {
            let folder = project(temporary.path(), &format!("requested-{index:02}"));
            replies.push(request(&runtime, &folder));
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
            .insert(root_of(&runtime, &selected), long_ago);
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
            let _response = request(&runtime, &forgotten);
            runtime
                .forget(Some(forgotten.clone()), &CancelToken::never())
                .unwrap();
        }
        let waiting = projects(temporary.path(), "waiting", MAX_QUEUED_SCANS);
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

    #[test]
    fn a_full_queue_drops_the_scan_queued_first() {
        let temporary = tempfile::tempdir().unwrap();
        let (runtime, _worker) = local_runtime(temporary.path());
        let folders = projects(temporary.path(), "project", MAX_QUEUED_SCANS + 1);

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

    /// A group folder holding two member repos. Each part's folder name is
    /// a term only that part gives.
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

    /// Scans each of `parts` in the order given, each in its own job.
    fn ready_fixture<C: Collector>(
        runtime: &Runtime,
        worker: &mut Worker<C>,
        parts: &[&Directory],
    ) {
        for part in parts {
            refresh_once(runtime, worker, part).unwrap();
        }
    }

    /// Leaves `room` bytes of `LIVE_BYTES`, held by a list no eviction can
    /// drop, while the returned handle lives.
    fn leave_room(runtime: &Runtime, room: usize) -> Arc<Lists> {
        let filler = Arc::clone(names_of(&[]).lists());
        let mut registry = runtime.registry();
        let used = registry.used();
        registry
            .memory
            .lists
            .push((Arc::downgrade(&filler), LIVE_BYTES - used - room));
        filler
    }

    fn slot_of(runtime: &Runtime, folder: &Directory) -> Slot {
        runtime.registry().entries[&root_of(runtime, folder)]
            .live
            .as_ref()
            .unwrap()
            .slot
    }

    /// A member's press matches its own names only, though the table holds
    /// its group's and the other members'.
    #[test]
    fn a_members_press_serves_only_its_own_names() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );

        assert_eq!(
            corrected_parts(&runtime, &fixture.alpha),
            [false, true, false]
        );
    }

    /// A group's status counts its ready parts among all its parts, and
    /// none ready means no list.
    #[test]
    fn a_groups_status_counts_its_ready_parts() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        let status = || runtime.registry().status(&found(&runtime, &fixture.group));
        assert!(matches!(status(), Status::Folder { list: None, .. }));

        refresh_once(&runtime, &mut worker, &fixture.alpha).unwrap();

        assert_eq!(list(&status()).parts, Some(Parts { ready: 1, total: 3 }));
        assert_eq!(
            list(&runtime.registry().status(&found(&runtime, &fixture.alpha))).parts,
            None
        );
    }

    #[test]
    fn a_name_every_part_lists_counts_once() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        for part in [&fixture.group, &fixture.alpha, &fixture.beta] {
            assert!(part.as_path().join("notes.txt").is_file());
        }
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        let own = |folder: &Directory| {
            let slot = slot_of(&runtime, folder);
            runtime.registry().table.term_count(Holders::of(slot))
        };
        let each = own(&fixture.group) + own(&fixture.alpha) + own(&fixture.beta);

        let group = list(&runtime.registry().status(&found(&runtime, &fixture.group))).terms;

        // Every part lists `notes.txt`, so the group counts it once.
        assert_eq!(group, each - 2);
    }

    #[test]
    fn a_group_boosts_shared_names_but_not_ambiguous_spoken_forms() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        for (member, manifest, source) in [
            (&fixture.alpha, "Cargo.toml", "NetProbe.rs"),
            (&fixture.beta, "cargo.toml", "Netprobe.rs"),
        ] {
            std::fs::write(member.as_path().join(manifest), "").unwrap();
            std::fs::write(member.as_path().join(source), "").unwrap();
        }
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        for member in [&fixture.alpha, &fixture.beta] {
            let favored = runtime.favored_for(Some(&found(&runtime, member)));
            assert!(
                favored
                    .project_iter()
                    .any(|phrase| phrase == "cargo dot toml")
            );
        }

        let group = found(&runtime, &fixture.group);
        let matcher = runtime.names(Some(&group));
        let favored = runtime.favored_for(Some(&group));
        let phrases: Vec<_> = favored.project_iter().collect();
        for ambiguous in ["cargo dot toml", "netprobe dot rs"] {
            assert_eq!(matcher.correct(ambiguous), None);
            assert!(!phrases.contains(&ambiguous));
        }
        assert!(phrases.contains(&"net probe dot rs"));
        assert_eq!(phrases.iter().filter(|&&p| p == "notes dot txt").count(), 1);
    }

    /// While the table lags new personal rules, a press keeps the names it
    /// has, and a press without names gets personal words, not the stale
    /// table.
    #[test]
    fn a_press_keeps_its_names_while_the_table_lags_new_rules() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, mut worker) = local_runtime(temporary.path());
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let held = found(&runtime, &selected);
        let mut press = PressState::default();
        let names = runtime.serve(&held, &mut press);
        assert!(!Arc::ptr_eq(&names, &runtime.names(None)));

        runtime.registry().personal_revision += 1;

        let kept = runtime.serve(&held, &mut press);
        assert!(Arc::ptr_eq(&kept, &names));
        assert!(Arc::ptr_eq(
            &runtime.serve(&held, &mut PressState::default()),
            &runtime.names(None)
        ));
    }

    /// A part forgotten while another part's table builds stays forgotten
    /// once that table publishes.
    #[test]
    fn a_forget_during_an_update_stays_forgotten() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        let alpha = root_of(&runtime, &fixture.alpha);
        let beta = slot_of(&runtime, &fixture.beta);
        let cancel = queued(&runtime, &found(&runtime, &fixture.alpha));
        let names = names_of(&["fresh-name"]);
        let (plan, built) = built(&runtime, &alpha, &names).unwrap();

        runtime
            .forget(Some(fixture.beta.clone()), &CancelToken::never())
            .unwrap();
        runtime
            .publish(&alpha, names, built, plan, &cancel)
            .unwrap();

        assert!(!runtime.registry().table.live().contains(beta));
        assert_eq!(
            corrected_parts(&runtime, &fixture.group),
            [true, false, false]
        );
        assert_eq!(
            press(&runtime, Some(&fixture.group))
                .correct("fresh dash name")
                .as_deref(),
            Some("fresh-name")
        );
    }

    /// A project's build that takes the oldest project's slot, then is
    /// cancelled, leaves the oldest project ready.
    #[test]
    fn a_cancelled_build_past_the_cap_drops_no_project() {
        let temporary = tempfile::tempdir().unwrap();
        let (runtime, mut worker) = local_runtime(temporary.path());
        let folders = projects(temporary.path(), "other", MAX_PROJECTS + 1);
        for folder in &folders[..MAX_PROJECTS] {
            refresh_once(&runtime, &mut worker, folder).unwrap();
        }
        let oldest = root_of(&runtime, &folders[0]);
        let newest = root_of(&runtime, &folders[MAX_PROJECTS]);
        let cancel = queued(&runtime, &found(&runtime, &folders[MAX_PROJECTS]));
        let names = names_of(&["fresh-name"]);
        let (plan, built) = built(&runtime, &newest, &names).unwrap();

        cancel.store(true, Ordering::Release);
        let published = runtime
            .publish(&newest, names, built, plan, &cancel)
            .map(|published| published.evicted);

        assert!(matches!(published, Err(Error::Cancelled)), "{published:?}");
        let registry = runtime.registry();
        assert_eq!(registry.entries.len(), MAX_PROJECTS);
        let live = registry.entries[&oldest]
            .live
            .as_ref()
            .expect("still ready");
        assert!(registry.table.live().contains(live.slot));
    }

    /// A build that takes the oldest project's slot but has no room to
    /// publish leaves the oldest project ready, and recording its failure
    /// drops none either.
    #[test]
    fn a_build_past_the_cap_without_room_drops_no_project() {
        let temporary = tempfile::tempdir().unwrap();
        let (runtime, mut worker) = local_runtime(temporary.path());
        let folders = projects(temporary.path(), "other", MAX_PROJECTS + 1);
        for folder in &folders[..MAX_PROJECTS] {
            refresh_once(&runtime, &mut worker, folder).unwrap();
        }
        let _presses: Vec<_> = folders[..MAX_PROJECTS]
            .iter()
            .map(|folder| press(&runtime, Some(folder)))
            .collect();
        let oldest = root_of(&runtime, &folders[0]);
        let newest = found(&runtime, &folders[MAX_PROJECTS]);
        let cancel = queued(&runtime, &newest);
        let names = names_of(&["fresh-name"]);
        let (plan, built) = built(&runtime, newest.root(), &names).unwrap();
        let _filler = leave_room(&runtime, 0);

        let published = runtime
            .publish(newest.root(), names, built, plan, &cancel)
            .map(drop);
        worker.finished(Some(newest.root()), &cancel, &published);

        assert!(matches!(published, Err(Error::TooLarge)), "{published:?}");
        let registry = runtime.registry();
        assert_eq!(registry.entries.len(), MAX_PROJECTS);
        let live = registry.entries[&oldest]
            .live
            .as_ref()
            .expect("still ready");
        assert!(registry.table.live().contains(live.slot));
    }

    /// A forgotten part leaves every new press at once, though a press
    /// holds the table, and its slot waits for the worker to clear it.
    #[test]
    fn a_forgotten_part_leaves_new_presses_at_once_and_its_slot_waits_for_cleanup() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        let held = press(&runtime, Some(&fixture.alpha));
        drop(press(&runtime, Some(&fixture.group)));
        let beta = slot_of(&runtime, &fixture.beta);

        runtime
            .forget(Some(fixture.beta.clone()), &CancelToken::never())
            .unwrap();

        assert_eq!(
            corrected_parts(&runtime, &fixture.group),
            [true, true, false]
        );
        assert!(runtime.registry().slots[beta.index()] == SlotUse::Retired);
        assert!(runtime.registry().table.holds(beta));

        assert!(worker.clear_retired());

        assert!(runtime.registry().slots[beta.index()] == SlotUse::Free);
        assert!(!runtime.registry().table.holds(beta));
        assert_eq!(held.correct("aria dash kit").as_deref(), Some("aria-kit"));
    }

    #[test]
    fn a_ready_part_whose_rescan_cannot_fit_keeps_its_names() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        refresh_once(&runtime, &mut worker, &fixture.alpha).unwrap();
        let _filler = leave_room(&runtime, 0);
        std::fs::write(fixture.alpha.as_path().join("fresh-tool.rs"), "").unwrap();

        let refreshed = refresh_once(&runtime, &mut worker, &fixture.alpha);

        assert!(matches!(refreshed, Err(Error::TooLarge)), "{refreshed:?}");
        assert_eq!(
            corrected_parts(&runtime, &fixture.alpha),
            [false, true, false]
        );
        let status = runtime.registry().status(&found(&runtime, &fixture.alpha));
        assert!(matches!(
            status,
            Status::Folder {
                list: Some(_),
                activity: Activity::Failed(Failure::Limit),
                ..
            }
        ));
    }

    /// A group of 40 members, cold, scans every part and builds one matcher
    /// of them all, with no part dropped to make room.
    #[test]
    fn a_cold_group_of_forty_members_serves_every_part() {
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

        let registry = runtime.registry();
        assert_eq!(registry.entries.len(), 41);
        let widest = registry
            .views
            .keys()
            .map(|served| Slot::all().filter(|slot| served.contains(*slot)).count())
            .max();
        assert_eq!(widest, Some(41));
    }

    /// Members that fill the queue never drop their group's own scan, on
    /// any press. The member that finds no room waits for a later one.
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
            replies.push(request(&runtime, &folder));
        }
        let root = root_of(&runtime, &group);
        drop(press(&runtime, Some(&group)));

        drop(press(&runtime, Some(&group)));

        let registry = runtime.registry();
        assert_eq!(registry.pending.len(), MAX_QUEUED_SCANS);
        assert!(registry.pending.contains_key(&Some(root)));
    }

    /// A member's rescan with new names reaches its group's next press, and
    /// one with the same names leaves the table as it was.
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
        let built = press(&runtime, Some(&fixture.group));
        refresh_once(&runtime, &mut worker, &fixture.alpha).unwrap();
        assert!(Arc::ptr_eq(&built, &press(&runtime, Some(&fixture.group))));
        std::fs::write(fixture.alpha.as_path().join("vex-tool.rs"), "").unwrap();

        refresh_once(&runtime, &mut worker, &fixture.alpha).unwrap();

        let fallback = press(&runtime, Some(&fixture.group));
        assert_eq!(
            fallback.correct("vex dash tool dot rs").as_deref(),
            Some("vex-tool.rs")
        );
        let rebuilt = press(&runtime, Some(&fixture.group));
        assert_eq!(
            rebuilt.correct("vex dash tool dot rs").as_deref(),
            Some("vex-tool.rs")
        );
        assert_eq!(SAID.map(|said| rebuilt.correct(said).is_some()), [true; 3]);
    }

    #[test]
    fn a_removed_word_leaves_the_groups_matcher() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        std::fs::write(temporary.path().join("dictionary.txt"), "db2\n").unwrap();
        let (runtime, mut worker) = local_runtime(temporary.path());
        worker.initialize_personal().unwrap();
        ready_fixture(&runtime, &mut worker, &[&fixture.alpha, &fixture.group]);
        drop(press(&runtime, Some(&fixture.group)));
        let built = press(&runtime, Some(&fixture.group));
        assert_eq!(built.correct("d b two").as_deref(), Some("db2"));

        edit_dictionary(temporary.path(), &mut worker, "\n");

        assert_eq!(
            press(&runtime, Some(&fixture.group)).correct("d b two"),
            None
        );
    }

    /// A group's first press serves the members ready now. It queues its
    /// own scan and each member's that is missing or due, not one scanned
    /// just now.
    #[test]
    fn a_group_press_queues_each_missing_member() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(&runtime, &mut worker, &[&fixture.alpha]);

        let parts = corrected_parts(&runtime, &fixture.group);

        assert_eq!(parts, [false, true, false]);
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

    #[test]
    fn a_group_is_loading_until_every_part_is_ready() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        let group = found(&runtime, &fixture.group);
        ready_fixture(&runtime, &mut worker, &[&fixture.group, &fixture.alpha]);

        assert_eq!(
            runtime.readiness(&group, &PressState::default()),
            Readiness::Loading
        );

        ready_fixture(&runtime, &mut worker, &[&fixture.beta]);

        assert_eq!(
            runtime.readiness(&group, &PressState::default()),
            Readiness::Ready
        );
    }

    #[test]
    fn a_project_that_keeps_no_name_reads_empty() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("plain");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("README"), "").unwrap();
        let plain = directory(&path);
        let (runtime, mut worker) = local_runtime(temporary.path());
        refresh_once(&runtime, &mut worker, &plain).unwrap();

        assert_eq!(
            runtime.readiness(&found(&runtime, &plain), &PressState::default()),
            Readiness::Empty
        );
    }

    #[test]
    fn a_project_whose_first_scan_hit_a_limit_is_not_loading() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, mut worker) = local_runtime(temporary.path());
        let _filler = leave_room(&runtime, 0);

        let refreshed = refresh_once(&runtime, &mut worker, &selected);

        assert!(matches!(refreshed, Err(Error::TooLarge)), "{refreshed:?}");
        assert_eq!(
            runtime.readiness(&found(&runtime, &selected), &PressState::default()),
            Readiness::Empty
        );
    }

    #[test]
    fn a_press_holding_no_names_is_loading_while_the_table_lags() {
        let temporary = tempfile::tempdir().unwrap();
        let selected = project(temporary.path(), "project");
        let (runtime, mut worker) = local_runtime(temporary.path());
        refresh_once(&runtime, &mut worker, &selected).unwrap();
        let project = found(&runtime, &selected);
        let mut holding = PressState::default();
        runtime.serve(&project, &mut holding);

        runtime.registry().personal_revision += 1;

        assert_eq!(
            runtime.readiness(&project, &PressState::default()),
            Readiness::Loading
        );
        assert_eq!(runtime.readiness(&project, &holding), Readiness::Ready);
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

    /// Each part a group press serves counts as used, so eviction takes the
    /// project used longest ago, not a member a group just used.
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
        let others = projects(temporary.path(), "other", MAX_PROJECTS - 2);
        for other in &others[..MAX_PROJECTS - 3] {
            refresh_once(&runtime, &mut worker, other).unwrap();
        }
        drop(press(&runtime, Some(&fixture.group)));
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

    /// A group's refresh reports what its status does: the names its
    /// presses use.
    #[test]
    fn a_groups_refresh_reports_the_names_its_presses_use() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = fixture(temporary.path());
        let (runtime, mut worker) = local_runtime(temporary.path());
        ready_fixture(
            &runtime,
            &mut worker,
            &[&fixture.alpha, &fixture.beta, &fixture.group],
        );
        drop(press(&runtime, Some(&fixture.group)));
        let combined = press(&runtime, Some(&fixture.group)).term_count();
        let root = root_of(&runtime, &fixture.group);
        let cancel = queued(&runtime, &found(&runtime, &fixture.group));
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
