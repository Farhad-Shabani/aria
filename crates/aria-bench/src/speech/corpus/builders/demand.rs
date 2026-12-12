//! DEMAND room noise under CC BY-SA 3.0: <https://zenodo.org/records/1227121>.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use aria_kit::primitives::cancel::CancelToken;

use super::pins::{ensure, parse};
use super::{BuildError, create_dir, io_error};
use crate::fetch::{self, require, run_tool};

const LIST: &str = include_str!("../../../../corpus/demand-noise.tsv");
const RECORD_URL: &str = "https://zenodo.org/records/1227121/files";
const CHANNEL: &str = "ch01.wav";
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(5 * 60);

pub(super) fn fetch(output: &Path, cancel: &CancelToken) -> Result<Vec<PathBuf>, BuildError> {
    let output = &std::path::absolute(output).map_err(io_error(output))?;
    fetch_from(LIST, output, |environment, wav| {
        download(environment, wav, cancel)
    })
}

/// `download` writes the WAV for an environment to the given path.
fn fetch_from(
    list: &str,
    output: &Path,
    mut download: impl FnMut(&str, &Path) -> Result<(), BuildError>,
) -> Result<Vec<PathBuf>, BuildError> {
    let rows = parse(list)?;
    create_dir(output)?;
    let mut recordings = Vec::with_capacity(rows.len());
    for row in &rows {
        let wav = output.join(format!("{}.wav", row.id));
        ensure(row, &wav, |wav| download(row.id, wav))?;
        recordings.push(wav);
    }
    Ok(recordings)
}

/// Staged beside `wav`, so the rename never crosses a filesystem.
fn download(environment: &str, wav: &Path, cancel: &CancelToken) -> Result<(), BuildError> {
    require("unzip", "-v", cancel)?;
    let directory = wav.parent().unwrap_or(Path::new("."));
    let staging = tempfile::tempdir_in(directory).map_err(io_error(directory))?;
    let archive = staging.path().join("noise.zip");
    fetch::download(
        &format!("{RECORD_URL}/{environment}_16k.zip"),
        &archive,
        cancel,
    )?;
    let mut unzip = Command::new("unzip");
    unzip
        .arg("-q")
        .arg(&archive)
        .arg(format!("{environment}/{CHANNEL}"))
        .arg("-d")
        .arg(staging.path());
    run_tool("unzip", &mut unzip, EXTRACT_TIMEOUT, cancel)?;
    let extracted = staging.path().join(environment).join(CHANNEL);
    fs::rename(&extracted, wav).map_err(io_error(wav))
}

#[cfg(test)]
mod tests {
    use super::super::pins::tests::sha256;
    use super::*;

    #[test]
    fn a_download_that_matches_the_list_lands_as_the_environment_wav() {
        let output = tempfile::tempdir().unwrap();
        let sha256 = sha256(b"pinned noise");
        let list = format!("DKITCHEN\t{sha256}\tkitchen\nNPARK\t{sha256}\tpark\n");

        fs::write(output.path().join("STRAY.wav"), b"stray noise").unwrap();

        let recordings = fetch_from(&list, output.path(), |_, wav| {
            fs::write(wav, b"pinned noise").unwrap();
            Ok(())
        })
        .unwrap();

        assert_eq!(
            recordings,
            [
                output.path().join("DKITCHEN.wav"),
                output.path().join("NPARK.wav")
            ]
        );
        assert_eq!(
            fs::read(output.path().join("NPARK.wav")).unwrap(),
            b"pinned noise"
        );
    }
}
