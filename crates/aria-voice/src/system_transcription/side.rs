use std::borrow::Cow;

use crate::speaker::Label;

/// One of a session's two tracks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Side {
    /// What the Mac plays.
    #[default]
    Theirs,
    /// What its microphone hears.
    Yours,
}

const YOUR_MICROPHONE: &str = "Your Microphone";

impl Side {
    pub(super) const BOTH: [Self; 2] = [Self::Theirs, Self::Yours];

    /// What a voice on this side is called until the person names it.
    pub(super) fn name_of(self, label: Option<&Label>) -> Option<Cow<'_, str>> {
        match (self, label) {
            (_, Some(Label::Enrolled(name))) => Some(Cow::Borrowed(name.as_str())),
            (Self::Theirs, Some(label)) => Some(Cow::Owned(label.to_string())),
            (Self::Theirs, None) => None,
            (Self::Yours, None | Some(Label::Anonymous(1))) => Some(Cow::Borrowed(YOUR_MICROPHONE)),
            (Self::Yours, Some(Label::Anonymous(number))) => {
                Some(Cow::Owned(format!("{YOUR_MICROPHONE} {number}")))
            }
        }
    }

    /// The side and number of a voice nobody named, from what
    /// [`Self::name_of`] calls it.
    pub(super) fn of_name(name: &str) -> Option<(Self, u32)> {
        if let Some(number) = name.strip_prefix("Speaker ") {
            return Some((Self::Theirs, number.parse().ok()?));
        }
        match name.strip_prefix(YOUR_MICROPHONE)? {
            "" => Some((Self::Yours, 1)),
            number => Some((Self::Yours, number.strip_prefix(' ')?.parse().ok()?)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::speaker::SpeakerName;

    #[test]
    fn a_voice_at_the_microphone_is_never_a_numbered_speaker() {
        let you = Label::Enrolled(SpeakerName::new("You").expect("a valid name"));
        let name = |side: Side, label| side.name_of(label).map(Cow::into_owned);
        assert_eq!(name(Side::Yours, None).as_deref(), Some("Your Microphone"));
        assert_eq!(
            name(Side::Yours, Some(&Label::Anonymous(1))).as_deref(),
            Some("Your Microphone")
        );
        assert_eq!(
            name(Side::Yours, Some(&Label::Anonymous(2))).as_deref(),
            Some("Your Microphone 2")
        );
        assert_eq!(name(Side::Yours, Some(&you)).as_deref(), Some("You"));
        assert_eq!(
            name(Side::Theirs, Some(&Label::Anonymous(2))).as_deref(),
            Some("Speaker 2")
        );
        assert_eq!(name(Side::Theirs, None), None);
    }
}
