use std::collections::{HashMap, HashSet};
use std::path::{Component, Path};

use aria_kit::cancel::CancelToken;
use aria_kit::transcription::layer::vocabulary::is_english_or_plural;

pub(crate) const MAX_FILE_BYTES: usize = 128 * 1024;
pub(crate) const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_CANDIDATES: usize = 65_536;
const MAX_PATHS: usize = 32_768;

const SAFE_CONFIG_DOTFOLDERS: &[&str] = &[
    ".cargo",
    ".circleci",
    ".devcontainer",
    ".github",
    ".gitlab",
    ".vscode",
];

const SKIP_DIRS: &[&str] = &[
    "build",
    "dist",
    "generated",
    "licenses",
    "node_modules",
    "target",
    "third_party",
    "vendor",
];

const DOC_EXTENSIONS: &[&str] = &["adoc", "asc", "md", "mdx", "rst", "txt"];

const SAMPLE_DIRS: &[&str] = &["example", "examples", "sample", "samples"];

// Lowercase and sorted for binary search.
const GENERIC_SOFTWARE_WORDS: &[&str] = &[
    "aarch64", "amd64", "api", "app", "arg", "args", "arm64", "ascii", "auth", "base64",
    "baseline", "buf", "build", "byte", "bytes", "cache", "callback", "cargo", "cfg", "check",
    "cli", "client", "cmd", "code", "config", "const", "context", "count", "cpu", "ctx", "data",
    "debug", "decode", "decoded", "decoder", "default", "dep", "deps", "desktop", "dev", "dict",
    "dir", "doc", "docs", "download", "encode", "encoder", "env", "err", "error", "errors",
    "example", "examples", "feature", "file", "files", "flag", "flags", "fmt", "folder", "func",
    "gpu", "handler", "hash", "header", "host", "html", "http", "https", "id", "impl", "index",
    "info", "init", "input", "item", "json", "key", "keys", "len", "lib", "line", "linux", "list",
    "load", "local", "lock", "log", "logs", "macos", "main", "map", "max", "meta", "min", "mod",
    "mode", "model", "msg", "name", "names", "new", "node", "num", "opt", "opts", "out", "output",
    "package", "param", "params", "parse", "parser", "path", "paths", "pkg", "port", "prefix",
    "proto", "ptr", "query", "read", "reader", "readme", "ref", "refs", "repo", "req", "request",
    "res", "response", "result", "root", "run", "runner", "runtime", "schema", "script", "sdk",
    "server", "service", "session", "set", "setting", "settings", "size", "slice", "source",
    "spec", "src", "state", "status", "std", "store", "str", "stream", "string", "struct",
    "suffix", "sync", "tag", "target", "task", "temp", "test", "tests", "text", "time", "timeout",
    "tmp", "token", "tokens", "toml", "tool", "type", "types", "uid", "uri", "url", "urls", "user",
    "utf", "utf8", "util", "utils", "val", "value", "values", "var", "vars", "ver", "version",
    "warn", "wav", "web", "window", "word", "words", "write", "writer", "xml", "yaml", "yml",
];

pub(crate) fn is_generic_word(lower: &str) -> bool {
    GENERIC_SOFTWARE_WORDS.binary_search(&lower).is_ok()
}

pub(crate) fn is_safe_config_dotfolder(name: &str) -> bool {
    SAFE_CONFIG_DOTFOLDERS.contains(&name)
}

fn is_skipped_dir(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SKIP_DIRS.contains(&lower.as_str())
}

fn is_in_skipped_dir(relative_path: &Path) -> bool {
    relative_path
        .parent()
        .into_iter()
        .flat_map(Path::components)
        .any(|component| {
            matches!(component, Component::Normal(part) if part.to_str().is_some_and(is_skipped_dir))
        })
}

fn is_secret_or_key_name(lower: &str) -> bool {
    lower.starts_with(".env")
        || lower.starts_with("id_rsa")
        || lower.starts_with("id_ed25519")
        || lower.starts_with("id_ecdsa")
        || lower.starts_with("id_dsa")
        || lower.contains("secret")
        || lower.contains("credential")
        || matches_suffix(lower, &[".pem", ".key", ".p12", ".p8", ".pfx", ".ppk"])
}

