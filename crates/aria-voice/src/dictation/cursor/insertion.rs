use std::time::Instant;

use super::pacer::{Due, POST_INTERVAL, Pacer};
use super::watch::{Layout, NO_LAYOUT, Watching};
use super::{DeliveryError, DeliveryOutcome, Held, Paced, Target, TextDelivery, Utterance};
use aria_kit::transcription::{Attachment, Caret, Ending, Lead, Spacing, without_owed_mark};
use unicode_segmentation::UnicodeSegmentation;

/// The text a press accepted and has not typed yet, and where typing goes
/// on. With a pacer, it also decides when its letters go out.
#[derive(Default)]
pub(super) struct Insertion {
    position: Position,
    queue: Vec<Queued>,
    /// `Held::Nothing` whenever `queue` is empty.
    held: Held,
    /// `None` where each segment types whole.
    pace: Option<Pace>,
}

#[derive(Default)]
enum Position {
    #[default]
    Unread,
    Followed(Caret),
    AfterText(Caret),
}

struct Queued {
    text: String,
    spacing: Spacing,
    /// A closing mark the last segment owed, which never retries alone.
    is_mark: bool,
    #[cfg(feature = "latency-bench")]
    piece: Option<u64>,
}

pub(super) struct Word<'a> {
    pub(super) text: &'a str,
    pub(super) spacing: Spacing,
    #[cfg(feature = "latency-bench")]
    pub(super) piece: Option<u64>,
}

/// Which delivery call posts the text. Only streamed segments start the caret watch.
#[derive(Clone, Copy)]
pub(super) enum Post {
    Segment,
    Whole,
}

/// Where a paced post may end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unit {
    Letters,
    /// A part of a word could open an editor's completions, which a later
    /// key may accept.
    Words,
}

struct Pace {
    pacer: Pacer,
    unit: Unit,
    // Only a projection. The first post must read the field again after focus loss.
    initial: Caret,
}

/// The letters of `text`: what a person sees as one character each.
fn letters(text: &str) -> usize {
    text.graphemes(true).count()
}

impl Insertion {
    pub(super) fn paced(unit: Unit, now: Instant) -> Self {
        Self {
            pace: Some(Pace {
                pacer: Pacer::new(now),
                unit,
                initial: Caret::default(),
            }),
            ..Self::default()
        }
    }

    pub(super) fn is_pacing(&self) -> bool {
        self.pace.is_some()
    }

    pub(super) fn is_queueing(&self) -> bool {
        !self.queue.is_empty()
    }

    /// Whether anything queued is more than a closing mark.
    pub(super) fn has_words(&self) -> bool {
        self.queue.iter().any(|queued| !queued.is_mark)
    }

    pub(super) fn queued_segments(&self) -> usize {
        self.queue.len()
    }

    pub(super) fn held(&self) -> Held {
        self.held
    }

    pub(super) fn is_after_text(&self) -> bool {
        matches!(self.position, Position::AfterText(_))
    }

    pub(super) fn enqueue(&mut self, utterance: Utterance<'_>, held: Held) {
        self.push(utterance, false, held);
    }

    pub(super) fn hold_for_person(&mut self) {
        self.held = Held::OnPerson;
    }

    pub(super) fn enqueue_paced(
        &mut self,
        utterance: Utterance<'_>,
        is_mark: bool,
        read: impl FnOnce() -> Caret,
    ) {
        if self.queue.is_empty()
            && self.caret().is_none()
            && let Some(pace) = &mut self.pace
        {
            pace.initial = read();
        }
        let mut caret = self.projected();
        let count = letters(&caret.insert_with(utterance.text, utterance.spacing));
        if count == 0 {
            return;
        }
        self.push(utterance, is_mark, Held::OnPacer);
        if let Some(pace) = &mut self.pace {
            let now = Instant::now();
            if is_mark {
                pace.pacer.push_mark(count, now);
            } else {
                pace.pacer.push(count, now);
            }
        }
    }

    /// The paced text not typed yet, spaced as it will type.
    pub(super) fn backlog(&self) -> Option<String> {
        let mut caret = self.caret().unwrap_or(self.pace.as_ref()?.initial);
        Some(
            self.words(None, self.is_following())
                .map(|word| caret.insert_with(word.text, word.spacing))
                .collect(),
        )
    }

