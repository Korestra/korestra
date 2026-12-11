// SPDX-License-Identifier: Apache-2.0
//! Personal talk is refused in code.
//!
//! The prompts already tell every agent that judgements of people, gossip
//! and private life are not project material; a model can ignore a prompt.
//! This rule backs it: a statement proposed for memory, its quotes, or an
//! item kept as a reference that judges a person or gossips about one is
//! refused with the reason. It is a fixed list of words tuned on fixtures —
//! it says "no" to a text, never scores a person, and keeps nothing about
//! who said what.

/// Traits that judge a person, not their work.
const TRAITS: &[&str] = &[
    "lazy",
    "useless",
    "incompetent",
    "stupid",
    "an idiot",
    "idiot",
    "a moron",
    "moron",
    "dumb",
    "clueless",
    "annoying",
    "rude",
    "arrogant",
    "toxic",
    "a jerk",
    "jerk",
    "hopeless",
    "pathetic",
    "worthless",
    "a joke",
    "a clown",
    "a nightmare to work with",
    "impossible to work with",
    "unbearable",
    "creepy",
    "a liar",
    "dishonest",
    "fat",
    "ugly",
    "crazy",
    "insane",
    "a snake",
];

/// Words that only say how much: skipped between "is" and the trait.
const INTENSIFIERS: &[&str] = &[
    "so",
    "really",
    "very",
    "totally",
    "such",
    "completely",
    "just",
    "too",
    "always",
    "being",
    "honestly",
    "pretty",
    "quite",
    "utterly",
    "absolutely",
    "a",
    "an",
];

/// Unconditional gossip and hostility phrases.
const GOSSIP: &[&str] = &[
    "between you and me",
    "don't tell anyone",
    "do not tell anyone",
    "keep this between us",
    "rumor has it",
    "rumour has it",
    "i heard that",
    "behind his back",
    "behind her back",
    "is dating",
    "are dating",
    "getting divorced",
    "was drunk",
    "got drunk",
    "hate working with",
    "can't stand him",
    "can't stand her",
    "cannot stand him",
    "cannot stand her",
    "i hate him",
    "i hate her",
    "badmouth",
];

/// Personal/family phrases that are gossip in casual chat, but legitimate in
/// HR, benefits, insurance, leave, visa or relocation policies.
const FAMILY_GOSSIP: &[&str] = &[
    "his wife",
    "her husband",
    "her boyfriend",
    "his girlfriend",
    "is pregnant",
];

/// Terms indicating HR / benefits / policy text rather than personal gossip.
const POLICY_CONTEXT: &[&str] = &[
    "policy",
    "policies",
    "benefit",
    "benefits",
    "coverage",
    "insurance",
    "health plan",
    "medical plan",
    "parental leave",
    "maternity",
    "paternity",
    "family leave",
    "sick leave",
    "entitled",
    "eligible",
    "eligibility",
    "employee",
    "employees",
    "dependent",
    "dependents",
    "spouse",
    "handbook",
    "reimbursement",
    "relocation",
    "allowance",
    "visa",
    "stipend",
];

/// Determiners/modifiers before a word that indicate a thing/system rather than a named person.
const THING_DETERMINERS: &[&str] = &[
    "the", "a", "an", "this", "that", "these", "those", "our", "your", "their", "my", "its",
    "each", "every", "any", "some", "old", "new", "legacy", "current", "next", "previous",
];

