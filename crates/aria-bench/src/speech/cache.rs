use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aria_bench_driver::{
    Delivery, Depth, Device, Engine, JOB_SCHEMA, JobError, ModelFile, ModelIdentity,
    READOUT_SCHEMA, Readout, ReadoutError, VocabularyFiles, check_entry, read_readout_for,
};
use aria_kit::primitives::file_inspection::{InspectedFile, InspectionError};
use aria_kit::primitives::private_fs;
use aria_kit::primitives::private_fs::{PrivateDirectoryError, prepare_directory};
use aria_testkit::artifact::{ArtifactError, fingerprint, fingerprint_value};
use serde::{Deserialize, Serialize};

use super::driver::{TimedJob, Transcribed};
use super::matrix::Cell;
use super::results::millis;

const READOUT: &str = "readout.jsonl";
const RUN: &str = "run.json";
const PENDING: &str = ".pending-";
const STALE: &str = ".stale-";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachePolicy {
    Use,
    Refresh,
}

/// Interpreter paths identify Python environments. The driver's home locates its
/// default model.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheKey(String);

impl CacheKey {
    fn hash(cell: &Cell<'_>) -> Result<Self, CacheError> {
        // Exhaustive matching forces a cache key decision for each new field.
        let Engine {
            backend,
            model,
            device,
            language,
            python,
            agreement,
        } = cell.engine();
        let model = model
            .as_deref()
            .map(|path| {
                ModelIdentity::inspect(path)
                    .map(|model| model.files)
                    .map_err(|source| CacheError::Io {
                        path: path.to_owned(),
                        source,
                    })
            })
            .transpose()?;
        let python = python
            .as_deref()
            .map(|path| {
                Ok::<_, CacheError>(Python {
                    path,
                    sha256: fingerprint_file(path)?,
                })
            })
            .transpose()?;
        let vocabulary = cell.corpus().vocabulary();
        let inputs = VocabularyHashes {
            project: vocabulary.project().map(|pinned| pinned.sha256.as_str()),
            dictionary: vocabulary.dictionary().map(|pinned| pinned.sha256.as_str()),
        };
        let depth = match *cell.depth() {
            Depth::Model => DepthPart::Model,
            Depth::Stream => DepthPart::Stream,
            Depth::Pipeline {
                delivery,
                application: _,
            } => DepthPart::Pipeline { delivery },
            Depth::Vocabulary {
                delivery,
                application: _,
                names:
                    VocabularyFiles {
                        project: _,
                        dictionary: _,
                    },
            } => DepthPart::Vocabulary { delivery, inputs },
            Depth::Cleaned {
                delivery,
                application: _,
                names:
                    VocabularyFiles {
                        project: _,
                        dictionary: _,
                    },
            } => DepthPart::Cleaned { delivery, inputs },
        };
        let parts = Parts {
            application: cell.depth().application(),
            job_schema: JOB_SCHEMA,
            readout_schema: READOUT_SCHEMA,
            driver: cell.driver().sha256(),
            libraries: cell
                .driver()
                .libraries()
                .values()
                .map(String::as_str)
                .collect(),
            system: cell.driver().system(),
            depth,
            backend,
            home: model.is_none().then(|| cell.driver().home()),
            model,
            device: *device,
            language: language.as_deref(),
            python,
            agreement: *agreement,
            entries: cell
                .corpus()
                .entries()
                .iter()
                .map(|entry| Entry {
                    id: &entry.id,
                    audio: &entry.audio_sha256,
                })
                .collect(),
        };
        fingerprint_value(&parts).map(Self).map_err(CacheError::Key)
    }
}

#[derive(Serialize)]
struct Parts<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    application: Option<&'a str>,
    job_schema: u32,
    readout_schema: u32,
    driver: &'a str,
    libraries: Vec<&'a str>,
    system: &'a str,
    depth: DepthPart<'a>,
    backend: &'a str,
    home: Option<&'a Path>,
    model: Option<Vec<ModelFile>>,
    device: Option<Device>,
    language: Option<&'a str>,
    python: Option<Python<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agreement: Option<aria_bench_driver::AgreementProfile>,
    entries: Vec<Entry<'a>>,
}

