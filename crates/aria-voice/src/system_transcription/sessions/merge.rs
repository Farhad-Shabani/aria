use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::time::Duration;

use aria_kit::audio::canonical_duration;

use super::super::lines::HeardLine;
use super::super::paragraphs::GAP_BREAK;
use super::super::side::Side;
use super::document::{Document, Line, Place};
use crate::speaker::{self, Label, SpeakerName};

struct Paragraph<'a> {
    at: Duration,
    text: &'a str,
    /// It has no stamp, so a person wrote it.
    is_note: bool,
}

/// `decoded` with what only `live` has. `unsaved` is where the saved audio lacks
/// what Aria heard live, with an end of `Duration::MAX` where the audio stops
/// short. A live paragraph that overlaps such a place on its side stays whole.
/// So no word is lost, though some can appear twice. What a person wrote into
/// the file always stays. So does all that `live` has of a side without a
/// decoded word. `repeated` was decoded too, and isn't shown.
pub(super) fn with_unsaved(
    decoded: Vec<HeardLine>,
    repeated: &[HeardLine],
    live: &str,
    unsaved: &[Place],
) -> Vec<HeardLine> {
    let mut lines = only_live(&decoded, repeated, live, unsaved);
    lines.extend(decoded);
    // Stable, so a live line stays ahead of one that starts with it.
    lines.sort_by_key(|line| line.from.as_secs());
    lines
}

fn only_live(
    decoded: &[HeardLine],
    repeated: &[HeardLine],
    live: &str,
    unsaved: &[Place],
) -> Vec<HeardLine> {
    let decoded = |side| {
        decoded
            .iter()
            .chain(repeated)
            .filter(move |line| line.side == side)
    };
    let mut speakers = LiveSpeakers::beside(decoded);
    let spoken: Vec<_> = paragraphs(live)
        .into_iter()
        .map(|paragraph| {
            let said = match paragraph.is_note {
                true => Said::by_nobody(paragraph.text),
                false => speakers.read(paragraph.text),
            };
            (paragraph, said)
        })
        .collect();
    let mut lines = Vec::new();
    for (index, (paragraph, said)) in spoken.iter().enumerate() {
        // A stamp has whole seconds only, so the next paragraph can start up to
        // a second later. Nothing says where the last one ends.
        let next = spoken[index + 1..]
            .iter()
            .find(|(next, other)| !next.is_note && other.side == said.side)
            .map(|(next, _)| next);
        let to = next.map_or(Duration::MAX, |next| next.at + Duration::from_secs(1));
        let lacks_audio = unsaved.iter().filter(|place| place.side == said.side).any(
            |Place { span: gap, .. }| {
                let can_miss_only_its_end =
                    to == Duration::MAX && gap.end == Duration::MAX && paragraph.at < gap.start;
                paragraph.at < gap.end
                    && gap.start < to
                    && !(can_miss_only_its_end && says_again(decoded(said.side), paragraph))
            },
        );
        let is_decoded = decoded(said.side).next().is_some();
        if !lacks_audio && !paragraph.is_note && is_decoded {
            continue;
        }
        lines.push(HeardLine {
            side: said.side,
            from: paragraph.at,
            to: next.map_or(paragraph.at, |next| next.at),
            label: speakers.label(&said.voice),
            text: said.words.split_whitespace().collect::<Vec<_>>().join(" "),
            is_timed: false,
            has_audio: !lacks_audio && !paragraph.is_note,
            is_live: lacks_audio && !paragraph.is_note,
        });
    }
    lines
}

/// `written` without the lines of `document` that `left` lacks. A paragraph a
/// person wrote or changed stays.
pub(super) fn without_erased(written: &str, document: &Document, left: &Document) -> String {
    if written == document.text() {
        return left.text();
    }
    let stays: HashSet<u32> = left.lines().iter().map(|line| line.id).collect();
    let gone: HashSet<(Duration, String)> = document
        .visible_lines()
        .filter(|line| !stays.contains(&line.id))
        .filter_map(|line| shown(document, line))
        .collect();
    retained(written, |paragraph, _| {
        paragraph.is_note || !gone.contains(&(paragraph.at, paragraph.text.to_owned()))
    })
}

