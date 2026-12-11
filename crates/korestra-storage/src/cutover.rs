// SPDX-License-Identifier: Apache-2.0
//! Local-to-shared cutover.
//!
//! A local install is one person's memory, collected with one person's
//! credentials, under one implicit principal. Turning it into an
//! organization's memory is the single most dangerous operation this product
//! has: done carelessly it publishes a private Slack DM to a company, or it
//! loses the authorship of every decision ever reviewed.
//!
//! So the command is built around four refusals:
//!
//! * **It refuses to guess an audience.** Every source becomes `personal` at
//!   V12 and stays that way until someone names it for promotion. Direct
//!   messages cannot be promoted at all, by any flag.
//! * **It refuses to move a target.** The plan records a digest of the
//!   ledger. If anything writes between planning and the irreversible step,
//!   the run stops — a concurrent local write is a stop condition, not a
//!   race to win.
//! * **It refuses to lose provenance.** Principal ids are REUSED, not
//!   reissued: `review_decisions.actor_id` and `claim_history.recorded_by`
//!   must still name the same person afterwards. Evidence digests are
//!   compared before and after.
//! * **It refuses to start without a way back.** A verified snapshot is
//!   taken before anything changes, and its path is recorded on the run.
//!
//! Resumability: each completed step advances `cutover_runs.state`, and every
//! step is idempotent, so an interrupted run is re-entered rather than
//! restarted.

use korestra_domain::{PrincipalId, TenantId};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use std::path::{Path, PathBuf};
use uuid::Uuid;

use crate::backup::BackupService;

/// One more thing a rollback undoes of a run's `carried` record (table →
/// rows), after the rows this module carried are deleted: for a program
/// whose own carry wrote to tables of its own. Given the tenant.
pub type RollbackStep = for<'a> fn(
    &'a PgPool,
    Uuid,
    &'a serde_json::Value,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(), sqlx::Error>> + Send + 'a>,
>;

static ROLLBACK_STEPS: std::sync::RwLock<Vec<RollbackStep>> = std::sync::RwLock::new(Vec::new());

/// Add a step to rolling a run back, for this process.
pub fn add_rollback_step(step: RollbackStep) {
    if let Ok(mut s) = ROLLBACK_STEPS.write() {
        s.push(step);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CutoverError {
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
    #[error("backup: {0}")]
    Backup(String),
    #[error("io at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// Something the operator must fix before the cutover can proceed.
    #[error("{0}")]
    Blocked(String),
    #[error(
        "the ledger changed during the cutover (concurrent local write); nothing was migrated"
    )]
    ConcurrentWrite,
}

/// A source and what the cutover proposes to do with it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SourceAudience {
    pub source_id: Uuid,
    pub provider: String,
    pub name: String,
    pub current_visibility: String,
    /// Whether this source MAY be promoted to the organization at all.
    pub promotable: bool,
    /// Why not, when it is not.
    pub reason: Option<String>,
}

/// What a cutover would do, reported before anything is changed.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CutoverPlan {
    pub tenant_id: String,
    pub schema_version: u32,
    pub ledger_digest: String,
    pub table_counts: Vec<(String, i64)>,
    pub evidence_objects: usize,
    pub evidence_bytes: u64,
    pub principals: i64,
    pub sources: Vec<SourceAudience>,
    /// Conditions that make the run impossible right now.
    pub blockers: Vec<String>,
}

impl CutoverPlan {
    pub fn is_runnable(&self) -> bool {
        self.blockers.is_empty()
    }

    /// A human-readable dry-run report. Deliberately states what will NOT be
    /// shared as prominently as what will.
    pub fn report(&self) -> String {
        let mut out = String::new();
        out.push_str(concat!(
            korestra_domain::product!(),
            " cutover — DRY RUN (nothing has been changed)\n"
        ));
        out.push_str(&format!("tenant:          {}\n", self.tenant_id));
        out.push_str(&format!("schema version:  {}\n", self.schema_version));
        out.push_str(&format!("ledger digest:   {}\n", self.ledger_digest));
        out.push_str(&format!(
            "evidence:        {} objects, {} bytes\n",
            self.evidence_objects, self.evidence_bytes
        ));
        out.push_str(&format!("principals:      {}\n", self.principals));
        out.push_str("\nrows to migrate (unchanged in place; the ledger stays canonical):\n");
        for (t, n) in &self.table_counts {
            out.push_str(&format!("  {t:<28} {n}\n"));
        }
        let promotable: Vec<_> = self.sources.iter().filter(|s| s.promotable).collect();
        let held: Vec<_> = self.sources.iter().filter(|s| !s.promotable).collect();
        out.push_str(&format!(
            "\nsources that MAY be shared, if you name them ({}):\n",
            promotable.len()
        ));
        for s in &promotable {
            out.push_str(&format!("  {} {} ({})\n", s.source_id, s.name, s.provider));
        }
        out.push_str(&format!(
            "\nsources that stay PERSONAL and cannot be promoted ({}):\n",
            held.len()
        ));
        for s in &held {
            out.push_str(&format!(
                "  {} {} ({}) — {}\n",
                s.source_id,
                s.name,
                s.provider,
                s.reason.as_deref().unwrap_or("not promotable")
            ));
        }
        if self.blockers.is_empty() {
            out.push_str(
                "\nblockers: none. To perform it:\n  korestra cutover run --issuer <url> \\\n    \
                 --owner-subject <sub> --owner-email <you@example.com> \\\n    \
                 --share <source-id>   (repeat --share for each source the organization may see)\n",
            );
        } else {
            out.push_str("\nBLOCKERS (the cutover will refuse to run):\n");
            for b in &self.blockers {
                out.push_str(&format!("  - {b}\n"));
            }
        }
        out
    }
}

