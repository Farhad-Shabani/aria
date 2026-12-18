//! `run.json`: what a latency run ran and how its blocks ended, so
//! `latency compare` can score it again. A field block's field file beside
//! it holds what the field saw of each trial.

use std::collections::BTreeMap;
use std::path::PathBuf;

use aria_bench_driver::OutputEdit;
use serde::{Deserialize, Serialize};

use super::block::BlockEnd;
use super::run::{Settings, WARM_UP};
use super::schedule::Side;
use crate::speech::driver::Driver;

pub(super) const RUN_FILE: &str = "run.json";
pub(super) const VERSION: u32 = 4;
/// Bump this whenever the rules for matching receipts, scoring trials or
/// gating change, so a run is never scored again under rules it wasn't
/// scored by.
pub(super) const SCORING: u32 = 2;

/// The one field every version of `run.json` holds, read before the rest so
/// an old record is refused by its version.
#[derive(Deserialize)]
pub(super) struct Versioned {
    pub(super) version: u32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RunFile {
    pub(super) version: u32,
    pub(super) scoring: u32,
    pub(super) corpus: CorpusRecord,
    /// Each entry's alignment hash, by entry ID.
    pub(super) alignments: BTreeMap<String, String>,
    pub(super) settings: Settings,
    pub(super) baseline: DriverRecord,
    pub(super) candidate: DriverRecord,
    pub(super) blocks: Vec<BlockRecord>,
    pub(super) text: TextRecord,
}

/// What became of the text the run's trials typed, which comparing needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TextRecord {
    Retained,
    /// Deleted once `report.json` was written.
    DeletedAfterReport,
    /// Deleted after scoring failed, so no report holds the run.
    DeletedUnscored,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CorpusRecord {
    pub(super) name: String,
    pub(super) folder: PathBuf,
    pub(super) sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DriverRecord {
    pub(super) label: String,
    pub(super) sha256: String,
    pub(super) system: String,
}

impl From<&Driver> for DriverRecord {
    fn from(driver: &Driver) -> Self {
        Self {
            label: driver.label().to_owned(),
            sha256: driver.sha256().to_owned(),
            system: driver.system().to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SideRecord {
    Baseline,
    Candidate,
}

impl From<Side> for SideRecord {
    fn from(side: Side) -> Self {
        match side {
            Side::Baseline => Self::Baseline,
            Side::Candidate => Self::Candidate,
        }
    }
}

impl From<SideRecord> for Side {
    fn from(side: SideRecord) -> Self {
        match side {
            SideRecord::Baseline => Self::Baseline,
            SideRecord::Candidate => Self::Candidate,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BlockRecord {
    pub(super) side: SideRecord,
    /// The timeline's file name in the run folder.
    pub(super) timeline: String,
    /// What the field saw of each trial, for a field block.
    pub(super) field: Option<String>,
    /// The scheduled trials, after the warm-up.
    pub(super) trials: Vec<TrialRecord>,
    pub(super) ended: Ended,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TrialRecord {
    pub(super) trial: u64,
    pub(super) entry: usize,
    pub(super) id: String,
    pub(super) repeat: u32,
    pub(super) padding: u64,
}

/// The IDs a block's driver runs, warm-up first.
pub(super) fn block_ids(trials: &[TrialRecord]) -> impl Iterator<Item = u64> + '_ {
    std::iter::once(WARM_UP).chain(trials.iter().map(|trial| trial.trial))
}

/// What the field saw of one trial, kept privately beside its timeline.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FieldRecord {
    pub(super) trial: u64,
    pub(super) edits: Vec<OutputEdit>,
    pub(super) final_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Ended {
    Complete,
    Failed {
        reason: String,
    },
    Crashed {
        reason: String,
    },
    Refused {
        reason: String,
    },
    Unreceived {
        trial: u64,
    },
    Untrusted {
        trial: u64,
        reason: String,
    },
    Broken {
        reason: String,
    },
    /// An earlier field block stopped, so this one never ran.
    Unrun,
}

impl From<&BlockEnd> for Ended {
    fn from(end: &BlockEnd) -> Self {
        match end {
            BlockEnd::Complete => Self::Complete,
            BlockEnd::Failed(status) => Self::Failed {
                reason: format!("driver {status}"),
            },
            BlockEnd::Crashed(ending) => Self::Crashed {
                reason: ending.to_string(),
            },
            BlockEnd::Refused(status) => Self::Refused {
                reason: format!("driver {status}"),
            },
            BlockEnd::Unreceived { trial } => Self::Unreceived { trial: *trial },
            BlockEnd::Untrusted { trial, reason } => Self::Untrusted {
                trial: *trial,
                reason: reason.clone(),
            },
            BlockEnd::Broken { reason } => Self::Broken {
                reason: reason.clone(),
            },
        }
    }
}
