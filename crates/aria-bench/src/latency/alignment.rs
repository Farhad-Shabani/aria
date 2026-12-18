//! Where each spoken word of an entry ends, and how the entry writes it.
//!
//! An aligner run outside the bench writes one file per entry, at
//! `alignments/<entry id>.json` in the corpus folder. Word times are sample
//! positions on the entry's canonical 16 kHz audio, so they never depend on
//! the recognizer being measured.
//!
//! ```json
//! {
//!   "version": 1,
//!   "audio_sha256": "…",
//!   "aligner": "montreal-forced-aligner 3.2 english_us_arpa",
//!   "comparison": "exact",
//!   "words": [
//!     { "spoken": "twenty", "speaker": "owner", "start": 1200, "end": 1680 },
//!     { "spoken": "five", "speaker": "owner", "start": 4200, "end": 4880 }
//!   ],
//!   "groups": [{ "words": 2, "written": "25", "counts": true }]
//! }
//! ```
//!
//! Groups take the words in order. A group the bench times `counts`; one that
//! does not, such as another speaker's turn, still takes part in matching. A
//! group without a written form, such as a removed filler, is never expected
//! in the field.
//!
//! An `exact` alignment of an entry with a written reference must write it:
//! its counted groups' written forms, in order, are the reference, whatever
//! the spacing between groups. So an edited reference refuses the alignment
//! made from the old one.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::ops::Range;
use std::path::PathBuf;

use aria_kit::audio::{CANONICAL_SAMPLE_RATE, canonical_samples};
use aria_kit::primitives::private_fs::{self, PrivateDirectoryError};
use aria_testkit::artifact::{ArtifactError, fingerprint_value};
use serde::{Deserialize, Serialize};

use super::Comparison;
use super::edits::words;
use crate::speech::corpus::{Corpus, CorpusEntry};
use crate::word_errors::words as normalized_words;

const FOLDER: &str = "alignments";
const VERSION: u32 = 1;
/// The speaker of every word an aligner times without speaker labels.
const SPEAKER: &str = "speaker";
/// The words a speaker says a symbol inside a written word with, as the `-`
/// of `aria-kit`. The longer name of a symbol comes first.
const SYMBOL_NAMES: &[(&[&str], char)] = &[
    (&["forward", "slash"], '/'),
    (&["slash"], '/'),
    (&["dash"], '-'),
    (&["hyphen"], '-'),
    (&["dot"], '.'),
    (&["underscore"], '_'),
];
/// The most spoken words one written form takes: a number said in full, as
/// "nineteen hundred and ninety nine".
const MOST_SPOKEN: usize = 8;
/// The most written words one written form takes: a word said as several,
/// as `going to` for "gonna", or a bare mark beside a word.
const MOST_WRITTEN: usize = 3;

/// How long one canonical sample lasts.
pub const SAMPLE_NANOS: u64 = 1_000_000_000 / CANONICAL_SAMPLE_RATE as u64;

/// A validated alignment of one entry.
#[derive(Debug, Clone)]
pub(super) struct Alignment {
    file: File,
    sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    version: u32,
    audio_sha256: String,
    aligner: String,
    comparison: Comparison,
    words: Vec<Word>,
    groups: Vec<Group>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Word {
    spoken: String,
    speaker: String,
    start: u64,
    end: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    words: usize,
    written: Option<String>,
    counts: bool,
}

/// One group of an alignment, with the words it takes.
#[derive(Clone, Copy)]
pub(super) struct Grouped<'a> {
    group: &'a Group,
    words: &'a [Word],
}

impl<'a> Grouped<'a> {
    /// How the entry writes these words. `None` when it writes nothing for
    /// them.
    pub(super) fn written(self) -> Option<&'a str> {
        self.group.written.as_deref()
    }

    /// Whether the bench times these words.
    pub(super) const fn counts(self) -> bool {
        self.group.counts
    }

    /// Each word as it was said.
    pub(super) fn spoken(self) -> impl Iterator<Item = &'a str> {
        self.words.iter().map(|word| word.spoken.as_str())
    }

    /// The sample each word ends at.
    pub(super) fn ends(self) -> impl Iterator<Item = u64> + 'a {
        self.words.iter().map(|word| word.end)
    }
}

