//! One compiled table of names that many sources share. A name listed by
//! many sources is stored once, with the set of sources that hold it, and a
//! lookup sees only the names its served set holds.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Bound;
use std::sync::{Arc, Weak};

use crate::cancel::CancelToken;

use super::personal::{PersonalRules, Respellings};
use super::{MatchError, Origin, Term, first_word, has_symbol, matching_forms};

/// How many sources one table can tell apart.
pub const SLOTS: usize = 64;

/// One source's place in a [`NameTable`], from 0 to [`SLOTS`] − 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Slot(u8);

impl Slot {
    pub const FIRST: Self = Self(0);

    pub fn new(index: usize) -> Option<Self> {
        u8::try_from(index).ok().filter(|_| index < SLOTS).map(Self)
    }

    pub fn index(self) -> usize {
        usize::from(self.0)
    }

    /// Every slot, first to last.
    pub fn all() -> impl Iterator<Item = Self> {
        (0..SLOTS).filter_map(Self::new)
    }
}

/// A set of slots: the sources holding a name, or those a lookup serves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Holders(u64);

impl Holders {
    pub const NONE: Self = Self(0);

    pub fn of(slot: Slot) -> Self {
        Self(1 << slot.0)
    }

    #[must_use]
    pub fn with(self, slot: Slot) -> Self {
        Self(self.0 | Self::of(slot).0)
    }

    #[must_use]
    pub fn without(self, slot: Slot) -> Self {
        Self(self.0 & !Self::of(slot).0)
    }

    #[must_use]
    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[must_use]
    pub fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    pub fn contains(self, slot: Slot) -> bool {
        self.0 & Self::of(slot).0 != 0
    }

    pub fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl FromIterator<Slot> for Holders {
    fn from_iter<I: IntoIterator<Item = Slot>>(slots: I) -> Self {
        slots.into_iter().fold(Self::NONE, Self::with)
    }
}

type NameId = u32;

#[derive(Clone)]
struct Entry {
    canonical: Arc<str>,
    priority: u32,
    holders: Holders,
    /// What adding it allocated. A form another name already had counts
    /// only its candidate.
    bytes: usize,
}

#[derive(Clone, Default)]
struct Names {
    entries: Vec<Option<Arc<Entry>>>,
    /// Each name's id at each priority it is listed at.
    by_key: HashMap<Arc<str>, Vec<(u32, NameId)>>,
    free: Vec<NameId>,
}

impl Names {
    fn get(&self, id: NameId) -> &Entry {
        self.entries[id as usize]
            .as_deref()
            .expect("a form names a live entry")
    }

    fn find(&self, canonical: &str, priority: u32) -> Option<NameId> {
        self.by_key
            .get(canonical)?
            .iter()
            .find(|(listed, _)| *listed == priority)
            .map(|&(_, id)| id)
    }

    /// An id for a name about to be added.
    fn reserve(&mut self) -> Result<NameId, MatchError> {
        if let Some(id) = self.free.pop() {
            return Ok(id);
        }
        let id = NameId::try_from(self.entries.len()).map_err(|_| MatchError::TooLarge)?;
        self.entries.push(None);
        Ok(id)
    }

    fn insert(&mut self, id: NameId, entry: Entry) {
        self.by_key
            .entry(Arc::clone(&entry.canonical))
            .or_default()
            .push((entry.priority, id));
        self.entries[id as usize] = Some(Arc::new(entry));
    }

    fn remove_key(&mut self, canonical: &str, priority: u32) {
        if let Some(ids) = self.by_key.get_mut(canonical) {
            ids.retain(|(listed, _)| *listed != priority);
            if ids.is_empty() {
                self.by_key.remove(canonical);
            }
        }
    }

    fn copy_bytes(&self) -> usize {
        self.entries.len() * size_of::<Option<Arc<Entry>>>() + self.by_key.len() * KEY_BYTES
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Candidate {
    name: NameId,
    origin: Origin,
}

/// The forms that start with one word.
#[derive(Clone, Default)]
pub(super) struct Bucket {
    /// Sorted, so the forms that begin with one text sit together.
    forms: BTreeMap<Box<str>, Vec<Candidate>>,
    max_chars: usize,
    bytes: usize,
    /// The slots holding a name with a form of more than one word here.
    /// Only they can make text whose last words begin with this bucket's
    /// word wait.
    waits: Holders,
}

/// What one slot holds, kept so an update can tell what changed.
#[derive(Default)]
struct SlotNames {
    names: Vec<NameId>,
    paths: Vec<Arc<str>>,
}

#[derive(Clone)]
struct Core {
    personal: PersonalRules,
    index: HashMap<Arc<str>, Arc<Bucket>>,
    names: Arc<Names>,
    paths: Arc<HashMap<Arc<str>, Holders>>,
    slots: [Option<Arc<SlotNames>>; SLOTS],
    bytes: usize,
    fresh: usize,
}

/// Names that many sources share, each stored once with its holders. A
/// table never changes: an update returns a new one, which shares what it
/// left alone with this one.
#[derive(Clone)]
pub struct NameTable {
    core: Arc<Core>,
    live: Holders,
}

/// A table snapshot's allocation, watched without keeping it alive.
#[derive(Clone)]
pub struct TableWatch(Weak<Core>);

impl TableWatch {
    pub fn is_alive(&self) -> bool {
        self.0.strong_count() != 0
    }

    pub fn watches(&self, table: &NameTable) -> bool {
        std::ptr::eq(self.0.as_ptr(), Arc::as_ptr(&table.core))
    }
}

/// The shared allocations of some tables, by address.
#[derive(Default)]
struct Shared {
    cores: HashSet<*const Core>,
    buckets: HashSet<*const Bucket>,
    names: HashSet<*const Names>,
    entries: HashSet<*const Entry>,
    paths: HashSet<*const HashMap<Arc<str>, Holders>>,
    slots: HashSet<*const SlotNames>,
}

impl Shared {
    fn add(&mut self, core: &Core) {
        if !self.cores.insert(std::ptr::from_ref(core)) {
            return;
        }
        self.buckets.extend(core.index.values().map(Arc::as_ptr));
        if self.names.insert(Arc::as_ptr(&core.names)) {
            self.entries
                .extend(core.names.entries.iter().flatten().map(Arc::as_ptr));
        }
        self.paths.insert(Arc::as_ptr(&core.paths));
        self.slots
            .extend(core.slots.iter().flatten().map(Arc::as_ptr));
    }

    /// What `core` keeps alive that none of these shares: its own index,
    /// and each bucket, name, path list and slot list no other points to.
    fn apart(&self, core: &Core) -> usize {
        if self.cores.contains(&std::ptr::from_ref(core)) {
            return 0;
        }
        let mut bytes = size_of::<Core>() + core.index.len() * BUCKET_BYTES;
        bytes += core
            .index
            .values()
            .filter(|bucket| !self.buckets.contains(&Arc::as_ptr(bucket)))
            .map(|bucket| bucket.bytes)
            .sum::<usize>();
        if !self.names.contains(&Arc::as_ptr(&core.names)) {
            bytes += core.names.copy_bytes();
            bytes += core
                .names
                .entries
                .iter()
                .flatten()
                .filter(|entry| !self.entries.contains(&Arc::as_ptr(entry)))
                .map(|entry| size_of::<Entry>() + entry.canonical.len())
                .sum::<usize>();
        }
        if !self.paths.contains(&Arc::as_ptr(&core.paths)) {
            bytes += core
                .paths
                .keys()
                .map(|path| PATH_BYTES + path.len())
                .sum::<usize>();
        }
        bytes += core
            .slots
            .iter()
            .flatten()
            .filter(|held| !self.slots.contains(&Arc::as_ptr(held)))
            .map(|held| held.bytes())
            .sum::<usize>();
        bytes
    }
}

const KEY_BYTES: usize =
    2 * (size_of::<(Arc<str>, Vec<(u32, NameId)>)>() + 1) + size_of::<(u32, NameId)>();
const FORM_BYTES: usize = 2 * (size_of::<(Box<str>, Vec<Candidate>)>() + 1);
const BUCKET_BYTES: usize = 2 * (size_of::<(Arc<str>, Arc<Bucket>)>() + 1) + size_of::<Bucket>();
const PATH_BYTES: usize = 2 * (size_of::<(Arc<str>, Holders)>() + 1);

/// What a lookup settles a form to, for one served set.
pub(super) enum Settled<'a> {
    Spelled(&'a str),
    // Only a symbol shows that words are a name, so a name without one
    // keeps the speaker's casing.
    Heard,
    // No name wins a form two names share.
    Shared,
}

impl<'a> Settled<'a> {
    pub(super) fn typed(&self) -> Option<&'a str> {
        match self {
            Self::Spelled(canonical) => Some(canonical),
            Self::Heard | Self::Shared => None,
        }
    }
}

impl Default for NameTable {
    fn default() -> Self {
        Self::new(PersonalRules::default())
    }
}

impl NameTable {
    /// An empty table under `personal`, which respells its names that
    /// have a symbol.
    pub fn new(personal: PersonalRules) -> Self {
        let bytes = size_of::<Core>();
        Self {
            core: Arc::new(Core {
                personal,
                index: HashMap::new(),
                names: Arc::default(),
                paths: Arc::default(),
                slots: std::array::from_fn(|_| None),
                bytes,
                fresh: bytes,
            }),
            live: Holders::NONE,
        }
    }

