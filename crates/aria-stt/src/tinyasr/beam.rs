//! Beam search over a transducer's frames. Every kept text writes one token or
//! none and moves on by as many frames as that lasts. Texts wait on different
//! frames, and the likeliest [`WIDTH`] on each frame stay.

use std::collections::{HashMap, VecDeque};

use super::graphs::{BLANK, NO_TOKEN};

/// Against greedy search, 4 texts cut character errors from 2.1% to 1.9% on 369
/// development clips of read speech. 8 texts cut no more.
const WIDTH: usize = 4;

/// A token the search wrote: its place in the joiner's output, and the encoder
/// frame it was written on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Written {
    pub(super) output: usize,
    pub(super) frame: usize,
}

/// One text the search has considered, as its last token and the text before.
struct Node {
    before: usize,
    output: usize,
    context: Box<[i64]>,
    length: usize,
}

/// The frame of a path's last token, and the entry for the token before.
struct Mark {
    before: usize,
    frame: usize,
}

struct Path {
    node: usize,
    /// Kept apart from the text, which paths can write on different frames.
    mark: usize,
    score: f32,
    /// The score of the likeliest single way to write it, which `mark` times.
    single: f32,
}

struct Step {
    path: usize,
    output: usize,
    ahead: usize,
    score: f32,
}

/// A frame whose scores name no likeliest token.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct UnusableScores;

pub(super) struct Beam {
    /// The first is the empty text. Two ways to write one text share a node.
    nodes: Vec<Node>,
    longer: HashMap<(usize, usize), usize>,
    /// The first belongs to the empty text.
    marks: Vec<Mark>,
    frame: usize,
    /// The paths waiting on this frame, then on each one after it. Never empty.
    waiting: VecDeque<Vec<Path>>,
}

impl Beam {
    /// `context` is how many tokens the decoder reads. Training opened every
    /// utterance on no tokens and then blank.
    pub(super) fn new(context: usize) -> Self {
        let mut opening = vec![NO_TOKEN; context].into_boxed_slice();
        if let Some(last) = opening.last_mut() {
            *last = BLANK;
        }
        Self {
            nodes: vec![Node {
                before: 0,
                output: 0,
                context: opening,
                length: 0,
            }],
            longer: HashMap::new(),
            marks: vec![Mark {
                before: 0,
                frame: 0,
            }],
            frame: 0,
            waiting: VecDeque::from([vec![Path {
                node: 0,
                mark: 0,
                score: 0.0,
                single: 0.0,
            }]]),
        }
    }

    /// What the decoder reads for each text waiting on this frame, in the order
    /// `advance` wants their scores.
    pub(super) fn contexts(&self) -> impl Iterator<Item = &[i64]> {
        let waiting = self.waiting[0].iter();
        waiting.map(|path| &*self.nodes[path.node].context)
    }

    /// Takes raw scores for each text waiting on this frame: `ids.len()` for its
    /// tokens, and one per duration from zero frames up. A token that lasts zero
    /// frames leaves its text waiting on this one.
    pub(super) fn advance(
        &mut self,
        scores: &[f32],
        durations: &[f32],
        ids: &[i64],
    ) -> Result<(), UnusableScores> {
        let paths = std::mem::take(&mut self.waiting[0]);
        let lengths = durations.len() / paths.len();
        let mut steps: Vec<Step> = Vec::with_capacity(WIDTH + 1);
        for (at, scores) in scores.chunks_exact(ids.len()).enumerate() {
            let base = paths[at].score - log_sum(scores);
            if !base.is_finite() {
                return Err(UnusableScores);
            }
            let durations = &durations[at * lengths..][..lengths];
            let after_token = moves(durations, 0)?;
            // A blank that stayed on its frame would never end.
            let after_blank = moves(durations, 1)?;
            for (output, score) in scores.iter().enumerate() {
                let moves = match ids[output] {
                    BLANK => &after_blank,
                    _ => &after_token,
                };
                for (ahead, likelihood) in moves {
                    let score = base + score + likelihood;
                    let full = steps.len() == WIDTH && score <= steps[WIDTH - 1].score;
                    if full || score == f32::NEG_INFINITY {
                        continue;
                    }
                    let place = steps.partition_point(|step| step.score >= score);
                    steps.insert(
                        place,
                        Step {
                            path: at,
                            output,
                            ahead: *ahead,
                            score,
                        },
                    );
                    steps.truncate(WIDTH);
                }
            }
        }
        for step in steps {
            let Path {
                node,
                mark,
                score,
                single,
            } = paths[step.path];
            let (node, mark) = match ids[step.output] {
                BLANK => (node, mark),
                id => {
                    self.marks.push(Mark {
                        before: mark,
                        frame: self.frame,
                    });
                    (self.write(node, step.output, id), self.marks.len() - 1)
                }
            };
            if self.waiting.len() <= step.ahead {
                self.waiting.resize_with(step.ahead + 1, Vec::new);
            }
            keep(
                &mut self.waiting[step.ahead],
                Path {
                    node,
                    mark,
                    score: step.score,
                    single: single + step.score - score,
                },
            );
        }
        Ok(())
    }

