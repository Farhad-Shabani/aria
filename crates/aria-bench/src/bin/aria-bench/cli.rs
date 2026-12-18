//! What the `stt` and `latency` commands share: where the workspace keeps
//! corpora and drivers, the engine flags, and how a command exits.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context;
use aria_bench::interrupt::Interrupt;
use aria_bench::speech::corpus::{self, CorpusError};
use aria_bench::speech::driver::Driver;
use aria_bench_driver::{Delivery, Device};
use clap::ValueEnum;

use crate::flag_path::expand;

const DRIVER: &str = "aria-bench-driver";
pub(crate) const DRIVERS: &str = "build/drivers";
pub(crate) const CORPORA: &str = "build/corpora";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum DeviceArg {
    Auto,
    Cpu,
    Gpu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum DeliveryArg {
    Streaming,
    Complete,
}

impl From<DeliveryArg> for Delivery {
    fn from(delivery: DeliveryArg) -> Self {
        match delivery {
            DeliveryArg::Streaming => Self::Streaming,
            DeliveryArg::Complete => Self::Complete,
        }
    }
}

impl DeviceArg {
    pub(crate) const fn device(self) -> Option<Device> {
        match self {
            Self::Auto => None,
            Self::Cpu => Some(Device::Cpu),
            Self::Gpu => Some(Device::Gpu),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exit {
    Clean,
    Failed,
    Usage,
    /// The command measured but judged nothing.
    Measured,
    Interrupted,
}

impl Exit {
    pub(crate) const fn code(self) -> u8 {
        match self {
            Self::Clean => 0,
            Self::Failed => 1,
            Self::Usage => 2,
            Self::Measured => 3,
            Self::Interrupted => 130,
        }
    }
}

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> Self {
        Self::from(exit.code())
    }
}

#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) exit: Exit,
    pub(crate) error: anyhow::Error,
}

pub(crate) fn usage(error: impl Into<anyhow::Error>) -> Failure {
    Failure {
        exit: Exit::Usage,
        error: error.into(),
    }
}

pub(crate) fn failed(error: impl Into<anyhow::Error>) -> Failure {
    Failure {
        exit: Exit::Failed,
        error: error.into(),
    }
}

pub(crate) fn arm_interrupt() -> Result<Interrupt, Failure> {
    Interrupt::arm()
        .context("failed to catch Ctrl-C")
        .map_err(failed)
}

pub(crate) fn named_corpus_folder(root: &Path, name: &str) -> Result<PathBuf, CorpusError> {
    corpus::validate_name(name)?;
    Ok(root.join(CORPORA).join(name))
}

/// A name means build/corpora/NAME. A value holding `/` is the corpus folder.
pub(crate) fn corpus_folder(value: &str, root: &Path) -> anyhow::Result<PathBuf> {
    Ok(match locate(value)? {
        Location::Given(path) => path,
        Location::Named(name) => named_corpus_folder(root, name)?,
    })
}

pub(crate) fn open_driver(value: &str, drivers: &Path, home: &Path) -> anyhow::Result<Driver> {
    match locate(value)? {
        Location::Given(path) => {
            Driver::open(&path, home).with_context(|| format!("driver {}", path.display()))
        }
        Location::Named(name) => {
            Driver::open(&drivers.join(name).join(DRIVER), home).with_context(|| {
                format!("driver {value} is missing or unusable; `just driver` builds HEAD's")
            })
        }
    }
}

enum Location<'a> {
    Given(PathBuf),
    Named(&'a str),
}

fn locate(value: &str) -> anyhow::Result<Location<'_>> {
    if value.contains('/') {
        absolute(value).map(Location::Given)
    } else {
        Ok(Location::Named(value))
    }
}

pub(crate) fn absolute(value: &str) -> anyhow::Result<PathBuf> {
    let path = expand(value)?;
    std::path::absolute(&path).with_context(|| format!("{} has no absolute form", path.display()))
}

pub(crate) fn workspace_root() -> anyhow::Result<PathBuf> {
    let start = std::env::current_dir().context("no working directory")?;
    for folder in start.ancestors() {
        let manifest = folder.join("Cargo.toml");
        let text = match std::fs::read_to_string(&manifest) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).context(manifest.display().to_string()),
        };
        if text.lines().any(|line| line.trim() == "[workspace]") {
            return Ok(folder.to_owned());
        }
    }
    anyhow::bail!(
        "no Cargo workspace at or above {}; build/ is found from the workspace root",
        start.display()
    )
}