#[derive(Serialize)]
struct Entry<'a> {
    id: &'a str,
    audio: &'a str,
}

#[derive(Serialize)]
enum DepthPart<'a> {
    Model,
    Stream,
    Pipeline {
        delivery: Delivery,
    },
    Vocabulary {
        delivery: Delivery,
        inputs: VocabularyHashes<'a>,
    },
    Cleaned {
        delivery: Delivery,
        inputs: VocabularyHashes<'a>,
    },
}

#[derive(Serialize)]
struct VocabularyHashes<'a> {
    project: Option<&'a str>,
    dictionary: Option<&'a str>,
}

#[derive(Serialize)]
struct Python<'a> {
    path: &'a Path,
    sha256: String,
}

#[derive(Debug)]
pub(super) struct Cached {
    pub readout: Readout,
    pub path: PathBuf,
    pub sha256: String,
    pub wall: Duration,
    pub hit: bool,
    _unkept: Option<tempfile::TempDir>,
}

pub(super) enum Lookup<'a> {
    Hit(Cached),
    Miss(Pending<'a>),
}

pub(super) struct Pending<'a> {
    cache: &'a Cache,
    entry: PathBuf,
    dir: tempfile::TempDir,
    job: TimedJob,
}

impl Pending<'_> {
    pub(super) fn job(&self) -> &TimedJob {
        &self.job
    }

    pub(super) fn finish(self, execution: Transcribed) -> Result<Cached, CacheError> {
        let job = self.job.request();
        let readout = read_readout_for(job.readout(), job.ids()).map_err(CacheError::Fresh)?;
        let sha256 = fingerprint_file(job.readout())?;
        // Stalls can reflect machine load, which the cache key omits.
        let keep =
            execution.stalls == 0 && job.entries().iter().all(|path| check_entry(path).is_ok());
        let (path, unkept) = if keep {
            let run = Run {
                wall_ms: millis(execution.wall),
                readout_sha256: sha256.clone(),
            };
            write_run(&self.dir.path().join(RUN), &run)?;
            self.cache.replace(self.dir, &self.entry)?;
            (self.entry.join(READOUT), None)
        } else {
            (job.readout().to_owned(), Some(self.dir))
        };
        Ok(Cached {
            readout,
            path,
            sha256,
            wall: execution.wall,
            hit: false,
            _unkept: unkept,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    wall_ms: u64,
    readout_sha256: String,
}

pub struct CachePreview(Option<Cache>);

impl CachePreview {
    pub fn open(dir: &Path) -> Result<Self, CacheError> {
        match fs::symlink_metadata(dir) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self(None)),
            Err(source) => {
                return Err(CacheError::Io {
                    path: dir.to_owned(),
                    source,
                });
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(CacheError::Folder {
                    path: dir.to_owned(),
                    source: PrivateDirectoryError::NotDirectory,
                });
            }
            Ok(_) => {}
        }
        let path = InspectedFile::inspect(dir.to_owned())?
            .require_directory()?
            .require_trusted()?;
        Ok(Self(Some(Cache::lock(&path)?)))
    }

    pub fn will_reuse(&self, cell: &Cell<'_>, policy: CachePolicy) -> Result<bool, CacheError> {
        if let Some(cache) = &self.0 {
            return cache.will_reuse(cell, policy);
        }
        // A missing cache still needs to surface unreadable models and interpreters.
        CacheKey::hash(cell)?;
        Ok(false)
    }
}

pub struct Cache {
    dir: PathBuf,
    lock: File,
}

