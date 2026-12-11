// SPDX-License-Identifier: Apache-2.0
//! Korestra finds a project's information itself; links are where it starts, not
//! the project.
//!
//! It searches GitHub, Confluence, Slack and the rest by the project's name and
//! description on its own: no link given does not mean nowhere to look, and a
//! linked Confluence space is not all about the project.

use serde_json::{json, Value};
use uuid::Uuid;

use korestra_api::chat::{chat_turn, ChatInput};
use korestra_api::distill::{distill_project, DistillLimits};
use korestra_api::references::{search_references, ReferenceSettings};
use korestra_domain::{Project, Slug};
use korestra_storage::projects::PgProjectStore;

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

const EMPTY_EXTRACTION: &str =
    r#"{"schema_version":"claim-extraction-v1","claims":[],"relationships":[],"needs_context":[]}"#;

fn terms_model(prompt: &str) -> String {
    if prompt.contains("Choose SEARCH TERMS") {
        return json!({"names": ["SCB backend"], "topics": ["Dahej plant"]}).to_string();
    }
    EMPTY_EXTRACTION.into()
}

fn now_settings() -> ReferenceSettings {
    ReferenceSettings {
        every: chrono::Duration::zero(),
        per_provider: 10,
    }
}

/// A second project in the fixture's database: a name, a description, and
/// no links at all.
async fn unlinked_project(f: &Fixture) -> Uuid {
    let project = Project::new(
        f.ctx.tenant_id,
        "Shreenathji Chemicals".into(),
        Slug::parse("shreenathji").unwrap(),
        "/tmp/shreenathji",
        vec![],
        vec![],
    )
    .unwrap();
    let id = *project.id.as_uuid();
    PgProjectStore::new(f.pg.pool.clone())
        .create_project(&project)
        .await
        .unwrap();
    set_description(
        f,
        id,
        "Runs the Dahej plant's orders through the SCB backend.",
    )
    .await;
    // A project reads the connectors it turned on.
    korestra_api::connectors::enable(
        &f.pg.pool,
        *f.ctx.tenant_id.as_uuid(),
        id,
        &["github", "atlassian", "slack"],
        None,
    )
    .await
    .unwrap();
    id
}

async fn set_description(f: &Fixture, project: Uuid, description: &str) {
    sqlx::query("UPDATE projects SET description = $3 WHERE tenant_id = $1 AND id = $2")
        .bind(f.ctx.tenant_id.as_uuid())
        .bind(project)
        .bind(description)
        .execute(&f.pg.pool)
        .await
        .unwrap();
}

