use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aria_bench_driver::VocabularyFiles;
use aria_indexer::dictionary::Dictionary;
use aria_indexer::project::Project;
use aria_indexer::{
    Activity, Completeness, PersonalSources, PressVocabulary, Readiness, Runtime, Status,
};
use aria_kit::cancel::{CancelToken, Deadline};
use aria_kit::transcription::{FavoredWords, VocabularyMatcher};
use aria_platform::delivery::Destination;
use aria_settings::{Directory, SettingsCache, SettingsStore};
use aria_voice::dictation::{PressNames, VocabularyReadiness};

const READY_WAIT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(10);
const RESOLVE_WAIT: Duration = Duration::from_secs(5);

const SETTINGS: &str = "[dictation.vocabulary]\nenabled = true\n";

/// All entries use the same vocabulary even if the indexer rescans.
pub(crate) struct Vocabulary {
    names: Arc<VocabularyMatcher>,
    favored: FavoredWords,
    project: Option<PathBuf>,
}

impl Vocabulary {
    pub(crate) fn start(
        names: &VocabularyFiles,
        readouts: &Path,
        home: &Path,
    ) -> Result<Self, VocabularyError> {
        let folder = IndexerFolder::create_in(readouts)?;
        let settings = folder.path().join("settings.toml");
        fs::write(&settings, SETTINGS).map_err(VocabularyError::Folder)?;
        let settings = SettingsCache::open(settings, folder.path().to_owned())?;
        let dictionary = names
            .dictionary
            .clone()
            .unwrap_or_else(|| folder.path().join("dictionary.txt"));
        let (runtime, mut worker) = Runtime::new(
            true,
            PersonalSources::without_memory(Arc::new(Dictionary::new(dictionary))),
            Arc::new(SettingsStore::new(Arc::new(settings))),
            home.to_owned(),
        );
        worker.initialize_personal()?;
        // The worker stops before the folder it reads goes.
        let _worker = worker.spawn().map_err(VocabularyError::Thread)?;
        let project = names
            .project
            .as_deref()
            .map(|project| resolve(&runtime, project))
            .transpose()?;
        let mut press = match &project {
            Some(project) => PressVocabulary::for_project(Arc::clone(&runtime), project.clone()),
            None => PressVocabulary::off(Arc::clone(&runtime)),
        };
        wait_ready(&press)?;
        if let Some(project) = &project {
            check_whole(&runtime, project)?;
        }
        Ok(Self {
            names: press.names(),
            favored: press.favored(),
            project: press.project(),
        })
    }
}

fn wait_ready(press: &PressVocabulary) -> Result<(), VocabularyError> {
    let started = Instant::now();
    loop {
        match press.readiness() {
            None | Some(Readiness::Ready) => return Ok(()),
            Some(Readiness::Empty) => return Err(VocabularyError::NoNames),
            Some(Readiness::Loading) if started.elapsed() < READY_WAIT => {
                std::thread::sleep(POLL);
            }
            Some(Readiness::Loading) => return Err(VocabularyError::NotReady),
        }
    }
}

/// A project can appear ready after a partial scan.
fn check_whole(runtime: &Runtime, project: &Project) -> Result<(), VocabularyError> {
    let status = runtime.project_status(project);
    match &status {
        Status::Folder {
            list: Some(list),
            activity,
            ..
        } if list.completeness == Completeness::Whole
            && list.parts.is_none_or(|parts| parts.ready == parts.total)
            && !matches!(activity, Activity::Failed(_)) =>
        {
            Ok(())
        }
        _ => Err(VocabularyError::Incomplete(Box::new(status))),
    }
}

fn resolve(runtime: &Runtime, project: &Path) -> Result<Project, VocabularyError> {
    let folder = Directory::new(project.to_owned()).map_err(|_| VocabularyError::Relative)?;
    runtime
        .resolve_root(
            &folder,
            Deadline::after(RESOLVE_WAIT),
            &CancelToken::never(),
        )
        .map_err(VocabularyError::Resolve)?
        .ok_or_else(|| VocabularyError::NoProject(project.to_owned()))
}

struct IndexerFolder(PathBuf);

