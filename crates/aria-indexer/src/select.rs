use std::collections::{HashMap, HashSet};
use std::path::Component;

use aria_kit::cancel::CancelToken;
use aria_kit::transcription::layer::vocabulary::{
    Term, is_english_or_plural, matching_forms, spells_without_symbol, spoken_tokens,
};

use super::scan::{MAX_SOURCE_BYTES, MAX_TERMS, SELECTED_TERMS};
use super::{Source, content};

const MAX_WORDS: usize = 6;
const MAX_NUMBER_DIGITS: usize = 2;
const MAX_CONTENT_TERMS: usize = 50;
const MAX_BOOST_PATHS: usize = 150;
pub(crate) const MAX_BOOST_PHRASES: usize = 200;

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("vocabulary selection was cancelled")]
    Cancelled,
    #[error("vocabulary selection exceeds the evidence or scratch limit")]
    TooLarge,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    pub(crate) terms: Vec<Term>,
    /// Folder names a named slash glues to, shallowest first, up to the cap.
    /// "crates forward slash aria" → `crates/aria`.
    pub(crate) folder_names: Vec<String>,
    pub(crate) boost_phrases: Vec<String>,
    /// Names that pass the keep rules, before the cap.
    pub(crate) found: usize,
}

/// A file or folder name is kept only with a symbol and when short, with at
/// most one short number: `vex16.rs`, not `icon-1024-dark.png`.
pub(crate) fn eligible(name: &str) -> bool {
    if name.is_empty() || name.len() > 256 || name.chars().any(char::is_control) {
        return false;
    }
    let mut parts = 0;
    let mut words = 0;
    let mut numbers = 0;
    for part in name.split(['.', '-', '_']).filter(|part| !part.is_empty()) {
        if !part.chars().all(char::is_alphanumeric) || part.chars().all(char::is_numeric) {
            return false;
        }
        parts += 1;
        for word in spoken_words(part) {
            words += 1;
            if word.chars().all(char::is_numeric) {
                numbers += 1;
                if word.chars().count() > MAX_NUMBER_DIGITS {
                    return false;
                }
            }
        }
    }
    parts >= 2 && words <= MAX_WORDS && numbers <= 1
}

/// `AppDelegate` → `App`, `Delegate`; `HTMLParser` → `HTML`, `Parser`;
/// `vex16` → `vex`, `16`.
fn spoken_words(part: &str) -> Vec<&str> {
    let characters: Vec<(usize, char)> = part.char_indices().collect();
    let mut words = Vec::new();
    let mut start = 0;
    for index in 1..characters.len() {
        let (offset, character) = characters[index];
        let previous = characters[index - 1].1;
        let lower_follows = characters
            .get(index + 1)
            .is_some_and(|(_, next)| next.is_lowercase());
        if previous.is_numeric() != character.is_numeric()
            || (previous.is_lowercase() && character.is_uppercase())
            || (previous.is_uppercase() && character.is_uppercase() && lower_follows)
        {
            words.push(&part[start..offset]);
            start = offset;
        }
    }
    words.push(&part[start..]);
    words
}

