use std::ops::Range;
use std::time::Duration;

use aria_kit::audio::canonical_samples;
use aria_kit::cancel::CancelToken;
use aria_kit::speaker::SpeakerError;
use aria_kit::transcription::{ends_sentence as closes_sentence, unspaced_script};

const SPAN_GAP_SAMPLES: u64 = canonical_samples(Duration::from_millis(400));
const SHORT_PAUSE_SAMPLES: u64 = canonical_samples(Duration::from_millis(300));
const MIN_WORD_ENERGY_SAMPLES: usize = canonical_samples(Duration::from_millis(100)) as usize;
const MIN_WORD_WEIGHT_SAMPLES: u64 = canonical_samples(Duration::from_millis(50));
const MIN_EMBED_SAMPLES: usize = canonical_samples(Duration::from_millis(500)) as usize;
const LONG_EMBED_SAMPLES: usize = canonical_samples(Duration::from_millis(1200)) as usize;
const VERY_LONG_EMBED_SAMPLES: usize = canonical_samples(Duration::from_millis(2000)) as usize;
const MAX_REF_SAMPLES: usize = canonical_samples(Duration::from_secs(4)) as usize;
const MAX_EMBED_CALLS: usize = 64;
const LOUD_LEVEL_PERCENTILE: f32 = 0.85;
const BAND_MIDPOINT_DB: f32 = 5.0;
const MAX_WORD_EVIDENCE_DB: f32 = 6.0;
const CHANGE_EVIDENCE_DB: f32 = 9.0;
const ISOLATE_JUMP_DB: f32 = 13.0;
const MAIN_SPEAKER_BAND_DB: f32 = 6.0;
const QUIET_MARGIN_DB: f32 = 7.0;
const OPENING_FRAGMENT_DROP_DB: f32 = 2.5;
const POOL_MARGIN_DB: f32 = 9.0;
const CONFIRMED_SHORT_MARGIN_DB: f32 = 13.0;
const OTHER_VOICE_COSINE_VERY_LONG: f32 = 0.30;
const OTHER_VOICE_COSINE_LONG: f32 = 0.25;
const OTHER_VOICE_COSINE_SHORT: f32 = 0.18;
const OTHER_VOICE_COSINE_CONTINUOUS: f32 = 0.12;
const POOL_MAX_INDIVIDUAL_COSINE: f32 = 0.32;
const POSTURE_SHIFT_MIN_SAMPLES: usize = canonical_samples(Duration::from_secs(10)) as usize;
const SENTENCE_SNAP_WORDS: usize = 2;
const POWER_FLOOR: f32 = 1e-12;
const DB_FLOOR: f32 = -120.0;

struct Span {
    words: Range<usize>,
    under_db: f32,
}

#[derive(Clone, Copy)]
enum SpanDrop {
    Kept,
    ByCosine(f32),
    ByShortPool,
    ByOtherVoiceOnly,
}

impl SpanDrop {
    fn is_dropped(self) -> bool {
        !matches!(self, Self::Kept)
    }

    fn confirms_other_voice(self) -> bool {
        matches!(self, Self::ByCosine(_) | Self::ByShortPool)
    }
}

pub(super) struct QuieterSpans<'a> {
    samples: &'a [f32],
    origin: u64,
    words: &'a [(&'a str, Range<u64>)],
    word_levels_db: Vec<f32>,
    spans: Vec<Span>,
    loud_db: f32,
    reference_samples: usize,
}

