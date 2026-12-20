use std::sync::Arc;

/// Words a recognizer favors during decoding.
///
/// Personal entries (`iter`) apply directly. Project entries (`project_iter`)
/// are symbol-free spoken phrases for gated boosting. Clones share storage,
/// and equality compares both lists in order.
#[derive(Clone, Default, Eq)]
pub struct FavoredWords {
    personal: Arc<[String]>,
    project: Arc<[String]>,
}

impl PartialEq for FavoredWords {
    fn eq(&self, other: &Self) -> bool {
        (Arc::ptr_eq(&self.personal, &other.personal) || self.personal == other.personal)
            && (Arc::ptr_eq(&self.project, &other.project) || self.project == other.project)
    }
}

impl FavoredWords {
    pub fn new(words: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            personal: words.into_iter().map(Into::into).collect(),
            project: Arc::from([]),
        }
    }

    #[must_use]
    pub fn with_project(mut self, project: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.project = project.into_iter().map(Into::into).collect();
        self
    }

    pub(crate) fn shared(words: Arc<[String]>) -> Self {
        Self {
            personal: words,
            project: Arc::from([]),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.personal.iter().map(String::as_str)
    }

    pub fn project_iter(&self) -> impl Iterator<Item = &str> {
        self.project.iter().map(String::as_str)
    }
}

// Formats only counts so personal and project terms stay out of logs.
impl std::fmt::Debug for FavoredWords {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FavoredWords")
            .field("words", &self.personal.len())
            .field("project", &self.project.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::FavoredWords;

    #[test]
    fn personal_and_project_phrases_stay_separate_and_redacted_in_debug() {
        let base = FavoredWords::new(["Ghostty"]);
        assert_eq!(base.iter().collect::<Vec<_>>(), vec!["Ghostty"]);
        assert!(base.project_iter().next().is_none());

        let combined = base.clone().with_project(["cargo dot toml", "kokoro"]);
        assert_eq!(combined.iter().collect::<Vec<_>>(), vec!["Ghostty"]);
        assert_eq!(
            combined.project_iter().collect::<Vec<_>>(),
            vec!["cargo dot toml", "kokoro"]
        );
        assert_ne!(base, combined);

        let rendered = format!("{combined:?}");
        assert!(!rendered.contains("Ghostty"), "{rendered}");
        assert!(!rendered.contains("cargo"), "{rendered}");
        assert!(rendered.contains("words: 1"), "{rendered}");
        assert!(rendered.contains("project: 2"), "{rendered}");
    }
}