/// Keeps eligible file, folder, and content terms that share no spoken form,
/// shallow names first, up to the cap. Builds collision-free boost phrases
/// from non-colliding candidates before capping. Folder names come from
/// `folders` alone at their shallowest depth, whatever their files are named.
pub(crate) fn terms(
    sources: &[Source],
    folders: &HashMap<String, usize>,
    content_terms: &[String],
    cancel: &CancelToken,
) -> Result<Selection, Error> {
    let check = || {
        if cancel.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    };
    check()?;
    let mut count = content_terms.len();
    if count > MAX_TERMS {
        return Err(Error::TooLarge);
    }
    let mut scratch = 64 * 1024;
    let mut depths: HashMap<&str, usize> = HashMap::new();
    let mut path_ranks: HashMap<&str, (u8, usize)> = HashMap::new();
    let mut names: Vec<(usize, &str)> = Vec::new();
    for (name, &depth) in folders {
        check()?;
        charge(&mut scratch, 256)?;
        names.push((depth, name));
    }
    for source in sources {
        check()?;
        count = count
            .checked_add(source.candidates.len())
            .ok_or(Error::TooLarge)?;
        if count > MAX_TERMS {
            return Err(Error::TooLarge);
        }
        let mut depth = 0usize;
        let mut first_component: Option<&str> = None;
        for component in source.relative_path.components() {
            if let Component::Normal(part) = component {
                if first_component.is_none() {
                    first_component = part.to_str();
                }
                depth += 1;
            }
        }
        let tier = if depth <= 1 {
            0
        } else if first_component.is_some_and(content::is_safe_config_dotfolder) {
            1
        } else {
            2
        };
        for candidate in &source.candidates {
            check()?;
            let canonical = candidate.canonical.as_str();
            if !eligible(canonical) {
                continue;
            }
            match depths.get_mut(canonical) {
                Some(shallowest) => *shallowest = (*shallowest).min(depth),
                None => {
                    charge(&mut scratch, 256)?;
                    depths.insert(canonical, depth);
                }
            }
            if content::is_boostable_path_name(canonical) {
                let rank = (tier, depth);
                path_ranks
                    .entry(canonical)
                    .and_modify(|existing| {
                        if rank < *existing {
                            *existing = rank;
                        }
                    })
                    .or_insert(rank);
            }
        }
    }
    let mut ranked_content = Vec::new();
    for term in content_terms {
        check()?;
        let canonical = term.as_str();
        if !is_selectable_content_term(canonical) {
            continue;
        }
        charge(&mut scratch, 256)?;
        ranked_content.push(canonical);
    }
    let mut aliases: HashMap<String, &str> = HashMap::new();
    let mut conflicts = HashSet::new();
    for &canonical in depths.keys().chain(&ranked_content) {
        check()?;
        for alias in matching_forms(canonical) {
            check()?;
            if let Some(&other) = aliases.get(&alias) {
                if other != canonical {
                    conflicts.insert(other);
                    conflicts.insert(canonical);
                }
            } else {
                charge(&mut scratch, 128 + 2 * alias.capacity())?;
                aliases.insert(alias, canonical);
            }
        }
    }
    let mut accepted = Vec::new();
    for canonical in ranked_content {
        check()?;
        if conflicts.contains(canonical) || accepted.contains(&canonical) {
            continue;
        }
        depths.entry(canonical).or_insert(0);
        accepted.push(canonical);
        if accepted.len() == MAX_CONTENT_TERMS {
            break;
        }
    }
    let boost_phrases = build_boost_phrases(&accepted, &path_ranks, &conflicts, &aliases, cancel)?;
    let mut kept: Vec<(usize, &str)> = depths
        .into_iter()
        .filter(|(canonical, _)| !conflicts.contains(canonical))
        .map(|(canonical, depth)| (depth, canonical))
        .collect();
    check()?;
    kept.sort_unstable();
    check()?;
    let found = kept.len();
    let terms = kept
        .into_iter()
        .take(SELECTED_TERMS)
        .map(|(_, canonical)| Term {
            canonical: canonical.to_owned(),
            priority: 1,
        })
        .collect();
    check()?;
    names.sort_unstable();
    let folders = names
        .into_iter()
        .take(SELECTED_TERMS)
        .map(|(_, folder)| folder.to_owned())
        .collect();
    Ok(Selection {
        terms,
        folder_names: folders,
        boost_phrases,
        found,
    })
}

fn is_selectable_content_term(term: &str) -> bool {
    if term.contains(['.', '-', '_']) {
        return eligible(term);
    }
    if term.bytes().all(|b| b.is_ascii_lowercase()) && content::is_generic_word(term) {
        return false;
    }
    spells_without_symbol(term)
}

fn spoken_phrase(canonical: &str, aliases: &HashMap<String, &str>) -> Option<String> {
    if !canonical.is_ascii() {
        return None;
    }
    let tokens = spoken_tokens(canonical);
    if tokens.is_empty() || tokens.iter().any(|t| t.chars().all(char::is_numeric)) {
        return None;
    }
    let preferred = tokens.join(" ");
    if aliases.get(&preferred).copied() == Some(canonical) {
        return Some(preferred);
    }
    // spoken_tokens collapses symbol runs; the matcher speaks each symbol.
    matching_forms(canonical)
        .find(|form| form.bytes().all(|b| b.is_ascii_alphanumeric() || b == b' '))
}

