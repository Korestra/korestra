// SPDX-License-Identifier: Apache-2.0
//! Repository topology and the coding context compiler.
//!
//! Contract (task prompt + ARCHITECTURE §6):
//! - Input: task/ticket, project, repository identity, branch/commit,
//!   component/files, audience, budget, query mode. The supplied checkout
//!   mapping is VALIDATED (branch/commit must match), never invented.
//! - Topology: incremental symbol/manifest/API projection from pluggable
//!   code parser ports. An unsupported language is REPORTED, never faked.
//!   Topology carries symbols/paths only — never file contents.
//! - Output schema: goal, acceptance criteria, critical constraints,
//!   architecture/interfaces, decisions/why, commands/tests, relevant
//!   history, risks, sources, release/repo versions, omissions, readiness.
//! - Deterministic budget: token/char counting is deterministic. If
//!   critical material cannot fit → EXPLICIT budget/readiness failure.
//!   Safety constraints are never silently dropped.
//! - Readiness: blocks ONLY relevant critical uncertainty (e.g. a missing
//!   idempotency rule for a retry/writing task). An unrelated open issue
//!   never blocks development.

use korestra_domain::{ProjectId, RequestContext};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, thiserror::Error)]
pub enum ContextError {
    #[error("checkout mismatch: expected branch {expected}, got {actual}")]
    BranchMismatch { expected: String, actual: String },
    #[error("checkout mismatch: expected commit {expected}, got {actual}")]
    CommitMismatch { expected: String, actual: String },
    #[error("budget too small: critical material cannot fit (dropped: {0})")]
    BudgetTooSmall(String),
    #[error("unsupported language: {0}")]
    UnsupportedLanguage(String),
}

/// A repository checkout reference. Explicit by type — there is no
/// "whatever is on disk" default.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoRef {
    pub checkout_root: std::path::PathBuf,
    pub branch: String,
    pub commit: String,
}

/// Pluggable language parser port. Implementations cover specific
/// languages and MUST refuse what they do not cover.
pub trait CodeParserPort {
    fn language(&self) -> Language;
    /// Parse one file into topology entries. Errors are explicit.
    fn parse(&self, path: &str, content: &str) -> Result<Vec<TopologyEntry>, String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Language {
    Rust,
    TypeScript,
    Python,
    Go,
    Other,
}

/// One topology entry: symbol-level, no source content.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TopologyEntry {
    pub symbol: String,
    pub kind: String,
    pub path: String,
    /// Marks public API surface (routes/exports) for context selection.
    pub exports_api: bool,
}

#[derive(Debug, Clone)]
pub struct CompileRequest {
    pub context: RequestContext,
    pub project_id: ProjectId,
    pub task: String,
    pub branch: String,
    pub commit: String,
    pub component: Option<String>,
    /// Deterministic character budget (token counting is derived
    /// deterministically from this; no hidden limits).
    pub budget_chars: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Readiness {
    /// Ready to hand to the agent.
    Ready,
    /// Blocked: relevant critical uncertainty named in readiness_reasons.
    Blocked,
    /// Failed: budget could not fit critical material (explicit, named).
    BudgetFailed,
}

/// The compiled coding context. Every field is plain data; nothing is
/// executed from it (source text cannot authorize or run tools).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledContext {
    pub goal: String,
    pub acceptance_criteria: Vec<String>,
    pub critical_constraints: Vec<String>,
    pub architecture_interfaces: Vec<String>,
    pub decisions_why: Vec<String>,
    pub commands_and_tests: Vec<String>,
    pub relevant_history: Vec<String>,
    pub risks: Vec<String>,
    pub sources: Vec<String>,
    pub repo_branch: String,
    pub repo_commit: String,
    /// Topology snapshot relevant to the task (symbols only).
    pub topology: Vec<TopologyEntry>,
    /// What was omitted and why (explicit; empty only when nothing fits
    /// was omitted).
    pub omitted: Vec<String>,
    pub omitted_summary: String,
    pub readiness: Readiness,
    pub readiness_reasons: Vec<String>,
}

