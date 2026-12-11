// SPDX-License-Identifier: Apache-2.0
//! Shared fixture for the chat tests: a real ledger with one approved claim
//! (cited to a Slack decision), a Slack message carrying a credential, and an
//! unreviewed GitHub commit — plus a capturing model provider that records
//! every prompt, optionally held at a gate so turns can overlap.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;
use uuid::Uuid;

use korestra_api::guard::SessionStore;
use korestra_api::{router, AppState};
use korestra_domain::{PrincipalId, Project, ProjectId, RequestContext, Slug, TenantId};
use korestra_model::{ModelService, Provider, ProviderFailure, ProviderResponse};
use korestra_storage::ledger::apply_migrations;
use korestra_storage::projects::PgProjectStore;

use crate::harness::TempPostgres;

pub const SLACK_TEXT: &str =
    "Decision: API clients must send the JWT in a `token` request header, not Authorization.";
pub const SECRET_TEXT: &str = "for the token header test use password: 'hunter2-not-real' please";
pub const COMMIT_PATCH: &str = "+  const token = jwt.sign(payload, key, { expiresIn: '1h' })";
/// What a chat reply and a file it wrote say, and how they come back
/// pasted into Slack.
pub const KORESTRA_REPLY_TEXT: &str =
    "The kiln restarts every Sunday at two in the morning, right after the nightly backup finishes.";
pub const KORESTRA_FILE_TEXT: &str =
    "Deploy plan: releases go out on Thursday afternoons once the payments team signs off.";

/// A provider that records each prompt and answers with `respond(prompt)`.
pub struct Capturing {
    pub prompts: Arc<Mutex<Vec<String>>>,
    pub respond: fn(&str) -> String,
    /// When set, each call waits for a permit — lets a test hold turns open.
    pub gate: Option<Arc<tokio::sync::Semaphore>>,
}

#[async_trait]
impl Provider for Capturing {
    fn model_id(&self) -> String {
        "capturing-fake".into()
    }
    async fn complete(&self, prompt: String) -> Result<ProviderResponse, ProviderFailure> {
        if let Some(gate) = &self.gate {
            gate.acquire().await.expect("gate open").forget();
        }
        let text = (self.respond)(&prompt);
        self.prompts.lock().unwrap().push(prompt);
        Ok(ProviderResponse {
            text,
            cost_micros: 1,
            total_tokens: None,
            usage: Default::default(),
        })
    }
}

/// The conversation a (flattening) provider received, as (role, content).
pub fn messages_of(prompt: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for block in prompt.split("\n\n") {
        let head = ["SYSTEM:\n", "USER:\n", "ASSISTANT:\n"]
            .iter()
            .find(|h| block.starts_with(**h));
        match head {
            Some(h) => out.push((
                h.trim_end_matches(":\n").to_lowercase(),
                block[h.len()..].to_string(),
            )),
            None => {
                if let Some(last) = out.last_mut() {
                    last.1.push_str("\n\n");
                    last.1.push_str(block);
                }
            }
        }
    }
    out
}

/// How many rounds of tool results the model has been shown.
pub fn steps_so_far(prompt: &str) -> usize {
    prompt.matches("TOOL_RESULTS_DATA: ").count()
}

/// Every tool result shown so far: `{"tool", "args", "result"}` objects.
pub fn tool_results(prompt: &str) -> Vec<Value> {
    messages_of(prompt)
        .into_iter()
        .filter_map(|(_, c)| c.strip_prefix("TOOL_RESULTS_DATA: ").map(String::from))
        // The results, then any files given with them (`[attached …]`).
        .flat_map(|j| {
            serde_json::Deserializer::from_str(&j)
                .into_iter::<Vec<Value>>()
                .next()
                .and_then(Result::ok)
                .unwrap_or_default()
        })
        .collect()
}

/// The id of the first item a tool returned whose text contains `needle`:
/// the result itself, or any entry of a list inside it.
pub fn id_with(prompt: &str, needle: &str) -> Option<String> {
    tool_results(prompt).into_iter().find_map(|r| {
        let result = &r["result"];
        let mut items = vec![result.clone()];
        if let Some(o) = result.as_object() {
            for v in o.values() {
                items.extend(v.as_array().cloned().unwrap_or_default());
            }
        }
        items
            .into_iter()
            .filter(|i| i.get("id").is_some())
            .find(|i| i.to_string().contains(needle))
            .and_then(|i| i["id"].as_str().map(String::from))
    })
}

/// The person's latest question (not a tool result or notice).
pub fn question_of(prompt: &str) -> String {
    messages_of(prompt)
        .into_iter()
        .rev()
        .find(|(r, c)| {
            r == "user" && !c.starts_with("TOOL_RESULTS_DATA") && !c.starts_with("NOTICE")
        })
        .map(|(_, c)| c)
        .unwrap_or_default()
}

pub fn tools(calls: Value) -> String {
    json!({"type": "tool_calls", "calls": calls}).to_string()
}

pub fn answer(sections: Value) -> String {
    json!({"type": "answer", "abstained": false, "sections": sections,
           "uncertainty": [], "followup_questions": []})
    .to_string()
}

pub const FILE_TEXT: &str =
    "const jwt = require('jsonwebtoken')\npassword: 'hunter2-in-file'\nmodule.exports = (u) => jwt.sign(u, key, { expiresIn: '1h' })";

fn msg(ts: &str, text: &str) -> korestra_api::live::LiveMessage {
    korestra_api::live::LiveMessage {
        ts: ts.into(),
        user: "U1".into(),
        text: text.into(),
        thread_ts: None,
        edited_at: None,
        latest_reply: None,
        images: vec![],
        files: vec![],
    }
}

/// A 1×1 PNG: what every stand-in image is.
pub const PNG_1X1: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

pub fn png_bytes() -> Vec<u8> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(PNG_1X1)
        .unwrap()
}

/// The start of an MP4 file (its `ftyp` box), enough to be read as a video.
pub fn mp4_bytes() -> Vec<u8> {
    let mut v = vec![0, 0, 0, 0x18];
    v.extend_from_slice(b"ftypisom\0\0\x02\0isomiso2");
    v.extend_from_slice(&[0, 0, 0, 8]);
    v.extend_from_slice(b"free");
    v
}

fn slack_file(name: &str, kind: &str) -> korestra_api::live::LiveFile {
    korestra_api::live::LiveFile {
        url: format!("https://files.slack.com/files-pri/T1-F2/{name}"),
        name: name.into(),
        media_type: Some(kind.into()),
        size: Some(120),
    }
}

/// What every stand-in source file holds, by its name.
pub fn source_file_bytes(name: &str) -> Vec<u8> {
    match name {
        "runbook.txt" => b"RUNBOOK-MARKER restart the kiln service with systemctl restart kiln\n\
            Check the burner log first.\n"
            .to_vec(),
        "pay7-notes.txt" => b"Refund notes\nPAY7-NOTES-MARKER refunds settle in 3 working days.\n\
            Chargebacks are handled by finance.\n"
            .to_vec(),
        "auth-notes.csv" => b"step,owner\nAUTH-CSV-MARKER rotate keys,security\n".to_vec(),
        "leaked.txt" => b"DB host is db1\npassword: 'hunter2-in-source-file'\n".to_vec(),
        // An MP4's first box: what a video is recognised by.
        "demo.mp4" => mp4_bytes(),
        _ => b"unknown file".to_vec(),
    }
}

fn slack_image(name: &str) -> korestra_api::live::LiveImage {
    korestra_api::live::LiveImage {
        url: format!("https://files.slack.com/files-pri/T1-F1/{name}"),
        name: name.into(),
        media_type: Some("image/png".into()),
    }
}

