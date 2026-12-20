use std::cell::LazyCell;
use std::ops::Range;

use aria_kit::transcription::TimedWord;
use aria_kit::transcription::layer::vocabulary::{spoken_token_spans, spoken_tokens};

const LETTER_THRESHOLD: f64 = 0.60;
const PHONETIC_THRESHOLD: f64 = 0.65;
const MIN_LEADING_PREFIX_CHARS: usize = 3;
const MIN_CONTINUATION_PREFIX_CHARS: usize = 2;
const MAX_DIFF_CELLS: usize = 256 * 256;

pub(super) struct Pass<'a> {
    pub(super) text: &'a str,
    pub(super) words: &'a [TimedWord],
}

pub(super) struct Outcome {
    pub(super) text: String,
    pub(super) words: Vec<TimedWord>,
    pub(super) provisional_from: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Phrase(Vec<String>);

impl Phrase {
    pub(super) fn new(phrase: &str) -> Option<Self> {
        let tokens = spoken_tokens(phrase);
        (!tokens.is_empty()).then_some(Self(tokens))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SurfaceToken {
    text: String,
    word_idx: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Equal {
        i1: usize,
        j1: usize,
        len: usize,
    },
    Diff {
        i1: usize,
        i2: usize,
        j1: usize,
        j2: usize,
    },
}

#[derive(Clone)]
struct SpanPair {
    plain: Range<usize>,
    boosted: Range<usize>,
}

#[derive(Default, Clone, Copy)]
struct SpliceCursor {
    plain_word: usize,
    plain_tok: usize,
    boosted_word: usize,
    boosted_tok: usize,
}

#[derive(Clone, Copy)]
enum MatchMode {
    Exact,
    TrailingPrefix { min_chars: usize },
}

pub(super) fn apply(plain: Pass<'_>, boosted: Pass<'_>, phrases: &[Phrase]) -> Outcome {
    let unchanged = || Outcome {
        text: plain.text.to_owned(),
        words: plain.words.to_vec(),
        provisional_from: None,
    };
    if phrases.is_empty() || plain.text == boosted.text {
        return unchanged();
    }

    let plain_surface: Vec<&str> = plain.text.split_whitespace().collect();
    let boosted_surface: Vec<&str> = boosted.text.split_whitespace().collect();
    if plain_surface.len() != plain.words.len() || boosted_surface.len() != boosted.words.len() {
        return unchanged();
    }

    let p_toks = tokenize_surface(&plain_surface);
    let b_toks = tokenize_surface(&boosted_surface);
    if p_toks.is_empty() || b_toks.is_empty() {
        return unchanged();
    }

    let p_strs: Vec<&str> = p_toks.iter().map(|t| t.text.as_str()).collect();
    let b_strs: Vec<&str> = b_toks.iter().map(|t| t.text.as_str()).collect();
    let ops = diff_opcodes(&p_strs, &b_strs);
    let alignment = Alignment {
        ops: &ops,
        plain_len: p_toks.len(),
        boosted_len: b_toks.len(),
    };

    let mut matches: Vec<(usize, usize)> = Vec::new();
    for phrase in phrases {
        for start in 0..b_toks.len() {
            if let Some(end) = match_phrase_at(&b_toks, start, &phrase.0) {
                matches.push((start, end - start));
            }
        }
    }
    matches.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
    matches.dedup();

    let mut out_surface: Vec<&str> = Vec::with_capacity(plain_surface.len());
    let mut out_words: Vec<TimedWord> = Vec::with_capacity(plain.words.len());
    let mut cursor = SpliceCursor::default();
    let mut spliced = false;

    for (j_start, len) in matches {
        let j_end = j_start + len;
        if j_start < cursor.boosted_tok {
            continue;
        }
        let (Some(i_start), Some(i_end)) = (
            alignment.boosted_to_plain(j_start, DiffEdge::StartOnly),
            alignment.boosted_to_plain(j_end, DiffEdge::StartOnly),
        ) else {
            continue;
        };
        if i_start < cursor.plain_tok || i_start >= i_end {
            continue;
        }
        if p_strs[i_start..i_end] == b_strs[j_start..j_end] {
            continue;
        }

        let Some(closed) = close_word_spans(
            &alignment,
            &p_toks,
            &b_toks,
            SpanPair {
                plain: i_start..i_end,
                boosted: j_start..j_end,
            },
        ) else {
            continue;
        };
        if closed.plain.start < cursor.plain_tok
            || closed.boosted.start < cursor.boosted_tok
            || closed.plain.is_empty()
            || closed.boosted.is_empty()
        {
            continue;
        }

        let pw_start = p_toks[closed.plain.start].word_idx;
        let pw_end = p_toks[closed.plain.end - 1].word_idx + 1;
        let bw_start = b_toks[closed.boosted.start].word_idx;
        let bw_end = b_toks[closed.boosted.end - 1].word_idx + 1;
        if pw_start < cursor.plain_word || bw_start < cursor.boosted_word {
            continue;
        }

        if p_strs[closed.plain.start..i_start] != b_strs[closed.boosted.start..j_start]
            || p_strs[i_end..closed.plain.end] != b_strs[j_end..closed.boosted.end]
            || !alignment.covers_displaced_words(
                i_start..i_end,
                &p_toks,
                &b_toks,
                plain.words,
                boosted.words,
            )
            || !passes_similarity(&p_toks[i_start..i_end], &b_toks[j_start..j_end])
        {
            continue;
        }

        let mut replacement = &boosted_surface[bw_start..bw_end];
        let mut timings = &boosted.words[bw_start..bw_end];
        let spoken;
        // A matching prefix may already be final. Keep its word boundaries
        // so the next decode can still deliver the corrected suffix.
        if pw_end - pw_start > replacement.len()
            && p_strs[closed.plain.start] == b_strs[closed.boosted.start]
            && closed.boosted.len() > replacement.len()
        {
            let Some(parts) =
                split_joined_name(replacement, &p_toks[closed.plain.clone()], pw_start..pw_end)
            else {
                continue;
            };
            spoken = parts;
            replacement = &spoken;
            timings = &plain.words[pw_start..pw_end];
        }

        out_surface.extend_from_slice(&plain_surface[cursor.plain_word..pw_start]);
        out_words.extend_from_slice(&plain.words[cursor.plain_word..pw_start]);
        out_surface.extend_from_slice(replacement);
        out_words.extend_from_slice(timings);
        spliced = true;
        cursor = SpliceCursor {
            plain_word: pw_end,
            plain_tok: closed.plain.end,
            boosted_word: bw_end,
            boosted_tok: closed.boosted.end,
        };
    }

    let provisional_from = trailing_provisional_word(
        &alignment,
        &p_toks,
        &b_toks,
        phrases,
        cursor,
        out_surface.len(),
    );

    if !spliced {
        return Outcome {
            text: plain.text.to_owned(),
            words: plain.words.to_vec(),
            provisional_from,
        };
    }

    out_surface.extend_from_slice(&plain_surface[cursor.plain_word..]);
    out_words.extend_from_slice(&plain.words[cursor.plain_word..]);
    Outcome {
        text: out_surface.join(" "),
        words: out_words,
        provisional_from,
    }
}

fn split_joined_name<'a>(
    words: &[&'a str],
    plain: &[SurfaceToken],
    bounds: Range<usize>,
) -> Option<Vec<&'a str>> {
    let mut parts = Vec::with_capacity(bounds.len());
    let mut plain = plain.iter().peekable();
    for &word in words {
        let mut tokens = spoken_token_spans(word).peekable();
        let mut start = 0;
        while let Some((span, token)) = tokens.next() {
            let at = plain.next()?.word_idx;
            if plain.peek().is_some_and(|next| next.word_idx == at) {
                continue;
            }
            if at != bounds.start + parts.len() {
                return None;
            }
            let end = tokens.peek().map_or(word.len(), |(next, _)| next.start);
            let part = &word[start..end];
            if start == span.start && end == span.end && part != token {
                if part.chars().count() != 1 {
                    return None;
                }
                parts.push(token);
            } else {
                parts.push(part);
            }
            start = end;
        }
        if start != word.len() {
            return None;
        }
    }
    (plain.next().is_none() && parts.len() == bounds.len()).then_some(parts)
}

fn trailing_provisional_word(
    alignment: &Alignment<'_>,
    p_toks: &[SurfaceToken],
    b_toks: &[SurfaceToken],
    phrases: &[Phrase],
    cursor: SpliceCursor,
    out_prefix_words: usize,
) -> Option<usize> {
    for j_start in cursor.boosted_tok..b_toks.len() {
        if !matches_phrase_prefix(&b_toks[j_start..], phrases) {
            continue;
        }
        let Some(i_start) = alignment.boosted_to_plain(j_start, DiffEdge::Floor) else {
            continue;
        };
        if i_start < cursor.plain_tok || i_start >= p_toks.len() {
            continue;
        }
        let same_tail = p_toks[i_start..].len() == b_toks[j_start..].len()
            && p_toks[i_start..]
                .iter()
                .zip(&b_toks[j_start..])
                .all(|(p, b)| p.text == b.text);
        if same_tail {
            continue;
        }
        let pw = p_toks[i_start].word_idx;
        if pw < cursor.plain_word {
            continue;
        }
        return Some(out_prefix_words + (pw - cursor.plain_word));
    }
    None
}

fn match_phrase_at(b_toks: &[SurfaceToken], start: usize, phrase: &[String]) -> Option<usize> {
    let mut pos = start;
    for token in phrase {
        pos = consume_phrase_token(b_toks, pos, token, MatchMode::Exact)?;
    }
    Some(pos)
}

fn matches_phrase_prefix(suffix: &[SurfaceToken], phrases: &[Phrase]) -> bool {
    phrases.iter().any(|phrase| {
        let mut pos = 0;
        for (idx, token) in phrase.0.iter().enumerate() {
            let min_chars = if idx == 0 {
                MIN_LEADING_PREFIX_CHARS
            } else {
                MIN_CONTINUATION_PREFIX_CHARS
            };
            let Some(next) =
                consume_phrase_token(suffix, pos, token, MatchMode::TrailingPrefix { min_chars })
            else {
                return false;
            };
            pos = next;
            if pos == suffix.len() {
                return true;
            }
        }
        false
    })
}

fn consume_phrase_token(
    b_toks: &[SurfaceToken],
    pos: usize,
    target: &str,
    mode: MatchMode,
) -> Option<usize> {
    let first = b_toks.get(pos)?;
    if first.text == target {
        return Some(pos + 1);
    }
    let word_idx = first.word_idx;
    if !target.starts_with(first.text.as_str()) {
        return None;
    }
    let mut joined = first.text.clone();
    let mut end = pos + 1;
    while end < b_toks.len() && b_toks[end].word_idx == word_idx {
        joined.push_str(&b_toks[end].text);
        end += 1;
        if joined == target {
            return Some(end);
        }
        if !target.starts_with(&joined) {
            return None;
        }
    }
    if let MatchMode::TrailingPrefix { min_chars } = mode
        && end == b_toks.len()
        && joined.chars().count() >= min_chars
    {
        return Some(end);
    }
    None
}

fn close_word_spans(
    alignment: &Alignment<'_>,
    p_toks: &[SurfaceToken],
    b_toks: &[SurfaceToken],
    mut span: SpanPair,
) -> Option<SpanPair> {
    loop {
        let pw_start = p_toks[span.plain.start].word_idx;
        let pw_end = p_toks[span.plain.end - 1].word_idx + 1;
        let pt = word_token_bounds(p_toks, pw_start, pw_end);

        let bw_start = b_toks[span.boosted.start].word_idx;
        let bw_end = b_toks[span.boosted.end - 1].word_idx + 1;
        let bt = word_token_bounds(b_toks, bw_start, bw_end);

        let mapped_i1 = alignment.boosted_to_plain(bt.start, DiffEdge::StartOnly)?;
        let mapped_i2 = alignment.boosted_to_plain(bt.end, DiffEdge::StartOnly)?;
        let mapped_j1 = alignment.plain_to_boosted(pt.start)?;
        let mapped_j2 = alignment.plain_to_boosted(pt.end)?;

        let next = SpanPair {
            plain: pt.start.min(mapped_i1)..pt.end.max(mapped_i2),
            boosted: bt.start.min(mapped_j1)..bt.end.max(mapped_j2),
        };
        if next.plain == span.plain && next.boosted == span.boosted {
            return Some(span);
        }
        span = next;
    }
}

fn tokenize_surface(words: &[&str]) -> Vec<SurfaceToken> {
    let mut out = Vec::with_capacity(words.len());
    for (word_idx, &word) in words.iter().enumerate() {
        for tok in spoken_tokens(word) {
            out.push(SurfaceToken {
                text: tok,
                word_idx,
            });
        }
    }
    out
}

fn word_token_bounds(tokens: &[SurfaceToken], w_start: usize, w_end: usize) -> Range<usize> {
    let start = tokens.partition_point(|t| t.word_idx < w_start);
    let end = tokens.partition_point(|t| t.word_idx < w_end);
    start..end
}

fn passes_similarity(plain: &[SurfaceToken], boosted: &[SurfaceToken]) -> bool {
    let mut p_start = 0;
    let mut p_end = plain.len();
    let mut b_start = 0;
    let mut b_end = boosted.len();

    while p_start < p_end && b_start < b_end && plain[p_start].text == boosted[b_start].text {
        p_start += 1;
        b_start += 1;
    }
    while p_start < p_end && b_start < b_end && plain[p_end - 1].text == boosted[b_end - 1].text {
        p_end -= 1;
        b_end -= 1;
    }
    if p_end - p_start >= 2
        && b_end - b_start >= 2
        && shares_stem(&plain[p_start].text, &boosted[b_start].text)
    {
        p_start += 1;
        b_start += 1;
    }
    if p_end - p_start >= 2
        && b_end - b_start >= 2
        && shares_stem(&plain[p_end - 1].text, &boosted[b_end - 1].text)
    {
        p_end -= 1;
        b_end -= 1;
    }

    let plain = &plain[p_start..p_end];
    let boosted = &boosted[b_start..b_end];
    if plain.is_empty() || boosted.is_empty() {
        return false;
    }
    let first = plain[0].word_idx;
    let last = plain[plain.len() - 1].word_idx;
    let compare_edges = plain.len() > boosted.len() && first != last;
    let b: String = boosted.iter().map(|t| t.text.as_str()).collect();
    let bc: Vec<char> = b.chars().collect();
    let pb = LazyCell::new(|| phonetic_skeleton(&b));
    let score = |tokens: &[SurfaceToken]| {
        let a: String = tokens.iter().map(|t| t.text.as_str()).collect();
        let ac: Vec<char> = a.chars().collect();
        if ac.len() * 2 < bc.len() || bc.len() * 2 < ac.len() {
            return 0.0;
        }
        let letters = sequence_ratio(&ac, &bc);
        let mut best = if letters >= LETTER_THRESHOLD {
            letters
        } else {
            0.0
        };
        if best == 1.0 || (!compare_edges && best > 0.0) || !a.is_ascii() || !b.is_ascii() {
            return best;
        }
        let pa = phonetic_skeleton(&a);
        if pa.len() >= 2 && pb.len() >= 2 {
            let phonetic = sequence_ratio(pa.as_bytes(), pb.as_bytes());
            if phonetic >= PHONETIC_THRESHOLD {
                best = best.max(phonetic);
            }
        }
        best
    };
    let whole = score(plain);
    if !compare_edges || whole == 0.0 || whole == 1.0 {
        return whole > 0.0;
    }

    // A timestamp can cover extra speech. A better match without an outer
    // word suggests that word belongs outside the name.
    let after_first = plain.partition_point(|t| t.word_idx == first);
    let before_last = plain.partition_point(|t| t.word_idx < last);
    score(&plain[after_first..]) <= whole && score(&plain[..before_last]) <= whole
}

fn shares_stem(a: &str, b: &str) -> bool {
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if !long.starts_with(short) {
        return false;
    }
    let short_chars = short.chars().count();
    let long_chars = long.chars().count();
    short_chars >= 3 && long_chars - short_chars <= 2
}

fn phonetic_skeleton(input: &str) -> String {
    let mut s: String = input
        .bytes()
        .filter(u8::is_ascii_alphabetic)
        .map(|b| b.to_ascii_lowercase() as char)
        .collect();
    if let Some(rest) = s.strip_prefix("gh") {
        s = format!("g{rest}");
    }
    for (from, to) in [
        ("ph", "f"),
        ("ck", "k"),
        ("ch", "k"),
        ("sh", "s"),
        ("th", "t"),
        ("wh", "w"),
        ("kn", "n"),
        ("wr", "r"),
        ("dg", "j"),
        ("gh", ""),
        ("c", "k"),
        ("q", "k"),
        ("x", "ks"),
        ("z", "s"),
        ("v", "f"),
        ("d", "t"),
        ("b", "p"),
        ("g", "k"),
    ] {
        s = s.replace(from, to);
    }

    let mut collapsed = String::with_capacity(s.len());
    let mut prev: Option<char> = None;
    for ch in s.chars() {
        if prev != Some(ch) {
            collapsed.push(ch);
            prev = Some(ch);
        }
    }

    let mut chars = collapsed.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::with_capacity(collapsed.len());
    out.push(first);
    for ch in chars {
        if !matches!(ch, 'a' | 'e' | 'i' | 'o' | 'u' | 'y') {
            out.push(ch);
        }
    }
    out
}

fn sequence_ratio<T: PartialEq>(a: &[T], b: &[T]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let mut matched = 0usize;
    let mut windows = vec![(0, a.len(), 0, b.len())];
    while let Some((a_low, a_high, b_low, b_high)) = windows.pop() {
        let mut best = (a_low, b_low, 0usize);
        let width = b_high - b_low + 1;
        let mut prev = vec![0usize; width];
        let mut curr = vec![0usize; width];
        for (i, a_elem) in a.iter().enumerate().take(a_high).skip(a_low) {
            curr.fill(0);
            for (j, b_elem) in b.iter().enumerate().take(b_high).skip(b_low) {
                if a_elem != b_elem {
                    continue;
                }
                let size = prev[j - b_low] + 1;
                curr[j - b_low + 1] = size;
                if size > best.2 {
                    best = (i + 1 - size, j + 1 - size, size);
                }
            }
            std::mem::swap(&mut prev, &mut curr);
        }
        let (i, j, size) = best;
        if size == 0 {
            continue;
        }
        matched += size;
        if a_low < i && b_low < j {
            windows.push((a_low, i, b_low, j));
        }
        if i + size < a_high && j + size < b_high {
            windows.push((i + size, a_high, j + size, b_high));
        }
    }
    2.0 * matched as f64 / (a.len() + b.len()) as f64
}

fn diff_opcodes(a: &[&str], b: &[&str]) -> Vec<Op> {
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let max_suffix = (a.len() - prefix).min(b.len() - prefix);
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take(max_suffix)
        .take_while(|(x, y)| x == y)
        .count();

    let a_mid = &a[prefix..a.len() - suffix];
    let b_mid = &b[prefix..b.len() - suffix];
    let mut ops = Vec::new();
    if prefix > 0 {
        ops.push(Op::Equal {
            i1: 0,
            j1: 0,
            len: prefix,
        });
    }

    let m = a_mid.len();
    let n = b_mid.len();
    if (m + 1).saturating_mul(n + 1) > MAX_DIFF_CELLS {
        if m > 0 || n > 0 {
            ops.push(Op::Diff {
                i1: prefix,
                i2: prefix + m,
                j1: prefix,
                j2: prefix + n,
            });
        }
    } else if m > 0 || n > 0 {
        let cols = n + 1;
        let mut dp = vec![0u32; (m + 1) * cols];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[i * cols + j] = if a_mid[i] == b_mid[j] {
                    dp[(i + 1) * cols + (j + 1)] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
            }
        }

        let mut pairs = Vec::new();
        let (mut i, mut j) = (0, 0);
        while i < m && j < n {
            if a_mid[i] == b_mid[j] {
                pairs.push((i, j));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                i += 1;
            } else {
                j += 1;
            }
        }

        let (mut cur_i, mut cur_j) = (0, 0);
        let mut idx = 0;
        while idx < pairs.len() {
            let (eq_i, eq_j) = pairs[idx];
            if cur_i < eq_i || cur_j < eq_j {
                ops.push(Op::Diff {
                    i1: prefix + cur_i,
                    i2: prefix + eq_i,
                    j1: prefix + cur_j,
                    j2: prefix + eq_j,
                });
            }
            let mut run = 1;
            while idx + run < pairs.len()
                && pairs[idx + run].0 == eq_i + run
                && pairs[idx + run].1 == eq_j + run
            {
                run += 1;
            }
            ops.push(Op::Equal {
                i1: prefix + eq_i,
                j1: prefix + eq_j,
                len: run,
            });
            cur_i = eq_i + run;
            cur_j = eq_j + run;
            idx += run;
        }
        if cur_i < m || cur_j < n {
            ops.push(Op::Diff {
                i1: prefix + cur_i,
                i2: prefix + m,
                j1: prefix + cur_j,
                j2: prefix + n,
            });
        }
    }

