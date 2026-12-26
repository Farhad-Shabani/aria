//! Dropping words from a text, leaving its punctuation and spacing in order.

/// The words a pass keeps. They take over the marks of the ones it drops.
#[derive(Default)]
pub(super) struct Kept {
    pub(super) words: Vec<Word>,
    /// Brackets and quotes that dropped words opened.
    opening: String,
}

impl Kept {
    pub(super) fn push(&mut self, mut word: Word) {
        word.text.insert_str(0, &self.opening);
        self.opening.clear();
        // Only the last word of a text has no space after it.
        if let Some(last) = self.words.last_mut()
            && last.trailing_space.is_empty()
        {
            last.trailing_space.push(' ');
        }
        self.words.push(word);
    }

    pub(super) fn drop(&mut self, word: &Word) {
        let start = word.text.len()
            - word
                .text
                .trim_start_matches(|c: char| c.is_ascii_punctuation())
                .len();
        let end = word
            .text
            .trim_end_matches(|c: char| c.is_ascii_punctuation())
            .len();
        self.opening.extend(
            word.text[..start]
                .chars()
                .filter(|c| matches!(c, '(' | '[' | '{' | '\"' | '\'')),
        );
        let mut punctuation = String::new();
        for character in word.text[end..].chars() {
            if matches!(
                (self.opening.chars().next_back(), character),
                (Some('('), ')')
                    | (Some('['), ']')
                    | (Some('{'), '}')
                    | (Some('\"'), '\"')
                    | (Some('\''), '\'')
            ) {
                self.opening.pop();
            } else {
                punctuation.push(character);
            }
        }
        if let Some(last) = self.words.last_mut() {
            last.absorb(&punctuation, &word.trailing_space);
        }
    }
}

pub(super) fn rendered(words: &[Word]) -> String {
    words.iter().map(Word::render).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Word {
    pub(super) text: String,
    trailing_space: String,
}

impl Word {
    pub(super) fn spoken(&self) -> &str {
        self.text.trim_matches(|c: char| c.is_ascii_punctuation())
    }

    pub(super) fn core(&self) -> String {
        self.spoken().to_lowercase()
    }

    pub(super) fn ends_with_punctuation(&self) -> bool {
        self.text
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_punctuation())
    }

    pub(super) fn capitalize(&mut self) {
        let start = self.text.len()
            - self
                .text
                .trim_start_matches(|c: char| c.is_ascii_punctuation())
                .len();
        let mut chars = self.text[start..].chars();
        if let Some(first) = chars.next() {
            self.text.replace_range(
                start..start + first.len_utf8(),
                &first.to_uppercase().to_string(),
            );
        }
    }

    fn absorb(&mut self, punctuation: &str, trailing_space: &str) {
        if punctuation.contains(['.', '!', '?', ')', ']', '}', '"', '\'']) {
            self.text
                .truncate(self.text.trim_end_matches([',', ';', ':']).len());
        }
        if !self.ends_with_punctuation() {
            self.text.push_str(punctuation);
        } else {
            self.text.extend(
                punctuation
                    .chars()
                    .filter(|c| matches!(c, ')' | ']' | '}' | '"' | '\'')),
            );
        }
        if !self.trailing_space.contains('\n') {
            trailing_space.clone_into(&mut self.trailing_space);
        }
    }

    fn render(&self) -> String {
        format!("{}{}", self.text, self.trailing_space)
    }

    pub(super) fn rendered_len(&self) -> usize {
        self.text.len() + self.trailing_space.len()
    }
}

pub(super) fn words(text: &str) -> Vec<Word> {
    let mut words = Vec::new();
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let (word, after) = rest.split_at(end);
        let space_end = after
            .find(|c: char| !c.is_whitespace())
            .unwrap_or(after.len());
        let (space, next) = after.split_at(space_end);
        words.push(Word {
            text: word.to_owned(),
            trailing_space: space.to_owned(),
        });
        rest = next;
    }
    words
}