    /// When [`Self::type_due`] next has letters to type.
    pub(super) fn next_due<D: TextDelivery>(
        &self,
        now: Instant,
        target: &Target<D>,
        delivery: &D,
    ) -> Option<Instant> {
        let pace = self.pace.as_ref()?;
        if self.held != Held::OnPacer {
            return None;
        }
        if delivery.insertion_pending(&target.prepared) {
            return Some(now + POST_INTERVAL);
        }
        let needed = self.next_post_letters(pace);
        // A queue the pacer counted as typed still owes a post.
        Some(
            pace.pacer
                .next_due(needed, now)
                .unwrap_or_else(|| pace.pacer.next_post(now)),
        )
    }

    /// Types the letters due by `now`, once the field has applied the last
    /// post. `None` when nothing could go.
    pub(super) fn type_due<D: TextDelivery>(
        &mut self,
        now: Instant,
        target: &Target<D>,
        delivery: &D,
        should_cancel: impl Fn() -> bool,
    ) -> Result<Option<(DeliveryOutcome, Paced)>, DeliveryError> {
        let Some(pace) = &self.pace else {
            return Ok(None);
        };
        if self.queue.is_empty() || delivery.insertion_pending(&target.prepared) {
            return Ok(None);
        }
        let due = if pace.pacer.is_caught_up() {
            if now < pace.pacer.next_post(now) {
                return Ok(None);
            }
            None
        } else {
            match pace.pacer.due(now) {
                Due::Nothing => return Ok(None),
                Due::Letters(letters) => Some(letters),
                Due::All => None,
            }
        };
        let unit = pace.unit;
        if unit == Unit::Words
            && let Some(limit) = due
            && self.caret().is_none()
            && let Some(word) = self.queue[0].text.split_whitespace().next()
            && word.graphemes(true).nth(limit).is_some()
        {
            return Ok(None);
        }
        let posted = self.following(target, delivery, |insertion| {
            let moved = insertion.is_following();
            target.policy.confirm_front(delivery)?;
            let mut caret = insertion
                .caret()
                .unwrap_or_else(|| delivery.caret(&target.prepared));
            let before_caret = caret;
            let letters = if moved { None } else { due };
            let post = insertion.plan_post(letters, unit, &mut caret, &target.watching);
            if post.text.is_empty() {
                if moved {
                    return Err(DeliveryError::CaretMoved);
                }
                if letters.is_none() {
                    insertion.queue.clear();
                } else if insertion.caret().is_none()
                    && let Some(pace) = &mut insertion.pace
                {
                    pace.initial = before_caret;
                }
                return Ok(None);
            }
            let outcome = target.watching.write(
                delivery,
                &target.prepared,
                &post.text,
                &post.layout,
                || delivery.deliver_segment(&target.prepared, &post.text, &should_cancel),
            )?;
            insertion.position = Position::AfterText(caret);
            let segments = if letters.is_none() {
                // Following may drop an owed mark the plan never counted.
                insertion.queue.len()
            } else {
                post.whole
            };
            insertion.queue.drain(..segments);
            if let Some(rest) = post.rest
                && let Some(first) = insertion.queue.first_mut()
            {
                first.text = rest;
                first.spacing = Spacing {
                    attachment: Attachment::Joined,
                    lead: Lead::Own,
                    ending: first.spacing.ending,
                };
            }
            let paced = Paced {
                text: post.text,
                segments,
                moved,
                dropped_mark: false,
            };
            Ok(Some((outcome.into(), post.letters, paced)))
        })?;
        let Some((outcome, letters, paced)) = posted else {
            if self.queue.is_empty() {
                self.clear();
            }
            return Ok(None);
        };
        if let Some(pace) = &mut self.pace {
            pace.pacer.mark_typed(letters, now);
        }
        if paced.moved {
            self.pace = None;
        }
        if self.queue.is_empty() {
            self.clear();
        }
        Ok(Some((outcome, paced)))
    }

    pub(super) fn discard_mark(&mut self) -> Paced {
        let moved = self.is_following();
        if moved {
            self.pace = None;
        }
        self.clear();
        Paced {
            moved,
            dropped_mark: true,
            ..Paced::default()
        }
    }

    /// Types the rest of the backlog within the pacer's finish drain.
    pub(super) fn hurry(&mut self, now: Instant) {
        if let Some(pace) = &mut self.pace {
            pace.pacer.hurry(now);
        }
    }