fn build_boost_phrases(
    content_terms: &[&str],
    path_ranks: &HashMap<&str, (u8, usize)>,
    conflicts: &HashSet<&str>,
    aliases: &HashMap<String, &str>,
    cancel: &CancelToken,
) -> Result<Vec<String>, Error> {
    let mut phrases = Vec::with_capacity(MAX_BOOST_PHRASES);
    let mut seen: HashSet<String> = HashSet::new();

    for term in content_terms {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let Some(phrase) = spoken_phrase(term, aliases) else {
            continue;
        };
        if !phrase.contains(' ')
            && (content::is_generic_word(&phrase) || is_english_or_plural(&phrase))
        {
            continue;
        }
        if seen.insert(phrase.clone()) {
            phrases.push(phrase);
            if phrases.len() == MAX_BOOST_PHRASES {
                return Ok(phrases);
            }
        }
    }

    let mut ranked_paths: Vec<(u8, usize, String, &str)> = path_ranks
        .iter()
        .filter(|(name, _)| !conflicts.contains(*name))
        .map(|(&name, &(tier, depth))| (tier, depth, name.to_ascii_lowercase(), name))
        .collect();
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    ranked_paths.sort_unstable();

    let mut path_count = 0usize;
    for (_, _, _, name) in ranked_paths {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if path_count >= MAX_BOOST_PATHS || phrases.len() >= MAX_BOOST_PHRASES {
            break;
        }
        if let Some(phrase) = spoken_phrase(name, aliases)
            && seen.insert(phrase.clone())
        {
            phrases.push(phrase);
            path_count += 1;
        }
    }

    Ok(phrases)
}

/// Names with no letter, or with a symbol other than `-`, are skipped: the
/// latter are terms already. A hyphenated name stays, so `aria-kit` glues in
/// `aria-kit/src`.
pub(crate) fn is_folder_name(name: &str) -> bool {
    name.chars().all(|c| c.is_alphanumeric() || c == '-') && name.chars().any(char::is_alphabetic)
}

