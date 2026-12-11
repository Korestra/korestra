// SPDX-License-Identifier: Apache-2.0
//! What people ask in the project's chat: the questions of the last 30
//! days, grouped by what they ask about, with how each was answered — for
//! the project agent to learn what to keep and how questions are answered.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgPool, Row};
use uuid::Uuid;

/// How far back questions count.
const WINDOW_DAYS: i64 = 30;

/// How one reply answered: `memory`, `references`, `live` or `not_known`.
pub fn answered_from(reply: &Value) -> Option<&'static str> {
    let kinds: BTreeSet<String> = reply["sections"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|s| s["citations"].as_array().cloned().unwrap_or_default())
        .filter_map(|c| c["kind"].as_str().map(String::from))
        .collect();
    let read_live = reply["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s["tool"].as_str())
        .any(|t| {
            [
                "github_",
                "confluence_",
                "jira_",
                "slack_",
                "drive_",
                "gchat_",
                "web_",
                "mcp__",
            ]
            .iter()
            .any(|p| t.starts_with(p))
        });
    if kinds.contains("live")
        || kinds.contains("code")
        || kinds.contains("web")
        || kinds.contains("mcp")
        || (read_live && kinds.is_empty())
    {
        Some("live")
    } else if reply["abstained"].as_bool() == Some(true) || (kinds.is_empty() && !read_live) {
        // Nothing cited: not known (a greeting is filtered out earlier).
        if reply["sections"].as_array().is_some_and(|s| !s.is_empty()) {
            Some("not_known")
        } else {
            None
        }
    } else if kinds.contains("source") {
        Some("references")
    } else if kinds.contains("claim") {
        Some("memory")
    } else {
        Some("not_known")
    }
}

/// One question as asked.
#[derive(Debug, Clone)]
pub struct Asked {
    pub text: String,
    pub at: DateTime<Utc>,
    pub how: Option<&'static str>,
}

/// A group of questions asked about the same thing.
#[derive(Debug, Clone)]
pub struct Question {
    terms: BTreeSet<String>,
    pub asks: Vec<Asked>,
}

impl Question {
    /// The latest wording.
    pub fn question(&self) -> &str {
        self.asks
            .iter()
            .max_by_key(|a| a.at)
            .map(|a| a.text.as_str())
            .unwrap_or("")
    }
    pub fn last(&self) -> DateTime<Utc> {
        self.asks
            .iter()
            .map(|a| a.at)
            .max()
            .unwrap_or_else(Utc::now)
    }
    pub fn how(&self) -> BTreeMap<&'static str, usize> {
        let mut out = BTreeMap::new();
        for h in self.asks.iter().filter_map(|a| a.how) {
            *out.entry(h).or_default() += 1;
        }
        out
    }
}

fn terms(text: &str) -> BTreeSet<String> {
    korestra_storage::answer::content_terms(text)
}

/// Whether two sets of words ask about the same thing: two or more words in
/// common, and 60 % of the shorter one's.
pub fn same_question(a: &BTreeSet<String>, b: &BTreeSet<String>) -> bool {
    let common = a.intersection(b).count();
    let shorter = a.len().min(b.len()).max(1);
    common >= 2 && common * 10 >= shorter * 6
}

/// Group the questions (oldest first) and keep those asked `min` times or
/// more, most asked first.
pub fn group(mut asked: Vec<Asked>, min: usize) -> Vec<Question> {
    asked.sort_by_key(|a| a.at);
    let mut groups: Vec<Question> = Vec::new();
    for a in asked {
        let t = terms(&a.text);
        // A greeting or a one-word message is not a question.
        if t.len() < 2 {
            continue;
        }
        match groups.iter_mut().find(|g| same_question(&g.terms, &t)) {
            Some(g) => g.asks.push(a),
            None => groups.push(Question {
                terms: t,
                asks: vec![a],
            }),
        }
    }
    groups.retain(|g| g.asks.len() >= min);
    groups.sort_by(|a, b| {
        b.asks
            .len()
            .cmp(&a.asks.len())
            .then(b.last().cmp(&a.last()))
    });
    groups
}

