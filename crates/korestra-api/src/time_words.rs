// SPDX-License-Identifier: Apache-2.0
//! Relative times stay in the source's words.
//!
//! "By the end of the month" read in September and again in November is two
//! different dates; a statement that froze it into "30 September" is wrong
//! the second time and looks certain the first. A statement keeps the
//! source's words; a date worked out from them is a separate field marked
//! inferred, and may be unknown. Deterministic: no model decides this.

/// A calendar date written in a text: day and month, and the year when
/// written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenDate {
    pub year: Option<i32>,
    pub month: u32,
    pub day: u32,
    /// As written.
    pub raw: String,
}

impl WrittenDate {
    /// The same day as `other`, as far as both say (a missing year matches).
    fn same_day(&self, other: &WrittenDate) -> bool {
        self.month == other.month
            && self.day == other.day
            && match (self.year, other.year) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            }
    }
}

const MONTHS: [(&str, u32); 21] = [
    ("january", 1),
    ("february", 2),
    ("march", 3),
    ("april", 4),
    ("may", 5),
    ("june", 6),
    ("july", 7),
    ("august", 8),
    ("september", 9),
    ("october", 10),
    ("november", 11),
    ("december", 12),
    ("jan", 1),
    ("feb", 2),
    ("mar", 3),
    ("apr", 4),
    ("jun", 6),
    ("jul", 7),
    ("aug", 8),
    ("sep", 9),
    ("sept", 9),
];

fn month_of(word: &str) -> Option<u32> {
    let w = word.trim_end_matches('.');
    MONTHS
        .iter()
        .find(|(m, _)| *m == w)
        .map(|(_, n)| *n)
        .or(match w {
            "oct" => Some(10),
            "nov" => Some(11),
            "dec" => Some(12),
            _ => None,
        })
}

/// A day of the month: `7`, `07`, `7th`, `21st`.
fn day_of(word: &str) -> Option<u32> {
    let digits: String = word.chars().take_while(|c| c.is_ascii_digit()).collect();
    let rest = &word[digits.len()..];
    if digits.is_empty() || !matches!(rest, "" | "st" | "nd" | "rd" | "th" | ",") {
        return None;
    }
    digits.parse().ok().filter(|d| (1..=31).contains(d))
}

fn year_of(word: &str) -> Option<i32> {
    let w = word.trim_end_matches([',', '.']);
    (w.len() == 4 && w.chars().all(|c| c.is_ascii_digit()))
        .then(|| w.parse().ok())
        .flatten()
        .filter(|y| (1900..=2200).contains(y))
}

