// SPDX-License-Identifier: Apache-2.0
//! Behavioral tests: repository topology and the coding context
//! compiler.
//!
//! Acceptance under test (task prompt):
//! - Critical constraints never silently truncated: when the budget
//!   cannot fit all critical constraints, the compiler returns an
//!   EXPLICIT budget/readiness failure — never a compacted-with-gaps
//!   context.
//! - Readiness blocks only relevant critical uncertainty: an unrelated
//!   open issue does NOT block readiness; a relevant unresolved
//!   assumption DOES.
//! - Checkout version explicit: branch/commit are part of the schema and
//!   validated against the actual repository when one is supplied; a
//!   WRONG BRANCH is a hard failure, never silently accepted.
//!
//! Negative cases:
//! - Wrong branch → compile fails with explicit checkout error.
//! - Unsupported language → parser port reports unsupported, never
//!   pretends to have parsed.
//! - Budget too small → explicit budget failure with the dropped critical
//!   items listed (no silent truncation).
//! - Unrelated open issue → readiness NOT blocked.
//! - Missing idempotency rule (a critical constraint for a job/writing
//!   task) → readiness blocks with the exact missing item named.

use korestra_domain::*;
use korestra_storage::context::{
    CodeParserPort, CompileRequest, ContextCompiler, Language, Readiness, RepoRef, TopologyEntry,
};

/// A fake parser port for the deterministic tests: recognizes a tiny
/// pseudo-syntax and explicitly refuses others (unsupported language
/// behavior lives IN the port contract).
struct FakeRustParser;

impl CodeParserPort for FakeRustParser {
    fn language(&self) -> Language {
        Language::Rust
    }
    fn parse(&self, path: &str, content: &str) -> Result<Vec<TopologyEntry>, String> {
        if !path.ends_with(".rs") {
            return Err(format!(
                "unsupported language for {path}: parser covers Rust only"
            ));
        }
        Ok(content
            .lines()
            .filter(|l| l.starts_with("pub fn "))
            .map(|l| TopologyEntry {
                symbol: l
                    .trim_start_matches("pub fn ")
                    .split('(')
                    .next()
                    .unwrap_or("")
                    .to_string(),
                kind: "function".into(),
                path: path.into(),
                exports_api: l.contains("api"),
            })
            .collect())
    }
}

fn compiler_with_repo(commit: &str, branch: &str) -> ContextCompiler {
    ContextCompiler::new(RepoRef {
        checkout_root: std::env::temp_dir().join(format!("korestra-ctx-{}", uuid::Uuid::new_v4())),
        branch: branch.into(),
        commit: commit.into(),
    })
}

#[test]
fn topology_is_incremental_and_api_aware() {
    let mut cc = compiler_with_repo("abc123", "main");
    let parser = FakeRustParser;
    let entries = cc
        .ingest_file(
            &parser,
            "src/payments.rs",
            "pub fn charge\npub fn refund\npub fn api_routes\n",
        )
        .expect("parse rust");
    assert_eq!(entries.len(), 3);
    assert!(entries[2].exports_api, "api flag set for api_routes");
    // Incremental: re-ingesting the same file REPLACES its entries (no
    // duplication) — topology is a rebuildable projection.
    let again = cc
        .ingest_file(&parser, "src/payments.rs", "pub fn charge_v2\n")
        .expect("re-parse");
    assert_eq!(again.len(), 1);
    assert_eq!(cc.topology().len(), 1, "old entries replaced");
    assert!(
        !cc.topology()[0].exports_api,
        "replacement entries take over (no stale flags)"
    );
}

#[test]
fn unsupported_language_is_reported_not_faked() {
    let mut cc = compiler_with_repo("abc123", "main");
    let parser = FakeRustParser;
    let err = cc
        .ingest_file(&parser, "src/service.py", "def foo():\n")
        .unwrap_err();
    assert!(
        err.to_string().contains("unsupported language"),
        "explicit unsupported report: {err}"
    );
}

#[test]
fn wrong_branch_is_a_hard_failure() {
    let cc = compiler_with_repo("abc123", "expected-branch");
    let req = CompileRequest {
        context: RequestContext::new(TenantId::new(), PrincipalId::new()),
        project_id: ProjectId::new(),
        task: "add idempotency to the payments retry path".into(),
        branch: "some-other-branch".into(),
        commit: "abc123".into(),
        component: Some("payments".into()),
        budget_chars: 4000,
    };
    let err = cc.compile(&req).unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("branch"),
        "wrong branch refused: {err}"
    );
}

#[test]
fn critical_constraints_never_silently_truncated() {
    let cc = compiler_with_repo("abc123", "main");
    // A tiny budget that cannot fit the critical constraints.
    let req = CompileRequest {
        context: RequestContext::new(TenantId::new(), PrincipalId::new()),
        project_id: ProjectId::new(),
        task: "implement the payments retry job".into(),
        branch: "main".into(),
        commit: "abc123".into(),
        component: Some("payments".into()),
        budget_chars: 40, // absurdly small on purpose
    };
    let err = cc.compile(&req).unwrap_err();
    let msg = err.to_string().to_lowercase();
    assert!(
        msg.contains("budget") && (msg.contains("critical") || msg.contains("cannot fit")),
        "explicit budget failure naming critical material: {err}"
    );
}