fn is_legal_or_meta_name(lower: &str) -> bool {
    let (stem, ext) = lower
        .split_once('.')
        .map_or((lower, None), |(s, e)| (s, Some(e)));
    let doc_or_plain = ext.is_none_or(|e| DOC_EXTENSIONS.contains(&e));
    matches!(
        stem,
        "license" | "notice" | "notices" | "changelog" | "authors"
    ) || stem.starts_with("third-party-notices")
        || (doc_or_plain
            && (stem.starts_with("license-")
                || stem.starts_with("license_")
                || stem.starts_with("notice-")
                || stem.starts_with("notice_")
                || stem.starts_with("changelog-")
                || stem.starts_with("changelog_")
                || stem.starts_with("authors-")
                || stem.starts_with("authors_")))
}

fn is_image_asset_name(lower: &str) -> bool {
    matches_suffix(
        lower,
        &[
            ".svg", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".ico", ".icns",
        ],
    )
}

fn matches_suffix(lower: &str, suffixes: &[&str]) -> bool {
    suffixes.iter().any(|ext| lower.ends_with(ext))
}

pub(crate) fn is_readable_file(relative_path: &Path, name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if is_secret_or_key_name(&lower) || is_legal_or_meta_name(&lower) {
        return false;
    }
    if matches_suffix(&lower, &[".lock", ".sum", ".svg", ".map"]) {
        return false;
    }
    if let Some(idx) = lower.find(".min.")
        && idx > 0
        && idx + 5 < lower.len()
    {
        return false;
    }
    if lower
        .strip_prefix("package-lock")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    {
        return false;
    }
    !is_in_skipped_dir(relative_path)
}

pub(crate) fn is_boostable_path_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !is_secret_or_key_name(&lower) && !is_legal_or_meta_name(&lower) && !is_image_asset_name(&lower)
}

#[derive(Default)]
struct Evidence {
    last_file: u32,
    doc_files: u32,
    code_files: u32,
    backtick_files: u32,
    mid_sentence_files: u32,
    call_site_files: u32,
    declared: bool,
    in_example: bool,
}

pub(crate) struct ScanOutcome {
    pub(crate) terms: Vec<String>,
    pub(crate) truncated: bool,
}

#[derive(Default)]
pub(crate) struct ContentScan {
    terms: HashMap<String, Evidence>,
    entry_names: HashSet<String>,
    stems: HashSet<String>,
    file_number: u32,
    truncated: bool,
}

impl ContentScan {
    pub(crate) fn record_path(&mut self, relative_path: &Path) {
        if is_in_skipped_dir(relative_path) {
            return;
        }
        for component in relative_path.components() {
            if let Component::Normal(part) = component
                && let Some(s) = part.to_str()
                && super::select::eligible(s)
            {
                insert_bounded(
                    &mut self.entry_names,
                    s.to_ascii_lowercase(),
                    &mut self.truncated,
                );
            }
        }
        if let Some(stem) = relative_path.file_stem().and_then(|s| s.to_str()) {
            insert_bounded(
                &mut self.stems,
                stem.to_ascii_lowercase(),
                &mut self.truncated,
            );
        }
    }