/// Every calendar date written in `text`: `2026-10-31`, `31/10/2026`,
/// `31 October 2026`, `October 31, 2026`, `Oct 31` (no year).
pub fn dates_in(text: &str) -> Vec<WrittenDate> {
    let lower = text.to_lowercase();
    let mut out = Vec::new();
    let valid_ymd = |y: i32, m: u32, d: u32| chrono::NaiveDate::from_ymd_opt(y, m, d).is_some();
    // Numeric: yyyy-mm-dd, d/m/yyyy or m/d/yyyy (both readings kept).
    for token in lower.split(|c: char| c.is_whitespace() || "(),;".contains(c)) {
        let t = token.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        // Require one uniform separator (`-`, `/` or `.`). Reject mixed separators
        // and reject semver-like dotted triples (`1.2.14`, `16.4.20`) that have no
        // 4-digit year.
        let sep = if t.contains('-') && !t.contains('/') && !t.contains('.') {
            '-'
        } else if t.contains('/') && !t.contains('-') && !t.contains('.') {
            '/'
        } else if t.contains('.') && !t.contains('-') && !t.contains('/') {
            '.'
        } else {
            continue;
        };
        let parts: Vec<&str> = t.split(sep).collect();
        if parts.len() == 3
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        {
            if sep == '.' && parts[0].len() != 4 && parts[2].len() != 4 {
                continue;
            }
            let n: Vec<i64> = parts.iter().filter_map(|p| p.parse().ok()).collect();
            if n.len() != 3 {
                continue;
            }
            let push = |out: &mut Vec<WrittenDate>, y: i64, m: i64, d: i64| {
                let year = if y < 100 { 2000 + y } else { y } as i32;
                if (1900..=2200).contains(&year)
                    && (1..=12).contains(&m)
                    && (1..=31).contains(&d)
                    && valid_ymd(year, m as u32, d as u32)
                {
                    out.push(WrittenDate {
                        year: Some(year),
                        month: m as u32,
                        day: d as u32,
                        raw: t.to_string(),
                    });
                }
            };
            if parts[0].len() == 4 {
                push(&mut out, n[0], n[1], n[2]);
            } else if parts[2].len() == 4 || parts[2].len() == 2 {
                push(&mut out, n[2], n[1], n[0]);
                if n[0] != n[1] {
                    push(&mut out, n[2], n[0], n[1]);
                }
            }
        }
    }
    // Words: "31 October 2026", "October 31, 2026", "Oct 31".
    let words: Vec<&str> = lower
        .split(|c: char| c.is_whitespace() || "();".contains(c))
        .filter(|w| !w.is_empty())
        .collect();
    for (i, w) in words.iter().enumerate() {
        let Some(month) = month_of(w.trim_end_matches(',')) else {
            continue;
        };
        // "may" is a word too: only a month beside a day number counts.
        let before = i.checked_sub(1).and_then(|j| day_of(words[j]));
        let after = words.get(i + 1).and_then(|x| day_of(x));
        let (day, year_at) = match (before, after) {
            (Some(d), _) => (d, i + 1),
            (None, Some(d)) => (d, i + 2),
            _ => continue,
        };
        let year = words.get(year_at).and_then(|x| year_of(x));
        if !valid_ymd(year.unwrap_or(2024), month, day) {
            continue;
        }
        let start = if before.is_some() { i - 1 } else { i };
        let end = if year.is_some() { year_at } else { year_at - 1 };
        out.push(WrittenDate {
            year,
            month,
            day,
            raw: words[start..=end.min(words.len() - 1)].join(" "),
        });
    }
    out
}

/// Words that place something in time relative to when they were said.
const RELATIVE: &[&str] = &[
    "end of the month",
    "end of month",
    "end of this month",
    "end of next month",
    "end of the week",
    "end of week",
    "end of this week",
    "end of the quarter",
    "end of quarter",
    "end of this quarter",
    "end of the year",
    "end of year",
    "end of this year",
    "end of the sprint",
    "end of this sprint",
    "start of next month",
    "beginning of next month",
    "next week",
    "next month",
    "next quarter",
    "next year",
    "next sprint",
    "next release",
    "this week",
    "this month",
    "this quarter",
    "this year",
    "this sprint",
    "last week",
    "last month",
    "tomorrow",
    "today",
    "tonight",
    "yesterday",
    "day after tomorrow",
    "in two weeks",
    "in a week",
    "in a month",
    "in a few days",
    "in a couple of weeks",
    "within a week",
    "within a month",
    "eod",
    "eow",
    "eom",
    "eoq",
    "eoy",
    "by monday",
    "by tuesday",
    "by wednesday",
    "by thursday",
    "by friday",
    "by saturday",
    "by sunday",
    "next monday",
    "next tuesday",
    "next wednesday",
    "next thursday",
    "next friday",
    "this monday",
    "this tuesday",
    "this wednesday",
    "this thursday",
    "this friday",
];

