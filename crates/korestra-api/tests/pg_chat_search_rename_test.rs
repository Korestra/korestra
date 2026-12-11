// SPDX-License-Identifier: Apache-2.0
//! Search and rename chats, on a
//! real ledger.
//!
//! - the Ask rail renames a chat (`PUT …/chats/{id} {"title"}`); an empty
//!   title is refused; nobody else can rename mine;
//! - `GET …/chats?q=` finds my chats by title AND by message text, scoped to
//!   me and this project; a deleted chat stays deleted; a reply I may no
//!   longer read (revoked claim, a source outside my scope) never matches.

use axum::http::StatusCode;
use serde_json::{json, Value};

use korestra_api::chat::{create_session, search_sessions, start_turn, TurnOptions};
use korestra_domain::{PrincipalId, Project, RequestContext, Slug};
use korestra_storage::policy::SourceScope;
use korestra_storage::projects::PgProjectStore;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const OPTS: TurnOptions = TurnOptions {
    include_sources: true,
    include_pending: false,
};

/// Search sources, then answer with a distinctive phrase cited to the commit.
fn cite_commit(prompt: &str) -> String {
    if steps_so_far(prompt) == 0 {
        return tools(json!([{"tool": "search_sources", "args": {"query": "JWT token expire"}}]));
    }
    let commit = id_with(prompt, "expiresIn").expect("the commit was found");
    answer(json!([{"text": "Tokens live for one marmalade hour.", "citation_ids": [commit]}]))
}

fn ids(v: &Value) -> Vec<String> {
    v["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn a_chat_is_renamed_and_found_by_title_and_by_message_text() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();
    let base = format!("/api/v1/projects/{}/chats", f.project);

    let tokens = create_session(&pool, f.ctx, f.project, "When do tokens expire?")
        .await
        .unwrap();
    let (m, _) = model(cite_commit);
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
        tokens.id,
        "When do tokens expire? Ask about the zebra rollout too".into(),
        OPTS,
    )
    .await
    .unwrap()
    .await
    .unwrap();
    let other = create_session(&pool, f.ctx, f.project, "Unrelated question")
        .await
        .unwrap();

    // Rename.
    let (status, body) = call(
        &f.state,
        "PUT",
        &format!("{base}/{}", tokens.id),
        Some(json!({"title": "  Token lifetime notes  "})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["session"]["title"], "Token lifetime notes");
    let (_, listed) = call(&f.state, "GET", &base, None).await;
    let renamed = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == tokens.id.to_string())
        .unwrap()
        .clone();
    assert_eq!(renamed["title"], "Token lifetime notes");
    let (status, body) = call(
        &f.state,
        "PUT",
        &format!("{base}/{}", tokens.id),
        Some(json!({"title": "   "})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "title_required");

    // By the new title (case does not matter).
    let (status, found) = call(&f.state, "GET", &format!("{base}?q=LIFETIME"), None).await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert_eq!(ids(&found), vec![tokens.id.to_string()]);
    // By my question's text, with where it matched.
    let (_, found) = call(&f.state, "GET", &format!("{base}?q=zebra%20rollout"), None).await;
    assert_eq!(ids(&found), vec![tokens.id.to_string()]);
    let hit = &found["sessions"][0]["match"];
    assert_eq!(hit["role"], "user", "{found}");
    assert!(
        hit["snippet"].as_str().unwrap().contains("zebra"),
        "{found}"
    );
    // By the reply's text.
    let (_, found) = call(&f.state, "GET", &format!("{base}?q=marmalade"), None).await;
    assert_eq!(ids(&found), vec![tokens.id.to_string()]);
    assert_eq!(found["sessions"][0]["match"]["role"], "assistant");
    // Every word must be there; LIKE wildcards are plain text.
    let (_, found) = call(&f.state, "GET", &format!("{base}?q=zebra%20giraffe"), None).await;
    assert!(ids(&found).is_empty(), "{found}");
    let (_, found) = call(&f.state, "GET", &format!("{base}?q=%25"), None).await;
    assert!(ids(&found).is_empty(), "{found}");
    // An empty query is the plain list.
    let (_, all) = call(&f.state, "GET", &format!("{base}?q=%20"), None).await;
    assert_eq!(ids(&all).len(), 2);
    assert!(ids(&all).contains(&other.id.to_string()));

    // A deleted chat stays deleted.
    let (status, _) = call(&f.state, "DELETE", &format!("{base}/{}", tokens.id), None).await;
    assert_eq!(status, StatusCode::OK);
    let (_, found) = call(&f.state, "GET", &format!("{base}?q=marmalade"), None).await;
    assert!(ids(&found).is_empty(), "{found}");
    let (status, _) = call(
        &f.state,
        "PUT",
        &format!("{base}/{}", tokens.id),
        Some(json!({"title": "back?"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn search_is_scoped_to_me_this_project_and_what_i_may_still_read() {
    let f = fixture().await;
    let pool = f.pg.pool.clone();

    let mine = create_session(&pool, f.ctx, f.project, "When do tokens expire?")
        .await
        .unwrap();
    let (m, _) = model(cite_commit);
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
        mine.id,
        "When do JWT tokens expire?".into(),
        OPTS,
    )
    .await
    .unwrap()
    .await
    .unwrap();

    // Someone else's chat with the same words.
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
    create_session(&pool, them, f.project, "marmalade for them")
        .await
        .unwrap();
    // My chat in another project with the same words.
    let second = Project::new(
        f.ctx.tenant_id,
        "Other".into(),
        Slug::parse("other").unwrap(),
        "/tmp/other",
        vec![],
        vec![],
    )
    .unwrap();
    PgProjectStore::new(pool.clone())
        .create_project(&second)
        .await
        .unwrap();
    create_session(&pool, f.ctx, second.id, "marmalade elsewhere")
        .await
        .unwrap();

    let found = search_sessions(&pool, f.ctx, f.project, None, "marmalade")
        .await
        .unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].summary.id, mine.id);
    assert!(search_sessions(&pool, them, f.project, None, "hour")
        .await
        .unwrap()
        .is_empty());

    // A reply resting on a source outside my scope does not match on its
    // text; my own question still does.
    let slack_only = SourceScope {
        tenant: f.ctx.tenant_id,
        project: f.project,
        principal: f.ctx.principal_id,
        sources: vec![f.slack_source],
        policy_epoch: 2,
    };
    assert!(
        search_sessions(
            &pool,
            f.ctx,
            f.project,
            Some(slack_only.clone()),
            "marmalade"
        )
        .await
        .unwrap()
        .is_empty(),
        "a hidden reply must not be found by its text"
    );
    let by_question = search_sessions(&pool, f.ctx, f.project, Some(slack_only), "JWT")
        .await
        .unwrap();
    assert_eq!(by_question.len(), 1);
    assert_eq!(by_question[0].hit.as_ref().unwrap().role, "user");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