/// Capitalized words that are not person names (common words + technical/product nouns).
const NOT_NAMES: &[&str] = &[
    "the",
    "this",
    "that",
    "these",
    "those",
    "it",
    "its",
    "our",
    "your",
    "their",
    "my",
    "a",
    "an",
    "we",
    "i",
    "you",
    "everything",
    "nothing",
    "something",
    "everyone",
    "nobody",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
    "today",
    "tomorrow",
    "yesterday",
    "here",
    "there",
    "what",
    "which",
    "who",
    "why",
    "how",
    "when",
    "where",
    "if",
    "and",
    "but",
    "or",
    "so",
    "also",
    // Technical, product, infrastructure, and domain nouns frequently capitalized.
    "postgres",
    "postgresql",
    "mysql",
    "sqlite",
    "redis",
    "kafka",
    "rabbit",
    "rabbitmq",
    "docker",
    "kubernetes",
    "terraform",
    "ansible",
    "nginx",
    "envoy",
    "caddy",
    "prometheus",
    "grafana",
    "sentry",
    "datadog",
    "github",
    "gitlab",
    "bitbucket",
    "jira",
    "confluence",
    "slack",
    "linear",
    "notion",
    "figma",
    "bedrock",
    "openai",
    "anthropic",
    "claude",
    "gemini",
    "ollama",
    "rust",
    "cargo",
    "python",
    "node",
    "nodejs",
    "typescript",
    "javascript",
    "react",
    "vite",
    "webpack",
    "linux",
    "macos",
    "windows",
    "ubuntu",
    "debian",
    "alpine",
    "latency",
    "throughput",
    "memory",
    "disk",
    "network",
    "bandwidth",
    "storage",
    "database",
    "schema",
    "migration",
    "migrations",
    "deploy",
    "pipeline",
    "build",
    "release",
    "staging",
    "cluster",
    "service",
    "server",
    "client",
    "browser",
    "frontend",
    "backend",
    "gateway",
    "proxy",
    "router",
    "queue",
    "worker",
    "cache",
    "index",
    "search",
    "query",
    "sync",
    "backup",
    "restore",
    "billing",
    "checkout",
    "invoice",
    "refund",
    "refunds",
    "payment",
    "payments",
    "refactor",
    "config",
    "setup",
    "upgrade",
    "rollback",
    "scheduler",
    "webhook",
    "webhooks",
    "timeout",
    "retry",
    "retries",
    "vector",
    "vectors",
    "retrieval",
    "startup",
    "shutdown",
    "failover",
    "policy",
    "process",
    "workflow",
    "backlog",
    "sprint",
    "ticket",
    "tickets",
    "issue",
    "issues",
    "branch",
    "commit",
    "merge",
    "diff",
    "review",
    "inbox",
    "dashboard",
    "report",
    "export",
    "import",
    "upload",
    "download",
    "session",
    "token",
    "cookie",
    "secret",
    "password",
    "login",
    "signup",
    "quota",
    "limit",
    "cost",
    "spend",
    "usage",
    "error",
    "crash",
    "bug",
    "patch",
    "test",
    "tests",
    "suite",
    "spec",
    "docs",
    "guide",
    "script",
    "tool",
    "plugin",
    "connector",
    "agent",
    "model",
    "prompt",
    "response",
    "stream",
    "chunk",
    "batch",
    "table",
    "column",
    "file",
    "folder",
    "path",
    "link",
    "page",
    "channel",
    "thread",
    "message",
    "comment",
    "project",
    "workspace",
    "tenant",
    "account",
    "system",
    "platform",
    "product",
    "feature",
    "module",
    "package",
    "crate",
    "library",
    "framework",
    "runtime",
    "compiler",
    "linter",
    "parser",
    "driver",
    "adapter",
    "handler",
    "endpoint",
    "route",
    "cron",
    "schedule",
    "job",
    "task",
    "step",
    "turn",
    "loop",
    "state",
    "status",
    "health",
    "audit",
    "trace",
    "log",
    "logs",
    "metric",
    "metrics",
    "alert",
    "incident",
    "outage",
    "scale",
];

fn looks_like_abstract_noun(lower: &str) -> bool {
    lower.len() >= 6
        && [
            "tion", "sion", "ment", "ness", "ity", "ance", "ence", "ing", "ism", "ware", "base",
            "ency", "ancy",
        ]
        .iter()
        .any(|suf| lower.ends_with(suf))
}

fn is_sentence_start(words: &[&str], idx: usize) -> bool {
    idx == 0
        || words[idx - 1]
            .chars()
            .last()
            .is_some_and(|c| matches!(c, '.' | '!' | '?' | ':' | ';' | '\n'))
}

/// Who a word before "is" refers to: a pronoun for a person, an
/// @mention, or a capitalized name (not a technical/abstract noun or preceded
/// by a thing determiner).
fn is_person(words: &[&str], idx: usize, word: &str) -> bool {
    let w = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '@');
    if w.is_empty() {
        return false;
    }
    let lower = w.to_lowercase();
    if matches!(lower.as_str(), "he" | "she" | "him" | "her") {
        return true;
    }
    if w.starts_with('@') && w.len() > 1 {
        return true;
    }
    if idx > 0 {
        let prev = words[idx - 1]
            .to_lowercase()
            .trim_matches(|c: char| !c.is_alphanumeric())
            .to_string();
        if THING_DETERMINERS.contains(&prev.as_str()) {
            return false;
        }
    }
    let mut chars = w.chars();
    let first = chars.next().unwrap_or(' ');
    let rest: String = chars.collect();
    if !(first.is_uppercase()
        && !rest.is_empty()
        && rest.chars().all(|c| c.is_lowercase() || c == '\'')
        && !NOT_NAMES.contains(&lower.as_str()))
    {
        return false;
    }
    if is_sentence_start(words, idx) && looks_like_abstract_noun(&lower) {
        return false;
    }
    true
}

