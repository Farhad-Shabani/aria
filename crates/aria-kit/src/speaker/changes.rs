use std::ops::Range;

use crate::backend::BackendError;
use crate::segmentation::{Activity, ChunkShape, SegmentationError, Segmenter};

pub(super) enum Evidence {
    Reassess(Range<u64>),
    Replaced {
        anchor: Range<u64>,
        candidate: Range<u64>,
    },
    Unresolved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Handoff {
    Continuing,
    EndedAt(u64),
}

pub(super) struct Continuity<S> {
    segmenter: S,
    shape: ChunkShape,
    from: u64,
    audio: Vec<f32>,
}

impl<S: Segmenter> Continuity<S> {
    /// The first sample pushed sits at `from`.
    pub(super) fn new(segmenter: S, from: u64) -> Result<Self, SegmentationError> {
        let shape = segmenter.shape();
        if shape.frame_shift == 0
            || shape.frame_size < shape.frame_shift
            || shape.samples < shape.frame_size
            || !(1..=Activity::MAX_SPEAKERS).contains(&shape.speakers)
        {
            return Err(invalid("invalid segmentation geometry"));
        }
        Ok(Self {
            segmenter,
            shape,
            from,
            audio: Vec::new(),
        })
    }

    pub(super) fn restart(&mut self, from: u64) {
        self.from = from;
        self.audio.clear();
    }

    pub(super) fn push(&mut self, from: u64, audio: &[f32]) -> Result<(), SegmentationError> {
        if self.from.checked_add(self.audio.len() as u64) != Some(from)
            || from.checked_add(audio.len() as u64).is_none()
            || audio.iter().any(|sample| !sample.is_finite())
        {
            return Err(invalid("discontinuous or invalid voice audio"));
        }
        self.audio.extend_from_slice(audio);
        let excess = self.audio.len().saturating_sub(self.shape.samples);
        self.audio.drain(..excess);
        self.from = self
            .from
            .checked_add(excess as u64)
            .ok_or_else(|| invalid("voice audio position overflow"))?;
        Ok(())
    }

    pub(super) fn audio(&self, span: &Range<u64>) -> Result<&[f32], SegmentationError> {
        let start = span.start.checked_sub(self.from);
        let end = span.end.checked_sub(self.from);
        match (start, end) {
            (Some(start), Some(end)) if start <= end && end <= self.audio.len() as u64 => {
                Ok(&self.audio[start as usize..end as usize])
            }
            _ => Err(invalid("voice evidence lies outside retained audio")),
        }
    }

    fn segment_through(&mut self, through: usize) -> Result<Vec<Activity>, SegmentationError> {
        let mut input = self.audio[..through].to_vec();
        input.resize(self.shape.samples, 0.0);
        let frames = self.segmenter.segment(&input)?;
        let expected = (self.shape.samples - self.shape.frame_size) / self.shape.frame_shift + 1;
        if frames.len() != expected
            || frames.iter().any(|frame| {
                (self.shape.speakers..Activity::MAX_SPEAKERS).any(|local| frame.speaks(local))
            })
        {
            return Err(invalid("segmentation returned an invalid activity grid"));
        }
        Ok(frames)
    }

    pub(super) fn verify(
        &mut self,
        anchor: Option<&Range<u64>>,
        candidate: &Range<u64>,
        fresh_samples: usize,
    ) -> Result<Evidence, SegmentationError> {
        if candidate.start >= candidate.end
            || anchor.is_some_and(|anchor| anchor.start >= anchor.end)
        {
            return Err(invalid("empty or reversed voice evidence"));
        }
        let observed = self.audio(candidate)?;
        if observed.is_empty() || anchor.is_some_and(|anchor| anchor.end > candidate.end) {
            return Err(invalid("voice evidence is out of order"));
        }
        let through = (candidate.end - self.from) as usize;
        let frames = self.segment_through(through)?;
        let activity = ChunkActivity {
            from: self.from,
            through: candidate.end,
            shape: self.shape,
            frames: &frames,
        };
        let retained_anchor = anchor.filter(|anchor| self.audio(anchor).is_ok());
        let current = activity.single(candidate);
        let Some(anchor) = retained_anchor else {
            return Ok(current
                .and_then(|_| {
                    activity
                        .fresh(candidate)
                        .filter(|range| range.end - range.start >= fresh_samples as u64)
                })
                .map_or(Evidence::Unresolved, Evidence::Reassess));
        };
        if current.is_some() {
            let reassess = anchor.start..candidate.end;
            if activity.single(&reassess).is_some() {
                return Ok(Evidence::Reassess(reassess));
            }
        }
        let Some((previous, exclusive)) = activity.latest_exclusive(anchor) else {
            return Ok(Evidence::Unresolved);
        };
        if exclusive.end > candidate.start {
            return Ok(Evidence::Unresolved);
        }
        let replaced = match current {
            Some(current) if current != previous => candidate.clone(),
            Some(_) => return Ok(Evidence::Unresolved),
            None => {
                let Some(onset) = activity.new_speaker_onset(candidate, previous) else {
                    return Ok(Evidence::Unresolved);
                };
                onset..candidate.end
            }
        };
        Ok(Evidence::Replaced {
            anchor: exclusive,
            candidate: replaced,
        })
    }