impl Alignment {
    /// Where the alignment of `entry` lives in `corpus`.
    pub(super) fn path(corpus: &Corpus, entry: &CorpusEntry) -> PathBuf {
        corpus
            .folder()
            .join(FOLDER)
            .join(format!("{}.json", entry.id))
    }

    /// The alignment of `entry` in `corpus`, or `None` when the entry has
    /// none.
    pub(super) fn load(
        corpus: &Corpus,
        entry: &CorpusEntry,
    ) -> Result<Option<Self>, AlignmentError> {
        let path = Self::path(corpus, entry);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(AlignmentError::Read { path, source }),
        };
        Self::parse(
            &text,
            &entry.audio_sha256,
            canonical_samples(entry.duration),
            entry.written.as_deref(),
        )
        .map(Some)
        .map_err(|reason| AlignmentError::Invalid { path, reason })
    }

    fn parse(
        text: &str,
        audio_sha256: &str,
        samples: u64,
        written: Option<&str>,
    ) -> Result<Self, InvalidAlignment> {
        let file: File = serde_json::from_str(text).map_err(InvalidAlignment::Json)?;
        file.validate(audio_sha256, samples, written)?;
        let sha256 = fingerprint_value(&file).map_err(InvalidAlignment::Hash)?;
        Ok(Self { file, sha256 })
    }

    /// Writes the alignment of an entry whose words are timed one by one.
    /// Each group takes its written form from the entry's written reference
    /// and is compared exactly. Without a written reference, or with one
    /// that can't be laid over the spoken words, each word is written as
    /// spoken and compared case-folded, a weaker check the score carries;
    /// the second case also returns where the reference didn't fit. Refuses
    /// to replace an existing alignment.
    pub(super) fn write(
        corpus: &Corpus,
        entry: &CorpusEntry,
        aligner: &str,
        words: Vec<(String, Range<u64>)>,
    ) -> Result<(PathBuf, Option<Unplaced>), AlignmentError> {
        let path = Self::path(corpus, entry);
        let folder = corpus.folder().join(FOLDER);
        let spoken: Vec<&str> = words.iter().map(|(word, _)| word.as_str()).collect();
        let derived = entry
            .written
            .as_deref()
            .map(|written| written_groups(&spoken, written));
        let (comparison, groups, unplaced) = match derived {
            Some(Ok(groups)) => (Comparison::Exact, groups, None),
            derived => (
                Comparison::CaseFolded,
                spoken
                    .iter()
                    .map(|&word| Group {
                        words: 1,
                        written: Some(word.to_owned()),
                        counts: true,
                    })
                    .collect(),
                derived.and_then(Result::err),
            ),
        };
        let file = File {
            version: VERSION,
            audio_sha256: entry.audio_sha256.clone(),
            aligner: aligner.to_owned(),
            comparison,
            groups,
            words: words
                .into_iter()
                .map(|(spoken, samples)| Word {
                    spoken,
                    speaker: SPEAKER.to_owned(),
                    start: samples.start,
                    end: samples.end,
                })
                .collect(),
        };
        file.validate(
            &entry.audio_sha256,
            canonical_samples(entry.duration),
            entry.written.as_deref(),
        )
        .map_err(|reason| AlignmentError::Invalid {
            path: path.clone(),
            reason,
        })?;
        let bytes = serde_json::to_vec_pretty(&file).map_err(|source| AlignmentError::Write {
            path: path.clone(),
            source: source.into(),
        })?;
        private_fs::prepare_directory(&folder).map_err(|source| AlignmentError::Folder {
            path: folder.clone(),
            source,
        })?;
        private_fs::write_new(&path, &bytes).map_err(|source| AlignmentError::Write {
            path: path.clone(),
            source,
        })?;
        Ok((path, unplaced))
    }

    /// Identifies the alignment's content, whatever its formatting.
    pub(super) fn sha256(&self) -> &str {
        &self.sha256
    }

    /// How receipts are matched against the written forms.
    pub(super) const fn comparison(&self) -> Comparison {
        self.file.comparison
    }

    /// Where the last word of any speaker whose words count ends, in
    /// samples.
    pub(super) fn speech_end(&self) -> Option<u64> {
        let counted: HashSet<&str> = self
            .groups()
            .filter(|group| group.counts())
            .flat_map(|group| group.words)
            .map(|word| word.speaker.as_str())
            .collect();
        self.file
            .words
            .iter()
            .filter(|word| counted.contains(word.speaker.as_str()))
            .map(|word| word.end)
            .max()
    }

    /// Each group in order, with the words it takes.
    pub(super) fn groups(&self) -> impl Iterator<Item = Grouped<'_>> {
        let mut start = 0;
        self.file.groups.iter().map(move |group| {
            let words = &self.file.words[start..start + group.words];
            start += group.words;
            Grouped { group, words }
        })
    }
}