    pub(crate) fn ingest(
        &mut self,
        relative_path: &Path,
        text: &str,
        cancel: &CancelToken,
    ) -> bool {
        let ext = relative_path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        let is_doc = ext.as_deref().is_some_and(|e| DOC_EXTENSIONS.contains(&e));
        let in_sample_dir = relative_path
            .parent()
            .into_iter()
            .flat_map(Path::components)
            .filter_map(|c| match c {
                Component::Normal(p) => p.to_str(),
                _ => None,
            })
            .any(|p| SAMPLE_DIRS.contains(&p.to_ascii_lowercase().as_str()));

        self.file_number += 1;
        let mut seen_backtick: HashSet<String> = HashSet::new();
        let mut seen_mid: HashSet<String> = HashSet::new();
        let mut seen_call: HashSet<String> = HashSet::new();
        let mut seen_declared: HashSet<String> = HashSet::new();
        let mut seen_example: HashSet<String> = HashSet::new();

        let mut in_fence = false;
        let mut shell_fence = false;
        let mut block_comment: Option<&'static str> = None;

        for raw_line in text.lines() {
            if cancel.is_cancelled() {
                return false;
            }
            let trimmed = raw_line.trim_start();
            if is_doc && (trimmed.starts_with("```") || trimmed.starts_with("~~~")) {
                if !in_fence {
                    in_fence = true;
                    let lang = trimmed
                        .trim_start_matches('`')
                        .trim_start_matches('~')
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    shell_fence = matches!(
                        lang.as_str(),
                        "sh" | "bash" | "zsh" | "shell" | "console" | "fish" | "terminal"
                    );
                } else {
                    in_fence = false;
                    shell_fence = false;
                    block_comment = None;
                }
                continue;
            }

            let cleaned = strip_urls_and_emails(raw_line);
            let line = cleaned.as_str();

            if is_doc && !in_fence {
                extract_backticks(line, &mut seen_backtick);
                extract_mid_capitals(line, &mut seen_mid);
            } else {
                extract_code_uses(line, &mut seen_call);
                extract_declarations(line, &mut seen_declared);
            }

            for token in scan_tokens(line) {
                if !is_candidate_shape(token) {
                    continue;
                }
                let entry = if let Some(existing) = self.terms.get_mut(token) {
                    existing
                } else if self.terms.len() < MAX_CANDIDATES {
                    self.terms.entry(token.to_owned()).or_default()
                } else {
                    self.truncated = true;
                    continue;
                };
                if entry.last_file != self.file_number {
                    entry.last_file = self.file_number;
                    if is_doc {
                        entry.doc_files += 1;
                    } else {
                        entry.code_files += 1;
                    }
                }
            }

            if (is_doc && in_fence) || (!is_doc && in_sample_dir) {
                let bare = strip_comments_and_strings(line, &mut block_comment);
                if is_code_like(&bare, shell_fence) {
                    for token in scan_tokens(&bare) {
                        if is_candidate_shape(token) {
                            seen_example.insert(token.to_owned());
                        }
                    }
                }
            }
        }

        for token in seen_backtick {
            if let Some(entry) = self.terms.get_mut(&token) {
                entry.backtick_files += 1;
            }
        }
        for token in seen_mid {
            if let Some(entry) = self.terms.get_mut(&token) {
                entry.mid_sentence_files += 1;
            }
        }
        for token in seen_call {
            if let Some(entry) = self.terms.get_mut(&token) {
                entry.call_site_files += 1;
            }
        }
        for token in seen_declared {
            if let Some(entry) = self.terms.get_mut(&token) {
                entry.declared = true;
            }
        }
        for token in seen_example {
            if let Some(entry) = self.terms.get_mut(&token) {
                entry.in_example = true;
            }
        }
        true
    }