    pub(super) fn overlap(
        &mut self,
        anchor: &Range<u64>,
        window: &Range<u64>,
        min_handoff_samples: u64,
    ) -> Result<Option<Handoff>, SegmentationError> {
        if anchor.start >= anchor.end || window.start >= window.end || anchor.end > window.end {
            return Err(invalid("empty or reversed voice evidence"));
        }
        if self.audio(anchor).is_err() || self.audio(window).is_err() {
            return Ok(None);
        }
        let through = (window.end - self.from) as usize;
        let frames = self.segment_through(through)?;
        let activity = ChunkActivity {
            from: self.from,
            through: window.end,
            shape: self.shape,
            frames: &frames,
        };
        let Some((owner_local, exclusive)) = activity.latest_exclusive(anchor) else {
            return Ok(None);
        };
        let scan = exclusive.end..window.end;
        let scanned: Vec<_> = activity.within(&scan).collect();
        let other_speaks = |frame: Activity| {
            (0..self.shape.speakers).any(|local| local != owner_local && frame.speaks(local))
        };
        let mut saw_overlap = false;
        let mut last_voiced_end = exclusive.end;
        for (support, frame) in &scanned {
            if frame.voices() == 0 {
                continue;
            }
            last_voiced_end = support.end;
            if frame.speaks(owner_local) && other_speaks(*frame) {
                saw_overlap = true;
            }
        }
        if !saw_overlap {
            return Ok(None);
        }
        // Maximum-balance suffix finds the handoff without a single glitch frame resetting it.
        let mut balance: i64 = 0;
        let mut best_balance: i64 = 0;
        let mut best_idx: Option<usize> = None;
        for (idx, (_, frame)) in scanned.iter().enumerate().rev() {
            if frame.voices() == 0 {
                continue;
            }
            if frame.speaks(owner_local) {
                balance -= 1;
            } else if other_speaks(*frame) {
                balance += 1;
                if balance > best_balance {
                    best_balance = balance;
                    best_idx = Some(idx);
                }
            }
        }
        let tail_from = last_voiced_end.saturating_sub(min_handoff_samples.max(1));
        let tail_has_overlap = scanned.iter().any(|(support, frame)| {
            support.end > tail_from && frame.speaks(owner_local) && other_speaks(*frame)
        });
        let Some(split_idx) = best_idx else {
            // Suppress voiceprint splits only while overlap continues at the tail.
            // If only one slot stays active, the segmenter may have merged speakers.
            return Ok(tail_has_overlap.then_some(Handoff::Continuing));
        };
        let owner_end = scanned[..split_idx]
            .iter()
            .rev()
            .find(|(_, frame)| frame.speaks(owner_local))
            .map_or(exclusive.end, |(support, _)| support.end);
        if last_voiced_end.saturating_sub(owner_end) < min_handoff_samples {
            Ok(tail_has_overlap.then_some(Handoff::Continuing))
        } else {
            Ok(Some(Handoff::EndedAt(owner_end)))
        }
    }
}

struct ChunkActivity<'a> {
    from: u64,
    through: u64,
    shape: ChunkShape,
    frames: &'a [Activity],
}

