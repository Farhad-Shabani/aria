use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aria_kit::cancel::{CancelToken, Deadline};
use aria_kit::transcription::layer::vocabulary::{
    MatchError, NameTable, PersonalRules, Slot, VocabularyMatcher,
};
use aria_platform::volume::Mounts;
use aria_primitives::error_chain;
use aria_primitives::thread::lower_scheduling_class;

use super::memory::Memory;
use super::personal::{Pairs, PersonalError, PersonalSources, SourcesStamp};
use super::{
    Command, DictionaryState, Entry, Error, LIVE_BYTES, MAX_PERSONAL_RETRY, MAX_PROJECTS,
    PERSONAL_RETRY, PublishStats, Published, REFRESH_BUDGET, REFRESH_INTERVAL, Removed, Requester,
    Runtime, SCAN_BUDGET, SOURCES_POLL, SlotUse, TABLE_BUDGET, fits,
};
use crate::collection::Collector;
use crate::names::ProjectNames;
use crate::project::ProjectRoot;
use crate::scan::Coverage;
use crate::status::Failure;

const SLOW_SCAN_MS: u64 = 250;

#[derive(Clone, Copy)]
enum Room {
    Within(usize),
    /// An update evicted these names to make room for itself. They clear
    /// even past the budget.
    Any,
}

pub struct Worker<C: Collector> {
    pub(super) collector: C,
    pub(super) runtime: Arc<Runtime>,
    pub(super) requests: mpsc::Receiver<Command>,
    pub(super) wake: mpsc::Receiver<()>,
    pub(super) sources: PersonalSources,
    pub(super) personal: PersonalRules,
    /// The sources `personal` was read from.
    pub(super) stamp: Option<SourcesStamp>,
    pub(super) next_poll: Instant,
    /// When the personal rules are read again after a failure no save
    /// fixes.
    pub(super) retry: Option<Retry>,
}

#[derive(Clone, Copy)]
pub(super) struct Retry {
    pub(super) at: Instant,
    pub(super) wait: Duration,
}

impl Retry {
    fn after(last: Option<Self>) -> Self {
        let wait = last.map_or(PERSONAL_RETRY, |last| {
            (last.wait * 2).min(MAX_PERSONAL_RETRY)
        });
        Self {
            at: Instant::now() + wait,
            wait,
        }
    }
}

/// A panic fails only that job, and the worker serves the next.
fn contained<T>(job: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).unwrap_or_else(|_| {
        tracing::error!("vocabulary job panicked");
        Err(Error::Unavailable(None))
    })
}

/// Dropping it stops the worker and waits for it.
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

/// A job its deadline cancelled fails as out of time. One that finished
/// keeps its result, however late, so its work is not thrown away.
pub(super) fn within_budget<T>(result: Result<T, Error>, deadline: Deadline) -> Result<T, Error> {
    match result {
        Err(Error::Cancelled) if deadline.expired() => Err(Error::OutOfTime),
        result => result,
    }
}

impl<C: Collector> Worker<C> {
    pub fn initialize_personal(&mut self) -> Result<(), Error> {
        self.refresh_personal()
    }

