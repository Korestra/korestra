// SPDX-License-Identifier: Apache-2.0
//! Words a program that embeds the crate may put its own way: a message, a
//! hint or a line of the model's guide that names a place on its screens.
//! Each text has a key and the crate's own words; a program registers other
//! words for a key once at start ([`add_texts`]).

use std::collections::HashMap;
use std::sync::RwLock;

static TEXTS: RwLock<Option<HashMap<&'static str, &'static str>>> = RwLock::new(None);

/// Put `texts` (key, words) in force for this process.
pub fn add_texts(texts: &[(&'static str, &'static str)]) {
    if let Ok(mut all) = TEXTS.write() {
        let all = all.get_or_insert_with(HashMap::new);
        for (key, words) in texts {
            all.insert(key, words);
        }
    }
}

/// The words registered for `key`, else `fallback`.
pub fn text(key: &str, fallback: &'static str) -> &'static str {
    TEXTS
        .read()
        .ok()
        .and_then(|all| all.as_ref().and_then(|all| all.get(key).copied()))
        .unwrap_or(fallback)
}

#[cfg(test)]
mod tests {
    #[test]
    fn registered_words_win_over_the_fallback() {
        assert_eq!(super::text("texts.test.unset", "fallback"), "fallback");
        super::add_texts(&[("texts.test.set", "other words")]);
        assert_eq!(super::text("texts.test.set", "fallback"), "other words");
    }
}
