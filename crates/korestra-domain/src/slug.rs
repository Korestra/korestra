// SPDX-License-Identifier: Apache-2.0
use serde::{Deserialize, Serialize};

pub const SLUG_MAX_LEN: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum SlugError {
    #[error("slug must be 1..={SLUG_MAX_LEN} chars")]
    Length,
    #[error("slug may contain only lowercase ascii letters, digits and single hyphens")]
    Charset,
    #[error("slug must start and end with a lowercase letter or digit")]
    Boundary,
    #[error("slug must not contain consecutive hyphens")]
    ConsecutiveHyphens,
}

/// Opaque but human-readable project slug. Stable IDs survive renames; the
/// slug is a scoped unique label, never a path — traversal-like values are
/// rejected by the charset/boundary rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct Slug(String);

impl Slug {
    pub fn parse(value: &str) -> Result<Self, SlugError> {
        if value.is_empty() || value.len() > SLUG_MAX_LEN {
            return Err(SlugError::Length);
        }
        if !value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return Err(SlugError::Charset);
        }
        let bytes = value.as_bytes();
        let boundary_ok = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        if !boundary_ok(bytes[0]) || !boundary_ok(bytes[bytes.len() - 1]) {
            return Err(SlugError::Boundary);
        }
        if value.contains("--") {
            return Err(SlugError::ConsecutiveHyphens);
        }
        Ok(Self(value.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Slug {
    type Error = SlugError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl AsRef<str> for Slug {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Slug {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
