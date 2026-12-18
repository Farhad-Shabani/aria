use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::Schema;
use aria_kit::primitives::private_fs;

#[derive(Debug)]
pub(crate) enum SealError {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    Encode {
        path: PathBuf,
        source: serde_json::Error,
    },
}

/// An owner-only part file beside an output that must not exist yet.
pub(crate) struct Reserved {
    path: PathBuf,
    part: PathBuf,
    file: Option<File>,
}

impl Reserved {
    pub(crate) fn create(path: &Path) -> Result<Self, SealError> {
        let part = part_path(path);
        let exists = path.try_exists().map_err(|source| SealError::Io {
            path: path.to_owned(),
            source,
        })?;
        if exists {
            return Err(SealError::Io {
                path: path.to_owned(),
                source: io::Error::from(io::ErrorKind::AlreadyExists),
            });
        }
        let file = private_fs::create_file(&part).map_err(|source| SealError::Io {
            path: part.clone(),
            source,
        })?;
        Ok(Self {
            path: path.to_owned(),
            part,
            file: Some(file),
        })
    }

    pub(crate) fn start(
        mut self,
        schema: u32,
        header: &impl Serialize,
    ) -> Result<Lines, SealError> {
        #[derive(Serialize)]
        struct Stamped<'a, H> {
            schema: u32,
            #[serde(flatten)]
            header: &'a H,
        }

        let Some(file) = self.file.take() else {
            unreachable!("only `start` takes the file, and it consumes the value");
        };
        let mut lines = Lines {
            path: std::mem::take(&mut self.path),
            part: std::mem::take(&mut self.part),
            file: BufWriter::new(file),
        };
        lines.push(&Stamped { schema, header })?;
        Ok(lines)
    }
}

impl Drop for Reserved {
    fn drop(&mut self) {
        if self.file.take().is_some() {
            let _ = std::fs::remove_file(&self.part);
        }
    }
}

/// Flush each line so a crash preserves completed work.
pub(crate) struct Lines {
    path: PathBuf,
    part: PathBuf,
    file: BufWriter<File>,
}

impl Lines {
    pub(crate) fn push(&mut self, value: &impl Serialize) -> Result<(), SealError> {
        let mut bytes = serde_json::to_vec(value).map_err(|source| SealError::Encode {
            path: self.path.clone(),
            source,
        })?;
        bytes.push(b'\n');
        self.file
            .write_all(&bytes)
            .and_then(|()| self.file.flush())
            .map_err(|source| SealError::Io {
                path: self.part.clone(),
                source,
            })
    }

    /// A hard link prevents overwriting a competing output.
    pub(crate) fn finish(mut self) -> Result<(), SealError> {
        let io = |source| SealError::Io {
            path: self.path.clone(),
            source,
        };
        self.file.flush().map_err(io)?;
        self.file.get_ref().sync_all().map_err(io)?;
        std::fs::hard_link(&self.part, &self.path).map_err(io)?;
        std::fs::remove_file(&self.part).map_err(io)
    }
}

/// Where a driver writes the output at `path` until it finishes it.
pub fn part_path(path: &Path) -> PathBuf {
    let mut part = path.as_os_str().to_owned();
    part.push(".part");
    PathBuf::from(part)
}

fn read_header<H: DeserializeOwned>(path: &Path, line: &[u8], schema: u32) -> Result<H, LineError> {
    let malformed = |source| LineError::Malformed {
        path: path.to_owned(),
        line: 1,
        source,
    };
    let mut value: serde_json::Value = serde_json::from_slice(line).map_err(malformed)?;
    let Schema { schema: found } = Schema::deserialize(&value).map_err(malformed)?;
    if found != schema {
        return Err(LineError::Unsupported { found });
    }
    if let Some(fields) = value.as_object_mut() {
        fields.remove("schema");
    }
    H::deserialize(value).map_err(malformed)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Coverage {
    Complete,
    /// The whole lines a stopped writer left in its part file.
    Prefix,
}

/// Why lines could not be read, before any row's own checks.
pub(crate) enum LineError {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    Unsupported {
        found: u32,
    },
    Malformed {
        path: PathBuf,
        line: usize,
        source: serde_json::Error,
    },
    Torn {
        path: PathBuf,
        line: usize,
    },
}

/// Reads the header stamped with `schema`, then each row, which `check` sees
/// with its line number before it is kept. `None` when there is no header,
/// or no file to a `Prefix` read.
pub(crate) fn read_lines<H, R, E>(
    path: &Path,
    schema: u32,
    coverage: Coverage,
    mut check: impl FnMut(usize, &R) -> Result<(), E>,
) -> Result<Option<(H, Vec<R>)>, E>
where
    H: DeserializeOwned,
    R: DeserializeOwned,
    E: From<LineError>,
{
    let io = |source| LineError::Io {
        path: path.to_owned(),
        source,
    };
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if coverage == Coverage::Prefix && error.kind() == io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(io(error).into()),
    };
    let mut reader = BufReader::new(file);
    let mut header = None;
    let mut rows = Vec::new();
    // A crash can split a UTF-8 character.
    let mut buffer = Vec::new();
    for number in 1.. {
        buffer.clear();
        if reader.read_until(b'\n', &mut buffer).map_err(io)? == 0 {
            break;
        }
        let Some(line) = buffer.strip_suffix(b"\n") else {
            if coverage == Coverage::Prefix {
                break;
            }
            return Err(LineError::Torn {
                path: path.to_owned(),
                line: number,
            }
            .into());
        };
        if number == 1 {
            header = Some(read_header(path, line, schema)?);
            continue;
        }
        let malformed = |source| LineError::Malformed {
            path: path.to_owned(),
            line: number,
            source,
        };
        let row = serde_json::from_slice(line).map_err(malformed)?;
        check(number, &row)?;
        rows.push(row);
    }
    Ok(header.map(|header| (header, rows)))
}