/// The stamp and the text of a line whose speaker has a name.
fn shown(document: &Document, line: &Line) -> Option<(Duration, String)> {
    let name = document.name_of(line)?;
    let at = Duration::from_secs(line.from.as_secs());
    Some((at, format!("{name}: {}", line.marked())))
}

pub(super) fn has_yours_in(live: &str, span: &Range<u64>) -> bool {
    without_yours_live(live, std::slice::from_ref(span), &Document::default()) != live
}

/// `text` without your paragraphs that can overlap `erased`, in samples. Lines
/// that `document` has too stay, since it knows where those are.
pub(super) fn without_yours_live(text: &str, erased: &[Range<u64>], document: &Document) -> String {
    let speakers = LiveSpeakers::beside(|_| std::iter::empty());
    let yours: HashSet<&str> = document
        .speakers()
        .iter()
        .filter(|speaker| speaker.side == Side::Yours)
        .map(|speaker| speaker.name())
        .collect();
    let known: HashSet<(Duration, String)> = document
        .visible_lines()
        .filter_map(|line| shown(document, line))
        .collect();
    let letters_of_yours = |paragraph: &Paragraph<'_>| {
        if paragraph.is_note {
            return None;
        }
        let said = speakers.read(paragraph.text);
        if said.side == Side::Yours {
            return Some(said.words.chars().count());
        }
        let (name, words) = paragraph.text.split_once(": ")?;
        yours.contains(name).then(|| words.chars().count())
    };
    retained(text, |paragraph, after| {
        let Some(letters) = letters_of_yours(paragraph) else {
            return true;
        };
        let next = after
            .iter()
            .find(|next| letters_of_yours(next).is_some())
            .map_or(Duration::MAX, |next| next.at + Duration::from_secs(1));
        let to = next.min(paragraph.at + longest(letters));
        let is_erased = erased.iter().any(|span| {
            paragraph.at < canonical_duration(span.end) && canonical_duration(span.start) < to
        });
        !is_erased || known.contains(&(paragraph.at, paragraph.text.to_owned()))
    })
}

/// More time than anyone takes for `letters`. A pause of [`GAP_BREAK`] ends a
/// paragraph, so no two words in it are further apart.
fn longest(letters: usize) -> Duration {
    GAP_BREAK * u32::try_from(letters + 2).unwrap_or(u32::MAX)
}

/// The paragraphs of `transcript` that `stays` is true for. `stays` also gets
/// the paragraphs after each one.
fn retained(transcript: &str, stays: impl Fn(&Paragraph<'_>, &[Paragraph<'_>]) -> bool) -> String {
    let paragraphs = paragraphs(transcript);
    let kept: Vec<&str> = pieces(transcript)
        .enumerate()
        .filter(|&(index, _)| stays(&paragraphs[index], &paragraphs[index + 1..]))
        .map(|(_, piece)| piece)
        .collect();
    match kept.len() {
        0 => String::new(),
        count if count == paragraphs.len() => transcript.to_owned(),
        _ => kept.join("\n\n") + "\n",
    }
}

struct Said<'a> {
    side: Side,
    voice: Voice,
    words: &'a str,
}

enum Voice {
    Nobody,
    Known(Label),
    /// In the numbers of the live transcript.
    Speaker(u32),
}

impl<'a> Said<'a> {
    fn by_nobody(words: &'a str) -> Self {
        Self {
            side: Side::Theirs,
            voice: Voice::Nobody,
            words,
        }
    }
}

/// The speakers of a live transcript, beside those of the decoded one. Each
/// transcript numbers its own voices, so a live number becomes one nobody else
/// has.
struct LiveSpeakers {
    /// By the name a transcript shows.
    known: HashMap<String, (Side, Label)>,
    numbers: HashMap<u32, u32>,
    last: u32,
}

