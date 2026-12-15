//! The shared name table types, at each segment and at the end, what a
//! per-project matcher typed for the same parts.

use aria_kit::cancel::CancelToken;
use aria_kit::transcription::HeardBoundary;
use aria_kit::transcription::layer::SegmentCorrector;
use aria_kit::transcription::layer::VocabularyMatcher;
use aria_kit::transcription::layer::vocabulary::{
    Holders, NameTable, PersonalRules, Slot, Term, matching_forms,
};

const NAMES: &[&str] = &[
    "aria-kit",
    "aria_kit",
    "main.rs",
    "aria",
    "Aria",
    "db2-kit",
    "foo_bar",
    "foo-bar",
    "kit.rs",
    "src/main.rs",
    "arya-kit",
    "Main.rs",
];
const PATHS: &[&str] = &["src", "crates", "docs", "aria"];
const SEEDS: u64 = 3;
const PARTS: usize = 4;

fn personal() -> PersonalRules {
    PersonalRules::new(
        vec!["Aria".into()],
        vec![("arya".into(), "aria".into()), ("kid".into(), "kit".into())],
    )
}

/// A small deterministic generator, so every run draws the same parts.
struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        ((self.0 >> 33) as usize) % bound
    }
}

struct Part {
    terms: Vec<Term>,
    paths: Vec<&'static str>,
}

fn part(rng: &mut Rng) -> Part {
    let mut terms = Vec::new();
    for name in NAMES {
        if rng.below(2) == 0 {
            terms.push(Term {
                canonical: (*name).to_owned(),
                priority: 1 + u32::try_from(rng.below(2)).unwrap(),
            });
        }
    }
    let paths = PATHS
        .iter()
        .copied()
        .filter(|_| rng.below(2) == 0)
        .collect();
    Part { terms, paths }
}

/// Each seed's parts, then the same parts with the second drawn again.
fn states() -> Vec<(String, Vec<Part>)> {
    let mut states = Vec::new();
    for seed in 1..=SEEDS {
        let mut rng = Rng(seed);
        let parts: Vec<Part> = (0..PARTS).map(|_| part(&mut rng)).collect();
        let rescanned: Vec<Part> = parts
            .iter()
            .enumerate()
            .map(|(index, part)| {
                if index == 1 {
                    self::part(&mut rng)
                } else {
                    Part {
                        terms: part.terms.clone(),
                        paths: part.paths.clone(),
                    }
                }
            })
            .collect();
        states.push((format!("seed {seed}"), parts));
        states.push((format!("seed {seed} rescanned"), rescanned));
    }
    states
}

fn sayings() -> Vec<String> {
    let mut said: Vec<String> = NAMES.iter().flat_map(|name| matching_forms(name)).collect();
    said.extend(said.clone().iter().map(|form| form.replace("aria", "arya")));
    said.extend(said.clone().iter().map(|form| format!("open {form} now")));
    said.extend(
        PATHS
            .iter()
            .map(|path| format!("cd {path} forward slash main")),
    );
    said
}

/// Every way the trace streams `said`: whole, a word at a time, and split
/// in two at each word.
fn cuts(said: &str) -> Vec<Vec<String>> {
    let words: Vec<&str> = said.split(' ').collect();
    let mut cuts = vec![
        vec![said.to_owned()],
        words.iter().map(|word| (*word).to_owned()).collect(),
    ];
    for at in 1..words.len() {
        cuts.push(vec![words[..at].join(" "), words[at..].join(" ")]);
    }
    cuts
}

/// What `matcher` types for every saying and cut: each segment's text,
/// then the whole text at the end.
fn trace(matcher: &VocabularyMatcher) -> Vec<String> {
    let mut lines = Vec::new();
    for said in sayings() {
        for cut in cuts(&said) {
            let mut corrector = SegmentCorrector::new(matcher);
            let typed: Vec<Option<String>> = cut
                .iter()
                .map(|segment| {
                    corrector
                        .push(segment, &HeardBoundary::Unknown)
                        .map(|typed| typed.text)
                })
                .collect();
            let end = corrector.finish();
            lines.push(format!("{cut:?} -> {typed:?} {:?}", end.text));
        }
    }
    lines
}

/// FNV-1a over the lines, so a whole served set's trace fits one line.
fn digest(lines: &[String]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for line in lines {
        for byte in line.bytes().chain(std::iter::once(b'\n')) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

fn recorded() -> Vec<(String, String)> {
    include_str!("fixtures/vocabulary-traces.txt")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| {
            let (state, rest) = line.split_once('\t').unwrap();
            (state.to_owned(), rest.to_owned())
        })
        .collect()
}

#[test]
fn the_table_types_what_the_old_matcher_typed_for_each_served_set() {
    let mut typed = Vec::new();
    for (state, parts) in states() {
        let table =
            parts
                .iter()
                .enumerate()
                .fold(NameTable::new(personal()), |table, (index, part)| {
                    table
                        .with_part(
                            Slot::new(index).unwrap(),
                            &part.terms,
                            &part.paths,
                            usize::MAX,
                            &CancelToken::never(),
                        )
                        .unwrap()
                });
        for bits in 0u32..1 << PARTS {
            let served: Holders = (0..PARTS)
                .filter(|index| bits & (1 << index) != 0)
                .map(|index| Slot::new(index).unwrap())
                .collect();
            let lines = trace(&table.matcher(served));
            let digest = digest(&lines);
            typed.push((
                state.clone(),
                format!("{bits:04b}\t{}\t{digest:016x}", lines.len()),
            ));
        }
    }
    let recorded = recorded();
    assert_eq!(typed.len(), recorded.len());
    for (typed, recorded) in typed.iter().zip(&recorded) {
        assert_eq!(typed, recorded);
    }
}