impl<'a> QuieterSpans<'a> {
    pub(super) fn find(
        samples: &'a [f32],
        origin: u64,
        words: &'a [(&'a str, Range<u64>)],
    ) -> Option<Self> {
        if words.len() < 2 || samples.is_empty() || !valid_spans(words) {
            return None;
        }
        let prefix = squared_prefix(samples);
        let word_levels_db: Vec<f32> = words
            .iter()
            .map(|(_, span)| word_level_db(&prefix, samples.len(), origin, span))
            .collect();
        // 85th duration-weighted percentile stays locked onto the closest-to-mic
        // speaker even when a background voice occupies >50% of the press.
        let loud_db = loud_level_db(words, &word_levels_db);
        let spans = align_spans(
            words,
            &word_levels_db,
            loud_db,
            split_spans(words, &word_levels_db, loud_db),
        );
        let min_word_db = loud_db - MAIN_SPEAKER_BAND_DB;
        let reference_samples: usize = spans
            .iter()
            .filter(|run| run.under_db <= MAIN_SPEAKER_BAND_DB)
            .map(|run| {
                let core = loud_core_range(&run.words, &word_levels_db, min_word_db);
                span_audio(samples, origin, words, &core).len()
            })
            .sum::<usize>()
            .min(MAX_REF_SAMPLES);
        let analysis = Self {
            samples,
            origin,
            words,
            word_levels_db,
            spans,
            loud_db,
            reference_samples,
        };
        (reference_samples >= MIN_EMBED_SAMPLES
            && analysis.spans.iter().any(|run| analysis.is_quiet(run)))
        .then_some(analysis)
    }

    pub(super) fn filter(
        self,
        mut embed: impl FnMut(&[f32]) -> Result<Option<Vec<f32>>, SpeakerError>,
        cancel: &CancelToken,
    ) -> Option<Vec<usize>> {
        if cancel.is_cancelled() {
            return None;
        }
        let main_audio = self.collect_main_audio();
        let reference = embed(&main_audio).ok().flatten()?;

        let mut drops = vec![SpanDrop::Kept; self.spans.len()];
        let mut short_quiet_indices = Vec::new();
        let mut pool_candidates = Vec::new();
        let mut embed_calls = 1_usize;

        for (s_idx, run) in self.spans.iter().enumerate() {
            if !self.is_quiet(run) {
                continue;
            }
            let slice = span_audio(self.samples, self.origin, self.words, &run.words);
            if slice.len() >= MIN_EMBED_SAMPLES {
                if cancel.is_cancelled() {
                    return None;
                }
                if embed_calls >= MAX_EMBED_CALLS {
                    break;
                }
                let continuous = continues_sentence(self.words, run.words.start);
                let trailing_posture_shift = run.words.end == self.words.len()
                    && run.words.len() * 2 > self.words.len()
                    && slice.len() >= POSTURE_SHIFT_MIN_SAMPLES;
                let threshold = cosine_threshold(slice.len(), continuous, trailing_posture_shift);
                embed_calls += 1;
                let window = &slice[..slice.len().min(MAX_REF_SAMPLES)];
                if let Ok(Some(emb)) = embed(window) {
                    let cos = dot(&emb, &reference);
                    if cos < threshold {
                        drops[s_idx] = SpanDrop::ByCosine(cos);
                    } else if !continuous
                        && run.under_db >= POOL_MARGIN_DB
                        && cos < POOL_MAX_INDIVIDUAL_COSINE
                    {
                        pool_candidates.push((s_idx, cos));
                    }
                }
            } else if is_isolated(
                self.words,
                &self.word_levels_db,
                &run.words,
                self.loud_db - run.under_db,
            ) {
                short_quiet_indices.push((s_idx, run.under_db));
            }
        }

        // Pool short quiet spans to reduce WeSpeaker embedding variance.
        if pool_candidates.len() >= 2 && embed_calls < MAX_EMBED_CALLS {
            if cancel.is_cancelled() {
                return None;
            }
            let indices = pool_candidates.iter().map(|&(s_idx, _)| s_idx);
            let pooled = self.pool_spans(indices);
            if pooled.len() >= VERY_LONG_EMBED_SAMPLES {
                embed_calls += 1;
                if pooled_is_other(
                    &mut embed,
                    &pooled,
                    &reference,
                    OTHER_VOICE_COSINE_VERY_LONG,
                ) {
                    for &(s_idx, cos) in &pool_candidates {
                        drops[s_idx] = SpanDrop::ByCosine(cos);
                    }
                }
            }
        }

        let any_other_voice = drops.iter().any(|drop| drop.confirms_other_voice());
        if !short_quiet_indices.is_empty() {
            if cancel.is_cancelled() {
                return None;
            }
            let pooled_is_other = if embed_calls < MAX_EMBED_CALLS {
                let indices = short_quiet_indices.iter().map(|&(s_idx, _)| s_idx);
                let pooled = self.pool_spans(indices);
                pooled.len() >= LONG_EMBED_SAMPLES
                    && pooled_is_other(&mut embed, &pooled, &reference, OTHER_VOICE_COSINE_SHORT)
            } else {
                false
            };
            for &(s_idx, under) in &short_quiet_indices {
                if pooled_is_other {
                    drops[s_idx] = SpanDrop::ByShortPool;
                } else if any_other_voice && under >= CONFIRMED_SHORT_MARGIN_DB {
                    drops[s_idx] = SpanDrop::ByOtherVoiceOnly;
                }
            }
        }

        // Leaning back partway through a long dictation leaves a quiet tail;
        // require strong voice divergence before discarding it.
        if self.is_monotonic_posture_shift(&drops) {
            for drop in &mut drops {
                if let SpanDrop::ByCosine(cos) = *drop
                    && cos >= OTHER_VOICE_COSINE_CONTINUOUS
                {
                    *drop = SpanDrop::Kept;
                }
            }
            if !drops.iter().any(|drop| drop.confirms_other_voice()) {
                for drop in &mut drops {
                    if matches!(*drop, SpanDrop::ByOtherVoiceOnly) {
                        *drop = SpanDrop::Kept;
                    }
                }
            }
        }

        if !drops.iter().any(|drop| drop.is_dropped()) {
            return None;
        }

        let kept: Vec<usize> = self
            .spans
            .iter()
            .zip(&drops)
            .filter(|(_, drop)| !drop.is_dropped())
            .flat_map(|(run, _)| run.words.clone())
            .collect();
        (!kept.is_empty()).then_some(kept)
    }

    fn collect_main_audio(&self) -> Vec<f32> {
        let mut loud_runs: Vec<&Span> = self
            .spans
            .iter()
            .filter(|run| run.under_db <= MAIN_SPEAKER_BAND_DB)
            .collect();
        loud_runs.sort_by(|a, b| a.under_db.total_cmp(&b.under_db));

        let min_word_db = self.loud_db - MAIN_SPEAKER_BAND_DB;
        let mut main_audio = Vec::with_capacity(self.reference_samples);
        for run in loud_runs {
            let core = loud_core_range(&run.words, &self.word_levels_db, min_word_db);
            let slice = span_audio(self.samples, self.origin, self.words, &core);
            let take = slice
                .len()
                .min(MAX_REF_SAMPLES.saturating_sub(main_audio.len()));
            main_audio.extend_from_slice(&slice[..take]);
            if main_audio.len() >= MAX_REF_SAMPLES {
                break;
            }
        }
        main_audio
    }

    fn pool_spans(&self, indices: impl IntoIterator<Item = usize>) -> Vec<f32> {
        let mut pooled = Vec::new();
        for s_idx in indices {
            let slice = span_audio(
                self.samples,
                self.origin,
                self.words,
                &self.spans[s_idx].words,
            );
            let take = slice
                .len()
                .min(MAX_REF_SAMPLES.saturating_sub(pooled.len()));
            pooled.extend_from_slice(&slice[..take]);
            if pooled.len() >= MAX_REF_SAMPLES {
                break;
            }
        }
        pooled
    }

    fn is_quiet(&self, run: &Span) -> bool {
        let mid_sentence = continues_sentence(self.words, run.words.start)
            && run.words.end < self.words.len()
            && continues_sentence(self.words, run.words.end);
        if mid_sentence && run.words.len() < 3 {
            return false;
        }
        if run.under_db >= ISOLATE_JUMP_DB {
            return true;
        }
        if self.reference_samples < LONG_EMBED_SAMPLES
            || run.under_db < QUIET_MARGIN_DB
            || run.words.len() < 3
        {
            return false;
        }
        let before = &self.word_levels_db[run.words.start.saturating_sub(3)..run.words.start];
        let after =
            &self.word_levels_db[run.words.end..(run.words.end + 3).min(self.word_levels_db.len())];
        let median = self.loud_db - run.under_db;
        let contrasts = |adjacent: &[f32]| {
            !adjacent.is_empty() && median_of(adjacent.iter().copied()) - median >= QUIET_MARGIN_DB
        };
        // A loud return alone cannot distinguish a soft sentence ending from another voice.
        contrasts(before) || (!continues_sentence(self.words, run.words.start) && contrasts(after))
    }

    fn is_monotonic_posture_shift(&self, drops: &[SpanDrop]) -> bool {
        let Some(first_drop) = drops.iter().position(|drop| drop.is_dropped()) else {
            return false;
        };
        if first_drop == 0 || !drops[first_drop..].iter().all(|drop| drop.is_dropped()) {
            return false;
        }
        let kept_samples: usize = self.spans[..first_drop]
            .iter()
            .map(|s| span_audio(self.samples, self.origin, self.words, &s.words).len())
            .sum();
        let dropped_samples: usize = self.spans[first_drop..]
            .iter()
            .map(|s| span_audio(self.samples, self.origin, self.words, &s.words).len())
            .sum();
        dropped_samples >= POSTURE_SHIFT_MIN_SAMPLES && dropped_samples > kept_samples * 2
    }
}

