//! What a follower that attaches while a session runs is sent first.

use std::collections::VecDeque;
use std::sync::Arc;

use super::event::{
    LinePlacement, ParagraphJoin, SegmentSpeaker, SessionStage, SystemTranscriptionStage,
    TranscriptLine,
};

/// The most lines a follower that attaches is sent. Older ones stay in the
/// transcript file.
const CATCH_UP_LINES: usize = 2000;

/// The newest lines of the session that started last, as a follower that applied
/// every stage holds them.
#[derive(Debug, Default)]
pub struct CatchUp {
    session_id: Option<Arc<str>>,
    /// The number of the first line held.
    from: u32,
    lines: VecDeque<TranscriptLine>,
    has_revised: bool,
}

impl CatchUp {
    pub fn apply(&mut self, SessionStage { session_id, stage }: &SessionStage) {
        if matches!(stage, SystemTranscriptionStage::Started { .. }) {
            *self = Self {
                session_id: Some(Arc::clone(session_id)),
                ..Self::default()
            };
        }
        if self.session_id.as_ref() != Some(session_id) {
            return;
        }
        match stage {
            SystemTranscriptionStage::Stopped { .. } | SystemTranscriptionStage::Failed { .. } => {
                *self = Self::default();
            }
            SystemTranscriptionStage::SegmentTranscribed {
                text,
                speaker,
                at_seconds,
                line: Some(line),
                ..
            } => self.place(text, speaker, *at_seconds, *line),
            SystemTranscriptionStage::LinesRevised { from, lines } => self.revise(*from, lines),
            SystemTranscriptionStage::SegmentTranscribed { line: None, .. }
            | SystemTranscriptionStage::Started { .. }
            | SystemTranscriptionStage::SpeakerMerged { .. }
            | SystemTranscriptionStage::FlowChanged(_) => {}
        }
    }

    /// The lines so far, as one revision for a follower that attaches.
    pub fn revision(&self) -> Option<SessionStage> {
        // An empty revision takes back the last line a follower may still hold.
        if self.lines.is_empty() && !self.has_revised {
            return None;
        }
        let session_id = self.session_id.as_ref()?;
        Some(SessionStage {
            session_id: Arc::clone(session_id),
            stage: SystemTranscriptionStage::LinesRevised {
                from: self.from,
                lines: self.lines.iter().cloned().collect(),
            },
        })
    }

    fn place(
        &mut self,
        text: &str,
        speaker: &SegmentSpeaker,
        at_seconds: u64,
        line: LinePlacement,
    ) {
        let text = text.trim();
        let next = self.from + line_count(&self.lines);
        if line.number == next {
            let label = match speaker {
                SegmentSpeaker::Set(label) => label.clone(),
                SegmentSpeaker::Tentative(_) => None,
            };
            self.lines.push_back(TranscriptLine {
                at_seconds,
                label,
                text: Arc::from(text),
            });
            self.bound();
            return;
        }
        let Some(last) = self.lines.back_mut().filter(|_| line.number + 1 == next) else {
            return;
        };
        let mut held = last.text.chars();
        if line.join == ParagraphJoin::TakesBackClosingMark {
            held.next_back();
        }
        last.text = Arc::from(format!("{} {text}", held.as_str()));
    }

    fn revise(&mut self, from: u32, lines: &[TranscriptLine]) {
        self.has_revised = true;
        let kept = from.saturating_sub(self.from) as usize;
        self.lines.truncate(kept);
        if self.lines.is_empty() {
            self.from = from;
        }
        self.lines.extend(lines.iter().cloned());
        self.bound();
    }

    fn bound(&mut self) {
        while self.lines.len() > CATCH_UP_LINES {
            self.lines.pop_front();
            self.from += 1;
        }
    }
}