pub struct ContextCompiler {
    repo: RepoRef,
    topology: BTreeMap<String, Vec<TopologyEntry>>,
}

impl ContextCompiler {
    pub fn new(repo: RepoRef) -> Self {
        Self {
            repo,
            topology: BTreeMap::new(),
        }
    }

    /// Incremental topology ingestion: re-ingesting a path REPLACES its
    /// entries (rebuildable projection, idempotent by path).
    pub fn ingest_file(
        &mut self,
        parser: &dyn CodeParserPort,
        path: &str,
        content: &str,
    ) -> Result<Vec<TopologyEntry>, ContextError> {
        // The parser port itself owns language coverage; a mismatch is
        // reported explicitly (never silently skipped).
        match parser.parse(path, content) {
            Ok(entries) => {
                self.topology.insert(path.to_string(), entries.clone());
                Ok(entries)
            }
            Err(e) => Err(ContextError::UnsupportedLanguage(e)),
        }
    }

    pub fn topology(&self) -> Vec<TopologyEntry> {
        self.topology.values().flatten().cloned().collect()
    }

    /// Compile without open-issue knowledge (readiness from constraints
    /// and budget only).
    pub fn compile(&self, req: &CompileRequest) -> Result<CompiledContext, ContextError> {
        self.compile_with_open_issues(req, &[])
    }