/// The outcome of a real run.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CutoverReport {
    pub run_id: String,
    pub state: String,
    pub snapshot_path: Option<String>,
    pub owner_principal: String,
    pub sources_shared: Vec<Uuid>,
    pub sources_kept_personal: Vec<Uuid>,
    pub verified_digest: String,
}

/// Tables whose row counts and digests are compared before and after. The
/// cutover itself never adds or removes a row in any of them (it updates
/// principals, projects, sources, tenants and schedules in place), so a
/// changed count means something ELSE wrote. Since the agent-driven harness
/// the content is also in chats, agent runs, kept items, memory documents and
/// the references.
const MIGRATED_TABLES: &[&str] = &[
    "tenants",
    "principals",
    "projects",
    "components",
    "sources",
    "source_revisions",
    "claims",
    "evidence_links",
    "claim_history",
    "proposals",
    "review_decisions",
    "collection_schedules",
    "collection_jobs",
    "source_checkpoints",
    "upload_receipts",
    "project_lifecycle",
    "claim_tombstones",
    "chat_sessions",
    "chat_messages",
    "chat_files",
    "chat_attachments",
    "agent_runs",
    "agent_steps",
    "agent_kept",
    "memory_documents",
    "reference_entries",
    "review_submissions",
    "custom_agents",
    "open_loops",
];

/// Who the owner signs in as once the installation is an organization.
#[derive(Debug, Clone)]
pub enum OwnerIdentity {
    /// A built-in account (email + password) — the deployable shared mode.
    /// The account already exists.
    BuiltIn { account: Uuid, email: String },
    /// A subject at an issuer: an identity another system issues.
    /// `reference` is how that system's sign-in finds the principal again
    /// (`principals.identity_ref`).
    Issued {
        issuer: String,
        subject: String,
        email: String,
        reference: String,
    },
}

impl OwnerIdentity {
    fn email(&self) -> &str {
        match self {
            OwnerIdentity::BuiltIn { email, .. } | OwnerIdentity::Issued { email, .. } => email,
        }
    }
}

/// A run that has quiesced, taken its snapshot and found the ledger still as
/// planned: nothing about the installation has changed yet.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub run_id: Uuid,
    pub plan: CutoverPlan,
    pub snapshot: String,
}

/// The name a local install's tenant is created with (`launch.rs`).
pub const LOCAL_TENANT_NAME: &str = "Default Tenant";

pub struct CutoverService {
    pool: PgPool,
    data_dir: PathBuf,
    database_url: String,
}

impl CutoverService {
    pub fn new(pool: PgPool, data_dir: PathBuf, database_url: String) -> Self {
        Self {
            pool,
            data_dir,
            database_url,
        }
    }