    if suffix > 0 {
        ops.push(Op::Equal {
            i1: a.len() - suffix,
            j1: b.len() - suffix,
            len: suffix,
        });
    }
    ops
}

#[derive(Clone, Copy)]
enum DiffEdge {
    StartOnly,
    Floor,
}

struct Alignment<'a> {
    ops: &'a [Op],
    plain_len: usize,
    boosted_len: usize,
}

impl Alignment<'_> {
    fn covers_displaced_words(
        &self,
        matched: Range<usize>,
        plain: &[SurfaceToken],
        boosted: &[SurfaceToken],
        plain_words: &[TimedWord],
        boosted_words: &[TimedWord],
    ) -> bool {
        for &op in self.ops {
            let Op::Diff { i1, i2, j1, j2 } = op else {
                continue;
            };
            if i2 <= matched.start || i1 >= matched.end || i2 - i1 == j2 - j1 {
                continue;
            }
            if j1 == j2 {
                return false;
            }
            if i1 == i2 || plain[i1].word_idx == plain[i2 - 1].word_idx {
                continue;
            }
            let displaced = &plain_words[plain[i1].word_idx..=plain[i2 - 1].word_idx];
            let replacement = &boosted_words[boosted[j1].word_idx..=boosted[j2 - 1].word_idx];
            // Drifting edges can overlap a neighboring word without covering it.
            if !displaced.iter().all(|word| {
                let middle = word.start.midpoint(word.end);
                replacement
                    .iter()
                    .any(|w| w.start <= middle && middle < w.end)
            }) {
                return false;
            }
        }
        true
    }

    fn map_index(&self, pos: usize, edge: DiffEdge, boosted_to_plain: bool) -> Option<usize> {
        let (src_len, dst_len) = if boosted_to_plain {
            (self.boosted_len, self.plain_len)
        } else {
            (self.plain_len, self.boosted_len)
        };
        if pos == src_len {
            return Some(dst_len);
        }
        for &op in self.ops {
            match op {
                Op::Equal { i1, j1, len } => {
                    let (src1, dst1) = if boosted_to_plain { (j1, i1) } else { (i1, j1) };
                    if src1 <= pos && pos < src1 + len {
                        return Some(dst1 + (pos - src1));
                    }
                }
                Op::Diff { i1, i2, j1, j2 } => {
                    let (src1, src2, dst1, dst2) = if boosted_to_plain {
                        (j1, j2, i1, i2)
                    } else {
                        (i1, i2, j1, j2)
                    };
                    if src1 <= pos && pos < src2 {
                        if dst2 - dst1 == src2 - src1 {
                            return Some(dst1 + (pos - src1));
                        }
                        return match edge {
                            DiffEdge::StartOnly => (pos == src1).then_some(dst1),
                            DiffEdge::Floor => Some(dst1),
                        };
                    }
                }
            }
        }
        None
    }

    fn boosted_to_plain(&self, j: usize, edge: DiffEdge) -> Option<usize> {
        self.map_index(j, edge, true)
    }

    fn plain_to_boosted(&self, i: usize) -> Option<usize> {
        self.map_index(i, DiffEdge::StartOnly, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn splice(plain: &str, boosted: &str, listed: &[&str]) -> Outcome {
        let timings = |text: &str, offset: f32| -> Vec<TimedWord> {
            text.split_whitespace()
                .enumerate()
                .map(|(i, _)| TimedWord {
                    start: offset + i as f32 * 0.5,
                    end: offset + (i as f32 + 0.8) * 0.5,
                })
                .collect()
        };
        let phrases: Vec<Phrase> = listed.iter().filter_map(|p| Phrase::new(p)).collect();
        let pw = timings(plain, 0.0);
        let bw = timings(boosted, 100.0);
        apply(
            Pass {
                text: plain,
                words: &pw,
            },
            Pass {
                text: boosted,
                words: &bw,
            },
            &phrases,
        )
    }

    #[test]
    fn the_splicer_rejects_shared_prefix_false_positives() {
        for (plain, boosted, listed) in [
            (
                "skip it when no vocabulary directory exists",
                "skip it when no vocabulary.rs exists",
                &["vocabulary dot rs"][..],
            ),
            (
                "ends the dictation with a short pause on the screen",
                "ends the DictationEdits.swift on the screen",
                &["dictation edits dot swift"][..],
            ),
            (
                "keep the request open and ask later",
                "keep the request open ask.swift. ask later",
                &["ask dot swift"][..],
            ),
            (
                "Check the block list again.",
                "Checked Dot Rs.",
                &["checked dot rs"][..],
            ),
        ] {
            let outcome = splice(plain, boosted, listed);
            assert_eq!(
                outcome.text, plain,
                "false positive slipped through for {plain:?}"
            );
            assert_eq!(outcome.words.len(), outcome.text.split_whitespace().count());
        }
    }

    #[test]
    fn the_splicer_accepts_phonetically_similar_recoveries_and_preserves_timings() {
        for (plain, boosted, listed, expected) in [
            (
                "Read cargo dot log before the release.",
                "Read Cargo.lock before the release.",
                &["cargo dot lock"][..],
                "Read Cargo dot lock before the release.",
            ),
            (
                "update cargo the tunnel today",
                "update Cargo.toml today",
                &["cargo dot toml"][..],
                "update Cargo dot toml today",
            ),
            (
                "pulling from payment_getaway_key before",
                "pulling from payment_gateway_key before",
                &["payment underscore gateway underscore key"][..],
                "pulling from payment_gateway_key before",
            ),
            (
                "open gosty now",
                "open Ghostty now",
                &["ghostty"][..],
                "open Ghostty now",
            ),
            (
                "feature/billing-dash. export",
                "feature/billing-dash export",
                &["feature slash billing dash export"][..],
                "feature/billing-dash. export",
            ),
        ] {
            let outcome = splice(plain, boosted, listed);
            assert_eq!(outcome.text, expected, "unexpected result for {plain:?}");
            assert_eq!(outcome.words.len(), outcome.text.split_whitespace().count());
        }

        let outcome = splice(
            "Read cargo dot log before the release.",
            "Read Cargo.lock before the release.",
            &["cargo dot lock"],
        );
        assert_eq!(outcome.text, "Read Cargo dot lock before the release.");
        assert_eq!(
            outcome.words,
            splice(&outcome.text, &outcome.text, &[]).words
        );
        let outcome = splice("open gosty now", "open Ghostty now", &["ghostty"]);
        assert!(outcome.words[0].start < 10.0);
        assert!(outcome.words[1].start >= 100.0);
        assert!(outcome.words[2].start < 10.0);
    }

    #[test]
    fn a_merged_name_must_cover_every_word_it_replaces() {
        let times = [
            TimedWord {
                start: 0.0,
                end: 0.4,
            },
            TimedWord {
                start: 0.5,
                end: 0.9,
            },
            TimedWord {
                start: 1.0,
                end: 1.4,
            },
            TimedWord {
                start: 1.5,
                end: 1.9,
            },
        ];
        let merged = TimedWord {
            start: 0.5,
            end: 1.4,
        };
        let phrases = [Phrase::new("ghostty").unwrap()];
        for (plain, boosted, name, accepted) in [
            ("use not gosty today", "use Ghostty today", times[2], false),
            ("use gosty not vim", "use Ghostty vim", times[1], false),
            ("use not gosty today", "use Ghostty today", merged, false),
            ("use gosty not vim", "use Ghostty vim", merged, false),
            ("use ghost tea today", "use Ghostty today", times[1], false),
            ("use ghost tea today", "use Ghostty today", merged, true),
            ("use go stee today", "use Ghostty today", merged, true),
        ] {
            let words = [times[0], name, times[3]];
            let outcome = apply(
                Pass {
                    text: plain,
                    words: &times,
                },
                Pass {
                    text: boosted,
                    words: &words,
                },
                &phrases,
            );
            if accepted {
                assert_eq!(outcome.text, boosted);
                assert_eq!(outcome.words, words);
            } else {
                assert_eq!(outcome.text, plain);
                assert_eq!(outcome.words, times);
            }
        }
    }

    #[test]
    fn identical_timestamps_do_not_let_a_name_absorb_a_neighbor() {
        let span = TimedWord {
            start: 0.0,
            end: 1.0,
        };
        for text in ["not gosty", "gosty not"] {
            let outcome = apply(
                Pass {
                    text,
                    words: &[span; 2],
                },
                Pass {
                    text: "Ghostty",
                    words: &[span],
                },
                &[Phrase::new("ghostty").unwrap()],
            );
            assert_eq!(outcome.text, text);
            assert_eq!(outcome.words, [span; 2]);
        }
    }

    #[test]
    fn a_listed_part_cannot_authorize_other_edits_in_the_same_word() {
        for (plain, boosted, listed, expected) in [
            (
                "open Kokero.py",
                "open Kokoro.rs",
                "kokoro",
                "open Kokero.py",
            ),
            (
                "open Kokero.py",
                "open Kokoro.py",
                "kokoro",
                "open Kokoro.py",
            ),
            (
                "open Kokero.log",
                "open Kokoro.lock",
                "lock",
                "open Kokero.log",
            ),
        ] {
            let outcome = splice(plain, boosted, &[listed]);
            assert_eq!(outcome.text, expected);
            assert_eq!(outcome.words.len(), 2);
        }
    }

    #[test]
    fn a_joined_name_leaves_its_suffix_after_a_finalized_spoken_prefix() {
        use aria_kit::transcription::layer::vocabulary::VocabularyMatcher;

        for (plain, name, listed, expected) in [
            (
                "open aria dash kid now",
                "aria-kit",
                "aria dash kit",
                "open aria dash kit now",
            ),
            (
                "open aria underscore kid now",
                "aria_Kit",
                "aria underscore kit",
                "open aria underscore Kit now",
            ),
            (
                "open core dash lip dot rs now",
                "core-lib.rs",
                "core dash lib dot rs",
                "open core dash lib dot rs now",
            ),
            (
                "open core dash lip.rs now",
                "core-lib.rs",
                "core dash lib dot rs",
                "open core dash lib.rs now",
            ),
            (
                "open core slash lip now",
                "core/lib",
                "core slash lib",
                "open core slash lib now",
            ),
            (
                "open core dot lip now",
                "core.lib",
                "core dot lib",
                "open core dot lib now",
            ),
            (
                "open cargo dot log now",
                "Cargo.lock",
                "cargo dot lock",
                "open Cargo dot lock now",
            ),
        ] {
            let boosted = format!("open {name} now");
            let outcome = splice(plain, &boosted, &[listed]);
            assert_eq!(outcome.text, expected);
            assert_eq!(outcome.words, splice(plain, plain, &[]).words);
            let matcher = VocabularyMatcher::new([name]).unwrap();
            assert_eq!(matcher.correct(&outcome.text), Some(boosted));
        }
        let outcome = splice(
            "open aria underscore kid.",
            "open aria_Kit.",
            &["aria underscore kit"],
        );
        assert_eq!(outcome.text, "open aria underscore Kit.");
    }

    #[test]
    fn the_splicer_preserves_neighbors_inside_diff_blocks_and_rejects_unequal_interiors() {
        let outcome = splice(
            "check cargo the tunnel a lot",
            "check Cargo.toml to lot",
            &["cargo dot toml"],
        );
        assert_eq!(outcome.text, "check Cargo dot toml a lot");
        assert_eq!(outcome.words.len(), outcome.text.split_whitespace().count());

        let outcome = splice(
            "Open info.pilist file.",
            "Open info dot plist for",
            &["info dot plist"],
        );
        assert_eq!(outcome.text, "Open info dot plist file.");
        assert_eq!(outcome.words.len(), outcome.text.split_whitespace().count());

        let outcome = splice(
            "check cargo the tunnel a b lot",
            "check Cargo.toml to lot",
            &["cargo dot toml"],
        );
        assert_eq!(outcome.text, "check cargo the tunnel a b lot");
        assert_eq!(outcome.words.len(), outcome.text.split_whitespace().count());
    }

    #[test]
    fn the_splicer_closes_compound_word_spans_without_duplicating_or_dropping_suffixes() {
        let outcome = splice(
            "check kubernets dot rs",
            "check Kubernetes.rs",
            &["kubernetes"],
        );
        assert_eq!(outcome.text, "check Kubernetes.rs");
        assert_eq!(outcome.words.len(), outcome.text.split_whitespace().count());
    }

    #[test]
    fn the_splicer_preserves_unicode_letters_in_phrases_and_surface_text() {
        assert_eq!(
            splice("open uber now", "open über now", &["über"]).text,
            "open über now"
        );
        assert_eq!(
            splice("say bar now", "say über now", &["über"]).text,
            "say bar now"
        );
        assert_eq!(
            splice("say привед now", "say привет now", &["привет"]).text,
            "say привет now"
        );
        assert_eq!(splice("test foo", "при bar", &["при bar"]).text, "test foo");
    }

    #[test]
    fn the_splicer_marks_trailing_contested_phrase_prefixes_provisional() {
        let res = splice(
            "Bump the version in Ross dash to the",
            "Bump the version in Rust dash to",
            &["rust dash toolchain dot toml"],
        );
        assert_eq!(res.text, "Bump the version in Ross dash to the");
        assert_eq!(res.provisional_from, Some(4));

        let res = splice("Open in full.", "Open inf", &["info dot plist"]);
        assert_eq!(res.text, "Open in full.");
        assert_eq!(res.provisional_from, Some(1));

        let res = splice("Open on.", "Open in", &["info dot plist"]);
        assert_eq!(res.provisional_from, None);

        let res = splice(
            "Lower the limit in Rust FMT.",
            "Lower the limit in RustFmt dot TomL.",
            &["rustfmt dot toml"],
        );
        assert_eq!(res.provisional_from, Some(4));

        let res = splice(
            "Check cargo the tunnel then Ross dash to the",
            "Check Cargo.toml then Rust dash to",
            &["cargo dot toml", "rust dash toolchain dot toml"],
        );
        assert_eq!(res.text, "Check Cargo dot toml then Ross dash to the");
        assert_eq!(res.provisional_from, Some(5));

        let res = splice(
            "Check the deny rules now.",
            "Checked the deny rules now.",
            &["deny dot toml"],
        );
        assert_eq!(res.provisional_from, None);
    }

    #[test]
    fn large_inputs_with_local_diffs_stay_bounded_and_splice_cleanly() {
        let prefix = vec!["word"; 500].join(" ");
        let suffix = vec!["tail"; 500].join(" ");
        let plain = format!("{prefix} cargo dot log {suffix}");
        let boosted = format!("{prefix} Cargo.lock {suffix}");
        let outcome = splice(&plain, &boosted, &["cargo dot lock"]);
        assert_eq!(outcome.text, format!("{prefix} Cargo dot lock {suffix}"));
        assert_eq!(outcome.words.len(), outcome.text.split_whitespace().count());
    }
}
