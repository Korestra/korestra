// SPDX-License-Identifier: Apache-2.0
//! The label an installation's stored formats carry.
//!
//! Derived ids, the keys that seal stored values and objects, the references
//! kept in the ledger and the names sealed values are bound to all mix in one
//! short label. A new installation's label is [`DEFAULT_LABEL`]. A database
//! whose data was made under another label records it (the `stored_format`
//! table), and the program then uses that label, so everything stored still
//! opens and every id derived again comes out the same.
//!
//! The label is set once, when the database is opened and before anything is
//! derived: one process serves one label.

use std::borrow::Cow;
use std::sync::OnceLock;

/// The label of a new installation.
pub const DEFAULT_LABEL: &str = "korestra";

static LABEL: OnceLock<String> = OnceLock::new();

/// The label this process uses: the database's, once it is opened.
pub fn label() -> &'static str {
    LABEL.get_or_init(|| DEFAULT_LABEL.to_string())
}

/// The label this process uses, when one is set already.
pub fn current() -> Option<&'static str> {
    LABEL.get().map(String::as_str)
}

/// A label is 1 to 32 lower-case letters and digits, starting with a letter.
pub fn is_valid(label: &str) -> bool {
    let mut chars = label.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && label.len() <= 32
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

/// Use the label a database records. Refused when it is not a label, or when
/// this process already uses another one (something was derived before the
/// database was opened, or a second database carries another label).
pub fn use_label(label: &str) -> Result<(), String> {
    if !is_valid(label) {
        return Err("the database's stored-format label is not a label".into());
    }
    let current = LABEL.get_or_init(|| label.to_string());
    if current == label {
        Ok(())
    } else {
        Err(format!(
            "the database's stored formats carry the label '{label}', and this process already \
             uses '{current}': one process serves one label"
        ))
    }
}

/// The name a sealed value is bound to: a setting's name, its prefix being
/// the label's.
pub fn sealed_name(name: &str) -> Cow<'_, str> {
    let label = label();
    if label == DEFAULT_LABEL {
        return Cow::Borrowed(name);
    }
    let prefix = format!("{}_", DEFAULT_LABEL.to_ascii_uppercase());
    match name.strip_prefix(&prefix) {
        Some(rest) => Cow::Owned(format!("{}_{rest}", label.to_ascii_uppercase())),
        None => Cow::Borrowed(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert!(is_valid(DEFAULT_LABEL));
        assert!(is_valid("a1"));
        assert!(!is_valid(""));
        assert!(!is_valid("1a"));
        assert!(!is_valid("A"));
        assert!(!is_valid("a-b"));
        assert!(!is_valid(&"a".repeat(33)));
    }

    /// This test binary uses the default label: setting it again is fine,
    /// another one is refused, and names are sealed as they are.
    #[test]
    fn one_process_one_label() {
        assert_eq!(label(), DEFAULT_LABEL);
        assert!(use_label(DEFAULT_LABEL).is_ok());
        assert!(use_label("other").is_err());
        assert!(use_label("Not one").is_err());
        assert_eq!(sealed_name("KORESTRA_X"), "KORESTRA_X");
        assert_eq!(label(), DEFAULT_LABEL);
    }
}