impl LiveSpeakers {
    fn beside<'a, L: Iterator<Item = &'a HeardLine>>(decoded: impl Fn(Side) -> L) -> Self {
        let labels = |side| decoded(side).filter_map(|line| line.label.as_ref());
        let mut known = HashMap::new();
        for side in [Side::Yours, Side::Theirs] {
            let enrolled = labels(side).filter(|label| label.enrolled().is_some());
            known.extend(enrolled.map(|label| (label.to_string(), (side, label.clone()))));
        }
        // The live transcript can name you even where nothing was decoded.
        let you = Label::Enrolled(SpeakerName::new("You").expect("a usable name"));
        known.insert(you.to_string(), (Side::Yours, you));
        Self {
            known,
            numbers: HashMap::new(),
            last: labels(Side::Theirs)
                .filter_map(|label| match label {
                    Label::Anonymous(number) => Some(*number),
                    Label::Enrolled(_) => None,
                })
                .max()
                .unwrap_or(0),
        }
    }

    /// `Speaker 1: hello` → who that is, and `hello`. An unknown name stays in
    /// the words, since they can have a colon too.
    fn read<'a>(&self, text: &'a str) -> Said<'a> {
        let read = text.split_once(": ").and_then(|(label, words)| {
            let (side, voice) = match self.known.get(label) {
                Some((side, label)) => (*side, Voice::Known(label.clone())),
                None if speaker::is_at_microphone(label) => {
                    let name = SpeakerName::new(label).ok()?;
                    (Side::Yours, Voice::Known(Label::Enrolled(name)))
                }
                None => match Side::of_name(label)? {
                    (Side::Theirs, number) => (Side::Theirs, Voice::Speaker(number)),
                    (Side::Yours, number) => (Side::Yours, Voice::Known(Label::Anonymous(number))),
                },
            };
            Some(Said { side, voice, words })
        });
        read.unwrap_or_else(|| Said::by_nobody(text))
    }

    fn label(&mut self, voice: &Voice) -> Option<Label> {
        match voice {
            Voice::Nobody => None,
            Voice::Known(label) => Some(label.clone()),
            Voice::Speaker(number) => {
                let shown = *self.numbers.entry(*number).or_insert_with(|| {
                    self.last += 1;
                    self.last
                });
                Some(Label::Anonymous(shown))
            }
        }
    }
}

/// Fewer words than this can be someone else's answer in the same words.
const LEAST_SAME_WORDS: usize = 4;

/// Whether a line of `decoded` that starts when `live` does begins with all its
/// words. The same words at another time can be someone else's.
fn says_again<'a>(mut decoded: impl Iterator<Item = &'a HeardLine>, live: &Paragraph<'_>) -> bool {
    let said = words(
        live.text
            .split_once(": ")
            .map_or(live.text, |(_, text)| text),
    );
    said.len() >= LEAST_SAME_WORDS
        && decoded.any(|line| {
            starts_with_stamp(line.from, live.at) && words(&line.text).starts_with(&said)
        })
}

/// Whether a line that starts at `from` can have the stamp `stamp`. A stamp has
/// whole seconds only, and two decodes place a word a little apart.
fn starts_with_stamp(from: Duration, stamp: Duration) -> bool {
    const JITTER: Duration = Duration::from_millis(300);
    from + JITTER >= stamp && from < stamp + Duration::from_secs(1) + JITTER
}