    pub(crate) fn finish(self, repo_name: &str, cancel: &CancelToken) -> Option<ScanOutcome> {
        let truncated = self.truncated;
        let repo_lower = repo_name.to_ascii_lowercase();

        let mut project_bucket: Vec<(i32, i32, String)> = Vec::new();
        let mut ident_bucket: Vec<(i32, i32, String)> = Vec::new();

        for (term, ev) in self.terms {
            if cancel.is_cancelled() {
                return None;
            }
            let files = ev.doc_files + ev.code_files;
            let lower = term.to_ascii_lowercase();
            // Skip basenames so capitalized doc mentions cannot collide with and evict real paths.
            if files < 2 || self.entry_names.contains(&lower) {
                continue;
            }
            let path_support = self.stems.contains(&lower);
            if !keep_word(&term, &ev, path_support) {
                continue;
            }

            let is_ident = term.contains('_')
                || has_camel_transition(&term)
                || (ev.call_site_files >= 2 && ev.doc_files == 0);

            let file_log = files.ilog2().min(4) as i32;
            let mut cat_score = file_log
                + 4 * i32::from(ev.doc_files > 0 && ev.code_files > 0)
                + 2 * i32::from(has_structure(&term))
                + 2 * i32::from(path_support)
                + 2 * i32::from(ev.backtick_files > 0);
            if is_ident && ev.call_site_files > 0 {
                cat_score += 2;
            }

            let mut score = 3 * cat_score + 9 * i32::from(ev.declared && ev.in_example);

            let is_generic = is_generic_word(&lower);
            let plain = term.bytes().all(|b| b.is_ascii_alphabetic())
                && (term.bytes().all(|b| b.is_ascii_lowercase()) || is_title_case(&term));
            let known_english = plain && is_english_or_plural(&term);
            let is_repo = is_title_case(&term) && lower == repo_lower;
            let documented_technical = !term.bytes().all(|b| b.is_ascii_lowercase())
                && ev.doc_files >= 2
                && (ev.mid_sentence_files >= 2 || ev.backtick_files >= 1);
            let protected = is_repo || documented_technical;

            if is_generic && term.bytes().all(|b| b.is_ascii_lowercase()) {
                score -= 12;
            }
            if known_english && !protected {
                score -= 9;
            }

            let item = (-score, -(files as i32), term);
            if is_ident {
                ident_bucket.push(item);
            } else {
                project_bucket.push(item);
            }
        }

        project_bucket.sort_unstable();
        ident_bucket.sort_unstable();

        let mut terms = Vec::with_capacity(project_bucket.len() + ident_bucket.len());
        let mut p_iter = project_bucket.into_iter().map(|(_, _, t)| t);
        let mut i_iter = ident_bucket.into_iter().map(|(_, _, t)| t);
        for _ in 0..p_iter.len().max(i_iter.len()) {
            if cancel.is_cancelled() {
                return None;
            }
            terms.extend(p_iter.next());
            terms.extend(i_iter.next());
        }
        Some(ScanOutcome { terms, truncated })
    }
}

fn insert_bounded(set: &mut HashSet<String>, value: String, truncated: &mut bool) {
    if set.contains(&value) {
        return;
    }
    if set.len() < MAX_PATHS {
        set.insert(value);
    } else {
        *truncated = true;
    }
}

fn is_title_case(s: &str) -> bool {
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_uppercase() && bytes.all(|b| b.is_ascii_lowercase())
}

fn has_camel_transition(s: &str) -> bool {
    s.as_bytes()
        .windows(2)
        .any(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase())
}

fn has_structure(s: &str) -> bool {
    s.contains(['-', '_'])
        || has_camel_transition(s)
        || s.as_bytes()
            .windows(2)
            .any(|w| w[0].is_ascii_uppercase() && w[1].is_ascii_uppercase())
        || s.bytes().any(|b| b.is_ascii_digit())
}

fn is_candidate_shape(token: &str) -> bool {
    if !(3..=48).contains(&token.len()) {
        return false;
    }
    if token.len() >= 7 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let sep_count = token.bytes().filter(|&b| b == b'-' || b == b'_').count();
    if sep_count > 6 {
        return false;
    }
    let mut max_digits = 0usize;
    let mut run = 0usize;
    for b in token.bytes() {
        if b.is_ascii_digit() {
            run += 1;
            max_digits = max_digits.max(run);
        } else {
            run = 0;
        }
    }
    max_digits <= 4
}

fn keep_word(term: &str, ev: &Evidence, path_support: bool) -> bool {
    if has_structure(term) {
        return true;
    }
    let known = is_english_or_plural(term);
    if term.bytes().all(|b| b.is_ascii_lowercase()) {
        return ev.backtick_files >= 2
            || (ev.backtick_files >= 1 && (path_support || (!known && ev.code_files >= 1)));
    }
    if !known {
        return (ev.doc_files >= 1
            && (path_support
                || ev.code_files >= 1
                || ev.mid_sentence_files >= 2
                || ev.backtick_files >= 1))
            || (ev.code_files >= 2 && ev.declared);
    }
    ev.doc_files >= 2
        && (ev.call_site_files >= 2
            || ev.backtick_files >= 2
            || (ev.mid_sentence_files >= 2 && (path_support || ev.code_files >= 1)))
}