fn line_count(lines: &VecDeque<TranscriptLine>) -> u32 {
    u32::try_from(lines.len()).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system_transcription::{SpeakerModel, StopReason};

    fn segment(
        text: &str,
        speaker: SegmentSpeaker,
        number: u32,
        join: ParagraphJoin,
    ) -> SessionStage {
        of(
            "now",
            SystemTranscriptionStage::SegmentTranscribed {
                text: Arc::from(text),
                speaker,
                at_seconds: u64::from(number),
                paragraph_join: Some(join),
                line: Some(LinePlacement { number, join }),
            },
        )
    }

    fn of(session_id: &str, stage: SystemTranscriptionStage) -> SessionStage {
        SessionStage {
            session_id: Arc::from(session_id),
            stage,
        }
    }

    fn started(session: &str) -> SessionStage {
        of(
            session,
            SystemTranscriptionStage::Started {
                transcript: Arc::from(std::path::Path::new("/tmp/transcript.txt")),
                speaker_model: SpeakerModel::Installed,
            },
        )
    }

    fn stopped(session: &str) -> SessionStage {
        of(
            session,
            SystemTranscriptionStage::Stopped {
                reason: StopReason::Asked,
                transcript: None,
                entry: None,
                note_pending: false,
                transcript_empty: true,
            },
        )
    }

    fn following() -> CatchUp {
        let mut catch_up = CatchUp::default();
        catch_up.apply(&started("now"));
        catch_up
    }

    fn line(label: Option<&str>, text: &str, at_seconds: u64) -> TranscriptLine {
        TranscriptLine {
            at_seconds,
            label: label.map(Arc::from),
            text: Arc::from(text),
        }
    }

    fn revised(from: u32, lines: Vec<TranscriptLine>) -> Option<SessionStage> {
        Some(of(
            "now",
            SystemTranscriptionStage::LinesRevised { from, lines },
        ))
    }

    #[test]
    fn a_follower_that_attaches_gets_the_lines_as_one_that_held_them_shows_them() {
        let mut catch_up = following();
        let tentative = || SegmentSpeaker::Tentative(Some(Arc::from("Speaker 2")));
        catch_up.apply(&of(
            "now",
            SystemTranscriptionStage::LinesRevised {
                from: 0,
                lines: Vec::from([line(Some("Speaker 1"), "It came in late.", 0)]),
            },
        ));
        catch_up.apply(&segment("Who", tentative(), 1, ParagraphJoin::Starts));
        catch_up.apply(&segment("knew.", tentative(), 1, ParagraphJoin::Continues));
        catch_up.apply(&segment("Not me", tentative(), 2, ParagraphJoin::Starts));
        catch_up.apply(&segment("either", tentative(), 2, ParagraphJoin::Continues));

        assert_eq!(
            catch_up.revision(),
            revised(
                0,
                Vec::from([
                    line(Some("Speaker 1"), "It came in late.", 0),
                    line(None, "Who knew.", 1),
                    line(None, "Not me either", 2),
                ])
            ),
            "waiting text shows no speaker"
        );
    }

    #[test]
    fn a_segment_that_takes_a_mark_back_takes_it_from_its_line() {
        let set = || SegmentSpeaker::Set(Some(Arc::from("Speaker 1")));
        for (first, next, joined) in [
            (
                "It came in late.",
                "when it ended.",
                "It came in late when it ended.",
            ),
            ("خوبی؟", "امروز؟", "خوبی امروز؟"),
        ] {
            let mut catch_up = following();
            catch_up.apply(&segment(first, set(), 0, ParagraphJoin::Starts));
            catch_up.apply(&segment(
                next,
                set(),
                0,
                ParagraphJoin::TakesBackClosingMark,
            ));

            assert_eq!(
                catch_up.revision(),
                revised(0, Vec::from([line(Some("Speaker 1"), joined, 0)]))
            );
        }
    }

    #[test]
    fn a_revision_replaces_the_lines_from_where_it_starts() {
        let mut catch_up = following();
        assert_eq!(catch_up.revision(), None);
        let tentative = || SegmentSpeaker::Tentative(None);
        catch_up.apply(&segment("One.", tentative(), 0, ParagraphJoin::Starts));
        catch_up.apply(&segment("Two.", tentative(), 1, ParagraphJoin::Starts));

        catch_up.apply(&of(
            "now",
            SystemTranscriptionStage::LinesRevised {
                from: 1,
                lines: Vec::from([line(Some("Speaker 2"), "Two.", 1)]),
            },
        ));

        assert_eq!(
            catch_up.revision(),
            revised(
                0,
                Vec::from([line(None, "One.", 0), line(Some("Speaker 2"), "Two.", 1)])
            )
        );
        catch_up.apply(&revised(0, Vec::new()).unwrap());
        assert_eq!(catch_up.revision(), revised(0, Vec::new()));
    }

    #[test]
    fn only_the_newest_lines_are_kept() {
        let mut catch_up = following();
        let count = u32::try_from(CATCH_UP_LINES).unwrap() + 3;
        for number in 0..count {
            catch_up.apply(&segment(
                "Line.",
                SegmentSpeaker::Set(None),
                number,
                ParagraphJoin::Starts,
            ));
        }

        let Some(SessionStage {
            stage: SystemTranscriptionStage::LinesRevised { from, lines },
            ..
        }) = catch_up.revision()
        else {
            panic!("lines are held");
        };
        assert_eq!((from, lines.len()), (3, CATCH_UP_LINES));
    }

    #[test]
    fn a_session_that_ends_leaves_nothing_to_catch_up_on() {
        let mut catch_up = following();
        catch_up.apply(&segment(
            "One.",
            SegmentSpeaker::Set(None),
            0,
            ParagraphJoin::Starts,
        ));

        catch_up.apply(&stopped("now"));

        assert!(catch_up.revision().is_none());
    }

    #[test]
    fn the_last_words_of_an_earlier_session_stay_out_of_the_one_that_runs() {
        let mut catch_up = CatchUp::default();
        catch_up.apply(&started("before"));
        catch_up.apply(&started("now"));
        let one = |text| segment(text, SegmentSpeaker::Set(None), 0, ParagraphJoin::Starts);
        catch_up.apply(&one("Mine."));
        catch_up.apply(&SessionStage {
            session_id: Arc::from("before"),
            ..one("Late.")
        });
        catch_up.apply(&stopped("before"));

        assert_eq!(
            catch_up.revision(),
            revised(0, Vec::from([line(None, "Mine.", 0)]))
        );
    }
}
