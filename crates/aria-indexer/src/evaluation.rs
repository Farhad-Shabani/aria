use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use aria_kit::cancel::{CancelToken, Deadline};
use serde_json::{Value, json};

use super::collection;
use super::extract::LocalExtractor;
use aria_kit::transcription::layer::vocabulary::{MatchError, PersonalRules, VocabularyMatcher};

use super::{discover, select};

/// A home folder above every test root, so no walk reaches it.
fn outside() -> &'static Path {
    Path::new("/")
}

const FILES: &[&str] = &[
    "java/ledger-api/Main.java",
    "swift/watch-link/Client.swift",
    "rust/aria-kit/lib.rs",
    "python/batch_job/task.py",
    "web/design.tokens",
    "notes/Harbor-Plan/report.txt",
    "notes/Persephone/report.txt",
    "notes/URLSession/report.txt",
    "notes/sync-id/report.txt",
    "other/Sync-Id/report.txt",
];
const STRUCTURED: &[(&str, &str)] = &[
    ("ledger dash api", "ledger-api"),
    ("watch dash link", "watch-link"),
    ("aria dash kit", "aria-kit"),
    ("batch underscore job", "batch_job"),
    ("design dot tokens", "design.tokens"),
    ("harbor dash plan", "Harbor-Plan"),
];
const UNSUPPORTED: &[(&str, &str)] = &[("persefony", "Persephone"), ("url session", "URLSession")];
const NEGATIVES: &[&str] = &[
    "ordinary prose stays ordinary",
    "sync dash id",
    "sync hyphen id",
    "aria dot kit",
    "ledger-api",
];

fn fixture(parent: &Path) -> std::path::PathBuf {
    let root = parent.join("fixture");
    for relative in FILES {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
    }
    root
}

fn corrected(matcher: &VocabularyMatcher, input: &str) -> String {
    matcher.correct(input).unwrap_or_else(|| input.to_owned())
}

fn case_counts(matcher: &VocabularyMatcher) -> Value {
    json!({
        "structured": {
            "denominator": STRUCTURED.len(),
            "exact_target": STRUCTURED.iter().filter(|(input, target)| corrected(matcher, input) == *target).count(),
        },
        "unsupported_plain_name_or_spoken_camel_case": {
            "denominator": UNSUPPORTED.len(),
            "exact_target": UNSUPPORTED.iter().filter(|(input, target)| corrected(matcher, input) == *target).count(),
        },
        "negative_or_confusable": {
            "denominator": NEGATIVES.len(),
            "changed": NEGATIVES.iter().filter(|input| matcher.correct(input).is_some()).count(),
        },
        "split_segments": {
            "denominator": 2,
            "changed": (["open aria dash", "kit"].iter().filter(|input| matcher.correct(input).is_some()).count()),
        },
    })
}

fn measure(root: &Path, repetitions: usize, fixed_cases: bool) -> Result<Value, Value> {
    let cancel = CancelToken::never();
    let mut samples = Vec::new();
    let mut counts = Value::Null;
    let mut cases = Value::Null;
    for _ in 0..repetitions {
        let started = Instant::now();
        let discovery = discover::scan(
            root,
            &mut LocalExtractor,
            outside(),
            aria_platform::volume::Mounts::load().unwrap(),
            Deadline::never(),
            &cancel,
        )
        .map_err(|error| failure("cold_scan", scan_category(&error)))?;
        let cold_scan_us = started.elapsed().as_secs_f64() * 1e6;
        let started = Instant::now();
        let selection = select::terms(
            &discovery.sources,
            &discovery.folders,
            &discovery.content_terms,
            &cancel,
        )
        .map_err(|error| failure("selection", selection_category(&error)))?;
        let select_us = started.elapsed().as_secs_f64() * 1e6;
        let started = Instant::now();
        let matcher =
            VocabularyMatcher::compile_with(&selection.terms, PersonalRules::default(), &cancel)
                .map_err(|error| {
                    failure(
                        "compile",
                        match error {
                            MatchError::Cancelled => "cancelled",
                            MatchError::TooLarge => "too_large",
                            MatchError::InvalidName => "invalid_name",
                        },
                    )
                })?;
        let compile_us = started.elapsed().as_secs_f64() * 1e6;
        counts = json!({
            "sources": discovery.sources.len(),
            "candidates": discovery.sources.iter().map(|source| source.candidates.len()).sum::<usize>(),
            "selected": selection.terms.len(),
            "found": selection.found,
            "entries": discovery.coverage.entries,
            "bytes_read": discovery.coverage.ignore_bytes,
            "hidden": discovery.coverage.hidden,
            "symlinks": discovery.coverage.symlinks,
            "unsupported": discovery.coverage.unsupported,
            "repos": discovery.coverage.repos,
            "unreadable": discovery.coverage.unreadable,
            "partial": discovery.coverage.completeness.is_partial(),
        });
        if fixed_cases {
            cases = case_counts(&matcher);
        }
        samples.push(
            json!({ "cold_scan_us": cold_scan_us, "select_us": select_us,
            "compile_us": compile_us }),
        );
    }
    Ok(json!({ "repetitions": repetitions, "counts": counts, "cases": cases, "timings": samples }))
}

