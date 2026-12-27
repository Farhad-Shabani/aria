use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;

use super::project::{self, Identity};

pub(crate) const MAX_TERMS: usize = 100_000;
/// The most names a list may have found: a group's own and each member's,
/// each part counting at most `MAX_TERMS`.
pub const MAX_FOUND: usize = project::MAX_PARTS * MAX_TERMS;
pub(crate) const MAX_CANDIDATES: usize = 128;
pub(crate) const SELECTED_TERMS: usize = 2048;
/// The most names one list may hold: every part's, each at most
/// `SELECTED_TERMS`.
pub const MAX_LISTED: usize = project::MAX_PARTS * SELECTED_TERMS;
pub(crate) const MAX_SOURCE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SourceKind {
    DirectoryName,
    FileName,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub canonical: String,
    pub span: Range<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub relative_path: PathBuf,
    pub kind: SourceKind,
    pub candidates: Vec<Candidate>,
}

pub struct Discovery {
    pub root: PathBuf,
    /// Which folder the walk read at `root`, so a caller can tell it from
    /// one that replaced it.
    pub(crate) identity: Identity,
    pub sources: Vec<Source>,
    /// The name of every folder the walk reached that can be a path name,
    /// at its shallowest depth, whether or not the name is a term.
    pub folders: HashMap<String, usize>,
    /// Highest priority first.
    pub content_terms: Vec<String>,
    pub coverage: Coverage,
}

#[derive(Default, Debug)]
pub struct Coverage {
    pub entries: usize,
    pub hidden: usize,
    pub symlinks: usize,
    pub unsupported: usize,
    pub ignore_bytes: usize,
    pub content_files: usize,
    pub content_bytes: usize,
    /// Nested repos the walk skipped: folders holding a `.git` folder or
    /// file, as a vendored repo, a linked worktree or a submodule.
    pub repos: usize,
    /// Folders the walk skipped because no project takes them in: the home
    /// folder and volume roots.
    pub forbidden: usize,
    pub unreadable: usize,
    pub completeness: Completeness,
}

/// How much of the selected folder a scan listed. Ordered from most to least
/// complete.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Completeness {
    #[default]
    Whole,
    /// A limit, or a folder it could not read, left names out.
    Partial,
    /// The deadline passed, so a later scan of the same folder may find more.
    OutOfTime,
}

impl Completeness {
    pub fn is_partial(self) -> bool {
        self != Self::Whole
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Whole => "whole",
            Self::Partial => "partial",
            Self::OutOfTime => "out_of_time",
        }
    }
}