pub(super) fn signed(nanos: u64) -> i64 {
    i64::try_from(nanos).expect("a monotonic clock reading fits in i64 nanoseconds")
}

impl File {
    fn validate(
        &self,
        audio_sha256: &str,
        samples: u64,
        written: Option<&str>,
    ) -> Result<(), InvalidAlignment> {
        if self.version != VERSION {
            return Err(InvalidAlignment::Version(self.version));
        }
        if self.audio_sha256 != audio_sha256 {
            return Err(InvalidAlignment::OtherAudio);
        }
        if self.aligner.trim().is_empty() {
            return Err(InvalidAlignment::NoAligner);
        }
        if self.words.is_empty() {
            return Err(InvalidAlignment::NoWords);
        }
        let mut speaking_until: HashMap<&str, u64> = HashMap::new();
        let mut previous_start = 0;
        for (index, word) in self.words.iter().enumerate() {
            if word.spoken.is_empty() || word.spoken.contains(char::is_whitespace) {
                return Err(InvalidAlignment::NotOneWord { word: index });
            }
            if word.start >= word.end || word.end > samples {
                return Err(InvalidAlignment::Samples {
                    word: index,
                    samples,
                });
            }
            if word.start < previous_start {
                return Err(InvalidAlignment::OutOfOrder { word: index });
            }
            previous_start = word.start;
            let until = speaking_until.entry(&word.speaker).or_default();
            if word.start < *until {
                return Err(InvalidAlignment::Overlap { word: index });
            }
            *until = word.end;
        }

        let mut grouped: usize = 0;
        for (index, group) in self.groups.iter().enumerate() {
            if group.words == 0 {
                return Err(InvalidAlignment::EmptyGroup { group: index });
            }
            grouped = grouped
                .checked_add(group.words)
                .filter(|&grouped| grouped <= self.words.len())
                .ok_or(InvalidAlignment::Overgrouped { group: index })?;
            match &group.written {
                Some(written) if words(written).is_empty() => {
                    return Err(InvalidAlignment::NoWrittenWords { group: index });
                }
                None if group.counts => {
                    return Err(InvalidAlignment::Unwritten { group: index });
                }
                _ => {}
            }
        }
        if grouped != self.words.len() {
            return Err(InvalidAlignment::Ungrouped {
                words: self.words.len(),
                grouped,
            });
        }
        if self.comparison == Comparison::Exact
            && let Some(written) = written
            && !self.writes(written)
        {
            return Err(InvalidAlignment::WrittenDiffers);
        }
        Ok(())
    }

    /// Whether the counted groups' written forms, in order, are `reference`,
    /// whatever the spacing between groups. Groups that don't count, such as
    /// another speaker's turn, are not the entry's to write.
    fn writes(&self, reference: &str) -> bool {
        let mut rest = reference;
        for group in self.groups.iter().filter(|group| group.counts) {
            let Some(written) = &group.written else {
                continue;
            };
            match rest.trim_start().strip_prefix(written.trim()) {
                Some(after) => rest = after,
                None => return false,
            }
        }
        rest.trim().is_empty()
    }
}

/// Where an entry's written reference didn't fit its spoken words: the first
/// place, from the start, that no written form covers.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Unplaced {
    #[error("spoken {spoken:?} does not say written {written:?}")]
    Apart { spoken: String, written: String },
    #[error("the written reference does not write spoken {0:?}")]
    Spoken(String),
    #[error("no spoken word says written {0:?}")]
    Written(String),
}