impl Cache {
    pub fn open(dir: &Path) -> Result<Self, CacheError> {
        let io = |source| CacheError::Io {
            path: dir.to_owned(),
            source,
        };
        if let Some(parent) = dir.parent() {
            fs::create_dir_all(parent).map_err(io)?;
        }
        prepare_directory(dir).map_err(|source| CacheError::Folder {
            path: dir.to_owned(),
            source,
        })?;
        let cache = Self::lock(dir)?;
        for entry in fs::read_dir(dir).map_err(io)? {
            let entry = entry.map_err(io)?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(PENDING) || name.starts_with(STALE) {
                let path = entry.path();
                fs::remove_dir_all(&path).map_err(|source| CacheError::Io { path, source })?;
            }
        }
        Ok(cache)
    }

    fn lock(dir: &Path) -> Result<Self, CacheError> {
        let io = |source| CacheError::Io {
            path: dir.to_owned(),
            source,
        };
        let lock = File::open(dir).map_err(io)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(CacheError::Busy {
                    path: dir.to_owned(),
                });
            }
            Err(TryLockError::Error(source)) => return Err(io(source)),
        }
        Ok(Self {
            dir: dir.to_owned(),
            lock,
        })
    }

    pub(super) fn will_reuse(
        &self,
        cell: &Cell<'_>,
        policy: CachePolicy,
    ) -> Result<bool, CacheError> {
        let key = CacheKey::hash(cell)?;
        Ok(self.hit(&self.dir.join(&key.0), cell, policy)?.is_some())
    }

    pub(super) fn lookup(
        &self,
        cell: &Cell<'_>,
        policy: CachePolicy,
    ) -> Result<Lookup<'_>, CacheError> {
        let key = CacheKey::hash(cell)?;
        let entry = self.dir.join(&key.0);
        if let Some(cached) = self.hit(&entry, cell, policy)? {
            return Ok(Lookup::Hit(cached));
        }
        let pending = tempfile::Builder::new()
            .prefix(PENDING)
            .tempdir_in(&self.dir)
            .map_err(|source| CacheError::Io {
                path: self.dir.clone(),
                source,
            })?;
        let job = cell
            .job(pending.path().join(READOUT))
            .map_err(CacheError::Job)?;
        Ok(Lookup::Miss(Pending {
            cache: self,
            entry,
            dir: pending,
            job,
        }))
    }

    fn hit(
        &self,
        entry: &Path,
        cell: &Cell<'_>,
        policy: CachePolicy,
    ) -> Result<Option<Cached>, CacheError> {
        if policy == CachePolicy::Refresh || holds_refused_entry(cell) {
            return Ok(None);
        }
        let path = entry.join(READOUT);
        let exists = path.try_exists().map_err(|source| CacheError::Io {
            path: path.clone(),
            source,
        })?;
        if !exists {
            return Ok(None);
        }
        let run_path = entry.join(RUN);
        let bytes = fs::read(&run_path).map_err(|source| CacheError::Io {
            path: run_path.clone(),
            source,
        })?;
        let run: Run = match serde_json::from_slice(&bytes) {
            Ok(run) => run,
            Err(error) => {
                tracing::info!(%error, "cached run record can't be read");
                return Ok(None);
            }
        };
        if fingerprint_file(&path)? != run.readout_sha256 {
            tracing::info!(readout = %path.display(), "cached readout changed since it was stored");
            return Ok(None);
        }
        let ids = cell
            .corpus()
            .entries()
            .iter()
            .map(|entry| entry.id.as_str());
        let readout = match read_readout_for(&path, ids) {
            Ok(readout) => readout,
            Err(error @ ReadoutError::Io { .. }) => return Err(CacheError::Stored(error)),
            Err(error) => {
                tracing::info!(%error, "cached readout can't be read");
                return Ok(None);
            }
        };
        let recorded = &readout.header.model;
        match ModelIdentity::inspect(&recorded.path) {
            Ok(current) if current == *recorded => {}
            _ => {
                tracing::info!(model = %recorded.path.display(), "cached readout's model changed");
                return Ok(None);
            }
        }
        Ok(Some(Cached {
            readout,
            path,
            sha256: run.readout_sha256,
            wall: Duration::from_millis(run.wall_ms),
            hit: true,
            _unkept: None,
        }))
    }

    /// Moving the old entry first turns a crash between renames into a cache miss.
    fn replace(&self, pending: tempfile::TempDir, entry: &Path) -> Result<(), CacheError> {
        let io = |path: &Path| {
            let path = path.to_owned();
            move |source| CacheError::Io { path, source }
        };
        let stale = if entry.exists() {
            let stale = tempfile::Builder::new()
                .prefix(STALE)
                .tempdir_in(&self.dir)
                .map_err(io(&self.dir))?;
            fs::rename(entry, stale.path()).map_err(io(entry))?;
            Some(stale)
        } else {
            None
        };
        fs::rename(pending.path(), entry).map_err(io(entry))?;
        let _ = pending.keep();
        drop(stale);
        Ok(())
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        // A concurrent fork can keep the locked descriptor open until exec.
        if let Err(error) = self.lock.unlock() {
            tracing::warn!(%error, "failed to unlock the speech cache");
        }
    }
}