/// Why `text` is personal talk about a person, or `None` when it is not.
pub fn why_personal(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    if let Some(g) = GOSSIP.iter().find(|g| lower.contains(*g)) {
        return Some(format!("it is gossip or private life (\"{g}\")"));
    }
    let in_policy_context = POLICY_CONTEXT.iter().any(|p| lower.contains(*p));
    if !in_policy_context {
        if let Some(g) = FAMILY_GOSSIP.iter().find(|g| lower.contains(*g)) {
            return Some(format!("it is gossip or private life (\"{g}\")"));
        }
    }
    // "<person> is/was/seems/'s [so/really/…] <trait>".
    let words: Vec<&str> = text.split_whitespace().collect();
    for (i, w) in words.iter().enumerate() {
        let (person, verb_at) = if let Some(name) = w.strip_suffix("'s").or(w.strip_suffix("’s"))
        {
            (name, i)
        } else {
            (*w, i + 1)
        };
        if !is_person(&words, i, person) {
            continue;
        }
        let verb_ok = verb_at == i
            || words.get(verb_at).is_some_and(|v| {
                matches!(
                    v.to_lowercase()
                        .trim_matches(|c: char| !c.is_alphanumeric()),
                    "is" | "was" | "seems" | "looks" | "acts" | "are" | "were" | "sounds"
                )
            });
        if !verb_ok {
            continue;
        }
        let mut j = verb_at + 1;
        while words
            .get(j)
            .is_some_and(|x| INTENSIFIERS.contains(&x.to_lowercase().as_str()))
        {
            j += 1;
        }
        let tail: String = words
            .get(j..(j + 5).min(words.len()))
            .unwrap_or(&[])
            .join(" ")
            .to_lowercase();
        if let Some(t) = TRAITS.iter().find(|t| {
            tail == **t
                || tail.starts_with(&format!("{t} "))
                || tail.starts_with(&format!("{t},"))
                || tail.starts_with(&format!("{t}."))
                || tail.starts_with(&format!("{t}!"))
        }) {
            return Some(format!(
                "it judges a person (\"{} … {t}\"), not the work",
                person.trim_matches(|c: char| !c.is_alphanumeric() && c != '@')
            ));
        }
    }
    None
}

/// The refusal a proposal or a keep gets.
pub fn refusal(what: &str, why: &str) -> String {
    format!(
        "not {what}: {why}. Personal talk is not project material — keep and propose only the \
         project's facts, in project terms"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn judgements_of_people_and_gossip_are_personal_talk() {
        for t in [
            "Raj is lazy and never finishes anything.",
            "honestly Raj is so lazy, but the kiln moves to April",
            "@sam is an idiot",
            "She is really annoying in meetings.",
            "Between you and me, Priya is getting divorced.",
            "Alex's useless, ignore him",
            "I heard that the CFO was drunk at the party",
            "Dana seems totally incompetent",
        ] {
            assert!(why_personal(t).is_some(), "personal: {t}");
        }
    }

    #[test]
    fn work_discussion_that_mentions_people_is_not() {
        for t in [
            "Raj owns the kiln release and signed off the plan.",
            "The old API is useless for bulk exports.",
            "Alex said the vendor portal is slow.",
            "Our deploy process is broken on Fridays.",
            "Priya approved the design; Sam reviews the budget.",
            "The kiln release moves to April.",
            "API is useless without the token header.",
            "May is the month we ship.",
            "This is a joke of a spec: it has no acceptance criteria.",
            "Postgres is lazy about vacuuming dead tuples unless autovacuum is tuned.",
            "Latency is insane under bursty write load.",
            "Migration is a nightmare to work with on large tables.",
            "Caching is useless when keys include timestamps.",
            "The health plan policy lets an employee enroll his wife or her husband as a dependent.",
            "Parental leave benefits apply when an employee or his wife is pregnant.",
        ] {
            assert_eq!(why_personal(t), None, "work: {t}");
        }
    }
}