async fn found(f: &Fixture, project: Uuid) -> Vec<(String, Value)> {
    sqlx::query_as(
        "SELECT r.item_ref, r.metadata FROM source_revisions r
           JOIN sources s ON s.tenant_id = r.tenant_id AND s.project_id = r.project_id
                         AND s.id = r.source_id
          WHERE r.tenant_id = $1 AND r.project_id = $2 AND s.provider = 'reference'
          ORDER BY r.item_ref",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(project)
    .fetch_all(&f.pg.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_project_without_links_is_searched_everywhere_by_its_name_and_description() {
    let f = fixture().await;
    let project = unlinked_project(&f).await;
    let (svc, prompts) = model(terms_model);
    let live = FakeLive {
        unavailable: vec!["slack-user"],
        ..Default::default()
    };

    let reports = search_references(
        &f.pg.pool,
        &f.state.evidence,
        &live,
        Some((&svc, "fake")),
        f.ctx,
        project,
        now_settings(),
    )
    .await
    .unwrap();

    // The search profile came from the name AND the description.
    assert!(
        prompts.lock().unwrap()[0].contains("Runs the Dahej plant's orders"),
        "the description is what the terms are chosen from"
    );
    let jira = reports.iter().find(|r| r.provider == "jira").unwrap();
    assert_eq!(
        jira.terms,
        vec!["Shreenathji Chemicals", "SCB backend", "Dahej plant"],
        "{reports:?}"
    );
    let called = live.called();
    for term in ["Shreenathji Chemicals", "SCB backend", "Dahej plant"] {
        assert!(
            called.contains(&format!("find_references jira \"{term}\" since=none")),
            "{called:?}"
        );
    }

    // No link is no reason to skip GitHub: the token's own account bounds it.
    let github = reports.iter().find(|r| r.provider == "github").unwrap();
    assert_eq!(github.skipped, None, "{reports:?}");
    assert!(
        called.iter().any(|c| c == "github owners acme-self"),
        "{called:?}"
    );

    // Slack cannot be searched with a bot token; the reason says so.
    let slack = reports.iter().find(|r| r.provider == "slack").unwrap();
    assert!(
        slack
            .skipped
            .as_deref()
            .is_some_and(|s| s.contains("token")),
        "{reports:?}"
    );

    // Found and kept, each with the term that found it. Nothing is inside a
    // link: this project has none.
    let hits = found(&f, project).await;
    assert!(hits.iter().any(|(i, _)| i.contains("SEC-1")), "{hits:?}");
    assert!(hits.iter().any(|(i, _)| i.contains("PAY-7")), "{hits:?}");
    for (_, meta) in &hits {
        assert_eq!(meta["found_by_term"], "Shreenathji Chemicals", "{meta}");
        assert_eq!(meta["in_link"], false, "{meta}");
    }

    // What the Projects screen shows: the profile, each tool, what was found.
    let (status, body) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{project}/discovery"),
        None,
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(
        body["profile"]["names"],
        json!(["Shreenathji Chemicals", "SCB backend"])
    );
    assert_eq!(body["profile"]["topics"], json!(["Dahej plant"]));
    let tools = body["tools"].as_array().unwrap();
    let slack = tools.iter().find(|t| t["provider"] == "slack").unwrap();
    assert!(
        slack["skipped"].as_str().unwrap_or("").contains("token"),
        "{body}"
    );
    let items = body["found"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|i| i["title"].as_str().unwrap_or("").contains("SEC-1")
                && i["term"] == "Shreenathji Chemicals"
                && i["in_link"] == false),
        "{body}"
    );
    assert_eq!(body["links"], json!([]), "the owner gave no links");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

#[tokio::test]
async fn a_changed_description_searches_everything_again() {
    let f = fixture().await;
    let project = unlinked_project(&f).await;
    let (svc, prompts) = model(terms_model);
    let live = FakeLive::default();
    let hourly = ReferenceSettings {
        every: chrono::Duration::minutes(60),
        per_provider: 10,
    };
    search_references(
        &f.pg.pool,
        &f.state.evidence,
        &live,
        Some((&svc, "fake")),
        f.ctx,
        project,
        hourly,
    )
    .await
    .unwrap();
    let asked = prompts.lock().unwrap().len();

    // Not due, same profile: nothing is asked.
    let calls = live.called().len();
    let again = search_references(
        &f.pg.pool,
        &f.state.evidence,
        &live,
        Some((&svc, "fake")),
        f.ctx,
        project,
        hourly,
    )
    .await
    .unwrap();
    assert!(again.iter().all(|r| r.skipped.is_some()), "{again:?}");
    assert_eq!(live.called().len(), calls);

    // A new description is a new profile: due at once, and from the start.
    set_description(&f, project, "Dispatch planning for the Dahej plant.").await;
    let changed = search_references(
        &f.pg.pool,
        &f.state.evidence,
        &live,
        Some((&svc, "fake")),
        f.ctx,
        project,
        hourly,
    )
    .await
    .unwrap();
    let jira = changed.iter().find(|r| r.provider == "jira").unwrap();
    assert_eq!(jira.skipped, None, "{changed:?}");
    assert_eq!(jira.since, None, "a new profile searches everything again");
    assert_eq!(
        prompts.lock().unwrap().len(),
        asked + 1,
        "terms asked again"
    );

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}

// ---------------------------------------------------------------------------
// A linked space is where Korestra starts, not the project.
// ---------------------------------------------------------------------------

const OURS: &str = "Dahej plant: the reactor R-12 is cleaned every Monday.";
const THEIRS: &str = "KANDLA depot THEIRSMARKER: trucks unload at gate 3 only.";
const LINKED: &str = "KANDLA depot LINKEDMARKER handover notes the owner pointed at directly.";
const UNDER_LINKED: &str = "KANDLA depot CHILDMARKER checklist kept under the linked page.";

fn judge(prompt: &str) -> String {
    if prompt.contains("conflict-classification-v1") {
        return json!({"schema_version": "conflict-classification-v1", "comparisons": []})
            .to_string();
    }
    if prompt.contains("Choose SEARCH TERMS") {
        return json!({"names": [], "topics": []}).to_string();
    }
    let Some(data) = prompt.rsplit("EVIDENCE_DATA:").next() else {
        return EMPTY_EXTRACTION.into();
    };
    let evidence: Vec<(String, String)> = serde_json::from_str(data.trim()).unwrap_or_default();
    let mut claims = Vec::new();
    let mut aside = Vec::new();
    for (id, text) in &evidence {
        if text.contains("KANDLA") {
            aside.push(json!({"revision_id": id, "reason": "about the Kandla depot"}));
        }
        if text.contains("reactor R-12 is cleaned every Monday") {
            claims.push(json!({
                "temporary_id": "c1", "subject_ref": null, "subject_label": "reactor R-12",
                "predicate": "cleaning day", "value": "Monday",
                "statement": "Reactor R-12 is cleaned every Monday.",
                "kind": "requirement", "modality": "asserted",
                "scope": {"component": null, "environment": null, "customer_segment": null, "release": null},
                "valid_from": null, "valid_to": null,
                "evidence": [{"revision_id": id, "start": 0, "end": 1,
                              "quote": "the reactor R-12 is cleaned every Monday"}],
                "uncertainty": []
            }));
        }
    }
    json!({"schema_version": "claim-extraction-v1", "claims": claims, "relationships": [],
           "needs_context": [], "not_about_project": aside})
    .to_string()
}

async fn page(f: &Fixture, id: &str, title: &str, text: &str, ancestors: Value) -> Uuid {
    let record = json!({"kind": "confluence_page", "id": id, "space_key": "ENG", "title": title,
                        "body_text": text, "ancestor_ids": ancestors});
    let obj = f.state.evidence.put(record.to_string().as_bytes()).unwrap();
    let rev = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO source_revisions
           (tenant_id,project_id,source_id,id,native_version,item_ref,content_hash,
            observed_timestamp,object_ref,created_at)
         VALUES ($1,$2,$3,$4,'v1',$5,$6,NOW(),$7,NOW())",
    )
    .bind(f.ctx.tenant_id.as_uuid())
    .bind(f.project.as_uuid())
    .bind(f.confluence_source)
    .bind(rev)
    .bind(format!("confluence\u{1f}acct\u{1f}{id}"))
    .bind(format!("hash-{id}"))
    .bind(obj.as_str())
    .execute(&f.pg.pool)
    .await
    .unwrap();
    rev
}

#[tokio::test]
async fn items_of_a_linked_space_about_another_project_are_set_aside() {
    let f = fixture().await;
    let tenant = *f.ctx.tenant_id.as_uuid();
    let project = *f.project.as_uuid();
    set_description(&f, project, "Operations of the Dahej plant.").await;
    // The owner linked the ENG space AND one page in it directly.
    for (kind, page_id, label) in [
        ("confluence_space", None, "Confluence space ENG"),
        ("confluence_page", Some("300"), "Confluence page 300"),
    ] {
        sqlx::query(
            "INSERT INTO project_links (tenant_id, project_id, id, url, provider, container, kind,
                                        page_id, label, created_at)
             VALUES ($1, $2, $3, $4, 'confluence', 'ENG', $5, $6, $7, NOW())",
        )
        .bind(tenant)
        .bind(project)
        .bind(Uuid::new_v4())
        .bind(format!("https://acme.atlassian.net/wiki/spaces/ENG/{kind}"))
        .bind(kind)
        .bind(page_id)
        .bind(label)
        .execute(&f.pg.pool)
        .await
        .unwrap();
    }
    let ours = page(&f, "100", "Reactor cleaning", OURS, json!([])).await;
    let theirs = page(&f, "200", "Kandla depot", THEIRS, json!([])).await;
    let linked = page(&f, "300", "Handover", LINKED, json!([])).await;
    let child = page(&f, "301", "Checklist", UNDER_LINKED, json!(["300"])).await;

    let (svc, prompts) = model(judge);
    let report = distill_project(
        &f.pg.pool,
        &f.state.evidence,
        &svc,
        "fake",
        f.ctx,
        project,
        DistillLimits::default(),
    )
    .await
    .unwrap();

    // Extraction was told what the project is.
    let extraction = prompts
        .lock()
        .unwrap()
        .iter()
        .find(|p| p.contains("EVIDENCE_DATA:"))
        .cloned()
        .unwrap();
    assert!(
        extraction.contains("PROJECT_DATA:")
            && extraction.contains("Operations of the Dahej plant."),
        "{extraction}"
    );
    assert_eq!(report.not_about_project, 1, "{report:?}");
    assert_eq!(report.proposals_created, 1, "{report:?}");

    let distilled = |rev: Uuid| {
        let pool = f.pg.pool.clone();
        async move {
            sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT status, reason FROM revision_distillations
                  WHERE tenant_id = $1 AND project_id = $2 AND revision_id = $3",
            )
            .bind(tenant)
            .bind(project)
            .bind(rev)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let (status, reason) = distilled(theirs).await;
    assert_eq!(status, "skipped");
    // The model's description of an item not about the project is not kept.
    assert_eq!(reason.as_deref(), Some("not about this project"));
    assert_eq!(distilled(ours).await.0, "done");
    // What the owner pointed at — the page and what is under it — stays the
    // project's whatever the model says.
    assert_eq!(distilled(linked).await.0, "done");
    assert_eq!(distilled(child).await.0, "done");

    let verdicts: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT item_ref, verdict, decided_by FROM item_relevance
          WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3 ORDER BY item_ref",
    )
    .bind(tenant)
    .bind(project)
    .bind(f.confluence_source)
    .fetch_all(&f.pg.pool)
    .await
    .unwrap();
    let verdict = |id: &str| {
        verdicts
            .iter()
            .find(|(item, _, _)| item.ends_with(&format!("\u{1f}{id}")))
            .map(|(_, v, by)| (v.as_str(), by.as_str()))
    };
    assert_eq!(verdict("100"), Some(("relevant", "model")), "{verdicts:?}");
    assert_eq!(verdict("200"), Some(("not_relevant", "model")));
    assert_eq!(verdict("300"), Some(("relevant", "owner_link")));
    assert_eq!(verdict("301"), Some(("relevant", "owner_link")));

    // Chat's search of collected sources leaves the other project out. Only
    // what the agent kept is searchable: keep all
    // four pages, so the set-aside one is excluded by its verdict alone.
    keep_all_items(&f).await;
    fn searcher(prompt: &str) -> String {
        if steps_so_far(prompt) == 0 {
            return tools(json!([{"tool": "search_sources", "args": {"query": "KANDLA depot"}}]));
        }
        answer(json!([{"text": "Nothing about the depot here.", "citation_ids": []}]))
    }
    let (chat_svc, chat_prompts) = model(searcher);
    chat_turn(
        turn(&f, Some((&chat_svc, "fake")), None, None),
        &ChatInput {
            message: "What about the Kandla depot?".into(),
            history: vec![],
            include_sources: true,
            include_pending: false,
        },
    )
    .await
    .unwrap();
    let second = chat_prompts.lock().unwrap()[1].clone();
    let results = serde_json::to_string(&tool_results(&second)).unwrap();
    assert!(!results.contains("THEIRSMARKER"), "{results}");
    assert!(
        results.contains("LINKEDMARKER"),
        "a directly linked page is still searched: {results}"
    );

    // The Projects screen: per link, what was found to be about the project.
    let (_, body) = call(
        &f.state,
        "GET",
        &format!("/api/v1/projects/{project}/discovery"),
        None,
    )
    .await;
    let space = body["links"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["kind"] == "confluence_space")
        .cloned()
        .unwrap();
    assert_eq!(space["about_project"], 3, "{body}");
    assert_eq!(space["set_aside"], 1, "{body}");

    // A better description makes what was set aside readable again.
    set_description(
        &f,
        project,
        "Operations of the Dahej plant and the Kandla depot.",
    )
    .await;
    fn keep_all(prompt: &str) -> String {
        if prompt.contains("conflict-classification-v1") {
            return json!({"schema_version": "conflict-classification-v1", "comparisons": []})
                .to_string();
        }
        EMPTY_EXTRACTION.into()
    }
    let (svc, _) = model(keep_all);
    let again = distill_project(
        &f.pg.pool,
        &f.state.evidence,
        &svc,
        "fake",
        f.ctx,
        project,
        DistillLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        again.revisions_sent, 1,
        "only the set-aside page: {again:?}"
    );
    assert_eq!(distilled(theirs).await.0, "done");

    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
