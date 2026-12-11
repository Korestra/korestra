// SPDX-License-Identifier: Apache-2.0
//! Files the chat writes, on a real ledger:
//! the model calls `create_file`, the reply describes the file, the person
//! downloads it as an attachment, nobody else can, and a withdrawn reply
//! takes its files with it.

use serde_json::json;

use korestra_api::chat::{create_session, load_session, start_turn, TurnOptions};
use korestra_domain::{PrincipalId, RequestContext};

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const OPTS: TurnOptions = TurnOptions {
    include_sources: true,
    include_pending: false,
};

fn writes_a_file(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([
            {"tool": "search_memory", "args": {"query": "JWT token header"}},
            {"tool": "create_file", "args": {
                "name": "../../etc/notes:plan.md",
                "content": "# Plan\n- ship\nAPI key: ghp_abcdefghijklmnopqrstuvwxyz0123456789\n"}},
            {"tool": "create_file", "args": {"name": "", "content": "a,b\n1,2\n"}}
        ]));
    }
    let found = id_with(prompt, "`token` request header");
    answer(json!([{"text": "I wrote the plan as a file.",
                   "citation_ids": found.into_iter().collect::<Vec<_>>()}]))
}

#[tokio::test]
async fn a_chat_writes_a_file_and_only_its_owner_downloads_it() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let s = create_session(&pool, f.ctx, f.project, "Write a plan")
        .await
        .unwrap();
    let (m, prompts) = model(writes_a_file);
    start_turn(
        korestra_api::OwnedRunCtx {
            pool: pool.clone(),
            evidence: f.state.evidence.clone(),
            model: (Some((m, "fake".into()))).map(|(m, n)| (m, n, None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        s.id,
        "Write a plan".into(),
        OPTS,
    )
    .await
    .unwrap()
    .await
    .unwrap();

    // The model was told the tool exists.
    let system = &messages_of(&prompts.lock().unwrap()[0])[0].1;
    assert!(system.contains("create_file"), "tool offered");

    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    let reply = view.messages[1].reply.clone().unwrap();
    let files = reply["files"].as_array().unwrap();
    assert_eq!(files.len(), 2, "{reply}");
    // A path and odd characters never reach the file name.
    assert_eq!(files[0]["name"], "notesplan.md");
    assert_eq!(files[0]["media_type"], "text/markdown; charset=utf-8");
    assert_eq!(files[1]["name"], "file.txt");
    assert!(
        reply.get("file_contents").is_none(),
        "content is not in the reply"
    );

    let base = format!("/api/v1/projects/{}/chats/{}/files", f.project, s.id);
    let id = files[0]["id"].as_str().unwrap();
    let (status, headers, body) = download(&f.state, &format!("{base}/{id}")).await;
    assert_eq!(status, axum::http::StatusCode::OK);
    let header = |n: &str| {
        headers
            .iter()
            .find(|(k, _)| k == n)
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(
        header("content-disposition"),
        Some("attachment; filename=\"notesplan.md\"")
    );
    assert_eq!(header("x-content-type-options"), Some("nosniff"));
    let text = String::from_utf8(body).unwrap();
    assert!(text.starts_with("# Plan\n- ship"), "{text}");
    assert!(
        !text.contains("ghp_abcdefghijkl"),
        "a credential-shaped line is withheld"
    );

    // Someone else's session looks like none.
    let other = PrincipalId::new();
    sqlx::query(
        "INSERT INTO principals (tenant_id,id,identity_ref,role,status,created_at,updated_at)
         VALUES ($1,$2,'local:other','member','active',NOW(),NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(other.as_uuid())
    .execute(&pool)
    .await
    .unwrap();
    let them = RequestContext::new(f.ctx.tenant_id, other);
    let theirs = korestra_storage::chat::ChatStore::new(pool.clone())
        .file(them, f.project, s.id, id.parse().unwrap())
        .await
        .unwrap();
    assert!(theirs.is_none());
    let (status, _, _) = download(&f.state, &format!("{base}/{}", uuid::Uuid::new_v4())).await;
    assert_eq!(status, axum::http::StatusCode::NOT_FOUND);

    // Revoking what the reply rests on withdraws it and its files.
    let (status, _) = call(
        &f.state,
        "POST",
        &format!("/api/v1/projects/{}/revoke", f.project),
        Some(json!({"claim_id": f.claim})),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK);
    let (status, _, _) = download(&f.state, &format!("{base}/{id}")).await;
    assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM chat_files")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0, "the files are deleted, not only hidden");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

fn rewrites_an_appended_file(prompt: &str) -> String {
    match steps_so_far(prompt) {
        0 => tools(json!([
            {"tool": "search_memory", "args": {"query": "JWT token header"}},
            {"tool": "create_file", "args": {"name": "draft.md", "content": "OLD-1\n", "append": false}},
            {"tool": "create_file", "args": {"name": "draft.md", "content": "OLD-2\n", "append": true}}
        ])),
        1 => tools(json!([
            {"tool": "create_file", "args": {"name": "draft.md", "content": "NEW-1\n", "append": false}},
            {"tool": "create_file", "args": {"name": "draft.md", "content": "NEW-2\n", "append": true}}
        ])),
        _ => {
            let found = id_with(prompt, "`token` request header");
            answer(json!([{"text": "Rewrote draft.md.",
                           "citation_ids": found.into_iter().collect::<Vec<_>>()}]))
        }
    }
}

#[tokio::test]
async fn create_file_with_append_false_replaces_earlier_parts() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let s = create_session(&pool, f.ctx, f.project, "Write draft")
        .await
        .unwrap();
    let (m, _) = model(rewrites_an_appended_file);
    start_turn(
        korestra_api::OwnedRunCtx {
            pool: pool.clone(),
            evidence: f.state.evidence.clone(),
            model: (Some((m, "fake".into()))).map(|(m, n)| (m, n, None)),
            live: None,
            context: f.ctx,
            project: f.project,
            scope: None,
        },
        s.id,
        "Write draft".into(),
        OPTS,
    )
    .await
    .unwrap()
    .await
    .unwrap();

    let view = load_session(&pool, f.ctx, f.project, None, s.id)
        .await
        .unwrap()
        .unwrap();
    let reply = view.messages[1].reply.clone().unwrap();
    let files = reply["files"].as_array().unwrap();
    assert_eq!(files.len(), 1, "one file, not duplicated: {reply}");
    assert_eq!(files[0]["name"], "draft.md");
    assert_eq!(files[0]["size"], 12);

    let id = files[0]["id"].as_str().unwrap();
    let (status, _, body) = download(
        &f.state,
        &format!("/api/v1/projects/{}/chats/{}/files/{id}", f.project, s.id),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert_eq!(String::from_utf8(body).unwrap(), "NEW-1\nNEW-2\n");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