    pub(super) fn personal(&self) -> &PersonalRules {
        &self.core.personal
    }

    /// The slots it serves. A retired slot leaves at once.
    pub fn live(&self) -> Holders {
        self.live
    }

    /// Whether `slot` still holds names or path names, retired or not.
    pub fn holds(&self, slot: Slot) -> bool {
        self.core.slots[slot.index()].is_some()
    }

    pub fn estimated_bytes(&self) -> usize {
        self.core.bytes
    }

    /// What this table allocated that the one it came from doesn't share.
    pub fn fresh_bytes(&self) -> usize {
        self.core.fresh
    }

    pub fn watch(&self) -> TableWatch {
        TableWatch(Arc::downgrade(&self.core))
    }

    /// What the `older` tables still alive keep beyond this one, each
    /// allocation counted once however many of them share it.
    pub fn older_bytes<'a>(&self, older: impl IntoIterator<Item = &'a TableWatch>) -> usize {
        let mut shared = Shared::default();
        shared.add(&self.core);
        let mut bytes = 0;
        for core in older.into_iter().filter_map(|watch| watch.0.upgrade()) {
            bytes += shared.apart(&core);
            shared.add(&core);
        }
        bytes
    }

    /// What clearing each slot alone would free: the names and path names
    /// no other slot holds.
    pub fn exclusive_bytes(&self) -> [usize; SLOTS] {
        let mut bytes = [0; SLOTS];
        for entry in self.core.names.entries.iter().flatten() {
            if let Some(slot) = only_holder(entry.holders) {
                bytes[slot.index()] += entry.bytes;
            }
        }
        for (path, holders) in self.core.paths.iter() {
            if let Some(slot) = only_holder(*holders) {
                bytes[slot.index()] += PATH_BYTES + path.len();
            }
        }
        for (index, held) in self.core.slots.iter().enumerate() {
            bytes[index] += held.as_ref().map_or(0, |held| held.bytes());
        }
        bytes
    }

    /// The distinct names `served` holds.
    pub fn term_count(&self, served: Holders) -> usize {
        let served = served.intersection(self.live);
        self.core
            .names
            .entries
            .iter()
            .flatten()
            .filter(|entry| entry.holders.intersects(served))
            .count()
    }

    /// This table with `slot` holding `terms` and `path_names` in place of
    /// what it held, every name with all its forms. The update allocates at
    /// most `limit` bytes, or it is `TooLarge` and nothing changes.
    pub fn with_part(
        &self,
        slot: Slot,
        terms: &[Term],
        path_names: &[&str],
        limit: usize,
        cancel: &CancelToken,
    ) -> Result<Self, MatchError> {
        self.updated(slot, terms, path_names, Respell::Always, limit, cancel)
    }

    /// This table without `slot` in its live slots. It copies nothing.
    #[must_use]
    pub fn retire(&self, slot: Slot) -> Self {
        Self {
            core: Arc::clone(&self.core),
            live: self.live.without(slot),
        }
    }

    /// This table with a retired `slot`'s entries removed, so the slot can
    /// go to another source.
    pub fn cleared(
        &self,
        slot: Slot,
        limit: usize,
        cancel: &CancelToken,
    ) -> Result<Self, MatchError> {
        let mut cleared = self.updated(slot, &[], &[], Respell::Always, limit, cancel)?;
        cleared.live = self.live.without(slot);
        Ok(cleared)
    }

