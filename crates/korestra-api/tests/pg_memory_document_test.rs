// SPDX-License-Identifier: Apache-2.0
//! The memory agent:
//! after a Submit, the model rewrites the project's memory
//! document from APPROVED claims only, and every line that states something
//! cites them.

use axum::http::StatusCode;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

use korestra_model::{ModelService, Provider, ProviderFailure, ProviderResponse};

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
#[path = "support/loop_world.rs"]
mod loop_world;
use loop_world::World;

fn short(id: Uuid) -> String {
    id.to_string()[..8].to_string()
}

#[tokio::test]
async fn the_memory_document_keeps_only_lines_that_cite_approved_claims() {
    let w = World::new("memdoc").await;
    let a = w
        .approved(
            "Orders database",
            "engine",
            "PostgreSQL",
            "Orders are stored in PostgreSQL.",
        )
        .await;
    let b = w
        .approved(
            "Card payments",
            "provider",
            "Stripe",
            "Card payments go through Stripe.",
        )
        .await;
    let doc = format!(
        "# Architecture\n\n- Orders are stored in PostgreSQL. [C:{}]\n\
         - Card payments use Stripe. [C:{}]\n\
         - The team loves Rust.\n\
         - Deploys are on Fridays. [C:deadbeef]\n",
        short(a),
        short(b)
    );
    let model = ModelService::with_fixture_output(doc);
    let folder = std::env::temp_dir().join(format!("korestra-memdoc-{}", Uuid::new_v4()));
    let report = korestra_api::memory::rewrite_memory(
        &w.pg.pool,
        &model,
        "fixture",
        *w.tenant.as_uuid(),
        w.project,
        None,
        Some(&folder),
    )
    .await
    .unwrap();
    assert_eq!(report.version, 1, "{report:?}");
    assert_eq!(report.claims, 2, "{report:?}");
    assert_eq!(
        report.lines_dropped, 2,
        "an uncited line and one citing only an unknown claim: {report:?}"
    );

    let (status, body) = w
        .call(
            "GET",
            &format!("/api/v1/projects/{}/memory", w.project),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let content = body["content"].as_str().unwrap();
    assert!(content.contains("# Architecture"), "{content}");
    assert!(content.contains("PostgreSQL"), "{content}");
    assert!(content.contains("Stripe"), "{content}");
    assert!(!content.contains("loves Rust"), "uncited: {content}");
    assert!(
        !content.contains("Fridays"),
        "cites nothing real: {content}"
    );
    assert_eq!(body["version"], 1);
    // Each citation comes with the statement it stands for, so the page can
    // show that instead of a hash.
    assert_eq!(
        body["statements"][short(a)],
        "Orders are stored in PostgreSQL.",
        "{body}"
    );
    assert_eq!(
        body["statements"].as_object().unwrap().len(),
        2,
        "only the statements the document cites: {body}"
    );
    let file = std::fs::read_to_string(folder.join("MEMORY.md")).unwrap();
    assert_eq!(file, content, "mirrored in the project's folder");

    // A second rewrite is a new version; the first is kept.
    korestra_api::memory::rewrite_memory(
        &w.pg.pool,
        &model,
        "fixture",
        *w.tenant.as_uuid(),
        w.project,
        None,
        Some(&folder),
    )
    .await
    .unwrap();
    let versions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM memory_documents WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project)
    .fetch_one(&w.pg.pool)
    .await
    .unwrap();
    assert_eq!(versions, 2);
    std::fs::remove_dir_all(&folder).ok();
    w.finish().await;
}

/// Answers with one line per claim the prompt lists, citing it — so the test
/// can see which claims each call was given. Asked for an update, it notes
/// the ADDED statements, in the section "## Part" when the memory has one.
struct Echo {
    prompts: Arc<Mutex<Vec<String>>>,
}

fn ids_in(text: &str) -> Vec<String> {
    text.split("[C:")
        .skip(1)
        .map(|piece| piece.chars().take(8).collect())
        .collect()
}

#[async_trait::async_trait]
impl Provider for Echo {
    fn model_id(&self) -> String {
        "echo".into()
    }
    async fn complete(&self, prompt: String) -> Result<ProviderResponse, ProviderFailure> {
        let out = match prompt.split_once("\nMEMORY:\n") {
            Some((_, memory)) => {
                let (memory, rest) = memory.split_once("\nADDED:\n").unwrap_or((memory, ""));
                let added = rest.split("\nCHANGED:\n").next().unwrap_or("");
                let lines: String = ids_in(added)
                    .iter()
                    .map(|id| format!("- noted [C:{id}]\n"))
                    .collect();
                let lines_of: Vec<&str> = memory.lines().collect();
                let part = lines_of
                    .windows(2)
                    .find(|w| w[0].starts_with("@@ S") && w[1] == "## Part")
                    .map(|w| w[0].trim_start_matches("@@ ").to_string());
                match (lines.is_empty(), part) {
                    (true, _) => String::new(),
                    (false, Some(section)) => format!("@@ {section} append\n{lines}"),
                    (false, None) => format!("@@ new\n## Part\n{lines}"),
                }
            }
            None => {
                let mut out = String::from("## Part\n");
                for id in ids_in(&prompt) {
                    out.push_str(&format!("- noted [C:{id}]\n"));
                }
                out
            }
        };
        self.prompts.lock().unwrap().push(prompt);
        Ok(ProviderResponse {
            text: out,
            cost_micros: 1,
            total_tokens: None,
            usage: Default::default(),
        })
    }
}