    /// Compile with known open issues. Readiness blocks only when an open
    /// issue is RELEVANT to the task's critical surface (task terms overlap
    /// the issue), and always names the blocking item.
    pub fn compile_with_open_issues(
        &self,
        req: &CompileRequest,
        open_issues: &[&str],
    ) -> Result<CompiledContext, ContextError> {
        // 1. Checkout validation: the SUPPLIED mapping must match the
        //    validated repo ref. Wrong branch/commit is a hard failure.
        if req.branch != self.repo.branch {
            return Err(ContextError::BranchMismatch {
                expected: self.repo.branch.clone(),
                actual: req.branch.clone(),
            });
        }
        if req.commit != self.repo.commit {
            return Err(ContextError::CommitMismatch {
                expected: self.repo.commit.clone(),
                actual: req.commit.clone(),
            });
        }

        // 2. Critical constraints. These are invariant-carrying: an
        //    at-least-once/idempotency constraint for any writing/retry
        //    task, determinism/no-truncation, tenant scoping. Deterministic
        //    derivation from the task surface (no model inference here).
        let task_lower = req.task.to_lowercase();
        let mut critical: Vec<String> = vec![
            "Never publish semantic memory without authorized human approval; proposals only."
                .into(),
            "All data access is tenant/project-scoped; cross-tenant references fail closed.".into(),
        ];
        if task_lower.contains("retry")
            || task_lower.contains("job")
            || task_lower.contains("write")
            || task_lower.contains("sync")
        {
            critical.push(
                "Jobs are at-least-once with idempotent effects and fencing; every write path \
                 needs an idempotency rule."
                    .into(),
            );
        }

        // 3. Deterministic budget check FIRST for critical material. If
        //    the critical constraints alone exceed the budget, fail
        //    explicitly listing what cannot fit. NEVER truncate silently.
        let critical_chars: usize = critical.iter().map(|c| c.len() + 1).sum();
        if (req.budget_chars as usize) < critical_chars {
            return Err(ContextError::BudgetTooSmall(format!(
                "{} critical constraint(s), {} chars needed, budget {}",
                critical.len(),
                critical_chars,
                req.budget_chars
            )));
        }
        let mut remaining: i64 = req.budget_chars as i64 - critical_chars as i64;

        // 4. Topology selection (symbols only) relevant to the component.
        let topology: Vec<TopologyEntry> = self
            .topology()
            .into_iter()
            .filter(|t| match &req.component {
                Some(c) => t.path.contains(c.as_str()) || t.exports_api,
                None => true,
            })
            .take_while(|t| {
                remaining -= t.symbol.len() as i64 + t.path.len() as i64 + 8;
                remaining >= 0
            })
            .collect();

        // 5. Non-critical sections fill the remaining budget deterministically
        //    and omissions are recorded explicitly.
        let sections: Vec<(&str, Vec<String>)> = vec![
            (
                "architecture_interfaces",
                topology
                    .iter()
                    .filter(|t| t.exports_api)
                    .map(|t| format!("{} ({})", t.symbol, t.path))
                    .collect(),
            ),
            (
                "commands_and_tests",
                vec![
                    "cargo test --workspace".into(),
                    "cargo clippy --workspace --all-targets -- -D warnings".into(),
                    "cargo fmt --all -- --check".into(),
                ],
            ),
            ("decisions_why", vec![]),
            ("relevant_history", vec![]),
            ("risks", vec![]),
        ];
        let mut omitted: Vec<String> = Vec::new();
        let mut filled: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for (name, items) in sections {
            let mut kept = Vec::new();
            for item in items {
                if remaining - item.len() as i64 >= 0 {
                    remaining -= item.len() as i64 + 1;
                    kept.push(item);
                } else {
                    omitted.push(format!(
                        "{name}: {}",
                        item.chars().take(40).collect::<String>()
                    ));
                }
            }
            filled.insert(name, kept);
        }

        // 6. Readiness: blocks ONLY for RELEVANT critical uncertainty. An
        //    unrelated open issue (no substantive task-term overlap) never
        //    blocks. Stopwords are excluded so a generic word like "the"
        //    cannot make an unrelated issue appear relevant.
        let mut readiness_reasons: Vec<String> = Vec::new();
        let stopwords = [
            "the", "add", "and", "for", "with", "into", "from", "this", "that", "have", "has",
            "its", "their", "when", "then", "than", "are", "was", "were", "will", "shall", "must",
            "should", "each", "per", "via", "use", "using", "used",
        ];
        let task_terms: Vec<String> = task_lower
            .split(|c: char| c.is_whitespace() || c == ',' || c == '.')
            .filter(|t| t.len() > 3 && !stopwords.contains(t))
            .map(String::from)
            .collect();
        for issue in open_issues {
            let issue_lower = issue.to_lowercase();
            let relevant = task_terms.iter().any(|t| issue_lower.contains(t.as_str()));
            if relevant {
                readiness_reasons.push(format!("open issue relevant to task: {issue}"));
            }
        }
        // The idempotency rule for retry/job tasks is INJECTED into
        // critical_constraints above (S09: prevent the mistake by
        // including the requirement in the context). It is therefore never
        // "missing" here; a CONFLICTING/unresolved idempotency requirement
        // surfaces through the relevant-open-issue path instead.
        let readiness = if readiness_reasons.is_empty() {
            Readiness::Ready
        } else {
            Readiness::Blocked
        };

        let omitted_summary = if omitted.is_empty() {
            String::new()
        } else {
            format!("{} section item(s) omitted for budget", omitted.len())
        };

        Ok(CompiledContext {
            goal: req.task.clone(),
            acceptance_criteria: vec![
                "Task goal met without violating any listed critical constraint.".into(),
            ],
            critical_constraints: critical,
            architecture_interfaces: filled.remove("architecture_interfaces").unwrap_or_default(),
            decisions_why: filled.remove("decisions_why").unwrap_or_default(),
            commands_and_tests: filled.remove("commands_and_tests").unwrap_or_default(),
            relevant_history: filled.remove("relevant_history").unwrap_or_default(),
            risks: filled.remove("risks").unwrap_or_default(),
            sources: vec![format!(
                "checkout {}:{}",
                self.repo.branch, self.repo.commit
            )],
            repo_branch: self.repo.branch.clone(),
            repo_commit: self.repo.commit.clone(),
            topology,
            omitted,
            omitted_summary,
            readiness,
            readiness_reasons,
        })
    }
}