    /// This table's names rebuilt under `personal` as one update, each live
    /// slot in `order` holding what it held. When they don't all fit in
    /// `limit`, it keeps, in `order`, each slot that fits beside those
    /// before it, and returns the rest. It also drops retired slots and
    /// slots `order` leaves out, without returning them.
    pub fn rebuilt(
        &self,
        personal: PersonalRules,
        order: &[Slot],
        limit: usize,
        cancel: &CancelToken,
    ) -> Result<(Self, Vec<Slot>), MatchError> {
        let parts: Vec<(Slot, Vec<Term>, Vec<&str>)> = order
            .iter()
            .copied()
            .filter(|&slot| self.live.contains(slot))
            .filter_map(|slot| {
                let held = self.core.slots[slot.index()].as_deref()?;
                let terms = held
                    .names
                    .iter()
                    .map(|&id| {
                        let entry = self.core.names.get(id);
                        Term {
                            canonical: entry.canonical.to_string(),
                            priority: entry.priority,
                        }
                    })
                    .collect();
                let paths = held.paths.iter().map(AsRef::as_ref).collect();
                Some((slot, terms, paths))
            })
            .collect();
        let empty = Self::new(personal);
        let mut changes = Vec::new();
        for (slot, terms, paths) in &parts {
            changes.extend(empty.diff(*slot, terms, paths)?);
        }
        let adds_a_symbol = |change: &Change<'_>| {
            change
                .added
                .iter()
                .any(|(canonical, _)| has_symbol(canonical))
        };
        let room = limit.saturating_sub(empty.estimated_bytes());
        let mut left = Vec::new();
        let respellings = if changes.iter().any(adds_a_symbol) {
            match empty.core.personal.respellings(room, cancel) {
                // A name with a symbol needs every respelling, so with no
                // room for them only slots without one stay.
                Err(MatchError::TooLarge) => {
                    let (symbolic, plain) = changes.into_iter().partition(adds_a_symbol);
                    changes = plain;
                    left.extend(symbolic.iter().map(|change: &Change<'_>| change.slot));
                    Respellings::default()
                }
                respellings => respellings?,
            }
        } else {
            Respellings::default()
        };
        // A slot that doesn't fit is left out, and the rest go on top of the
        // slots kept before it, since a smaller slot after it may still fit.
        let mut table = empty;
        let mut rest = changes.as_slice();
        while !rest.is_empty() {
            let room = limit.saturating_sub(table.estimated_bytes());
            match table.apply_all(rest, &respellings, room, cancel) {
                Ok(built) => {
                    table = built;
                    break;
                }
                Err((at, MatchError::TooLarge)) => {
                    if at > 0 {
                        table = table
                            .apply_all(&rest[..at], &respellings, room, cancel)
                            .map_err(|(_, error)| error)?;
                    }
                    left.push(rest[at].slot);
                    rest = &rest[at + 1..];
                }
                Err((_, error)) => return Err(error),
            }
        }
        Arc::make_mut(&mut table.core).fresh = table.core.bytes;
        Ok((table, left))
    }

    /// A one-source table, whose respellings give way when the names don't
    /// fit with them.
    pub(super) fn compile(
        terms: &[Term],
        path_names: &[&str],
        personal: PersonalRules,
        limit: usize,
        cancel: &CancelToken,
    ) -> Result<Self, MatchError> {
        let slot = super::ONLY;
        let empty = Self::new(personal);
        if empty.estimated_bytes() > limit {
            return Err(MatchError::TooLarge);
        }
        let room = limit - empty.estimated_bytes();
        match empty.updated(slot, terms, path_names, Respell::IfRoom, room, cancel) {
            Err(MatchError::TooLarge) if terms.iter().any(|t| has_symbol(&t.canonical)) => {
                empty.updated(slot, terms, path_names, Respell::Never, room, cancel)
            }
            built => built,
        }
    }

    /// The names and path names `served` holds, each once.
    pub(super) fn terms_of(&self, served: Holders) -> (Vec<Term>, Vec<String>) {
        let served = served.intersection(self.live);
        let held = || {
            Slot::all()
                .filter(move |&slot| served.contains(slot))
                .filter_map(|slot| self.core.slots[slot.index()].as_deref())
        };
        let ids: BTreeSet<NameId> = held().flat_map(|held| held.names.iter().copied()).collect();
        let terms = ids
            .into_iter()
            .map(|id| {
                let entry = self.core.names.get(id);
                Term {
                    canonical: entry.canonical.to_string(),
                    priority: entry.priority,
                }
            })
            .collect();
        let paths: BTreeSet<&str> = held()
            .flat_map(|held| held.paths.iter().map(AsRef::as_ref))
            .collect();
        (terms, paths.into_iter().map(str::to_owned).collect())
    }

    pub(super) fn bucket(&self, first: &str) -> Option<&Bucket> {
        self.core.index.get(first).map(AsRef::as_ref)
    }

    pub(super) fn names_a_path(&self, word: &str, served: Holders) -> bool {
        self.core
            .paths
            .get(word.to_lowercase().as_str())
            .is_some_and(|holders| holders.intersects(served.intersection(self.live)))
    }

    /// What `form` types for `served`. A stronger origin wins, then a higher
    /// priority, but priority never ranks written names. Two different names
    /// tied at the top make the form shared. So does a personal pair that
    /// types something else, unless a written name wins.
    pub(super) fn settle<'a>(
        &'a self,
        bucket: &'a Bucket,
        form: &str,
        served: Holders,
    ) -> Option<Settled<'a>> {
        let candidates = bucket.forms.get(form)?;
        self.settle_candidates(candidates, form, served)
    }