fn strip_urls_and_emails(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while !rest.is_empty() {
        let next_url = [rest.find("https://"), rest.find("http://")]
            .into_iter()
            .flatten()
            .min();
        let Some(pos) = next_url else {
            push_without_emails(rest, &mut out);
            break;
        };
        push_without_emails(&rest[..pos], &mut out);
        out.push(' ');
        let after_scheme = &rest[pos..];
        let end = after_scheme
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '>' | '"' | '\'' | '`'))
            .unwrap_or(after_scheme.len());
        rest = &after_scheme[end..];
    }
    out
}

fn push_without_emails(segment: &str, out: &mut String) {
    for piece in segment.split_inclusive(char::is_whitespace) {
        let trimmed = piece.trim();
        if trimmed.contains('@') && trimmed.contains('.') {
            out.push(' ');
        } else {
            out.push_str(piece);
        }
    }
}

fn scan_tokens(line: &str) -> Vec<&str> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() {
            let start = i;
            if start > 0
                && (bytes[start - 1].is_ascii_alphanumeric()
                    || bytes[start - 1] == b'_'
                    || bytes[start - 1] == b'-')
            {
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-')
                {
                    i += 1;
                }
                continue;
            }
            while i < bytes.len() {
                if bytes[i].is_ascii_alphanumeric() {
                    i += 1;
                } else if (bytes[i] == b'-' || bytes[i] == b'_')
                    && i + 1 < bytes.len()
                    && bytes[i + 1].is_ascii_alphanumeric()
                {
                    i += 2;
                } else {
                    break;
                }
            }
            let end = i;
            if end < bytes.len() && (bytes[end] == b'-' || bytes[end] == b'_') {
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-')
                {
                    i += 1;
                }
                continue;
            }
            out.push(&line[start..end]);
        } else {
            i += 1;
        }
    }
    out
}

fn extract_backticks(line: &str, out: &mut HashSet<String>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let start = i + 1;
            if let Some(rel_end) = bytes[start..].iter().position(|&b| b == b'`') {
                let inner = &line[start..start + rel_end];
                if !inner.is_empty()
                    && inner.as_bytes()[0].is_ascii_alphabetic()
                    && inner
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                    && is_candidate_shape(inner)
                {
                    out.insert(inner.to_owned());
                }
                i = start + rel_end + 1;
                continue;
            }
        }
        i += 1;
    }
}

fn extract_mid_capitals(line: &str, out: &mut HashSet<String>) {
    let words: Vec<&str> = line.split_whitespace().collect();
    for pair in words.windows(2) {
        if pair[0].bytes().all(|b| b.is_ascii_lowercase()) {
            let clean = pair[1].trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
            if clean.len() >= 3 && is_title_case(clean) {
                out.insert(clean.to_owned());
            }
        }
    }
}

fn extract_code_uses(line: &str, out: &mut HashSet<String>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_uppercase()
            && (i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'_'
                    || bytes[i - 1] == b'-'))
        {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let end = i;
            if end - start >= 3 {
                let followed_by_call = bytes.get(end) == Some(&b'(')
                    || bytes.get(end) == Some(&b'[')
                    || bytes.get(end..end + 2) == Some(b"::")
                    || (bytes.get(end) == Some(&b'.')
                        && bytes.get(end + 1).is_some_and(u8::is_ascii_alphabetic));
                if followed_by_call {
                    out.insert(line[start..end].to_owned());
                }
            }
        } else {
            i += 1;
        }
    }
}

fn extract_declarations(line: &str, out: &mut HashSet<String>) {
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with("/*") {
        return;
    }
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    for (idx, &w) in words.iter().enumerate() {
        let keyword = matches!(
            w,
            "fn" | "function"
                | "struct"
                | "enum"
                | "trait"
                | "type"
                | "const"
                | "static"
                | "mod"
                | "class"
                | "def"
                | "func"
                | "interface"
                | "protocol"
                | "actor"
        );
        if keyword && let Some(&next) = words.get(idx + 1) {
            let ident = next
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                .next()
                .unwrap_or("");
            if is_candidate_shape(ident) {
                out.insert(ident.to_owned());
            }
        }
    }
}

