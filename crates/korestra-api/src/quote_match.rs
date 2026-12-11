// SPDX-License-Identifier: Apache-2.0
//! Finding a model's quote in what an item says (`propose_memory`,
//! `settle_conflict`): verbatim, but not undone by how the words reached the
//! model or came back from it.
//!
//! Compared as: whitespace runs are one space; typographic quotes, dashes
//! and ellipses are their plain forms; invisible characters are nothing. A
//! quote may also come back with a file's line numbers (`  12| `), with
//! `\n` written out, or wrapped in quotation marks. What is stored is the
//! passage as the ITEM says it, character for character — never the model's
//! retyping of it.

/// A text as quotes are compared with it, and, for each of its characters,
/// the bytes of the original it stands for.
struct Folded<'a> {
    original: &'a str,
    text: String,
    from: Vec<(usize, usize)>,
}

fn plain(c: char) -> Option<&'static str> {
    Some(match c {
        '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}' | '\u{00AD}' => "",
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' | '\u{2032}' | '\u{02BC}' => "'",
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' | '\u{2033}' | '\u{00AB}'
        | '\u{00BB}' => "\"",
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
        | '\u{2212}' => "-",
        '\u{2026}' => "...",
        _ => return None,
    })
}

fn fold(original: &str) -> Folded<'_> {
    let mut text = String::with_capacity(original.len());
    let mut from = Vec::with_capacity(original.len());
    let mut space: Option<(usize, usize)> = None;
    for (i, c) in original.char_indices() {
        let end = i + c.len_utf8();
        if c.is_whitespace() {
            space = Some(space.map_or((i, end), |(s, _)| (s, end)));
            continue;
        }
        let mapped = plain(c);
        if mapped == Some("") {
            continue;
        }
        if let Some(s) = space.take() {
            if !text.is_empty() {
                text.push(' ');
                from.push(s);
            }
        }
        match mapped {
            Some(p) => p.chars().for_each(|p| {
                text.push(p);
                from.push((i, end));
            }),
            None => {
                text.push(c);
                from.push((i, end));
            }
        }
    }
    Folded {
        original,
        text,
        from,
    }
}

impl Folded<'_> {
    /// The original passage `needle` (already folded) stands for.
    fn find(&self, needle: &str) -> Option<&str> {
        if needle.is_empty() {
            return None;
        }
        let at = self.text.find(needle)?;
        let first = self.text[..at].chars().count();
        let last = first + needle.chars().count() - 1;
        Some(&self.original[self.from[first].0..self.from[last].1])
    }
}

/// The ways a quote may have come back: as given, with `\n` written out
/// undone, without a file's line numbers, without wrapping quotation marks.
fn readings(quote: &str) -> Vec<String> {
    let mut out = vec![quote.to_string()];
    if quote.contains('\\') {
        let unescaped = quote
            .replace("\\r\\n", "\n")
            .replace("\\n", "\n")
            .replace("\\t", "\t")
            .replace("\\\"", "\"");
        out.push(unescaped);
    }
    for q in out.clone() {
        if let Some(bare) = without_line_numbers(&q) {
            out.push(bare);
        }
    }
    for q in out.clone() {
        let t = fold(q.trim()).text;
        let wrapped = ["\"", "'"]
            .iter()
            .any(|m| t.len() > 2 && t.starts_with(m) && t.ends_with(m));
        if wrapped {
            let mut chars = q.trim().chars();
            chars.next();
            chars.next_back();
            out.push(chars.as_str().to_string());
        }
    }
    out.dedup();
    out
}

/// `   12| code` → `code`, when every line that has words carries a number.
fn without_line_numbers(quote: &str) -> Option<String> {
    let strip = |l: &str| -> Option<String> {
        let t = l.trim_start();
        let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
        let rest = t[digits..].strip_prefix('|')?;
        (digits > 0).then(|| rest.strip_prefix(' ').unwrap_or(rest).to_string())
    };
    let lines: Vec<&str> = quote.lines().collect();
    if !lines.iter().any(|l| strip(l).is_some()) {
        return None;
    }
    lines
        .iter()
        .map(|l| {
            if l.trim().is_empty() {
                Some(String::new())
            } else {
                strip(l)
            }
        })
        .collect::<Option<Vec<_>>>()
        .map(|l| l.join("\n"))
}

/// The passage of one of `texts` that `quote` is, exactly as that text says
/// it; otherwise where the quote stops matching, for the model to correct.
pub(crate) fn find_quote(texts: &[&str], quote: &str) -> Result<String, String> {
    let folded: Vec<Folded> = texts.iter().map(|t| fold(t)).collect();
    let readings = readings(quote);
    for r in &readings {
        let needle = fold(r.trim()).text;
        if let Some(p) = folded.iter().find_map(|f| f.find(&needle)) {
            return Ok(p.to_string());
        }
    }
    Err(miss(&folded, &readings))
}