impl ChunkActivity<'_> {
    fn within(&self, span: &Range<u64>) -> impl Iterator<Item = (Range<u64>, Activity)> + '_ {
        let span = span.clone();
        self.frames
            .iter()
            .copied()
            .enumerate()
            .filter_map(move |(index, activity)| {
                let start = self.from + (index * self.shape.frame_shift) as u64;
                let end = start + self.shape.frame_size as u64;
                (start >= span.start && end <= span.end && end <= self.through)
                    .then_some((start..end, activity))
            })
    }

    fn single(&self, span: &Range<u64>) -> Option<usize> {
        let mut heard = None;
        for (_, activity) in self.within(span) {
            if activity.voices() == 0 {
                continue;
            }
            if activity.voices() != 1 {
                return None;
            }
            let local = (0..self.shape.speakers).find(|local| activity.speaks(*local))?;
            if heard.is_some_and(|heard| heard != local) {
                return None;
            }
            heard = Some(local);
        }
        heard
    }

    fn fresh(&self, candidate: &Range<u64>) -> Option<Range<u64>> {
        let current = self.single(candidate)?;
        let mut start = candidate.start;
        let frames: Vec<_> = self.within(&(self.from..candidate.end)).collect();
        for (support, activity) in frames.into_iter().rev() {
            if activity.voices() > 0 && (activity.voices() != 1 || !activity.speaks(current)) {
                break;
            }
            start = support.start;
        }
        Some(start..candidate.end)
    }

    fn latest_exclusive(&self, span: &Range<u64>) -> Option<(usize, Range<u64>)> {
        let mut latest: Option<(usize, Range<u64>)> = None;
        let mut interrupted = false;
        for (support, activity) in self.within(span) {
            if activity.voices() == 0 {
                continue;
            }
            if activity.voices() != 1 {
                interrupted = true;
                continue;
            }
            let local = (0..self.shape.speakers).find(|local| activity.speaks(*local))?;
            match &mut latest {
                Some((previous, run)) if *previous == local && !interrupted => {
                    run.end = support.end;
                }
                _ => latest = Some((local, support)),
            }
            interrupted = false;
        }
        latest
    }

    fn new_speaker_onset(&self, span: &Range<u64>, previous: usize) -> Option<u64> {
        let mut voiced = 0usize;
        let mut counts = [0usize; Activity::MAX_SPEAKERS];
        let mut first_start = [None; Activity::MAX_SPEAKERS];
        for (support, activity) in self.within(span) {
            if activity.voices() == 0 {
                continue;
            }
            voiced += 1;
            for local in 0..self.shape.speakers {
                if local != previous && activity.speaks(local) {
                    counts[local] += 1;
                    first_start[local].get_or_insert(support.start);
                }
            }
        }
        if voiced == 0 {
            return None;
        }
        let mut best: Option<(usize, usize)> = None;
        let mut tied = false;
        for (local, &count) in counts.iter().enumerate().take(self.shape.speakers) {
            if count == 0 {
                continue;
            }
            match best {
                None => best = Some((local, count)),
                Some((_, best_count)) if count > best_count => {
                    best = Some((local, count));
                    tied = false;
                }
                Some((_, best_count)) if count == best_count => {
                    tied = true;
                }
                _ => {}
            }
        }
        let (local, count) = best?;
        if tied || count * 2 <= voiced {
            return None;
        }
        first_start[local]
    }
}

fn invalid(reason: &str) -> SegmentationError {
    SegmentationError::Inference {
        backend: "speaker continuity",
        source: BackendError::Unusable(reason.into()),
    }
}

#[cfg(any(test, feature = "test-util"))]
pub struct LevelSegmenter;

#[cfg(any(test, feature = "test-util"))]
impl Segmenter for LevelSegmenter {
    fn shape(&self) -> ChunkShape {
        ChunkShape {
            samples: 160_000,
            frame_shift: 160,
            frame_size: 160,
            speakers: 2,
        }
    }