pub(super) fn join_words(words: &[(&str, Range<u64>)], kept: &[usize]) -> String {
    let mut out = String::new();
    for &idx in kept {
        let word = words[idx].0;
        if let (Some(last), Some(first)) = (out.chars().next_back(), word.chars().next())
            && !unspaced_script(last)
            && !unspaced_script(first)
        {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn valid_spans(words: &[(&str, Range<u64>)]) -> bool {
    let mut prev_start = 0_u64;
    for (idx, (_, span)) in words.iter().enumerate() {
        if span.start > span.end || (idx > 0 && span.start < prev_start) {
            return false;
        }
        prev_start = span.start;
    }
    true
}

fn squared_prefix(samples: &[f32]) -> Vec<f64> {
    let mut prefix = Vec::with_capacity(samples.len() + 1);
    prefix.push(0.0);
    let mut sum = 0.0_f64;
    for &sample in samples {
        if sample.is_finite() {
            let value = f64::from(sample);
            sum += value * value;
        }
        prefix.push(sum);
    }
    prefix
}

fn cosine_threshold(slice_len: usize, continuous: bool, trailing_posture_shift: bool) -> f32 {
    if continuous {
        OTHER_VOICE_COSINE_CONTINUOUS
    } else if trailing_posture_shift {
        OTHER_VOICE_COSINE_SHORT
    } else if slice_len >= VERY_LONG_EMBED_SAMPLES {
        OTHER_VOICE_COSINE_VERY_LONG
    } else if slice_len >= LONG_EMBED_SAMPLES {
        OTHER_VOICE_COSINE_LONG
    } else {
        OTHER_VOICE_COSINE_SHORT
    }
}

fn pooled_is_other(
    embed: &mut impl FnMut(&[f32]) -> Result<Option<Vec<f32>>, SpeakerError>,
    pooled: &[f32],
    reference: &[f32],
    threshold: f32,
) -> bool {
    embed(pooled)
        .ok()
        .flatten()
        .is_some_and(|emb| dot(&emb, reference) < threshold)
}

fn continues_sentence(words: &[(&str, Range<u64>)], first: usize) -> bool {
    first > 0
        && words[first].1.start.saturating_sub(words[first - 1].1.end) < SHORT_PAUSE_SAMPLES
        && !ends_sentence(words[first - 1].0)
}

fn ends_sentence(word: &str) -> bool {
    let trimmed = word.trim_end_matches(['"', '\'', ')', ']', '\u{201d}', '\u{2019}']);
    if !closes_sentence(trimmed) {
        return false;
    }
    if trimmed.ends_with('.') {
        let stem = trimmed.trim_end_matches('.');
        if ["mr", "mrs", "ms", "dr", "st", "jr", "sr", "prof"]
            .iter()
            .any(|title| stem.eq_ignore_ascii_case(title))
        {
            return false;
        }
    }
    true
}

fn loud_core_range(run: &Range<usize>, levels: &[f32], min_word_db: f32) -> Range<usize> {
    let mut start = run.start;
    let mut end = run.end;
    while start < end && levels[start] < min_word_db {
        start += 1;
    }
    while end > start && levels[end - 1] < min_word_db {
        end -= 1;
    }
    start..end
}

fn word_level_db(prefix: &[f64], samples_len: usize, origin: u64, span: &Range<u64>) -> f32 {
    let start = span.start.saturating_sub(origin) as usize;
    let raw_end = span.end.saturating_sub(origin) as usize;
    let start = start.min(samples_len);
    let end = raw_end
        .max(start.saturating_add(MIN_WORD_ENERGY_SAMPLES))
        .min(samples_len);
    if end <= start {
        return DB_FLOOR;
    }
    let power = ((prefix[end] - prefix[start]) / (end - start) as f64) as f32;
    10.0 * power.max(POWER_FLOOR).log10()
}

fn span_audio<'a>(
    samples: &'a [f32],
    origin: u64,
    words: &[(&str, Range<u64>)],
    run: &Range<usize>,
) -> &'a [f32] {
    if run.is_empty() {
        return &[];
    }
    let first = run.start;
    let last = run.end - 1;
    let start = words[first].1.start.saturating_sub(origin) as usize;
    let end = words[last].1.end.saturating_sub(origin) as usize;
    let start = start.min(samples.len());
    let end = end.clamp(start, samples.len());
    &samples[start..end]
}

fn is_isolated(
    words: &[(&str, Range<u64>)],
    levels: &[f32],
    run: &Range<usize>,
    run_med: f32,
) -> bool {
    let first = run.start;
    let last = run.end - 1;
    let isolated_before = first == 0
        || words[first].1.start.saturating_sub(words[first - 1].1.end) >= SHORT_PAUSE_SAMPLES
        || ends_sentence(words[first - 1].0)
        || (levels[first - 1] - run_med) >= ISOLATE_JUMP_DB;
    let isolated_after = last + 1 == words.len()
        || words[last + 1].1.start.saturating_sub(words[last].1.end) >= SHORT_PAUSE_SAMPLES
        || ends_sentence(words[last].0)
        || (levels[last + 1] - run_med) >= ISOLATE_JUMP_DB;
    isolated_before && isolated_after
}

fn split_spans(words: &[(&str, Range<u64>)], levels: &[f32], loud_db: f32) -> Vec<Span> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut finish = |end| {
        if end > start {
            out.push(Span {
                words: start..end,
                under_db: loud_db - median_of(levels[start..end].iter().copied()),
            });
            start = end;
        }
    };
    let mut quiet = false;
    let mut evidence = 0.0;
    let mut onset = 0;
    for (i, &level) in levels.iter().enumerate() {
        let gap_split =
            i > 0 && words[i].1.start.saturating_sub(words[i - 1].1.end) >= SPAN_GAP_SAMPLES;
        let sentence_shift =
            i > 0 && !gap_split && ends_sentence(words[i - 1].0) && levels.len() - i >= 3 && {
                let before = median_of(levels[i.saturating_sub(3)..i].iter().copied());
                let after = median_of(levels[i..(i + 3).min(levels.len())].iter().copied());
                (before - after).abs() >= QUIET_MARGIN_DB
            };
        if gap_split || sentence_shift {
            finish(i);
            quiet = sentence_shift && loud_db - level >= BAND_MIDPOINT_DB;
            evidence = 0.0;
        }
        // A single unstressed word cannot establish a change. Once it persists,
        // split at the first supporting word, not the word that confirmed it.
        if evidence == 0.0 {
            onset = i;
        }
        let delta = loud_db - level - BAND_MIDPOINT_DB;
        let support = if quiet { -delta } else { delta };
        evidence = (evidence + support.clamp(-MAX_WORD_EVIDENCE_DB, MAX_WORD_EVIDENCE_DB)).max(0.0);
        if evidence >= CHANGE_EVIDENCE_DB {
            finish(onset);
            quiet = !quiet;
            evidence = 0.0;
        }
    }
    finish(words.len());
    out
}