    fn settle_candidates<'a>(
        &'a self,
        candidates: &'a [Candidate],
        form: &str,
        served: Holders,
    ) -> Option<Settled<'a>> {
        let served = served.intersection(self.live);
        let mut best: Option<(Origin, u32, &'a str, bool)> = None;
        for candidate in candidates {
            let entry = self.core.names.get(candidate.name);
            if !entry.holders.intersects(served) {
                continue;
            }
            let priority = if candidate.origin == Origin::Written {
                0
            } else {
                entry.priority
            };
            let canonical = entry.canonical.as_ref();
            best = Some(match best {
                None => (candidate.origin, priority, canonical, false),
                Some(held @ (origin, held_priority, held_canonical, shared)) => {
                    match (candidate.origin, priority).cmp(&(origin, held_priority)) {
                        std::cmp::Ordering::Greater => {
                            (candidate.origin, priority, canonical, false)
                        }
                        std::cmp::Ordering::Equal => (
                            origin,
                            held_priority,
                            held_canonical,
                            shared || held_canonical != canonical,
                        ),
                        std::cmp::Ordering::Less => held,
                    }
                }
            });
        }
        let (origin, _, canonical, mut shared) = best?;
        if origin != Origin::Written && self.core.personal.types_otherwise(form, canonical) {
            shared = true;
        }
        Some(if shared {
            Settled::Shared
        } else if origin == Origin::Written && !has_symbol(canonical) {
            Settled::Heard
        } else {
            Settled::Spelled(canonical)
        })
    }

    /// Whether `said` begins a longer form that types a name for `served`.
    // A form typed as heard types the same split or whole, so it never waits.
    pub(super) fn begins_a_spelled_form(
        &self,
        bucket: &Bucket,
        said: &str,
        served: Holders,
    ) -> bool {
        if said.chars().count() >= bucket.max_chars
            || !bucket.waits.intersects(served.intersection(self.live))
        {
            return false;
        }
        // The forms that go on from `said` with a space: ' ' + 1 is '!'.
        let (from, to) = (format!("{said} "), format!("{said}!"));
        bucket
            .forms
            .range::<str, _>((Bound::Included(from.as_str()), Bound::Excluded(to.as_str())))
            .any(|(form, candidates)| {
                self.settle_candidates(candidates, form, served)
                    .is_some_and(|settled| settled.typed().is_some())
            })
    }

    /// Whether a longer form that `written` begins types a name for
    /// `served`.
    pub(super) fn begins_a_written_form(
        &self,
        bucket: &Bucket,
        written: &str,
        served: Holders,
    ) -> bool {
        bucket
            .forms
            .range::<str, _>((Bound::Excluded(written), Bound::Unbounded))
            .take_while(|(form, _)| form.starts_with(written))
            .any(|(form, candidates)| {
                self.settle_candidates(candidates, form, served)
                    .is_some_and(|settled| settled.typed().is_some())
            })
    }

    pub(super) fn max_chars(bucket: &Bucket) -> usize {
        bucket.max_chars
    }

    fn updated(
        &self,
        slot: Slot,
        terms: &[Term],
        path_names: &[&str],
        respell: Respell,
        limit: usize,
        cancel: &CancelToken,
    ) -> Result<Self, MatchError> {
        if cancel.is_cancelled() {
            return Err(MatchError::Cancelled);
        }
        let Some(change) = self.diff(slot, terms, path_names)? else {
            let live = if self.holds(slot) {
                self.live.with(slot)
            } else {
                self.live
            };
            return Ok(Self {
                core: Arc::clone(&self.core),
                live,
            });
        };
        let symbolic = change
            .added
            .iter()
            .any(|(canonical, _)| has_symbol(canonical))
            || change
                .removed
                .iter()
                .any(|&id| has_symbol(&self.core.names.get(id).canonical));
        let respellings = match respell {
            Respell::Never => Respellings::default(),
            _ if !symbolic => Respellings::default(),
            Respell::Always => self.core.personal.respellings(limit, cancel)?,
            Respell::IfRoom => match self.core.personal.respellings(limit, cancel) {
                Err(MatchError::TooLarge) => Respellings::default(),
                result => result?,
            },
        };
        match self.apply(&change, &respellings, limit, cancel) {
            // Respellings give way to the names themselves, so a build never
            // fails where one without respellings fits.
            Err(MatchError::TooLarge) if respell == Respell::IfRoom && !respellings.is_empty() => {
                self.apply(&change, &Respellings::default(), limit, cancel)
            }
            result => result,
        }
    }

    /// What giving `slot` these names changes, or `None` when nothing does.
    fn diff<'t>(
        &self,
        slot: Slot,
        terms: &'t [Term],
        path_names: &[&str],
    ) -> Result<Option<Change<'t>>, MatchError> {
        for term in terms {
            super::validate_name(&term.canonical)?;
        }
        let old = self.core.slots[slot.index()].clone().unwrap_or_default();
        let held: HashSet<NameId> = old.names.iter().copied().collect();
        let keys: HashSet<(&str, u32)> = terms
            .iter()
            .map(|term| (term.canonical.as_str(), term.priority))
            .collect();
        let mut kept = Vec::new();
        let mut added = Vec::new();
        for (canonical, priority) in keys {
            match self.core.names.find(canonical, priority) {
                Some(id) if held.contains(&id) => kept.push(id),
                _ => added.push((canonical, priority)),
            }
        }
        let still: HashSet<NameId> = kept.iter().copied().collect();
        let removed: Vec<NameId> = old
            .names
            .iter()
            .copied()
            .filter(|id| !still.contains(id))
            .collect();
        let paths: HashSet<String> = path_names.iter().map(|name| name.to_lowercase()).collect();
        let old_paths: HashSet<&str> = old.paths.iter().map(AsRef::as_ref).collect();
        let paths_changed = paths.len() != old_paths.len()
            || paths.iter().any(|path| !old_paths.contains(path.as_str()));
        if added.is_empty() && removed.is_empty() && !paths_changed {
            return Ok(None);
        }
        Ok(Some(Change {
            slot,
            old,
            kept,
            added,
            removed,
            paths: paths_changed.then_some(paths),
        }))
    }

    fn apply(
        &self,
        change: &Change<'_>,
        respellings: &Respellings,
        limit: usize,
        cancel: &CancelToken,
    ) -> Result<Self, MatchError> {
        self.apply_all(std::slice::from_ref(change), respellings, limit, cancel)
            .map_err(|(_, error)| error)
    }

    /// This table with each change applied in turn, as one update. An
    /// error comes with the index of the change it stopped at.
    fn apply_all(
        &self,
        changes: &[Change<'_>],
        respellings: &Respellings,
        limit: usize,
        cancel: &CancelToken,
    ) -> Result<Self, (usize, MatchError)> {
        let check = || {
            if cancel.is_cancelled() {
                Err(MatchError::Cancelled)
            } else {
                Ok(())
            }
        };
        let mut budget = Budget {
            limit: limit.saturating_sub(respellings.estimated_bytes()),
            fresh: 0,
            delta: 0,
        };
        let at_start = |error| (0, error);
        budget
            .copy(self.core.names.copy_bytes())
            .map_err(at_start)?;
        budget
            .copy(self.core.index.len() * BUCKET_BYTES)
            .map_err(at_start)?;
        let mut core = Core::clone(&self.core);
        let mut live = self.live;
        let mut changed: HashMap<Arc<str>, Bucket> = HashMap::new();
        let mut paths_copied = false;
        for (at, change) in changes.iter().enumerate() {
            let holds = Self::apply_one(
                &mut core,
                &mut changed,
                &mut paths_copied,
                change,
                respellings,
                &mut budget,
                &check,
            )
            .map_err(|error| (at, error))?;
            live = if holds {
                live.with(change.slot)
            } else {
                live.without(change.slot)
            };
        }
        for (first, mut bucket) in changed {
            if bucket.forms.is_empty() {
                core.index.remove(&first);
            } else {
                bucket.waits = bucket
                    .forms
                    .iter()
                    .filter(|(form, _)| form.contains(' '))
                    .flat_map(|(_, candidates)| candidates)
                    .fold(Holders::NONE, |waits, candidate| {
                        waits.union(core.names.get(candidate.name).holders)
                    });
                core.index.insert(first, Arc::new(bucket));
            }
        }
        core.bytes = core.bytes.saturating_add_signed(budget.delta);
        core.fresh = budget.fresh;
        check().map_err(|error| (changes.len().saturating_sub(1), error))?;
        Ok(Self {
            core: Arc::new(core),
            live,
        })
    }

    /// Applies `change` to `core`, staging its buckets in `changed`, and
    /// returns whether the slot holds anything after.
    fn apply_one(
        core: &mut Core,
        changed: &mut HashMap<Arc<str>, Bucket>,
        paths_copied: &mut bool,
        change: &Change<'_>,
        respellings: &Respellings,
        budget: &mut Budget,
        check: &impl Fn() -> Result<(), MatchError>,
    ) -> Result<bool, MatchError> {
        let slot = change.slot;
        let names = Arc::make_mut(&mut core.names);
        for &id in &change.removed {
            check()?;
            let mut entry = names.get(id).clone();
            entry.holders = entry.holders.without(slot);
            if entry.holders.is_empty() {
                for (form, origin) in forms_of(&entry.canonical, respellings) {
                    let freed = remove_form(&core.index, changed, &form, id, origin, budget)?;
                    budget.release(freed);
                }
                names.remove_key(&entry.canonical, entry.priority);
                budget.release(size_of::<Entry>() + entry.canonical.len() + KEY_BYTES);
                names.entries[id as usize] = None;
                names.free.push(id);
            } else {
                touch(&core.index, changed, &entry.canonical, respellings, budget)?;
                names.entries[id as usize] = Some(Arc::new(entry));
            }
        }

        let mut slot_names = change.kept.clone();
        for &(canonical, priority) in &change.added {
            check()?;
            if let Some(id) = names.find(canonical, priority) {
                let mut entry = names.get(id).clone();
                entry.holders = entry.holders.with(slot);
                touch(&core.index, changed, canonical, respellings, budget)?;
                names.entries[id as usize] = Some(Arc::new(entry));
                slot_names.push(id);
                continue;
            }
            let mut bytes = size_of::<Entry>() + canonical.len() + KEY_BYTES;
            budget.grow(bytes)?;
            let id = names.reserve()?;
            for (form, origin) in forms_of(canonical, respellings) {
                check()?;
                let candidate = Candidate { name: id, origin };
                bytes += add_form(&core.index, changed, form, candidate, budget)?;
            }
            names.insert(
                id,
                Entry {
                    canonical: Arc::from(canonical),
                    priority,
                    holders: Holders::of(slot),
                    bytes,
                },
            );
            slot_names.push(id);
        }

        let slot_paths = match &change.paths {
            Some(new_paths) => {
                if !*paths_copied {
                    budget.copy(core.paths.len() * PATH_BYTES)?;
                    *paths_copied = true;
                }
                let paths = Arc::make_mut(&mut core.paths);
                for path in &change.old.paths {
                    if new_paths.contains(path.as_ref()) {
                        continue;
                    }
                    if let Some(holders) = paths.get_mut(path.as_ref()) {
                        *holders = holders.without(slot);
                        if holders.is_empty() {
                            paths.remove(path.as_ref());
                            budget.release(PATH_BYTES + path.len());
                        }
                    }
                }
                let mut slot_paths = Vec::with_capacity(new_paths.len());
                for path in new_paths {
                    check()?;
                    let key = match paths.get_key_value(path.as_str()) {
                        Some((key, _)) => Arc::clone(key),
                        None => {
                            budget.grow(PATH_BYTES + path.len())?;
                            Arc::from(path.as_str())
                        }
                    };
                    let holders = paths.entry(Arc::clone(&key)).or_default();
                    *holders = holders.with(slot);
                    slot_paths.push(key);
                }
                slot_paths
            }
            None => change.old.paths.clone(),
        };

        slot_names.sort_unstable();
        budget.release(change.old.bytes());
        let held = SlotNames {
            names: slot_names,
            paths: slot_paths,
        };
        budget.grow(held.bytes())?;
        let holds = !held.names.is_empty() || !held.paths.is_empty();
        core.slots[slot.index()] = holds.then(|| Arc::new(held));
        Ok(holds)
    }
}