    pub(super) fn type_text<D: TextDelivery>(
        &mut self,
        next: Option<&Utterance<'_>>,
        target: &Target<D>,
        delivery: &D,
        post: Post,
        should_cancel: impl Fn() -> bool,
    ) -> Result<(DeliveryOutcome, Paced), DeliveryError> {
        let outcome = self.following(target, delivery, |insertion| {
            let moved = insertion.is_following();
            let mut words = insertion.words(next, moved).peekable();
            if words.peek().is_none() {
                return Err(DeliveryError::CaretMoved);
            }
            target.policy.confirm_front(delivery)?;
            let mut caret = insertion
                .caret()
                .unwrap_or_else(|| delivery.caret(&target.prepared));
            let (text, layout) = target.watching.type_words(words, &mut caret);
            let outcome = target.watching.write(
                delivery,
                &target.prepared,
                &text,
                &layout,
                || match post {
                    Post::Segment => {
                        delivery.deliver_segment(&target.prepared, &text, &should_cancel)
                    }
                    Post::Whole => delivery.deliver(&target.prepared, &text, &should_cancel),
                },
            )?;
            insertion.position = Position::AfterText(caret);
            if moved {
                insertion.pace = None;
            }
            let paced = Paced {
                text,
                segments: insertion.queue.len() + usize::from(next.is_some()),
                moved,
                dropped_mark: false,
            };
            Ok((outcome.into(), paced))
        })?;
        self.clear();
        Ok(outcome)
    }

    pub(super) fn following<D: TextDelivery, T>(
        &mut self,
        target: &Target<D>,
        delivery: &D,
        mut post: impl FnMut(&mut Self) -> Result<T, DeliveryError>,
    ) -> Result<T, DeliveryError> {
        match post(self) {
            Err(DeliveryError::CaretMoved) => {
                if let Some(caret) = delivery.follow_caret(&target.prepared)? {
                    self.position = Position::Followed(caret);
                }
                post(self)
            }
            posted => posted,
        }
    }

    pub(super) fn type_closing_space<D: TextDelivery>(
        &mut self,
        target: &Target<D>,
        delivery: &D,
    ) -> Result<(), DeliveryError> {
        self.following(target, delivery, |insertion| {
            let mut caret = match insertion.position {
                Position::Unread => return Ok(()),
                Position::Followed(caret) | Position::AfterText(caret) => caret,
            };
            let space = caret.close();
            if !space.is_empty() {
                target.policy.confirm_front(delivery)?;
                target
                    .watching
                    .write(delivery, &target.prepared, &space, &NO_LAYOUT, || {
                        delivery
                            .deliver_closing_space(&target.prepared, &space, || false)
                            .map(|()| aria_platform::delivery::DeliveryOutcome::Inserted)
                    })?;
            }
            Ok(())
        })
        .inspect_err(|error| tracing::warn!(%error, "the space after the typed text was not typed"))
    }

    pub(super) fn take_leftover(&mut self) -> String {
        let mut caret = Caret::default();
        let text = self
            .words(None, true)
            .map(|word| caret.insert_with(word.text, word.spacing))
            .collect();
        self.clear();
        text
    }

    fn push(&mut self, utterance: Utterance<'_>, is_mark: bool, held: Held) {
        self.queue.push(Queued {
            text: utterance.text.to_owned(),
            spacing: utterance.spacing,
            is_mark,
            #[cfg(feature = "latency-bench")]
            piece: utterance.piece,
        });
        self.held = self.held.max(held);
    }

    /// Nothing is left to type, so the pacer owes no letters either.
    fn clear(&mut self) {
        self.queue.clear();
        self.held = Held::Nothing;
        if let Some(pace) = &mut self.pace {
            pace.pacer.mark_all_typed();
        }
    }

    fn is_following(&self) -> bool {
        matches!(self.position, Position::Followed(_))
    }

    /// The caret typing continues from, unless nothing read it yet.
    fn caret(&self) -> Option<Caret> {
        match self.position {
            Position::Unread => None,
            Position::Followed(caret) | Position::AfterText(caret) => Some(caret),
        }
    }

    /// The caret once everything queued has typed.
    fn projected(&self) -> Caret {
        let mut caret = self
            .caret()
            .or_else(|| self.pace.as_ref().map(|pace| pace.initial))
            .unwrap_or_default();
        for word in self.words(None, self.is_following()) {
            let _ = caret.insert_with(word.text, word.spacing);
        }
        caret
    }