#[tokio::test]
async fn memory_too_big_for_one_call_is_written_in_parts_that_fit() {
    let w = World::new("memparts").await;
    let mut ids = Vec::new();
    for i in 0..24 {
        ids.push(
            w.approved(
                &format!("Component {i}"),
                "detail",
                &format!("value {i}"),
                &format!(
                    "Component {i} {}",
                    "handles a long and detailed responsibility ".repeat(12)
                ),
            )
            .await,
        );
    }
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let model = ModelService::new(
        Box::new(Echo {
            prompts: prompts.clone(),
        }),
        u64::MAX,
    )
    .with_context_window(6_000);
    let budget = model.input_budget_tokens();
    let report = korestra_api::memory::rewrite_memory(
        &w.pg.pool,
        &model,
        "echo",
        *w.tenant.as_uuid(),
        w.project,
        None,
        None,
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    assert!(sent.len() >= 2, "{} call(s)", sent.len());
    for p in &sent {
        assert!(
            korestra_model::estimate_tokens(p) <= budget,
            "{} > {budget}",
            korestra_model::estimate_tokens(p)
        );
    }
    assert_eq!(report.claims, 24);
    let doc: String = sqlx::query_scalar(
        "SELECT content FROM memory_documents WHERE tenant_id = $1 AND project_id = $2
          ORDER BY version DESC LIMIT 1",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project)
    .fetch_one(&w.pg.pool)
    .await
    .unwrap();
    for id in ids {
        assert!(doc.contains(&short(id)), "every claim is covered: {id}");
    }
    w.finish().await;
}

/// Seen in use: "memory failed: model: provider
/// failure: timeout after 3 attempts". The memory fit the input window, so the
/// whole document was asked for in one answer, too long to write in time.
#[tokio::test]
async fn memory_too_long_for_one_answer_is_written_in_parts_merged_under_one_heading() {
    let w = World::new("memanswer").await;
    let mut ids = Vec::new();
    for i in 0..24 {
        ids.push(
            w.approved(
                &format!("Component {i}"),
                "detail",
                &format!("value {i}"),
                &format!(
                    "Component {i} {}",
                    "handles a long and detailed responsibility ".repeat(12)
                ),
            )
            .await,
        );
    }
    let prompts = Arc::new(Mutex::new(Vec::new()));
    // Default window (256k) and default output limit: nothing is too big to send.
    let model = ModelService::new(
        Box::new(Echo {
            prompts: prompts.clone(),
        }),
        u64::MAX,
    );
    let report = korestra_api::memory::rewrite_memory(
        &w.pg.pool,
        &model,
        "echo",
        *w.tenant.as_uuid(),
        w.project,
        None,
        None,
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    assert!(
        sent.len() >= 2,
        "one answer would restate every claim: {} call(s)",
        sent.len()
    );
    assert_eq!(report.claims, 24);
    let doc: String = sqlx::query_scalar(
        "SELECT content FROM memory_documents WHERE tenant_id = $1 AND project_id = $2
          ORDER BY version DESC LIMIT 1",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project)
    .fetch_one(&w.pg.pool)
    .await
    .unwrap();
    assert_eq!(
        doc.matches("## Part").count(),
        1,
        "a heading every part wrote appears once: {doc}"
    );
    for id in ids {
        assert!(doc.contains(&short(id)), "every claim is covered: {id}");
    }
    w.finish().await;
}

/// Echoes, and on its first call someone else publishes another statement —
/// as a Submit, a chat correction or another run could while a rewrite waits
/// for the model.
struct PublishesMidway {
    pool: sqlx::PgPool,
    tenant: Uuid,
    project: Uuid,
    principal: Uuid,
    late: Uuid,
    calls: Arc<Mutex<usize>>,
    inner: Echo,
}

#[async_trait::async_trait]
impl Provider for PublishesMidway {
    fn model_id(&self) -> String {
        "midway".into()
    }
    async fn complete(&self, prompt: String) -> Result<ProviderResponse, ProviderFailure> {
        let first = {
            let mut n = self.calls.lock().unwrap();
            *n += 1;
            *n == 1
        };
        if first {
            for sql in [
                "INSERT INTO claims (tenant_id, project_id, id, claim_version, subject, predicate,
                                     object_value, kind, modality, scope, status, recorded_at,
                                     created_at, updated_at)
                 VALUES ($1,$2,$3,1,'Refunds','schedule','nightly','decision','asserted','project',
                         'approved',NOW(),NOW(),NOW())",
                "INSERT INTO claim_history (tenant_id, project_id, claim_id, claim_version, subject,
                                            predicate, object_value, kind, modality, scope,
                                            review_status, lifecycle, dispute, support, known_at,
                                            recorded_by, evidence_revision_ids, statement, created_at)
                 VALUES ($1,$2,$3,1,'Refunds','schedule','nightly','decision','asserted','project',
                         'approved','current','clear','unavailable',NOW(),$4,'[]'::jsonb,
                         'Refunds are reconciled nightly.',NOW())",
            ] {
                sqlx::query(sql)
                    .bind(self.tenant)
                    .bind(self.project)
                    .bind(self.late)
                    .bind(self.principal)
                    .execute(&self.pool)
                    .await
                    .unwrap();
            }
        }
        self.inner.complete(prompt).await
    }
}

/// A memory rewrite works from the latest memory: what was written after
/// the rewrite started is not lost.
#[tokio::test]
async fn a_rewrite_that_memory_changed_under_is_written_again_from_the_latest() {
    let w = World::new("memrace").await;
    let first = w
        .approved(
            "Orders database",
            "engine",
            "PostgreSQL",
            "Orders are stored in PostgreSQL.",
        )
        .await;
    let late = Uuid::new_v4();
    let calls = Arc::new(Mutex::new(0));
    let model = ModelService::new(
        Box::new(PublishesMidway {
            pool: w.pg.pool.clone(),
            tenant: *w.tenant.as_uuid(),
            project: w.project,
            principal: *w.ctx().principal_id.as_uuid(),
            late,
            calls: calls.clone(),
            inner: Echo {
                prompts: Arc::new(Mutex::new(Vec::new())),
            },
        }),
        u64::MAX,
    );
    let report = korestra_api::memory::rewrite_memory(
        &w.pg.pool,
        &model,
        "midway",
        *w.tenant.as_uuid(),
        w.project,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(*calls.lock().unwrap(), 2, "written again: {report:?}");
    let latest = korestra_api::memory::latest_content(&w.pg.pool, *w.tenant.as_uuid(), w.project)
        .await
        .unwrap()
        .unwrap();
    assert!(latest.contains(&short(first)), "{latest}");
    assert!(
        latest.contains(&short(late)),
        "the statement published meanwhile: {latest}"
    );
    assert_eq!(
        report.version, 1,
        "one document, from the latest memory: {report:?}"
    );
    w.finish().await;
}

/// Echo that takes its time and counts how many calls run at once.
struct SlowEcho {
    inner: Echo,
    now: Arc<Mutex<(usize, usize)>>,
}

#[async_trait::async_trait]
impl Provider for SlowEcho {
    fn model_id(&self) -> String {
        "slow-echo".into()
    }
    async fn complete(&self, prompt: String) -> Result<ProviderResponse, ProviderFailure> {
        {
            let mut n = self.now.lock().unwrap();
            n.0 += 1;
            n.1 = n.1.max(n.0);
        }
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        self.now.lock().unwrap().0 -= 1;
        self.inner.complete(prompt).await
    }
}

/// Sections must not be written blind to each other. A
/// memory too long for one answer is written in batches one after another
/// (they ran at the same time, each seeing only its own statements), and each
/// later batch reads the document the ones before it wrote.
#[tokio::test]
async fn each_batch_of_a_long_whole_write_reads_what_the_batches_before_it_wrote() {
    let w = World::new("membatches").await;
    let ids = approved_components(&w, 24).await;
    let (model, prompts) = echo_model();
    korestra_api::memory::rewrite_memory(
        &w.pg.pool,
        &model,
        "echo",
        *w.tenant.as_uuid(),
        w.project,
        None,
        None,
    )
    .await
    .unwrap();
    let sent = prompts.lock().unwrap().clone();
    assert!(sent.len() >= 2, "written in batches: {}", sent.len());
    for k in 1..sent.len() {
        let memory = sent[k]
            .split_once("\nMEMORY:\n")
            .expect("a later batch is an update")
            .1
            .split("\nADDED:\n")
            .next()
            .unwrap();
        for id in claims_sent(&sent[..k]) {
            assert!(
                memory.contains(&format!("[C:{id}]")),
                "batch {k} reads what batch {id} was written in"
            );
        }
    }
    let doc = korestra_api::memory::latest_content(&w.pg.pool, *w.tenant.as_uuid(), w.project)
        .await
        .unwrap()
        .unwrap();
    for id in ids {
        assert!(doc.contains(&short(id)), "every claim is covered: {id}");
    }
    assert_eq!(doc.matches("## Part").count(), 1, "{doc}");
    w.finish().await;
}

fn echo_model() -> (ModelService, Arc<Mutex<Vec<String>>>) {
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let model = ModelService::new(
        Box::new(Echo {
            prompts: prompts.clone(),
        }),
        u64::MAX,
    );
    (model, prompts)
}

async fn documents(w: &World) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM memory_documents WHERE tenant_id = $1 AND project_id = $2",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project)
    .fetch_one(&w.pg.pool)
    .await
    .unwrap()
}

/// Applying and rewriting memory after a Submit took long. Nothing is written
/// when no statement changed; an update reads the WHOLE memory, and is sent as new only the
/// statements that changed — one call, not every part again.
#[tokio::test]
async fn an_update_is_sent_the_whole_memory_and_only_what_changed() {
    let w = World::new("memdelta").await;
    let mut ids = approved_components(&w, 24).await;
    let (model, prompts) = echo_model();
    let update = || {
        korestra_api::memory::update_memory(
            &w.pg.pool,
            &model,
            "echo",
            *w.tenant.as_uuid(),
            w.project,
            None,
            None,
        )
    };
    let first = update().await.unwrap();
    let written = prompts.lock().unwrap().len();
    assert!(written >= 2, "written in batches: {written}");
    assert_eq!(first.version, 1, "{first:?}");

    // Nothing changed: no model call, no new version.
    let same = update().await.unwrap();
    assert_eq!(prompts.lock().unwrap().len(), written, "{same:?}");
    assert_eq!(same.version, 1, "{same:?}");
    assert!(same.unchanged, "{same:?}");
    assert_eq!(documents(&w).await, 1);

    // One statement added: one call, reading the whole memory.
    let late = w
        .approved(
            "Zeta service",
            "detail",
            "late",
            "Zeta service answers refunds within a day.",
        )
        .await;
    let next = update().await.unwrap();
    let sent = prompts.lock().unwrap()[written..].to_vec();
    assert_eq!(sent.len(), 1, "one update: {next:?}");
    assert_eq!(
        claims_sent(&sent),
        [short(late)].into_iter().collect(),
        "only the new statement is sent as new"
    );
    let memory = sent[0].split_once("\nMEMORY:\n").unwrap().1;
    for id in &ids {
        assert!(
            memory.contains(&short(*id)),
            "the whole memory is read: {id}"
        );
    }
    assert_eq!(next.version, 2, "{next:?}");
    let doc = korestra_api::memory::latest_content(&w.pg.pool, *w.tenant.as_uuid(), w.project)
        .await
        .unwrap()
        .unwrap();
    ids.push(late);
    for id in &ids {
        assert!(doc.contains(&short(*id)), "every claim is covered: {id}");
    }
    assert_eq!(doc.matches("## Part").count(), 1, "one heading: {doc}");

    // Asked for: everything again.
    let before = prompts.lock().unwrap().len();
    korestra_api::memory::rewrite_memory(
        &w.pg.pool,
        &model,
        "echo",
        *w.tenant.as_uuid(),
        w.project,
        None,
        None,
    )
    .await
    .unwrap();
    assert!(
        prompts.lock().unwrap().len() - before >= written,
        "a whole rewrite writes everything again"
    );
    w.finish().await;
}

async fn queued_submission(w: &World) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO review_submissions (tenant_id, project_id, id, actor_id, items, status, created_at)
         VALUES ($1, $2, $3, $4, '[]'::jsonb, 'queued', NOW())",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project)
    .bind(id)
    .bind(w.ctx().principal_id.as_uuid())
    .execute(&w.pg.pool)
    .await
    .unwrap();
    id
}

async fn memory_status(w: &World, submission: Uuid) -> String {
    sqlx::query_scalar(
        "SELECT memory_status FROM review_submissions WHERE tenant_id = $1 AND id = $2",
    )
    .bind(w.tenant.as_uuid())
    .bind(submission)
    .fetch_one(&w.pg.pool)
    .await
    .unwrap()
}

/// A Submit whose decisions changed no approved statement (Mark read, Leave
/// open, Reject) leaves the document as it is, at once; "Rewrite memory now"
/// still writes it again.
#[tokio::test]
async fn a_submit_that_changed_no_statement_does_not_rewrite_the_document() {
    let w = World::new("memsame").await;
    w.approved("Billing", "currency", "EUR", "Invoices are issued in EUR.")
        .await;
    let (model, prompts) = echo_model();
    let apply = |submission: Uuid, whole: bool| {
        let model = &model;
        let w = &w;
        async move {
            korestra_api::inbox::apply_submission(
                &w.pg.pool,
                Some((model, "echo")),
                *w.tenant.as_uuid(),
                w.project,
                submission,
                None,
                whole,
            )
            .await
            .unwrap()
        }
    };
    let s1 = queued_submission(&w).await;
    apply(s1, false).await;
    assert!(memory_status(&w, s1)
        .await
        .starts_with("rewritten: version 1"));
    let calls = prompts.lock().unwrap().len();

    let s2 = queued_submission(&w).await;
    apply(s2, false).await;
    assert_eq!(
        memory_status(&w, s2).await,
        "unchanged: version 1 (no approved statement changed)"
    );
    assert_eq!(prompts.lock().unwrap().len(), calls, "no model call");
    assert_eq!(documents(&w).await, 1);

    let s3 = queued_submission(&w).await;
    apply(s3, true).await;
    assert!(memory_status(&w, s3)
        .await
        .starts_with("rewritten: version 2"));
    w.finish().await;
}

/// The claim ids calls were asked to write: a whole write's CLAIMS, an
/// update's ADDED — not the memory an update read.
fn claims_sent(prompts: &[String]) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    for p in prompts {
        let claims = match p.split_once("\nADDED:\n") {
            Some((_, rest)) => rest.split("\nCHANGED:\n").next().unwrap_or(""),
            None => p.rsplit("\nCLAIMS:\n").next().unwrap_or(""),
        };
        out.extend(ids_in(claims));
    }
    out
}