    /// A digest over the identity of every migrated row.
    ///
    /// Not a checksum of the bytes on disk — a digest of what the ledger
    /// CONTAINS, so it is stable across a dump/restore and changes the moment
    /// a row is added, removed or updated. That is exactly the signal the
    /// concurrent-write check needs.
    pub async fn ledger_digest(&self) -> Result<String, CutoverError> {
        let mut hasher = Sha256::new();
        for table in MIGRATED_TABLES {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM information_schema.tables
                                 WHERE table_schema='public' AND table_name=$1)",
            )
            .bind(table)
            .fetch_one(&self.pool)
            .await?;
            if !exists {
                continue;
            }
            // `table` comes from MIGRATED_TABLES, a compile-time constant —
            // never from a request — so the interpolation is safe and the
            // assertion says so explicitly rather than by omission.
            let count: i64 =
                sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                    .fetch_one(&self.pool)
                    .await?;
            hasher.update(table.as_bytes());
            hasher.update(count.to_be_bytes());
        }
        // Content hashes are the part that must not change silently.
        let hashes: Vec<String> =
            sqlx::query_scalar("SELECT content_hash FROM source_revisions ORDER BY content_hash")
                .fetch_all(&self.pool)
                .await
                .unwrap_or_default();
        for h in hashes {
            hasher.update(h.as_bytes());
        }
        Ok(hex::encode(hasher.finalize()))
    }

    /// Classify one source: may the organization see what it collected?
    ///
    /// The rule is conservative by construction. A Slack source that names
    /// any direct-message conversation is never promotable — a DM is a
    /// private conversation, and an operator clicking through a wizard is not
    /// consent from the other party. Anything the classifier does not
    /// understand is also held back, because "unknown" must stay unknown.
    fn classify(provider: &str, config: &serde_json::Value, visibility: &str) -> SourceAudience {
        let channels: Vec<String> = config
            .get("channels")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        // Slack conversation ids: D… is a DM, G… a private group.
        let has_dm = channels
            .iter()
            .any(|c| c.starts_with('D') || c.starts_with('G'));
        let explicitly_personal = config
            .get("personal")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        // Read with one person's user token: that person's conversations,
        // whatever the channel list says — as is a
        // source that includes the owner's DMs, which only that token reads.
        let own_token = config.get("auth").and_then(|v| v.as_str()) == Some("user")
            || config
                .get("include_dms")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

        let (promotable, reason) = match provider.to_ascii_lowercase().as_str() {
            _ if explicitly_personal => (
                false,
                Some("the source is marked personal in its configuration".to_string()),
            ),
            "slack" if own_token => (
                false,
                Some(
                    "reads with one person's user token — their private conversations, \
                     which are never promoted to an organization"
                        .to_string(),
                ),
            ),
            "slack" if has_dm => (
                false,
                Some(
                    "collects direct or private-group messages, which are never promoted to an \
                     organization"
                        .to_string(),
                ),
            ),
            "google_chat" => (
                false,
                Some(
                    "Google Chat spaces may be direct messages or group chats (known only when \
                     read), which are never promoted to an organization"
                        .to_string(),
                ),
            ),
            // Read through the project's links and logins like the others;
            // uploads, notes and web pages were put there by the owner for
            // the project.
            "github"
            | "jira"
            | "confluence"
            | "slack"
            | "google_drive"
            | "upload"
            | "web"
            | "mcp"
            | crate::NOTES_PROVIDER
            | "reference" => (true, None),
            other => (
                false,
                Some(format!(
                    "provider '{other}' has no audience rule; classify it before sharing"
                )),
            ),
        };
        SourceAudience {
            source_id: Uuid::nil(),
            provider: provider.to_string(),
            name: String::new(),
            current_visibility: visibility.to_string(),
            promotable,
            reason,
        }
    }

    /// Inspect everything and report. Changes nothing.
    pub async fn plan(&self, tenant: TenantId) -> Result<CutoverPlan, CutoverError> {
        let mut blockers = Vec::new();

        let versions = crate::ledger::schema_versions(&self.pool)
            .await
            .unwrap_or_default();
        let schema_version: i32 = versions
            .iter()
            .find(|(name, _, _)| name == crate::ledger::KORESTRA_SCHEMA.name)
            .and_then(|(_, applied, _)| *applied)
            .unwrap_or(0);
        if !versions
            .iter()
            .all(|(_, applied, supported)| *applied == Some(*supported as i32))
        {
            blockers.push(format!(
                "the schema is {}; apply migrations first",
                crate::ledger::describe_versions(&versions)
            ));
        }

        let mut table_counts = Vec::new();
        for table in MIGRATED_TABLES {
            let count: i64 =
                sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                    .fetch_one(&self.pool)
                    .await
                    .unwrap_or(0);
            table_counts.push((table.to_string(), count));
        }

        let principals: i64 = sqlx::query_scalar("SELECT count(*) FROM principals")
            .fetch_one(&self.pool)
            .await
            .unwrap_or(0);

        // Evidence must be present, not merely referenced. A revision whose
        // bytes are gone would migrate as a citation to nothing.
        let evidence_root = self.data_dir.join("evidence");
        let (evidence_objects, evidence_bytes) = count_evidence(&evidence_root);
        if evidence_objects == 0 {
            let referenced: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM source_revisions WHERE object_ref IS NOT NULL",
            )
            .fetch_one(&self.pool)
            .await
            .unwrap_or(0);
            if referenced > 0 {
                blockers.push(format!(
                    "{referenced} revisions reference evidence objects but {} holds none; \
                     restore the evidence directory before migrating",
                    evidence_root.display()
                ));
            }
        }

        let rows = sqlx::query(
            "SELECT id, provider, name, config, visibility FROM sources WHERE tenant_id = $1
              ORDER BY provider, name",
        )
        .bind(tenant.as_uuid())
        .fetch_all(&self.pool)
        .await?;
        let mut sources = Vec::new();
        for r in rows {
            let provider: String = r.get("provider");
            let config: serde_json::Value = r.get("config");
            let visibility: String = r.get("visibility");
            let mut classified = Self::classify(&provider, &config, &visibility);
            classified.source_id = r.get("id");
            classified.name = r.get("name");
            sources.push(classified);
        }

        // A running local service would keep writing under our feet: the
        // project agent, a chat reply, a Review submission and a memory
        // rebuild all write the ledger. A row left "running" by
        // a stopped process is closed by the next `korestra serve` start.
        for (sql, what) in [
            (
                "SELECT count(*) FROM collection_jobs WHERE state = 'running'",
                "collection job(s) are running",
            ),
            (
                "SELECT count(*) FROM agent_runs WHERE status = 'running'",
                "project agent run(s) are running",
            ),
            (
                "SELECT count(*) FROM chat_messages WHERE status = 'pending'",
                "chat repl(ies) are being written",
            ),
            (
                "SELECT count(*) FROM review_submissions WHERE status IN ('queued', 'applying')",
                "Review submission(s) are being applied",
            ),
            (
                "SELECT count(*) FROM memory_rebuilds WHERE status = 'reading'",
                "memory rebuild(s) are reading",
            ),
        ] {
            let n: i64 = sqlx::query_scalar(sql)
                .fetch_one(&self.pool)
                .await
                .unwrap_or(0);
            if n > 0 {
                blockers.push(format!(
                    "{n} {what}; wait for them and stop `korestra serve` before migrating (a row a \
                     stopped process left running is closed when `korestra serve` starts again)"
                ));
            }
        }

        Ok(CutoverPlan {
            tenant_id: tenant.to_string(),
            schema_version: schema_version as u32,
            ledger_digest: self.ledger_digest().await?,
            table_counts,
            evidence_objects,
            evidence_bytes,
            principals,
            sources,
            blockers,
        })
    }

    /// Perform the cutover, the owner signing in as `identity`.
    ///
    /// `share_sources` names the source ids the operator decided to promote.
    /// A source not named stays personal; a source named but not promotable
    /// is a hard error, never a warning.
    pub async fn execute(
        &self,
        tenant: TenantId,
        owner: PrincipalId,
        identity: OwnerIdentity,
        share_sources: &[Uuid],
    ) -> Result<CutoverReport, CutoverError> {
        let prepared = self.prepare(tenant, share_sources).await?;
        let (shared, kept) = self
            .adopt(tenant, &prepared, owner, &identity, share_sources, None)
            .await?;
        self.move_files(tenant, &prepared).await?;
        let verified = self.finish(tenant, &prepared).await?;
        Ok(CutoverReport {
            run_id: prepared.run_id.to_string(),
            state: "completed".into(),
            snapshot_path: Some(prepared.snapshot),
            owner_principal: owner.to_string(),
            sources_shared: shared,
            sources_kept_personal: kept,
            verified_digest: verified,
        })
    }

    /// Plan, check the sources named for sharing, quiesce, snapshot and
    /// re-check the ledger. Nothing about the installation changes here
    /// except that its schedules are paused (recorded, and restored by
    /// [`finish`](Self::finish) or [`rollback`](Self::rollback)).
    pub async fn prepare(
        &self,
        tenant: TenantId,
        share_sources: &[Uuid],
    ) -> Result<Prepared, CutoverError> {
        let plan = self.plan(tenant).await?;
        if !plan.is_runnable() {
            return Err(CutoverError::Blocked(plan.blockers.join("; ")));
        }
        for id in share_sources {
            let s = plan
                .sources
                .iter()
                .find(|s| &s.source_id == id)
                .ok_or_else(|| {
                    CutoverError::Blocked(format!("source {id} is not in this tenant"))
                })?;
            if !s.promotable {
                return Err(CutoverError::Blocked(format!(
                    "source {id} ({}) cannot be shared: {}",
                    s.name,
                    s.reason.as_deref().unwrap_or("not promotable")
                )));
            }
        }

        let run_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO cutover_runs
               (tenant_id, id, state, dry_run, ledger_digest, report, started_at, updated_at)
             VALUES ($1,$2,'planned',FALSE,$3,$4,NOW(),NOW())",
        )
        .bind(tenant.as_uuid())
        .bind(run_id)
        .bind(&plan.ledger_digest)
        .bind(serde_json::to_value(&plan).unwrap_or_default())
        .execute(&self.pool)
        .await?;

        // --- quiesce -------------------------------------------------------
        // Disabling schedules is what stops the collector's new writes; the
        // mode file stops a local `korestra serve` from being started again. The
        // schedules that were on are recorded so exactly those come back.
        let enabled: Vec<Uuid> = sqlx::query_scalar(
            "SELECT source_id FROM collection_schedules WHERE tenant_id = $1 AND enabled",
        )
        .bind(tenant.as_uuid())
        .fetch_all(&self.pool)
        .await?;
        self.record(
            tenant,
            run_id,
            "enabled_schedules",
            serde_json::json!(enabled),
        )
        .await?;
        sqlx::query("UPDATE collection_schedules SET enabled = FALSE WHERE tenant_id = $1")
            .bind(tenant.as_uuid())
            .execute(&self.pool)
            .await?;
        self.advance(tenant, run_id, "quiesced").await?;

        // --- snapshot ------------------------------------------------------
        let backups = self.data_dir.join("backups");
        std::fs::create_dir_all(&backups).map_err(|source| CutoverError::Io {
            path: backups.clone(),
            source,
        })?;
        let manifest =
            match BackupService::new(self.database_url.clone(), self.data_dir.join("evidence"))
                .backup(&backups)
                .await
            {
                Ok(m) => m,
                Err(e) => {
                    self.restore_schedules(tenant, run_id).await?;
                    self.fail(tenant, run_id, "snapshot failed").await?;
                    return Err(CutoverError::Backup(e.to_string()));
                }
            };
        let snapshot = manifest.archive_path.display().to_string();
        sqlx::query(
            "UPDATE cutover_runs SET snapshot_path = $3, state = 'snapshotted', updated_at = NOW()
              WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant.as_uuid())
        .bind(run_id)
        .bind(&snapshot)
        .execute(&self.pool)
        .await?;

        // --- concurrent-write check ----------------------------------------
        // Everything after this point changes the installation. If the ledger
        // moved since planning, stop: the snapshot and the plan no longer
        // describe the same thing.
        if self.ledger_digest().await? != plan.ledger_digest {
            self.restore_schedules(tenant, run_id).await?;
            self.fail(tenant, run_id, "ledger changed after planning")
                .await?;
            return Err(CutoverError::ConcurrentWrite);
        }
        Ok(Prepared {
            run_id,
            plan,
            snapshot,
        })
    }

    /// Give the owner their identity in the organization, name the
    /// organization and set the sources' audiences. Returns the sources
    /// shared and kept personal.
    ///
    /// `org_name`: the organization's name; `None` keeps the tenant's name,
    /// except the local install's "Default Tenant", which becomes
    /// "My organization".
    pub async fn adopt(
        &self,
        tenant: TenantId,
        prepared: &Prepared,
        owner: PrincipalId,
        identity: &OwnerIdentity,
        share_sources: &[Uuid],
        org_name: Option<&str>,
    ) -> Result<(Vec<Uuid>, Vec<Uuid>), CutoverError> {
        let run_id = prepared.run_id;
        // --- remap the implicit owner --------------------------------------
        // The SAME principal id gains a verified identity. Minting a new one
        // would orphan every decision this person already made.
        let mut tx = self.pool.begin().await?;
        let (issuer, subject, identity_ref, account) = match identity {
            OwnerIdentity::BuiltIn { account, .. } => (
                crate::accounts::BUILT_IN_ISSUER.to_string(),
                account.to_string(),
                format!("account:{account}"),
                Some(*account),
            ),
            OwnerIdentity::Issued {
                issuer,
                subject,
                reference,
                ..
            } => (issuer.clone(), subject.clone(), reference.clone(), None),
        };
        let email = identity.email();
        sqlx::query(
            "UPDATE principals
                SET subject = $3, email = $4, email_verified = TRUE, role = 'owner',
                    status = 'active', identity_ref = $5,
                    account_id = COALESCE($6, account_id), updated_at = NOW()
              WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant.as_uuid())
        .bind(owner.as_uuid())
        .bind(&subject)
        .bind(email)
        .bind(&identity_ref)
        .bind(account)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO memberships
               (tenant_id, principal_id, issuer, subject, role, status, invited_email,
                accepted_at, created_at, updated_at)
             VALUES ($1,$2,$3,$4,'owner','active',$5,NOW(),NOW(),NOW())
             ON CONFLICT (tenant_id, principal_id) DO UPDATE SET
               issuer = EXCLUDED.issuer, subject = EXCLUDED.subject,
               role = 'owner', status = 'active', updated_at = NOW()",
        )
        .bind(tenant.as_uuid())
        .bind(owner.as_uuid())
        .bind(&issuer)
        .bind(&subject)
        .bind(email)
        .execute(&mut *tx)
        .await?;
        // The owner gets a project role on every existing project: they
        // already had this content locally, so this preserves access rather
        // than granting new.
        sqlx::query(
            "INSERT INTO project_memberships
               (tenant_id, project_id, principal_id, role, status, created_at, updated_at)
             SELECT tenant_id, id, $2, 'project_admin', 'active', NOW(), NOW()
               FROM projects WHERE tenant_id = $1
             ON CONFLICT (tenant_id, project_id, principal_id) DO NOTHING",
        )
        .bind(tenant.as_uuid())
        .bind(owner.as_uuid())
        .execute(&mut *tx)
        .await?;
        // Every source this install collected was the owner's: one left
        // personal stays theirs to read.
        sqlx::query(
            "UPDATE sources SET owner_principal_id = $2
              WHERE tenant_id = $1 AND owner_principal_id IS NULL",
        )
        .bind(tenant.as_uuid())
        .bind(owner.as_uuid())
        .execute(&mut *tx)
        .await?;
        // --- the organization ------------------------------------------------
        let current: String = sqlx::query_scalar("SELECT name FROM tenants WHERE id = $1")
            .bind(tenant.as_uuid())
            .fetch_one(&mut *tx)
            .await?;
        let name = match org_name.map(str::trim).filter(|n| !n.is_empty()) {
            Some(n) => Some(n.to_string()),
            None if current == LOCAL_TENANT_NAME => Some("My organization".to_string()),
            None => None,
        };
        if let Some(name) = name {
            if name.chars().count() > 120 {
                return Err(CutoverError::Blocked(
                    "an organization's name is up to 120 characters".into(),
                ));
            }
            let base = crate::accounts::slug_from_name(&name);
            let mut slug = base.clone();
            for n in 2.. {
                let taken: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM tenants WHERE slug = $1 AND id <> $2)",
                )
                .bind(&slug)
                .bind(tenant.as_uuid())
                .fetch_one(&mut *tx)
                .await?;
                if !taken {
                    break;
                }
                slug = format!("{base}-{n}");
            }
            sqlx::query(
                "UPDATE tenants SET name = $2, slug = $3, updated_at = NOW() WHERE id = $1",
            )
            .bind(tenant.as_uuid())
            .bind(&name)
            .bind(&slug)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        self.advance(tenant, run_id, "remapped").await?;

        // --- re-approve source audiences -----------------------------------
        let mut shared = Vec::new();
        for id in share_sources {
            sqlx::query(
                "UPDATE sources SET visibility = 'shared', audience_approved_at = NOW(),
                        audience_approved_by = $3, updated_at = NOW()
                  WHERE tenant_id = $1 AND id = $2",
            )
            .bind(tenant.as_uuid())
            .bind(id)
            .bind(owner.as_uuid())
            .execute(&self.pool)
            .await?;
            shared.push(*id);
        }
        let kept: Vec<Uuid> = prepared
            .plan
            .sources
            .iter()
            .filter(|s| !shared.contains(&s.source_id))
            .map(|s| s.source_id)
            .collect();
        self.advance(tenant, run_id, "audiences_set").await?;
        Ok((shared, kept))
    }

    /// Move the install's files into the organization's folder
    /// (`<data>/orgs/<tenant>/`), where shared mode reads them: the evidence
    /// and each project's `MEMORY.md` folder, whose recorded path follows.
    pub async fn move_files(
        &self,
        tenant: TenantId,
        prepared: &Prepared,
    ) -> Result<(), CutoverError> {
        let org = self.org_dir(tenant);
        for dir in ["evidence", "projects"] {
            move_tree(&self.data_dir.join(dir), &org.join(dir))?;
        }
        self.repoint_projects(tenant, &self.data_dir, &org).await?;
        self.advance(tenant, prepared.run_id, "files_moved").await?;
        Ok(())
    }

    /// Keep something on the run's report (what the run changed, for its
    /// rollback). Never a secret value.
    pub async fn record(
        &self,
        tenant: TenantId,
        run_id: Uuid,
        key: &str,
        value: serde_json::Value,
    ) -> Result<(), CutoverError> {
        sqlx::query(
            "UPDATE cutover_runs SET report = report || jsonb_build_object($3::text, $4::jsonb),
                    updated_at = NOW()
              WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant.as_uuid())
        .bind(run_id)
        .bind(key)
        .bind(value)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Verify, then switch the installation to shared mode: the tenant is an
    /// organization the platform serves, the paused schedules run again and
    /// the data directory says `shared`. Returns the verified digest.
    pub async fn finish(
        &self,
        tenant: TenantId,
        prepared: &Prepared,
    ) -> Result<String, CutoverError> {
        let run_id = prepared.run_id;
        // --- verify --------------------------------------------------------
        // Counts and content hashes must still match the plan. The cutover
        // updates rows in place (audiences, the owner, local paths) and
        // writes settings and memberships, none of which the digest covers.
        // A mismatch here means something ELSE wrote.
        let after = self.ledger_digest().await?;
        if after != prepared.plan.ledger_digest {
            self.fail(tenant, run_id, "verification digest mismatch")
                .await?;
            return Err(CutoverError::ConcurrentWrite);
        }
        self.advance(tenant, run_id, "verified").await?;

        // --- flip the installation -----------------------------------------
        sqlx::query(
            "UPDATE tenants SET shared_enabled = TRUE, mode = 'shared', platform_org = TRUE
              WHERE id = $1",
        )
        .bind(tenant.as_uuid())
        .execute(&self.pool)
        .await?;
        self.restore_schedules(tenant, run_id).await?;
        write_mode(&self.data_dir, "shared")?;
        sqlx::query(
            "UPDATE cutover_runs SET state = 'completed', finished_at = NOW(), updated_at = NOW()
              WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant.as_uuid())
        .bind(run_id)
        .execute(&self.pool)
        .await?;
        Ok(after)
    }

    /// Undo a cutover: the installation returns to local mode, the paused
    /// schedules run again, every source goes back to `personal`, the files
    /// return to the data directory and what the run copied into settings is
    /// removed.
    ///
    /// What this does NOT do is restore data, and it says so: the ledger is
    /// unchanged by a cutover (rows are migrated in place, not copied), so
    /// there is nothing to roll back except the flags. If the ledger itself
    /// needs recovering, the snapshot path recorded on the run is the input
    /// to `korestra restore`.
    pub async fn rollback(&self, tenant: TenantId, run_id: Uuid) -> Result<String, CutoverError> {
        let row = sqlx::query(
            "SELECT state, snapshot_path, report FROM cutover_runs
              WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant.as_uuid())
        .bind(run_id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| CutoverError::Blocked("no such cutover run".into()))?;
        let snapshot: Option<String> = row.get("snapshot_path");
        let report: serde_json::Value = row.get("report");

        sqlx::query(
            "UPDATE tenants SET shared_enabled = FALSE, mode = 'local', platform_org = FALSE
              WHERE id = $1",
        )
        .bind(tenant.as_uuid())
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "UPDATE sources SET visibility = 'personal', audience_approved_at = NULL,
                    audience_approved_by = NULL, updated_at = NOW()
              WHERE tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .execute(&self.pool)
        .await?;
        if report.get("enabled_schedules").is_some() {
            self.restore_schedules(tenant, run_id).await?;
        } else {
            // A run from before schedules were recorded: as it always did.
            sqlx::query("UPDATE collection_schedules SET enabled = TRUE WHERE tenant_id = $1")
                .bind(tenant.as_uuid())
                .execute(&self.pool)
                .await?;
        }
        // Sessions minted under shared mode must not survive the return to a
        // no-login install.
        sqlx::query(
            "UPDATE shared_sessions SET revoked_at = NOW()
              WHERE tenant_id = $1 AND revoked_at IS NULL",
        )
        .bind(tenant.as_uuid())
        .execute(&self.pool)
        .await?;
        if let Some(carried) = report.get("carried") {
            self.remove_carried(tenant, carried).await?;
        }
        let org = self.org_dir(tenant);
        for dir in ["evidence", "projects"] {
            move_tree(&org.join(dir), &self.data_dir.join(dir))?;
        }
        self.repoint_projects(tenant, &org, &self.data_dir).await?;
        write_mode(&self.data_dir, "local")?;
        sqlx::query(
            "UPDATE cutover_runs SET state = 'rolled_back', finished_at = NOW(), updated_at = NOW()
              WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant.as_uuid())
        .bind(run_id)
        .execute(&self.pool)
        .await?;

        Ok(match snapshot {
            Some(path) => format!(
                "rolled back to local mode. The pre-cutover snapshot is at {path}; \
                 restore it with `korestra restore --archive {path} --overwrite` only if the ledger \
                 itself was damaged."
            ),
            None => "rolled back to local mode (no snapshot was recorded for this run)".into(),
        })
    }

    /// The organization's own folder in the data directory, as the platform
    /// opens it (`platform.rs`, `Platform::runtime`).
    pub fn org_dir(&self, tenant: TenantId) -> PathBuf {
        self.data_dir.join("orgs").join(tenant.to_string())
    }

    /// Point each project's recorded folder that was `<from>/projects/<id>`
    /// at `<to>/projects/<id>`.
    async fn repoint_projects(
        &self,
        tenant: TenantId,
        from: &Path,
        to: &Path,
    ) -> Result<(), CutoverError> {
        let ids: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM projects WHERE tenant_id = $1")
            .bind(tenant.as_uuid())
            .fetch_all(&self.pool)
            .await?;
        for id in ids {
            let old = from.join("projects").join(id.to_string());
            let new = to.join("projects").join(id.to_string());
            sqlx::query(
                "UPDATE projects SET local_path = $4
                  WHERE tenant_id = $1 AND id = $2 AND local_path = $3",
            )
            .bind(tenant.as_uuid())
            .bind(id)
            .bind(old.display().to_string())
            .bind(new.display().to_string())
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    /// Switch back on the schedules this run paused.
    async fn restore_schedules(&self, tenant: TenantId, run_id: Uuid) -> Result<(), CutoverError> {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT jsonb_array_elements_text(COALESCE(report->'enabled_schedules', '[]'))::uuid
               FROM cutover_runs WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant.as_uuid())
        .bind(run_id)
        .fetch_all(&self.pool)
        .await?;
        sqlx::query(
            "UPDATE collection_schedules SET enabled = TRUE, updated_at = NOW()
              WHERE tenant_id = $1 AND source_id = ANY($2)",
        )
        .bind(tenant.as_uuid())
        .bind(&ids)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Delete the rows a run copied into settings (the `carried` record:
    /// table → `[{"project"?, "principal"?, "name"}]`).
    async fn remove_carried(
        &self,
        tenant: TenantId,
        carried: &serde_json::Value,
    ) -> Result<(), CutoverError> {
        let rows = |table: &str| -> Vec<serde_json::Value> {
            carried
                .get(table)
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
        };
        let uuid = |v: &serde_json::Value, k: &str| -> Option<Uuid> {
            v.get(k)
                .and_then(|x| x.as_str())
                .and_then(|s| s.parse().ok())
        };
        let text = |v: &serde_json::Value| -> String {
            v.get("name")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string()
        };
        let t = tenant.as_uuid();
        for r in rows("organization_settings") {
            sqlx::query("DELETE FROM organization_settings WHERE tenant_id = $1 AND name = $2")
                .bind(t)
                .bind(text(&r))
                .execute(&self.pool)
                .await?;
        }
        for r in rows("platform_settings") {
            sqlx::query("DELETE FROM platform_settings WHERE name = $1")
                .bind(text(&r))
                .execute(&self.pool)
                .await?;
        }
        for (table, column) in [
            ("project_settings", "name"),
            ("project_secrets", "name"),
            ("project_variables", "name"),
            ("mcp_servers", "name"),
            ("tool_switches", "tool"),
        ] {
            for r in rows(table) {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "DELETE FROM {table} WHERE tenant_id = $1 AND project_id = $2 AND {column} = $3"
                )))
                .bind(t)
                .bind(uuid(&r, "project"))
                .bind(text(&r))
                .execute(&self.pool)
                .await?;
            }
        }
        let steps: Vec<RollbackStep> = ROLLBACK_STEPS.read().map(|s| s.clone()).unwrap_or_default();
        for step in steps {
            step(&self.pool, *t, carried).await?;
        }
        Ok(())
    }

    /// Resume an interrupted run, or report that there is nothing to resume.
    pub async fn resume_state(&self, tenant: TenantId) -> Result<Option<String>, CutoverError> {
        let row = sqlx::query(
            "SELECT state FROM cutover_runs
              WHERE tenant_id = $1 AND state NOT IN ('completed','rolled_back','failed')
              ORDER BY started_at DESC LIMIT 1",
        )
        .bind(tenant.as_uuid())
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| r.get::<String, _>("state")))
    }

    async fn advance(
        &self,
        tenant: TenantId,
        run_id: Uuid,
        state: &str,
    ) -> Result<(), CutoverError> {
        sqlx::query(
            "UPDATE cutover_runs SET state = $3, updated_at = NOW()
              WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant.as_uuid())
        .bind(run_id)
        .bind(state)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn fail(&self, tenant: TenantId, run_id: Uuid, why: &str) -> Result<(), CutoverError> {
        sqlx::query(
            "UPDATE cutover_runs SET state = 'failed', last_error = $3, finished_at = NOW(),
                    updated_at = NOW()
              WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant.as_uuid())
        .bind(run_id)
        .bind(why)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

/// The persisted mode flag the launcher reads. Writing it is what makes a
/// local `korestra serve` refuse to start on a cut-over installation.
fn write_mode(data_dir: &Path, mode: &str) -> Result<(), CutoverError> {
    let path = data_dir.join("mode");
    std::fs::create_dir_all(data_dir).map_err(|source| CutoverError::Io {
        path: data_dir.to_path_buf(),
        source,
    })?;
    std::fs::write(&path, mode.as_bytes()).map_err(|source| CutoverError::Io { path, source })
}

/// Move a folder to `to`: a rename when `to` does not exist, else every file
/// `to` does not already hold (evidence is content-addressed, so a file of
/// the same name there is the same bytes); then `from` is removed.
fn move_tree(from: &Path, to: &Path) -> Result<(), CutoverError> {
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| CutoverError::Io { path, source }
    };
    if !from.exists() {
        return Ok(());
    }
    if !to.exists() {
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).map_err(io(parent))?;
        }
        return std::fs::rename(from, to).map_err(io(from));
    }
    for entry in std::fs::read_dir(from).map_err(io(from))? {
        let entry = entry.map_err(io(from))?;
        let src = entry.path();
        let dst = to.join(entry.file_name());
        if src.is_dir() {
            move_tree(&src, &dst)?;
        } else if !dst.exists() {
            std::fs::rename(&src, &dst).map_err(io(&src))?;
        }
    }
    std::fs::remove_dir_all(from).map_err(io(from))
}