impl IndexerFolder {
    fn create_in(readouts: &Path) -> Result<Self, VocabularyError> {
        let folder = tempfile::Builder::new()
            .prefix(".indexer-")
            .tempdir_in(readouts)
            .map_err(VocabularyError::Folder)?;
        Ok(Self(folder.keep()))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for IndexerFolder {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!(
                "aria-bench-driver: could not remove {}: {error}",
                self.0.display()
            );
        }
    }
}

impl PressNames for Vocabulary {
    fn find(&mut self, _destination: Option<Destination>) {}

    fn names(&mut self) -> Arc<VocabularyMatcher> {
        Arc::clone(&self.names)
    }

    fn favored(&self) -> FavoredWords {
        self.favored.clone()
    }

    fn project(&self) -> Option<PathBuf> {
        self.project.clone()
    }

    fn readiness(&self) -> Option<VocabularyReadiness> {
        self.project.as_ref().map(|_| VocabularyReadiness::Ready)
    }

    fn lookup(&self) -> aria_voice::dictation::VocabularyLookupSummary {
        aria_voice::dictation::VocabularyLookupSummary {
            outcome: if self.project.is_some() {
                aria_voice::dictation::VocabularyLookup::Preset
            } else {
                aria_voice::dictation::VocabularyLookup::Off
            },
            elapsed_ms: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum VocabularyError {
    #[error("the indexer's folder")]
    Folder(#[source] io::Error),
    #[error("the indexer's settings")]
    Settings(#[from] aria_settings::SettingsError),
    #[error("the dictionary")]
    Personal(#[from] aria_indexer::Error),
    #[error("the project folder has no absolute path")]
    Relative,
    #[error("resolving the project folder")]
    Resolve(#[source] aria_indexer::Error),
    #[error("the project folder {} is no project the indexer takes", .0.display())]
    NoProject(PathBuf),
    #[error("the indexer's worker")]
    Thread(#[source] io::Error),
    #[error("the project's names were not ready within {READY_WAIT:?}")]
    NotReady,
    #[error("the project gave no names: its scan failed or it holds none")]
    NoNames,
    #[error("the project's scan was not whole: {0:?}")]
    Incomplete(Box<Status>),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folders() -> (tempfile::TempDir, tempfile::TempDir) {
        (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap())
    }

    fn names(project: Option<PathBuf>) -> VocabularyFiles {
        VocabularyFiles {
            project,
            dictionary: None,
        }
    }

    #[test]
    fn loading_leaves_nothing_in_the_readout_folder_or_the_home() {
        let (readouts, home) = folders();

        Vocabulary::start(&names(None), readouts.path(), home.path()).unwrap();

        assert_eq!(fs::read_dir(readouts.path()).unwrap().count(), 0);
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_project_scanned_in_part_is_refused() {
        use std::os::unix::fs::PermissionsExt;

        let (readouts, home) = folders();
        let project = readouts.path().join("project");
        fs::create_dir_all(project.join("zephyr-notes")).unwrap();
        let locked = project.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let refused = Vocabulary::start(&names(Some(project)), readouts.path(), home.path());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();

        assert!(
            matches!(refused, Err(VocabularyError::Incomplete(_))),
            "{:?}",
            refused.err()
        );
    }

    #[test]
    fn a_project_that_gives_no_names_is_refused() {
        let (readouts, home) = folders();
        let project = readouts.path().join("project");
        fs::create_dir(&project).unwrap();

        let refused = Vocabulary::start(&names(Some(project)), readouts.path(), home.path());

        assert!(matches!(refused, Err(VocabularyError::NoNames)));
    }

    #[test]
    fn a_project_that_is_the_home_or_links_to_it_is_refused() {
        let (readouts, home) = folders();
        fs::write(home.path().join("private-name.rs"), "").unwrap();
        let link = readouts.path().join("project");
        std::os::unix::fs::symlink(home.path(), &link).unwrap();

        for project in [home.path().to_owned(), link] {
            let refused =
                Vocabulary::start(&names(Some(project.clone())), readouts.path(), home.path());

            assert!(
                matches!(refused, Err(VocabularyError::NoProject(ref path)) if *path == project),
                "{project:?}"
            );
        }
    }
}
