use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use aria_bench_driver::{Delivery, Outcome, Writing};
use aria_testkit::artifact::ArtifactError;
use aria_testkit::stats::{Decision, bootstrap_where_defined};
use serde::Serialize;

use super::results::{NameScore, Results, ResultsError, Row};
use super::score;
use aria_bench_driver::{DepthKind, fingerprint_files};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Conditions {
    pub corpus_sha256: String,
    pub device: &'static str,
    pub language: String,
    pub delivery: Option<&'static str>,
    pub stride_ms: Option<u32>,
    pub scorer_sha256: String,
    pub backend: Option<String>,
    /// Build comparisons require the same checkpoint.
    pub model_sha256: Option<String>,
    pub writing: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Table {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    pub conditions: Conditions,
    /// Each column pairs with the first.
    pub columns: Vec<String>,
    pub rows: Vec<TableRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TableRow {
    pub depth: String,
    pub corpus: String,
    pub tag: Option<String>,
    pub cells: Vec<Option<Cell>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Cell {
    pub entries: usize,
    /// Wordless references have no error rate.
    pub spoken_wer: Option<f64>,
    /// The paired interval measures WER relative to the first column. Failed entries or
    /// fewer than two pairs prevent an interval.
    pub interval: Option<(f64, f64)>,
    pub written: Option<WrittenRates>,
    pub names: Option<NameScore>,
    pub failures: usize,
    /// Excludes loading time. Tags share a job timer, so they have no separate speed
    /// measurement.
    pub rtfx: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct WrittenRates {
    words: Counts,
    punctuation: Counts,
    case: Counts,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(into = "f64")]
struct Counts {
    errors: usize,
    total: usize,
}

impl From<Counts> for f64 {
    fn from(counts: Counts) -> Self {
        ratio(counts.errors, counts.total)
    }
}

impl fmt::Display for Counts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.total == 0 {
            return write!(f, "{} errors", self.errors);
        }
        write!(
            f,
            "{}/{} ({:.1}%)",
            self.errors,
            self.total,
            f64::from(*self) * 100.0
        )
    }
}

pub fn tables(results: &[Results], by_tag: bool) -> Result<Vec<Table>, CompareError> {
    let (mut builds, build_places) = first_seen(results.iter().map(build_label));
    let by_build = builds.len() > 1;
    let build = if by_build { None } else { builds.pop() };
    let (columns, places) = if by_build {
        (builds, build_places)
    } else {
        first_seen(
            results
                .iter()
                .map(|result| result.header().job.backend.clone()),
        )
    };
    type Cells<'r> = BTreeMap<usize, &'r Results>;
    let mut grouped: BTreeMap<Conditions, BTreeMap<(DepthKind, String), Cells<'_>>> =
        BTreeMap::new();
    for (result, &index) in results.iter().zip(&places) {
        let header = result.header();
        let depth = header.job.depth;
        let cells = grouped
            .entry(conditions(result, by_build))
            .or_default()
            .entry((depth, header.corpus.clone()))
            .or_default();
        if cells.insert(index, result).is_some() {
            return Err(CompareError::Repeated {
                column: columns[index].clone(),
                depth: depth.name(),
                corpus: header.corpus.clone(),
            });
        }
    }
    grouped
        .into_iter()
        .map(|(conditions, rows)| {
            let used: Vec<usize> = (0..columns.len())
                .filter(|index| rows.values().any(|cells| cells.contains_key(index)))
                .collect();
            let mut table_rows = Vec::new();
            for ((depth, corpus), cells) in rows {
                let first = used.first().and_then(|index| cells.get(index)).copied();
                let mut ordered = Vec::with_capacity(used.len());
                for (position, index) in used.iter().enumerate() {
                    let result = cells.get(index).copied();
                    let pairs = match (first, result) {
                        (Some(base), Some(candidate)) if position > 0 => {
                            Some(paired_rows(base, candidate)?)
                        }
                        _ => None,
                    };
                    ordered.push((result, pairs));
                }
                let row = |tag: Option<&str>| TableRow {
                    depth: depth.name().to_owned(),
                    corpus: corpus.clone(),
                    tag: tag.map(str::to_owned),
                    cells: ordered
                        .iter()
                        .map(|(result, pairs)| {
                            let interval = pairs.clone().and_then(|pairs| {
                                paired_interval(pairs.filter(|(base, _)| holds(base, tag)))
                            });
                            result.map(|result| cell(result, interval, tag))
                        })
                        .collect(),
                };
                table_rows.push(row(None));
                if by_tag {
                    let mut tags: Vec<&str> = cells
                        .values()
                        .flat_map(|result| result.rows())
                        .flat_map(|row| row.tags.iter().map(String::as_str))
                        .collect();
                    tags.sort_unstable();
                    tags.dedup();
                    table_rows.extend(tags.into_iter().map(|tag| row(Some(tag))));
                }
            }
            Ok(Table {
                build: build.clone(),
                conditions,
                columns: used.iter().map(|index| columns[*index].clone()).collect(),
                rows: table_rows,
            })
        })
        .collect()
}

fn first_seen(given: impl Iterator<Item = String>) -> (Vec<String>, Vec<usize>) {
    let mut names: Vec<String> = Vec::new();
    let places = given
        .map(|name| match names.iter().position(|known| *known == name) {
            Some(place) => place,
            None => {
                names.push(name);
                names.len() - 1
            }
        })
        .collect();
    (names, places)
}

fn build_label(results: &Results) -> String {
    let build = &results.header().readout.build;
    format!(
        "{} {}",
        build.label.as_deref().unwrap_or("unlabeled"),
        build.commit.as_deref().unwrap_or("uncommitted")
    )
}

fn conditions(results: &Results, by_build: bool) -> Conditions {
    let header = results.header();
    Conditions {
        corpus_sha256: header.corpus_sha256.clone(),
        device: header.readout.device.name(),
        language: header.readout.language.clone(),
        delivery: header.job.delivery.map(Delivery::name),
        stride_ms: header.readout.stride_ms,
        scorer_sha256: header.scorer_sha256.clone(),
        backend: by_build.then(|| header.job.backend.clone()),
        model_sha256: by_build.then(|| fingerprint_files(&header.readout.model.files)),
        writing: header.readout.writing.map(Writing::name),
    }
}

fn holds(row: &Row, tag: Option<&str>) -> bool {
    tag.is_none_or(|tag| row.tags.iter().any(|held| held == tag))
}

fn cell(results: &Results, interval: Option<(f64, f64)>, tag: Option<&str>) -> Cell {
    let rows: Vec<&Row> = results
        .rows()
        .iter()
        .filter(|row| holds(row, tag))
        .collect();
    let written: Vec<_> = rows.iter().filter_map(|row| row.written_errors).collect();
    let written = (!written.is_empty()).then(|| {
        let words: usize = written.iter().map(|score| score.reference_words).sum();
        let marks: usize = written.iter().map(|score| score.reference_marks).sum();
        WrittenRates {
            words: Counts {
                errors: written.iter().map(|score| score.words.total()).sum(),
                total: words,
            },
            punctuation: Counts {
                errors: written.iter().map(|score| score.punctuation.total()).sum(),
                total: marks,
            },
            case: Counts {
                errors: written.iter().map(|score| score.case).sum(),
                total: words,
            },
        }
    });
    let names: Vec<NameScore> = rows.iter().filter_map(|row| row.names).collect();
    let names = (!names.is_empty()).then(|| NameScore {
        expected: names.iter().map(|score| score.expected).sum(),
        found: names.iter().map(|score| score.found).sum(),
    });
    let header = results.header();
    let processing_ms = header.processing_ms();
    Cell {
        entries: rows.len(),
        spoken_wer: rate(rows.iter().copied().map(Counts::from)),
        interval,
        written,
        names,
        failures: rows.iter().filter(|row| is_failed(row)).count(),
        rtfx: (tag.is_none() && processing_ms > 0)
            .then(|| header.audio_ms as f64 / processing_ms as f64),
    }
}

fn ratio(errors: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        errors as f64 / total as f64
    }
}

impl From<&Row> for Counts {
    fn from(row: &Row) -> Self {
        Self {
            total: row.spoken_errors.reference_words,
            errors: row.spoken_errors.words.total(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Pair {
    candidate: Counts,
    baseline: Counts,
}

/// Normalization can remove every word in a reference.
fn rate(rows: impl Iterator<Item = Counts> + Clone) -> Option<f64> {
    let words: usize = rows.clone().map(|counts| counts.total).sum();
    (words > 0).then(|| ratio(rows.map(|counts| counts.errors).sum(), words))
}

fn paired_rows<'a>(
    baseline: &'a Results,
    candidate: &'a Results,
) -> Result<impl Iterator<Item = (&'a Row, &'a Row)> + Clone, CompareError> {
    let pairs = baseline.rows().iter().zip(candidate.rows());
    if baseline.rows().len() != candidate.rows().len() || pairs.clone().any(|(a, b)| a.id != b.id) {
        return Err(CompareError::Incomparable(vec![
            "recording IDs or their order",
        ]));
    }
    let written_counts = |row: &Row| {
        row.written_errors
            .map(|score| (score.reference_words, score.reference_marks))
    };
    if pairs.clone().any(|(a, b)| {
        a.spoken != b.spoken
            || a.written != b.written
            || a.spoken_errors.reference_words != b.spoken_errors.reference_words
            || written_counts(a) != written_counts(b)
            || a.names.map(|n| n.expected) != b.names.map(|n| n.expected)
            || a.tags != b.tags
    }) {
        return Err(CompareError::Incomparable(vec![
            "recording references or tags",
        ]));
    }
    Ok(pairs)
}

fn paired_interval<'a>(rows: impl Iterator<Item = (&'a Row, &'a Row)>) -> Option<(f64, f64)> {
    let mut pairs = Vec::new();
    for (baseline, candidate) in rows {
        if is_failed(candidate) || is_failed(baseline) {
            return None;
        }
        pairs.push(Pair {
            candidate: Counts::from(candidate),
            baseline: Counts::from(baseline),
        });
    }
    bootstrap_where_defined(&pairs, |pairs| {
        Some(
            rate(pairs.iter().map(|pair| pair.candidate))?
                - rate(pairs.iter().map(|pair| pair.baseline))?,
        )
    })
}

fn is_failed(row: &Row) -> bool {
    matches!(row.outcome, Outcome::Failed(_))
}

pub fn render_markdown(results: &[Results]) -> Result<String, CompareError> {
    let Some(first) = results.first().map(Results::header) else {
        return Ok(String::new());
    };
    let mut jobs = BTreeMap::new();
    for result in results {
        let header = result.header();
        if header.driver_sha256 != first.driver_sha256 || header.job.backend != first.job.backend {
            return Err(CompareError::Incomparable(vec!["drivers or backends"]));
        }
        let key = (&header.corpus, header.job.depth, header.job.delivery);
        if jobs.insert(key, result).is_some() {
            return Err(CompareError::Repeated {
                column: header.job.backend.clone(),
                depth: header.job.depth.name(),
                corpus: header.corpus.clone(),
            });
        }
    }
    let mut spoken = Vec::new();
    let mut written = Vec::new();
    let mut timings = Vec::new();
    let seconds = |ms: u64| format!("{:.1} s", ms as f64 / 1000.0);
    for ((corpus, depth, delivery), result) in jobs {
        let header = result.header();
        let score = cell(result, None, None);
        let depth = match depth {
            DepthKind::Model => "Model",
            DepthKind::Stream => "Streaming",
            DepthKind::Pipeline => "Pipeline",
            DepthKind::Vocabulary => "With vocabulary",
            DepthKind::Cleaned => "After cleanup",
        };
        let label = match delivery {
            Some(Delivery::Complete) => format!("`{corpus}` | {depth} (complete)"),
            Some(Delivery::Streaming) | None => format!("`{corpus}` | {depth}"),
        };
        let wer = percent(score.spoken_wer);
        if let Some(rates) = score.written {
            let names = score.names.map_or_else(
                || "—".to_owned(),
                |names| format!("{}/{}", names.found, names.expected),
            );
            let matches = result.rows().iter().filter_map(matches_written);
            let references = matches.clone().count();
            let exact = matches.filter(|&matched| matched).count();
            written.push(format!(
                "| {label} | {exact}/{references} | {} | {} | {} | {names} |",
                rates.words, rates.punctuation, rates.case
            ));
        } else {
            spoken.push(format!("| {label} | {} | {wer} |", score.entries));
        }
        timings.push(format!(
            "| {label} | {} | {} | {} | {wer} | {} |",
            seconds(header.audio_ms),
            seconds(header.readout.load_ms),
            seconds(header.processing_ms()),
            score.failures
        ));
    }
    let mut report = String::new();
    if !spoken.is_empty() {
        report.push_str(
            "#### Speech recognition\n\n| Corpus | Depth | Clips | WER |\n|---|---|---:|---:|\n",
        );
        report.push_str(&spoken.join("\n"));
    }
    if !written.is_empty() {
        report.push_str("\n\n#### Written text\n\nWord and capitalization errors use the written word count. Sentence ending errors use the expected punctuation count.\n\n| Corpus | Depth | Exact transcripts | Word errors | Sentence ending errors | Capitalization errors | Names matched |\n|---|---|---:|---:|---:|---:|---:|\n");
        report.push_str(&written.join("\n"));
    }
    report.push_str("\n\n<details>\n<summary>Timing and spoken word errors by depth</summary>\n\n| Corpus | Depth | Audio | Startup | Processing | Spoken WER | Failed clips |\n|---|---|---:|---:|---:|---:|---:|\n");
    report.push_str(&timings.join("\n"));
    report.push_str("\n\n</details>\n");
    Ok(report)
}

impl fmt::Display for Table {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let conditions = &self.conditions;
        write!(
            f,
            "corpus {} · device {} · language {} · scorer {}",
            short(&conditions.corpus_sha256),
            conditions.device,
            conditions.language,
            short(&conditions.scorer_sha256)
        )?;
        if let Some(build) = &self.build {
            write!(f, " · build {build}")?;
        }
        if let Some(delivery) = conditions.delivery {
            write!(f, " · delivery {delivery}")?;
        }
        if let Some(stride_ms) = conditions.stride_ms {
            let interval = if conditions.delivery.is_some() {
                "audio feed"
            } else {
                "stride"
            };
            write!(f, " · {interval} {stride_ms} ms")?;
        }
        if let Some(backend) = &conditions.backend {
            write!(f, " · backend {backend}")?;
        }
        if let Some(model_sha256) = &conditions.model_sha256 {
            write!(f, " · model {}", short(model_sha256))?;
        }
        if let Some(writing) = conditions.writing {
            write!(f, " · writing {writing}")?;
        }
        writeln!(f)?;
        let mut lines: Vec<Vec<String>> = vec![
            std::iter::once("depth · corpus".to_owned())
                .chain(self.columns.iter().cloned())
                .collect(),
        ];
        for row in &self.rows {
            let label = match &row.tag {
                None => format!("{} · {}", row.depth, row.corpus),
                Some(tag) => format!("  {tag}"),
            };
            lines.push(
                std::iter::once(label)
                    .chain(
                        row.cells.iter().map(|cell| {
                            cell.as_ref().map_or_else(|| "-".to_owned(), Cell::summary)
                        }),
                    )
                    .collect(),
            );
        }
        let widths: Vec<usize> = (0..=self.columns.len())
            .map(|column| {
                lines
                    .iter()
                    .map(|line| line[column].chars().count())
                    .max()
                    .unwrap_or_default()
            })
            .collect();
        for line in lines {
            let padded: Vec<String> = line
                .iter()
                .zip(&widths)
                .map(|(text, width)| format!("{text:<width$}"))
                .collect();
            writeln!(f, "{}", padded.join(" | ").trim_end())?;
        }
        Ok(())
    }
}

impl Cell {
    fn summary(&self) -> String {
        let mut text = String::new();
        if let Some(written) = self.written {
            text.push_str(&format!(
                "written word errors {} · sentence ending errors {} · capitalization errors {}",
                written.words, written.punctuation, written.case
            ));
            if let Some(names) = self.names {
                text.push_str(&format!(
                    " · names matched {}/{}",
                    names.found, names.expected
                ));
            }
            text.push_str(" · spoken ");
        }
        text.push_str(&format!("WER {}", percent(self.spoken_wer)));
        if let Some((lower, upper)) = self.interval {
            text.push_str(&format!(" [{:+.2}, {:+.2}]", lower * 100.0, upper * 100.0));
        }
        if self.failures > 0 {
            text.push_str(&format!(" failed {}", self.failures));
        }
        if let Some(rtfx) = self.rtfx {
            text.push_str(&format!(" · RTFx {rtfx:.1}"));
        }
        text
    }
}

fn percent(rate: Option<f64>) -> String {
    rate.map_or_else(|| "n/a".to_owned(), |rate| format!("{:.2}%", rate * 100.0))
}

fn short(sha256: &str) -> &str {
    sha256.get(..8).unwrap_or(sha256)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Comparison {
    measurement: Measurement,
    resolved_baseline_failures: usize,
    pub decision: Decision,
    pub changes: Vec<Change>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub id: String,
    pub reference: String,
    pub baseline: String,
    pub candidate: String,
}

#[derive(Debug, Clone, Copy)]
pub enum Gate {
    Spoken { max_wer_increase: f64 },
    Written,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Measurement {
    Spoken {
        baseline_wer: Option<f64>,
        candidate_wer: Option<f64>,
        interval: Option<(f64, f64)>,
        margin: f64,
    },
    Written(WrittenDelta),
}

impl fmt::Display for Comparison {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.measurement {
            Measurement::Spoken {
                baseline_wer,
                candidate_wer,
                interval,
                margin,
            } => write!(
                f,
                "WER {} -> {}; paired difference 95% CI {}; allowed increase {:.2} points",
                percent(baseline_wer),
                percent(candidate_wer),
                interval.map_or_else(
                    || "none".to_owned(),
                    |(lower, upper)| format!("{:.2} to {:.2} points", lower * 100.0, upper * 100.0)
                ),
                margin * 100.0,
            )?,
            Measurement::Written(delta) => write!(f, "{delta}")?,
        }
        if self.resolved_baseline_failures > 0 {
            let noun = if self.resolved_baseline_failures == 1 {
                "failure"
            } else {
                "failures"
            };
            write!(
                f,
                "; {} baseline {noun} fixed",
                self.resolved_baseline_failures
            )?;
        }
        write!(f, "; {}", self.decision.label())
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct WrittenDelta {
    words: i128,
    punctuation: i128,
    case: i128,
    name_hits: Option<i128>,
}

impl WrittenDelta {
    fn paired<'a>(
        pairs: impl Iterator<Item = (&'a Row, &'a Row)>,
        drop_failed_baseline: bool,
    ) -> Result<(Self, usize), CompareError> {
        let difference = |before: usize, after: usize| after as i128 - before as i128;
        let mut delta = Self::default();
        let mut compared = 0usize;
        for (base, candidate) in pairs {
            let (Some(_), Some(a), Some(b)) =
                (&base.written, base.written_errors, candidate.written_errors)
            else {
                return Err(CompareError::MissingWritten(base.id.clone()));
            };
            if drop_failed_baseline && is_failed(base) {
                continue;
            }
            compared += 1;
            delta.words += difference(a.words.total(), b.words.total());
            delta.punctuation += difference(a.punctuation.total(), b.punctuation.total());
            delta.case += difference(a.case, b.case);
            if let (Some(a), Some(b)) = (base.names, candidate.names) {
                *delta.name_hits.get_or_insert(0) += difference(a.found, b.found);
            }
        }
        Ok((delta, compared))
    }

    fn regressed(self) -> bool {
        self.words > 0
            || self.punctuation > 0
            || self.case > 0
            || self.name_hits.is_some_and(|n| n < 0)
    }
}

impl fmt::Display for WrittenDelta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "written errors (words {:+}, sentence endings {:+}, case {:+})",
            self.words, self.punctuation, self.case
        )?;
        if let Some(hits) = self.name_hits {
            write!(f, ", name hits {hits:+}")?;
        }
        Ok(())
    }
}

fn matches_written(row: &Row) -> Option<bool> {
    let expected = row.written.as_ref()?;
    Some(row.outcome == Outcome::Heard && &row.text == expected)
}

pub fn written_mismatches(results: &Results) -> Result<Vec<&str>, CompareError> {
    let mut misses = Vec::new();
    if results.rows().is_empty() {
        return Err(CompareError::MissingWritten(
            results.header().corpus.clone(),
        ));
    }
    for row in results.rows() {
        if !matches_written(row).ok_or_else(|| CompareError::MissingWritten(row.id.clone()))? {
            misses.push(row.id.as_str());
        }
    }
    Ok(misses)
}

pub fn check(
    baseline: &Results,
    candidate: &Results,
    gate: Gate,
) -> Result<Comparison, CompareError> {
    validate_comparable(baseline, candidate)?;
    let pairs = paired_rows(baseline, candidate)?;
    let candidate_failed = candidate.failures() > 0;
    let baseline_failures = baseline.failures();
    // Drop baseline-failed rows when the candidate has no failures so fixing them
    // cannot mask regressions on healthy recordings.
    let drop_failed_baseline = !candidate_failed;
    let (measurement, decision) = match gate {
        Gate::Spoken {
            max_wer_increase: margin,
        } => {
            if !(0.0..1.0).contains(&margin) {
                return Err(CompareError::Margin(margin));
            }
            let compared: Vec<_> = pairs
                .clone()
                .filter(|(base, _)| !drop_failed_baseline || !is_failed(base))
                .collect();
            let interval = drop_failed_baseline
                .then(|| paired_interval(compared.iter().copied()))
                .flatten();
            let spoken = Measurement::Spoken {
                baseline_wer: rate(compared.iter().map(|(base, _)| Counts::from(*base))),
                candidate_wer: rate(compared.iter().map(|(_, cand)| Counts::from(*cand))),
                interval,
                margin,
            };
            (spoken, Decision::of(interval, margin))
        }
        Gate::Written => {
            let (delta, compared) = WrittenDelta::paired(pairs.clone(), drop_failed_baseline)?;
            let decision = if candidate_failed || compared == 0 {
                Decision::Inconclusive
            } else if delta.regressed() {
                Decision::Regressed
            } else {
                Decision::Accepted
            };
            (Measurement::Written(delta), decision)
        }
    };
    Ok(Comparison {
        measurement,
        resolved_baseline_failures: if candidate_failed {
            0
        } else {
            baseline_failures
        },
        decision,
        changes: pairs
            .filter(|(baseline, candidate)| candidate.text != baseline.text)
            .map(|(baseline, candidate)| Change {
                id: candidate.id.clone(),
                reference: match gate {
                    Gate::Spoken { .. } => candidate.spoken.clone(),
                    Gate::Written => candidate
                        .written
                        .clone()
                        .expect("paired written references"),
                },
                baseline: baseline.text.clone(),
                candidate: candidate.text.clone(),
            })
            .collect(),
    })
}

fn validate_comparable(baseline: &Results, candidate: &Results) -> Result<(), CompareError> {
    validate_known_model(baseline)?;
    validate_known_model(candidate)?;
    // Named whole, so a condition added later can't be left out here.
    let Conditions {
        corpus_sha256,
        device,
        language,
        delivery,
        stride_ms,
        scorer_sha256,
        backend,
        model_sha256,
        writing,
    } = conditions(baseline, true);
    let new = conditions(candidate, true);
    let depth = baseline.header().job.depth != candidate.header().job.depth;
    let differences: Vec<&'static str> = [
        ("corpus", corpus_sha256 != new.corpus_sha256),
        ("scorer", scorer_sha256 != new.scorer_sha256),
        ("depth", depth || delivery != new.delivery),
        ("backend", backend != new.backend),
        ("model files", model_sha256 != new.model_sha256),
        ("device", device != new.device),
        ("language", language != new.language),
        ("stride", stride_ms != new.stride_ms),
        ("writing mode", writing != new.writing),
    ]
    .into_iter()
    .filter_map(|(name, differs)| differs.then_some(name))
    .collect();
    if !differences.is_empty() {
        return Err(CompareError::Incomparable(differences));
    }
    Ok(())
}