fn charge(scratch: &mut usize, bytes: usize) -> Result<(), Error> {
    *scratch = scratch.checked_add(bytes).ok_or(Error::TooLarge)?;
    if *scratch > MAX_SOURCE_BYTES {
        return Err(Error::TooLarge);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Candidate, SourceKind};

    fn source(path: &str, names: &[impl AsRef<str>]) -> Source {
        Source {
            relative_path: path.into(),
            kind: SourceKind::FileName,
            candidates: names
                .iter()
                .map(|name| Candidate {
                    canonical: name.as_ref().into(),
                    span: 0..name.as_ref().len(),
                })
                .collect(),
        }
    }

    fn select(sources: &[Source]) -> Selection {
        terms(sources, &HashMap::new(), &[], &CancelToken::never()).unwrap()
    }

    /// Distinct sayable names: `name-aaaa`, `name-aaab`, …
    fn generated(count: usize) -> Vec<String> {
        (0..count)
            .map(|mut index| {
                let mut letters = [b'a'; 4];
                for letter in letters.iter_mut().rev() {
                    *letter += (index % 26) as u8;
                    index /= 26;
                }
                format!("name-{}", std::str::from_utf8(&letters).unwrap())
            })
            .collect()
    }

    fn canonicals(selection: &Selection) -> Vec<&str> {
        selection
            .terms
            .iter()
            .map(|term| term.canonical.as_str())
            .collect()
    }

    #[test]
    fn a_name_is_kept_only_with_a_symbol_and_a_sayable_shape() {
        for (name, kept) in [
            ("Cargo.toml", true),
            ("aria-kit", true),
            ("écho-stt", true),
            ("batch_job.py", true),
            ("vex16.rs", true),
            ("AppDelegate.swift", true),
            ("README", false),
            ("Makefile", false),
            ("261018-dependency-audit.md", false),
            ("icon-1024-dark.png", false),
            ("utf-8", false),
            ("model.v123.bin", false),
            ("one-two-three-four-five-six.rs", false),
            ("one-two-three-four-five.rs", true),
            ("my notes.txt", false),
            ("name.", false),
        ] {
            assert_eq!(eligible(name), kept, "{name}");
        }
    }

    #[test]
    fn shallow_names_win_the_cap() {
        let names = generated(SELECTED_TERMS);
        let mut sources: Vec<Source> = names
            .iter()
            .map(|name| source(&format!("a/b/{name}"), &[name]))
            .collect();
        sources.push(source("zeta-top.rs", &["zeta-top.rs"]));
        sources.push(source("a/b/zeta-top.rs", &["zeta-top.rs"]));
        let selected = select(&sources);
        assert_eq!(selected.found, SELECTED_TERMS + 1);
        assert_eq!(selected.terms.len(), SELECTED_TERMS);
        assert_eq!(canonicals(&selected)[0], "zeta-top.rs");
    }

    #[test]
    fn folder_names_come_shallowest_first() {
        let folders = HashMap::from(
            [
                ("crates", 1),
                ("aria-kit", 2),
                ("src", 3),
                ("docs", 1),
                ("tools", 1),
                ("aria-cli", 2),
            ]
            .map(|(name, depth)| (name.to_owned(), depth)),
        );
        let selected = terms(&[], &folders, &[], &CancelToken::never()).unwrap();
        assert_eq!(
            selected.folder_names,
            ["crates", "docs", "tools", "aria-cli", "aria-kit", "src"]
        );
    }

    #[test]
    fn selection_ignores_source_order() {
        let mut sources = vec![
            source("one/two", &["zeta9.rs", "alpha.rs"]),
            source("one", &["beta.rs", "README"]),
            source("three", &["alpha.rs"]),
        ];
        let expected = select(&sources);
        assert_eq!(canonicals(&expected), ["alpha.rs", "beta.rs", "zeta9.rs"]);
        assert_eq!(expected.found, 3);
        sources.reverse();
        assert_eq!(select(&sources), expected);
    }

    #[test]
    fn collisions_below_the_cap_remove_both_names() {
        let mut names = generated(SELECTED_TERMS);
        names.push("aria-stt".to_owned());
        names.push("Aria-STT".to_owned());
        let selected = select(&[source("one", &names)]);
        assert_eq!(selected.found, SELECTED_TERMS);
        assert!(
            !selected
                .terms
                .iter()
                .any(|term| term.canonical.starts_with("aria"))
        );
    }

    #[test]
    fn a_full_entry_budget_of_names_fits_the_scratch_limit() {
        let names = generated(20_000);
        let selected = select(&[source("one", &names)]);
        assert_eq!(selected.found, 20_000);
    }

    #[test]
    fn a_cancelled_selection_fails() {
        let cancel = CancelToken::new();
        cancel.cancel();
        assert!(matches!(
            terms(&[], &HashMap::new(), &[], &cancel),
            Err(Error::Cancelled)
        ));
        let names = generated(64);
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let cancel = CancelToken::from_fn(move || {
            checks.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 100
        });
        assert!(matches!(
            terms(&[source("one", &names)], &HashMap::new(), &[], &cancel),
            Err(Error::Cancelled)
        ));
    }

    #[test]
    fn evidence_past_the_limits_is_too_large() {
        let mut input = source("one", &["name.rs"]);
        input
            .candidates
            .resize(MAX_TERMS + 1, input.candidates[0].clone());
        assert!(matches!(
            terms(&[input], &HashMap::new(), &[], &CancelToken::never()),
            Err(Error::TooLarge)
        ));
        let names = generated(MAX_TERMS);
        assert!(matches!(
            terms(
                &[source("one", &names)],
                &HashMap::new(),
                &[],
                &CancelToken::never()
            ),
            Err(Error::TooLarge)
        ));
    }

    #[test]
    fn content_terms_respect_the_selection_cap_and_collision_rules() {
        let mut names = generated(SELECTED_TERMS);
        names.push("Parakeet-RS".to_owned());
        let sources = [source("one", &names)];
        let content: Vec<String> = vec![
            "Kokoro".into(),
            "parakeet-rs".into(),
            "SileroVad".into(),
            "SileroVAD".into(),
            "app".into(),
        ];
        let selected = terms(&sources, &HashMap::new(), &content, &CancelToken::never()).unwrap();
        assert_eq!(selected.terms.len(), SELECTED_TERMS);
        let kept = canonicals(&selected);
        assert!(kept.contains(&"Kokoro"));
        assert!(!kept.contains(&"Parakeet-RS"));
        assert!(!kept.contains(&"parakeet-rs"));
        assert!(!kept.contains(&"SileroVad"));
        assert!(!kept.contains(&"SileroVAD"));
        assert!(!kept.contains(&"app"));
        assert!(selected.boost_phrases.contains(&"kokoro".to_owned()));
        assert!(!selected.boost_phrases.contains(&"silero vad".to_owned()));
        assert!(
            !selected
                .boost_phrases
                .contains(&"parakeet dash rs".to_owned())
        );
    }

    #[test]
    fn rejected_compounds_and_collisions_do_not_spend_the_content_budget() {
        let cancel = CancelToken::never();
        let mut scan = content::ContentScan::default();
        let mut common = String::from("SileroVad::new() ");
        for i in 0..MAX_CONTENT_TERMS {
            use std::fmt::Write;
            write!(common, "SpeakingRate{i} ").unwrap();
        }
        for path in ["a.rs", "b.rs", "c.rs", "d.rs"] {
            scan.ingest(std::path::Path::new(path), &common, &cancel);
        }
        for path in ["e.rs", "f.rs"] {
            scan.ingest(
                std::path::Path::new(path),
                "SileroVAD KokoroEngine",
                &cancel,
            );
        }
        let ranked = scan.finish("fixture", &cancel).unwrap();
        let selected = terms(&[], &HashMap::new(), &ranked.terms, &cancel).unwrap();
        assert_eq!(canonicals(&selected), ["KokoroEngine"]);
        assert_eq!(selected.boost_phrases, ["kokoro engine"]);
    }

    #[test]
    fn a_conflict_below_the_content_cutoff_rejects_both_spellings_and_backfills() {
        let mut ranked = generated(MAX_CONTENT_TERMS + 2);
        ranked.push(ranked[0].to_ascii_uppercase());
        let selected = terms(&[], &HashMap::new(), &ranked, &CancelToken::never()).unwrap();
        assert_eq!(canonicals(&selected), ranked[1..=MAX_CONTENT_TERMS]);
        assert_eq!(selected.boost_phrases.len(), MAX_CONTENT_TERMS);
        assert_eq!(selected.found, MAX_CONTENT_TERMS);
    }

    #[test]
    fn boosts_speak_every_separator_as_the_matcher_expects() {
        let names = ["foo__bar.py", "foo_bar.py", "foo-_bar.py", "foo..bar.py"];
        let selected = select(&[source("one", &names)]);
        assert_eq!(
            selected.boost_phrases,
            [
                "foo dash underscore bar dot py",
                "foo dot dot bar dot py",
                "foo underscore underscore bar dot py",
                "foo underscore bar dot py",
            ]
        );
    }

    #[test]
    fn boost_phrases_prioritize_content_then_root_then_safe_dotfolders_then_shallow() {
        let sources = vec![
            source("crates/a/b/deep.rs", &["deep.rs"]),
            source("crates/a/license_check.rs", &["license_check.rs"]),
            source(".github/workflows/release.yml", &["release.yml"]),
            source("Cargo.toml", &["Cargo.toml"]),
            source("LICENSE-APACHE", &["LICENSE-APACHE"]),
            source("icon-dark.svg", &["icon-dark.svg"]),
        ];
        let content: Vec<String> = vec![
            "Kokoro".into(),
            "parakeet-rs".into(),
            "Config".into(),
            "SpeakingRate".into(),
            "app".into(),
        ];
        let selected = terms(&sources, &HashMap::new(), &content, &CancelToken::never()).unwrap();
        assert_eq!(
            selected.boost_phrases,
            vec![
                "kokoro",
                "parakeet dash rs",
                "cargo dot toml",
                "release dot yml",
                "license underscore check dot rs",
                "deep dot rs",
            ]
        );
    }
}
