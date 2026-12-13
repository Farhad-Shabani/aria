use std::path::Path;

use aria_testkit::artifact::fingerprint;

use super::{BuildError, io_error};

pub(super) const PART_PREFIX: &str = ".recording-";

pub(super) struct Row<'a> {
    pub(super) id: &'a str,
    pub(super) sha256: &'a str,
    pub(super) text: &'a str,
}

pub(super) fn parse(list: &str) -> Result<Vec<Row<'_>>, BuildError> {
    list.lines()
        .enumerate()
        .map(|(index, line)| {
            let mut fields = line.split('\t');
            match (fields.next(), fields.next(), fields.next(), fields.next()) {
                (Some(id), Some(sha256), Some(text), None) if !text.is_empty() => {
                    Ok(Row { id, sha256, text })
                }
                _ => Err(BuildError::MalformedList { line: index + 1 }),
            }
        })
        .collect()
}

pub(super) fn ensure(
    row: &Row<'_>,
    path: &Path,
    produce: impl FnOnce(&Path) -> Result<(), BuildError>,
) -> Result<(), BuildError> {
    if pinned(path, row.sha256)? {
        return Ok(());
    }
    let folder = path.parent().unwrap_or(Path::new("."));
    let staged = tempfile::Builder::new()
        .prefix(PART_PREFIX)
        .tempfile_in(folder)
        .map_err(io_error(folder))?
        .into_temp_path();
    produce(&staged)?;
    if !pinned(&staged, row.sha256)? {
        return Err(BuildError::Unpinned {
            id: row.id.to_owned(),
        });
    }
    staged
        .persist(path)
        .map_err(|error| io_error(path)(error.error))
}

pub(super) fn pinned(path: &Path, sha256: &str) -> Result<bool, BuildError> {
    if !path.is_file() {
        return Ok(false);
    }
    Ok(fingerprint(path)? == sha256)
}

pub(super) struct List<'a> {
    rows: std::vec::IntoIter<Row<'a>>,
}

impl<'a> List<'a> {
    pub(super) fn parse(list: &'a str) -> Result<Self, BuildError> {
        Ok(Self {
            rows: parse(list)?.into_iter(),
        })
    }

    pub(super) fn ensure(
        &mut self,
        id: &str,
        spoken: &str,
        wav: &Path,
        produce: impl FnOnce(&Path) -> Result<(), BuildError>,
    ) -> Result<(), BuildError> {
        let row = self
            .rows
            .next()
            .filter(|row| row.id == id && row.text == spoken)
            .ok_or_else(|| BuildError::Unlisted { id: id.to_owned() })?;
        ensure(&row, wav, produce)
    }

    pub(super) fn finish(mut self) -> Result<(), BuildError> {
        match self.rows.next() {
            Some(row) => Err(BuildError::Unbuilt {
                id: row.id.to_owned(),
            }),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::fs;

    use super::*;

    pub(in super::super) fn sha256(bytes: &[u8]) -> String {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), bytes).unwrap();
        fingerprint(file.path()).unwrap()
    }

    #[test]
    fn a_row_needs_three_fields_and_a_text() {
        assert_eq!(parse("a\tb\tc\n").unwrap().len(), 1);
        for list in ["a\tb\n", "a\tb\t\n", "a\tb\tc\td\n"] {
            assert!(matches!(
                parse(list),
                Err(BuildError::MalformedList { line: 1 })
            ));
        }
    }

    #[test]
    fn ensure_produces_a_missing_or_differing_file_and_checks_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("pinned");
        let sha256 = sha256(b"pinned");
        let row = Row {
            id: "one",
            sha256: &sha256,
            text: "x",
        };
        let write = |bytes: &'static [u8]| {
            move |path: &Path| {
                fs::write(path, bytes).unwrap();
                Ok(())
            }
        };

        ensure(&row, &path, write(b"pinned")).unwrap();
        ensure(&row, &path, |_| panic!("a pinned file is kept")).unwrap();

        fs::write(&path, "stale").unwrap();
        ensure(&row, &path, write(b"pinned")).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"pinned");

        fs::write(&path, "stale").unwrap();
        assert!(matches!(
            ensure(&row, &path, write(b"other")),
            Err(BuildError::Unpinned { id }) if id == "one"
        ));
        assert_eq!(fs::read(&path).unwrap(), b"stale");
        assert!(matches!(
            ensure(&row, &path, |_| Err(BuildError::Cancelled)),
            Err(BuildError::Cancelled)
        ));
        assert_eq!(fs::read(&path).unwrap(), b"stale");
    }
}