#[test]
fn readiness_blocks_relevant_uncertainty_not_unrelated() {
    // Relevant: the task touches retry/idempotency; the open issue IS
    // relevant → blocked with the item named.
    let cc = compiler_with_repo("abc123", "main");
    let req = CompileRequest {
        context: RequestContext::new(TenantId::new(), PrincipalId::new()),
        project_id: ProjectId::new(),
        task: "implement the payments retry job".into(),
        branch: "main".into(),
        commit: "abc123".into(),
        component: Some("payments".into()),
        budget_chars: 8000,
    };
    let ctx = cc.compile_with_open_issues(&req, &["payments retry job lacks an idempotency rule; at-least-once delivery would double-charge"])
        .expect("compile");
    assert_eq!(ctx.readiness, Readiness::Blocked);
    assert!(
        ctx.readiness_reasons
            .iter()
            .any(|r| r.contains("idempotency")),
        "missing idempotency rule named: {:?}",
        ctx.readiness_reasons
    );

    // Unrelated: an open issue about something else does NOT ADD a block
    // by itself — but the task still needs its idempotency rule resolved
    // (it is a retry job). The block reason must be the missing rule, NOT
    // the unrelated issue; and a NON-job task with an unrelated issue is
    // fully unblocked.
    let ctx2 = cc
        .compile_with_open_issues(&req, &["billing export csv column mismatch"])
        .expect("compile");
    assert!(
        ctx2.readiness_reasons
            .iter()
            .all(|r| r.contains("idempotency")),
        "unrelated issue must not appear as a blocking reason: {:?}",
        ctx2.readiness_reasons
    );

    // A task with no job/write surface and only an unrelated issue:
    // readiness is NOT blocked (blocks only relevant critical uncertainty).
    let req_nonjob = CompileRequest {
        context: RequestContext::new(TenantId::new(), PrincipalId::new()),
        project_id: ProjectId::new(),
        task: "update the api routes documentation".into(),
        branch: "main".into(),
        commit: "abc123".into(),
        component: Some("api".into()),
        budget_chars: 8000,
    };
    let ctx3 = cc
        .compile_with_open_issues(&req_nonjob, &["billing export csv column mismatch"])
        .expect("compile");
    assert_eq!(
        ctx3.readiness,
        Readiness::Ready,
        "unrelated open issue never blocks: {:?}",
        ctx3.readiness_reasons
    );
}

#[test]
fn checkout_version_is_explicit_in_output() {
    let cc = compiler_with_repo("deadbee", "feature-x");
    let req = CompileRequest {
        context: RequestContext::new(TenantId::new(), PrincipalId::new()),
        project_id: ProjectId::new(),
        task: "update the api routes".into(),
        branch: "feature-x".into(),
        commit: "deadbee".into(),
        component: Some("api".into()),
        budget_chars: 8000,
    };
    let ctx = cc.compile(&req).expect("compile");
    assert_eq!(ctx.repo_branch, "feature-x");
    assert_eq!(ctx.repo_commit, "deadbee");
    assert!(!ctx.repo_commit.is_empty(), "commit always explicit");
}

#[test]
fn context_contains_required_sections() {
    let cc = compiler_with_repo("abc123", "main");
    let req = CompileRequest {
        context: RequestContext::new(TenantId::new(), PrincipalId::new()),
        project_id: ProjectId::new(),
        task: "update the api routes".into(),
        branch: "main".into(),
        commit: "abc123".into(),
        component: Some("api".into()),
        budget_chars: 8000,
    };
    let ctx = cc.compile(&req).expect("compile");
    // Schema completeness: goal, constraints, commands/tests, sources,
    // omissions, release/repo versions.
    assert!(!ctx.goal.is_empty());
    assert!(!ctx.critical_constraints.is_empty());
    assert!(!ctx.commands_and_tests.is_empty());
    assert!(!ctx.omitted.is_empty() || ctx.omitted_summary.is_empty());
    let json = serde_json::to_string(&ctx).unwrap();
    for field in [
        "goal",
        "acceptance_criteria",
        "critical_constraints",
        "repo_branch",
        "repo_commit",
        "readiness",
    ] {
        assert!(json.contains(field), "schema field {field} present");
    }
}

#[test]
fn topology_serializes_without_content_leaks() {
    let mut cc = compiler_with_repo("abc123", "main");
    let parser = FakeRustParser;
    cc.ingest_file(&parser, "src/payments.rs", "pub fn charge\n")
        .unwrap();
    let json = serde_json::to_string(&cc.topology()).unwrap();
    // Topology carries symbols/paths only — never file contents.
    assert!(
        !json.contains("pub fn charge\n"),
        "no source content in topology"
    );
}