    /// The first `letters` queued, spaced from `caret`, which moves past
    /// them, or all of them with `None`. A post that ends inside a queued
    /// item leaves the rest of it to type as written.
    fn plan_post(
        &self,
        letters: Option<usize>,
        unit: Unit,
        caret: &mut Caret,
        watching: &Watching,
    ) -> PacedPost {
        let mut post = PacedPost {
            text: String::new(),
            layout: NO_LAYOUT,
            whole: 0,
            rest: None,
            letters: 0,
        };
        let mut left = letters.unwrap_or(usize::MAX);
        for word in self.words(None, self.is_following()) {
            let before = *caret;
            let spaced = caret.insert_with(word.text, word.spacing);
            let count = self::letters(&spaced);
            if count <= left {
                post.push(&spaced, count, &word, watching);
                post.whole += 1;
                left -= count;
                continue;
            }
            *caret = before;
            let mut probe = before;
            let body = probe.insert_with(
                word.text,
                Spacing {
                    ending: Ending::Open,
                    ..word.spacing
                },
            );
            let end = post_end(&body, left, unit);
            if end > 0 {
                let typed = &body[..end];
                let open = Spacing {
                    attachment: Attachment::Joined,
                    lead: Lead::Own,
                    ending: Ending::Open,
                };
                let _ = caret.insert_with(typed, open);
                post.push(typed, self::letters(typed), &word, watching);
                if end == body.len() {
                    post.whole += 1;
                } else {
                    post.rest = Some(body[end..].to_owned());
                }
            }
            break;
        }
        post
    }

    fn next_post_letters(&self, pace: &Pace) -> usize {
        if pace.unit == Unit::Letters {
            return 1;
        }
        let Some(first) = self.words(None, self.is_following()).next() else {
            return 1;
        };
        let mut caret = self.caret().unwrap_or(pace.initial);
        let spaced = caret.insert_with(
            first.text,
            Spacing {
                ending: Ending::Open,
                ..first.spacing
            },
        );
        first_word_letters(&spaced).max(1)
    }

    fn words<'a>(
        &'a self,
        next: Option<&Utterance<'a>>,
        drop_owed_mark: bool,
    ) -> impl Iterator<Item = Word<'a>> {
        let mut words = self
            .queue
            .iter()
            .map(|item| Word {
                text: &item.text,
                spacing: item.spacing,
                #[cfg(feature = "latency-bench")]
                piece: item.piece,
            })
            .chain(next.map(|item| Word {
                text: item.text,
                spacing: item.spacing,
                #[cfg(feature = "latency-bench")]
                piece: item.piece,
            }));
        let first = words.next().and_then(|mut word| {
            if drop_owed_mark && word.spacing.lead == Lead::DeferredEnding {
                word.text = without_owed_mark(word.text, word.spacing.lead);
                word.spacing.lead = Lead::Own;
                if word.text.is_empty() {
                    return None;
                }
            }
            Some(word)
        });
        first.into_iter().chain(words)
    }
}

/// A paced post, planned before it checks the field.
struct PacedPost {
    text: String,
    layout: Layout,
    /// Queued items typed in full.
    whole: usize,
    /// What the item the post ends inside still owes, spaced as it will type.
    rest: Option<String>,
    letters: usize,
}

impl PacedPost {
    fn push(&mut self, typed: &str, letters: usize, word: &Word<'_>, watching: &Watching) {
        watching.place(&mut self.layout, self.text.len(), typed, word);
        self.text.push_str(typed);
        self.letters += letters;
    }
}

fn first_word_letters(spaced: &str) -> usize {
    let mut saw_word = false;
    for (count, (_, grapheme)) in spaced.grapheme_indices(true).enumerate() {
        let space = grapheme.chars().all(char::is_whitespace);
        if saw_word && space {
            return count;
        }
        if !space {
            saw_word = true;
        }
    }
    letters(spaced)
}

/// Where in `spaced` a post of `letters` may end: after that many
/// letters, or with [`Unit::Words`] before the space that opens the word
/// they end in. Zero when no part may go yet.
fn post_end(spaced: &str, letters: usize, unit: Unit) -> usize {
    let end = spaced
        .grapheme_indices(true)
        .nth(letters)
        .map_or(spaced.len(), |(at, _)| at);
    let rest = &spaced[end..];
    match unit {
        Unit::Words if !rest.is_empty() && !rest.starts_with(char::is_whitespace) => {
            spaced[..end].rfind(char::is_whitespace).unwrap_or(0)
        }
        Unit::Letters | Unit::Words => end,
    }
}