    /// Moves on to the next frame, along with any text still waiting on this one.
    pub(super) fn next_frame(&mut self) {
        let left = self.waiting.pop_front().unwrap_or_default();
        if self.waiting.is_empty() {
            self.waiting.push_back(Vec::new());
        }
        for path in left {
            keep(&mut self.waiting[0], path);
        }
        self.frame += 1;
    }

    fn write(&mut self, before: usize, output: usize, id: i64) -> usize {
        *self.longer.entry((before, output)).or_insert_with(|| {
            let mut context = self.nodes[before].context.clone();
            context.rotate_left(1);
            if let Some(last) = context.last_mut() {
                *last = id;
            }
            self.nodes.push(Node {
                before,
                output,
                context,
                length: self.nodes[before].length + 1,
            });
            self.nodes.len() - 1
        })
    }

    /// The likeliest text for its length, since each token costs likelihood. The
    /// opening context counts too, or a faint token would beat a long silence.
    pub(super) fn best(self) -> Vec<Written> {
        // The audio has ended, so the frame a text waits on no longer matters.
        let mut paths = Vec::new();
        for path in self.waiting.into_iter().flatten() {
            add(&mut paths, path);
        }
        let per_token = |path: &Path| {
            let node = &self.nodes[path.node];
            path.score / (node.length + node.context.len()) as f32
        };
        let best = paths
            .iter()
            .max_by(|a, b| per_token(a).total_cmp(&per_token(b)));
        let (mut at, mut mark) = best.map_or((0, 0), |path| (path.node, path.mark));
        let mut written = Vec::with_capacity(self.nodes[at].length);
        while at != 0 {
            let (node, timed) = (&self.nodes[at], &self.marks[mark]);
            written.push(Written {
                output: node.output,
                frame: timed.frame,
            });
            (at, mark) = (node.before, timed.before);
        }
        written.reverse();
        written
    }
}

/// Adds a path to those waiting on one frame, which holds the likeliest.
fn keep(paths: &mut Vec<Path>, new: Path) {
    add(paths, new);
    if paths.len() > WIDTH {
        let weakest = (0..paths.len()).min_by(|&a, &b| paths[a].score.total_cmp(&paths[b].score));
        paths.swap_remove(weakest.unwrap_or(WIDTH));
    }
}

/// Two paths that wrote the same text add up, timed by its likeliest single way.
fn add(paths: &mut Vec<Path>, new: Path) {
    if let Some(path) = paths.iter_mut().find(|path| path.node == new.node) {
        if new.single > path.single {
            path.mark = new.mark;
            path.single = new.single;
        }
        path.score = log_sum(&[path.score, new.score]);
        return;
    }
    paths.push(new);
}

/// How likely each duration is, among those of at least `shortest` frames.
fn moves(durations: &[f32], shortest: usize) -> Result<Vec<(usize, f32)>, UnusableScores> {
    let allowed = durations.get(shortest..).unwrap_or_default();
    let sum = log_sum(allowed);
    if !sum.is_finite() {
        return Err(UnusableScores);
    }
    let likelihoods = allowed.iter().map(|score| score - sum);
    Ok((shortest..).zip(likelihoods).collect())
}

