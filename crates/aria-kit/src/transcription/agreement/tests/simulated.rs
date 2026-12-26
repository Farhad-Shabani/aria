use super::*;
use crate::audio::PCM_SCALE;

/// Xorshift64. Just enough randomness to vary speech; a failing
/// assert names its seed, so any run replays exactly.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // Nonzero (xorshift's fixed point) and injective, so every
        // seed the tests sweep is distinct speech.
        Self(seed + 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// Word `index` is one stride at amplitude `BASE + STEP * index`, so
/// the audio alone names it. The quietest word carries
/// (8000/8640)² ≈ 0.86 of the loudest frame's power, far above
/// TRIM_QUIET_FRACTION, so no word reads as a pause.
const BASE_AMPLITUDE: i16 = 8_000;
const AMPLITUDE_STEP: i16 = 8;

fn word_name(index: usize) -> String {
    format!("w{index}")
}

/// What one seed says: 40–79 words, each followed by a ~10% chance
/// of 500–800 ms of silence — long enough for the 13-frame quiet
/// rule, so quiet trims and cap cuts both occur — and a ~10% chance
/// of being said again after a beat, so a repeated word is an
/// ordinary word. With `phrases`, the last `CARRIED_WORDS` words are
/// also said again with a ~5% chance, so a repeated phrase is too.
struct Speech {
    batches: Vec<Vec<i16>>,
    /// The name of every word said, in order.
    names: Vec<usize>,
}

impl Speech {
    fn random(rng: &mut Rng, phrases: bool) -> Self {
        let distinct = 40 + rng.below(40) as usize;
        let mut batches = Vec::new();
        let mut names = Vec::new();
        for name in 0..distinct {
            batches.push(word_batch(name));
            names.push(name);
            if rng.chance(10) {
                batches.push(quiet_batch());
                batches.push(word_batch(name));
                names.push(name);
            }
            if phrases && names.len() >= CARRIED_WORDS && rng.chance(5) {
                let phrase = names[names.len() - CARRIED_WORDS..].to_vec();
                for (index, &said) in phrase.iter().enumerate() {
                    // Without the pause, a word said twice reads as
                    // one long word.
                    if index > 0 && phrase[index - 1] == said {
                        batches.push(quiet_batch());
                    }
                    batches.push(word_batch(said));
                }
                names.extend(phrase);
            }
            if rng.chance(10) {
                for _ in 0..5 + rng.below(4) {
                    batches.push(quiet_batch());
                }
            }
        }
        // The speaker stops, so the last word's end is heard too.
        batches.push(quiet_batch());
        Self { batches, names }
    }
}

/// Two strides, so a run of words is said at five a second: as fast
/// as speech gets, but no faster.
fn word_batch(name: usize) -> Vec<i16> {
    vec![BASE_AMPLITUDE + AMPLITUDE_STEP * name as i16; 2 * STRIDE]
}

/// An honest decode of one window: every run of one constant nonzero
/// amplitude at least half a stride long, ending before the window
/// does, is a word, and the amplitude names it. i16 through PCM_SCALE
/// is exact in f32, so equality scanning is safe.
struct Heard {
    words: Vec<String>,
    timings: Vec<TimedWord>,
}

impl Heard {
    fn from_window(window: &[f32]) -> Self {
        let mut words = Vec::new();
        let mut timings = Vec::new();
        let mut start = 0;
        while start < window.len() {
            let value = window[start];
            let mut end = start + 1;
            while end < window.len() && window[end] == value {
                end += 1;
            }
            // A word still running at the window's edge is held
            // back, as a real model holds a word until it hears
            // the end of it.
            if value != 0.0 && end - start >= STRIDE / 2 && end < window.len() {
                let amplitude = (value * PCM_SCALE) as i16;
                let index = (amplitude - BASE_AMPLITUDE) / AMPLITUDE_STEP;
                words.push(word_name(index as usize));
                let rate = CANONICAL_SAMPLE_RATE as f32;
                timings.push(TimedWord {
                    start: start as f32 / rate,
                    end: end as f32 / rate,
                });
            }
            start = end;
        }
        Self { words, timings }
    }

    /// The decode as a backend would answer it, with its timings or
    /// without: parakeet times its words, moonshine does not.
    fn into_hypothesis(self, timed: bool) -> Hypothesis {
        if timed {
            Hypothesis::with_words(self.words.join(" "), self.timings)
        } else {
            Hypothesis::new(self.words.join(" "))
        }
    }
}

/// One way a decode goes wrong. At most one per decode, so the loss
/// accounting stays trivial.
#[derive(Clone, Copy, PartialEq)]
enum Corruption {
    /// The model dropped the window.
    Empty,
    /// The last one to three words are missing.
    Short,
    /// The last one or two words are junk.
    Unstable,
    /// One word in the first half is junk: a revision inside what
    /// may already have been delivered.
    Revision,
    /// A junk word appears in the first half, shifting every word
    /// after it: the model heard one word as two.
    Inserted,
    /// One word in the first half is missing, shifting every word
    /// after it: the model ran two words together.
    Dropped,
    /// Eight to twelve words in a row are missing, timings intact:
    /// the model skipped part of its window.
    Partial,
}

impl Corruption {
    fn adds_junk(self) -> bool {
        matches!(self, Self::Unstable | Self::Revision | Self::Inserted)
    }

    /// The corrupted decode. Junk text is fresh per decode, so junk
    /// can never agree across two decodes — it reaches the
    /// transcript only through a cap-cut tail or the finish. Junk
    /// keeps the timing of the word it replaces, as a model's
    /// misheard word would.
    fn apply(self, heard: Heard, rng: &mut Rng) -> Heard {
        let Heard {
            mut words,
            mut timings,
        } = heard;
        match self {
            Self::Empty => {
                words.clear();
                timings.clear();
            }
            Self::Partial => {
                let dropped = 8 + rng.below(5) as usize;
                let from = rng.below((words.len() - dropped) as u64 + 1) as usize;
                words.drain(from..from + dropped);
                timings.drain(from..from + dropped);
            }
            Self::Short => {
                let keep = words.len() - (1 + rng.below(3) as usize);
                words.truncate(keep);
                timings.truncate(keep);
            }
            Self::Unstable => {
                let junked = (1 + rng.below(2) as usize).min(words.len());
                let from = words.len() - junked;
                for word in &mut words[from..] {
                    *word = junk(rng);
                }
            }
            Self::Revision => {
                let target = rng.below((words.len() / 2) as u64) as usize;
                words[target] = junk(rng);
            }
            // The junk takes the timing of the word it sits before.
            Self::Inserted => {
                let target = rng.below((words.len() / 2) as u64) as usize;
                words.insert(target, junk(rng));
                let timing = timings[target];
                timings.insert(target, timing);
            }
            Self::Dropped => {
                let target = rng.below((words.len() / 2) as u64) as usize;
                words.remove(target);
                timings.remove(target);
            }
        }
        Heard { words, timings }
    }
}

fn junk(rng: &mut Rng) -> String {
    format!("~{}", rng.next())
}

/// Chance, in percent, of each corruption per decode, and whether
/// the decoder times its words.
struct Noise {
    timed: bool,
    empty: u64,
    short: u64,
    unstable: u64,
    revision: u64,
    inserted: u64,
    dropped: u64,
    partial: u64,
}

const NOISELESS: Noise = Noise {
    timed: true,
    empty: 0,
    short: 0,
    unstable: 0,
    revision: 0,
    inserted: 0,
    dropped: 0,
    partial: 0,
};

const NOISY: Noise = Noise {
    timed: true,
    empty: 5,
    short: 10,
    unstable: 15,
    revision: 5,
    inserted: 5,
    dropped: 5,
    partial: 10,
};

/// An untimed decoder cannot show where it skipped speech, so a
/// partial decode is not a fault it can be held to.
const NOISY_UNTIMED: Noise = Noise {
    timed: false,
    partial: 0,
    ..NOISY
};

impl Noise {
    /// Rolls for one decode. A corruption needs enough words to act on.
    fn roll(&self, heard: &Heard, rng: &mut Rng) -> Option<Corruption> {
        let words = heard.words.len();
        if rng.chance(self.empty) {
            Some(Corruption::Empty)
        } else if words > 2 && rng.chance(self.short) {
            Some(Corruption::Short)
        } else if words > 0 && rng.chance(self.unstable) {
            Some(Corruption::Unstable)
        } else if words >= 4 && rng.chance(self.revision) {
            Some(Corruption::Revision)
        } else if words >= 4 && rng.chance(self.inserted) {
            Some(Corruption::Inserted)
        } else if words >= 4 && rng.chance(self.dropped) {
            Some(Corruption::Dropped)
        } else if words >= 14 && rng.chance(self.partial) {
            Some(Corruption::Partial)
        } else {
            None
        }
    }
}

/// Which truth words a transcript holds, in order, and how many junk
/// words came with them.
struct DeliveredNames {
    names: Vec<usize>,
    junk: usize,
}

impl DeliveredNames {
    fn parse(transcript: &str) -> Self {
        let mut names = Vec::new();
        let mut junk = 0;
        for word in transcript.split_whitespace() {
            match word.strip_prefix('w').and_then(|name| name.parse().ok()) {
                Some(name) => names.push(name),
                None => junk += 1,
            }
        }
        Self { names, junk }
    }

    /// Whether the words came out in the order they were said, each
    /// at most once: the delivered names read along the truth,
    /// skipping only what was lost.
    fn in_order_of(&self, truth: &[usize]) -> bool {
        let mut truth = truth.iter();
        self.names
            .iter()
            .all(|name| truth.by_ref().any(|said| said == name))
    }
}

#[derive(Clone, Copy, Debug)]
enum Arrival {
    /// Each decode releases the next batch, as live capture does.
    Live,
    /// All audio is there from the start, as with a file.
    Finished,
}

struct Sim {
    run: Run,
    incomplete_prefix: Option<String>,
    injected: Vec<Corruption>,
    truth: Vec<usize>,
}

const STREAMS: [(WindowOpening, Horizon); 3] = [
    (WindowOpening::Anywhere, Horizon::Unbounded),
    (ON_LEAD_IN, BOUNDED),
    (ON_LEAD_IN, Horizon::Unbounded),
];

/// One seeded run to completion. Windows respect the cap, and
/// retention holds after every step. Untimed runs get no repeated
/// phrases: without timings, two copies of a phrase look the same.
fn simulate(
    seed: u64,
    noise: &Noise,
    arrival: Arrival,
    (opening, horizon): (WindowOpening, Horizon),
) -> Sim {
    let mut rng = Rng::new(seed);
    let speech = Speech::random(&mut rng, noise.timed);
    let truth = speech.names.clone();
    let max_buffer_ms = [1_500, 3_000, 20_000][rng.below(3) as usize];
    let lookback = opening.longest_lookback();
    let max_window = max_buffer_ms * CANONICAL_SAMPLE_RATE as usize / 1000
        + 2 * STRIDE
        + lookback as usize
        + opening.closing_pad();
    let (mut recording, pace) = match arrival {
        Arrival::Live => {
            let (recording, pace) = paced(speech.batches);
            (recording, Some(pace))
        }
        Arrival::Finished => (recorded(&speech.batches.concat()), None),
    };
    let mut injected = Vec::new();
    let mut last_retained = 0;

    let mut state = AgreementState::new(cadence(max_buffer_ms), opening);
    let (run, result) = try_run_within(
        horizon,
        &mut state,
        &mut recording,
        pace.as_ref(),
        |window| {
            assert!(
                window.len() <= max_window,
                "seed {seed}: a {} sample window outgrew the {max_window} cap",
                window.len()
            );
            let heard = Heard::from_window(window);
            let heard = match noise.roll(&heard, &mut rng) {
                Some(corruption) => {
                    injected.push(corruption);
                    corruption.apply(heard, &mut rng)
                }
                None => heard,
            };
            heard.into_hypothesis(noise.timed)
        },
        |state| retention_holds(seed, state, &mut last_retained),
    );

    let incomplete_prefix = result.err().map(|error| {
        assert!(
            !injected.is_empty() && noise.timed,
            "seed {seed}: {error:?}"
        );
        assert!(
            state.finished && recording.reached_end(),
            "seed {seed}: stopped early"
        );
        assert!(
            run.final_transcript.is_none(),
            "seed {seed}: completed despite a conflict"
        );
        let review = error
            .unresolved()
            .and_then(|pending| pending.review())
            .unwrap_or_else(|| panic!("seed {seed}: {error:?}"));
        assert!(
            review.span().is_some(),
            "seed {seed}: no source for the dispute"
        );
        state.transcript.join(" ")
    });
    Sim {
        run,
        incomplete_prefix,
        injected,
        truth,
    }
}

/// `retained_from` never moves backwards, and never past the audio of
/// a segment still waiting to be handed over.
fn retention_holds(seed: u64, state: &AgreementState, last_retained: &mut u64) {
    let retained = state.retained_from();
    assert!(
        retained >= *last_retained,
        "seed {seed}: retained_from moved backwards ({last_retained} -> {retained})"
    );
    *last_retained = retained;
    for span in state
        .pending_segments
        .iter()
        .filter_map(TranscriptSegment::span)
    {
        assert!(
            retained <= span.start,
            "seed {seed}: a pending segment's audio at {} was released at {retained}",
            span.start
        );
    }
}

#[test]
fn a_noiseless_simulated_decoder_delivers_the_truth_exactly() {
    for stream in STREAMS {
        for arrival in [Arrival::Live, Arrival::Finished] {
            for seed in 0..25 {
                let sim = simulate(seed, &NOISELESS, arrival, stream);
                let truth: Vec<String> = sim.truth.iter().copied().map(word_name).collect();
                assert_eq!(
                    sim.run.transcript(),
                    truth.join(" "),
                    "seed {seed}, {arrival:?}, {stream:?}: the transcript strayed from the truth"
                );
                assert_eq!(
                    sim.run.segments.join(" "),
                    sim.run.transcript(),
                    "seed {seed}, {arrival:?}, {stream:?}: delivery and the final transcript disagree"
                );
            }
        }
    }
}

// Live only. A finished recording decodes each window once, so one
// empty decode loses that window.
#[test]
fn noisy_decodes_keep_every_agreement_invariant_across_seeds() {
    for stream in STREAMS {
        for seed in 0..200 {
            invariants_hold(seed, &simulate(seed, &NOISY, Arrival::Live, stream));
        }
    }
}

#[test]
fn an_untimed_decoder_keeps_the_invariants_too() {
    for stream in STREAMS {
        for seed in 0..100 {
            invariants_hold(seed, &simulate(seed, &NOISY_UNTIMED, Arrival::Live, stream));
        }
    }
}

fn invariants_hold(seed: u64, sim: &Sim) {
    let committed = sim
        .incomplete_prefix
        .as_deref()
        .unwrap_or_else(|| sim.run.transcript());
    let delivered = DeliveredNames::parse(committed);
    let junk_sources = sim
        .injected
        .iter()
        .filter(|corruption| corruption.adds_junk())
        .count();
    let truth_words = sim.truth.len();

    assert_eq!(
        sim.run.segments.join(" "),
        committed,
        "seed {seed}: delivery and the final transcript disagree"
    );
    assert!(
        delivered.in_order_of(&sim.truth),
        "seed {seed}: a word was duplicated or reordered: {committed}"
    );
    assert!(
        delivered.junk <= 2 * junk_sources,
        "seed {seed}: {} junk words from {junk_sources} junk corruptions",
        delivered.junk
    );
    // The bound is loose on purpose. It catches unbounded loss, not
    // the exact cost of each path.
    let missing = truth_words - delivered.names.len();
    assert!(
        missing <= 3 * sim.injected.len(),
        "seed {seed}: lost {missing} of {truth_words} words to {} corruptions",
        sim.injected.len()
    );
}
