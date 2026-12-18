#[cfg(feature = "latency-bench")]
use super::Placed;
use super::watch::{Layout, NO_LAYOUT};
use super::{DeliveryError, DeliveryOutcome, Held, Target, TextDelivery, Utterance};
use aria_kit::transcription::{Caret, Lead, Spacing};

#[derive(Default)]
pub(super) struct Insertion {
    position: Position,
    queue: Vec<Queued>,
    /// `Held::Nothing` whenever `queue` is empty.
    held: Held,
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
    #[cfg(feature = "latency-bench")]
    piece: Option<u64>,
}

/// A queued or arriving text, as typing reads it.
struct Word<'a> {
    text: &'a str,
    spacing: Spacing,
    #[cfg(feature = "latency-bench")]
    piece: Option<u64>,
}

/// Which delivery call posts the text. Only streamed segments start the caret watch.
#[derive(Clone, Copy)]
pub(super) enum Post {
    Segment,
    Whole,
}

impl Insertion {
    pub(super) fn is_queueing(&self) -> bool {
        !self.queue.is_empty()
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
        self.queue.push(Queued {
            text: utterance.text.to_owned(),
            spacing: utterance.spacing,
            #[cfg(feature = "latency-bench")]
            piece: utterance.piece,
        });
        self.held = self.held.max(held);
    }

    pub(super) fn hold_for_person(&mut self) {
        self.held = Held::OnPerson;
    }

    pub(super) fn type_text<D: TextDelivery>(
        &mut self,
        next: Option<&Utterance<'_>>,
        target: &Target<D>,
        delivery: &D,
        post: Post,
        should_cancel: impl Fn() -> bool,
    ) -> Result<DeliveryOutcome, DeliveryError> {
        let outcome = self.following(target, delivery, |insertion| {
            let moved = matches!(insertion.position, Position::Followed(_));
            let mut words = insertion.words(next, moved).peekable();
            if words.peek().is_none() {
                return Err(DeliveryError::CaretMoved);
            }
            target.policy.confirm_front(delivery)?;
            let mut caret = match insertion.position {
                Position::Unread => delivery.caret(&target.prepared),
                Position::Followed(caret) | Position::AfterText(caret) => caret,
            };
            #[cfg(not(feature = "latency-bench"))]
            let (text, layout): (String, _) = (
                words
                    .map(|word| caret.insert_with(word.text, word.spacing))
                    .collect(),
                Layout,
            );
            #[cfg(feature = "latency-bench")]
            let (text, layout) = {
                let mut text = String::new();
                let mut layout = Layout::default();
                for word in words {
                    let spaced = caret.insert_with(word.text, word.spacing);
                    if target.watching.records()
                        && let Some(piece) = word.piece
                    {
                        // Spacing adds at most one space before the text.
                        let start = text.len() + usize::from(!spaced.starts_with(word.text));
                        layout.push(Placed {
                            piece,
                            bytes: start..start + word.text.len(),
                        });
                    }
                    text.push_str(&spaced);
                }
                (text, layout)
            };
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
            Ok(outcome.into())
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

    fn clear(&mut self) {
        self.queue.clear();
        self.held = Held::Nothing;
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
            if drop_owed_mark
                && word.spacing.lead == Lead::DeferredEnding
                && let Some(rest) = word.text.strip_prefix(['.', '?', '!'])
            {
                word.text = rest.trim_start();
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
