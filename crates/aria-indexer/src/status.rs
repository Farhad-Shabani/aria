use std::path::PathBuf;

use super::Completeness;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Project vocabulary is off, or no folder is chosen.
    Disabled,
    Folder {
        project_root: Option<PathBuf>,
        /// The list dictation uses now. Absent before the first scan, and
        /// after eviction or a forget.
        list: Option<List>,
        activity: Activity,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct List {
    pub terms: usize,
    /// Names that passed the keep rules, before the cap left `terms`.
    pub found: usize,
    pub completeness: Completeness,
    /// Personal rules changed after it was compiled.
    pub is_stale: bool,
    /// A group's parts, `None` for a repo.
    pub parts: Option<Parts>,
}

/// How many of a group's parts have names ready: its own names and each
/// member repo's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Parts {
    pub ready: usize,
    pub total: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Idle,
    Refreshing,
    Failed(Failure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The last refresh exceeded a resource limit.
    Limit,
    Refresh,
    /// The list was dropped to free memory.
    Evicted,
}
