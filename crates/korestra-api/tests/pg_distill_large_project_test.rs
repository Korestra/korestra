// SPDX-License-Identifier: Apache-2.0
//! Extraction on a LARGE project.
//!
//! A large repository adds thousands of items that carry no prose (file
//! paths). A pass used to examine 60 revisions newest first, so it spent its
//! whole budget marking paths "no text" — the owner saw an agent that could
//! not say what the project was. Prose is now what a pass counts.
//!
//! A project is not a software project by default: what it is comes from
//! every source — Confluence, Jira, Slack, uploads and repositories alike. No
//! source and no kind of document is read first; each source gets its share
//! of every pass.

use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use uuid::Uuid;

use korestra_api::distill::{distill_project, DistillLimits};
use korestra_domain::{PrincipalId, Project, RequestContext, Slug, TenantId};
use korestra_model::ModelService;
use korestra_storage::ledger::apply_migrations;
use korestra_storage::projects::PgProjectStore;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

fn migrations_path() -> PathBuf {
    korestra_storage::ledger::migrations_dir()
}

struct World {
    pg: TempPostgres,
    tenant: TenantId,
    principal: PrincipalId,
    project_id: Uuid,
    evidence: Arc<korestra_storage::EvidenceStore>,
}

impl World {
    async fn start() -> Self {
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
            "Big".into(),
            Slug::parse("big").unwrap(),
            "/tmp/big",
            vec![],
            vec![],
        )
        .unwrap();
        let project_id = *project.id.as_uuid();
        PgProjectStore::new(pg.pool.clone())
            .create_project(&project)
            .await
            .unwrap();
        let evidence_dir =
            std::env::temp_dir().join(format!("korestra-distill-big-{}", Uuid::new_v4()));
        let evidence = Arc::new(korestra_storage::EvidenceStore::open(&evidence_dir).unwrap());
        Self {
            pg,
            tenant,
            principal,
            project_id,
            evidence,
        }
    }

    async fn source(&self, provider: &str, account: &str) -> Uuid {
        let source = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO sources (tenant_id,project_id,id,provider,name,account,config,created_at,updated_at)
             VALUES ($1,$2,$3,$4,$4,$5,'{}'::jsonb,NOW(),NOW())",
        )
        .bind(self.tenant.as_uuid())
        .bind(self.project_id)
        .bind(source)
        .bind(provider)
        .bind(account)
        .execute(&self.pg.pool)
        .await
        .unwrap();
        source
    }

    async fn revision(
        &self,
        source: Uuid,
        provider: &str,
        record: serde_json::Value,
        native: String,
        age_secs: i64,
    ) {
        let obj = self
            .evidence
            .put(serde_json::to_vec(&record).unwrap().as_slice())
            .unwrap();
        let item_ref = format!("{provider}\u{1f}acct\u{1f}{native}");
        sqlx::query(
            "INSERT INTO source_revisions
               (tenant_id,project_id,source_id,id,native_version,item_ref,content_hash,
                observed_timestamp,object_ref,created_at)
             VALUES ($1,$2,$3,$4,'v1',$5,$6,NOW() - make_interval(secs => $7::double precision),$8,NOW())",
        )
        .bind(self.tenant.as_uuid())
        .bind(self.project_id)
        .bind(source)
        .bind(Uuid::new_v4())
        .bind(&item_ref)
        .bind(format!("hash-{item_ref}"))
        .bind(age_secs as f64)
        .bind(obj.as_str())
        .execute(&self.pg.pool)
        .await
        .unwrap();
    }

    async fn distill(&self, max_revisions: usize) -> korestra_api::distill::DistillReport {
        let model = ModelService::with_fixture_output(
            json!({"schema_version": "claim-extraction-v1", "claims": [], "relationships": [], "needs_context": []})
                .to_string(),
        );
        distill_project(
            &self.pg.pool,
            &self.evidence,
            &model,
            "fixture",
            RequestContext::new(self.tenant, self.principal),
            self.project_id,
            DistillLimits {
                max_revisions,
                ..DistillLimits::default()
            },
        )
        .await
        .expect("distill")
    }

    /// Providers whose revisions reached the model.
    async fn providers_read(&self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT DISTINCT s.provider FROM revision_distillations d
               JOIN source_revisions r ON r.tenant_id = d.tenant_id AND r.id = d.revision_id
               JOIN sources s ON s.tenant_id = r.tenant_id AND s.id = r.source_id
              WHERE d.tenant_id = $1 AND d.status = 'done'
              ORDER BY 1",
        )
        .bind(self.tenant.as_uuid())
        .fetch_all(&self.pg.pool)
        .await
        .unwrap()
    }
}

