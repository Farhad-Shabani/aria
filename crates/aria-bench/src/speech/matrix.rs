use std::collections::HashSet;
use std::path::PathBuf;

use aria_bench_driver::{Delivery, Depth, DepthKind, Device, Engine, JobError};
use aria_settings::config::backend::PARAKEET_MLX;

use super::corpus::Corpus;
use super::driver::{Driver, TimedJob};

pub fn depth(
    kind: DepthKind,
    delivery: Delivery,
    corpus: &Corpus,
    application: Option<&str>,
) -> Depth {
    match kind {
        DepthKind::Model => Depth::Model,
        DepthKind::Stream => Depth::Stream,
        DepthKind::Pipeline => Depth::Pipeline {
            delivery,
            application: application.map(str::to_owned),
        },
        DepthKind::Vocabulary => Depth::Vocabulary {
            delivery,
            application: application.map(str::to_owned),
            names: corpus.vocabulary().into(),
        },
        DepthKind::Cleaned => Depth::Cleaned {
            delivery,
            application: application.map(str::to_owned),
            names: corpus.vocabulary().into(),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Depths {
    /// Unsupported depths can be skipped if the engine completes another depth.
    All,
    /// An explicitly requested depth must succeed.
    Named(Vec<DepthKind>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    Named,
    All,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shared {
    pub application: Option<String>,
    pub agreement: Option<aria_bench_driver::AgreementProfile>,
    pub model: Option<PathBuf>,
    pub device: Option<Device>,
    pub language: Option<String>,
    pub python: Option<PathBuf>,
}

pub struct Matrix {
    application: Option<String>,
    drivers: Vec<Driver>,
    depths: Vec<DepthKind>,
    selection: Selection,
    corpora: Vec<Corpus>,
    engines: Vec<Engine>,
    deliveries: Vec<Delivery>,
}

#[derive(Debug)]
pub struct Cell<'m> {
    driver: &'m Driver,
    corpus: &'m Corpus,
    depth: Depth,
    engine: &'m Engine,
    selection: Selection,
}

impl Matrix {
    pub fn new(
        drivers: Vec<Driver>,
        depths: Depths,
        corpora: Vec<Corpus>,
        backends: Vec<String>,
        deliveries: Vec<Delivery>,
        shared: Shared,
    ) -> Result<Self, MatrixError> {
        let (depths, selection) = match depths {
            Depths::All => (DepthKind::ALL.to_vec(), Selection::All),
            Depths::Named(depths) => (depths, Selection::Named),
        };
        for (what, empty) in [
            ("driver", drivers.is_empty()),
            ("depth", depths.is_empty()),
            ("corpus", corpora.is_empty()),
            ("backend", backends.is_empty()),
            ("delivery", deliveries.is_empty()),
        ] {
            if empty {
                return Err(MatrixError::Missing(what));
            }
        }
        if shared.model.is_some() && backends.len() != 1 {
            return Err(MatrixError::ModelBackends(backends.len()));
        }
        if shared.agreement.is_some()
            && (depths.contains(&DepthKind::Model)
                || (deliveries.contains(&Delivery::Complete)
                    && depths.iter().any(|depth| *depth != DepthKind::Stream)))
        {
            return Err(MatrixError::Agreement);
        }
        if backends.iter().any(|name| name == PARAKEET_MLX) != shared.python.is_some() {
            return Err(MatrixError::Python);
        }
        for (what, path) in [("model", &shared.model), ("python", &shared.python)] {
            if let Some(path) = path.as_ref().filter(|path| !path.is_absolute()) {
                return Err(MatrixError::Relative {
                    what,
                    path: path.clone(),
                });
            }
        }
        validate_labels("driver", drivers.iter().map(Driver::label))?;
        unique("corpus", corpora.iter().map(Corpus::name))?;
        validate_labels("backend", backends.iter().map(String::as_str))?;
        unique("depth", depths.iter())?;
        unique(
            "delivery",
            deliveries.iter().map(|delivery| delivery.name()),
        )?;
        let engines = backends
            .into_iter()
            .map(|backend| Engine {
                agreement: shared.agreement,
                python: shared.python.clone().filter(|_| backend == PARAKEET_MLX),
                backend,
                model: shared.model.clone(),
                device: shared.device,
                language: shared.language.clone(),
            })
            .collect();
        let matrix = Self {
            application: shared.application,
            drivers,
            depths,
            selection,
            corpora,
            engines,
            deliveries,
        };
        unique(
            "results file",
            matrix.cells().map(|cell| cell.name().to_ascii_lowercase()),
        )?;
        Ok(matrix)
    }

    pub fn cells(&self) -> impl Iterator<Item = Cell<'_>> {
        self.drivers.iter().flat_map(move |driver| {
            self.depths.iter().flat_map(move |&kind| {
                let deliveries = match kind {
                    DepthKind::Model | DepthKind::Stream => &self.deliveries[..1],
                    _ => &self.deliveries[..],
                };
                self.corpora.iter().flat_map(move |corpus| {
                    self.engines.iter().flat_map(move |engine| {
                        deliveries.iter().map(move |&delivery| Cell {
                            driver,
                            corpus,
                            depth: depth(kind, delivery, corpus, self.application.as_deref()),
                            engine,
                            selection: self.selection,
                        })
                    })
                })
            })
        })
    }
}

fn validate_labels<'a>(
    what: &'static str,
    values: impl Iterator<Item = &'a str> + Clone,
) -> Result<(), MatrixError> {
    if let Some(value) = values.clone().find(|value| !super::valid_label(value)) {
        return Err(MatrixError::Label {
            what,
            value: value.to_owned(),
        });
    }
    unique(what, values)
}

fn unique<T: std::fmt::Debug + Eq + std::hash::Hash>(
    what: &'static str,
    values: impl Iterator<Item = T>,
) -> Result<(), MatrixError> {
    let mut seen = HashSet::new();
    for value in values {
        let shown = format!("{value:?}");
        if !seen.insert(value) {
            return Err(MatrixError::Repeated { what, value: shown });
        }
    }
    Ok(())
}

impl Cell<'_> {
    pub fn driver(&self) -> &Driver {
        self.driver
    }

    pub fn corpus(&self) -> &Corpus {
        self.corpus
    }

    pub fn depth(&self) -> &Depth {
        &self.depth
    }

    pub fn engine(&self) -> &Engine {
        self.engine
    }

    pub fn selection(&self) -> Selection {
        self.selection
    }

    pub fn name(&self) -> String {
        let mut name = format!(
            "{}-{}-{}-{}",
            self.driver.label(),
            self.depth.name(),
            self.corpus.name(),
            self.engine.backend
        );
        if let Some(delivery) = self.depth.delivery() {
            name.push('-');
            name.push_str(delivery.name());
        }
        name
    }

    pub(super) fn job(&self, readout: PathBuf) -> Result<TimedJob, JobError> {
        TimedJob::new(
            self.depth.clone(),
            self.engine.clone(),
            self.corpus
                .entries()
                .iter()
                .map(|entry| (entry.path.clone(), entry.duration)),
            readout,
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MatrixError {
    #[error("a run needs at least one {0}")]
    Missing(&'static str),
    #[error("a model path goes with exactly one backend, not {0}")]
    ModelBackends(usize),
    #[error("--agreement requires streaming delivery and cannot use the model depth")]
    Agreement,
    #[error("pass --python exactly when running parakeet-mlx")]
    Python,
    #[error("the {what} path {} is not absolute", path.display())]
    Relative { what: &'static str, path: PathBuf },
    #[error("{what} {value:?} can't name a results file: use letters, digits, `.`, `_`, or `-`")]
    Label { what: &'static str, value: String },
    #[error("{what} {value} is named twice")]
    Repeated { what: &'static str, value: String },
}

#[cfg(test)]
pub(crate) fn fixture(
    root: &std::path::Path,
    depths: Depths,
    backend: &str,
    ids: &[&str],
    model: Option<PathBuf>,
) -> Matrix {
    let corpus_dir = root.join("short");
    std::fs::create_dir_all(&corpus_dir).unwrap();
    Matrix::new(
        vec![super::driver::fake(&root.join("HEAD"))],
        depths,
        vec![super::corpus::fixture(&corpus_dir, ids)],
        vec![backend.to_owned()],
        vec![Delivery::Streaming],
        Shared {
            model,
            ..Shared::default()
        },
    )
    .unwrap()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::speech::{corpus, driver};

    fn job_names(
        depths: Depths,
        backends: &[&str],
        deliveries: &[Delivery],
        shared: Shared,
    ) -> Result<Vec<String>, MatrixError> {
        let directory = tempfile::tempdir().unwrap();
        let corpus_dir = directory.path().join("short");
        std::fs::create_dir(&corpus_dir).unwrap();
        let matrix = Matrix::new(
            vec![driver::fake(&directory.path().join("HEAD"))],
            depths,
            vec![corpus::fixture(&corpus_dir, &["a"])],
            backends
                .iter()
                .map(|backend| (*backend).to_owned())
                .collect(),
            deliveries.to_vec(),
            shared,
        )?;
        Ok(matrix.cells().map(|cell| cell.name()).collect())
    }

    #[test]
    fn only_mlx_jobs_receive_the_interpreter() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let python = root.join("python");
        let matrix = Matrix::new(
            vec![driver::fake(&root.join("HEAD"))],
            Depths::Named(vec![DepthKind::Model]),
            vec![corpus::fixture(root, &["a"])],
            vec!["parakeet".to_owned(), PARAKEET_MLX.to_owned()],
            vec![Delivery::Streaming],
            Shared {
                python: Some(python.clone()),
                ..Shared::default()
            },
        )
        .unwrap();

        let interpreters: Vec<_> = matrix
            .cells()
            .map(|cell| cell.engine().python.clone())
            .collect();
        assert_eq!(interpreters, [None, Some(python)]);
    }

    #[test]
    fn different_labels_must_produce_distinct_results_files_even_ignoring_case() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let corpus_at = |name: &str| {
            let path = root.join(name);
            std::fs::create_dir(&path).unwrap();
            corpus::fixture(&path, &["a"])
        };
        let result = Matrix::new(
            vec![
                driver::fake(&root.join("A")),
                driver::fake(&root.join("A-model-B")),
            ],
            Depths::Named(vec![DepthKind::Model]),
            vec![corpus_at("B-model-C"), corpus_at("C")],
            vec!["parakeet".to_owned()],
            vec![Delivery::Streaming],
            Shared::default(),
        );
        assert!(matches!(
            result,
            Err(MatrixError::Repeated {
                what: "results file",
                ..
            })
        ));

        let case = job_names(
            Depths::Named(vec![DepthKind::Model]),
            &["whisper", "Whisper"],
            &[Delivery::Streaming],
            Shared::default(),
        );
        assert!(matches!(
            case,
            Err(MatrixError::Repeated {
                what: "results file",
                ..
            })
        ));
    }

    #[test]
    fn agreement_checks_delivery_only_where_it_applies() {
        let jobs = |depths| {
            job_names(
                Depths::Named(depths),
                &["parakeet"],
                &[Delivery::Complete],
                Shared {
                    agreement: Some("200x3".parse().unwrap()),
                    ..Shared::default()
                },
            )
        };
        assert_eq!(
            jobs(vec![DepthKind::Stream]).unwrap(),
            ["HEAD-stream-short-parakeet"]
        );
        assert!(matches!(
            jobs(vec![DepthKind::Stream, DepthKind::Pipeline]),
            Err(MatrixError::Agreement)
        ));
    }

    #[test]
    fn deliveries_multiply_only_the_pipeline_depths() {
        let names = job_names(
            Depths::Named(vec![DepthKind::Model, DepthKind::Pipeline]),
            &["parakeet"],
            &[Delivery::Streaming, Delivery::Complete],
            Shared::default(),
        )
        .unwrap();

        assert_eq!(
            names,
            [
                "HEAD-model-short-parakeet",
                "HEAD-pipeline-short-parakeet-streaming",
                "HEAD-pipeline-short-parakeet-complete",
            ]
        );
    }

    #[test]
    fn all_expands_to_every_depth_and_marks_its_jobs() {
        let directory = tempfile::tempdir().unwrap();
        let matrix = fixture(directory.path(), Depths::All, "parakeet", &["a"], None);

        let depths: Vec<_> = matrix.cells().map(|cell| cell.depth().name()).collect();

        assert_eq!(
            depths,
            ["model", "stream", "pipeline", "vocabulary", "cleaned"]
        );
        assert!(
            matrix
                .cells()
                .all(|cell| cell.selection() == Selection::All)
        );
    }

    #[test]
    fn an_impossible_matrix_is_refused_before_anything_runs() {
        let model = Depths::Named(vec![DepthKind::Model]);
        type Refusal = fn(&MatrixError) -> bool;
        let cases: [(&str, Depths, &[&str], Shared, Refusal); 7] = [
            (
                "no depth",
                Depths::Named(Vec::new()),
                &["parakeet"],
                Shared::default(),
                |error| matches!(error, MatrixError::Missing("depth")),
            ),
            (
                "a repeated backend",
                model.clone(),
                &["parakeet", "parakeet"],
                Shared::default(),
                |error| {
                    matches!(
                        error,
                        MatrixError::Repeated {
                            what: "backend",
                            ..
                        }
                    )
                },
            ),
            (
                "a backend that can't name a file",
                model.clone(),
                &["../x"],
                Shared::default(),
                |error| {
                    matches!(
                        error,
                        MatrixError::Label {
                            what: "backend",
                            ..
                        }
                    )
                },
            ),
            (
                "missing interpreter",
                model.clone(),
                &[PARAKEET_MLX],
                Shared::default(),
                |error| matches!(error, MatrixError::Python),
            ),
            (
                "unused interpreter",
                model.clone(),
                &["parakeet"],
                Shared {
                    python: Some(PathBuf::from("/bin/python")),
                    ..Shared::default()
                },
                |error| matches!(error, MatrixError::Python),
            ),
            (
                "a relative model",
                model.clone(),
                &["parakeet"],
                Shared {
                    model: Some(Path::new("models/x").to_owned()),
                    ..Shared::default()
                },
                |error| matches!(error, MatrixError::Relative { what: "model", .. }),
            ),
            (
                "a model with two backends",
                model,
                &["whisper", "parakeet"],
                Shared {
                    model: Some(PathBuf::from("/models/whisper")),
                    ..Shared::default()
                },
                |error| matches!(error, MatrixError::ModelBackends(2)),
            ),
        ];
        for (label, depths, backends, shared, expected) in cases {
            let refused = job_names(depths, backends, &[Delivery::Streaming], shared);
            assert!(
                refused.as_ref().is_err_and(expected),
                "{label}: {refused:?}"
            );
        }
    }

    #[test]
    fn a_vocabulary_job_reads_the_corpus_inputs_and_its_entries() {
        let directory = tempfile::tempdir().unwrap();
        let corpus_dir = directory.path().join("short");
        std::fs::create_dir_all(corpus_dir.join("project")).unwrap();
        std::fs::write(corpus_dir.join("dictionary.txt"), "Adzviser\n").unwrap();
        let matrix = fixture(
            directory.path(),
            Depths::Named(vec![DepthKind::Vocabulary]),
            "parakeet",
            &["a"],
            None,
        );
        let entry = matrix.corpora[0].entries()[0].path.clone();
        let cell = matrix.cells().next().unwrap();

        let job = cell.job(directory.path().join("readout.jsonl")).unwrap();

        assert_eq!(job.request().entries(), [entry]);
        assert!(matches!(
            job.request().depth(),
            Depth::Vocabulary {
                delivery: Delivery::Streaming,
                names, ..
            } if names.project.as_deref() == Some(corpus_dir.join("project").as_path())
                && names.dictionary.as_deref()
                    == Some(corpus_dir.join("dictionary.txt").as_path())
        ));
    }
}