fn count_evidence(root: &Path) -> (usize, u64) {
    fn walk(dir: &Path, n: &mut usize, bytes: &mut u64) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, n, bytes);
            } else if let Ok(m) = e.metadata() {
                *n += 1;
                *bytes += m.len();
            }
        }
    }
    let mut n = 0;
    let mut bytes = 0;
    walk(root, &mut n, &mut bytes);
    (n, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slack_source_touching_dms_is_never_promotable() {
        let dm = serde_json::json!({"channels": ["C0123", "D9999"]});
        let c = CutoverService::classify("slack", &dm, "personal");
        assert!(!c.promotable);
        assert!(c.reason.unwrap().contains("direct"));

        // A private group is treated the same way.
        let group = serde_json::json!({"channels": ["G777"]});
        assert!(!CutoverService::classify("slack", &group, "personal").promotable);

        // Public channels only: promotable, if the operator names it.
        let public = serde_json::json!({"channels": ["C1", "C2"]});
        assert!(CutoverService::classify("slack", &public, "personal").promotable);
    }

    /// A source read with one person's user token holds that person's
    /// conversations — never an organization's.
    #[test]
    fn a_slack_source_read_with_a_persons_own_token_is_never_promotable() {
        for config in [
            serde_json::json!({"auth": "user", "include_dms": true}),
            serde_json::json!({"auth": "user", "channels": ["C1"]}),
            serde_json::json!({"channels": ["C1"], "include_dms": true}),
        ] {
            let c = CutoverService::classify("slack", &config, "personal");
            assert!(!c.promotable, "{config}");
            assert!(c.reason.unwrap().contains("user token"));
        }
    }

    #[test]
    fn an_unknown_provider_is_held_back_rather_than_assumed_safe() {
        let c = CutoverService::classify("myspace", &serde_json::json!({}), "personal");
        assert!(!c.promotable);
        assert!(c.reason.unwrap().contains("no audience rule"));
    }

    #[test]
    fn an_explicit_personal_flag_beats_a_permissive_provider() {
        let c = CutoverService::classify(
            "github",
            &serde_json::json!({"repos": ["me/diary"], "personal": true}),
            "personal",
        );
        assert!(!c.promotable);
    }

    #[test]
    fn the_dry_run_report_names_what_will_not_be_shared() {
        let plan = CutoverPlan {
            tenant_id: "t".into(),
            schema_version: crate::backup::SUPPORTED_SCHEMA_VERSION,
            ledger_digest: "abc".into(),
            table_counts: vec![("claims".into(), 3)],
            evidence_objects: 2,
            evidence_bytes: 100,
            principals: 1,
            sources: vec![
                SourceAudience {
                    source_id: Uuid::nil(),
                    provider: "slack".into(),
                    name: "dms".into(),
                    current_visibility: "personal".into(),
                    promotable: false,
                    reason: Some("collects direct messages".into()),
                },
                SourceAudience {
                    source_id: Uuid::new_v4(),
                    provider: "github".into(),
                    name: "repo".into(),
                    current_visibility: "personal".into(),
                    promotable: true,
                    reason: None,
                },
            ],
            blockers: vec![],
        };
        let r = plan.report();
        assert!(r.contains("DRY RUN"));
        assert!(r.contains("stay PERSONAL"));
        assert!(r.contains("collects direct messages"));
        assert!(r.contains("blockers: none"));
        assert!(plan.is_runnable());
    }
}