fn align_spans(
    words: &[(&str, Range<u64>)],
    levels: &[f32],
    loud_db: f32,
    mut spans: Vec<Span>,
) -> Vec<Span> {
    if spans.len() < 2 {
        return spans;
    }

    if spans[0].words.len() <= 2
        && levels[spans[0].words.clone()]
            .iter()
            .all(|&level| loud_db - level >= OPENING_FRAGMENT_DROP_DB)
        && spans[1].under_db >= QUIET_MARGIN_DB
        && continues_sentence(words, spans[1].words.start)
    {
        let merged = spans[0].words.start..spans[1].words.end;
        let under_db = loud_db - median_of(levels[merged.clone()].iter().copied());
        if under_db >= QUIET_MARGIN_DB {
            spans[1] = Span {
                words: merged,
                under_db,
            };
            spans.remove(0);
        }
    }

    let mut i = 0;
    while i + 1 < spans.len() {
        let a_quiet = spans[i].under_db >= QUIET_MARGIN_DB;
        let b_quiet = spans[i + 1].under_db >= QUIET_MARGIN_DB;
        let cut = spans[i].words.end;
        let has_long_gap =
            words[cut].1.start.saturating_sub(words[cut - 1].1.end) >= SPAN_GAP_SAMPLES;
        if a_quiet != b_quiet && !has_long_gap && !ends_sentence(words[cut - 1].0) {
            let min_cut = spans[i].words.start + 1;
            let max_cut = spans[i + 1].words.end - 1;
            let mut snapped = None;
            for dist in 1..=SENTENCE_SNAP_WORDS {
                if cut + dist <= max_cut && ends_sentence(words[cut + dist - 1].0) {
                    snapped = Some(cut + dist);
                    break;
                }
                if cut >= min_cut + dist && ends_sentence(words[cut - dist - 1].0) {
                    snapped = Some(cut - dist);
                    break;
                }
            }
            if let Some(new_cut) = snapped {
                let left = spans[i].words.start..new_cut;
                let right = new_cut..spans[i + 1].words.end;
                let left_under = loud_db - median_of(levels[left.clone()].iter().copied());
                let right_under = loud_db - median_of(levels[right.clone()].iter().copied());
                if (left_under >= QUIET_MARGIN_DB) == a_quiet
                    && (right_under >= QUIET_MARGIN_DB) == b_quiet
                {
                    spans[i] = Span {
                        words: left,
                        under_db: left_under,
                    };
                    spans[i + 1] = Span {
                        words: right,
                        under_db: right_under,
                    };
                }
            }
        }
        i += 1;
    }

    spans
}

