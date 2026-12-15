use std::sync::Arc;

/// Clones share backing storage. Equality compares words in order.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct FavoredWords(Arc<[String]>);

impl FavoredWords {
    pub fn new(words: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self(words.into_iter().map(Into::into).collect())
    }

    pub(crate) fn shared(words: Arc<[String]>) -> Self {
        Self(words)
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }
}

/// Formats only the word count so personal words stay out of logs.
impl std::fmt::Debug for FavoredWords {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FavoredWords")
            .field("words", &self.0.len())
            .finish()
    }
}