fn only_holder(holders: Holders) -> Option<Slot> {
    (holders.0.count_ones() == 1)
        .then(|| Slot::new(holders.0.trailing_zeros() as usize))
        .flatten()
}

/// What one update changes in one slot.
struct Change<'t> {
    slot: Slot,
    old: Arc<SlotNames>,
    kept: Vec<NameId>,
    added: Vec<(&'t str, u32)>,
    removed: Vec<NameId>,
    /// Its new path names, when they differ from the old.
    paths: Option<HashSet<String>>,
}

impl SlotNames {
    fn bytes(&self) -> usize {
        self.names.len() * size_of::<NameId>() + self.paths.len() * size_of::<Arc<str>>()
    }
}

/// Whether an update respells the names it adds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Respell {
    /// Every name with a symbol gets every respelling, or the update is
    /// `TooLarge`.
    Always,
    /// As `Always`, but an index too large for the room respells nothing.
    IfRoom,
    Never,
}

/// The bytes an update may allocate, and what it allocated.
struct Budget {
    limit: usize,
    fresh: usize,
    delta: isize,
}

impl Budget {
    /// New bytes the table keeps.
    fn grow(&mut self, bytes: usize) -> Result<(), MatchError> {
        self.delta = self.delta.saturating_add_unsigned(bytes);
        self.copy(bytes)
    }

    /// Bytes allocated again for a copy, which the table's size already
    /// counts.
    fn copy(&mut self, bytes: usize) -> Result<(), MatchError> {
        self.fresh = self.fresh.saturating_add(bytes);
        if self.fresh > self.limit {
            return Err(MatchError::TooLarge);
        }
        Ok(())
    }

    fn release(&mut self, bytes: usize) {
        self.delta = self.delta.saturating_sub_unsigned(bytes);
    }
}

/// Every form `canonical` matches by, with its origin: the written form,
/// its spoken forms, and for a name with a symbol, each form's respellings.
fn forms_of(canonical: &str, respellings: &Respellings) -> Vec<(String, Origin)> {
    let symbolic = has_symbol(canonical);
    let mut forms = Vec::new();
    for (index, form) in matching_forms(canonical).enumerate() {
        // A pair already corrects a name without a symbol, and such a name
        // types as heard.
        if symbolic {
            forms.extend(
                respellings
                    .of(&form)
                    .into_iter()
                    .map(|respelling| (respelling, Origin::Respelled)),
            );
        }
        let origin = if index == 0 {
            Origin::Written
        } else {
            Origin::Spoken
        };
        forms.push((form, origin));
    }
    forms
}

