//! Only completed entry IDs belong on stdout.

use std::io::{self, Write};

const MAX_PROGRESS_LINE: usize = 4096;

pub fn report(out: &mut impl Write, id: &str) -> io::Result<()> {
    writeln!(out, "{id}")?;
    out.flush()
}

/// Only the next expected ID counts as progress.
pub struct ProgressReader<'a> {
    ids: &'a [&'a str],
    next: usize,
    line: Vec<u8>,
    overlong: bool,
}

impl<'a> ProgressReader<'a> {
    pub fn new(ids: &'a [&'a str]) -> Self {
        Self {
            ids,
            next: 0,
            line: Vec::new(),
            overlong: false,
        }
    }

    pub fn push(&mut self, bytes: &[u8], mut heard: impl FnMut(&str)) {
        for &byte in bytes {
            if byte != b'\n' {
                if self.line.len() < MAX_PROGRESS_LINE {
                    self.line.push(byte);
                } else {
                    self.overlong = true;
                }
                continue;
            }
            if let Some(id) = self
                .ids
                .get(self.next)
                .filter(|id| !self.overlong && id.as_bytes() == self.line)
            {
                heard(id);
                self.next += 1;
            }
            self.line.clear();
            self.overlong = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reader_hears_each_reported_entry_in_order() {
        let mut stdout = Vec::new();
        for id in ["a", "b"] {
            report(&mut stdout, id).unwrap();
        }
        let mut seen = Vec::new();

        ProgressReader::new(&["a", "b"]).push(&stdout, |id| seen.push(id.to_owned()));

        assert_eq!(seen, ["a", "b"]);
    }

    #[test]
    fn a_line_past_the_progress_limit_is_no_entry_id_whatever_it_starts_with() {
        let long = "x".repeat(MAX_PROGRESS_LINE);
        let stdout = format!("{long}tail\nb\n");
        let mut seen = Vec::new();

        let ids = [long.as_str(), "b"];
        ProgressReader::new(&ids).push(stdout.as_bytes(), |id| seen.push(id.to_owned()));

        assert!(seen.is_empty(), "{seen:?}");
    }
}