/// Groups `spoken` under the words of `written` that say them, each group as
/// few words as possible: "twenty five" takes `25`, "aria dash kit" takes
/// `aria-kit`, and "do not" takes `don't`. Every spoken and written word must
/// find a group, so a reference that drops a filler or a repeat gives none.
fn written_groups(spoken: &[&str], written: &str) -> Result<Vec<Group>, Unplaced> {
    let tokens = token_ranges(written);
    // The normalizer drops fillers, so a group could otherwise hide one and
    // time it as a written word.
    let sayable: Vec<bool> = spoken.iter().map(|word| !key(word).is_empty()).collect();
    // A state is (spoken words placed, written words placed). Every group
    // places at least one of each, so all of a state's predecessors pop
    // before it does.
    let mut reached = BTreeMap::from([((0, 0), (0_usize, (0, 0)))]);
    let mut previous = HashMap::new();
    let mut furthest = (0, 0);
    while let Some(((said, wrote), (groups, before))) = reached.pop_first() {
        previous.insert((said, wrote), before);
        if (said + wrote, said) > (furthest.0 + furthest.1, furthest.0) {
            furthest = (said, wrote);
        }
        let runs: Vec<Said> = (said..spoken.len())
            .take(MOST_SPOKEN)
            .take_while(|&word| sayable[word])
            .map(|word| Said::from(&spoken[said..=word]))
            .collect();
        for last in (wrote..tokens.len()).take(MOST_WRITTEN) {
            let written = Written::from(&written[tokens[wrote].start..tokens[last].end]);
            for (taken, _) in runs
                .iter()
                .enumerate()
                .filter(|(_, run)| run.says(&written))
            {
                let best = reached
                    .entry((said + taken + 1, last + 1))
                    .or_insert((groups + 1, (said, wrote)));
                if best.0 < groups + 1 {
                    *best = (groups + 1, (said, wrote));
                }
            }
        }
    }

    let token = |index: usize| written[tokens[index].clone()].to_owned();
    let (said, wrote) = furthest;
    match (spoken.get(said), tokens.get(wrote)) {
        (Some(&word), Some(_)) => Err(Unplaced::Apart {
            spoken: word.to_owned(),
            written: token(wrote),
        }),
        (Some(&word), None) => Err(Unplaced::Spoken(word.to_owned())),
        (None, Some(_)) => Err(Unplaced::Written(token(wrote))),
        (None, None) => {
            let mut groups = Vec::new();
            let mut at = furthest;
            while at != (0, 0) {
                let before = previous[&at];
                groups.push(Group {
                    words: at.0 - before.0,
                    written: Some(written[tokens[before.1].start..tokens[at.1 - 1].end].to_owned()),
                    counts: true,
                });
                at = before;
            }
            groups.reverse();
            Ok(groups)
        }
    }
}

/// The byte range of each whitespace-separated word of `text`.
fn token_ranges(text: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = None;
    for (at, character) in text.char_indices().chain([(text.len(), ' ')]) {
        match (character.is_whitespace(), start) {
            (false, None) => start = Some(at),
            (true, Some(from)) => {
                ranges.push(from..at);
                start = None;
            }
            _ => {}
        }
    }
    ranges
}

/// What words say in letters and digits alone, after the word error
/// normalizer: `25` and "twenty five" both say `25`, and `ZephyrKit` and
/// "zephyr kit" both say `zephyrkit`.
fn key(text: &str) -> String {
    normalized_words(text)
        .concat()
        .chars()
        .filter(|character| character.is_alphanumeric())
        .collect()
}

/// What a run of spoken words says, read as words and read with symbol names
/// as their symbols.
struct Said {
    plain: String,
    named: String,
    symbols: Vec<char>,
}