async fn approved_components(w: &World, n: usize) -> Vec<Uuid> {
    let mut ids = Vec::new();
    for i in 0..n {
        ids.push(
            w.approved(
                &format!("Component {i:02}"),
                "detail",
                &format!("value {i}"),
                &format!(
                    "Component {i} {}",
                    "handles a long and detailed responsibility ".repeat(24)
                ),
            )
            .await,
        );
    }
    ids
}

/// Writing memory after a run once cost more than all of the run's steps. A run publishes statements about many subjects,
/// and nearly every part was written again. Now the run's statements are sent
/// once, beside the whole memory, and nothing written earlier is sent as new.
#[tokio::test]
async fn statements_a_run_adds_are_sent_once_beside_the_whole_memory() {
    let w = World::new("memrun").await;
    let old = approved_components(&w, 24).await;
    let (model, prompts) = echo_model();
    let update = || {
        korestra_api::memory::refresh_after_publication(
            &w.pg.pool,
            &model,
            "echo",
            *w.tenant.as_uuid(),
            w.project,
        )
    };
    update().await;
    let written = prompts.lock().unwrap().len();

    // A later run: one statement next to each existing subject.
    let mut added = Vec::new();
    for i in 0..24 {
        added.push(
            w.approved(
                &format!("Component {i:02} cache"),
                "detail",
                "cached",
                &format!("Component {i} caches its answers for a minute."),
            )
            .await,
        );
    }
    let said = update().await;
    let sent = prompts.lock().unwrap()[written..].to_vec();
    assert_eq!(sent.len(), 1, "{said}");
    assert_eq!(
        claims_sent(&sent),
        added.iter().map(|id| short(*id)).collect(),
        "{said}"
    );
    let memory = sent[0].split_once("\nMEMORY:\n").unwrap().1;
    for id in &old {
        assert!(
            memory.contains(&short(*id)),
            "the whole memory is read: {id}"
        );
    }
    let doc = korestra_api::memory::latest_content(&w.pg.pool, *w.tenant.as_uuid(), w.project)
        .await
        .unwrap()
        .unwrap();
    for id in old.iter().chain(&added) {
        assert!(doc.contains(&short(*id)), "every claim is covered: {id}");
    }
    w.finish().await;
}