const SHOWN_CHARS: usize = 80;

/// Where the closest reading stops matching: the item's next words beside
/// the quote's.
fn miss(folded: &[Folded], readings: &[String]) -> String {
    let mut best: Option<(usize, usize, String)> = None; // (matched chars, text, needle)
    for r in readings {
        let needle = fold(r.trim()).text;
        let ends: Vec<usize> = needle.char_indices().map(|(i, _)| i).skip(1).collect();
        for (t, f) in folded.iter().enumerate() {
            // The longest prefix found: found prefixes only get shorter.
            let (mut lo, mut hi) = (0, ends.len());
            while lo < hi {
                let mid = (lo + hi).div_ceil(2);
                if f.text.contains(&needle[..ends[mid - 1]]) {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            if best.as_ref().is_none_or(|(n, _, _)| lo > *n) {
                best = Some((lo, t, needle.clone()));
            }
        }
    }
    let joined = readings
        .iter()
        .any(|r| r.contains("...") || r.contains('\u{2026}'));
    let joined = if joined {
        " Give separate passages as separate evidence entries, never joined with \"…\"."
    } else {
        ""
    };
    let Some((matched, t, needle)) = best.filter(|(n, _, _)| *n >= 12) else {
        return format!(
            "no passage of it begins with these words: quote one continuous passage of the \
             item's own words, as its read showed them — not a summary, and not words from \
             another item.{joined}"
        );
    };
    let f = &folded[t];
    let prefix: String = needle.chars().take(matched).collect();
    let at = f.text[..f.text.find(&prefix).unwrap_or(0)].chars().count();
    let next = at + matched;
    let item_next = f
        .from
        .get(next)
        .map(|(s, _)| {
            let end = f
                .from
                .get(next + SHOWN_CHARS)
                .map_or(f.original.len(), |(s, _)| *s);
            f.original[*s..end].to_string()
        })
        .unwrap_or_default();
    let item_next = crate::distill::withhold_secret_lines(&item_next).0;
    let tail: String = prefix
        .chars()
        .skip(matched.saturating_sub(40))
        .collect::<String>();
    let quote_next: String = needle.chars().skip(matched).take(SHOWN_CHARS).collect();
    if item_next.is_empty() || korestra_model::contains_secret_shape(&item_next) {
        return format!(
            "it matches up to \"…{tail}\", where the item ends but the quote goes on \
             \"{quote_next}\".{joined}"
        );
    }
    format!(
        "it matches up to \"…{tail}\"; there the item goes on \"{item_next}\" but the quote \
         goes on \"{quote_next}\".{joined}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_items_own_characters_are_kept_whatever_the_model_typed() {
        let text = "He said \u{201C}ship it\u{201D} \u{2014} and\u{00A0}we did\u{2026}";
        assert_eq!(
            find_quote(&[text], "He said \"ship it\" - and we did...").unwrap(),
            text
        );
        assert_eq!(
            find_quote(&["a\n\n  b   c"], "a b\nc").unwrap(),
            "a\n\n  b   c"
        );
    }

    #[test]
    fn line_numbers_escapes_and_wrapping_marks_are_how_the_quote_came_back() {
        let file = "fn main() {\n    run();\n}\n";
        assert_eq!(
            find_quote(&[file], "   1| fn main() {\n   2|     run();").unwrap(),
            "fn main() {\n    run();"
        );
        assert_eq!(
            find_quote(&[file], "fn main() {\\n    run();").unwrap(),
            "fn main() {\n    run();"
        );
        assert_eq!(
            find_quote(
                &["we chose PostgreSQL"],
                "\u{201C}we chose PostgreSQL\u{201D}"
            )
            .unwrap(),
            "we chose PostgreSQL"
        );
    }

    #[test]
    fn any_of_the_texts_may_hold_it_but_one_passage_never_spans_two() {
        assert_eq!(
            find_quote(&["record", "Title\n\nbody"], "Title body").unwrap(),
            "Title\n\nbody"
        );
        assert!(find_quote(&["one", "two"], "one two").is_err());
    }

    #[test]
    fn a_miss_says_where_it_stops_matching_in_the_items_words() {
        let e = find_quote(
            &["refunds are reconciled nightly from the bank file"],
            "refunds are reconciled weekly from the bank file",
        )
        .unwrap_err();
        assert!(e.contains("…refunds are reconciled "), "{e}");
        assert!(e.contains("goes on \"nightly from the bank file\""), "{e}");
        assert!(e.contains("goes on \"weekly from the bank file\""), "{e}");

        let e = find_quote(&["alpha beta"], "something else entirely").unwrap_err();
        assert!(
            e.contains("no passage of it begins with these words"),
            "{e}"
        );

        let e = find_quote(
            &["the first part of it. Much later, the second part."],
            "the first part of it … the second part.",
        )
        .unwrap_err();
        assert!(e.contains("never joined"), "{e}");
    }
}