fn loud_level_db(words: &[(&str, Range<u64>)], levels: &[f32]) -> f32 {
    let mut pairs: Vec<(f32, f32)> = words
        .iter()
        .zip(levels)
        .map(|((_, span), &level)| {
            let dur = span
                .end
                .saturating_sub(span.start)
                .max(MIN_WORD_WEIGHT_SAMPLES) as f32;
            (level, dur)
        })
        .collect();
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let total: f32 = pairs.iter().map(|(_, dur)| *dur).sum();
    let target = LOUD_LEVEL_PERCENTILE * total;
    let mut acc = 0.0;
    for (level, dur) in &pairs {
        acc += dur;
        if acc >= target {
            return *level;
        }
    }
    pairs.last().map_or(DB_FLOOR, |(level, _)| *level)
}

fn median_of(values: impl Iterator<Item = f32>) -> f32 {
    let mut v: Vec<f32> = values.collect();
    if v.is_empty() {
        return DB_FLOOR;
    }
    v.sort_by(f32::total_cmp);
    let mid = v.len() / 2;
    if v.len() % 2 == 1 {
        v[mid]
    } else {
        0.5 * (v[mid - 1] + v[mid])
    }
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

#[cfg(test)]
mod tests {
    use aria_kit::speaker::Embedder;

    use super::*;

    fn filter_quieter_voices<E: Embedder>(
        embedder: &mut E,
        samples: &[f32],
        origin: u64,
        words: &[(&str, Range<u64>)],
    ) -> Option<Vec<usize>> {
        QuieterSpans::find(samples, origin, words)?
            .filter(|window| embedder.embed(window), &CancelToken::never())
    }

    struct LevelTagEmbedder {
        calls: usize,
        max_len: usize,
        same_voice: bool,
    }

    impl LevelTagEmbedder {
        fn new(same_voice: bool) -> Self {
            Self {
                calls: 0,
                max_len: 0,
                same_voice,
            }
        }
    }

    impl Embedder for LevelTagEmbedder {
        fn embed(&mut self, window: &[f32]) -> Result<Option<Vec<f32>>, SpeakerError> {
            self.calls += 1;
            self.max_len = self.max_len.max(window.len());
            let rms =
                (window.iter().map(|s| s * s).sum::<f32>() / window.len().max(1) as f32).sqrt();
            if self.same_voice || rms > 0.18 {
                Ok(Some(vec![1.0, 0.0]))
            } else {
                Ok(Some(vec![0.0, 1.0]))
            }
        }

        fn dimension(&self) -> usize {
            2
        }
    }

    struct CosineEmbedder {
        cosine: f32,
    }

    impl Embedder for CosineEmbedder {
        fn embed(&mut self, window: &[f32]) -> Result<Option<Vec<f32>>, SpeakerError> {
            let rms =
                (window.iter().map(|s| s * s).sum::<f32>() / window.len().max(1) as f32).sqrt();
            if rms > 0.1 {
                Ok(Some(vec![1.0, 0.0]))
            } else {
                let sin = (1.0 - self.cosine * self.cosine).max(0.0).sqrt();
                Ok(Some(vec![self.cosine, sin]))
            }
        }

        fn dimension(&self) -> usize {
            2
        }
    }

    fn audio(segments: &[(usize, f32)]) -> Vec<f32> {
        let mut out = Vec::new();
        for &(len, amp) in segments {
            if amp == 0.0 {
                out.resize(out.len() + len, 0.0);
            } else {
                out.extend((0..len).map(|i| if i % 2 == 0 { amp } else { -amp }));
            }
        }
        out
    }

    fn sequential_words<'a>(specs: &[(&'a str, u64)]) -> Vec<(&'a str, Range<u64>)> {
        let mut cursor = 0;
        specs
            .iter()
            .map(|&(word, len)| {
                let range = cursor..cursor + len;
                cursor += len;
                (word, range)
            })
            .collect()
    }

    #[test]
    fn clean_press_skips_embedder_entirely() {
        let samples = audio(&[(48_000, 0.3)]);
        let words = sequential_words(&[("hello", 16_000), ("world", 16_000), ("today", 16_000)]);
        let mut embedder = LevelTagEmbedder::new(false);

        assert!(filter_quieter_voices(&mut embedder, &samples, 0, &words).is_none());
        assert_eq!(embedder.calls, 0);
    }

    #[test]
    fn sustained_quieter_voice_does_not_need_a_pause_or_a_single_large_jump() {
        let samples = audio(&[(24_000, 0.09), (32_000, 0.3)]);
        let words = sequential_words(&[
            ("other", 8_000),
            ("quiet", 8_000),
            ("voice.", 8_000),
            ("keep", 16_000),
            ("this", 16_000),
        ]);
        let mut embedder = LevelTagEmbedder::new(false);

        assert_eq!(
            filter_quieter_voices(&mut embedder, &samples, 0, &words),
            Some(vec![3, 4])
        );
        embedder.same_voice = true;
        assert!(filter_quieter_voices(&mut embedder, &samples, 0, &words).is_none());
    }

    #[test]
    fn soft_word_or_gradual_fade_without_contrast_is_not_checked() {
        let single_soft = audio(&[(16_000, 0.3), (12_000, 0.03), (32_000, 0.3)]);
        let single_words = sequential_words(&[
            ("keep", 16_000),
            ("the", 12_000),
            ("whole", 16_000),
            ("phrase", 16_000),
        ]);
        assert!(QuieterSpans::find(&single_soft, 0, &single_words).is_none());

        let fade = audio(&[
            (16_000, 0.25),
            (20_000, 0.15),
            (24_000, 0.075),
            (16_000, 0.25),
        ]);
        let fade_words = sequential_words(&[
            ("loud", 16_000),
            ("getting", 10_000),
            ("softer", 10_000),
            ("soft", 8_000),
            ("ending", 8_000),
            ("here", 8_000),
            ("back", 8_000),
            ("again", 8_000),
        ]);
        assert!(QuieterSpans::find(&fade, 0, &fade_words).is_none());
    }

    #[test]
    fn background_majority_does_not_poison_main_speaker_level() {
        let samples = audio(&[(32_000, 0.095), (32_000, 0.30), (32_000, 0.095)]);
        let words = sequential_words(&[
            ("Other", 8_000),
            ("person", 8_000),
            ("talking", 8_000),
            ("before.", 8_000),
            ("Keep", 8_000),
            ("only", 8_000),
            ("my", 8_000),
            ("words.", 8_000),
            ("Other", 8_000),
            ("person", 8_000),
            ("talking", 8_000),
            ("after.", 8_000),
        ]);
        let mut embedder = LevelTagEmbedder::new(false);

        assert_eq!(
            filter_quieter_voices(&mut embedder, &samples, 0, &words),
            Some(vec![4, 5, 6, 7])
        );
    }

    #[test]
    fn sentence_boundary_snaps_quiet_opening_word_into_background_sentence() {
        let samples = audio(&[(6_000, 0.19), (26_000, 0.09), (32_000, 0.30)]);
        let words = sequential_words(&[
            ("In", 6_000),
            ("the", 8_000),
            ("quiet", 8_000),
            ("background.", 10_000),
            ("Keep", 10_000),
            ("my", 10_000),
            ("sentence.", 12_000),
        ]);
        let mut embedder = LevelTagEmbedder::new(false);

        assert_eq!(
            filter_quieter_voices(&mut embedder, &samples, 0, &words),
            Some(vec![4, 5, 6])
        );
    }

    #[test]
    fn repeated_short_quiet_sentences_pool_for_tighter_voice_decision() {
        let samples = audio(&[(17_600, 0.03), (40_000, 0.30), (17_600, 0.03)]);
        let words = sequential_words(&[
            ("He", 4_400),
            ("started", 4_400),
            ("at", 4_400),
            ("that.", 4_400),
            ("Lifting", 10_000),
            ("the", 10_000),
            ("iron", 10_000),
            ("hammer.", 10_000),
            ("He", 4_400),
            ("started", 4_400),
            ("at", 4_400),
            ("that.", 4_400),
        ]);
        let mut embedder = CosineEmbedder { cosine: 0.24 };

        assert_eq!(
            filter_quieter_voices(&mut embedder, &samples, 0, &words),
            Some(vec![4, 5, 6, 7])
        );
    }

    #[test]
    fn mid_sentence_whisper_dip_is_not_dropped_at_marginal_cosine() {
        let samples = audio(&[(24_000, 0.30), (16_000, 0.04), (24_000, 0.30)]);
        let words = sequential_words(&[
            ("The", 8_000),
            ("customer", 8_000),
            ("demo", 8_000),
            ("got", 5_000),
            ("moved", 5_000),
            ("from", 6_000),
            ("two", 8_000),
            ("to", 8_000),
            ("three.", 8_000),
        ]);
        let mut embedder = CosineEmbedder { cosine: 0.16 };

        assert!(filter_quieter_voices(&mut embedder, &samples, 0, &words).is_none());
    }

    #[test]
    fn non_monotonic_or_inverted_word_spans_fail_open() {
        let samples = audio(&[(48_000, 0.3)]);
        let inverted = [
            (
                "a",
                Range {
                    start: 16_000,
                    end: 8_000,
                },
            ),
            ("b", 16_000..32_000),
        ];
        let backwards = [("a", 24_000..32_000), ("b", 8_000..16_000)];
        assert!(QuieterSpans::find(&samples, 0, &inverted).is_none());
        assert!(QuieterSpans::find(&samples, 0, &backwards).is_none());
    }

    #[test]
    fn embedder_windows_and_calls_stay_bounded() {
        let samples = audio(&[(80_000, 0.30), (12_000, 0.0), (160_000, 0.03)]);
        let words = [
            ("loud", 0..40_000),
            ("one.", 40_000..80_000),
            ("quiet", 92_000..172_000),
            ("tail.", 172_000..252_000),
        ];
        let mut embedder = LevelTagEmbedder::new(false);
        assert!(filter_quieter_voices(&mut embedder, &samples, 0, &words).is_some());
        assert!(
            embedder.max_len <= MAX_REF_SAMPLES,
            "window length {} exceeded {}",
            embedder.max_len,
            MAX_REF_SAMPLES
        );
    }

    #[test]
    fn posture_shift_rescue_also_restores_confirmed_short_spans() {
        let samples = audio(&[
            (64_000, 0.30),
            (12_000, 0.0),
            (96_000, 0.04),
            (12_000, 0.0),
            (4_800, 0.04),
            (12_000, 0.0),
            (96_000, 0.04),
        ]);
        let words = [
            ("Hey", 0..16_000),
            ("mom,", 16_000..32_000),
            ("landed", 32_000..48_000),
            ("safely.", 48_000..64_000),
            ("The", 76_000..108_000),
            ("hotel", 108_000..140_000),
            ("is", 140_000..156_000),
            ("nice.", 156_000..172_000),
            ("Yeah.", 184_000..188_800),
            ("Right", 200_800..232_800),
            ("on", 232_800..264_800),
            ("the", 264_800..280_800),
            ("beach.", 280_800..296_800),
        ];
        let mut embedder = CosineEmbedder { cosine: 0.16 };

        assert!(filter_quieter_voices(&mut embedder, &samples, 0, &words).is_none());
    }

    #[test]
    fn cancelled_token_aborts_filtering_and_fails_open() {
        let samples = audio(&[(24_000, 0.09), (32_000, 0.3)]);
        let words = sequential_words(&[
            ("other", 8_000),
            ("quiet", 8_000),
            ("voice.", 8_000),
            ("keep", 16_000),
            ("this", 16_000),
        ]);
        let check = QuieterSpans::find(&samples, 0, &words).expect("quieter span");
        let cancel = CancelToken::new();
        cancel.cancel();
        let mut embedder = LevelTagEmbedder::new(false);

        assert!(
            check
                .filter(|window| embedder.embed(window), &cancel)
                .is_none()
        );
        assert_eq!(embedder.calls, 0);
    }

    #[test]
    fn joining_kept_words_omits_spaces_between_unspaced_scripts() {
        let words = sequential_words(&[
            ("今日は。", 8_000),
            ("明日も", 8_000),
            ("hello", 8_000),
            ("world", 8_000),
        ]);
        assert_eq!(join_words(&words, &[0, 1]), "今日は。明日も");
        assert_eq!(join_words(&words, &[2, 3]), "hello world");
    }
}