/// Copies the buckets of `canonical`'s forms into `changed`, so each
/// recomputes its `waits` once a name's holders change.
fn touch(
    index: &HashMap<Arc<str>, Arc<Bucket>>,
    changed: &mut HashMap<Arc<str>, Bucket>,
    canonical: &str,
    respellings: &Respellings,
    budget: &mut Budget,
) -> Result<(), MatchError> {
    for (form, _) in forms_of(canonical, respellings) {
        if let Some(first) = first_word(&form)
            && index.contains_key(first.as_ref())
        {
            bucket_mut(index, changed, &first, budget)?;
        }
    }
    Ok(())
}

fn bucket_mut<'a>(
    index: &HashMap<Arc<str>, Arc<Bucket>>,
    changed: &'a mut HashMap<Arc<str>, Bucket>,
    first: &str,
    budget: &mut Budget,
) -> Result<(&'a mut Bucket, bool), MatchError> {
    if changed.contains_key(first) {
        return Ok((changed.get_mut(first).expect("just checked"), false));
    }
    let (key, bucket, created) = match index.get_key_value(first) {
        Some((key, bucket)) => {
            budget.copy(bucket.bytes)?;
            (Arc::clone(key), Bucket::clone(bucket), false)
        }
        None => (Arc::from(first), Bucket::default(), true),
    };
    Ok((changed.entry(key).or_insert(bucket), created))
}

fn add_form(
    index: &HashMap<Arc<str>, Arc<Bucket>>,
    changed: &mut HashMap<Arc<str>, Bucket>,
    form: String,
    candidate: Candidate,
    budget: &mut Budget,
) -> Result<usize, MatchError> {
    let Some(first) = first_word(&form).map(|first| first.into_owned()) else {
        return Ok(0);
    };
    let (bucket, created) = bucket_mut(index, changed, &first, budget)?;
    let mut bytes = size_of::<Candidate>();
    if created {
        bytes += BUCKET_BYTES + first.len();
    }
    bucket.max_chars = bucket.max_chars.max(form.chars().count());
    match bucket.forms.get_mut(form.as_str()) {
        Some(candidates) => candidates.push(candidate),
        None => {
            bytes += FORM_BYTES + form.len();
            bucket.forms.insert(form.into_boxed_str(), vec![candidate]);
        }
    }
    bucket.bytes += bytes;
    budget.grow(bytes)?;
    Ok(bytes)
}

/// Takes `id`'s candidate out of `form`, and returns the bytes that frees.
fn remove_form(
    index: &HashMap<Arc<str>, Arc<Bucket>>,
    changed: &mut HashMap<Arc<str>, Bucket>,
    form: &str,
    id: NameId,
    origin: Origin,
    budget: &mut Budget,
) -> Result<usize, MatchError> {
    let Some(first) = first_word(form).map(|first| first.into_owned()) else {
        return Ok(0);
    };
    if !changed.contains_key(first.as_str()) && !index.contains_key(first.as_str()) {
        return Ok(0);
    }
    let (bucket, _) = bucket_mut(index, changed, &first, budget)?;
    let Some(candidates) = bucket.forms.get_mut(form) else {
        return Ok(0);
    };
    let Some(position) = candidates
        .iter()
        .position(|candidate| candidate.name == id && candidate.origin == origin)
    else {
        return Ok(0);
    };
    candidates.swap_remove(position);
    let mut freed = size_of::<Candidate>();
    if candidates.is_empty() {
        bucket.forms.remove(form);
        freed += FORM_BYTES + form.len();
        if bucket.forms.is_empty() {
            freed += BUCKET_BYTES + first.len();
        }
    }
    bucket.bytes = bucket.bytes.saturating_sub(freed);
    Ok(freed)
}

#[cfg(test)]
mod tests {
    use super::super::VocabularyMatcher;
    use super::*;
    use crate::transcription::layer::SegmentCorrector;

    const NAMES: &[&str] = &[
        "aria-kit",
        "aria_kit",
        "main.rs",
        "aria",
        "Aria",
        "db2-kit",
        "foo_bar",
        "foo-bar",
        "kit.rs",
        "src/main.rs",
        "arya-kit",
        "Main.rs",
    ];
    const PATHS: &[&str] = &["src", "crates", "docs", "aria"];

    fn personal() -> PersonalRules {
        PersonalRules::new(
            vec!["Aria".into()],
            vec![("arya".into(), "aria".into()), ("kid".into(), "kit".into())],
        )
    }

