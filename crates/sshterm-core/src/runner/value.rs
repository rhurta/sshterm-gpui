//! Script values: a text or a list of texts.

/// A script value. Numbers are texts that are interpreted as numbers when compared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Text(String),
    List(Vec<String>),
}

impl Value {
    pub fn text(value: impl Into<String>) -> Self {
        Self::Text(value.into())
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::List(_) => None,
        }
    }

    /// A text is false when empty, `0` or `false` (any case); a list is false when empty.
    pub fn truthy(&self) -> bool {
        match self {
            Self::Text(text) => {
                let text = text.trim();
                !(text.is_empty() || text == "0" || text.eq_ignore_ascii_case("false"))
            }
            Self::List(items) => !items.is_empty(),
        }
    }

    /// Text form used by interpolation: lists are joined with single spaces.
    pub(super) fn joined(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::List(items) => items.join(" "),
        }
    }

    pub(super) fn from_bool(value: bool) -> Self {
        Self::Text(if value { "true" } else { "false" }.into())
    }

    pub(super) fn is_empty(&self) -> bool {
        match self {
            Self::Text(text) => text.is_empty(),
            Self::List(items) => items.is_empty(),
        }
    }
}

/// Parses plain decimal numbers (`42`, `-3`, `3.5`). Unlike `f64::from_str` it
/// rejects `inf`, `nan`, exponents and leading `+`.
pub(super) fn parse_number(text: &str) -> Option<f64> {
    let text = text.trim();
    let unsigned = text.strip_prefix('-').unwrap_or(text);
    let (int, frac) = match unsigned.split_once('.') {
        Some((int, frac)) => (int, Some(frac)),
        None => (unsigned, None),
    };
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    if !digits(int) || frac.is_some_and(|frac| !digits(frac)) {
        return None;
    }
    text.parse().ok()
}