    /// Runs the worker on its own thread until the returned handle drops.
    /// On Apple platforms it runs below the default class. A press's decode
    /// then gets the CPU first, and the worker never has to pause for one.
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
        // queued scan or the next sources check wakes it.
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
            if let Some(command) = self.runtime.take_queued() {
                deferred.push_back(command);
            }
            if self.rebuild_stale_table() {
                caught_up = false;
                continue;
            }
            let Some(command) = deferred.pop_front() else {
                caught_up = !self.clear_retired();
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
            let deadline = Deadline::after(if root.is_some() {
                REFRESH_BUDGET
            } else {
                TABLE_BUDGET
            });
            let result = contained(|| match root.as_ref() {
                Some(root) => {
                    let token = self.control(Arc::clone(&cancel), deadline);
                    self.refresh_project(root, Deadline::after(SCAN_BUDGET), &cancel, &token)
                }
                None => self.refresh_personal(),
            });
            let result = within_budget(result, deadline).or_else(|error| match error {
                Error::Cancelled => self.runtime.halted(&cancel).and(Err(Error::Cancelled)),
                error => Err(error),
            });
            self.conclude(root.as_ref(), &cancel, result, requester);
        }
    }

    pub(super) fn control(&self, cancel: Arc<AtomicBool>, deadline: Deadline) -> CancelToken {
        let runtime = Arc::clone(&self.runtime);
        CancelToken::from_fn(move || {
            cancel.load(Ordering::Acquire)
                || runtime.stopping.load(Ordering::Acquire)
                || deadline.expired()
        })
    }

    /// Picks up a save to a personal source, from an editor, the CLI or
    /// anything else, at most once per `SOURCES_POLL`.
    fn follow_sources(&mut self) {
        if Instant::now() < self.next_poll {
            return;
        }
        self.next_poll = Instant::now() + SOURCES_POLL;
        self.check_sources();
    }

    /// Reads only the sources' stamps, never a file.
    pub(super) fn check_sources(&self) {
        let retry_due = self.retry.is_some_and(|retry| Instant::now() >= retry.at);
        // A save can share a running job's queue entry or find the queue full.
        let changed = matches!(self.runtime.registry().dictionary, DictionaryState::Changed);
        if changed || retry_due || self.stamp.as_ref() != Some(&self.sources.stamp()) {
            self.runtime.rebuild_personal();
        }
    }

    /// A failed rebuild still records the sources' stamp, so the poll waits
    /// for the next save rather than failing on every poll. Pairs left out,
    /// and rules that found no room, are read again on their own, since no
    /// save may come to bring them back.
    pub(super) fn refresh_personal(&mut self) -> Result<(), Error> {
        self.runtime
            .registry()
            .set_dictionary(DictionaryState::Unconfirmed);
        let stamp = self.sources.stamp();
        let result = self.compile_personal();
        self.stamp = Some(stamp);
        if result.is_ok() {
            let mut registry = self.runtime.registry();
            if matches!(registry.dictionary, DictionaryState::Unconfirmed) {
                registry.set_dictionary(DictionaryState::Current);
            }
        }
        self.retry = match result {
            Ok(Pairs::LeftOut) | Err(Error::TooLarge | Error::OutOfTime) => {
                Some(Retry::after(self.retry))
            }
            _ => None,
        };
        result.map(drop)
    }

    /// Publishes new personal rules and the table rebuilt under them
    /// together. A rebuild that fails leaves the table to the next
    /// turn, and presses use personal words until it is rebuilt.
    fn compile_personal(&mut self) -> Result<Pairs, Error> {
        let cancel = self.control(Arc::new(AtomicBool::new(false)), Deadline::never());
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let (rules, pairs) = self.sources.rules(&cancel).map_err(|error| match error {
            PersonalError::Rules(MatchError::Cancelled) => Error::Cancelled,
            error => Error::unavailable(error),
        })?;
        if rules == self.personal {
            return Ok(pairs);
        }
        let matcher = Arc::new(VocabularyMatcher::compile_with(
            &[],
            rules.clone(),
            &cancel,
        )?);
        let (base, order, room) = {
            let mut registry = self.runtime.registry();
            let adding = registry.memory.added_by(&matcher) + rules.estimated_bytes();
            let releasing = Memory::freed_by(&registry.personal) + registry.rules_freed(true);
            let room = registry.rebuild_room(adding, releasing);
            (registry.table.clone(), registry.by_recent_use(), room)
        };
        let rebuilt = self.rebuild(&base, &rules, &order, room);
        let mut removed = Removed::default();
        let mut registry = self.runtime.registry();
        let rebuilt = match rebuilt {
            Ok(rebuilt) if base.watch().watches(&registry.table) => Some(rebuilt),
            Ok(_) => None,
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(error) => {
                registry.rebuild_failed = Some(Instant::now());
                tracing::warn!(
                    error = %error_chain(&error),
                    "vocabulary names not rebuilt under new rules; presses use personal words"
                );
                None
            }
        };
        let next = rebuilt.as_ref().map(|(table, _)| table);
        let (gained, freed) = match next {
            Some(table) => registry.table_change(Some(table)),
            None => (0, 0),
        };
        let bytes = registry.memory.added_by(&matcher) + rules.estimated_bytes() + gained;
        let releasing =
            Memory::freed_by(&registry.personal) + registry.rules_freed(next.is_some()) + freed;
        let (evicted, made_room) = match registry.make_room_for(bytes, releasing, &[]) {
            Ok(made) => made,
            Err(error) => {
                // A table is slow to free, so it drops once the lock is let go.
                removed._tables.extend(rebuilt.map(|(table, _)| table));
                return Err(error);
            }
        };
        let revision = registry.personal_revision;
        registry
            .memory
            .replace_rules(revision, rules.estimated_bytes());
        registry.personal_revision = revision.wrapping_add(1);
        let revision = registry.personal_revision;
        registry.memory.track(&matcher, revision);
        let retired = std::mem::replace(&mut registry.personal, matcher);
        if let Some((table, left_out)) = rebuilt {
            registry.publish_rebuilt(table, &left_out, &mut removed);
        }
        drop(registry);
        drop(retired);
        drop(removed);
        drop(made_room);
        self.personal = rules;
        self.clear_evicted(&evicted);
        Ok(pairs)
    }

    /// Returns the rebuilt table and the slots that didn't fit.
    fn rebuild(
        &self,
        base: &NameTable,
        rules: &PersonalRules,
        order: &[Slot],
        room: usize,
    ) -> Result<(NameTable, Vec<Slot>), Error> {
        let deadline = Deadline::after(TABLE_BUDGET);
        let token = self.control(Arc::new(AtomicBool::new(false)), deadline);
        contained(|| {
            within_budget(
                base.rebuilt(rules.clone(), order, room, &token)
                    .map_err(Error::from),
                deadline,
            )
        })
    }

    /// Rebuilds the table under the personal rules when it was built under
    /// older ones, from the names it already has. It runs before any scan,
    /// since names added meanwhile would mix two revisions. `false` when it
    /// had nothing to do.
    pub(super) fn rebuild_stale_table(&self) -> bool {
        let (base, revision, order, room) = {
            let mut registry = self.runtime.registry();
            if registry.table_revision == registry.personal_revision
                || registry
                    .rebuild_failed
                    .is_some_and(|at| at.elapsed() < REFRESH_INTERVAL)
            {
                return false;
            }
            let room = registry.rebuild_room(0, 0);
            let order = registry.by_recent_use();
            (
                registry.table.clone(),
                registry.personal_revision,
                order,
                room,
            )
        };
        let result = self.rebuild(&base, &self.personal, &order, room);
        let mut removed = Removed::default();
        let mut registry = self.runtime.registry();
        let published = match result {
            Ok((table, left_out))
                if base.watch().watches(&registry.table)
                    && registry.personal_revision == revision =>
            {
                // A press may have taken the table since the room was set.
                let (gained, freed) = registry.table_change(Some(&table));
                let made = registry.make_room_for(gained, freed, &[]);
                match &made {
                    Ok(_) => registry.publish_rebuilt(table, &left_out, &mut removed),
                    // A table is slow to free, so it drops once the lock is let go.
                    Err(_) => removed._tables.push(table),
                }
                made
            }
            // A forget or new rules came meanwhile, so the next turn rebuilds.
            Ok(_) | Err(Error::Cancelled) => Ok((Vec::new(), Removed::default())),
            Err(error) => Err(error),
        };
        if published.is_err() {
            registry.rebuild_failed = Some(Instant::now());
        }
        drop(registry);
        drop(removed);
        match published {
            Ok((evicted, made_room)) => {
                drop(made_room);
                self.clear_evicted(&evicted);
            }
            Err(error) => tracing::warn!(
                error = %error_chain(&error),
                "vocabulary names not rebuilt under new rules; presses use personal words"
            ),
        }
        true
    }

    /// Clears one retired slot's names from the table, so the slot can go
    /// to another project. `false` when it didn't try.
    pub(super) fn clear_retired(&self) -> bool {
        let (base, slot, room) = {
            let mut registry = self.runtime.registry();
            // A rebuild under new rules leaves retired slots out anyway.
            if registry.table_revision != registry.personal_revision
                || registry
                    .clear_failed
                    .is_some_and(|at| at.elapsed() < REFRESH_INTERVAL)
            {
                return false;
            }
            let Some(slot) =
                Slot::all().find(|slot| registry.slots[slot.index()] == SlotUse::Retired)
            else {
                return false;
            };
            // Clearing drops no project, so it has only the room left now.
            let room = LIVE_BYTES.saturating_sub(registry.used());
            (registry.table.clone(), slot, room)
        };
        match self.clear(slot, &base, Room::Within(room)) {
            Ok(()) | Err(Error::Cancelled) => {}
            Err(error) => {
                self.runtime.registry().clear_failed = Some(Instant::now());
                tracing::warn!(
                    error = %error_chain(&error),
                    "vocabulary names not cleared; they stay counted"
                );
            }
        }
        true
    }

    pub(super) fn clear_evicted(&self, slots: &[Slot]) {
        for &slot in slots {
            let base = self.runtime.registry().table.clone();
            if let Err(error) = self.clear(slot, &base, Room::Any)
                && !matches!(error, Error::Cancelled)
            {
                tracing::warn!(
                    error = %error_chain(&error),
                    "vocabulary names not cleared; the worker clears them later"
                );
            }
        }
    }

    /// Clears `slot`'s names from `base`, a copy of the table, without
    /// holding the lock. A table that changed meanwhile keeps the slot for
    /// a later turn.
    fn clear(&self, slot: Slot, base: &NameTable, room: Room) -> Result<(), Error> {
        let limit = match room {
            Room::Within(bytes) => bytes,
            Room::Any => usize::MAX,
        };
        let deadline = Deadline::after(TABLE_BUDGET);
        let token = self.control(Arc::new(AtomicBool::new(false)), deadline);
        let result = contained(|| {
            within_budget(
                base.cleared(slot, limit, &token).map_err(Error::from),
                deadline,
            )
        });
        let mut removed = Removed::default();
        let mut registry = self.runtime.registry();
        let cleared = match result {
            Ok(table) if base.watch().watches(&registry.table) => {
                let fits = match room {
                    Room::Within(_) => {
                        let (gained, freed) = registry.table_change(Some(&table));
                        fits(registry.used().saturating_sub(freed), gained)
                    }
                    Room::Any => true,
                };
                if fits {
                    let table = registry.rebased(table, None);
                    registry.install(table, &mut removed);
                    Ok(())
                } else {
                    removed._tables.push(table);
                    Err(Error::TooLarge)
                }
            }
            Ok(_) => Ok(()),
            Err(error) => Err(error),
        };
        drop(registry);
        drop(removed);
        cleared
    }

    /// Walks `root` until `scan`, then publishes its names. `token` ends the
    /// job, and a cancelled one publishes nothing.
    pub(super) fn refresh_project(
        &mut self,
        root: &ProjectRoot,
        scan: Deadline,
        cancel: &AtomicBool,
        token: &CancelToken,
    ) -> Result<(), Error> {
        self.runtime.halted(cancel)?;
        let mounts = Mounts::load().map_err(Error::unavailable)?;
        if root.is_gone(&mounts).map_err(Error::unavailable)? {
            self.runtime.drop_gone(root);
            return Ok(());
        }
        if !self.runtime.persistent {
            return Ok(());
        }
        let scan_started = Instant::now();
        let (names, coverage) =
            match ProjectNames::scan(root, &mounts, &mut self.collector, scan, token) {
                Ok(scanned) => scanned,
                // Only the root itself says whether it's gone. One that can't be
                // read for now keeps its names, and the failure is reported.
                Err(error) => {
                    if root.is_gone(&mounts).map_err(Error::unavailable)? {
                        self.runtime.drop_gone(root);
                        return Ok(());
                    }
                    return Err(error.into());
                }
            };
        let scan_ms = u64::try_from(scan_started.elapsed().as_millis()).unwrap_or(u64::MAX);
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
        // Names go in only under the rules the table was built with.
        self.rebuild_stale_table();
        let plan = self.runtime.registry().plan(root, &names)?;
        let (built, build_ms) = match &plan.base {
            None => (None, 0),
            Some(base) => {
                let build_started = Instant::now();
                let mut table = base.clone();
                for &slot in &plan.clear {
                    table = table.cleared(slot, plan.room, token)?;
                }
                let built = names.added_to(&table, plan.slot, plan.room, token)?;
                let build_ms =
                    u64::try_from(build_started.elapsed().as_millis()).unwrap_or(u64::MAX);
                (Some(built), build_ms)
            }
        };
        let found = names.found();
        let terms = names.terms();
        let boost_phrases = names.boost_phrases().len();
        let rebuilt = built.is_some();
        let Published { evicted, stats } =
            self.runtime.publish(root, names, built, &plan, cancel)?;
        log_scan_completed(
            scan_ms,
            build_ms,
            &coverage,
            found,
            terms,
            boost_phrases,
            rebuilt,
            stats,
        );
        self.clear_evicted(&evicted);
        Ok(())
    }

    /// A handler that asked logs its own failure, so only a background
    /// refresh's, or one whose requester left, is logged here. The reply
    /// reports the project as the job left it.
    pub(super) fn conclude(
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
    pub(super) fn finished(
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
            if let Some(root) = root {
                // A root dropped as gone keeps no mark, so a press at its new
                // path scans it at once.
                let dropped = result.is_ok()
                    && !registry.entries.contains_key(root)
                    && self.runtime.persistent;
                if dropped {
                    registry.last_attempt.remove(root);
                } else {
                    if registry.last_attempt.len() >= MAX_PROJECTS
                        && !registry.last_attempt.contains_key(root)
                        && let Some(oldest) = registry
                            .last_attempt
                            .iter()
                            .min_by_key(|(_, at)| **at)
                            .map(|(root, _)| root.clone())
                    {
                        registry.last_attempt.remove(&oldest);
                    }
                    registry.last_attempt.insert(root.clone(), Instant::now());
                }
            }
            if let Err(error) = result
                && let Some(root) = root
            {
                let failure = Failure::from(error);
                if let Some(entry) = registry.entries.get_mut(root) {
                    entry.failure = Some(failure);
                } else if registry.make_room_for_failure(&mut evicted) {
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

#[allow(clippy::too_many_arguments)]
fn log_scan_completed(
    scan_ms: u64,
    build_ms: u64,
    coverage: &Coverage,
    found: usize,
    terms: usize,
    boost_phrases: usize,
    rebuilt: bool,
    stats: PublishStats,
) {
    let notable = rebuilt
        || stats.evictions > 0
        || coverage.completeness.is_partial()
        || scan_ms >= SLOW_SCAN_MS;
    if notable {
        tracing::info!(
            scan_ms,
            build_ms,
            entries = coverage.entries,
            content_files = coverage.content_files,
            content_bytes = coverage.content_bytes,
            found,
            terms,
            boost_phrases,
            completeness = coverage.completeness.as_str(),
            rebuilt,
            table_bytes = stats.table_bytes,
            live_bytes = stats.live_bytes,
            projects = stats.projects,
            evictions = stats.evictions,
            "vocabulary scan completed"
        );
    } else {
        tracing::debug!(
            scan_ms,
            build_ms,
            entries = coverage.entries,
            content_files = coverage.content_files,
            content_bytes = coverage.content_bytes,
            found,
            terms,
            boost_phrases,
            completeness = coverage.completeness.as_str(),
            rebuilt,
            table_bytes = stats.table_bytes,
            live_bytes = stats.live_bytes,
            projects = stats.projects,
            evictions = stats.evictions,
            "vocabulary scan completed"
        );
    }
}
