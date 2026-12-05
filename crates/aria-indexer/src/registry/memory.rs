use std::collections::HashMap;
use std::sync::{Arc, Weak};

use aria_kit::transcription::layer::vocabulary::{Holders, NameTable, TableWatch};

use crate::VocabularyMatcher;
use crate::names::Lists;

/// What `LIVE_BYTES` counts beside the current table: the personal rules,
/// every personal-only matcher, older tables and rules a press still holds,
/// and every list. Each is counted once, however many hold it.
pub(super) struct Memory {
    /// The current personal rules, which the table and every matcher built
    /// under them share.
    pub(super) rules: usize,
    /// Each personal-only matcher, its bytes, and its rules' revision.
    pub(super) matchers: Vec<(Weak<VocabularyMatcher>, usize, u64)>,
    /// Older revisions' rules, counted while something built under them
    /// lives.
    pub(super) older_rules: HashMap<u64, usize>,
    /// Older tables a press may still hold, oldest first, and the personal
    /// rules revision each was built under.
    pub(super) older_tables: Vec<(TableWatch, u64)>,
    /// Matchers handed out from older tables, and the slots each served.
    pub(super) older_views: Vec<(Weak<VocabularyMatcher>, Holders)>,
    /// Counted apart from the table, since a status may still hold a list a
    /// rescan replaced.
    pub(super) lists: Vec<(Weak<Lists>, usize)>,
}

impl Memory {
    pub(super) fn new(rules: usize) -> Self {
        Self {
            rules,
            matchers: Vec::new(),
            older_rules: HashMap::new(),
            older_tables: Vec::new(),
            older_views: Vec::new(),
            lists: Vec::new(),
        }
    }

    /// Counts `matcher`, built under rules `revision`, once, however many
    /// hold it.
    pub(super) fn track(&mut self, matcher: &Arc<VocabularyMatcher>, revision: u64) {
        self.matchers
            .retain(|(snapshot, _, _)| snapshot.strong_count() != 0);
        let snapshot = Arc::downgrade(matcher);
        if !self
            .matchers
            .iter()
            .any(|(live, _, _)| live.ptr_eq(&snapshot))
        {
            self.matchers
                .push((snapshot, matcher.estimated_bytes(), revision));
        }
    }

    /// Counts `lists` once, however many entries hold them.
    pub(super) fn track_lists(&mut self, lists: &Arc<Lists>) {
        self.lists.retain(|(lists, _)| lists.strong_count() != 0);
        if self.added_by_lists(lists) != 0 {
            self.lists
                .push((Arc::downgrade(lists), lists.estimated_bytes()));
        }
    }

    /// Keeps counting `old`, built under rules `revision`, while a press
    /// holds it after `table` replaces it.
    pub(super) fn replaced(&mut self, old: &NameTable, table: &NameTable, revision: u64) {
        if !old.watch().watches(table) {
            self.older_tables.push((old.watch(), revision));
        }
    }

    /// Keeps counting the rules of `revision` while something built under
    /// them lives, and counts `rules` bytes as the current ones.
    pub(super) fn replace_rules(&mut self, revision: u64, rules: usize) {
        let older = std::mem::replace(&mut self.rules, rules);
        self.older_rules.insert(revision, older);
    }

    /// Watches `view`, a matcher of a table being replaced, while a press
    /// holds it.
    pub(super) fn watch_view(&mut self, view: &Arc<VocabularyMatcher>, served: Holders) {
        self.older_views
            .retain(|(view, _)| view.strong_count() != 0);
        self.older_views.push((Arc::downgrade(view), served));
    }

    /// The slots a press on an older table still serves.
    pub(super) fn held_before(&self) -> Holders {
        self.older_views
            .iter()
            .filter(|(view, _)| view.strong_count() != 0)
            .fold(Holders::NONE, |held, (_, served)| held.union(*served))
    }

    /// What `LIVE_BYTES` counts with `table` current, built under rules
    /// `revision`.
    pub(super) fn used(&mut self, table: &NameTable, revision: u64) -> usize {
        self.matchers
            .retain(|(snapshot, _, _)| snapshot.strong_count() != 0);
        self.lists.retain(|(lists, _)| lists.strong_count() != 0);
        self.older_tables.retain(|(table, _)| table.is_alive());
        let (matchers, older) = (&self.matchers, &self.older_tables);
        self.older_rules.retain(|built, _| {
            *built == revision
                || matchers.iter().any(|(_, _, of)| of == built)
                || older.iter().any(|(_, of)| of == built)
        });
        self.rules
            + self.tables(table)
            + self
                .matchers
                .iter()
                .map(|(_, bytes, _)| bytes)
                .sum::<usize>()
            + self.older_rules.values().sum::<usize>()
            + self.lists.iter().map(|(_, bytes)| bytes).sum::<usize>()
    }

    /// What `used()` counts for the tables with `table` current: it, and
    /// what the older ones still alive keep beyond it.
    pub(super) fn tables(&self, table: &NameTable) -> usize {
        table.estimated_bytes() + table.older_bytes(self.older())
    }

    /// What `used()` would count for the tables once `next` replaces
    /// `table`. Only a press keeps the replaced table, so it counts only
    /// while `kept`. With no `next`, what the older tables alone keep.
    pub(super) fn tables_after(
        &self,
        table: &NameTable,
        next: Option<&NameTable>,
        kept: bool,
    ) -> usize {
        let replaced = table.watch();
        let older = kept.then_some(&replaced).into_iter().chain(self.older());
        match next {
            Some(next) => next.estimated_bytes() + next.older_bytes(older),
            None => NameTable::default().older_bytes(older),
        }
    }

    /// Whether anything built under the rules of `revision` lives, besides
    /// `personal` and the current table.
    pub(super) fn holds_rules(&self, revision: u64, personal: &Arc<VocabularyMatcher>) -> bool {
        let personal = Arc::downgrade(personal);
        self.matchers.iter().any(|(matcher, _, built)| {
            *built == revision && matcher.strong_count() != 0 && !matcher.ptr_eq(&personal)
        }) || self
            .older_tables
            .iter()
            .any(|(table, built)| *built == revision && table.is_alive())
    }

    fn older(&self) -> impl Iterator<Item = &TableWatch> {
        self.older_tables.iter().map(|(table, _)| table)
    }

    /// The bytes `matcher` adds once published: none when it is counted
    /// already.
    pub(super) fn added_by(&self, matcher: &Arc<VocabularyMatcher>) -> usize {
        let held = Arc::downgrade(matcher);
        if self.matchers.iter().any(|(live, _, _)| live.ptr_eq(&held)) {
            0
        } else {
            matcher.estimated_bytes()
        }
    }

    /// The bytes `lists` add once published: none when an entry already
    /// holds them.
    pub(super) fn added_by_lists(&self, lists: &Arc<Lists>) -> usize {
        let held = Arc::downgrade(lists);
        if self.lists.iter().any(|(live, _)| live.ptr_eq(&held)) {
            0
        } else {
            lists.estimated_bytes()
        }
    }

    /// The bytes freeing `matcher` would give back: none while a press, or
    /// anything else, holds it besides the registry.
    pub(super) fn freed_by(matcher: &Arc<VocabularyMatcher>) -> usize {
        if Arc::strong_count(matcher) == 1 {
            matcher.estimated_bytes()
        } else {
            0
        }
    }

    /// The bytes freeing `lists` would give back: none while something else
    /// holds them too.
    pub(super) fn freed_lists(lists: &Arc<Lists>) -> usize {
        if Arc::strong_count(lists) == 1 {
            lists.estimated_bytes()
        } else {
            0
        }
    }
}
