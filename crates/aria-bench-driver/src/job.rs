use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{JOB_SCHEMA, Schema};
use aria_kit::primitives::private_fs;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "JobFile")]
pub struct Job {
    schema: u32,
    depth: Depth,
    engine: Engine,
    /// Readouts follow the order of these absolute WAV paths.
    entries: Vec<PathBuf>,
    /// Where the driver writes its readout. It must not exist yet.
    readout: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JobFile {
    schema: u32,
    depth: Depth,
    engine: Engine,
    entries: Vec<PathBuf>,
    readout: PathBuf,
}

impl TryFrom<JobFile> for Job {
    type Error = JobError;

    fn try_from(file: JobFile) -> Result<Self, JobError> {
        if file.schema != JOB_SCHEMA {
            return Err(JobError::Unsupported { found: file.schema });
        }
        Self::new(file.depth, file.engine, file.entries, file.readout)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Engine {
    pub backend: String,
    /// Omit to use the driver's default model.
    pub model: Option<PathBuf>,
    /// Omit to match the daemon's device selection.
    pub device: Option<Device>,
    /// Omit to use the driver's default language.
    pub language: Option<String>,
    pub python: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Depth {
    /// Decodes the entire recording.
    Model,
    /// Streams without speech detection.
    Stream,
    /// Applies built-in corrections without vocabulary.
    Pipeline {
        delivery: Delivery,
        #[serde(skip_serializing_if = "Option::is_none")]
        application: Option<String>,
    },
    /// Includes project and dictionary names.
    Vocabulary {
        delivery: Delivery,
        #[serde(skip_serializing_if = "Option::is_none")]
        application: Option<String>,
        names: VocabularyFiles,
    },
    /// Also removes fillers and backtracks.
    Cleaned {
        delivery: Delivery,
        #[serde(skip_serializing_if = "Option::is_none")]
        application: Option<String>,
        names: VocabularyFiles,
    },
}

impl Depth {
    pub const fn kind(&self) -> DepthKind {
        match self {
            Self::Model => DepthKind::Model,
            Self::Stream => DepthKind::Stream,
            Self::Pipeline { .. } => DepthKind::Pipeline,
            Self::Vocabulary { .. } => DepthKind::Vocabulary,
            Self::Cleaned { .. } => DepthKind::Cleaned,
        }
    }

    pub const fn name(&self) -> &'static str {
        self.kind().name()
    }

    pub fn application(&self) -> Option<&str> {
        match self {
            Self::Model | Self::Stream => None,
            Self::Pipeline { application, .. }
            | Self::Vocabulary { application, .. }
            | Self::Cleaned { application, .. } => application.as_deref(),
        }
    }

    pub const fn delivery(&self) -> Option<Delivery> {
        match self {
            Self::Model | Self::Stream => None,
            Self::Pipeline { delivery, .. }
            | Self::Vocabulary { delivery, .. }
            | Self::Cleaned { delivery, .. } => Some(*delivery),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DepthKind {
    Model,
    Stream,
    Pipeline,
    Vocabulary,
    Cleaned,
}

impl DepthKind {
    pub const ALL: [Self; 5] = [
        Self::Model,
        Self::Stream,
        Self::Pipeline,
        Self::Vocabulary,
        Self::Cleaned,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Stream => "stream",
            Self::Pipeline => "pipeline",
            Self::Vocabulary => "vocabulary",
            Self::Cleaned => "cleaned",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VocabularyFiles {
    pub project: Option<PathBuf>,
    /// One dictionary word per line.
    pub dictionary: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    Streaming,
    Complete,
}

impl Delivery {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Streaming => "streaming",
            Self::Complete => "complete",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Device {
    Cpu,
    Gpu,
}

impl Device {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Gpu => "gpu",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum JobError {
    #[error("job file {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("job schema {found} is not the schema {JOB_SCHEMA} this build reads")]
    Unsupported { found: u32 },
    #[error("job file {path} is malformed: {source}")]
    Malformed {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("job file {path} asks for what this build can't run: {source}")]
    Unreadable {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("job is invalid: {0}")]
    Invalid(String),
    #[error("job for {path} does not serialize: {source}")]
    Encode {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
}

impl Job {
    pub fn new(
        depth: Depth,
        engine: Engine,
        entries: Vec<PathBuf>,
        readout: PathBuf,
    ) -> Result<Self, JobError> {
        let job = Self {
            schema: JOB_SCHEMA,
            depth,
            engine,
            entries,
            readout,
        };
        job.validate()?;
        Ok(job)
    }

    pub const fn depth(&self) -> &Depth {
        &self.depth
    }

    pub const fn engine(&self) -> &Engine {
        &self.engine
    }

    pub fn entries(&self) -> &[PathBuf] {
        &self.entries
    }

    pub fn readout(&self) -> &Path {
        &self.readout
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.entries
            .iter()
            .map(|path| entry_id(path).expect("a job holds only entries with IDs"))
    }

    pub fn with_entries(&self, entries: Vec<PathBuf>, readout: PathBuf) -> Result<Self, JobError> {
        Self::new(self.depth.clone(), self.engine.clone(), entries, readout)
    }

    fn validate(&self) -> Result<(), JobError> {
        if self.entries.is_empty() {
            return Err(JobError::Invalid("it lists no entries".to_owned()));
        }
        let mut paths: Vec<&Path> = self.entries.iter().map(PathBuf::as_path).collect();
        paths.push(&self.readout);
        paths.extend(self.engine.model.as_deref());
        paths.extend(self.engine.python.as_deref());
        if let Depth::Vocabulary { names, .. } | Depth::Cleaned { names, .. } = &self.depth {
            paths.extend(names.project.as_deref());
            paths.extend(names.dictionary.as_deref());
        }
        if let Some(path) = paths.iter().find(|path| !path.is_absolute()) {
            return Err(JobError::Invalid(format!(
                "{} is not absolute",
                path.display()
            )));
        }
        let mut seen = HashSet::new();
        for path in &self.entries {
            let id = entry_id(path).ok_or_else(|| {
                JobError::Invalid(format!("{} has no UTF-8 file stem", path.display()))
            })?;
            if !seen.insert(id) {
                return Err(JobError::Invalid(format!("entry ID {id} repeats")));
            }
        }
        Ok(())
    }
}

pub fn entry_id(path: &Path) -> Option<&str> {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
}

pub fn write_job(path: &Path, job: &Job) -> Result<(), JobError> {
    let bytes = serde_json::to_vec_pretty(job).map_err(|source| JobError::Encode {
        path: path.to_owned(),
        source,
    })?;
    private_fs::write_new(path, &bytes).map_err(|source| JobError::Io {
        path: path.to_owned(),
        source,
    })
}

pub fn read_job(path: &Path) -> Result<Job, JobError> {
    let bytes = std::fs::read(path).map_err(|source| JobError::Io {
        path: path.to_owned(),
        source,
    })?;
    let malformed = |source| JobError::Malformed {
        path: path.to_owned(),
        source,
    };
    let Schema { schema } = serde_json::from_slice(&bytes).map_err(malformed)?;
    if schema != JOB_SCHEMA {
        return Err(JobError::Unsupported { found: schema });
    }
    let file: JobFile = serde_json::from_slice(&bytes).map_err(|source| {
        if source.classify() == serde_json::error::Category::Data {
            JobError::Unreadable {
                path: path.to_owned(),
                source,
            }
        } else {
            malformed(source)
        }
    })?;
    Job::try_from(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(directory: &Path) -> Job {
        Job::new(
            Depth::Vocabulary {
                application: Some("com.apple.Notes".into()),
                delivery: Delivery::Streaming,
                names: VocabularyFiles {
                    project: Some(directory.join("project")),
                    dictionary: None,
                },
            },
            Engine {
                backend: "parakeet".to_owned(),
                model: None,
                device: None,
                language: None,
                python: None,
            },
            vec![directory.join("a.wav"), directory.join("b.wav")],
            directory.join("readout.jsonl"),
        )
        .unwrap()
    }

    #[test]
    fn a_written_job_reads_back_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("job.json");
        let written = job(directory.path());

        write_job(&path, &written).unwrap();

        assert_eq!(read_job(&path).unwrap(), written);
        assert_eq!(
            read_job(&path).unwrap().ids().collect::<Vec<_>>(),
            ["a", "b"]
        );
    }

    #[test]
    fn a_job_of_another_format_is_unsupported_not_malformed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("job.json");
        std::fs::write(&path, r#"{"schema": 2, "depth": "telepathy"}"#).unwrap();

        assert!(matches!(
            read_job(&path),
            Err(JobError::Unsupported { found: 2 })
        ));
    }

    #[test]
    fn a_field_this_build_lacks_is_unreadable_not_malformed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("job.json");
        let mut value = serde_json::to_value(job(directory.path())).unwrap();
        value["pace"] = "realtime".into();
        std::fs::write(&path, value.to_string()).unwrap();

        assert!(
            matches!(read_job(&path), Err(JobError::Unreadable { .. })),
            "{:?}",
            read_job(&path)
        );
    }

    #[test]
    fn entries_require_absolute_paths_and_unique_ids() {
        let root = Path::new("/jobs");
        let job = job(root);
        for entries in [
            vec![root.join("a.wav"), root.join("x/a.wav")],
            vec![PathBuf::from("a.wav")],
        ] {
            let result = job.with_entries(entries, root.join("readout.jsonl"));
            assert!(matches!(result, Err(JobError::Invalid(_))));
        }
    }

    #[test]
    fn names_match_the_job_file_spelling() {
        for (value, name) in [
            (
                serde_json::to_value(Delivery::Streaming).unwrap(),
                Delivery::Streaming.name(),
            ),
            (
                serde_json::to_value(Delivery::Complete).unwrap(),
                Delivery::Complete.name(),
            ),
            (
                serde_json::to_value(Device::Cpu).unwrap(),
                Device::Cpu.name(),
            ),
            (
                serde_json::to_value(Device::Gpu).unwrap(),
                Device::Gpu.name(),
            ),
        ] {
            assert_eq!(value, name);
        }
    }

    #[test]
    fn a_job_deserialized_from_anywhere_is_checked() {
        let directory = tempfile::tempdir().unwrap();
        let mut value = serde_json::to_value(job(directory.path())).unwrap();
        value["entries"] = serde_json::json!(["a.wav"]);

        let relative = serde_json::from_value::<Job>(value);

        assert!(relative.is_err());
    }
}