/// A source whose newest items are all paths still contributes its prose.
#[tokio::test]
async fn a_sources_prose_is_read_in_the_first_pass_however_many_paths_came_with_it() {
    let w = World::start().await;
    let repo = w.source("github", "acme/api").await;
    // The document was collected first (oldest); 300 paths after it.
    w.revision(
        repo,
        "github",
        json!({"kind": "repo_document", "repo": "acme/api", "path": "README.md",
               "text": "# Acme API\n\nThe order and payment service for Acme's chemical distribution business."}),
        "doc:README.md".into(),
        600,
    )
    .await;
    for i in 0..300 {
        w.revision(
            repo,
            "github",
            json!({"kind": "repo_map_entry", "repo": "acme/api", "path": format!("src/f{i}.js")}),
            format!("src/f{i}.js"),
            i,
        )
        .await;
    }
    let report = w.distill(10).await;
    assert_eq!(
        report.revisions_sent, 1,
        "the only prose reaches the model in the first pass: {report:?}"
    );
}

/// What a project is comes from all of its sources. One busy source (here
/// Slack, and a repository full of paths) must not crowd the others out of
/// a pass, and no provider is read first.
#[tokio::test]
async fn every_source_gets_its_share_of_the_first_pass() {
    let w = World::start().await;
    let repo = w.source("github", "acme/api").await;
    let slack = w.source("slack", "T1").await;
    let wiki = w.source("confluence", "ACME").await;
    let jira = w.source("jira", "ACME").await;
    let upload = w.source("upload", "local").await;
    w.revision(
        repo,
        "github",
        json!({"kind": "repo_document", "repo": "acme/api", "path": "README.md",
               "text": "# Acme API\n\nThe order service behind the plant's dispatch desk."}),
        "doc:README.md".into(),
        5_000,
    )
    .await;
    for i in 0..300 {
        w.revision(
            repo,
            "github",
            json!({"kind": "repo_map_entry", "repo": "acme/api", "path": format!("src/f{i}.js")}),
            format!("src/f{i}.js"),
            i,
        )
        .await;
    }
    for i in 0..30 {
        w.revision(
            slack,
            "slack",
            json!({"kind": "slack_message", "channel_name": "plant-ops",
                   "text": format!("Dispatch update {i}: tanker bay two is closed for cleaning today.")}),
            format!("C1/{i}"),
            400 + i,
        )
        .await;
    }
    w.revision(
        wiki,
        "confluence",
        json!({"kind": "confluence_page", "title": "Project overview",
               "body_text": "Shreenathji Chemicals moves bulk solvent orders from phone calls to a tracked order desk."}),
        "page:1".into(),
        4_000,
    )
    .await;
    for i in 0..2 {
        w.revision(
            jira,
            "jira",
            json!({"kind": "jira_issue", "key": format!("ACME-{i}"), "summary": "Quote approval for bulk orders",
                   "description_text": "Sales needs a manager's approval above 20 tonnes."}),
            format!("ACME-{i}"),
            3_000 + i,
        )
        .await;
    }
    w.revision(
        upload,
        "upload",
        json!({"kind": "upload", "source_label": "kickoff-notes.txt",
               "text": "Kickoff: the goal is one order desk for every plant by March."}),
        "kickoff".into(),
        4_500,
    )
    .await;

    let report = w.distill(5).await;
    assert_eq!(report.revisions_sent, 5, "{report:?}");
    assert_eq!(
        w.providers_read().await,
        vec!["confluence", "github", "jira", "slack", "upload"],
        "one pass reads from every source, none first: {report:?}"
    );
}
