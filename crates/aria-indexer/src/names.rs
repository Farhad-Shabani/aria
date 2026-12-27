use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Arc;

use aria_kit::cancel::{CancelToken, Deadline};
use aria_kit::transcription::layer::vocabulary::{NameTable, Slot};
use aria_platform::volume::Mounts;
use aria_settings::Directory;

use super::collection::{self, Collector};
use super::project::{Identity, ProjectRoot};
use aria_kit::transcription::layer::vocabulary::{MatchError, Term};

use super::{Completeness, Coverage, Source, branches, discover, select};

#[derive(Clone)]
pub(crate) struct ProjectNames {
    lists: Arc<Lists>,
    found: usize,
    completeness: Completeness,
}

#[derive(PartialEq, Eq)]
pub(crate) struct Lists {
    terms: Box<[Term]>,
    path_names: Box<[String]>,
    boost_phrases: Box<[String]>,
}

impl Lists {
    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + std::mem::size_of_val(&*self.terms)
            + self
                .terms
                .iter()
                .map(|term| term.canonical.capacity())
                .sum::<usize>()
            + std::mem::size_of_val(&*self.path_names)
            + self.path_names.iter().map(String::capacity).sum::<usize>()
            + std::mem::size_of_val(&*self.boost_phrases)
            + self
                .boost_phrases
                .iter()
                .map(String::capacity)
                .sum::<usize>()
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ScanError<E> {
    #[error(transparent)]
    Collection(#[from] collection::Error<E>),
    #[error(transparent)]
    Selection(#[from] select::Error),
    #[error(transparent)]
    Branches(#[from] branches::Error),
    #[error("the project's root changed during its scan")]
    RootChanged,
    #[error("the project's root could not be opened")]
    Unreadable(#[source] io::Error),
}

pub(crate) struct Discovered<'a> {
    pub(crate) sources: &'a [Source],
    pub(crate) folders: &'a HashMap<String, usize>,
    pub(crate) content_terms: &'a [String],
    pub(crate) completeness: Completeness,
}

impl ProjectNames {
    /// Walks `root` until `deadline`, keeps its terms, and reads its folder
    /// and branch names from the folder the walk read.
    pub(crate) fn scan<C: Collector>(
        root: &ProjectRoot,
        mounts: &Mounts,
        collector: &mut C,
        deadline: Deadline,
        cancel: &CancelToken,
    ) -> Result<(Self, Coverage), ScanError<C::Error>> {
        let selected = Directory::new(root.as_path().to_path_buf())
            .map_err(|_| collection::Error::InvalidDirectory)?;
        let discovery = collector.collect(&selected, deadline, cancel)?;
        if discovery.root != root.as_path() || discovery.identity != root.identity() {
            tracing::warn!("vocabulary selection changed during discovery");
            return Err(ScanError::RootChanged);
        }
        let folder = discover::open_directory(root.as_path()).map_err(ScanError::Unreadable)?;
        let metadata = folder.metadata().map_err(ScanError::Unreadable)?;
        if Identity::from(&metadata) != root.identity() {
            tracing::warn!("vocabulary root changed after discovery");
            return Err(ScanError::RootChanged);
        }
        let discovered = Discovered {
            sources: &discovery.sources,
            folders: &discovery.folders,
            content_terms: &discovery.content_terms,
            completeness: discovery.coverage.completeness,
        };
        let names = Self::select(&folder, root.as_path(), mounts, &discovered, cancel)?;
        Ok((names, discovery.coverage))
    }

    pub(crate) fn select<E>(
        root: &File,
        path: &Path,
        mounts: &Mounts,
        discovered: &Discovered<'_>,
        cancel: &CancelToken,
    ) -> Result<Self, ScanError<E>> {
        let selection = select::terms(
            discovered.sources,
            discovered.folders,
            discovered.content_terms,
            cancel,
        )?;
        let mut path_names = selection.folder_names;
        path_names.extend(branches::path_names(root, path, mounts, cancel)?);
        Ok(Self {
            lists: Arc::new(Lists {
                terms: selection.terms.into(),
                path_names: path_names.into(),
                boost_phrases: selection.boost_phrases.into(),
            }),
            found: selection.found,
            completeness: discovered.completeness,
        })
    }

    /// `table` with `slot` holding these names in place of what it held.
    pub(crate) fn added_to(
        &self,
        table: &NameTable,
        slot: Slot,
        room: usize,
        cancel: &CancelToken,
    ) -> Result<NameTable, MatchError> {
        let paths: Vec<&str> = self.lists.path_names.iter().map(String::as_str).collect();
        table.with_part(slot, &self.lists.terms, &paths, room, cancel)
    }

    pub(crate) fn gives_same_names(&self, other: &Self) -> bool {
        self.lists.terms == other.lists.terms && self.lists.path_names == other.lists.path_names
    }

    pub(crate) fn lists(&self) -> &Arc<Lists> {
        &self.lists
    }

    pub(crate) fn terms(&self) -> usize {
        self.lists.terms.len()
    }

    pub(crate) fn boost_phrases(&self) -> &[String] {
        &self.lists.boost_phrases
    }

    /// Names that passed the keep rules, before the cap.
    pub(crate) fn found(&self) -> usize {
        self.found
    }

    pub(crate) fn completeness(&self) -> Completeness {
        self.completeness
    }
}

#[cfg(test)]
mod tests {
    use super::super::discover::LocalCollector;
    use super::super::extract::LocalExtractor;
    use super::super::project::ProjectResolver;
    use super::*;
    use std::fs;
    use std::time::Duration;

    #[test]
    fn a_replaced_root_gives_no_names() {
        let temp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let path = base.join("project");
        fs::create_dir_all(path.join(".git")).unwrap();
        let root = ProjectResolver::new(home.path().to_path_buf())
            .resolve(
                &path,
                Deadline::after(Duration::from_secs(5)),
                &CancelToken::never(),
            )
            .unwrap()
            .unwrap()
            .root()
            .clone();
        fs::rename(&path, base.join("moved")).unwrap();
        fs::create_dir_all(path.join(".git")).unwrap();
        let result = ProjectNames::scan(
            &root,
            &Mounts::load().unwrap(),
            &mut LocalCollector::new(LocalExtractor, home.path().to_path_buf()),
            Deadline::never(),
            &CancelToken::never(),
        );

        assert!(matches!(result, Err(ScanError::RootChanged)));
    }
}