/// The relative time phrases in `text`, as written there (longest first).
pub fn relative_phrases(text: &str) -> Vec<String> {
    // Map each byte of `lower` back to its originating byte range in `text`
    // so characters whose lowercase form changes UTF-8 byte length (e.g. `İ`, `K`)
    // never panic when slicing `text`.
    let mut lower = String::with_capacity(text.len());
    let mut lower_to_orig: Vec<(usize, usize)> = Vec::with_capacity(text.len());
    for (orig_start, ch) in text.char_indices() {
        let orig_end = orig_start + ch.len_utf8();
        for lc in ch.to_lowercase() {
            let len = lc.len_utf8();
            lower.push(lc);
            for _ in 0..len {
                lower_to_orig.push((orig_start, orig_end));
            }
        }
    }
    let slice_orig = |s: usize, e: usize| -> String {
        if s < e && e <= lower_to_orig.len() {
            let orig_s = lower_to_orig[s].0;
            let orig_e = lower_to_orig[e - 1].1;
            if let Some(sub) = text.get(orig_s..orig_e) {
                return sub.to_string();
            }
        }
        lower.get(s..e).unwrap_or_default().to_string()
    };
    let mut found: Vec<String> = Vec::new();
    let mut phrases: Vec<&str> = RELATIVE.to_vec();
    phrases.sort_by_key(|p| std::cmp::Reverse(p.len()));
    for p in phrases {
        let mut from = 0;
        while let Some(at) = lower[from..].find(p) {
            let s = from + at;
            let e = s + p.len();
            let edge_before =
                s == 0 || !lower[..s].chars().last().is_some_and(char::is_alphanumeric);
            let edge_after =
                e == lower.len() || !lower[e..].chars().next().is_some_and(char::is_alphanumeric);
            if edge_before && edge_after && !found.iter().any(|f| f.to_lowercase().contains(p)) {
                found.push(slice_orig(s, e));
            }
            from = e;
        }
    }
    // "in 3 days", "in 2 weeks", "within 10 days".
    let words: Vec<&str> = lower.split_whitespace().collect();
    for w in words.windows(3) {
        if matches!(w[0], "in" | "within")
            && w[1].chars().all(|c| c.is_ascii_digit())
            && matches!(
                w[2].trim_end_matches(|c: char| !c.is_alphanumeric()),
                "day" | "days" | "week" | "weeks" | "month" | "months"
            )
        {
            found.push(w.join(" ").trim_end_matches(['.', ',']).to_string());
        }
    }
    found
}

/// When a statement says something happens, as stored beside it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TimeFields {
    /// The source's own words for the time, copied from a quote.
    pub words: Option<String>,
    /// A date (YYYY-MM-DD), when one is known.
    pub date: Option<String>,
    /// `stated` (a quote writes it) | `inferred` (worked out from the words).
    pub basis: Option<String>,
}

fn iso(d: &WrittenDate) -> Option<String> {
    d.year
        .map(|y| format!("{y:04}-{:02}-{:02}", d.month, d.day))
}

