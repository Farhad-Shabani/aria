use super::{DeliveryError, DeliveryOutcome, Target, TextDelivery, Utterance};
use aria_kit::transcription::{Caret, Lead, Spacing};

#[derive(Default)]
pub(super) struct Insertion {
    position: Position,
    queue: Vec<Queued>,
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
}

impl Insertion {
    pub(super) fn is_queueing(&self) -> bool {
        !self.queue.is_empty()
    }

    pub(super) fn is_after_text(&self) -> bool {
        matches!(self.position, Position::AfterText(_))
    }

    pub(super) fn type_text<D: TextDelivery>(
        &mut self,
        mut next: Option<Utterance<'_>>,
        target: &Target<D>,
        delivery: &D,
        should_cancel: impl Fn() -> bool,
    ) -> Result<Option<DeliveryOutcome>, DeliveryError> {
        self.following(target, delivery, |insertion| {
            // Following the caret can discard a lone deferred ending.
            if insertion.queue.is_empty() && next.is_none() {
                return Ok(None);
            }
            let posted = insertion.post(next.as_ref(), target, delivery, &should_cancel);
            if posted.is_err()
                && let Some(utterance) = next.take()
            {
                insertion.queue.push(Queued {
                    text: utterance.text.to_owned(),
                    spacing: utterance.spacing,
                });
            }
            posted.map(Some)
        })
    }

    fn post<D: TextDelivery>(
        &mut self,
        next: Option<&Utterance<'_>>,
        target: &Target<D>,
        delivery: &D,
        should_cancel: &impl Fn() -> bool,
    ) -> Result<DeliveryOutcome, DeliveryError> {
        target.policy.confirm_front(delivery)?;
        let mut caret = match self.position {
            Position::Unread => delivery.caret(&target.prepared),
            Position::Followed(caret) | Position::AfterText(caret) => caret,
        };
        let text = self.spaced(next, &mut caret);
        let outcome = delivery.deliver(&target.prepared, &text, should_cancel)?;
        self.position = Position::AfterText(caret);
        self.queue.clear();
        Ok(outcome.into())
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
                    self.drop_owed_mark();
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
                delivery.deliver_closing_space(&target.prepared, &space, || false)?;
            }
            Ok(())
        })
        .inspect_err(|error| tracing::warn!(%error, "the space after the typed text was not typed"))
    }

    pub(super) fn take_leftover(&mut self) -> String {
        self.drop_owed_mark();
        if self.queue.is_empty() {
            return String::new();
        }
        let text = self.spaced(None, &mut Caret::default());
        self.queue.clear();
        text
    }

    fn spaced(&self, next: Option<&Utterance<'_>>, caret: &mut Caret) -> String {
        self.queue
            .iter()
            .map(|item| (item.text.as_str(), item.spacing))
            .chain(next.map(|item| (item.text, item.spacing)))
            .map(|(text, spacing)| caret.insert_with(text, spacing))
            .collect()
    }

    fn drop_owed_mark(&mut self) {
        let Some(first) = self.queue.first_mut() else {
            return;
        };
        if first.spacing.lead != Lead::DeferredEnding {
            return;
        }
        if let Some(rest) = first.text.strip_prefix(['.', '?', '!']) {
            let prefix = first.text.len() - rest.trim_start().len();
            first.text.drain(..prefix);
        }
        first.spacing.lead = Lead::Own;
        if first.text.is_empty() {
            self.queue.remove(0);
        }
    }
}
