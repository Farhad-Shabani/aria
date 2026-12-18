pub mod cache;
pub mod compare;
pub mod corpus;
pub mod driver;
pub mod matrix;
pub mod model;
pub mod results;
pub mod run;
pub(crate) mod score;

fn valid_label(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}