/// Check a proposed statement against its quotes: a calendar date in the
/// statement must be written in a quote. `when` (the source's words) must
/// be in a quote; `date` (YYYY-MM-DD) is what the proposer worked out.
/// Returns the time fields to keep beside the statement, or why it is
/// refused.
pub fn check(
    statement: &str,
    quotes: &[&str],
    when: Option<&str>,
    date: Option<&str>,
) -> Result<TimeFields, String> {
    let quoted: Vec<WrittenDate> = quotes.iter().flat_map(|q| dates_in(q)).collect();
    let relative: Vec<String> = quotes.iter().flat_map(|q| relative_phrases(q)).collect();
    for d in dates_in(statement) {
        if quoted.iter().any(|q| q.same_day(&d)) {
            continue;
        }
        return Err(match relative.first() {
            Some(words) => format!(
                "the statement gives the date \"{}\" but the source says \"{words}\": keep the \
                 source's words in the statement (write \"{words}\", never a calendar date it \
                 did not write) and give a date you worked out as \"date\" (YYYY-MM-DD) with \
                 \"when\": \"{words}\" — it is kept as worked out, not as what the source said",
                d.raw
            ),
            None => format!(
                "the statement gives the date \"{}\", which no quote writes: quote where the \
                 source states it, or leave the date out",
                d.raw
            ),
        });
    }
    let mut fields = TimeFields::default();
    if let Some(w) = when.map(str::trim).filter(|w| !w.is_empty()) {
        let lw = w.to_lowercase();
        if !quotes.iter().any(|q| q.to_lowercase().contains(&lw)) {
            return Err(format!(
                "\"when\" must be the source's own words, copied from a quote: \"{w}\" is in none"
            ));
        }
        fields.words = Some(w.to_string());
    } else if let Some(p) = relative
        .iter()
        .find(|p| statement.to_lowercase().contains(&p.to_lowercase()))
    {
        fields.words = Some(p.clone());
    }
    if let Some(raw) = date.map(str::trim).filter(|d| !d.is_empty()) {
        let parsed = chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d")
            .map_err(|_| format!("\"date\" must be YYYY-MM-DD, not \"{raw}\""))?;
        let as_written = WrittenDate {
            year: Some(chrono::Datelike::year(&parsed)),
            month: chrono::Datelike::month(&parsed),
            day: chrono::Datelike::day(&parsed),
            raw: raw.to_string(),
        };
        fields.date = Some(parsed.format("%Y-%m-%d").to_string());
        fields.basis = Some(if quoted.iter().any(|q| q.same_day(&as_written)) {
            "stated".into()
        } else {
            "inferred".into()
        });
    } else if let Some(d) = dates_in(statement).first() {
        // The statement writes a date a quote writes: stated.
        fields.date = iso(d);
        fields.basis = fields.date.as_ref().map(|_| "stated".into());
    }
    Ok(fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_found_however_they_are_written() {
        let ds = |t: &str| {
            dates_in(t)
                .into_iter()
                .map(|d| (d.year, d.month, d.day))
                .collect::<Vec<_>>()
        };
        assert_eq!(ds("ships 2026-10-31."), vec![(Some(2026), 10, 31)]);
        assert_eq!(ds("on 31 October 2026"), vec![(Some(2026), 10, 31)]);
        assert_eq!(ds("on October 31, 2026"), vec![(Some(2026), 10, 31)]);
        assert_eq!(ds("by Oct 31st"), vec![(None, 10, 31)]);
        assert!(ds("31/10/2026").contains(&(Some(2026), 10, 31)));
        assert!(ds("You may go. In 2027 we grow.").is_empty(), "not dates");
        assert!(ds("version 1.2.3 and 3 people").is_empty());
    }

    #[test]
    fn relative_times_are_found_as_written() {
        assert_eq!(
            relative_phrases("We ship by the End of the Month, then rest."),
            vec!["End of the Month".to_string()]
        );
        assert_eq!(relative_phrases("done in 3 weeks."), vec!["in 3 weeks"]);
        assert!(relative_phrases("the todays list").is_empty(), "word edges");
    }

    #[test]
    fn a_date_the_source_did_not_write_is_refused_and_its_words_kept() {
        let quote = "we ship the kiln upgrade by the end of the month";
        let refused = check(
            "The kiln upgrade ships on 30 September 2026.",
            &[quote],
            None,
            None,
        )
        .unwrap_err();
        assert!(
            refused.contains("\"by the end of the month\"") || refused.contains("end of the month"),
            "{refused}"
        );
        let kept = check(
            "The kiln upgrade ships by the end of the month.",
            &[quote],
            Some("by the end of the month"),
            Some("2026-09-30"),
        )
        .unwrap();
        assert_eq!(kept.words.as_deref(), Some("by the end of the month"));
        assert_eq!(kept.date.as_deref(), Some("2026-09-30"));
        assert_eq!(kept.basis.as_deref(), Some("inferred"));
        // A date the quote writes is stated.
        let stated = check(
            "The kiln upgrade ships on 30 September 2026.",
            &["ship the kiln upgrade on 2026-09-30"],
            None,
            None,
        )
        .unwrap();
        assert_eq!(stated.basis.as_deref(), Some("stated"));
        // "when" must be the source's words.
        assert!(check("Ships soon.", &[quote], Some("by Halloween"), None).is_err());
        assert!(check("Ships soon.", &[quote], None, Some("30/09/2026")).is_err());
        // No date, no words: nothing to keep.
        assert_eq!(
            check("Refunds are nightly.", &["refunds are nightly"], None, None).unwrap(),
            TimeFields::default()
        );
    }

    #[test]
    fn relative_phrases_handles_utf8_case_expansion_without_panic() {
        let p = relative_phrases("İstanbul team ships tomorrow and \u{212A}elvin ships next week.");
        assert_eq!(p, vec!["next week", "tomorrow"]);
    }

    #[test]
    fn semver_triples_and_invalid_calendar_dates_are_not_dates() {
        assert!(dates_in("Upgraded to 1.2.14 and Node 16.4.20.").is_empty());
        assert!(dates_in("Ships on 2026-02-31 or Feb 31 or April 31, 2026.").is_empty());
        assert!(dates_in("Not a date: 2026-02-29.").is_empty());
        assert_eq!(dates_in("Valid leap day: Feb 29 and 2024-02-29.").len(), 2);
        assert_eq!(dates_in("European date: 31.10.2026.").len(), 1);
    }
}