fn strip_comments_and_strings(line: &str, block_comment: &mut Option<&'static str>) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    let mut quote: Option<u8> = None;

    while i < bytes.len() {
        let tail = &bytes[i..];
        if let Some(end_marker) = *block_comment {
            if tail.starts_with(end_marker.as_bytes()) {
                i += end_marker.len();
                *block_comment = None;
            } else {
                i += line[i..].chars().next().map_or(1, char::len_utf8);
            }
            out.push(' ');
            continue;
        }
        if let Some(q) = quote {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 1;
                i += line[i..].chars().next().map_or(1, char::len_utf8);
                out.push(' ');
                continue;
            }
            if bytes[i] == q {
                quote = None;
                i += 1;
            } else {
                i += line[i..].chars().next().map_or(1, char::len_utf8);
            }
            out.push(' ');
            continue;
        }
        if tail.starts_with(b"//") || tail.starts_with(b"-- ") {
            break;
        }
        if bytes[i] == b'#'
            && (i == 0 || bytes[i - 1].is_ascii_whitespace())
            && !tail.starts_with(b"#[")
            && !tail.starts_with(b"#![")
        {
            break;
        }
        if tail.starts_with(b"/*") {
            *block_comment = Some("*/");
            i += 2;
            out.push(' ');
            continue;
        }
        if tail.starts_with(b"<!--") {
            *block_comment = Some("-->");
            i += 4;
            out.push(' ');
            continue;
        }
        if bytes[i] == b'"' || bytes[i] == b'`' {
            quote = Some(bytes[i]);
            i += 1;
            out.push(' ');
            continue;
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_code_like(bare: &str, shell_fence: bool) -> bool {
    let trimmed = bare.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return false;
    }
    if shell_fence
        || trimmed.starts_with("$ ")
        || trimmed.starts_with("% ")
        || trimmed.starts_with(">>> ")
    {
        return true;
    }
    let first = trimmed.split_whitespace().next().unwrap_or("");
    if matches!(
        first,
        "import"
            | "from"
            | "export"
            | "use"
            | "include"
            | "require"
            | "package"
            | "return"
            | "throw"
            | "raise"
            | "yield"
            | "await"
            | "let"
            | "const"
            | "var"
            | "fn"
            | "func"
            | "def"
            | "class"
            | "struct"
            | "enum"
            | "interface"
            | "pub"
            | "public"
            | "private"
            | "async"
            | "type"
            | "for"
            | "if"
            | "while"
            | "match"
            | "try"
            | "catch"
    ) {
        return true;
    }
    trimmed.contains("::")
        || trimmed.contains("->")
        || trimmed.contains("=(")
        || trimmed.contains(" = ")
        || (trimmed.contains('(') && trimmed.contains(')'))
        || trimmed.contains(" --")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_software_words_are_sorted_for_binary_search() {
        assert!(GENERIC_SOFTWARE_WORDS.is_sorted());
        assert!(GENERIC_SOFTWARE_WORDS.iter().all(|word| {
            word.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        }));
    }

    #[test]
    fn secret_lock_and_vendor_files_are_excluded_from_content_reading() {
        for (path, expected) in [
            (".env.local", false),
            ("certs/server.pem", false),
            ("ssh/id_ed25519", false),
            ("config/api_secret.toml", false),
            ("Cargo.lock", false),
            ("package-lock.json", false),
            ("LICENSE", false),
            ("LICENSE-MIT", false),
            ("CHANGELOG.md", false),
            ("dist/bundle.min.mjs", false),
            ("vendor/foo/lib.rs", false),
            ("src/lib.rs", true),
            (".github/workflows/release.yml", true),
        ] {
            let p = Path::new(path);
            let name = p.file_name().unwrap().to_str().unwrap();
            assert_eq!(is_readable_file(p, name), expected, "{path}");
        }
    }

    #[test]
    fn single_file_tokens_and_hex_hashes_are_dropped() {
        let cancel = CancelToken::never();
        let mut scan = ContentScan::default();
        scan.ingest(
            Path::new("src/a.rs"),
            "pub struct KokoroEngine; let secret_once = 1; let sha = deadbeef1234;\nuse(secret_once);",
            &cancel,
        );
        scan.ingest(
            Path::new("docs/readme.md"),
            "Use `KokoroEngine` and `parakeet-rs` in your pipeline.",
            &cancel,
        );
        scan.ingest(
            Path::new("src/b.rs"),
            "use parakeet-rs; // deadbeef1234",
            &cancel,
        );
        let outcome = scan.finish("aria", &cancel).unwrap();
        assert!(!outcome.truncated);
        assert!(
            outcome.terms.contains(&"KokoroEngine".to_owned()),
            "{:?}",
            outcome.terms
        );
        assert!(
            outcome.terms.contains(&"parakeet-rs".to_owned()),
            "{:?}",
            outcome.terms
        );
        assert!(!outcome.terms.contains(&"secret_once".to_owned()));
        assert!(!outcome.terms.contains(&"deadbeef1234".to_owned()));
    }

    #[test]
    fn only_paths_eligible_for_spelling_take_precedence_over_content_mentions() {
        let cancel = CancelToken::never();
        let mut scan = ContentScan::default();
        scan.record_path(Path::new("crates/parakeet-rs/src/kokoro.rs"));
        scan.record_path(Path::new("Kokoro"));
        scan.ingest(
            Path::new("docs/a.md"),
            "Use `Parakeet-RS` and `Kokoro` for speech.",
            &cancel,
        );
        scan.ingest(
            Path::new("docs/b.md"),
            "See `Parakeet-RS` and `Kokoro` examples.",
            &cancel,
        );
        let outcome = scan.finish("aria", &cancel).unwrap();
        assert!(!outcome.terms.contains(&"Parakeet-RS".to_owned()));
        assert!(outcome.terms.contains(&"Kokoro".to_owned()));
    }

    #[test]
    fn multibyte_utf8_in_fences_and_examples_never_panics_and_markdown_urls_are_stripped() {
        let cancel = CancelToken::never();
        let mut scan = ContentScan::default();
        scan.ingest(
            Path::new("docs/guide.md"),
            "See [docs](https://example.com/SecretUrlToken) and <https://foo.bar/OtherUrlToken>.\n\
             ```rust\n\
             /* arrow → em-dash — café */\n\
             let arrow = \"→\";\n\
             let café = SileroVad::new(); // comment →\n\
             ```\n",
            &cancel,
        );
        scan.ingest(
            Path::new("examples/demo.rs"),
            "/* 日本語 — → */\nfn demo() { let _ = SileroVad::new(); }\n",
            &cancel,
        );
        let outcome = scan.finish("aria", &cancel).unwrap();
        assert!(
            outcome.terms.contains(&"SileroVad".to_owned()),
            "{:?}",
            outcome.terms
        );
        assert!(!outcome.terms.iter().any(|t| t.contains("UrlToken")));
    }

    #[test]
    fn last_candidate_slot_goes_to_the_first_new_token_in_file_order() {
        let cancel = CancelToken::never();
        let mut scan = ContentScan::default();
        let mut text = String::new();
        for i in 0..MAX_CANDIDATES - 1 {
            let a = (b'a' + ((i / (26 * 26 * 26)) % 26) as u8) as char;
            let b = (b'a' + ((i / (26 * 26)) % 26) as u8) as char;
            let c = (b'a' + ((i / 26) % 26) as u8) as char;
            let d = (b'a' + (i % 26) as u8) as char;
            use std::fmt::Write;
            let _ = writeln!(text, "sym_{a}{b}{c}{d}");
        }
        scan.ingest(Path::new("src/a.rs"), &text, &cancel);
        let contenders = "zeta-term alpha-term beta-term gamma-term delta-term";
        scan.ingest(Path::new("src/b.rs"), contenders, &cancel);
        scan.ingest(Path::new("src/c.rs"), contenders, &cancel);
        assert_eq!(scan.terms.len(), MAX_CANDIDATES);
        let outcome = scan.finish("fixture", &cancel).unwrap();
        assert!(outcome.truncated);
        assert_eq!(outcome.terms, ["zeta-term"]);
    }
}