    fn segment(&mut self, audio: &[f32]) -> Result<Vec<Activity>, SegmentationError> {
        Ok(audio
            .chunks_exact(160)
            .map(|frame| {
                let mut active = Activity::SILENT;
                if frame.iter().any(|sample| *sample >= 0.4) {
                    active = active.speaking(0);
                }
                if frame.iter().any(|sample| (0.1..0.4).contains(sample)) {
                    active = active.speaking(1);
                }
                active
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed {
        shape: ChunkShape,
        frames: Vec<Activity>,
    }

    impl Segmenter for Fixed {
        fn shape(&self) -> ChunkShape {
            self.shape
        }
        fn segment(&mut self, input: &[f32]) -> Result<Vec<Activity>, SegmentationError> {
            assert_eq!(input.len(), self.shape.samples);
            Ok(self.frames.clone())
        }
    }

    fn fixture(voices: &[&[usize]]) -> Continuity<Fixed> {
        let shape = ChunkShape {
            samples: voices.len() * 10,
            frame_shift: 10,
            frame_size: 10,
            speakers: 3,
        };
        let frames = voices
            .iter()
            .map(|voices| {
                voices
                    .iter()
                    .fold(Activity::SILENT, |active, local| active.speaking(*local))
            })
            .collect();
        let mut continuity = Continuity::new(Fixed { shape, frames }, 0).unwrap();
        continuity.push(0, &vec![0.2; shape.samples]).unwrap();
        continuity
    }

    #[test]
    fn continued_identity_uses_all_contiguous_evidence() {
        let mut continuity = fixture(&[&[0], &[0], &[], &[0], &[0], &[0]]);
        assert!(
            matches!(continuity.verify(Some(&(0..20)), &(40..60), 30).unwrap(), Evidence::Reassess(range) if range == (0..60))
        );
    }

    #[test]
    fn equal_endpoint_voices_do_not_hide_an_intervening_voice() {
        for middle in [&[1][..], &[0, 1][..]] {
            let mut continuity = fixture(&[&[0], &[0], middle, &[0], &[0], &[0]]);
            assert!(matches!(
                continuity.verify(Some(&(0..20)), &(40..60), 30).unwrap(),
                Evidence::Unresolved
            ));
        }
    }

    #[test]
    fn local_permutations_preserve_a_real_replacement() {
        for (previous, current) in [(0, 1), (1, 0), (2, 1), (1, 2)] {
            let mut continuity = fixture(&[
                &[previous],
                &[previous],
                &[],
                &[current],
                &[current],
                &[current],
            ]);
            assert!(
                matches!(continuity.verify(Some(&(0..20)), &(40..60), 30).unwrap(), Evidence::Replaced { anchor, candidate } if anchor == (0..20) && candidate == (40..60))
            );
        }
    }

    #[test]
    fn mixed_anchor_uses_its_latest_exclusive_contiguous_run() {
        let mixed_head: &[&[usize]] = &[&[0, 1], &[0], &[0], &[1], &[1], &[1]];
        let overlap_tail: &[&[usize]] = &[&[0], &[0], &[0, 1], &[1], &[1], &[1]];
        let never_exclusive: &[&[usize]] = &[&[0, 1], &[0, 1], &[0, 1], &[1], &[1], &[1]];
        for (voices, expected) in [
            (mixed_head, Some(10..30)),
            (overlap_tail, Some(0..20)),
            (never_exclusive, None),
        ] {
            let mut continuity = fixture(voices);
            match expected {
                Some(expected) => assert!(
                    matches!(continuity.verify(Some(&(0..30)), &(40..60), 30).unwrap(), Evidence::Replaced { anchor, candidate } if anchor == expected && candidate == (40..60))
                ),
                None => assert!(matches!(
                    continuity.verify(Some(&(0..30)), &(40..60), 30).unwrap(),
                    Evidence::Unresolved
                )),
            }
        }
    }

    #[test]
    fn expired_anchor_requires_fresh_homogeneous_evidence() {
        let mut continuity = fixture(&[&[0], &[0], &[0], &[0], &[0], &[0]]);
        continuity.restart(100);
        continuity.push(100, &[0.2; 60]).unwrap();
        assert!(
            matches!(continuity.verify(Some(&(0..20)), &(140..160), 60).unwrap(), Evidence::Reassess(range) if range == (100..160))
        );
        assert!(matches!(
            continuity.verify(Some(&(0..20)), &(140..160), 61).unwrap(),
            Evidence::Unresolved
        ));
    }

    #[test]
    fn a_candidate_past_the_retained_audio_is_an_error() {
        let mut continuity = fixture(&[&[0], &[0], &[1], &[1], &[1], &[1]]);

        assert!(continuity.verify(Some(&(0..20)), &(50..70), 30).is_err());
    }

    #[test]
    fn a_candidate_shorter_than_a_frame_is_unresolved() {
        let mut continuity = fixture(&[&[0], &[0], &[1], &[1], &[1], &[1]]);

        assert!(matches!(
            continuity.verify(Some(&(0..20)), &(20..25), 30).unwrap(),
            Evidence::Unresolved
        ));
    }

    #[test]
    fn history_is_bounded_and_uses_absolute_origins() {
        let mut continuity = fixture(&[&[0], &[0], &[0], &[0], &[0], &[0]]);
        continuity.restart(100);
        continuity.push(100, &[0.2; 40]).unwrap();
        continuity.push(140, &[0.2; 40]).unwrap();
        assert_eq!(continuity.audio.len(), 60);
        assert_eq!(continuity.from, 120);
        assert!(continuity.audio(&(100..140)).is_err());
    }

    #[test]
    fn a_zero_frame_shift_is_refused() {
        let shape = ChunkShape {
            samples: 60,
            frame_shift: 0,
            frame_size: 10,
            speakers: 3,
        };

        let continuity = Continuity::new(
            Fixed {
                shape,
                frames: vec![],
            },
            0,
        );

        assert!(continuity.is_err());
    }

    #[test]
    fn audio_with_a_gap_or_a_nan_is_refused() {
        let mut continuity = fixture(&[&[0], &[0], &[0], &[0], &[0], &[0]]);

        assert!(continuity.push(61, &[0.2]).is_err());
        assert!(continuity.push(60, &[f32::NAN]).is_err());
    }

    #[test]
    fn a_grid_of_the_wrong_length_is_refused() {
        let shape = ChunkShape {
            samples: 60,
            frame_shift: 10,
            frame_size: 10,
            speakers: 3,
        };
        let mut malformed = Continuity::new(
            Fixed {
                shape,
                frames: Vec::new(),
            },
            0,
        )
        .unwrap();
        malformed.push(0, &[0.2; 60]).unwrap();

        assert!(malformed.verify(Some(&(0..20)), &(40..60), 30).is_err());
    }

    #[test]
    fn new_speaker_overlapping_anchor_voice_confirms_replacement() {
        let continuing: &[&[usize]] = &[&[0], &[0], &[0, 1], &[0, 1], &[0, 1]];
        let trims_leading_old: &[&[usize]] = &[&[0], &[0], &[0], &[0, 1], &[1], &[1]];
        let single_glitch: &[&[usize]] = &[&[0], &[0], &[0], &[0, 1], &[0], &[0]];
        for (voices, candidate, expected) in [
            (continuing, 20..50, Some(20..50)),
            (trims_leading_old, 20..60, Some(30..60)),
            (single_glitch, 20..60, None),
        ] {
            let mut continuity = fixture(voices);
            let evidence = continuity.verify(Some(&(0..20)), &candidate, 30).unwrap();
            match expected {
                Some(expected) => assert!(
                    matches!(evidence, Evidence::Replaced { anchor, candidate } if anchor == (0..20) && candidate == expected)
                ),
                None => assert!(matches!(evidence, Evidence::Unresolved)),
            }
        }
    }

    #[test]
    fn overlap_holds_while_anchored_speaker_continues_and_splits_at_handoff() {
        let ongoing: &[&[usize]] = &[&[0], &[0], &[0, 1], &[0, 1], &[0, 1]];
        let handed_off: &[&[usize]] = &[&[0], &[0], &[0, 1], &[0, 1], &[1], &[1]];
        let with_stray_glitch: &[&[usize]] = &[&[0], &[0], &[0, 1], &[1], &[1], &[0], &[1], &[1]];
        let merged_single_voice: &[&[usize]] = &[&[0], &[0], &[0], &[0], &[0]];
        let unoverlapped_tail: &[&[usize]] = &[&[0], &[0], &[0, 1], &[0], &[0]];
        let pre_exclusive_other: &[&[usize]] = &[&[0], &[1], &[1], &[0], &[0], &[0]];
        for (voices, anchor, window, expected) in [
            (ongoing, 0..20, 10..50, Some(Handoff::Continuing)),
            (handed_off, 0..20, 10..60, Some(Handoff::EndedAt(40))),
            (with_stray_glitch, 0..20, 10..80, Some(Handoff::EndedAt(30))),
            (merged_single_voice, 0..20, 10..50, None),
            (unoverlapped_tail, 0..20, 10..50, None),
            (pre_exclusive_other, 0..40, 0..60, None),
        ] {
            let mut continuity = fixture(voices);
            assert_eq!(continuity.overlap(&anchor, &window, 10).unwrap(), expected);
        }
    }
}