    /// A small deterministic generator, so a failure reproduces.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, bound: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            ((self.0 >> 33) as usize) % bound
        }
    }

    struct Part {
        terms: Vec<Term>,
        paths: Vec<&'static str>,
    }

    fn part(rng: &mut Rng) -> Part {
        let mut terms = Vec::new();
        for name in NAMES {
            if rng.below(2) == 0 {
                terms.push(Term {
                    canonical: (*name).to_owned(),
                    priority: 1 + u32::try_from(rng.below(2)).unwrap(),
                });
            }
        }
        let paths = PATHS
            .iter()
            .copied()
            .filter(|_| rng.below(2) == 0)
            .collect();
        Part { terms, paths }
    }

    fn term(canonical: &str) -> Term {
        Term {
            canonical: canonical.to_owned(),
            priority: 1,
        }
    }

    fn holding(table: &NameTable, index: usize, terms: &[Term], paths: &[&str]) -> NameTable {
        table
            .with_part(slot(index), terms, paths, usize::MAX, &CancelToken::never())
            .unwrap()
    }

    fn slot(index: usize) -> Slot {
        Slot::new(index).unwrap()
    }

    fn compiled(parts: &[Part], served: Holders) -> VocabularyMatcher {
        let chosen = || {
            parts
                .iter()
                .enumerate()
                .filter(move |(index, _)| served.contains(slot(*index)))
                .map(|(_, part)| part)
        };
        // The table holds a name two parts list once, so the compile counts
        // it once too.
        let mut listed = HashSet::new();
        let terms: Vec<Term> = chosen()
            .flat_map(|part| part.terms.clone())
            .filter(|term| listed.insert((term.canonical.clone(), term.priority)))
            .collect();
        let paths: Vec<&str> = chosen().flat_map(|part| part.paths.clone()).collect();
        VocabularyMatcher::compile_paths_within(
            &terms,
            &paths,
            personal(),
            usize::MAX,
            &CancelToken::never(),
        )
        .unwrap()
    }

    fn sayings() -> Vec<String> {
        let mut said: Vec<String> = NAMES
            .iter()
            .flat_map(|name| super::matching_forms(name))
            .collect();
        said.extend(said.clone().iter().map(|form| form.replace("aria", "arya")));
        said.extend(said.clone().iter().map(|form| format!("open {form} now")));
        said.extend(
            PATHS
                .iter()
                .map(|path| format!("cd {path} forward slash main")),
        );
        said
    }

    fn assert_same(view: &VocabularyMatcher, expected: &VocabularyMatcher, context: &str) {
        for said in sayings() {
            assert_eq!(
                view.correct(&said),
                expected.correct(&said),
                "{context}: {said:?}"
            );
            let words: Vec<&str> = said.split(' ').collect();
            let streamed = |matcher: &VocabularyMatcher| {
                let mut corrector = SegmentCorrector::new(matcher);
                let typed: Vec<Option<String>> = words
                    .iter()
                    .map(|word| corrector.push(word, None).map(|typed| typed.text))
                    .collect();
                (typed, corrector.finish().text)
            };
            assert_eq!(
                streamed(view),
                streamed(expected),
                "{context}: {said:?} a word at a time"
            );
            for end in 1..=words.len() {
                let prefix = words[..end].join(" ");
                assert_eq!(
                    view.ends_inside_a_term(&prefix),
                    expected.ends_inside_a_term(&prefix),
                    "{context}: waits after {prefix:?}"
                );
            }
        }
        for word in PATHS {
            assert_eq!(
                view.names_a_path(word),
                expected.names_a_path(word),
                "{context}: {word}"
            );
        }
        assert_eq!(
            view.term_count(),
            expected.term_count(),
            "{context}: term count"
        );
    }

    fn every_set(count: usize) -> impl Iterator<Item = Holders> {
        (0u64..1 << count).map(move |bits| {
            (0..count)
                .filter(|index| bits & (1 << index) != 0)
                .map(slot)
                .collect()
        })
    }

    /// For any set of parts, the shared table types exactly what a matcher
    /// built from those parts alone types, before and after a part changes.
    #[test]
    fn a_served_set_matches_as_its_parts_compiled_alone() {
        for seed in 1..=6 {
            let mut rng = Rng(seed);
            let mut parts: Vec<Part> = (0..4).map(|_| part(&mut rng)).collect();
            let table = parts
                .iter()
                .enumerate()
                .fold(NameTable::new(personal()), |table, (index, part)| {
                    holding(&table, index, &part.terms, &part.paths)
                });
            for served in every_set(parts.len()) {
                let context = format!("seed {seed}, {served:?}");
                assert_same(&table.matcher(served), &compiled(&parts, served), &context);
            }

            parts[1] = part(&mut rng);
            let table = holding(&table, 1, &parts[1].terms, &parts[1].paths);
            for served in every_set(parts.len()) {
                let context = format!("seed {seed} rescanned, {served:?}");
                assert_same(&table.matcher(served), &compiled(&parts, served), &context);
            }
        }
    }

    #[test]
    fn a_name_many_parts_list_is_stored_once() {
        let terms: Vec<Term> = (0..200)
            .map(|index| Term {
                canonical: format!("module-{index}.rs"),
                priority: 1,
            })
            .collect();
        let one = holding(&NameTable::new(PersonalRules::default()), 0, &terms, &[]);

        let many = (1..20).fold(one.clone(), |table, index| {
            holding(&table, index, &terms, &[])
        });

        // Each part beyond the first adds only its list of name ids.
        let added = many.estimated_bytes() - one.estimated_bytes();
        assert_eq!(added, 19 * terms.len() * size_of::<NameId>());
        assert_eq!(many.term_count(Holders::of(slot(7))), 200);
    }

    #[test]
    fn a_retired_slot_leaves_every_later_lookup_at_once() {
        let names = [term("beta_only.rs")];
        let table = holding(
            &NameTable::new(PersonalRules::default()),
            3,
            &names,
            &["beta"],
        );
        let held = table.matcher(Holders::of(slot(3)));

        let retired = table.retire(slot(3));

        let later = retired.matcher(Holders::of(slot(3)));
        assert_eq!(later.correct("beta underscore only dot rs"), None);
        assert!(!later.names_a_path("beta"));
        assert_eq!(
            held.correct("beta underscore only dot rs").as_deref(),
            Some("beta_only.rs")
        );
        assert!(retired.holds(slot(3)));
        assert_eq!(retired.estimated_bytes(), table.estimated_bytes());
    }

    #[test]
    fn clearing_a_retired_slot_frees_only_its_own_names() {
        let shared = term("main.rs");
        let own = term("beta_only.rs");
        let alpha = holding(
            &NameTable::new(PersonalRules::default()),
            0,
            std::slice::from_ref(&shared),
            &[],
        );
        let both = holding(&alpha, 1, &[shared, own], &["beta"]);

        let cleared = both
            .retire(slot(1))
            .cleared(slot(1), usize::MAX, &CancelToken::never())
            .unwrap();

        assert!(!cleared.holds(slot(1)));
        assert_eq!(cleared.estimated_bytes(), alpha.estimated_bytes());
        assert_eq!(
            cleared
                .matcher(Holders::of(slot(0)))
                .correct("main dot rs")
                .as_deref(),
            Some("main.rs")
        );
        assert_eq!(cleared.term_count(Holders::of(slot(0)).with(slot(1))), 1);
    }

    /// A shared table never drops a name's respellings for room: an update
    /// that can't fit them all fails, where a one-source compile gives them up.
    #[test]
    fn an_update_keeps_every_respelling_or_fails() {
        let names = [term("aria-kit")];
        let bare = holding(&NameTable::new(personal()), 0, &names, &[]);
        let without = holding(&NameTable::new(PersonalRules::default()), 0, &names, &[]);
        let room = without.fresh_bytes();
        assert!(bare.fresh_bytes() > room);

        let updated =
            NameTable::new(personal()).with_part(slot(0), &names, &[], room, &CancelToken::never());
        let compiled = VocabularyMatcher::compile_within(
            &names,
            personal(),
            room + size_of::<Core>(),
            &CancelToken::never(),
        )
        .unwrap();

        assert!(matches!(updated, Err(MatchError::TooLarge)));
        assert_eq!(
            bare.matcher(Holders::of(slot(0)))
                .correct("arya dash kit")
                .as_deref(),
            Some("aria-kit")
        );
        assert_eq!(
            compiled.correct("aria dash kit").as_deref(),
            Some("aria-kit")
        );
        assert_ne!(
            compiled.correct("arya dash kit").as_deref(),
            Some("aria-kit")
        );
    }

    #[test]
    fn clearing_a_slot_frees_what_it_holds_alone() {
        let shared = term("main.rs");
        let own = term("beta_only.rs");
        let alpha = holding(
            &NameTable::new(PersonalRules::default()),
            0,
            std::slice::from_ref(&shared),
            &["src"],
        );
        let both = holding(&alpha, 1, &[shared, own], &["src", "beta"]);

        let freed = both.estimated_bytes()
            - both
                .retire(slot(1))
                .cleared(slot(1), usize::MAX, &CancelToken::never())
                .unwrap()
                .estimated_bytes();

        assert_eq!(both.exclusive_bytes()[1], freed);
    }

    #[test]
    fn a_rebuild_leaves_retired_slots_out() {
        let names = [term("beta_only.rs")];
        let retired =
            holding(&NameTable::new(PersonalRules::default()), 2, &names, &[]).retire(slot(2));

        let (rebuilt, _) = retired
            .rebuilt(personal(), &[slot(2)], usize::MAX, &CancelToken::never())
            .unwrap();

        assert!(retired.holds(slot(2)));
        assert!(!rebuilt.holds(slot(2)));
    }

    /// A table whose `parts` slots each hold `count` names sharing a first
    /// word, under rules with no respellings, so a rebuild needs only its
    /// names.
    fn sharing_parts(parts: usize, count: usize) -> NameTable {
        (0..parts).fold(NameTable::default(), |table, part| {
            let names: Vec<Term> = (0..count)
                .map(|index| Term {
                    canonical: format!("aria-part{part}-name{index}"),
                    priority: 1,
                })
                .collect();
            holding(&table, part, &names, &[])
        })
    }

    /// A rebuild counts what it keeps, not a copy per part, so a table
    /// rebuilds within its own size.
    #[test]
    fn a_rebuild_fits_within_the_size_it_builds() {
        let table = sharing_parts(8, 40);
        let order: Vec<Slot> = (0..8).map(slot).collect();
        let (whole, _) = table
            .rebuilt(
                PersonalRules::default(),
                &order,
                usize::MAX,
                &CancelToken::never(),
            )
            .unwrap();

        let (rebuilt, left) = table
            .rebuilt(
                PersonalRules::default(),
                &order,
                whole.estimated_bytes(),
                &CancelToken::never(),
            )
            .unwrap();

        assert!(left.is_empty());
        assert_eq!(rebuilt.live(), whole.live());
    }

    /// A rebuild without room for every slot keeps the slots in `order`
    /// that fit, and leaves out the rest.
    #[test]
    fn a_rebuild_without_room_leaves_out_the_last_slots() {
        let table = sharing_parts(4, 40);
        let order = [slot(2), slot(0), slot(3), slot(1)];
        let (first_two, _) = table
            .rebuilt(
                PersonalRules::default(),
                &order[..2],
                usize::MAX,
                &CancelToken::never(),
            )
            .unwrap();

        let (rebuilt, left) = table
            .rebuilt(
                PersonalRules::default(),
                &order,
                first_two.estimated_bytes(),
                &CancelToken::never(),
            )
            .unwrap();

        assert_eq!(left, [slot(3), slot(1)]);
        assert_eq!(rebuilt.live(), Holders::of(slot(2)).with(slot(0)));
        assert_eq!(rebuilt.term_count(Holders::of(slot(2))), 40);
    }

    /// A recent slot too large for the room doesn't take the smaller ones
    /// after it out with it.
    #[test]
    fn a_rebuild_keeps_a_later_slot_that_fits_after_one_that_does_not() {
        let big: Vec<Term> = (0..2_000)
            .map(|index| term(&format!("aria-big{index}")))
            .collect();
        let table = holding(
            &holding(&NameTable::default(), 0, &big, &[]),
            1,
            &[term("tiny.rs")],
            &[],
        );
        let (tiny_only, _) = table
            .rebuilt(
                PersonalRules::default(),
                &[slot(1)],
                usize::MAX,
                &CancelToken::never(),
            )
            .unwrap();

        let (rebuilt, left) = table
            .rebuilt(
                PersonalRules::default(),
                &[slot(0), slot(1)],
                tiny_only.estimated_bytes(),
                &CancelToken::never(),
            )
            .unwrap();

        assert_eq!(left, [slot(0)]);
        assert_eq!(rebuilt.live(), Holders::of(slot(1)));
    }

    /// Without room for the respellings, a rebuild leaves out only the slots
    /// whose names hold a symbol.
    #[test]
    fn a_rebuild_without_room_for_respellings_keeps_the_slots_without_symbols() {
        let pairs: Vec<(String, String)> = (0..2_000)
            .map(|index| (format!("spoken{index}"), format!("written{index}")))
            .collect();
        let rules = PersonalRules::new(Vec::new(), pairs);
        let table = holding(
            &holding(&NameTable::default(), 0, &[term("aria-kit")], &[]),
            1,
            &[term("Adzviser")],
            &[],
        );
        let (plain_only, _) = table
            .rebuilt(rules.clone(), &[slot(1)], usize::MAX, &CancelToken::never())
            .unwrap();

        let (rebuilt, left) = table
            .rebuilt(
                rules,
                &[slot(0), slot(1)],
                plain_only.estimated_bytes(),
                &CancelToken::never(),
            )
            .unwrap();

        assert_eq!(left, [slot(0)]);
        assert_eq!(rebuilt.live(), Holders::of(slot(1)));
    }

    #[test]
    fn a_cancelled_update_changes_nothing() {
        let table = NameTable::new(PersonalRules::default());
        let cancel = CancelToken::new();
        cancel.cancel();
        let names = [term("main.rs")];

        let result = table.with_part(slot(0), &names, &[], usize::MAX, &cancel);

        assert!(matches!(result, Err(MatchError::Cancelled)));
        assert!(!table.holds(slot(0)));
    }

    #[test]
    fn a_rebuild_under_new_rules_keeps_each_slot_and_respells_by_them() {
        let names = [term("aria-kit")];
        let table = holding(
            &NameTable::new(PersonalRules::default()),
            5,
            &names,
            &["crates"],
        );

        let (rebuilt, _) = table
            .rebuilt(personal(), &[slot(5)], usize::MAX, &CancelToken::never())
            .unwrap();

        let matcher = rebuilt.matcher(Holders::of(slot(5)));
        assert_eq!(
            matcher.correct("arya dash kit").as_deref(),
            Some("aria-kit")
        );
        assert!(matcher.names_a_path("crates"));
        assert_eq!(rebuilt.live(), Holders::of(slot(5)));
        assert_eq!(
            table.matcher(Holders::of(slot(5))).correct("arya dash kit"),
            None
        );
    }
}