/// A readout that listed no model files can't show the model unchanged.
fn validate_known_model(results: &Results) -> Result<(), CompareError> {
    if results.header().readout.model.files.is_empty() {
        return Err(CompareError::UnknownModel);
    }
    Ok(())
}

/// A shared baseline must use the current scorer, identify its model and contain no
/// failed entries.
pub fn save_baseline(results: &Path, baseline: &Path) -> Result<(), CompareError> {
    let results = Results::load(results)?;
    if results.header().scorer_sha256 != score::fingerprint().map_err(CompareError::Scorer)? {
        return Err(CompareError::StaleScorer);
    }
    validate_known_model(&results)?;
    let failed = results.failures();
    if failed > 0 {
        return Err(CompareError::Failed(failed));
    }
    results.without_host().replace(baseline)?;
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum CompareError {
    #[error("the WER margin {0} must be a fraction from 0 to below 1: 0.005 is half a point")]
    Margin(f64),
    #[error("recording {0} needs a written reference for written scoring")]
    MissingWritten(String),
    #[error("incomparable results: the {} differ", .0.join(", "))]
    Incomparable(Vec<&'static str>),
    #[error("the model's files are unknown, so the comparison is inconclusive")]
    UnknownModel,
    #[error("{0} entries failed; a saved baseline must have no failed entries")]
    Failed(usize),
    #[error(
        "the results were scored by another scorer than this build's; rescore them first with `aria-bench stt score <run folder>`"
    )]
    StaleScorer,
    #[error("failed to fingerprint this build's scorer")]
    Scorer(#[source] ArtifactError),
    #[error("{column} has two results for {depth} on {corpus}")]
    Repeated {
        column: String,
        depth: &'static str,
        corpus: String,
    },
    #[error(transparent)]
    Results(#[from] ResultsError),
}

#[cfg(test)]
mod tests {
    use std::fs;

    use aria_bench_driver::Device;

    use super::*;
    use crate::speech::results::{Header, Row, WrittenScore, fixture};

    fn results(label: &str, backend: &str, errors: [usize; 10]) -> Results {
        let ids: Vec<String> = (0..10).map(|index| format!("e{index}")).collect();
        let rows: Vec<(&str, usize)> = ids.iter().map(String::as_str).zip(errors).collect();
        fixture(label, backend, &rows)
    }

    fn edited(results: Results, edit: impl FnOnce(&mut Header, &mut [Row])) -> Results {
        let mut header = results.header().clone();
        let mut rows = results.rows().to_vec();
        edit(&mut header, &mut rows);
        Results::new(header, rows).unwrap()
    }

    fn spoken(max_wer_increase: f64) -> Gate {
        Gate::Spoken { max_wer_increase }
    }

    fn first_failed(results: Results) -> Results {
        edited(results, |_, rows| {
            rows[0].outcome = Outcome::Failed("decode".to_owned());
        })
    }

    #[test]
    fn markdown_uses_written_denominators_and_separates_startup() {
        let sample = edited(fixture("HEAD", "parakeet", &[("a", 1)]), |_, rows| {
            let mut score = WrittenScore {
                reference_words: 4,
                reference_marks: 2,
                case: 1,
                ..Default::default()
            };
            score.words.substitutions = 1;
            score.punctuation.deletions = 1;
            rows[0].written = Some("Open the file now.".into());
            rows[0].written_errors = Some(score);
        });

        let report = render_markdown(&[sample]).unwrap();
        assert!(report.contains("0/1 | 1/4 (25.0%) | 1/2 (50.0%) | 1/4 (25.0%)"));
        assert!(report.contains("20.0 s | 1.0 s | 2.0 s"));
        assert!(report.contains("10.00%"));
    }

    #[test]
    fn markdown_keeps_streaming_and_complete_deliveries_distinct() {
        let streaming = edited(fixture("HEAD", "parakeet", &[("a", 1)]), |header, _| {
            header.job.depth = DepthKind::Pipeline;
            header.job.delivery = Some(Delivery::Streaming);
        });
        let complete = edited(streaming.clone(), |header, _| {
            header.job.delivery = Some(Delivery::Complete);
        });

        let report = render_markdown(&[streaming, complete]).unwrap();
        assert!(report.contains("| `librispeech` | Pipeline |"));
        assert!(report.contains("| `librispeech` | Pipeline (complete) |"));
    }

    #[test]
    fn builds_become_columns_paired_against_the_first() {
        let measured = |results| {
            edited(results, |header, rows| {
                header.audio_ms = 20_000;
                header.driver_wall_ms = 3_000;
                header.readout.load_ms = 1_000;
                for row in rows {
                    row.spoken_errors.reference_words = 10;
                }
            })
        };
        let tables = tables(
            &[
                measured(results("v0.13.0", "whisper", [1; 10])),
                measured(results("HEAD", "whisper", [2; 10])),
            ],
            false,
        )
        .unwrap();

        assert_eq!(tables.len(), 1);
        let table = &tables[0];
        assert_eq!(
            table.columns,
            ["v0.13.0 v0.13.0-commit", "HEAD HEAD-commit"]
        );
        assert_eq!(table.conditions.backend.as_deref(), Some("whisper"));
        let [Some(first), Some(second)] = &table.rows[0].cells[..] else {
            panic!("both columns have a cell");
        };
        assert_eq!(first.spoken_wer, Some(0.1));
        assert_eq!(first.interval, None);
        assert_eq!(second.spoken_wer, Some(0.2));
        assert_eq!(second.interval, Some((0.1, 0.1)));
        assert_eq!(first.rtfx, Some(10.0));
    }

    #[test]
    fn builds_on_different_checkpoints_are_never_paired() {
        let retrained = edited(results("HEAD", "whisper", [2; 10]), |header, _| {
            header.readout.model.files[0].sha256 = "retrained".to_owned();
        });

        let tables = tables(&[results("v0.13.0", "whisper", [1; 10]), retrained], false).unwrap();

        assert_eq!(tables.len(), 2);
        assert_ne!(
            tables[0].conditions.model_sha256,
            tables[1].conditions.model_sha256
        );
        assert!(tables.iter().all(|table| table.columns.len() == 1));
    }

    #[test]
    fn builds_in_different_writing_modes_are_never_paired() {
        let in_mode = |label, writing| {
            edited(results(label, "whisper", [1; 10]), |header, _| {
                header.readout.writing = Some(writing);
            })
        };
        let (commands, prose) = (
            in_mode("v0.13.0", Writing::Commands),
            in_mode("HEAD", Writing::Prose),
        );

        let tables = tables(&[commands.clone(), prose.clone()], false).unwrap();
        let checked = check(&commands, &prose, spoken(0.0));

        assert_eq!(tables.len(), 2);
        assert!(
            matches!(&checked, Err(CompareError::Incomparable(names)) if names == &["writing mode"]),
            "{checked:?}"
        );
    }

    #[test]
    fn a_failed_entry_leaves_no_interval_or_conclusive_verdict() {
        let baseline = results("v0.13.0", "whisper", [1; 10]);
        let candidate = first_failed(results("HEAD", "whisper", [2; 10]));

        let comparison = check(&baseline, &candidate, spoken(0.0)).unwrap();
        assert_eq!(comparison.decision, Decision::Inconclusive);
        let tables = tables(&[baseline, candidate], false).unwrap();

        let [_, Some(failed)] = &tables[0].rows[0].cells[..] else {
            panic!("both columns have a cell");
        };
        assert_eq!(failed.failures, 1);
        assert_eq!(failed.interval, None);
    }

    #[test]
    fn resolved_baseline_failures_gate_healthy_pairs_without_masking_regressions() {
        let baseline = first_failed(results(
            "v0.13.0",
            "whisper",
            [10, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        ));
        let fixed = results("HEAD", "whisper", [1, 1, 1, 1, 1, 1, 1, 1, 1, 1]);
        let regressed = results("HEAD", "whisper", [0, 3, 3, 3, 3, 3, 3, 3, 3, 3]);
        let still_failed = first_failed(fixed.clone());

        let accepted = check(&baseline, &fixed, spoken(0.0)).unwrap();
        assert_eq!(accepted.decision, Decision::Accepted);
        assert!(accepted.to_string().contains("1 baseline failure fixed"));

        let masked = check(&baseline, &regressed, spoken(0.0)).unwrap();
        assert_eq!(masked.decision, Decision::Regressed);

        let inconclusive = check(&baseline, &still_failed, spoken(0.0)).unwrap();
        assert_eq!(inconclusive.decision, Decision::Inconclusive);
        assert!(!inconclusive.to_string().contains("baseline failure"));

        let too_few = check(
            &first_failed(fixture("v0.13.0", "whisper", &[("a", 10), ("b", 1)])),
            &fixture("HEAD", "whisper", &[("a", 0), ("b", 1)]),
            spoken(0.0),
        )
        .unwrap();
        assert_eq!(too_few.decision, Decision::Inconclusive);
    }

    #[test]
    fn resolved_written_baseline_failures_gate_remaining_pairs_and_fail_closed_when_empty() {
        let with_written = |label, errors: [usize; 2]| {
            edited(
                fixture(label, "whisper", &[("a", errors[0]), ("b", errors[1])]),
                |_, rows| {
                    for (row, err) in rows.iter_mut().zip(errors) {
                        row.written = Some("Hello world.".into());
                        row.written_errors = Some(WrittenScore {
                            words: crate::speech::results::Edits {
                                deletions: err,
                                ..Default::default()
                            },
                            reference_words: 2,
                            reference_marks: 1,
                            ..Default::default()
                        });
                    }
                },
            )
        };
        let baseline = first_failed(with_written("base", [2, 0]));
        let fixed = with_written("HEAD", [0, 0]);
        let regressed = with_written("HEAD", [0, 1]);

        let accepted = check(&baseline, &fixed, Gate::Written).unwrap();
        assert_eq!(accepted.decision, Decision::Accepted);
        assert!(accepted.to_string().contains("1 baseline failure fixed"));

        assert_eq!(
            check(&baseline, &regressed, Gate::Written)
                .unwrap()
                .decision,
            Decision::Regressed
        );
        let both_failed = check(&baseline, &first_failed(fixed.clone()), Gate::Written).unwrap();
        assert_eq!(both_failed.decision, Decision::Inconclusive);
        assert!(both_failed.to_string().contains("words -2"));
        assert!(!both_failed.to_string().contains("baseline failure"));

        let all_failed = edited(baseline.clone(), |_, rows| {
            rows[1].outcome = Outcome::Failed("decode".into());
        });
        assert_eq!(
            check(&all_failed, &fixed, Gate::Written).unwrap().decision,
            Decision::Inconclusive
        );

        let missing_base = edited(baseline, |_, rows| rows[0].written = None);
        let missing_cand = edited(fixed, |_, rows| rows[0].written = None);
        assert!(matches!(
            check(&missing_base, &missing_cand, Gate::Written),
            Err(CompareError::MissingWritten(id)) if id == "a"
        ));
    }

    #[test]
    fn one_build_puts_backends_in_columns() {
        let builds = [("whisper", 1), ("parakeet", 0)].map(|(backend, errors)| {
            edited(fixture("HEAD", backend, &[("a", errors)]), |header, _| {
                header.readout.build.label = Some("HEAD 200x3".to_owned());
            })
        });
        let tables = tables(&builds, false).unwrap();

        assert_eq!(tables[0].columns, ["whisper", "parakeet"]);
        assert_eq!(tables[0].conditions.backend, None);
        assert!(tables[0].to_string().contains("HEAD 200x3"));
    }

    #[test]
    fn results_that_differ_in_a_condition_never_share_a_table() {
        let gpu = edited(results("HEAD", "whisper", [1; 10]), |header, _| {
            header.readout.device = Device::Gpu;
        });
        let other_corpus = edited(results("HEAD", "whisper", [1; 10]), |header, _| {
            header.corpus_sha256 = "other".to_owned();
        });

        let tables = tables(
            &[results("v0.13.0", "whisper", [1; 10]), gpu, other_corpus],
            false,
        )
        .unwrap();

        assert_eq!(tables.len(), 3);
        assert!(tables.iter().all(|table| table.columns.len() == 1));
    }

    #[test]
    fn by_tag_adds_a_line_per_tag_without_a_real_time_factor() {
        let tagged = edited(results("HEAD", "whisper", [1; 10]), |header, rows| {
            header.audio_ms = 20_000;
            header.driver_wall_ms = 3_000;
            header.readout.load_ms = 1_000;
            for row in rows {
                row.tags = vec!["short".to_owned()];
                row.spoken_errors.reference_words = 10;
            }
        });

        let tables = tables(&[tagged], true).unwrap();

        let rows = &tables[0].rows;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].tag.as_deref(), Some("short"));
        assert_eq!(rows[1].cells[0].as_ref().unwrap().rtfx, None);
        assert!(tables[0].to_string().contains("WER 10.00%"));
    }

    #[test]
    fn the_same_cell_twice_is_refused() {
        let twice = [
            results("HEAD", "whisper", [1; 10]),
            results("HEAD", "whisper", [1; 10]),
        ];

        assert!(matches!(
            tables(&twice, false),
            Err(CompareError::Repeated { .. })
        ));
    }

    #[test]
    fn comparisons_require_matching_recordings_even_when_corpus_hashes_match() {
        let baseline = fixture("base", "whisper", &[("a", 1), ("b", 1), ("c", 0)]);
        let candidate = || fixture("HEAD", "whisper", &[("a", 1), ("b", 1), ("c", 0)]);
        for changed in [
            fixture("HEAD", "whisper", &[("a", 1), ("b", 1)]),
            fixture("HEAD", "whisper", &[("b", 1), ("a", 1), ("c", 0)]),
            edited(candidate(), |_, rows| {
                rows[0].spoken = "different words".into();
            }),
            edited(candidate(), |_, rows| {
                rows[0].spoken_errors.reference_words += 1;
            }),
            edited(candidate(), |_, rows| rows[0].tags.clear()),
        ] {
            assert!(matches!(
                check(&baseline, &changed, spoken(0.0)),
                Err(CompareError::Incomparable(_))
            ));
            assert!(matches!(
                tables(&[baseline.clone(), changed], true),
                Err(CompareError::Incomparable(_))
            ));
        }
    }

    #[test]
    fn a_worse_candidate_regresses_and_lists_what_changed() {
        let baseline = results("v0.13.0", "whisper", [1, 4, 2, 3, 1, 4, 2, 3, 1, 4]);
        let candidate = results("HEAD", "whisper", [3, 6, 4, 5, 3, 6, 4, 5, 3, 6]);

        let regressed = check(&baseline, &candidate, spoken(0.0)).unwrap();
        let same = check(&baseline, &baseline, spoken(0.0)).unwrap();

        assert_eq!(regressed.decision, Decision::Regressed);
        assert_eq!(regressed.changes.len(), 10);
        assert_eq!(regressed.changes[0].candidate, "heard with 3 errors");
        assert_eq!(same.decision, Decision::Accepted);
        assert!(same.changes.is_empty());
    }

    #[test]
    fn written_regressions_can_fail_an_unchanged_spoken_score() {
        let baseline = edited(fixture("base", "whisper", &[("aria", 0)]), |_, rows| {
            let row = &mut rows[0];
            row.written = Some("Aria.".into());
            row.written_errors = Some(WrittenScore {
                reference_words: 1,
                reference_marks: 1,
                ..Default::default()
            });
            row.names = Some(NameScore {
                expected: 1,
                found: 1,
            });
        });
        let change = |edit: fn(&mut Row)| {
            edited(baseline.clone(), |header, rows| {
                header.readout.build.label = Some("HEAD".into());
                edit(&mut rows[0]);
            })
        };
        let written =
            |a: &Results, b: &Results| check(a, b, Gate::Written).map(|result| result.decision);
        for candidate in [
            change(|r| r.written_errors.as_mut().unwrap().words.deletions += 1),
            change(|r| r.written_errors.as_mut().unwrap().punctuation.insertions += 1),
            change(|r| r.written_errors.as_mut().unwrap().case += 1),
            change(|r| r.names.as_mut().unwrap().found -= 1),
        ] {
            assert_eq!(written(&baseline, &candidate).unwrap(), Decision::Regressed);
            assert_eq!(written(&candidate, &baseline).unwrap(), Decision::Accepted);
        }
        for candidate in [
            change(|r| r.written_errors = None),
            change(|r| r.written_errors.as_mut().unwrap().reference_marks += 1),
            change(|r| r.names = None),
            change(|r| r.names.as_mut().unwrap().expected += 1),
        ] {
            assert!(matches!(
                written(&baseline, &candidate),
                Err(CompareError::Incomparable(_))
            ));
            assert!(matches!(
                tables(&[baseline.clone(), candidate], false),
                Err(CompareError::Incomparable(_))
            ));
        }
        let failed = first_failed(baseline.clone());
        assert_eq!(written(&baseline, &failed).unwrap(), Decision::Inconclusive);
    }

    #[test]
    fn exact_writing_requires_a_reference_and_preserves_spacing() {
        let result = fixture("HEAD", "parakeet", &[("pair", 0)]);
        assert!(written_mismatches(&result).is_err());
        let exact = edited(result, |_, rows| {
            rows[0].written = Some("Read and/or write.".into());
            rows[0].text = "Read and/or write.".into();
        });
        assert!(written_mismatches(&exact).unwrap().is_empty());
        let changed = edited(exact, |_, rows| rows[0].text = "Read and /or write.".into());
        assert_eq!(written_mismatches(&changed).unwrap(), ["pair"]);
    }

    #[test]
    fn removing_a_repeat_improves_writing_despite_higher_spoken_wer() {
        let transcript = |text: &str| {
            edited(results("HEAD", "whisper", [0; 10]), |_, rows| {
                for row in rows {
                    row.spoken = "hello hello world".into();
                    row.written = Some("Hello world.".into());
                    row.text = text.into();
                    let scores = score::score(
                        "en",
                        &row.spoken,
                        row.written.as_deref(),
                        &Default::default(),
                        &row.outcome,
                        text,
                    );
                    row.spoken_errors = scores.spoken.into();
                    row.written_errors = scores.written.map(Into::into);
                }
            })
        };
        let (base, cleaned) = (transcript("Hello hello world."), transcript("Hello world."));
        let summary = cell(&cleaned, None, None).summary();
        assert!(summary.starts_with(
            "written word errors 0/20 (0.0%) · sentence ending errors 0/10 (0.0%) · capitalization errors 0/20 (0.0%) · spoken WER 33.33%"
        ));
        assert_eq!(
            check(&base, &cleaned, spoken(0.0)).unwrap().decision,
            Decision::Regressed
        );
        assert_eq!(
            check(&base, &cleaned, Gate::Written).unwrap().decision,
            Decision::Accepted
        );
    }

    #[test]
    fn references_with_no_words_leave_no_rate_and_no_verdict() {
        let wordless = |label| {
            edited(results(label, "whisper", [0; 10]), |_, rows| {
                for row in rows {
                    row.spoken_errors.reference_words = 0;
                    row.spoken_errors.words.insertions = 5;
                }
            })
        };

        let comparison = check(&wordless("v0.13.0"), &wordless("HEAD"), spoken(0.01)).unwrap();

        assert!(matches!(
            comparison.measurement,
            Measurement::Spoken {
                baseline_wer: None,
                candidate_wer: None,
                ..
            }
        ));
        assert_eq!(comparison.decision, Decision::Inconclusive);
    }

    #[test]
    fn a_draw_of_only_wordless_entries_leaves_the_interval() {
        let one_word = |label, errors| {
            edited(results(label, "whisper", [0; 10]), |_, rows| {
                for row in rows.iter_mut() {
                    row.spoken_errors.reference_words = 0;
                }
                rows[0].spoken_errors.reference_words = 1;
                rows[0].spoken_errors.words.substitutions = errors;
            })
        };

        let comparison =
            check(&one_word("v0.13.0", 0), &one_word("HEAD", 1), spoken(0.01)).unwrap();

        assert!(matches!(
            comparison.measurement,
            Measurement::Spoken {
                interval: Some((1.0, 1.0)),
                ..
            }
        ));
        assert_eq!(comparison.decision, Decision::Regressed);
    }

    #[test]
    fn results_that_measured_something_else_are_incomparable() {
        let baseline = results("v0.13.0", "whisper", [1; 10]);
        type Edit = fn(&mut Header);
        let cases: [(&str, Edit); 3] = [
            ("scorer", |header| header.scorer_sha256 = "new".to_owned()),
            ("device", |header| header.readout.device = Device::Gpu),
            ("model files", |header| {
                header.readout.model.files[0].sha256 = "other weights".to_owned();
            }),
        ];
        for (differs, edit) in cases {
            let candidate = edited(results("HEAD", "whisper", [1; 10]), |header, _| {
                edit(header);
            });

            let refused = check(&baseline, &candidate, spoken(0.0));

            assert!(
                matches!(&refused, Err(CompareError::Incomparable(names)) if names == &[differs]),
                "{differs}: {refused:?}"
            );
        }
        for margin in [f64::NAN, -0.001, 1.0] {
            assert!(
                matches!(
                    check(&baseline, &baseline, spoken(margin)),
                    Err(CompareError::Margin(_))
                ),
                "{margin}"
            );
        }
    }

    #[test]
    fn a_baseline_omits_the_host_and_survives_failed_or_stale_updates() {
        let directory = tempfile::tempdir().unwrap();
        let run = directory.path().join("run.jsonl");
        let destination = directory.path().join("baselines/stt.jsonl");
        edited(results("HEAD", "whisper", [1; 10]), |header, _| {
            header.scorer_sha256 = score::fingerprint().unwrap();
        })
        .write(&run)
        .unwrap();

        save_baseline(&run, &destination).unwrap();

        let saved = Results::load(&destination).unwrap();
        assert_eq!(saved.header().provenance.host, None);
        let kept = fs::read(&destination).unwrap();
        let failing = directory.path().join("failing.jsonl");
        first_failed(saved).write(&failing).unwrap();

        assert!(matches!(
            save_baseline(&failing, &destination),
            Err(CompareError::Failed(1))
        ));
        assert_eq!(fs::read(&destination).unwrap(), kept);

        let stale = directory.path().join("stale.jsonl");
        edited(results("HEAD", "whisper", [1; 10]), |header, _| {
            header.scorer_sha256 = "an older scorer".to_owned();
        })
        .write(&stale)
        .unwrap();

        let saved = save_baseline(&stale, &destination);

        assert!(matches!(saved, Err(CompareError::StaleScorer)), "{saved:?}");
        assert_eq!(fs::read(&destination).unwrap(), kept);
    }
}