fn log_sum(scores: &[f32]) -> f32 {
    let top = scores.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    top + scores
        .iter()
        .map(|score| (score - top).exp())
        .sum::<f32>()
        .ln()
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDS: [i64; 3] = [0, 7, 9];

    /// Raw scores for each kept text, picked by the token it last read. Every
    /// choice lasts one frame.
    fn decode(frames: &[&dyn Fn(i64) -> [f32; 3]]) -> Vec<Written> {
        let mut beam = Beam::new(2);
        for probabilities in frames {
            let scores: Vec<f32> = beam
                .contexts()
                .flat_map(|context| probabilities(context[1]).map(f32::ln))
                .collect();
            let durations = [f32::NEG_INFINITY, 0.0].repeat(scores.len() / IDS.len());
            beam.advance(&scores, &durations, &IDS).unwrap();
            beam.next_frame();
        }
        beam.best()
    }

    #[test]
    fn a_weaker_first_token_wins_once_the_next_frame_backs_it() {
        let written = decode(&[&|_| [0.02, 0.5, 0.48], &|last| match last {
            9 => [0.02, 0.97, 0.01],
            _ => [0.4, 0.3, 0.3],
        }]);

        let expected = [(2, 0), (1, 1)].map(|(output, frame)| Written { output, frame });
        assert_eq!(written, expected);
    }

    #[test]
    fn two_ways_to_write_one_text_add_up() {
        // "7" is written on either frame. Each way alone loses to "9".
        let written = decode(&[&|_| [0.3, 0.3, 0.4], &|last| match last {
            0 => [0.01, 0.98, 0.01],
            _ => [0.98, 0.01, 0.01],
        }]);

        assert_eq!(written.iter().map(|it| it.output).collect::<Vec<_>>(), [1]);
    }

    #[test]
    fn the_first_frame_reads_what_training_opened_on() {
        assert_eq!(Beam::new(2).contexts().collect::<Vec<_>>(), [[-1, 0]]);
        assert_eq!(
            Beam::new(4).contexts().collect::<Vec<_>>(),
            [[-1, -1, -1, 0]]
        );
    }

    #[test]
    fn a_token_is_timed_where_it_was_likeliest() {
        let written = decode(&[&|_| [0.9, 0.08, 0.02], &|last| match last {
            0 => [0.01, 0.98, 0.01],
            _ => [0.98, 0.01, 0.01],
        }]);

        assert_eq!(
            written,
            [Written {
                output: 1,
                frame: 1
            }]
        );
    }

    #[test]
    fn two_merged_ways_do_not_outweigh_a_likelier_third() {
        // "7" is written on frames 0, 1 and 2, at 0.3, 0.3 and 0.4.
        let after = |chances: [f32; 3]| {
            move |last| match last {
                0 => chances,
                _ => [1.0, 0.0, 0.0],
            }
        };
        let written = decode(&[
            &after([0.7, 0.3, 0.0]),
            &after([4.0 / 7.0, 3.0 / 7.0, 0.0]),
            &after([0.0, 1.0, 0.0]),
        ]);

        assert_eq!(
            written,
            [Written {
                output: 1,
                frame: 2
            }]
        );
    }

    /// The likeliest token on each frame the search visits, and its duration.
    fn paced(frames: usize, choose: impl Fn(usize, i64) -> (usize, usize)) -> Vec<Written> {
        let likely = |at: usize| move |place: usize| if place == at { 10.0 } else { 0.0 };
        let mut beam = Beam::new(2);
        for frame in 0..frames {
            for _ in 0..3 {
                let chosen: Vec<_> = beam.contexts().map(|it| choose(frame, it[1])).collect();
                if chosen.is_empty() {
                    break;
                }
                let each = |pick: fn(&(usize, usize)) -> usize| -> Vec<f32> {
                    let rows = chosen.iter().map(pick);
                    rows.flat_map(|at| [0, 1, 2].map(likely(at))).collect()
                };
                beam.advance(&each(|it| it.0), &each(|it| it.1), &IDS)
                    .unwrap();
            }
            beam.next_frame();
        }
        beam.best()
    }

    #[test]
    fn a_duration_skips_the_frames_it_covers() {
        // Frame 1 would write "9", but "7" lasts two frames.
        let written = paced(3, |frame, _| [(1, 2), (2, 1), (0, 1)][frame]);

        assert_eq!(
            written,
            [Written {
                output: 1,
                frame: 0
            }]
        );
    }

    #[test]
    fn a_token_that_lasts_no_frames_leaves_room_for_another_on_its_frame() {
        let written = paced(2, |frame, last| match (frame, last) {
            (0, 0) => (1, 0),
            (0, 7) => (2, 1),
            _ => (0, 1),
        });

        let expected = [(1, 0), (2, 0)].map(|(output, frame)| Written { output, frame });
        assert_eq!(written, expected);
    }

    #[test]
    fn a_blank_moves_on_even_when_the_model_scores_it_no_frames() {
        assert!(paced(4, |_, _| (0, 0)).is_empty());
    }

    #[test]
    fn the_likeliest_text_for_its_length_wins_from_any_frame() {
        let mut beam = Beam::new(2);
        let mut text = |outputs: &[usize]| {
            let write = |before, &output: &usize| beam.write(before, output, IDS[output]);
            outputs.iter().fold(0, write)
        };
        let long = text(&[2; 8]);
        let short =
            [[1, 1], [1, 2], [2, 1], [2, 2]].map(|ends| text(&[&[1, 1], &ends[..]].concat()));
        let path = |node, score| Path {
            node,
            mark: 0,
            score,
            single: score,
        };
        beam.waiting = VecDeque::from([
            vec![path(long, -4.5)],
            short.map(|node| path(node, -4.0)).into(),
        ]);

        assert_eq!(beam.best().len(), 8);
    }

    #[test]
    fn scores_that_are_not_numbers_are_refused() {
        let refused = |scores: [f32; 3], durations: &[f32]| {
            assert_eq!(
                Beam::new(2).advance(&scores, durations, &IDS),
                Err(UnusableScores)
            );
        };
        for bad in [f32::NAN, f32::INFINITY] {
            refused([0.0, bad, 0.0], &[0.0; 2]);
            refused([0.0; 3], &[0.0, bad]);
        }
        refused([f32::NEG_INFINITY; 3], &[0.0; 2]);
    }

    #[test]
    fn an_impossible_token_is_never_written() {
        let written = decode(&[&|_| [0.0, 1.0, 0.0], &|_| [1.0, 0.0, 0.0]]);

        assert_eq!(written.iter().map(|it| it.output).collect::<Vec<_>>(), [1]);
    }

    #[test]
    fn silence_writes_nothing() {
        let silence: &dyn Fn(i64) -> [f32; 3] = &|_| [0.98, 0.01, 0.01];
        assert!(decode(&[silence; 50]).is_empty());
    }
}