/// A stand-in for GitHub, Confluence, Jira and Slack that records every call.
/// It answers whatever it is asked — including things outside the project's
/// boundaries — so the agent's own checks are what the tests exercise.
pub struct FakeLive {
    pub calls: Mutex<Vec<String>>,
    pub unavailable: Vec<&'static str>,
    /// Conversations `conversations.info` fails for (`channel_not_found`),
    /// though their history reads.
    pub kind_fails: Vec<&'static str>,
    /// Reads of PAY-8, which changes after its first read.
    pub pay8_reads: std::sync::atomic::AtomicUsize,
    /// Providers whose searches fail with an API error.
    pub failing_searches: Vec<&'static str>,
}

impl Default for FakeLive {
    fn default() -> Self {
        Self {
            calls: Mutex::new(vec![]),
            unavailable: vec![],
            kind_fails: vec![],
            pay8_reads: std::sync::atomic::AtomicUsize::new(0),
            failing_searches: vec![],
        }
    }
}

/// A long source file: 900 numbered statements, far more than one read shows.
pub fn big_file() -> String {
    (1..=900)
        .map(|i| format!("func handler{i}() {{ return licenseStatus({i}) }}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// PAY-9's description: longer than one read shows, its end marked.
pub fn pay9_text() -> String {
    let filler = "The refund service keeps a ledger of every payout. ".repeat(250);
    format!("PAY9-HEAD-MARKER {filler} PAY9-TAIL-MARKER the ledger is closed at midnight")
}

pub fn fake_file(
    path: &str,
    previous: Option<&str>,
    patch: &str,
) -> korestra_connector_github::CommitFile {
    korestra_connector_github::CommitFile {
        path: path.into(),
        previous_path: previous.map(String::from),
        status: if previous.is_some() {
            "renamed"
        } else {
            "modified"
        }
        .into(),
        additions: 1,
        deletions: 1,
        patch: Some(patch.into()),
        patch_note: None,
    }
}

/// Pull request #7: merged, a failed check, a secret-bearing file, a rename.
/// A change far longer than one read's window: 30 files of ~2 500
/// characters each, the last one ending in `LAST-FILE-MARKER`.
pub fn big_files() -> Vec<korestra_connector_github::CommitFile> {
    (0..30)
        .map(|i| {
            let mut patch = "@@ -1,40 +1,40 @@\n".to_string();
            for line in 0..40 {
                patch.push_str(&format!(
                    "+line {line} of file {i}: regional desk routing rule\n"
                ));
            }
            if i == 29 {
                patch.push_str("+LAST-FILE-MARKER\n");
            }
            fake_file(&format!("src/big/file_{i:02}.rs"), None, &patch)
        })
        .collect()
}

pub fn fake_pull_request(repo: &str, number: u64) -> korestra_connector_github::PullRequestRead {
    let mut secret = fake_file("config/.env", None, "");
    secret.patch = None;
    secret.patch_note = Some("diff withheld: secret-bearing path".into());
    let mut pr = korestra_connector_github::PullRequestRead {
        discussion: korestra_connector_github::IssueDiscussion {
            repo: repo.into(),
            number,
            title: "Route bulk enquiries".into(),
            state: "closed".into(),
            is_pull_request: true,
            author: Some("alice".into()),
            created_at: Some("2026-09-01T09:00:00Z".into()),
            updated_at: "2026-09-02T10:00:00Z".into(),
            merged_at: Some("2026-09-02T10:00:00Z".into()),
            url: Some(format!("https://github.com/{repo}/pull/{number}")),
            body: "Sends bulk enquiries to the regional desk.".into(),
            comments: vec![korestra_connector_github::DiscussionComment {
                author: Some("bob".into()),
                created_at: Some("2026-09-01T12:00:00Z".into()),
                body: "Why not the national desk?".into(),
            }],
            reviews: vec![korestra_connector_github::PullReview {
                author: Some("bob".into()),
                submitted_at: None,
                state: Some("APPROVED".into()),
                body: "Regional is right.".into(),
            }],
            review_comments: vec![],
            truncated: false,
            unreadable: vec![],
        },
        draft: false,
        merged: true,
        merged_by: Some("lead".into()),
        closed_at: Some("2026-09-02T10:00:00Z".into()),
        mergeable_state: Some("clean".into()),
        base_ref: "main".into(),
        base_sha: "base000".into(),
        head_ref: "bulk-desk".into(),
        head_sha: "head111".into(),
        head_repo: None,
        labels: vec!["orders".into()],
        assignees: vec!["alice".into()],
        requested_reviewers: vec![],
        milestone: Some("March".into()),
        commit_count: 2,
        additions: 42,
        deletions: 1,
        changed_files: 3,
        commits: vec![
            korestra_connector_github::RangeCommit {
                sha: "c1aaaaaaa".into(),
                author: Some("Alice".into()),
                date: Some("2026-09-01T09:00:00Z".into()),
                message: "Add desk routing\n\nbody".into(),
            },
            korestra_connector_github::RangeCommit {
                sha: "c2bbbbbbb".into(),
                author: Some("Alice".into()),
                date: Some("2026-09-01T10:00:00Z".into()),
                message: "Tests".into(),
            },
        ],
        files: vec![
            fake_file("src/desk.rs", None, "@@ -1 +1 @@\n-national\n+regional"),
            secret,
            fake_file(
                "src/new_name.rs",
                Some("src/old_name.rs"),
                "@@ -0,0 +1 @@\n+moved",
            ),
        ],
        files_truncated: false,
        commits_truncated: false,
        checks: vec![korestra_connector_github::CheckRun {
            name: "build".into(),
            status: "completed".into(),
            conclusion: Some("failure".into()),
            details: Some("2 tests failed".into()),
            url: None,
        }],
        unreadable: vec![],
    };
    // Pull request 70 is a big one.
    if number == 70 {
        pr.files = big_files();
        pr.changed_files = pr.files.len() as u64;
    }
    pr
}

impl FakeLive {
    fn log(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }
    pub fn called(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl korestra_api::live::LiveSources for FakeLive {
    fn available(&self, provider: &str) -> bool {
        !self.unavailable.contains(&provider)
    }
    async fn github_tree(&self, repo: &str) -> Result<korestra_api::live::GithubTree, String> {
        self.log(format!("github_tree {repo}"));
        Ok(korestra_api::live::GithubTree {
            commit: "live123abcdef".into(),
            paths: vec![
                "auth/token.js".into(),
                "README.md".into(),
                ".env".into(),
                "big/service.go".into(),
            ],
            truncated: false,
        })
    }
    async fn github_file(&self, repo: &str, commit: &str, path: &str) -> Result<String, String> {
        self.log(format!("github_file {repo} {commit} {path}"));
        if path == "big/service.go" {
            return Ok(big_file());
        }
        Ok(FILE_TEXT.into())
    }
    async fn github_search_code(&self, repo: &str, query: &str) -> Result<Vec<String>, String> {
        self.log(format!("github_search_code {repo} {query}"));
        Ok(vec!["auth/token.js".into()])
    }
    async fn github_commits(
        &self,
        repo: &str,
        limit: usize,
    ) -> Result<Vec<korestra_api::live::LiveCommit>, String> {
        self.log(format!("github_commits {repo} {limit}"));
        Ok(vec![korestra_api::live::LiveCommit {
            sha: "c0ffee123456".into(),
            message: "Rotate the JWT signing key GITHUB-LIVE-MARKER".into(),
            author: "Dev".into(),
            date: "2026-09-20T10:00:00Z".into(),
        }])
    }
    async fn confluence_search(
        &self,
        spaces: &[String],
        query: &str,
    ) -> Result<Vec<korestra_api::live::LiveHit>, String> {
        self.log(format!("confluence_search {} {query}", spaces.join(",")));
        if self.failing_searches.contains(&"confluence") {
            return Err("confluence api error: 503 Service Unavailable".into());
        }
        Ok(vec![
            korestra_api::live::LiveHit {
                id: "123".into(),
                title: "Auth design".into(),
                container: "ENG".into(),
                excerpt: "the token header".into(),
            },
            korestra_api::live::LiveHit {
                id: "999".into(),
                title: "Salaries HR-HIT-MARKER".into(),
                container: "HR".into(),
                excerpt: "HR-HIT-MARKER".into(),
            },
        ])
    }
    async fn confluence_page(&self, id: &str) -> Result<korestra_api::live::LiveDoc, String> {
        self.log(format!("confluence_page {id}"));
        // A folder or a whiteboard is not a page: the real API answers 404.
        if id == "77" || id == "95" {
            return Err(
                "listing incomplete: page 77 no longer present or unreadable at source: HTTP 404"
                    .into(),
            );
        }
        Ok(if id == "123" {
            korestra_api::live::LiveDoc {
                container: "ENG".into(),
                title: "Auth design".into(),
                text: "CONFLUENCE-LIVE-MARKER tokens travel in the token header".into(),
                ..Default::default()
            }
        } else if id == "78" {
            korestra_api::live::LiveDoc {
                container: "ENG".into(),
                title: "Refund runbook".into(),
                text: "FOLDER-PAGE-MARKER refunds are reconciled nightly from the bank file".into(),
                record: json!({"kind": "confluence_page", "id": "78", "space_key": "ENG",
                    "title": "Refund runbook", "version_number": 2,
                    "version_author": "Olive Owner", "version_created_at": "2026-09-20T10:00:00Z",
                    "body_text": "FOLDER-PAGE-MARKER refunds are reconciled nightly from the bank file"}),
            }
        } else if id == "82" {
            // Shows a diagram attached to page 123.
            korestra_api::live::LiveDoc {
                container: "ENG".into(),
                title: "Auth overview".into(),
                text: "BORROWED-IMAGE-MARKER see the diagram".into(),
                ..Default::default()
            }
        } else if id == "79" {
            // A later decision in the same folder (settles a conflict).
            korestra_api::live::LiveDoc {
                container: "ENG".into(),
                title: "Refund decision".into(),
                text: "SETTLE-MARKER Final decision: refunds are reconciled hourly from now on"
                    .into(),
                ..Default::default()
            }
        } else if id == "81" {
            korestra_api::live::LiveDoc {
                container: "ENG".into(),
                title: "Refund job status".into(),
                text: "CONFIRM-MARKER Confirmed: refunds stay nightly; the hourly job was never switched on"
                    .into(),
                ..Default::default()
            }
        } else if id == "80" {
            korestra_api::live::LiveDoc {
                container: "ENG".into(),
                title: "Refund job draft".into(),
                text: "OLD-HOURLY-MARKER refunds are reconciled hourly by the finance job".into(),
                ..Default::default()
            }
        } else {
            korestra_api::live::LiveDoc {
                container: "HR".into(),
                title: "Salaries".into(),
                text: "HR-SECRET-MARKER".into(),
                ..Default::default()
            }
        })
    }
    async fn jira_search(
        &self,
        projects: &[String],
        query: &str,
    ) -> Result<Vec<korestra_api::live::LiveHit>, String> {
        self.log(format!("jira_search {} {query}", projects.join(",")));
        if self.failing_searches.contains(&"jira") {
            return Err("jira api error: 503 Service Unavailable".into());
        }
        Ok(vec![
            korestra_api::live::LiveHit {
                id: "PAY-7".into(),
                title: "Expire tokens hourly".into(),
                container: "PAY".into(),
                excerpt: "status Done".into(),
            },
            korestra_api::live::LiveHit {
                id: "SEC-1".into(),
                title: "SEC-HIT-MARKER".into(),
                container: "SEC".into(),
                excerpt: "status Open".into(),
            },
        ])
    }
    async fn jira_issue(&self, key: &str) -> Result<korestra_api::live::LiveDoc, String> {
        self.log(format!("jira_issue {key}"));
        if key == "PAY-9" {
            return Ok(korestra_api::live::LiveDoc {
                container: "PAY".into(),
                title: "PAY-9: Refund ledger".into(),
                text: pay9_text(),
                ..Default::default()
            });
        }
        if key == "PAY-8" {
            let n = self
                .pay8_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Ok(korestra_api::live::LiveDoc {
                container: "PAY".into(),
                title: "PAY-8: Refund schedule".into(),
                text: if n == 0 {
                    "EDIT-ONE-MARKER refunds are reconciled weekly".into()
                } else {
                    "EDIT-TWO-MARKER refunds are reconciled daily".into()
                },
                ..Default::default()
            });
        }
        Ok(korestra_api::live::LiveDoc {
            container: key.split('-').next().unwrap_or("").into(),
            title: format!("{key}: Expire tokens hourly"),
            text: if key == "PAY-7" {
                "JIRA-LIVE-MARKER tokens expire after one hour".into()
            } else {
                "SEC-MARKER".into()
            },
            ..Default::default()
        })
    }
    async fn confluence_find(
        &self,
        scope: &korestra_api::live::ConfluenceScope,
        query: &str,
        since: Option<&str>,
    ) -> Result<Vec<korestra_api::live::LiveHit>, String> {
        self.log(format!(
            "confluence_find spaces={} roots={} q={query} since={}",
            scope.spaces.join(","),
            scope.roots.join(","),
            since.unwrap_or("none")
        ));
        if self.failing_searches.contains(&"confluence") {
            return Err("confluence api error: 503 Service Unavailable".into());
        }
        // What the CQL returns: pages in the named spaces, or under the roots.
        let mut hits = Vec::new();
        if scope.roots.iter().any(|r| r == "77") {
            hits.push(korestra_api::live::LiveHit {
                id: "78".into(),
                title: "Refund runbook".into(),
                container: "ENG".into(),
                excerpt: "refunds nightly".into(),
            });
        }
        if scope.spaces.iter().any(|s| s == "ENG") {
            hits.push(korestra_api::live::LiveHit {
                id: "123".into(),
                title: "Auth design".into(),
                container: "ENG".into(),
                excerpt: "the token header".into(),
            });
        }
        Ok(hits)
    }
    async fn confluence_node(
        &self,
        id: &str,
    ) -> Result<korestra_api::live::ConfluenceNode, String> {
        self.log(format!("confluence_node {id}"));
        // ENG: home 1 › folder 77 › (page 78, folder 90 › page 80, page 79);
        // page 123 beside the folder; OPS is another space.
        let (kind, title, space, ancestors): (&str, &str, &str, &[&str]) = match id {
            "77" => ("folder", "Refunds", "ENG", &["1"]),
            "90" => ("folder", "Refund designs", "ENG", &["1", "77"]),
            "123" => ("page", "Auth design", "ENG", &["1"]),
            "95" => ("whiteboard", "Orchestrator board", "ENG", &["1"]),
            "500" => ("folder", "Ops folder", "OPS", &["2"]),
            _ => return Err(format!("no page or folder {id}")),
        };
        Ok(korestra_api::live::ConfluenceNode {
            id: id.into(),
            kind: kind.into(),
            title: title.into(),
            space: space.into(),
            ancestors: ancestors.iter().map(|a| a.to_string()).collect(),
        })
    }
    async fn confluence_children(
        &self,
        node: &korestra_api::live::ConfluenceNode,
        cursor: Option<&str>,
    ) -> Result<korestra_api::live::ConfluenceChildren, String> {
        self.log(format!(
            "confluence_children {} {}{}",
            node.kind,
            node.id,
            cursor.map(|c| format!(" cursor={c}")).unwrap_or_default()
        ));
        let child = |id: &str, kind: &str, title: &str| korestra_api::live::ConfluenceNode {
            id: id.into(),
            kind: kind.into(),
            title: title.into(),
            ..Default::default()
        };
        Ok(match (node.id.as_str(), cursor) {
            ("77", None) => korestra_api::live::ConfluenceChildren {
                children: vec![
                    child("78", "page", "Refund runbook"),
                    child("90", "folder", "Refund designs"),
                ],
                next: Some("c2".into()),
            },
            ("77", Some(_)) => korestra_api::live::ConfluenceChildren {
                children: vec![child("79", "page", "Refund FAQ")],
                next: None,
            },
            ("90", _) => korestra_api::live::ConfluenceChildren {
                children: vec![child("80", "page", "Refund states")],
                next: None,
            },
            _ => korestra_api::live::ConfluenceChildren {
                children: vec![child("124", "page", "Beside")],
                next: None,
            },
        })
    }
    async fn confluence_content(
        &self,
        node: &korestra_api::live::ConfluenceNode,
    ) -> Result<korestra_api::live::LiveDoc, String> {
        self.log(format!("confluence_content {} {}", node.kind, node.id));
        Ok(korestra_api::live::LiveDoc {
            container: node.space.clone(),
            title: node.title.clone(),
            text: format!(
                "WHITEBOARD-MARKER Confluence {} \"{}\", made by Olive Owner on 2026-09-20.",
                node.kind, node.title
            ),
            record: json!({"kind": "confluence_whiteboard", "id": node.id,
                           "space_key": node.space, "title": node.title}),
        })
    }
    async fn confluence_under(&self, id: &str, roots: &[String]) -> Result<bool, String> {
        self.log(format!("confluence_under {id} {}", roots.join(",")));
        Ok(roots.iter().any(|r| r == id)
            || (["78", "79", "80", "81"].contains(&id) && roots.iter().any(|r| r == "77")))
    }
    async fn jira_find(
        &self,
        scope: &korestra_api::live::JiraScope,
        query: &str,
        since: Option<&str>,
    ) -> Result<Vec<korestra_api::live::LiveHit>, String> {
        self.log(format!(
            "jira_find projects={} issues={} q={query} since={}",
            scope.projects.join(","),
            scope.issues.join(","),
            since.unwrap_or("none")
        ));
        if self.failing_searches.contains(&"jira") {
            return Err("jira api error: 503 Service Unavailable".into());
        }
        Ok(scope
            .issues
            .iter()
            .map(|k| korestra_api::live::LiveHit {
                id: k.clone(),
                title: "Expire tokens hourly".into(),
                container: k.split('-').next().unwrap_or("").into(),
                excerpt: "status Done".into(),
            })
            .collect())
    }
    async fn jira_jql_search(
        &self,
        jql: &str,
        limit: usize,
    ) -> Result<Vec<korestra_api::live::LiveHit>, String> {
        self.log(format!("jira_jql_search {jql}"));
        if self.failing_searches.contains(&"jira") {
            return Err("jira api error: 503 Service Unavailable".into());
        }
        let _ = limit;
        Ok(vec![korestra_api::live::LiveHit {
            id: "PAY-7".into(),
            title: "Expire tokens hourly".into(),
            container: "PAY".into(),
            excerpt: "status Done".into(),
        }])
    }
    async fn jira_matches(&self, key: &str, jql: &str) -> Result<bool, String> {
        self.log(format!("jira_matches {key} {jql}"));
        Ok(key == "PAY-7")
    }
    async fn jira_board_filter(&self, board: &str) -> Result<String, String> {
        self.log(format!("jira_board_filter {board}"));
        Ok("filter = 555".into())
    }
    async fn jira_board(&self, board: &str) -> Result<korestra_api::live::JiraBoard, String> {
        self.log(format!("jira_board {board}"));
        match board {
            "236" | "237" => Ok(korestra_api::live::JiraBoard {
                id: board.into(),
                name: if board == "236" {
                    "NPO board"
                } else {
                    "Other team"
                }
                .into(),
                kind: "scrum".into(),
                project_key: if board == "236" { "PAY" } else { "OPS" }.into(),
                project_name: "Payments".into(),
                filter_id: "555".into(),
                filter_name: "NPO all work".into(),
                filter_owner: "lead".into(),
                jql: "project = PAY AND component in (NPO, Refunds) ORDER BY Rank ASC".into(),
                sub_query: "fixVersion in unreleasedVersions() OR fixVersion is EMPTY".into(),
                columns: vec![
                    ("To Do".into(), vec!["Open".into(), "Reopened".into()]),
                    ("Done".into(), vec!["Done".into()]),
                ],
            }),
            other => Err(format!("board {other}: not found")),
        }
    }
    async fn jira_under(&self, key: &str, issues: &[String]) -> Result<bool, String> {
        self.log(format!("jira_under {key} {}", issues.join(",")));
        Ok(issues.iter().any(|k| k == key))
    }
    async fn github_commits_in(
        &self,
        repo: &str,
        path: Option<&str>,
        since: Option<&str>,
        limit: usize,
    ) -> Result<Vec<korestra_api::live::LiveCommit>, String> {
        self.log(format!(
            "github_commits_in {repo} path={} since={} {limit}",
            path.unwrap_or("-"),
            since.unwrap_or("none")
        ));
        self.github_commits(repo, limit).await
    }
    async fn github_issues(
        &self,
        repo: &str,
        state: &str,
        since: Option<&str>,
        page: usize,
    ) -> Result<Vec<korestra_api::live::LiveIssue>, String> {
        self.log(format!(
            "github_issues {repo} {state} page={page}{}",
            since.map(|s| format!(" since={s}")).unwrap_or_default()
        ));
        let item = |number: u64, title: &str, pr: bool| korestra_api::live::LiveIssue {
            number,
            title: title.into(),
            state: "closed".into(),
            is_pull_request: pr,
            updated_at: "2026-09-20T10:00:00Z".into(),
            comments: 1,
            author: Some("ann".into()),
        };
        Ok(vec![
            item(12, "Retry with backoff", true),
            item(5, "Flaky test", false),
        ])
    }
    async fn github_issue(
        &self,
        repo: &str,
        number: u64,
    ) -> Result<korestra_api::live::LiveDoc, String> {
        self.log(format!("github_issue {repo} {number}"));
        let record = json!({"kind": "pull_request", "repo": repo, "number": number, "state": "closed",
            "title": "Retry with backoff", "author": "ann", "updated_at": "2026-09-20T10:00:00Z",
            "body": "Replaces the larger pool.",
            "comments": [{"author": "bo", "created_at": "2026-09-19T09:00:00Z", "body": "Why not both?"}],
            "reviews": [{"author": "cy", "submitted_at": "2026-09-19T11:00:00Z",
                         "state": "CHANGES_REQUESTED", "body": "PR-REVIEW-MARKER cap the backoff at 30 s."}],
            "review_comments": []});
        Ok(korestra_api::live::LiveDoc {
            container: repo.into(),
            title: format!("#{number} Retry with backoff"),
            text: "Replaces the larger pool.\nReview by cy (changes requested): PR-REVIEW-MARKER cap the backoff at 30 s.".into(),
            record,
        })
    }
    async fn github_tree_at(
        &self,
        repo: &str,
        reference: Option<&str>,
    ) -> Result<korestra_api::live::GithubTree, String> {
        match reference {
            None => self.github_tree(repo).await,
            Some(r) => {
                self.log(format!("github_tree_at {repo} {r}"));
                Ok(korestra_api::live::GithubTree {
                    commit: "branch456abcdef".into(),
                    paths: vec!["auth/token.js".into(), "src/desk.rs".into()],
                    truncated: false,
                })
            }
        }
    }
    async fn github_pull_request(
        &self,
        repo: &str,
        number: u64,
    ) -> Result<korestra_connector_github::PullRequestRead, String> {
        self.log(format!("github_pull_request {repo} {number}"));
        Ok(fake_pull_request(repo, number))
    }
    async fn github_commit(
        &self,
        repo: &str,
        sha: &str,
    ) -> Result<korestra_api::live::GithubCommitRead, String> {
        self.log(format!("github_commit {repo} {sha}"));
        let files = if sha == "c9" {
            vec![fake_file("docs/only.md", None, "+notes")]
        } else if sha == "big" {
            big_files()
        } else {
            vec![
                fake_file("src/desk.rs", None, "@@ -1 +1 @@\n-national\n+regional"),
                fake_file("docs/plan.md", None, "+plan"),
            ]
        };
        Ok(korestra_api::live::GithubCommitRead {
            commit: korestra_connector_github::CommitObservation {
                repo: repo.into(),
                sha: sha.into(),
                message: "Add desk routing\n\nRegional desks own bulk enquiries.".into(),
                author_name: Some("Alice".into()),
                author_login: Some("alice".into()),
                authored_at: Some("2026-09-01T09:00:00Z".into()),
                committed_at: Some("2026-09-01T09:00:00Z".into()),
                parents: vec!["base000".into()],
                additions: 2,
                deletions: 1,
                files,
                files_truncated: false,
            },
            checks: vec![korestra_connector_github::CheckRun {
                name: "lint".into(),
                status: "completed".into(),
                conclusion: Some("success".into()),
                details: None,
                url: None,
            }],
            unreadable: vec![],
        })
    }
    async fn github_compare(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<korestra_connector_github::Comparison, String> {
        self.log(format!("github_compare {repo} {base}...{head}"));
        let pr = fake_pull_request(repo, if head == "big" { 70 } else { 7 });
        Ok(korestra_connector_github::Comparison {
            repo: repo.into(),
            base: base.into(),
            head: head.into(),
            status: "ahead".into(),
            ahead_by: 2,
            behind_by: 0,
            total_commits: 2,
            commits: pr.commits,
            files: pr.files,
            files_truncated: false,
            url: None,
        })
    }
    async fn github_get(&self, path: &str) -> Result<Value, String> {
        self.log(format!("github_get {path}"));
        let base = path.split('?').next().unwrap_or(path);
        let release = json!({"tag_name": "v2.0", "name": "Two", "published_at": "2026-09-03T00:00:00Z",
            "author": {"login": "lead"}, "body": "RELEASE-NOTES-MARKER regional desks take bulk enquiries",
            "assets": [{"name": "api.tar.gz", "size": 1000, "download_count": 3}],
            "html_url": "https://github.com/acme/api/releases/tag/v2.0"});
        let run = json!({"id": 55, "name": "CI", "display_title": "Add desk routing", "status": "completed",
            "conclusion": "failure", "head_branch": "main", "head_sha": "c1aaaaaaa", "event": "push",
            "actor": {"login": "alice"}, "run_number": 12, "created_at": "2026-09-01T09:05:00Z",
            "run_started_at": "2026-09-01T09:05:00Z", "updated_at": "2026-09-01T09:09:00Z",
            "html_url": "https://github.com/acme/api/actions/runs/55"});
        Ok(match base {
            "/repos/acme/api/branches" => json!([
                {"name": "main", "commit": {"sha": "base000"}, "protected": true},
                {"name": "bulk-desk", "commit": {"sha": "head111"}, "protected": false}
            ]),
            "/repos/acme/api/tags" => json!([{"name": "v2.0", "commit": {"sha": "t1"}}]),
            // A release whose notes take three windows to read
            // (as an agent once reported).
            "/repos/acme/api/releases/tags/v3.0" => {
                let notes: String = (1..=600)
                    .map(|i| format!("- change {i}: regional desks route bulk enquiries\n"))
                    .collect();
                json!({"tag_name": "v3.0", "name": "Three", "published_at": "2026-10-01T00:00:00Z",
                    "author": {"login": "lead"}, "body": format!("{notes}RELEASE-END-MARKER"),
                    "html_url": "https://github.com/acme/api/releases/tag/v3.0"})
            }
            "/repos/acme/api/actions/runs/77" => json!({"id": 77, "name": "CI", "status": "completed",
                "conclusion": "success", "head_branch": "main", "head_sha": "c2bbbbbbb", "event": "push",
                "actor": {"login": "alice"}, "run_number": 13, "created_at": "2026-10-01T09:05:00Z",
                "html_url": "https://github.com/acme/api/actions/runs/77"}),
            "/repos/acme/api/actions/runs/77/jobs" => json!({"jobs": (1..=40).map(|j| json!({
                "id": 1000 + j, "name": format!("matrix job {j}"), "status": "completed",
                "conclusion": "success", "started_at": "2026-10-01T09:05:00Z",
                "completed_at": "2026-10-01T09:09:00Z",
                "steps": (1..=12).map(|n| json!({"number": n, "name": format!("step {n} of job {j}"),
                    "status": "completed", "conclusion": "success"})).collect::<Vec<_>>()
            })).collect::<Vec<_>>()}),
            "/repos/acme/api/releases" => json!([release]),
            "/repos/acme/api/releases/tags/v2.0" | "/repos/acme/api/releases/latest" => release,
            "/repos/acme/api/actions/runs" => json!({"total_count": 1, "workflow_runs": [run]}),
            "/repos/acme/api/actions/runs/55" => run,
            "/repos/acme/api/actions/runs/55/jobs" => json!({"jobs": [{"id": 901, "name": "test",
                "status": "completed", "conclusion": "failure", "started_at": "2026-09-01T09:05:00Z",
                "completed_at": "2026-09-01T09:09:00Z",
                "steps": [{"number": 3, "name": "Run tests", "status": "completed", "conclusion": "failure"}]}]}),
            "/repos/acme/api/actions/jobs/901/logs" => Value::String(
                "2026-09-01T09:06:00Z JOB-LOG-MARKER 2 tests failed in desk::routing\nGITHUB_TOKEN=ghp_abcdefghijklmnopqrstuvwxyz0123456789\n2026-09-01T09:06:01Z done\n".into(),
            ),
            "/repos/acme/api" => json!({"full_name": "acme/api", "description": "Order desk API",
                "topics": ["orders"], "default_branch": "main", "license": {"spdx_id": "MIT"},
                "visibility": "private", "stargazers_count": 5, "forks_count": 1,
                "subscribers_count": 2, "open_issues_count": 3, "created_at": "2025-01-01T00:00:00Z",
                "pushed_at": "2026-09-02T10:00:00Z", "html_url": "https://github.com/acme/api"}),
            "/repos/acme/api/languages" => json!({"Rust": 9000, "Shell": 1000}),
            "/repos/acme/api/contributors" => json!([{"login": "alice", "contributions": 40}]),
            "/repos/acme/api/milestones" => json!([{"number": 1, "title": "March", "state": "open",
                "due_on": "2026-03-31T00:00:00Z", "open_issues": 2, "closed_issues": 5,
                "description": "Desk launch"}]),
            "/search/issues" => json!({"total_count": 1, "items": [{"number": 7,
                "title": "Route bulk enquiries", "state": "closed", "pull_request": {},
                "repository_url": "https://api.github.com/repos/acme/api",
                "updated_at": "2026-09-02T10:00:00Z", "user": {"login": "alice"}}]}),
            "/repos/acme/api/commits" => json!([{"sha": "c1aaaaaaa",
                "commit": {"message": "Add desk routing", "author": {"name": "Alice", "date": "2026-09-01T09:00:00Z"}}}]),
            other => return Err(format!("not found on GitHub: {other}")),
        })
    }
    async fn slack_history(
        &self,
        channel: &str,
        limit: usize,
        before: Option<&str>,
        as_user: bool,
    ) -> Result<(Vec<korestra_api::live::LiveMessage>, Option<String>), String> {
        self.log(format!(
            "slack_history {channel} {limit}{}{}",
            before.map(|b| format!(" before={b}")).unwrap_or_default(),
            if as_user { " as-user" } else { "" }
        ));
        let all = match channel {
            "C1" => vec![
                msg("1.1", "SLACK-LIVE-MARKER we moved token expiry to one hour"),
                msg("1.2", "for local use password: 'hunter2-slack' ok"),
            ],
            "C777" => vec![msg("7.7", "UNJOINED-CHANNEL-MARKER release notes")],
            // Work and personal talk in one message.
            "CPERS" => vec![msg(
                "5.5",
                "PERSONAL-MARKER honestly Raj is so lazy, but the kiln release moves to April",
            )],
            // The same relative time said two months apart.
            "CDATE" => vec![
                msg(
                    "1794355200.000200",
                    "DATE-MARKER update: we ship the kiln upgrade by the end of the month",
                ),
                msg(
                    "1789084800.000100",
                    "DATE-MARKER we ship the kiln upgrade by the end of the month",
                ),
            ],
            // A message that names other places: a web page and a channel.
            "CLINK" => vec![msg(
                "8.8",
                "LINK-MARKER the payments API spec is https://docs.example.com/payments/openapi.json \
                 and alerts go to <#C0ALERT424|payments-alerts>",
            )],
            // Newest first: a new message, an old one edited after 2026-09-01,
            // an old thread with a new reply, an old untouched one, and one
            // older than the look-back.
            "CEDIT" => vec![
                msg(
                    "1788500000.000100",
                    "NEWPOST-MARKER we now deploy on Fridays",
                ),
                korestra_api::live::LiveMessage {
                    edited_at: Some("1788400000.000000".into()),
                    ..msg("1788000000.000100", "EDITED-MARKER retention is 90 days")
                },
                korestra_api::live::LiveMessage {
                    latest_reply: Some("1788450000.000000".into()),
                    ..msg("1787950000.000100", "THREADED-MARKER see thread")
                },
                msg("1787900000.000100", "UNTOUCHED-MARKER old and unchanged"),
                msg("1780000000.000100", "ANCIENT-MARKER too old to look at"),
            ],
            "C404" => vec![
                msg("4.2", "PRIVATE-NEW-MARKER staging release moved to Tuesday"),
                msg("4.1", "PRIVATE-OLD-MARKER staging release is on Monday"),
            ],
            // Korestra's own words pasted back: a reply as
            // Markdown with its citation, a file's line with one word
            // changed, and the source the reply quoted.
            "CPASTE" => vec![
                msg(
                    "3.3",
                    "PASTE-MARKER **The kiln** restarts every Sunday at two in the morning, right \
                     after the nightly backup finishes [1]",
                ),
                msg(
                    "3.2",
                    "EDITED-PASTE-MARKER Deploy plan: releases go out on Thursday mornings once \
                     the payments team signs off.",
                ),
                msg("3.1", &format!("QUOTED-MARKER {SLACK_TEXT}")),
            ],
            // A ticket-like message in its own words, with one passage
            // matching a Korestra reply.
            "CMIXED" => vec![msg(
                "3.4",
                &format!(
                    "MIXED-MARKER We agreed the new kiln controller ships with firmware 4.2 and \
                     the supplier trains the night shift in March. {KORESTRA_REPLY_TEXT} Budget \
                     approval comes from the plant manager before the order is placed."
                ),
            )],
            // A message with a file, and one that is only a file.
            "CFILE" => vec![
                korestra_api::live::LiveMessage {
                    files: vec![slack_file("runbook.txt", "text/plain")],
                    ..msg("7.2", "FILE-MSG-MARKER the kiln runbook is attached")
                },
                korestra_api::live::LiveMessage {
                    files: vec![slack_file("leaked.txt", "text/plain")],
                    ..msg("7.1", "")
                },
            ],
            // A message with an image, and one that is only an image.
            "CIMG" => vec![
                korestra_api::live::LiveMessage {
                    images: vec![slack_image("flow.png")],
                    ..msg("6.2", "IMG-MARKER the new refund flow")
                },
                korestra_api::live::LiveMessage {
                    images: vec![slack_image("whiteboard.png")],
                    ..msg("6.1", "")
                },
            ],
            _ => vec![msg("9.9", "DM-MARKER let's ship on Friday")],
        };
        // Pages in the order listed: `before` continues after that message.
        let start = before
            .and_then(|b| all.iter().position(|m| m.ts == b))
            .map_or(0, |i| i + 1);
        let page: Vec<_> = all.iter().skip(start).take(limit).cloned().collect();
        let older = (start + page.len() < all.len())
            .then(|| page.last().map(|m| m.ts.clone()))
            .flatten();
        Ok((page, older))
    }
    async fn slack_thread(
        &self,
        channel: &str,
        ts: &str,
        after: Option<&str>,
        as_user: bool,
    ) -> Result<(Vec<korestra_api::live::LiveMessage>, Option<String>), String> {
        self.log(format!(
            "slack_thread {channel} {ts}{}{}",
            after.map(|a| format!(" after={a}")).unwrap_or_default(),
            if as_user { " as-user" } else { "" }
        ));
        Ok(match after {
            // Later replies, and more after them.
            Some(_) => (
                vec![msg("5.7", "LATER-REPLY-MARKER shipped")],
                Some("5.7".into()),
            ),
            None => (
                vec![msg(ts, "THREAD-MARKER the fix is in"), msg("5.6", "thanks")],
                None,
            ),
        })
    }
    async fn slack_kind(&self, channel: &str, as_user: bool) -> Result<String, String> {
        self.log(format!("slack_kind {channel} {as_user}"));
        if self.kind_fails.contains(&channel) {
            return Err("slack api error: channel_not_found".into());
        }
        Ok(match channel.chars().next() {
            Some('D') => "im",
            Some('G') => "mpim",
            _ => "channel",
        }
        .into())
    }
    async fn slack_conversations(
        &self,
        include_dms: bool,
    ) -> Result<Vec<korestra_api::live::LiveConversation>, String> {
        self.log(format!("slack_conversations dms={include_dms}"));
        let c = |id: &str, label: &str, kind: &str| korestra_api::live::LiveConversation {
            id: id.into(),
            label: label.into(),
            kind: kind.into(),
            is_member: true,
        };
        Ok(vec![
            c("C1", "eng", "channel"),
            c("C777", "releases", "channel"),
            c("D9", "DM with Alice", "im"),
            c("G555", "group DM with Alice, Bob", "mpim"),
        ])
    }
    async fn slack_all_conversations(
        &self,
        as_user: bool,
    ) -> Result<(Vec<korestra_api::live::LiveConversation>, Option<String>), String> {
        self.log(format!("slack_all_conversations {as_user}"));
        let mut all = self.slack_conversations(true).await?;
        all.push(korestra_api::live::LiveConversation {
            id: "C888".into(),
            label: "random".into(),
            kind: "channel".into(),
            is_member: false,
        });
        Ok((all, None))
    }
    async fn slack_search(
        &self,
        query: &str,
        page: usize,
    ) -> Result<korestra_api::live::LiveSlackSearch, String> {
        self.log(format!(
            "slack_search {query}{}",
            if page > 1 {
                format!(" page={page}")
            } else {
                String::new()
            }
        ));
        let hit =
            |channel: &str, label: &str, kind: &str, text: &str| korestra_api::live::LiveSlackHit {
                channel: channel.into(),
                label: label.into(),
                kind: kind.into(),
                ts: "4.4".into(),
                thread_ts: None,
                user: "alice".into(),
                text: text.into(),
            };
        let hits = vec![
            hit(
                "C777",
                "releases",
                "channel",
                "SEARCH-CHANNEL-MARKER release on Friday",
            ),
            hit(
                "D9",
                "DM with Alice",
                "im",
                "SEARCH-DM-MARKER release on Friday, keep it quiet",
            ),
        ];
        Ok(korestra_api::live::LiveSlackSearch {
            hits,
            page,
            pages: 3,
            total: 45,
        })
    }
    async fn slack_users(
        &self,
        _as_user: bool,
    ) -> Result<std::collections::BTreeMap<String, String>, String> {
        Ok([("U1".to_string(), "Alice".to_string())].into())
    }
    async fn github_account_owners(&self) -> Result<Vec<String>, String> {
        Ok(vec!["acme-self".into()])
    }
    async fn images_of(
        &self,
        provider: &str,
        item: &str,
    ) -> Result<Vec<korestra_api::live::LiveImage>, String> {
        self.log(format!("images_of {provider} {item}"));
        let image = |name: &str| korestra_api::live::LiveImage {
            url: format!("https://acme.atlassian.net/attachments/{item}/{name}"),
            name: name.into(),
            media_type: Some("image/png".into()),
        };
        Ok(match (provider, item) {
            ("jira", "PAY-7") => vec![image("pay7-screen.png")],
            ("confluence", "123") => vec![image("auth-diagram.png")],
            // A page showing an image attached to another page (123).
            ("confluence", "82") => vec![korestra_api::live::LiveImage {
                url: "https://acme.atlassian.net/wiki/download/attachments/123/auth-diagram.png"
                    .into(),
                name: "borrowed-diagram.png".into(),
                media_type: Some("image/png".into()),
            }],
            _ => vec![],
        })
    }
    async fn files_of(
        &self,
        provider: &str,
        item: &str,
    ) -> Result<Vec<korestra_api::live::LiveFile>, String> {
        self.log(format!("files_of {provider} {item}"));
        let file = |name: &str, kind: &str| korestra_api::live::LiveFile {
            url: format!("https://acme.atlassian.net/attachments/{item}/{name}"),
            name: name.into(),
            media_type: Some(kind.into()),
            size: Some(80),
        };
        Ok(match (provider, item) {
            ("jira", "PAY-7") => vec![
                file("pay7-notes.txt", "text/plain"),
                file("demo.mp4", "video/mp4"),
            ],
            ("confluence", "123") => vec![file("auth-notes.csv", "text/csv")],
            _ => vec![],
        })
    }
    async fn fetch_file(
        &self,
        provider: &str,
        url: &str,
        as_user: bool,
    ) -> Result<(String, Vec<u8>), String> {
        self.log(format!("fetch_file {provider} {url} {as_user}"));
        let name = url.rsplit('/').next().unwrap_or("");
        Ok(("text/plain".into(), source_file_bytes(name)))
    }
    async fn fetch_image(
        &self,
        provider: &str,
        url: &str,
        as_user: bool,
    ) -> Result<(String, Vec<u8>), String> {
        self.log(format!("fetch_image {provider} {url} {as_user}"));
        if url.contains("broken") {
            return Err("image: HTTP 404".into());
        }
        Ok(("image/png".into(), png_bytes()))
    }
    async fn find_references(
        &self,
        provider: &str,
        query: &str,
        since: Option<&str>,
        _scope: &korestra_api::live::ReferenceScope,
        _limit: usize,
    ) -> Result<Vec<korestra_api::live::LiveReference>, String> {
        self.log(format!(
            "find_references {provider} \"{query}\" since={}",
            since.unwrap_or("none")
        ));
        if provider == "github" {
            self.log(format!("github owners {}", _scope.github_owners.join(",")));
        }
        let r = |id: &str, container: &str, text: &str| korestra_api::live::LiveReference {
            provider: provider.into(),
            id: id.into(),
            container: container.into(),
            title: format!("{id}: token expiry"),
            text: text.into(),
            url: None,
            updated: "2026-09-21T08:00:00Z".into(),
        };
        Ok(match provider {
            "jira" => vec![
                r("PAY-7", "PAY", "linked: collected by the Jira source"),
                r(
                    "SEC-1",
                    "SEC",
                    "SEC-REFERENCE-MARKER the security team also expires tokens",
                ),
            ],
            _ => vec![],
        })
    }
}

pub fn turn<'a>(
    f: &'a Fixture,
    model: Option<(&'a ModelService, &'a str)>,
    live: Option<&'a dyn korestra_api::live::LiveSources>,
    scope: Option<korestra_storage::policy::SourceScope>,
) -> korestra_api::chat::Turn<'a> {
    korestra_api::chat::Turn {
        pool: &f.pg.pool,
        evidence: &f.state.evidence,
        model,
        live,
        context: f.ctx,
        project: f.project,
        scope,
        events: None,
        wide: false,
        web: None,
        web_search: false,
        mcp: None,
        files: None,
        transcripts: &[],
        feedback_chat: None,
        agent: None,
        commands: None,
        approvals: None,
        unattended: false,
        media: korestra_api::chat_attachments::Takes::none(),
        history_scope: None,
        reply_seq: None,
    }
}

pub fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

pub async fn call(
    state: &AppState,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(match &body {
            Some(b) => Body::from(b.to_string()),
            None => Body::empty(),
        })
        .unwrap();
    let resp = router(state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A GET whose answer is bytes: status, content type, disposition, body.
pub async fn download(state: &AppState, uri: &str) -> (StatusCode, Vec<(String, String)>, Vec<u8>) {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let resp = router(state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
        .collect();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, headers, bytes.to_vec())
}

pub struct Fixture {
    pub pg: TempPostgres,
    pub state: AppState,
    pub ctx: RequestContext,
    pub project: ProjectId,
    pub slack_source: Uuid,
    pub github_source: Uuid,
    pub confluence_source: Uuid,
    pub jira_source: Uuid,
    pub slack_rev: Uuid,
    pub commit_rev: Uuid,
    pub map_rev: Uuid,
    pub claim: Uuid,
    pub dir: PathBuf,
}

pub async fn fixture() -> Fixture {
    // The HTTP routes build their model from the environment. These tests
    // must never reach a real provider, whatever the shell running them
    // exported.
    for var in [
        "LLM_API_KEY",
        "LLM_BASE_URL",
        "LLM_MODEL",
        "LLM_CHAT_MODEL",
        "LLM_PROVIDER",
        "LLM_CHAT_PROVIDER",
        "AWS_BEARER_TOKEN_BEDROCK",
    ] {
        std::env::remove_var(var);
    }
    let pg = TempPostgres::start().await.expect("postgres");
    apply_migrations(&pg.pool, &migrations_path())
        .await
        .unwrap();
    let tenant = TenantId::new();
    let principal = PrincipalId::new();
    sqlx::query(
        "INSERT INTO tenants (id,name,slug,mode,region,policy_version,created_at,updated_at)
         VALUES ($1,'T','t','local','local',1,NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO principals (tenant_id,id,identity_ref,role,status,created_at,updated_at)
         VALUES ($1,$2,'local:op','owner','active',NOW(),NOW())",
    )
    .bind(tenant.as_uuid())
    .bind(principal.as_uuid())
    .execute(&pg.pool)
    .await
    .unwrap();
    let project = Project::new(
        tenant,
        "Chemicals API".into(),
        Slug::parse("chemicals").unwrap(),
        "/tmp/chemicals",
        vec![],
        vec![],
    )
    .unwrap();
    let project_id = *project.id.as_uuid();
    PgProjectStore::new(pg.pool.clone())
        .create_project(&project)
        .await
        .unwrap();

    let dir = std::env::temp_dir().join(format!("korestra-chat-{}", Uuid::new_v4()));
    let evidence = Arc::new(korestra_storage::EvidenceStore::open(&dir).unwrap());

    let source = |provider: &'static str, name: &'static str, config: Value| {
        let id = Uuid::new_v4();
        let pool = pg.pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO sources (tenant_id,project_id,id,provider,name,account,config,created_at,updated_at)
                 VALUES ($1,$2,$3,$4,$5,'acct',$6,NOW(),NOW())",
            )
            .bind(tenant.as_uuid())
            .bind(project_id)
            .bind(id)
            .bind(provider)
            .bind(name)
            .bind(config)
            .execute(&pool)
            .await
            .unwrap();
            id
        }
    };
    // What each source is configured to collect is also all a live tool may
    // read. The Slack config names a DM on purpose: it must never be read.
    let slack_source = source("slack", "eng", json!({"channels": ["C1", "D9"]})).await;
    let github_source = source("github", "acme/api", json!({"repos": ["acme/api"]})).await;
    let confluence_source = source("confluence", "eng wiki", json!({"space_keys": ["ENG"]})).await;
    let jira_source = source("jira", "payments", json!({"project_keys": ["PAY"]})).await;

    let put_version = |source: Uuid, item: &str, native: &str, record: Value| {
        let obj = evidence.put(record.to_string().as_bytes()).unwrap();
        let rev = Uuid::new_v4();
        let pool = pg.pool.clone();
        let item = item.to_string();
        let native = native.to_string();
        async move {
            sqlx::query(
                "INSERT INTO source_revisions
                   (tenant_id,project_id,source_id,id,native_version,item_ref,content_hash,
                    observed_timestamp,object_ref,created_at)
                 VALUES ($1,$2,$3,$4,$8,$5,$6,NOW(),$7,NOW())",
            )
            .bind(tenant.as_uuid())
            .bind(project_id)
            .bind(source)
            .bind(rev)
            .bind(&item)
            .bind(format!("hash-{item}"))
            .bind(obj.as_str())
            .bind(&native)
            .execute(&pool)
            .await
            .unwrap();
            rev
        }
    };
    let put = |source: Uuid, item: &str, record: Value| put_version(source, item, "v1", record);
    let slack_rev = put(
        slack_source,
        "slack/eng/1",
        json!({"kind":"slack_message","subtype":null,"channel_name":"eng","text":SLACK_TEXT}),
    )
    .await;
    put(
        slack_source,
        "slack/eng/2",
        json!({"kind":"slack_message","subtype":null,"channel_name":"eng","text":SECRET_TEXT}),
    )
    .await;
    let commit_rev = put(
        github_source,
        "acme/api/commit/abc1234",
        json!({"kind":"commit","repo":"acme/api","sha":"abc1234def","message":"Expire JWT tokens after one hour",
               "author_name":"Dev","authored_at":"2026-09-01T10:00:00Z",
               "files":[{"path":"auth/token.js","status":"modified","additions":1,"deletions":1,
                         "patch": COMMIT_PATCH}]}),
    )
    .await;
    // The collected repository map: the path `read_file` may read, pinned to
    // the commit it was observed at.
    let map_rev = put_version(
        github_source,
        "github\u{1f}acme/api\u{1f}auth/token.js",
        "abc1234def:blob1",
        json!({"kind":"repo_map_entry","repo":"acme/api","path":"auth/token.js",
               "blob_sha":"blob1","size":120,"commit_sha":"abc1234def"}),
    )
    .await;

    let ctx = RequestContext::new(tenant, principal);
    let state = AppState {
        local_context: ctx,
        sessions: SessionStore::new(),
        projects: Arc::new(PgProjectStore::new(pg.pool.clone())),
        evidence: evidence.clone(),
        uploads: Arc::new(korestra_storage::MemoryUploadRegistry::new()),
        pg: Some(pg.pool.clone()),
        repo_ref: None,
        reviews: korestra_api::review::ReviewStore::new(),
        maintenance: Default::default(),
        objects: None,
        shared: None,
        parts: Default::default(),
    };

    // One approved claim, cited to the Slack decision — published the only
    // way anything is: a proposal and a human approval.
    let (_, created) = call(
        &state,
        "POST",
        &format!("/api/v1/projects/{project_id}/proposals"),
        Some(json!({
            "project_id": project_id, "title": "jwt header", "relationship": "new",
            "candidate": {"subject":"API clients","predicate":"auth header","object_value":"token",
                          "statement":"API clients must send the JWT in a `token` request header.",
                          "kind":"decision","modality":"asserted",
                          "evidence":[{"revision_id": slack_rev.to_string(), "locator":"slack/eng/1",
                                       "quote":"API clients must send the JWT in a `token` request header"}]},
            "neighbor": {"subject":"","predicate":"","object_value":null,"statement":"",
                         "kind":"","modality":"","evidence":[]},
            "missing_information": []
        })),
    )
    .await;
    let claim = created["id"]
        .as_str()
        .expect("proposal created")
        .to_string();
    let (status, resolved) = call(
        &state,
        "POST",
        &format!("/api/v1/projects/{project_id}/proposals/{claim}/resolve"),
        Some(json!({"proposal_version": 1, "decision": "approve_new"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resolved}");

    // What these tests search stands for references the project agent kept.
    keep_all_in(&pg.pool, tenant, project_id).await;

    Fixture {
        pg,
        state,
        ctx,
        project: ProjectId::from_uuid(project_id),
        slack_source,
        github_source,
        confluence_source,
        jira_source,
        slack_rev,
        commit_rev,
        map_rev,
        claim: Uuid::parse_str(&claim).unwrap(),
        dir,
    }
}

async fn keep_all_in(pool: &sqlx::PgPool, tenant: TenantId, project: Uuid) {
    sqlx::query(
        "INSERT INTO agent_kept (tenant_id, project_id, revision_id, source_id, why, kept_at)
         SELECT tenant_id, project_id, id, source_id, 'test fixture', NOW()
           FROM source_revisions WHERE tenant_id = $1 AND project_id = $2
         ON CONFLICT DO NOTHING",
    )
    .bind(tenant.as_uuid())
    .bind(project)
    .execute(pool)
    .await
    .unwrap();
}

/// Mark every revision a test added as kept by the agent, so the references
/// search finds it.
pub async fn keep_all_items(f: &Fixture) {
    keep_all_in(&f.pg.pool, f.ctx.tenant_id, *f.project.as_uuid()).await;
}

pub fn model(respond: fn(&str) -> String) -> (ModelService, Arc<Mutex<Vec<String>>>) {
    gated_model(respond, None)
}

pub fn gated_model(
    respond: fn(&str) -> String,
    gate: Option<Arc<tokio::sync::Semaphore>>,
) -> (ModelService, Arc<Mutex<Vec<String>>>) {
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let provider = Capturing {
        prompts: prompts.clone(),
        respond,
        gate,
    };
    (ModelService::new(Box::new(provider), u64::MAX), prompts)
}