/// After a scheduled run wrote memory, marking the Review items read and
/// pressing Submit paid for the whole write a second time. The items are in
/// Review as soon as they are published, before the run's memory write ends;
/// a Submit then started a second, whole write beside it. Now one write runs
/// at a time per project, and the one that waited finds nothing to do.
#[tokio::test]
async fn a_submit_made_while_memory_is_being_written_waits_and_writes_nothing_again() {
    let w = World::new("memwait").await;
    approved_components(&w, 12).await;
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let now = Arc::new(Mutex::new((0, 0)));
    let model = ModelService::new(
        Box::new(SlowEcho {
            inner: Echo {
                prompts: prompts.clone(),
            },
            now: now.clone(),
        }),
        u64::MAX,
    );
    let submission = queued_submission(&w).await;
    let run_write = korestra_api::memory::refresh_after_publication(
        &w.pg.pool,
        &model,
        "slow-echo",
        *w.tenant.as_uuid(),
        w.project,
    );
    let submit = async {
        // The run's write is waiting for the model.
        while now.lock().unwrap().1 == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        korestra_api::inbox::apply_submission(
            &w.pg.pool,
            Some((&model, "slow-echo")),
            *w.tenant.as_uuid(),
            w.project,
            submission,
            None,
            false,
        )
        .await
        .unwrap();
    };
    // While it waits, the Submit says so — it is not "applying".
    let watch = async {
        loop {
            let status = memory_status(&w, submission).await;
            if status.starts_with("waiting") {
                return Some(status);
            }
            if status.starts_with("unchanged") || status.starts_with("rewritten") {
                return None;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    let (said, (), waiting) = tokio::join!(run_write, submit, watch);
    let waiting = waiting.expect("the waiting Submit said it was waiting");
    assert!(waiting.contains("another memory write"), "{waiting}");
    assert!(said.starts_with("rewritten: version 1"), "{said}");
    assert_eq!(
        memory_status(&w, submission).await,
        "unchanged: version 1 (no approved statement changed)"
    );
    assert_eq!(documents(&w).await, 1, "one write");
    w.finish().await;
}

/// "Write it now" and "Rewrite now" with nothing approved made a new empty
/// version at each click (v1, v2 … "0 statement(s)"). Nothing approved and
/// nothing written before: nothing to write.
#[tokio::test]
async fn writing_memory_with_nothing_approved_makes_no_empty_version() {
    let w = World::new("memempty").await;
    let (model, prompts) = echo_model();
    for whole in [true, true, false] {
        let s = queued_submission(&w).await;
        korestra_api::inbox::apply_submission(
            &w.pg.pool,
            Some((&model, "echo")),
            *w.tenant.as_uuid(),
            w.project,
            s,
            None,
            whole,
        )
        .await
        .unwrap();
        assert_eq!(
            memory_status(&w, s).await,
            "unchanged: nothing is approved yet"
        );
    }
    assert_eq!(documents(&w).await, 0, "no empty version");
    assert!(prompts.lock().unwrap().is_empty(), "no model call");
    w.finish().await;
}

/// Answers from a script, one answer a call, keeping every prompt.
struct Scripted {
    answers: Arc<Mutex<Vec<String>>>,
    prompts: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl Provider for Scripted {
    fn model_id(&self) -> String {
        "scripted".into()
    }
    async fn complete(&self, prompt: String) -> Result<ProviderResponse, ProviderFailure> {
        self.prompts.lock().unwrap().push(prompt);
        let text = self.answers.lock().unwrap().remove(0);
        Ok(ProviderResponse {
            text,
            cost_micros: 1,
            total_tokens: None,
            usage: Default::default(),
        })
    }
}

/// A newer statement withdraws one memory rests on, as a supersession does.
async fn withdraw(w: &World, claim: Uuid) {
    sqlx::query(
        "INSERT INTO claim_history (tenant_id, project_id, claim_id, claim_version, subject,
                                    predicate, object_value, kind, modality, scope, review_status,
                                    lifecycle, dispute, support, known_at, recorded_by,
                                    evidence_revision_ids, statement, created_at)
         SELECT tenant_id, project_id, claim_id, claim_version + 1, subject, predicate,
                object_value, kind, modality, scope, review_status, 'superseded', dispute,
                support, NOW(), recorded_by, evidence_revision_ids, statement, NOW()
           FROM claim_history WHERE tenant_id = $1 AND project_id = $2 AND claim_id = $3
          ORDER BY claim_version DESC LIMIT 1",
    )
    .bind(w.tenant.as_uuid())
    .bind(w.project)
    .bind(claim)
    .execute(&w.pg.pool)
    .await
    .unwrap();
}

/// A change may concern several sections, so an update reads the whole memory
/// and sections never disagree. An update is shown the whole
/// document, section by section, with what changed, and its edits to several
/// sections are applied; the sections it leaves alone stay word for word.
#[tokio::test]
async fn an_update_reads_the_whole_memory_and_changes_every_section_a_statement_touches() {
    let w = World::new("memsections").await;
    let mysql = w
        .approved("Orders", "store", "MySQL", "Orders are stored in MySQL.")
        .await;
    let reporting = w
        .approved(
            "Reporting",
            "reads",
            "replicas",
            "Reporting will read the orders database's replicas.",
        )
        .await;
    let retention = w
        .approved("Orders", "kept", "7 years", "Orders are kept for 7 years.")
        .await;
    let (m, r, k) = (short(mysql), short(reporting), short(retention));
    let first = format!(
        "# Shop\n\n## Architecture and parts\n- Orders are stored in MySQL. [C:{m}]\n\n\
         ## Plans and pending work\n- Reporting will read MySQL replicas. [C:{r}][C:{m}]\n\n\
         ## Requirements and rules\n- Orders are kept for 7 years. [C:{k}]\n"
    );
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let answers = Arc::new(Mutex::new(vec![first]));
    let model = ModelService::new(
        Box::new(Scripted {
            answers: answers.clone(),
            prompts: prompts.clone(),
        }),
        u64::MAX,
    );
    let update = || {
        korestra_api::memory::update_memory(
            &w.pg.pool,
            &model,
            "scripted",
            *w.tenant.as_uuid(),
            w.project,
            None,
            None,
        )
    };
    update().await.unwrap();

    let postgres = w
        .approved(
            "Orders",
            "store",
            "PostgreSQL",
            "Orders moved to PostgreSQL.",
        )
        .await;
    withdraw(&w, mysql).await;
    let p = short(postgres);
    // The model answers with the two sections the move makes wrong.
    *answers.lock().unwrap() = vec![format!(
        "@@ S2\n## Architecture and parts\n- Orders are stored in PostgreSQL. [C:{p}]\n\
         @@ S3\n## Plans and pending work\n- Reporting will read PostgreSQL replicas. [C:{r}][C:{p}]\n"
    )];
    let report = update().await.unwrap();

    let sent = prompts.lock().unwrap().clone();
    assert_eq!(sent.len(), 2, "{report:?}");
    let prompt = &sent[1];
    for section in [
        format!("@@ S2\n## Architecture and parts\n- Orders are stored in MySQL. [C:{m}]\n"),
        format!("@@ S3\n## Plans and pending work\n- Reporting will read MySQL replicas. [C:{r}][C:{m}]\n"),
        format!("@@ S4\n## Requirements and rules\n- Orders are kept for 7 years. [C:{k}]\n"),
    ] {
        assert!(prompt.contains(&section), "the whole memory is read: {prompt}");
    }
    assert!(
        prompt.contains(&format!(
            "\nADDED:\n[C:{p}] (decision) Orders moved to PostgreSQL.\n"
        )),
        "{prompt}"
    );
    assert!(
        prompt.contains(&format!(
            "\nWITHDRAWN:\n[C:{m}] Orders are stored in MySQL.\n"
        )),
        "{prompt}"
    );
    let doc = korestra_api::memory::latest_content(&w.pg.pool, *w.tenant.as_uuid(), w.project)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        doc,
        format!(
            "# Shop\n\n## Architecture and parts\n- Orders are stored in PostgreSQL. [C:{p}]\n\n\
             ## Plans and pending work\n- Reporting will read PostgreSQL replicas. [C:{r}][C:{p}]\n\n\
             ## Requirements and rules\n- Orders are kept for 7 years. [C:{k}]\n"
        ),
        "{report:?}"
    );
    w.finish().await;
}

/// Answers each prompt with what a function makes of it.
struct Answering {
    answer: Box<dyn Fn(&str) -> String + Send + Sync>,
    prompts: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl Provider for Answering {
    fn model_id(&self) -> String {
        "answering".into()
    }
    async fn complete(&self, prompt: String) -> Result<ProviderResponse, ProviderFailure> {
        let text = (self.answer)(&prompt);
        self.prompts.lock().unwrap().push(prompt);
        Ok(ProviderResponse {
            text,
            cost_micros: 1,
            total_tokens: None,
            usage: Default::default(),
        })
    }
}

/// A memory larger than the model's input: the update is shown every
/// section's heading, the sections a change touches in full first, and may
/// only add to a section it did not see (a delete of one is ignored).
#[tokio::test]
async fn a_memory_larger_than_the_input_shows_touched_sections_first_and_keeps_unseen_ones() {
    let w = World::new("memoutline").await;
    let mysql = w
        .approved("Orders", "store", "MySQL", "Orders are stored in MySQL.")
        .await;
    let other = w
        .approved("Topics", "many", "yes", "The shop covers many topics.")
        .await;
    let (m, o) = (short(mysql), short(other));
    let mut big = String::from("# Shop\n");
    for i in 0..30 {
        big.push_str(&format!("\n## Topic {i}\n"));
        for _ in 0..6 {
            big.push_str(&format!(
                "- Topic {i} {} [C:{o}]\n",
                "is described at length here ".repeat(4)
            ));
        }
    }
    big.push_str(&format!(
        "\n## Architecture and parts\n- Orders are stored in MySQL. [C:{m}]\n"
    ));
    let first = Mutex::new(Some(big));
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let model = ModelService::new(
        Box::new(Answering {
            answer: Box::new(move |prompt: &str| {
                if let Some(doc) = first.lock().unwrap().take() {
                    return doc;
                }
                let header = |needle: &str| {
                    let lines: Vec<&str> = prompt.lines().collect();
                    lines
                        .windows(2)
                        .find(|w| w[0].starts_with("@@ S") && w[1].contains(needle))
                        .map(|w| w[0].split_whitespace().nth(1).unwrap().to_string())
                };
                let touched = header("## Architecture and parts").unwrap();
                let unseen = prompt
                    .lines()
                    .find(|l| l.ends_with("(not shown: append only)"))
                    .map(|l| l.split_whitespace().nth(1).unwrap().to_string())
                    .unwrap();
                let new_id = prompt
                    .split_once("\nADDED:\n[C:")
                    .unwrap()
                    .1
                    .chars()
                    .take(8)
                    .collect::<String>();
                format!(
                    "@@ {touched}\n## Architecture and parts\n- Orders moved to PostgreSQL. [C:{new_id}]\n\
                     @@ {unseen} delete\n"
                )
            }),
            prompts: prompts.clone(),
        }),
        u64::MAX,
    )
    .with_context_window(8_000)
    .with_max_output_tokens(2_000);
    let budget = model.input_budget_tokens();
    let update = || {
        korestra_api::memory::update_memory(
            &w.pg.pool,
            &model,
            "answering",
            *w.tenant.as_uuid(),
            w.project,
            None,
            None,
        )
    };
    update().await.unwrap();
    let before = korestra_api::memory::latest_content(&w.pg.pool, *w.tenant.as_uuid(), w.project)
        .await
        .unwrap()
        .unwrap();
    assert!(
        korestra_model::estimate_tokens(&before) > budget,
        "the memory is larger than the input"
    );
    let postgres = w
        .approved(
            "Orders",
            "store",
            "PostgreSQL",
            "Orders moved to PostgreSQL.",
        )
        .await;
    withdraw(&w, mysql).await;
    let report = update().await.unwrap();

    let sent = prompts.lock().unwrap().clone();
    let prompt = sent.last().unwrap();
    assert!(
        korestra_model::estimate_tokens(prompt) <= budget,
        "{} > {budget}",
        korestra_model::estimate_tokens(prompt)
    );
    assert!(
        prompt.contains(&format!(
            "## Architecture and parts\n- Orders are stored in MySQL. [C:{m}]\n"
        )),
        "the touched section is shown in full: {prompt}"
    );
    assert!(prompt.contains("## Topic 29"), "every heading is listed");
    let doc = korestra_api::memory::latest_content(&w.pg.pool, *w.tenant.as_uuid(), w.project)
        .await
        .unwrap()
        .unwrap();
    assert!(
        doc.contains(&format!(
            "- Orders moved to PostgreSQL. [C:{}]",
            short(postgres)
        )),
        "{report:?}"
    );
    assert!(!doc.contains("MySQL"), "{doc}");
    for i in 0..30 {
        assert!(
            doc.contains(&format!("## Topic {i}\n")),
            "a section not shown is never deleted: Topic {i} ({report:?})"
        );
    }
    assert!(
        report.notes.iter().any(|n| n.contains("1 edit(s) ignored")),
        "{report:?}"
    );
    w.finish().await;
}

/// Live drill (DeepSeek): asked to fix lines a newer statement
/// contradicts, the model DELETED two statements still approved (a backup
/// rule, a reporting plan) instead of saying they disagree — they were gone
/// from memory for good. An update may never drop a statement that is not
/// withdrawn: what it leaves out is put back where it was.
#[tokio::test]
async fn an_update_never_drops_a_statement_that_is_still_approved() {
    let w = World::new("memkeep").await;
    let mysql = w
        .approved("Orders", "store", "MySQL", "Orders are stored in MySQL.")
        .await;
    let reporting = w
        .approved(
            "Reporting",
            "reads",
            "MySQL replica",
            "Sales reporting will move to a MySQL read replica.",
        )
        .await;
    let rust = w
        .approved(
            "API",
            "language",
            "Rust",
            "The order API is written in Rust.",
        )
        .await;
    let (m, r, k) = (short(mysql), short(reporting), short(rust));
    let first = format!(
        "# Shop\n\n## Architecture and parts\n- Orders are stored in MySQL. [C:{m}]\n\
         - The order API is written in Rust. [C:{k}]\n\n\
         ## Plans and pending work\n- Sales reporting will move to a MySQL read replica. [C:{r}]\n"
    );
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let answers = Arc::new(Mutex::new(vec![first]));
    let model = ModelService::new(
        Box::new(Scripted {
            answers: answers.clone(),
            prompts: prompts.clone(),
        }),
        u64::MAX,
    );
    let update = || {
        korestra_api::memory::update_memory(
            &w.pg.pool,
            &model,
            "scripted",
            *w.tenant.as_uuid(),
            w.project,
            None,
            None,
        )
    };
    update().await.unwrap();
    let postgres = w
        .approved(
            "Orders",
            "store",
            "PostgreSQL",
            "Orders moved to PostgreSQL.",
        )
        .await;
    withdraw(&w, mysql).await;
    let p = short(postgres);
    // Rewrites the architecture section well, but deletes the plans section,
    // whose statement is still approved.
    *answers.lock().unwrap() = vec![format!(
        "@@ S2\n## Architecture and parts\n- Orders are stored in PostgreSQL. [C:{p}]\n\
         - The order API is written in Rust. [C:{k}]\n@@ S3 delete\n"
    )];
    let report = update().await.unwrap();
    let doc = korestra_api::memory::latest_content(&w.pg.pool, *w.tenant.as_uuid(), w.project)
        .await
        .unwrap()
        .unwrap();
    assert!(
        doc.contains(&format!(
            "## Plans and pending work\n- Sales reporting will move to a MySQL read replica. [C:{r}]"
        )),
        "a statement still approved is put back where it was: {doc}"
    );
    assert!(!doc.contains(&format!("C:{m}")), "{doc}");
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("1 statement(s) the update left out put back")),
        "{report:?}"
    );
    w.finish().await;
}