fn failure(stage: &str, category: &str) -> Value {
    json!({ "status": "failed", "stage": stage, "category": category })
}

fn scan_category(error: &collection::Error<super::extract::Error>) -> &'static str {
    match error {
        collection::Error::Cancelled => "cancelled",
        collection::Error::InvalidDirectory => "invalid_directory",
        collection::Error::Unstable => "unstable",
        collection::Error::Forbidden => "forbidden",
        collection::Error::Network => "network",
        collection::Error::MountTable(_) => "mount_table",
        collection::Error::InvalidOutput => "invalid_output",
        collection::Error::Extractor(_) => "extractor_error",
        collection::Error::Io(_) => "io_error",
    }
}

fn selection_category(error: &select::Error) -> &'static str {
    match error {
        select::Error::TooLarge => "too_large",
        select::Error::Cancelled => "cancelled",
    }
}

fn cooperative_cancellation(parent: &Path) -> Value {
    let root = parent.join("cancellation");
    fs::create_dir(&root).unwrap();
    for index in 0..2000 {
        fs::write(root.join(format!("name-{index}.rs")), "").unwrap();
    }
    let mut samples = Vec::new();
    for _ in 0..100 {
        let signalled = Arc::new(Mutex::new(None));
        let observed = Arc::clone(&signalled);
        let checks = AtomicUsize::new(0);
        let cancel = CancelToken::from_fn(move || {
            if checks.fetch_add(1, Ordering::Relaxed) >= 1000 {
                observed.lock().unwrap().get_or_insert_with(Instant::now);
                true
            } else {
                false
            }
        });
        assert!(
            discover::scan(
                &root,
                &mut LocalExtractor,
                outside(),
                aria_platform::volume::Mounts::load().unwrap(),
                Deadline::never(),
                &cancel
            )
            .is_err()
        );
        samples.push(
            signalled
                .lock()
                .unwrap()
                .expect("signal observed")
                .elapsed()
                .as_secs_f64()
                * 1e6,
        );
    }
    samples.sort_by(f64::total_cmp);
    json!({
        "metric": "return_after_first_observed_cooperative_signal_us",
        "limitation": "same-thread injected signal; excludes external scheduling, worker wakeup, and active recording contention",
        "samples": samples.len(), "p99_us": samples[98], "sorted_us": samples,
    })
}

#[test]
#[ignore = "release diagnostic; writes only to ARIA_VOCABULARY_COLLECTION_RESULTS when set"]
fn vocabulary_collection_benchmark() {
    if cfg!(debug_assertions) {
        panic!("run this diagnostic with --release");
    }
    let temporary = tempfile::tempdir().unwrap();
    let root = fixture(temporary.path());
    let fixed = measure(&root, 20, true).expect("fixed fixture diagnostic failed");
    let selected = std::env::var_os("ARIA_VOCABULARY_SCAN_DIR")
        .map(|root| measure(Path::new(&root), 3, false).unwrap_or_else(|failure| failure));
    let report = json!({
        "diagnostic_only": true,
        "fixture_version": 2,
        "corpus": "ten fixed file and folder names across Java, Swift, Rust, Python, web, and notes; not held out",
        "limitations": "raw fixed-case counts, not population accuracy; cold means no extraction cache, not an OS cold filesystem; no real dictation latency or deployment acceptance claim",
        "fixed_fixtures": fixed,
        "selected_folder": selected,
        "cooperative_cancellation": cooperative_cancellation(temporary.path()),
    });
    if let Some(path) = std::env::var_os("ARIA_VOCABULARY_COLLECTION_RESULTS") {
        let path = Path::new(&path);
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .expect("output requires a parent directory");
        assert_eq!(
            fs::metadata(parent).unwrap().permissions().mode() & 0o777,
            0o700,
            "output directory must be private"
        );
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap();
        serde_json::to_writer_pretty(&mut file, &report).unwrap();
        writeln!(file).unwrap();
    }
    println!("{report}");
}
