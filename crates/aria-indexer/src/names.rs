use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::sync::Arc;

use aria_kit::cancel::{CancelToken, Deadline};
use aria_kit::transcription::layer::vocabulary::{NameTable, Slot};
use aria_settings::Directory;

use super::collection::{self, Collector};
use super::project::{Identity, ProjectRoot};
use super::{Completeness, Coverage, MatchError, Source, Term, branches, discover, select};

/// The names one project gives: the terms its scan keeps, and the path
/// names its folders and git branches give.
#[derive(Clone)]
pub(crate) struct ProjectNames {
    lists: Arc<Lists>,
    found: usize,
    completeness: Completeness,
}

/// The names a project's matchers compile from, held once however many
/// copies of its `ProjectNames` there are.
#[derive(PartialEq, Eq)]
pub(crate) struct Lists {
    terms: Box<[Term]>,
    path_names: Box<[String]>,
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

impl ProjectNames {
    /// Walks `root` until `deadline`, keeps its terms, and reads its folder
    /// and branch names from the folder the walk read.
    pub(crate) fn scan<C: Collector>(
        root: &ProjectRoot,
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
        let names = Self::select(
            &folder,
            &discovery.sources,
            &discovery.folders,
            discovery.coverage.completeness,
            cancel,
        )?;
        Ok((names, discovery.coverage))
    }

    /// The terms and folder names `sources` and `folders` give, and the
    /// branch names of the folder `root` holds open.
    pub(crate) fn select<E>(
        root: &File,
        sources: &[Source],
        folders: &HashMap<String, usize>,
        completeness: Completeness,
        cancel: &CancelToken,
    ) -> Result<Self, ScanError<E>> {
        let selection = select::terms(sources, folders, cancel)?;
        let mut path_names = selection.folder_names;
        path_names.extend(branches::path_names(root, cancel)?);
        Ok(Self {
            lists: Arc::new(Lists {
                terms: selection.terms.into(),
                path_names: path_names.into(),
            }),
            found: selection.found,
            completeness,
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
        self.lists == other.lists
    }

    pub(crate) fn lists(&self) -> &Arc<Lists> {
        &self.lists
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
    use super::super::Discovery;
    use super::super::discover::LocalCollector;
    use super::super::extract::LocalExtractor;
    use super::super::project::ProjectResolver;
    use super::*;
    use std::fs;
    use std::path::PathBuf;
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
            &mut LocalCollector::new(LocalExtractor, home.path().to_path_buf()),
            Deadline::never(),
            &CancelToken::never(),
        );

        assert!(matches!(result, Err(ScanError::RootChanged)));
    }

    /// Walks as `LocalCollector` does, then moves the walked folder away
    /// and another repo into its path.
    struct SwappingCollector {
        inner: LocalCollector<LocalExtractor>,
        moved: PathBuf,
        other: PathBuf,
    }

    impl Collector for SwappingCollector {
        type Error = crate::extract::Error;

        fn collect(
            &mut self,
            selected: &Directory,
            deadline: Deadline,
            cancel: &CancelToken,
        ) -> Result<Discovery, collection::Error<Self::Error>> {
            let discovery = self.inner.collect(selected, deadline, cancel)?;
            fs::rename(selected.as_path(), &self.moved).unwrap();
            fs::rename(&self.other, selected.as_path()).unwrap();
            Ok(discovery)
        }
    }

    #[test]
    fn a_root_replaced_after_its_walk_gives_no_branches() {
        let temp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let path = base.join("project");
        fs::create_dir_all(path.join(".git/refs/heads")).unwrap();
        let other = base.join("other");
        fs::create_dir_all(other.join(".git/refs/heads/team")).unwrap();
        fs::write(other.join(".git/refs/heads/team/main"), "0\n").unwrap();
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
        let mut collector = SwappingCollector {
            inner: LocalCollector::new(LocalExtractor, home.path().to_path_buf()),
            moved: base.join("moved"),
            other,
        };

        let result = ProjectNames::scan(
            &root,
            &mut collector,
            Deadline::never(),
            &CancelToken::never(),
        );

        assert!(matches!(result, Err(ScanError::RootChanged)));
    }
}