/// Permissions can change replay eligibility without changing the audio hash.
fn holds_refused_entry(cell: &Cell<'_>) -> bool {
    cell.corpus()
        .entries()
        .iter()
        .any(|entry| check_entry(&entry.path).is_err())
}

fn fingerprint_file(path: &Path) -> Result<String, CacheError> {
    fingerprint(path).map_err(|source| CacheError::Hash {
        path: path.to_owned(),
        source,
    })
}

fn write_run(path: &Path, run: &Run) -> Result<(), CacheError> {
    let bytes = serde_json::to_vec(run).map_err(|source| CacheError::Malformed {
        path: path.to_owned(),
        source,
    })?;
    private_fs::write_new(path, &bytes).map_err(|source| CacheError::Io {
        path: path.to_owned(),
        source,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    #[error(transparent)]
    Inspect(#[from] InspectionError),
    #[error("cache path {}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cache folder {}", path.display())]
    Folder {
        path: PathBuf,
        #[source]
        source: PrivateDirectoryError,
    },
    #[error("cache folder {} is in use by another run", path.display())]
    Busy { path: PathBuf },
    #[error("failed to hash {}", path.display())]
    Hash {
        path: PathBuf,
        #[source]
        source: ArtifactError,
    },
    #[error("failed to hash the cache key")]
    Key(#[source] ArtifactError),
    #[error("cached file {} is malformed; `--no-cache` replaces it", path.display())]
    Malformed {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("a cached readout can't be read")]
    Stored(#[source] ReadoutError),
    #[error("the readout the driver just wrote can't be read")]
    Fresh(#[source] ReadoutError),
    #[error("the job can't be built")]
    Job(#[source] JobError),
}

#[cfg(test)]
mod tests {
    use aria_bench_driver::{Build, Outcome, ReadoutFile, ReadoutHeader, ReadoutLine};

    use super::*;
    use crate::speech::matrix::{self, Depths, Matrix, Shared};
    use crate::speech::{corpus, driver};
    use aria_bench_driver::DepthKind;

    struct Harness {
        directory: tempfile::TempDir,
        cache: Cache,
        matrix: Matrix,
    }

    fn completed(wall_ms: u64) -> Transcribed {
        Transcribed {
            wall: Duration::from_millis(wall_ms),
            stalls: 0,
            stderr_tails: Vec::new(),
        }
    }

    impl Harness {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let model = directory.path().join("model");
            fs::create_dir(&model).unwrap();
            fs::write(model.join("weights.bin"), "weights").unwrap();
            let matrix = matrix::fixture(
                directory.path(),
                Depths::Named(vec![DepthKind::Model]),
                "whisper",
                &["a"],
                Some(model),
            );
            Self {
                cache: Cache::open(&directory.path().join("cache")).unwrap(),
                matrix,
                directory,
            }
        }

        fn model(&self) -> PathBuf {
            self.directory.path().join("model")
        }

        fn read(&self, policy: CachePolicy, execution: Transcribed) -> Cached {
            let cell = self.matrix.cells().next().unwrap();
            let pending = match self.cache.lookup(&cell, policy).unwrap() {
                Lookup::Hit(cached) => return cached,
                Lookup::Miss(pending) => pending,
            };
            let job = pending.job().request();
            let header = ReadoutHeader {
                build: Build {
                    label: Some("HEAD".to_owned()),
                    commit: None,
                    dirty: None,
                    version: "0.13.0".to_owned(),
                },
                model: ModelIdentity::inspect(&self.model()).unwrap(),
                device: Device::Cpu,
                language: "en".to_owned(),
                writing: None,
                stride_ms: None,
                load_ms: 10,
            };
            let mut writer = ReadoutFile::create(job.readout())
                .unwrap()
                .start(&header)
                .unwrap();
            for id in job.ids() {
                writer
                    .push(&ReadoutLine {
                        id: id.to_owned(),
                        text: String::new(),
                        outcome: Outcome::NoSpeech,
                    })
                    .unwrap();
            }
            writer.finish().unwrap();
            pending.finish(execution).unwrap()
        }
    }

    #[test]
    fn a_second_read_hits_and_keeps_the_first_wall_time() {
        let harness = Harness::new();
        let cell = harness.matrix.cells().next().unwrap();

        let first = harness.read(CachePolicy::Use, completed(1500));
        let second = harness.read(CachePolicy::Use, completed(900));

        assert!(!first.hit);
        assert!(second.hit);
        assert_eq!(second.wall, Duration::from_millis(1500));
        assert_eq!(second.readout, first.readout);
        assert!(harness.cache.will_reuse(&cell, CachePolicy::Use).unwrap());
    }

    #[test]
    fn refresh_runs_the_driver_and_replaces_the_entry() {
        let harness = Harness::new();
        harness.read(CachePolicy::Use, completed(1500));

        let refreshed = harness.read(CachePolicy::Refresh, completed(2500));
        let reread = harness.read(CachePolicy::Use, completed(900));

        assert!(!refreshed.hit);
        assert!(refreshed.path.exists());
        assert_eq!(refreshed.wall, Duration::from_millis(2500));
        assert!(reread.hit);
        assert_eq!(reread.wall, Duration::from_millis(2500));
    }

    #[test]
    fn a_changed_model_file_turns_a_hit_into_a_miss() {
        let mut harness = Harness::new();
        harness.matrix = matrix::fixture(
            harness.directory.path(),
            Depths::Named(vec![DepthKind::Model]),
            "whisper",
            &["a"],
            None,
        );
        harness.read(CachePolicy::Use, completed(1500));
        fs::write(harness.model().join("weights.bin"), "retrained weights").unwrap();

        let reread = harness.read(CachePolicy::Use, completed(1500));

        assert!(!reread.hit);
    }

    #[test]
    fn a_stalled_readout_is_used_once_then_remade() {
        let harness = Harness::new();
        let unkept = Transcribed {
            stalls: 1,
            ..completed(1500)
        };

        let first = harness.read(CachePolicy::Use, unkept);
        assert!(first.path.exists());
        let second = harness.read(CachePolicy::Use, completed(900));

        assert!(!second.hit);
    }

    #[test]
    fn reuse_requires_eligible_audio_and_an_intact_readout() {
        let harness = Harness::new();
        let cell = harness.matrix.cells().next().unwrap();
        let stored = harness.read(CachePolicy::Use, completed(1500));
        let audio = &cell.corpus().entries()[0].path;
        let mode = |mode| {
            fs::set_permissions(audio, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        };

        let held = harness.cache.will_reuse(&cell, CachePolicy::Use).unwrap();
        mode(0o666);
        let refused = harness.cache.will_reuse(&cell, CachePolicy::Use).unwrap();
        mode(0o644);
        fs::write(&stored.path, "{}").unwrap();
        let edited = harness.cache.will_reuse(&cell, CachePolicy::Use).unwrap();

        assert_eq!((held, refused, edited), (true, false, false));
    }

    #[test]
    fn a_stored_readout_edited_since_is_remade() {
        let harness = Harness::new();
        let first = harness.read(CachePolicy::Use, completed(1500));
        let stored = fs::read_to_string(&first.path).unwrap();
        let edited = stored.replace("\"text\":\"\"", "\"text\":\"forged\"");
        assert_ne!(edited, stored);
        fs::write(&first.path, edited).unwrap();

        let reread = harness.read(CachePolicy::Use, completed(900));

        assert!(!reread.hit);
        assert_eq!(fs::read_to_string(&reread.path).unwrap(), stored);
    }

    #[test]
    fn abandoning_a_refresh_preserves_the_previous_readout() {
        let harness = Harness::new();
        let cell = harness.matrix.cells().next().unwrap();
        harness.read(CachePolicy::Use, completed(1500));
        let Lookup::Miss(pending) = harness.cache.lookup(&cell, CachePolicy::Refresh).unwrap()
        else {
            panic!("a refresh must run the driver");
        };
        let path = pending.job().request().readout().to_owned();
        fs::write(&path, "unfinished").unwrap();

        drop(pending);

        assert!(!path.parent().unwrap().exists());
        let cached = harness.read(CachePolicy::Use, completed(900));
        assert!(cached.hit);
        assert_eq!(cached.wall, Duration::from_millis(1500));
    }

    fn first_key(matrix: &Matrix) -> CacheKey {
        CacheKey::hash(&matrix.cells().next().unwrap()).unwrap()
    }

    #[test]
    fn the_key_follows_contents_not_paths() {
        let harness = Harness::new();
        let elsewhere = matrix::fixture(
            &harness.directory.path().join("moved"),
            Depths::Named(vec![DepthKind::Model]),
            "whisper",
            &["a"],
            Some(harness.model()),
        );
        let original = first_key(&harness.matrix);

        assert_eq!(original, first_key(&elsewhere));
        fs::write(harness.model().join("weights.bin"), "other").unwrap();
        assert_ne!(original, first_key(&harness.matrix));
    }

    #[test]
    fn a_missing_driver_readout_fails_before_publication() {
        let harness = Harness::new();
        let cell = harness.matrix.cells().next().unwrap();
        let Lookup::Miss(pending) = harness.cache.lookup(&cell, CachePolicy::Use).unwrap() else {
            panic!("the cache starts empty");
        };
        let unread = pending.finish(completed(0));

        assert!(matches!(unread, Err(CacheError::Fresh(_))), "{unread:?}");
    }

    #[test]
    fn a_second_cache_on_the_same_folder_is_refused_until_the_first_drops() {
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path().join("cache");
        let first = Cache::open(&dir).unwrap();
        let _inherited = first.lock.try_clone().unwrap();

        let busy = Cache::open(&dir);
        drop(first);

        assert!(
            matches!(busy, Err(CacheError::Busy { .. })),
            "{:?}",
            busy.err()
        );
        Cache::open(&dir).unwrap();
    }

    #[test]
    fn a_preview_reports_misses_without_creating_the_cache_or_its_parents() {
        let harness = Harness::new();
        let cell = harness.matrix.cells().next().unwrap();
        let parent = harness.directory.path().join("absent");

        let preview = CachePreview::open(&parent.join("cache")).unwrap();

        assert!(!preview.will_reuse(&cell, CachePolicy::Use).unwrap());
        assert!(!parent.exists());
    }

    #[test]
    fn a_preview_checks_hits_without_changing_permissions_or_sweeping() {
        use std::os::unix::fs::PermissionsExt;

        let harness = Harness::new();
        let cell = harness.matrix.cells().next().unwrap();
        let dir = harness.cache.dir.clone();
        let stored = harness.read(CachePolicy::Use, completed(1));
        drop(harness.cache);
        let pending = dir.join(".pending-x");
        let stale = dir.join(".stale-x");
        fs::create_dir(&pending).unwrap();
        fs::create_dir(&stale).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o750)).unwrap();

        let preview = CachePreview::open(&dir).unwrap();

        assert!(preview.will_reuse(&cell, CachePolicy::Use).unwrap());
        assert!(!preview.will_reuse(&cell, CachePolicy::Refresh).unwrap());
        fs::write(stored.path, "{}").unwrap();
        assert!(!preview.will_reuse(&cell, CachePolicy::Use).unwrap());
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o750);
        assert!(pending.exists() && stale.exists());
        assert!(matches!(Cache::open(&dir), Err(CacheError::Busy { .. })));
    }

    #[test]
    fn a_preview_refuses_a_linked_cache_folder() {
        let directory = tempfile::tempdir().unwrap();
        let link = directory.path().join("cache");
        std::os::unix::fs::symlink(directory.path(), &link).unwrap();

        assert!(CachePreview::open(&link).is_err());
    }

    #[test]
    fn opening_sweeps_what_a_dead_run_left_half_made() {
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path().join("cache");
        for left in [".pending-x1", ".stale-x2", "kept"] {
            fs::create_dir_all(dir.join(left).join("inner")).unwrap();
        }

        Cache::open(&dir).unwrap();

        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["kept"]);
    }

    #[test]
    fn the_key_holds_each_entry_id_beside_its_audio() {
        let harness = Harness::new();
        let renamed = matrix::fixture(
            &harness.directory.path().join("renamed"),
            Depths::Named(vec![DepthKind::Model]),
            "whisper",
            &["b"],
            Some(harness.model()),
        );

        assert_ne!(first_key(&harness.matrix), first_key(&renamed));
    }

    #[test]
    fn the_os_build_target_app_and_agreement_join_the_key() {
        let directory = tempfile::tempdir().unwrap();
        let corpus_dir = directory.path().join("short");
        fs::create_dir(&corpus_dir).unwrap();
        let key = |system: &str, application: Option<&str>, agreement: Option<&str>| {
            let driver = driver::fake(&directory.path().join("HEAD")).on_system(system);
            let matrix = Matrix::new(
                vec![driver],
                Depths::Named(vec![DepthKind::Pipeline]),
                vec![corpus::fixture(&corpus_dir, &["a"])],
                vec!["whisper".to_owned()],
                vec![Delivery::Streaming],
                Shared {
                    application: application.map(str::to_owned),
                    agreement: agreement.map(|s| s.parse().unwrap()),
                    ..Shared::default()
                },
            )
            .unwrap();
            first_key(&matrix)
        };

        let original = key("macOS 27.2", None, None);
        assert_ne!(original, key("macOS 27.2.1", None, None));
        assert_ne!(original, key("macOS 27.2", Some("com.apple.Notes"), None));
        let triple = key("macOS 27.2", None, Some("200x3"));
        assert_ne!(original, triple);
        assert_ne!(triple, key("macOS 27.2", None, Some("200x2")));
        assert_ne!(triple, key("macOS 27.2", None, Some("300x3")));
    }

    #[test]
    fn with_no_model_named_the_drivers_home_joins_the_key() {
        let directory = tempfile::tempdir().unwrap();
        let corpus_dir = directory.path().join("short");
        fs::create_dir(&corpus_dir).unwrap();
        driver::fake(&directory.path().join("HEAD"));
        let path = directory.path().join("HEAD/aria-bench-driver");
        let key = |home: &str, model: Option<PathBuf>| {
            let home = directory.path().join(home);
            let matrix = Matrix::new(
                vec![driver::Driver::open(&path, &home).unwrap()],
                Depths::Named(vec![DepthKind::Model]),
                vec![corpus::fixture(&corpus_dir, &["a"])],
                vec!["whisper".to_owned()],
                vec![Delivery::Streaming],
                Shared {
                    model,
                    ..Shared::default()
                },
            )
            .unwrap();
            first_key(&matrix)
        };
        let model = directory.path().join("model");
        fs::create_dir(&model).unwrap();

        assert_ne!(key("alice", None), key("bob", None));
        assert_eq!(key("alice", Some(model.clone())), key("bob", Some(model)));
    }
}
