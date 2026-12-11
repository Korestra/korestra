// SPDX-License-Identifier: Apache-2.0
//! What moved in the project memory document,
//! on a real ledger.
//!
//! - the versions are listed; any two compare line by line (added, removed,
//!   unchanged) with the statements the lines cite;
//! - two versions with the same text compare as `unchanged`, no lines moved;
//! - a line citing a revoked statement is shown in no version, and not in the
//!   current document either.

use axum::http::StatusCode;
use serde_json::{json, Value};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

async fn put_version(f: &Fixture, version: i32, content: &str) {
    sqlx::query(
        "INSERT INTO memory_documents (tenant_id, project_id, version, content, claim_count,
                                       model, created_at)
         VALUES ($1, $2, $3, $4, 1, 'fake', NOW() + make_interval(secs => $3))",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(version)
    .bind(content)
    .execute(&f.pg.pool)
    .await
    .unwrap();
}

fn ops(diff: &Value, op: &str) -> Vec<String> {
    diff["lines"]
        .as_array()
        .unwrap_or_else(|| panic!("lines in {diff}"))
        .iter()
        .filter(|l| l["op"] == op)
        .map(|l| l["text"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn two_versions_compare_line_by_line_with_what_each_line_cites() {
    let f = fixture().await;
    let short = &f.claim.simple().to_string()[..8];
    let base = format!("/api/v1/projects/{}/memory", f.project);

    put_version(
        &f,
        1,
        "# Project memory\n\n## Decisions\n- Clients send the JWT in the Authorization header.\n",
    )
    .await;
    let current = format!(
        "# Project memory\n\n## Decisions\n- Clients send the JWT in a `token` header [C:{short}].\n"
    );
    put_version(&f, 2, &current).await;

    let (status, versions) = call(&f.state, "GET", &format!("{base}/versions"), None).await;
    assert_eq!(status, StatusCode::OK, "{versions}");
    let listed: Vec<i64> = versions["versions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["version"].as_i64().unwrap())
        .collect();
    assert_eq!(listed, vec![2, 1]);

    // By default: the one before the current one, against the current one.
    let (status, diff) = call(&f.state, "GET", &format!("{base}/diff"), None).await;
    assert_eq!(status, StatusCode::OK, "{diff}");
    assert_eq!(diff["from"]["version"], 1);
    assert_eq!(diff["to"]["version"], 2);
    assert_eq!(diff["unchanged"], false);
    assert_eq!(
        ops(&diff, "removed"),
        vec!["- Clients send the JWT in the Authorization header."]
    );
    assert_eq!(ops(&diff, "added").len(), 1);
    assert!(ops(&diff, "same").contains(&"## Decisions".to_string()));
    let added = diff["lines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["op"] == "added")
        .unwrap();
    assert_eq!(added["cites"], json!([short]));
    assert_eq!(
        diff["statements"][short],
        "API clients must send the JWT in a `token` request header."
    );

    // The same text again: unchanged, nothing moved.
    put_version(&f, 3, &current).await;
    let (_, same) = call(&f.state, "GET", &format!("{base}/diff?from=2&to=3"), None).await;
    assert_eq!(same["unchanged"], true, "{same}");
    assert!(ops(&same, "added").is_empty() && ops(&same, "removed").is_empty());

    // Unknown versions.
    let (status, _) = call(&f.state, "GET", &format!("{base}/diff?from=9&to=3"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Revoked: the line citing it is in no version, nor the current document.
    let (status, _) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{}/revoke", f.project),
        Some(json!({"claim_id": f.claim})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, after) = call(&f.state, "GET", &format!("{base}/diff?from=1&to=2"), None).await;
    assert!(!after.to_string().contains("`token` header"), "{after}");
    assert!(
        after["statements"].as_object().unwrap().is_empty(),
        "{after}"
    );
    let (_, doc) = call(&f.state, "GET", &base, None).await;
    assert!(
        !doc["content"].as_str().unwrap().contains("`token` header"),
        "{doc}"
    );
    assert!(
        doc["content"].as_str().unwrap().contains("## Decisions")
            || doc["content"] == "# Project memory"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

/// `MEMORY.md` on disk is a projection of the current document: a revocation
/// takes the revoked statement's line out of it at once, with no model call
/// and without waiting for the next memory write; deleting the project
/// removes the file.
#[tokio::test]
async fn the_memory_file_on_disk_drops_a_revoked_line_at_once_and_goes_with_the_project() {
    let mut f = fixture().await;
    let data = f.dir.join("data");
    f.state.maintenance.data_dir = Some(data.clone());
    let folder = data.join("projects").join(f.project.to_string());
    std::fs::create_dir_all(&folder).unwrap();
    let short = &f.claim.simple().to_string()[..8];
    let current = format!(
        "# Project memory\n\n## Decisions\n- Clients send the JWT in a `token` header [C:{short}].\n\
         - Deploys go out on Tuesdays.\n"
    );
    put_version(&f, 1, &current).await;
    // As the last memory write left it.
    std::fs::write(folder.join("MEMORY.md"), &current).unwrap();

    let (status, body) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{}/revoke", f.project),
        Some(json!({"claim_id": f.claim})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let file = std::fs::read_to_string(folder.join("MEMORY.md")).unwrap();
    assert!(!file.contains("`token` header"), "{file}");
    assert!(file.contains("Deploys go out on Tuesdays."), "{file}");

    let slug: String = sqlx::query_scalar("SELECT slug FROM projects WHERE id = $1")
        .bind(f.project.as_uuid())
        .fetch_one(&f.pg.pool)
        .await
        .unwrap();
    let (status, body) = call(
        &f.state,
        "DELETE",
        &format!("/api/v1/projects/{}", f.project),
        Some(json!({"confirm_slug": slug, "reason": "no longer needed"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !folder.join("MEMORY.md").exists(),
        "MEMORY.md outlived the project"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