/// The project's questions of the window, each with the reply it got.
async fn asked(pool: &PgPool, tenant: Uuid, project: Uuid) -> Result<Vec<Asked>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT u.text, u.created_at, a.reply
           FROM chat_messages u
           JOIN chat_sessions s
             ON s.tenant_id = u.tenant_id AND s.project_id = u.project_id AND s.id = u.session_id
      LEFT JOIN chat_messages a
             ON a.tenant_id = u.tenant_id AND a.project_id = u.project_id
            AND a.session_id = u.session_id AND a.seq = u.seq + 1 AND a.role = 'assistant'
          WHERE u.tenant_id = $1 AND u.project_id = $2 AND u.role = 'user'
            AND u.created_at > NOW() - make_interval(days => $3)
            -- A custom agent's runs are tasks, often scheduled, not questions
            -- people keep asking.
            AND s.agent_id IS NULL",
    )
    .bind(tenant)
    .bind(project)
    .bind(WINDOW_DAYS as i32)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let reply: Option<Value> = r.get("reply");
            Asked {
                text: r.get("text"),
                at: r.get("created_at"),
                how: reply.as_ref().and_then(answered_from),
            }
        })
        .collect())
}

/// What people ask in chat over the window — every question, grouped, most
/// asked first, with how it was answered — for the project agent to learn
/// what to keep and how questions are answered.
pub async fn question_patterns(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    max: usize,
) -> Vec<String> {
    let asked = asked(pool, tenant, project).await.unwrap_or_default();
    group(asked, 1)
        .into_iter()
        .take(max)
        .map(|g| {
            let how = g
                .how()
                .iter()
                .map(|(h, n)| format!("{n} {}", h.replace('_', " ")))
                .collect::<Vec<_>>()
                .join(", ");
            let question: String = g.question().chars().take(300).collect();
            format!(
                "- asked {}×{}: {}",
                g.asks.len(),
                if how.is_empty() {
                    String::new()
                } else {
                    format!(" (answered: {how})")
                },
                question.split_whitespace().collect::<Vec<_>>().join(" ")
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use serde_json::json;

    fn a(text: &str, minutes: i64, how: &'static str) -> Asked {
        Asked {
            text: text.into(),
            at: Utc::now() - Duration::minutes(minutes),
            how: Some(how),
        }
    }

    #[test]
    fn questions_about_the_same_thing_are_grouped_and_greetings_are_not() {
        let groups = group(
            vec![
                a("Which header do API clients send the JWT in?", 50, "live"),
                a("thanks!", 45, "not_known"),
                a("What header carries the JWT for API clients?", 40, "memory"),
                a("When is the bank refund file published?", 30, "live"),
                a("which header is the JWT sent in by clients", 20, "live"),
            ],
            2,
        );
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(groups[0].asks.len(), 3);
        assert_eq!(
            groups[0].question(),
            "which header is the JWT sent in by clients"
        );
        assert_eq!(groups[0].how().get("live"), Some(&2));
    }

    #[test]
    fn a_reply_says_how_it_answered() {
        let cite = |kind: &str| json!({"sections": [{"text": "x", "citations": [{"kind": kind}]}]});
        assert_eq!(answered_from(&cite("claim")), Some("memory"));
        assert_eq!(answered_from(&cite("source")), Some("references"));
        assert_eq!(answered_from(&cite("live")), Some("live"));
        assert_eq!(
            answered_from(
                &json!({"abstained": true, "sections": [{"text": "not known", "citations": []}]})
            ),
            Some("not_known")
        );
        // Read live but cited nothing: it still needed the live read.
        assert_eq!(
            answered_from(&json!({"sections": [{"text": "x", "citations": []}],
                                  "steps": [{"tool": "jira_read_issue"}]})),
            Some("live")
        );
    }
}