impl From<&[&str]> for Said {
    fn from(words: &[&str]) -> Self {
        let mut named = Vec::with_capacity(words.len());
        let mut symbols = Vec::new();
        let mut rest = words;
        while let Some((&first, after)) = rest.split_first() {
            let name = SYMBOL_NAMES.iter().find(|(name, _)| {
                rest.len() >= name.len()
                    && rest
                        .iter()
                        .zip(name.iter())
                        .all(|(word, name)| word.eq_ignore_ascii_case(name))
            });
            match name {
                Some(&(name, symbol)) => {
                    symbols.push(symbol);
                    named.push(symbol.to_string());
                    rest = &rest[name.len()..];
                }
                None => {
                    named.push(first.to_owned());
                    rest = after;
                }
            }
        }
        Self {
            plain: key(&words.join(" ")),
            named: key(&named.join(" ")),
            symbols,
        }
    }
}

impl Said {
    /// A symbol said by name only counts where the written words hold it, so
    /// "a dash of salt" never matches `a of salt`.
    fn says(&self, written: &Written) -> bool {
        self.plain == written.key || (self.named == written.key && self.symbols == written.symbols)
    }
}

/// What a run of written words says, and the named symbols inside them.
struct Written {
    key: String,
    symbols: Vec<char>,
}