fn words(text: &str) -> Vec<String> {
    text.split(|letter: char| !letter.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn pieces(transcript: &str) -> impl Iterator<Item = &str> {
    transcript
        .split("\n\n")
        .map(str::trim)
        .filter(|paragraph| !paragraph.is_empty())
}

fn paragraphs(transcript: &str) -> Vec<Paragraph<'_>> {
    let mut at = Duration::ZERO;
    pieces(transcript)
        .map(|paragraph| {
            let stamped = paragraph
                .split_once(' ')
                .and_then(|(stamp, text)| Some((seconds(stamp)?, text)));
            match stamped {
                Some((seconds, text)) => {
                    at = Duration::from_secs(seconds);
                    Paragraph {
                        at,
                        text,
                        is_note: false,
                    }
                }
                None => Paragraph {
                    at,
                    text: paragraph,
                    is_note: true,
                },
            }
        })
        .collect()
}

/// `[01:02:03]` → 3723. `None` for a number so high that adding to the time
/// could overflow.
fn seconds(stamp: &str) -> Option<u64> {
    let mut parts = stamp.strip_prefix('[')?.strip_suffix(']')?.split(':');
    let mut next = || parts.next()?.parse::<u32>().ok().map(u64::from);
    let (hours, minutes, seconds) = (next()?, next()?, next()?);
    Some(hours * 3600 + minutes * 60 + seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(side: Side, spans: &[Range<Duration>]) -> Vec<Place> {
        let place = |span: &Range<Duration>| Place {
            side,
            span: span.clone(),
        };
        spans.iter().map(place).collect()
    }

    /// A decoded line of theirs. `from` and `to` are in milliseconds.
    fn decoded_line(from: u64, to: u64, voice: u32, text: &str) -> HeardLine {
        HeardLine {
            side: Side::Theirs,
            from: Duration::from_millis(from),
            to: Duration::from_millis(to),
            label: Some(Label::Anonymous(voice)),
            text: text.to_owned(),
            is_timed: true,
            has_audio: true,
            is_live: false,
        }
    }

    fn merged(decoded: &str, live: &str, unsaved: &[Range<Duration>]) -> String {
        let decoded = paragraphs(decoded)
            .iter()
            .map(|paragraph| {
                let (label, text) = paragraph.text.split_once(": ").unwrap();
                let number = label.trim_start_matches("Speaker ").parse().unwrap();
                let at = paragraph.at.as_secs() * 1_000;
                decoded_line(at, at, number, text)
            })
            .collect();
        let unsaved = on(Side::Theirs, unsaved);
        Document::new(&with_unsaved(decoded, &[], live, &unsaved)).text()
    }

    const LIVE: &str =
        "[00:00:01] Speaker 1: one\n\n[00:00:10] Speaker 2: two\n\n[00:00:20] Speaker 1: three\n";

    fn span(from: u64, to: u64) -> Range<Duration> {
        Duration::from_secs(from)..Duration::from_secs(to)
    }

    fn cut_short_at(seconds: u64) -> Range<Duration> {
        Duration::from_secs(seconds)..Duration::MAX
    }

    #[test]
    fn words_said_while_audio_was_not_saved_stay_in_their_place() {
        let decoded = "[00:00:01] Speaker 1: one\n\n[00:00:20] Speaker 1: three\n";

        assert_eq!(
            merged(decoded, LIVE, &[span(12, 15)]),
            "[00:00:01] Speaker 1: one\n\n[00:00:10] Speaker 2: [no audio] two\n\n[00:00:20] Speaker 1: three\n"
        );
    }

    #[test]
    fn words_past_the_last_saved_audio_go_at_the_end() {
        let decoded = "[00:00:01] Speaker 1: one\n";

        assert_eq!(
            merged(decoded, LIVE, &[cut_short_at(19)]),
            "[00:00:01] Speaker 1: one\n\n[00:00:10] Speaker 2: [no audio] two\n\n[00:00:20] Speaker 3: [no audio] three\n"
        );
    }

    #[test]
    fn a_word_in_the_part_of_a_second_a_stamp_drops_is_kept() {
        let live = "[00:00:08] Speaker 1: one two\n\n[00:00:12] Speaker 2: three\n";
        let decoded = "[00:00:08] Speaker 1: one\n";
        let saved_to = Duration::from_millis(12_100)..Duration::MAX;

        assert!(merged(decoded, live, &[saved_to]).contains("[no audio] one two"));
    }

    #[test]
    fn the_last_paragraph_stays_unless_the_audio_has_all_its_words() {
        let live = "[00:00:10] Speaker 1: Let us meet on Tuesday at ten.\n";
        let whole = "[00:00:10] Speaker 2: let us meet on Tuesday, at ten. Bye.\n";
        let short = "[00:00:10] Speaker 2: let us meet on\n";
        let again = "[00:00:10] Speaker 1: Go home now, not Friday, go home now.\n";
        let once = "[00:00:10] Speaker 1: Go home now\n";

        assert_eq!(merged(whole, live, &[cut_short_at(12)]), whole);
        assert_eq!(
            merged(short, live, &[cut_short_at(12)]),
            "[00:00:10] Speaker 3: [no audio] Let us meet on Tuesday at ten.\n\n[00:00:10] Speaker 2: let us meet on\n"
        );
        assert!(merged(once, again, &[cut_short_at(11)]).contains("not Friday"));

        let answer = "[00:00:12] Speaker 2: Yes.\n";
        let question = "[00:00:08] Speaker 1: Did you say yes?\n";
        assert!(merged(question, answer, &[cut_short_at(12)]).contains("[no audio] Yes."));
    }

    #[test]
    fn your_live_lines_come_back_on_your_side() {
        let live = "[00:00:01] Speaker 1: one\n\n[00:00:02] You: mine\n\n\
                    [00:00:03] Your Microphone: someone\n\n[00:00:04] Your Microphone 2: other\n";
        let decoded = decoded_line(1_000, 2_000, 1, "One.");

        let failed = with_unsaved(vec![decoded.clone()], &[], live, &[]);

        let said: Vec<_> = failed
            .iter()
            .map(|line| (line.side, line.text.as_str()))
            .collect();
        let expected = [
            (Side::Theirs, "One."),
            (Side::Yours, "mine"),
            (Side::Yours, "someone"),
            (Side::Yours, "other"),
        ];
        assert_eq!(said, expected, "nothing of your side was decoded");
        let text = Document::new(&failed).text();
        assert_eq!(text, live.replace("1: one", "1: One."));

        let mine = HeardLine {
            side: Side::Yours,
            label: None,
            ..decoded.clone()
        };
        let cut = on(Side::Yours, &[cut_short_at(4)]);
        let texts = |lines: Vec<HeardLine>| -> Vec<String> {
            lines.into_iter().map(|line| line.text).collect()
        };
        let both = vec![decoded.clone(), mine.clone()];
        assert_eq!(
            texts(with_unsaved(both, &[], live, &cut)),
            ["One.", "One.", "someone", "other"]
        );
        assert_eq!(
            texts(with_unsaved(vec![decoded], &[mine], live, &[])),
            ["One."],
            "words that only repeat were decoded too"
        );
    }

    #[test]
    fn a_persons_note_and_every_undecoded_word_stay() {
        let live =
            "[00:00:01] Speaker 1: one\n\nask Maya\nabout this\n\n[00:00:10] Speaker 2: two\n";

        assert_eq!(
            merged("[00:00:01] Speaker 1: better\n", live, &[]),
            "[00:00:01] ask Maya about this\n\n[00:00:01] Speaker 1: better\n"
        );
        assert_eq!(
            merged("", live, &[]),
            "[00:00:01] Speaker 1: one\n\n[00:00:01] ask Maya about this\n\n[00:00:10] Speaker 2: two\n"
        );
        assert_eq!(merged("", "only mine", &[]), "[00:00:00] only mine\n");
    }

    #[test]
    fn a_short_answer_near_the_same_word_from_someone_else_stays() {
        let live = "[00:00:11] Speaker 1: Yes?\n\n[00:00:12] Speaker 2: Yes.\n";
        let unsaved = Duration::from_millis(12_100)..Duration::MAX;

        let text = merged("[00:00:11] Speaker 1: Yes?\n", live, &[unsaved]);

        assert!(text.contains("[no audio] Yes."), "{text}");
    }

    #[test]
    fn a_stamp_no_recording_can_reach_is_a_note() {
        for stamp in ["[0:0:18446744073709551615]", "[5124095576030432:0:0]"] {
            let text = format!("{stamp} You: far away\n\n[00:00:01] You: one\n");

            let left = without_yours_live(
                &text,
                std::slice::from_ref(&(0..u64::MAX)),
                &Document::default(),
            );
            assert!(left.contains("far away") && !left.contains("one"), "{left}");
            assert_eq!(with_unsaved(Vec::new(), &[], &text, &[]).len(), 2);
        }
    }

    #[test]
    fn a_question_repeated_by_someone_else_stays() {
        let mut said = decoded_line(11_200, 12_200, 1, "Can you hear me?");
        let live = "[00:00:12] Speaker 2: Can you hear me?\n";
        let unsaved = on(
            Side::Theirs,
            &[Duration::from_millis(12_300)..Duration::MAX],
        );
        let lines = |line: &HeardLine| with_unsaved(vec![line.clone()], &[], live, &unsaved).len();

        assert_eq!(lines(&said), 2);
        said.from = Duration::from_millis(12_100);
        assert_eq!(lines(&said), 1, "the same words, heard twice");
    }
}