impl From<&str> for Written {
    fn from(text: &str) -> Self {
        Self {
            key: key(text),
            symbols: words(text)
                .iter()
                .flat_map(|word| word.chars())
                .filter(|character| SYMBOL_NAMES.iter().any(|(_, symbol)| symbol == character))
                .collect(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AlignmentError {
    #[error("failed to read {}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{}: {reason}", path.display())]
    Invalid {
        path: PathBuf,
        #[source]
        reason: InvalidAlignment,
    },
    #[error("failed to write {}", path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("failed to prepare {}", path.display())]
    Folder {
        path: PathBuf,
        #[source]
        source: PrivateDirectoryError,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum InvalidAlignment {
    #[error("not an alignment file")]
    Json(#[source] serde_json::Error),
    #[error("version {0} is not {VERSION}")]
    Version(u32),
    #[error("it aligns different audio than the entry's")]
    OtherAudio,
    #[error("it does not name its aligner")]
    NoAligner,
    #[error("it aligns no words")]
    NoWords,
    #[error("word {word} is not one word")]
    NotOneWord { word: usize },
    #[error("word {word} is empty, reversed, or past the audio's {samples} samples")]
    Samples { word: usize, samples: u64 },
    #[error("word {word} starts before the word above it")]
    OutOfOrder { word: usize },
    #[error("word {word} overlaps the same speaker's previous word")]
    Overlap { word: usize },
    #[error("group {group} takes no words")]
    EmptyGroup { group: usize },
    #[error("group {group} is written without words")]
    NoWrittenWords { group: usize },
    #[error("group {group} counts but has no written form")]
    Unwritten { group: usize },
    #[error("group {group} takes more words than are left")]
    Overgrouped { group: usize },
    #[error("the groups take {grouped} words of {words}")]
    Ungrouped { words: usize, grouped: usize },
    #[error(
        "its written forms are not the entry's written reference; delete it and align the entry again"
    )]
    WrittenDiffers,
    #[error("it can't be hashed")]
    Hash(#[source] ArtifactError),
}

#[cfg(test)]
pub(super) mod fixture {
    use serde_json::json;

    use super::{Alignment, InvalidAlignment};

    const AUDIO: &str = "audio";
    pub(in crate::latency) const SAMPLES: u64 = 16_000;

    pub(in crate::latency) fn twenty_five() -> serde_json::Value {
        json!({
            "version": 1,
            "audio_sha256": AUDIO,
            "aligner": "test",
            "comparison": "exact",
            "words": [
                { "spoken": "twenty", "speaker": "owner", "start": 1200, "end": 1680 },
                { "spoken": "five", "speaker": "owner", "start": 4200, "end": 4880 }
            ],
            "groups": [{ "words": 2, "written": "25", "counts": true }]
        })
    }

    pub(in crate::latency) fn parse(
        value: &serde_json::Value,
    ) -> Result<Alignment, InvalidAlignment> {
        Alignment::parse(&value.to_string(), AUDIO, SAMPLES, None)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::fixture::{SAMPLES, parse, twenty_five};
    use super::*;

    #[test]
    fn a_file_that_cannot_place_every_word_is_rejected() {
        let invalid = |change: fn(&mut serde_json::Value)| {
            let mut value = twenty_five();
            change(&mut value);
            parse(&value).unwrap_err()
        };
        assert!(matches!(
            invalid(|value| value["audio_sha256"] = json!("other")),
            InvalidAlignment::OtherAudio
        ));
        assert!(matches!(
            invalid(|value| value["words"][1]["start"] = json!(1600)),
            InvalidAlignment::Overlap { word: 1 }
        ));
        assert!(matches!(
            invalid(|value| value["words"][1]["end"] = json!(SAMPLES + 1)),
            InvalidAlignment::Samples { word: 1, .. }
        ));
        assert!(matches!(
            invalid(|value| value["groups"][0]["written"] = json!(null)),
            InvalidAlignment::Unwritten { group: 0 }
        ));
        assert!(matches!(
            invalid(|value| value["groups"][0]["words"] = json!(1)),
            InvalidAlignment::Ungrouped {
                words: 2,
                grouped: 1
            }
        ));
        // Unchecked, these wrap to the one word left and pass.
        assert!(matches!(
            invalid(|value| {
                value["words"] = json!([value["words"][0]]);
                value["groups"] = json!([
                    { "words": usize::MAX, "written": "twenty", "counts": true },
                    { "words": 2, "written": "five", "counts": true }
                ]);
            }),
            InvalidAlignment::Overgrouped { group: 0 }
        ));
        assert!(matches!(
            invalid(|value| value["groups"][0]["words"] = json!(3)),
            InvalidAlignment::Overgrouped { group: 0 }
        ));
        assert!(matches!(
            invalid(|value| value["extra"] = json!(true)),
            InvalidAlignment::Json(_)
        ));

        let mut overlapping_speakers = twenty_five();
        overlapping_speakers["words"][1]["start"] = json!(1600);
        overlapping_speakers["words"][1]["speaker"] = json!("guest");
        assert!(parse(&overlapping_speakers).is_ok());
    }
}

#[cfg(test)]
mod written {
    use std::path::Path;

    use aria_bench_driver::OutputEdit;

    use super::*;
    use crate::latency::score::{Delivered, Reference, score_trial};
    use crate::latency::stages::Trace;
    use crate::speech::corpus::fixture;

    /// The corpus's one entry, saying `spoken` and written as `written`.
    fn entry(corpus: &Corpus, spoken: &str, written: Option<&str>) -> CorpusEntry {
        CorpusEntry {
            spoken: spoken.to_owned(),
            written: written.map(str::to_owned),
            ..corpus.entries()[0].clone()
        }
    }

    /// Each word of `spoken`, a twentieth of a second apiece.
    fn timed(spoken: &str) -> Vec<(String, Range<u64>)> {
        (0..)
            .step_by(800)
            .zip(words(spoken))
            .map(|(start, word)| (word, start..start + 800))
            .collect()
    }

    fn groups(alignment: &Alignment) -> Vec<(usize, &str)> {
        alignment
            .groups()
            .map(|group| (group.spoken().count(), group.written().unwrap()))
            .collect()
    }

    #[test]
    fn a_spoken_alignment_is_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let corpus = fixture(dir.path(), &["one"]);
        let entry = &corpus.entries()[0];
        let (path, _) =
            Alignment::write(&corpus, entry, "test", vec![("Hello".to_owned(), 0..800)]).unwrap();

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
    }

    #[test]
    fn a_spoken_alignment_loads_back_and_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let corpus = fixture(dir.path(), &["one"]);
        let entry = &corpus.entries()[0];
        let words = vec![("Hello".to_owned(), 0..800)];
        Alignment::write(&corpus, entry, "test", words.clone()).unwrap();

        let loaded = Alignment::load(&corpus, entry).unwrap().unwrap();
        let typed = OutputEdit {
            at_ns: 500_000_000,
            replaced: 0..0,
            inserted: "hello".to_owned(),
        };
        let score = score_trial(
            Reference {
                alignment: &loaded,
                written: None,
                vocabulary: corpus.vocabulary(),
            },
            Delivered {
                edits: &[typed],
                final_text: "hello",
                origin_ns: 0,
                padding: 0,
                press_ns: None,
                ready_ns: 0,
                release_ns: None,
                returned_ns: 0,
                trace: &Trace::default(),
            },
        )
        .unwrap();
        assert_eq!(score.words, [Some(450_000_000)]);
        assert!(matches!(
            Alignment::write(&corpus, entry, "test", words),
            Err(AlignmentError::Write { .. })
        ));
    }

    #[test]
    fn each_group_takes_its_written_form_from_the_written_reference() {
        let dir = tempfile::tempdir().unwrap();
        let corpus = fixture(dir.path(), &["one"]);
        let entry = entry(
            &corpus,
            "do not buy twenty five aria dash kit apples",
            Some("Don't buy 25 aria-kit apples."),
        );

        let (_, unplaced) =
            Alignment::write(&corpus, &entry, "test", timed(&entry.spoken)).unwrap();

        let loaded = Alignment::load(&corpus, &entry).unwrap().unwrap();
        assert_eq!(unplaced, None);
        assert_eq!(loaded.comparison(), Comparison::Exact);
        assert_eq!(
            groups(&loaded),
            [
                (2, "Don't"),
                (1, "buy"),
                (2, "25"),
                (3, "aria-kit"),
                (1, "apples.")
            ]
        );
    }

    #[test]
    fn written_forms_join_letters_and_read_symbols_by_name() {
        let derived = |spoken: &str, written: &str| {
            let spoken = words(spoken);
            let spoken: Vec<&str> = spoken.iter().map(String::as_str).collect();
            written_groups(&spoken, written)
                .unwrap()
                .into_iter()
                .map(|group| (group.words, group.written.unwrap()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            derived("Read and forward slash or write", "Read and/or write."),
            [
                (1, "Read".to_owned()),
                (4, "and/or".to_owned()),
                (1, "write.".to_owned())
            ]
        );
        assert_eq!(
            derived("one giant server dot J S file", "one giant server.js file."),
            [
                (1, "one".to_owned()),
                (1, "giant".to_owned()),
                (4, "server.js".to_owned()),
                (1, "file.".to_owned())
            ]
        );
        assert_eq!(
            written_groups(&["cloud", "dash", "sync"], "cloud sync.").map(|_| ()),
            Err(Unplaced::Apart {
                spoken: "dash".to_owned(),
                written: "sync.".to_owned()
            })
        );
    }

    #[test]
    fn a_reference_that_drops_a_filler_keeps_spoken_forms() {
        let dir = tempfile::tempdir().unwrap();
        let corpus = fixture(dir.path(), &["one"]);
        let entry = entry(&corpus, "um open the file", Some("Open the file."));

        let (_, unplaced) =
            Alignment::write(&corpus, &entry, "test", timed(&entry.spoken)).unwrap();

        let loaded = Alignment::load(&corpus, &entry).unwrap().unwrap();
        assert_eq!(
            unplaced,
            Some(Unplaced::Apart {
                spoken: "um".to_owned(),
                written: "Open".to_owned()
            })
        );
        assert_eq!(loaded.comparison(), Comparison::CaseFolded);
        assert_eq!(
            groups(&loaded),
            [(1, "um"), (1, "open"), (1, "the"), (1, "file")]
        );
    }

    #[test]
    fn an_edited_written_reference_refuses_the_alignment_made_from_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let corpus = fixture(dir.path(), &["one"]);
        let entry = entry(&corpus, "buy twenty five apples", Some("Buy 25 apples."));
        Alignment::write(&corpus, &entry, "test", timed(&entry.spoken)).unwrap();
        let respaced = CorpusEntry {
            written: Some("Buy  25 apples. ".to_owned()),
            ..entry.clone()
        };
        let edited = CorpusEntry {
            written: Some("Buy 26 apples.".to_owned()),
            ..entry
        };

        assert!(Alignment::load(&corpus, &respaced).unwrap().is_some());
        assert!(matches!(
            Alignment::load(&corpus, &edited),
            Err(AlignmentError::Invalid {
                reason: InvalidAlignment::WrittenDiffers,
                ..
            })
        ));
    }
}
