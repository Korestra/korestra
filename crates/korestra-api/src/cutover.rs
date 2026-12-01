// SPDX-License-Identifier: Apache-2.0
//! A local install moves into a shared single organization and keeps working.
//!
//! `korestra_storage::cutover` does the ledger's part — quiesce, snapshot, the
//! owner's identity, audiences, the files, the switch. This module adds what
//! only the application knows: the owner's built-in account, and carrying
//! what the install kept for itself (connector logins, OAuth apps,
//! variables, MCP servers, tool switches) to where shared mode reads it —
//! the organization and each project. A project's own settings are its
//! rows and stay with it. Only names reach a plan or a report, never values. A program
//! built around this one carries more through [`CarryMore`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde_json::{json, Map, Value};
use sqlx::PgPool;
use uuid::Uuid;

use korestra_domain::{PrincipalId, TenantId};
use korestra_storage::accounts::{NewAccount, PlatformStore};
use korestra_storage::cutover::{CutoverPlan, CutoverService, OwnerIdentity, SourceAudience};

use crate::settings::{self, Scope};

/// Who the owner signs in as.
#[derive(Debug, Clone)]
pub struct Owner {
    pub email: String,
    /// For a new built-in account. Not needed when an account with the
    /// address exists.
    pub password: Option<String>,
    /// Another way the owner signs in, decided by the caller; else a
    /// built-in account.
    pub signs_in: Option<SignsIn>,
}

/// The owner's identity when they sign in another way than with a password
/// here, and the place the report says they sign in through.
#[derive(Debug, Clone)]
pub struct SignsIn {
    pub identity: OwnerIdentity,
    pub through: String,
}

/// What `korestra cutover run` asks for.
#[derive(Debug, Clone)]
pub struct RunRequest {
    pub owner: Owner,
    /// The organization's name.
    pub org_name: Option<String>,
    /// Sources to share with the organization.
    pub share: Vec<Uuid>,
    /// Share every source that may be shared.
    pub share_all: bool,
    /// Carry the install's settings and logins.
    pub carry: bool,
    /// The machine's variables the command was started with (never a
    /// project's or a person's setting: those are stored and move with the
    /// install).
    pub env: BTreeMap<String, String>,
}

/// The environment the local install read.
pub type Env = BTreeMap<String, String>;

/// A login of the install that passed its check: `(connector, canonical
/// name, value)`.
pub type Login<'a> = (&'static str, &'static str, &'a str);

/// Rows a run wrote, by table, so a rollback can remove them.
pub type Record = BTreeMap<&'static str, Vec<Value>>;

/// What stays different in an organization, as this module says it.
#[derive(Debug, Clone, Default)]
pub struct Notes {
    /// Reading web pages and the models' web search are off by default.
    pub web: Option<String>,
    /// MCP servers that run a command, when the install has any.
    pub command_servers: Option<String>,
    /// How people join.
    pub invite: String,
}

impl Notes {
    fn into_lines(self) -> Vec<String> {
        self.web
            .into_iter()
            .chain(self.command_servers)
            .chain(std::iter::once(self.invite))
            .collect()
    }
}

/// What a program built around this one carries into team use beside what
/// this module carries, and what it says about it. Every method has a
/// default that adds nothing.
pub trait CarryMore: Send + Sync {
    /// Whether the project setting `name`, set in the environment, is
    /// carried to each project.
    fn knob(&self, _name: &str) -> bool {
        true
    }
    /// Change the organization's model computed from `env` before it is
    /// shown or written.
    fn org_model(&self, _env: &Env, _org: &mut Map<String, Value>) {}
    /// More project settings to carry, from `env`.
    fn knobs(&self, _env: &Env) -> Map<String, Value> {
        Map::new()
    }
    /// Lines of the plan after the organization's model.
    fn plan(&self, _env: &Env, _org: &Map<String, Value>) -> Vec<String> {
        Vec::new()
    }
    /// Where else a login goes, said after "each project that uses it".
    fn logins_also(&self) -> Option<&'static str> {
        None
    }
    /// Write what this program carries of the model, after the
    /// organization's: `(carried, refused)`.
    fn carry_model<'a>(
        &'a self,
        _pool: &'a PgPool,
        _tenant: Uuid,
        _owner: Uuid,
        _env: &'a Env,
        _record: &'a mut Record,
    ) -> BoxFuture<'a, (Vec<String>, Vec<String>)> {
        Box::pin(async { (Vec::new(), Vec::new()) })
    }
    /// Write what this program carries of the checked logins, before the
    /// projects get theirs; the lines come after the projects' in the report.
    fn carry_logins<'a>(
        &'a self,
        _pool: &'a PgPool,
        _tenant: Uuid,
        _owner: Uuid,
        _logins: &'a [Login<'a>],
        _record: &'a mut Record,
    ) -> BoxFuture<'a, Result<Vec<String>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// What stays different in an organization, from this module's notes.
    fn notes<'a>(
        &'a self,
        _pool: &'a PgPool,
        _tenant: Uuid,
        _env: &'a Env,
        ours: Notes,
    ) -> BoxFuture<'a, Vec<String>> {
        Box::pin(async move { ours.into_lines() })
    }
    /// Settings the next step's command line names before the program.
    fn serve_settings(&self) -> &'static str {
        ""
    }
}

/// Carries nothing more.
struct NothingMore;
impl CarryMore for NothingMore {}

static MORE: std::sync::RwLock<Option<Arc<dyn CarryMore>>> = std::sync::RwLock::new(None);

/// Name what a program carries beside this module's own.
pub fn install_carry(more: Arc<dyn CarryMore>) {
    if let Ok(mut m) = MORE.write() {
        *m = Some(more);
    }
}

fn more() -> Arc<dyn CarryMore> {
    MORE.read()
        .ok()
        .and_then(|m| m.clone())
        .unwrap_or_else(|| Arc::new(NothingMore))
}

/// A dry run: what would happen, and what stops it.
#[derive(Debug, Clone)]
pub struct Plan {
    pub ledger: CutoverPlan,
    pub sources: Vec<SourceAudience>,
    pub blockers: Vec<String>,
    /// What would be carried, by name.
    pub carry: Vec<String>,
    carry_on: bool,
    program: &'static str,
}

impl Plan {
    pub fn report(&self) -> String {
        let mut out = self.ledger.report();
        // The ledger's own advice; the next steps are below.
        if let Some(i) = out.find("\nblockers: none") {
            out.truncate(i);
            out.push('\n');
        } else if let Some(i) = out.find("\nBLOCKERS") {
            out.truncate(i);
            out.push('\n');
        }
        out.push_str("\nwhat the organization takes over from this install");
        if self.carry_on {
            out.push_str(" (names only; --no-carry leaves them):\n");
            if self.carry.is_empty() {
                out.push_str("  (nothing set)\n");
            }
            for line in &self.carry {
                out.push_str(&format!("  {line}\n"));
            }
        } else {
            out.push_str(": nothing (--no-carry)\n");
        }
        if self.blockers.is_empty() {
            out.push_str(&format!(
                "\nblockers: none. To perform it:\n  {} cutover run --owner-email \
                     <you@example.com> --password-stdin --org-name \"<organization>\" \\\n    \
                     --share-all   (or --share <source-id>, repeatable)\n",
                self.program
            ));
        } else {
            out.push_str("\nBLOCKERS (the cutover will refuse to run):\n");
            for b in &self.blockers {
                out.push_str(&format!("  - {b}\n"));
            }
        }
        out
    }
}

/// What a run did.
#[derive(Debug, Clone)]
pub struct Report {
    pub run_id: String,
    pub state: String,
    pub snapshot: String,
    pub org_name: String,
    pub owner_email: String,
    pub account_created: bool,
    /// Where the owner signs in, when not with a password here.
    pub signs_in_through: Option<String>,
    pub shared: Vec<Uuid>,
    pub kept: Vec<Uuid>,
    pub carried: Vec<String>,
    pub refused: Vec<String>,
    pub notes: Vec<String>,
    pub data_dir: PathBuf,
    pub key_from_env: bool,
    /// The program that ran it, named in the next steps.
    pub program: &'static str,
    /// Settings the next step names before the program.
    pub serve_settings: &'static str,
}

impl Report {
    /// What to tell the operator: the result, then how to start shared mode
    /// on this same data directory and database, and what stays different.
    pub fn next_steps(&self) -> String {
        let mut out = format!(
            "cutover complete\nrun id:        {}\norganization:  {}\nowner:         {}{}\n\
             snapshot:      {}\nshared:        {} source(s)\n\
             kept personal: {} source(s) (readable by you only)\n",
            self.run_id,
            self.org_name,
            self.owner_email,
            match (&self.signs_in_through, self.account_created) {
                (Some(place), _) => format!(" (signs in through {place})"),
                (None, true) =>
                    " (new account: sign in with this address and your password)".to_string(),
                (None, false) => " (your existing account)".to_string(),
            },
            self.snapshot,
            self.shared.len(),
            self.kept.len(),
        );
        if !self.carried.is_empty() {
            out.push_str("\ntaken over:\n");
            for c in &self.carried {
                out.push_str(&format!("  {c}\n"));
            }
        }
        if !self.refused.is_empty() {
            out.push_str("\nnot taken over (set them again in shared mode):\n");
            for r in &self.refused {
                out.push_str(&format!("  {r}\n"));
            }
        }
        out.push_str(&format!(
            "\nNext: start shared mode on this same data directory and database:\n  \
             KORESTRA_DATA={} KORESTRA_DATABASE_URL=\"$KORESTRA_DATABASE_URL\" \\\n  \
             KORESTRA_OBJECT_MASTER_KEY=\"$(openssl rand -hex 32)\" \\\n  \
             {}{} serve --mode shared --bind 0.0.0.0\n  \
             KORESTRA_PUBLIC_URL is optional. Set it only to pin one browser address.\n  {}\n",
            self.data_dir.display(),
            self.serve_settings,
            self.program,
            if self.key_from_env {
                "Keep KORESTRA_SECRETS_KEY exactly as it is now: the values were sealed with it."
                    .to_string()
            } else {
                format!(
                    "Leave KORESTRA_SECRETS_KEY unset: the server then uses {}, the key these \
                     values were sealed with.",
                    self.data_dir.join("secrets.key").display()
                )
            }
        ));
        if !self.notes.is_empty() {
            out.push_str("\nWhat is different in an organization:\n");
            for n in &self.notes {
                out.push_str(&format!("  - {n}\n"));
            }
        }
        out.push_str(&format!(
            "\nTo undo: {} cutover rollback --run {}\n",
            self.program, self.run_id
        ));
        out
    }
}

/// What carrying would write: computed from the environment and the
/// install, before anything is written.
#[derive(Default)]
struct Carry {
    /// Organization model (`MODEL_LAYER`).
    org: Map<String, Value>,
    /// Agent and chat settings for each project.
    knobs: Map<String, Value>,
    /// `(connector, canonical name, value)`.
    logins: Vec<(&'static str, &'static str, String)>,
    /// `platform → (client id, secret)`.
    apps: BTreeMap<String, (String, Option<String>)>,
}

fn env_value<'a>(env: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    env.get(name).map(|v| v.trim()).filter(|v| !v.is_empty())
}

/// A project setting carried to each project: an agent or chat setting —
/// never a login (those go per connector), a model endpoint (the
/// organization's), or a decision a project makes ([`CarryMore::knob`]).
fn knob(def: &settings::SettingDef, more: &dyn CarryMore) -> bool {
    def.scope == Scope::Project
        && def.group != settings::GROUP_SOURCES
        && def.group != settings::GROUP_CONNECTORS
        && !settings::MODEL_LAYER.contains(&def.name)
        && !def.name.starts_with("KORESTRA_CONNECTOR_")
        && more.knob(def.name)
}

fn carry_from(env: &Env, install: &crate::connections::Resolved, more: &dyn CarryMore) -> Carry {
    let mut c = Carry::default();
    // The organization's model: an endpoint with its key, whole.
    for name in settings::MODEL_LAYER {
        if let Some(v) = env_value(env, name) {
            c.org.insert(name.to_string(), json!(v));
        }
    }
    let has_key = ["LLM_API_KEY", "AWS_BEARER_TOKEN_BEDROCK"]
        .iter()
        .any(|k| c.org.contains_key(*k));
    if !has_key {
        c.org.clear();
    }
    more.org_model(env, &mut c.org);
    for def in settings::project_defs().filter(|d| knob(d, more)) {
        if let Some(v) = env_value(env, def.name) {
            c.knobs.insert(def.name.to_string(), json!(v));
        }
    }
    for (name, value) in more.knobs(env) {
        c.knobs.entry(name).or_insert(value);
    }
    // Logins: what the Connectors page set, then the environment's.
    c.logins = crate::connectors::install_values(install);
    for connector in crate::connectors::CONNECTORS {
        for n in crate::connectors::cred_names(connector) {
            if c.logins.iter().any(|(_, name, _)| *name == n.canonical) {
                continue;
            }
            if let Some(v) = env_value(env, n.canonical) {
                c.logins.push((connector.id, n.canonical, v.to_string()));
            }
        }
    }
    c.apps = install.apps.clone();
    c
}

fn names(m: &Map<String, Value>) -> String {
    m.keys().cloned().collect::<Vec<_>>().join(", ")
}

fn connector_name(id: &str) -> &'static str {
    crate::connectors::connector(id)
        .map(|c| c.name)
        .unwrap_or("connector")
}

/// The local→shared cutover, end to end.
pub struct Cutover {
    pool: PgPool,
    data_dir: PathBuf,
    svc: CutoverService,
    program: &'static str,
}

impl Cutover {
    pub fn new(pool: PgPool, data_dir: PathBuf, database_url: String) -> Self {
        let svc = CutoverService::new(pool.clone(), data_dir.clone(), database_url);
        Self {
            pool,
            data_dir,
            svc,
            program: "korestra",
        }
    }

    /// The program the plan and the report name in their next steps.
    pub fn program(mut self, program: &'static str) -> Self {
        self.program = program;
        self
    }

    /// A dry run. Changes nothing.
    pub async fn plan(
        &self,
        tenant: TenantId,
        env: &BTreeMap<String, String>,
        carry: bool,
    ) -> Result<Plan, String> {
        let ledger = self.svc.plan(tenant).await.map_err(|e| e.to_string())?;
        let mut blockers = ledger.blockers.clone();
        let t = *tenant.as_uuid();
        let key = crate::connections::secrets_key(false);
        if let Ok(k) = &key {
            if let Err(e) = crate::platform::check_secrets_key(&self.pool, k, false).await {
                blockers.push(e);
            }
        }
        let mut lines = Vec::new();
        if carry {
            let install = crate::connections::load(&self.pool, t).await?;
            let unopened = self.unopened(t, &install).await;
            if !unopened.is_empty() {
                blockers.push(format!(
                    "{} sealed value(s) of this install do not open with the secrets key this \
                     command runs with ({}): run it with the key the local install used \
                     (unset KORESTRA_SECRETS_KEY to use {}), or pass --no-carry",
                    unopened.len(),
                    unopened.join(", "),
                    crate::connections::secrets_key_path().display()
                ));
            }
            let more = more();
            let c = carry_from(env, &install, more.as_ref());
            lines = self.preview(t, env, &c, more.as_ref()).await?;
        }
        Ok(Plan {
            sources: ledger.sources.clone(),
            ledger,
            blockers,
            carry: lines,
            carry_on: carry,
            program: self.program,
        })
    }

    /// Sealed values of the install that do not open with this key.
    async fn unopened(&self, tenant: Uuid, install: &crate::connections::Resolved) -> Vec<String> {
        let mut out: Vec<String> = install
            .missing
            .keys()
            .map(|(p, f)| format!("{p} {f}"))
            .collect();
        let vars = crate::variables::load(&self.pool, tenant, Uuid::nil()).await;
        let sealed_vars: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM project_variables
              WHERE tenant_id = $1 AND project_id = $2 AND sealed IS NOT NULL",
        )
        .bind(tenant)
        .bind(Uuid::nil())
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        for name in sealed_vars {
            if vars.unset.contains(&name) {
                out.push(format!("variable {name}"));
            }
        }
        for s in crate::mcp_servers::load(&self.pool, tenant)
            .await
            .unwrap_or_default()
        {
            if s.entry.is_err() {
                out.push(format!("MCP server {}", s.name));
            }
        }
        out
    }

    async fn preview(
        &self,
        tenant: Uuid,
        env: &Env,
        c: &Carry,
        more: &dyn CarryMore,
    ) -> Result<Vec<String>, String> {
        let mut lines = Vec::new();
        if !c.org.is_empty() {
            lines.push(format!(
                "the organization's model (projects inherit it): {}",
                names(&c.org)
            ));
        }
        lines.extend(more.plan(env, &c.org));
        if !c.knobs.is_empty() {
            lines.push(format!(
                "each project that did not set them itself: {}",
                names(&c.knobs)
            ));
        }
        let by_connector: BTreeMap<&str, Vec<&str>> =
            c.logins
                .iter()
                .fold(BTreeMap::new(), |mut m, (connector, name, _)| {
                    m.entry(*connector).or_insert_with(Vec::new).push(*name);
                    m
                });
        let also = more
            .logins_also()
            .map(|a| format!(", {a}"))
            .unwrap_or_default();
        for (connector, list) in by_connector {
            lines.push(format!(
                "{} login ({}) → each project that uses {}{also}",
                connector_name(connector),
                list.join(", "),
                connector_name(connector)
            ));
        }
        for platform in c.apps.keys() {
            lines.push(format!(
                "your {platform} OAuth app → the server's sign-in app (when it has none)"
            ));
        }
        let count = |sql: &'static str| {
            let pool = self.pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>(sql)
                    .bind(tenant)
                    .bind(Uuid::nil())
                    .fetch_one(&pool)
                    .await
                    .unwrap_or(0)
            }
        };
        let vars = count(
            "SELECT count(*) FROM project_variables WHERE tenant_id = $1 AND project_id = $2",
        )
        .await;
        let mcp =
            count("SELECT count(*) FROM mcp_servers WHERE tenant_id = $1 AND project_id = $2")
                .await;
        let tools =
            count("SELECT count(*) FROM tool_switches WHERE tenant_id = $1 AND project_id = $2")
                .await;
        if vars + mcp + tools > 0 {
            lines.push(format!(
                "the install's {vars} variable(s), {mcp} MCP server(s) and {tools} tool \
                 switch(es) → every project"
            ));
        }
        Ok(lines)
    }

    /// Perform the cutover. On a failure after the installation started to
    /// change, the run is rolled back and the error says so.
    pub async fn run(
        &self,
        tenant: TenantId,
        owner: PrincipalId,
        req: RunRequest,
    ) -> Result<Report, String> {
        let env = &req.env;
        // --- everything that can refuse, before any change ---------------
        let plan = self.plan(tenant, env, req.carry).await?;
        if !plan.blockers.is_empty() {
            return Err(format!(
                "the cutover cannot run: {}",
                plan.blockers.join("; ")
            ));
        }
        let email = korestra_storage::accounts::normalize_email(&req.owner.email)
            .map_err(|e| format!("--owner-email: {e}"))?;
        let accounts = PlatformStore::new(self.pool.clone());
        enum Who {
            Existing(Uuid),
            New(String),
            Decided(OwnerIdentity),
        }
        let who = match &req.owner.signs_in {
            Some(s) => Who::Decided(s.identity.clone()),
            None => match accounts
                .account_by_email(&email)
                .await
                .map_err(|e| e.to_string())?
            {
                Some(a) => Who::Existing(a.id),
                None => {
                    let password = req.owner.password.clone().ok_or_else(|| {
                        format!("{email} has no account yet: give its password (--password-stdin)")
                    })?;
                    crate::platform::check_password(&password)?;
                    Who::New(password)
                }
            },
        };
        let mut share: Vec<Uuid> = req.share.clone();
        if req.share_all {
            for s in plan.sources.iter().filter(|s| s.promotable) {
                if !share.contains(&s.source_id) {
                    share.push(s.source_id);
                }
            }
        }
        let org_name = req.org_name.clone();
        if org_name.as_ref().is_some_and(|n| n.chars().count() > 120) {
            return Err("an organization's name is up to 120 characters".into());
        }

        // --- the ledger (prepared before creating any new account so a
        // refused prepare never leaves an orphan account behind) -----------
        let prepared = self
            .svc
            .prepare(tenant, &share)
            .await
            .map_err(|e| e.to_string())?;
        let run_id = prepared.run_id;

        // --- the owner's account -------------------------------------------
        let (identity, created_account_id) = match who {
            Who::Decided(identity) => (identity, None),
            Who::Existing(account) => (
                OwnerIdentity::BuiltIn {
                    account,
                    email: email.clone(),
                },
                None,
            ),
            Who::New(password) => {
                let hash = match crate::platform::hash_password(password).await {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = self.svc.rollback(tenant, run_id).await;
                        return Err(e);
                    }
                };
                // The first account administers the server: nobody else
                // could make the administrator after this.
                let admin = match accounts.account_count().await {
                    Ok(n) => n == 0,
                    Err(e) => {
                        let _ = self.svc.rollback(tenant, run_id).await;
                        return Err(e.to_string());
                    }
                };
                let account = match accounts
                    .create_account(&NewAccount {
                        email: email.clone(),
                        display_name: None,
                        password_hash: Some(hash),
                        platform_admin: admin,
                    })
                    .await
                {
                    Ok(a) => a,
                    Err(e) => {
                        let _ = self.svc.rollback(tenant, run_id).await;
                        return Err(e.to_string());
                    }
                };
                (
                    OwnerIdentity::BuiltIn {
                        account: account.id,
                        email: email.clone(),
                    },
                    Some(account.id),
                )
            }
        };
        let account_created = created_account_id.is_some();

        let outcome = self
            .complete(
                tenant,
                owner,
                &identity,
                &share,
                org_name.as_deref(),
                &req,
                &prepared,
            )
            .await;
        let (shared, kept, carried, refused) = match outcome {
            Ok(v) => v,
            Err(e) => {
                if let Some(acc_id) = created_account_id {
                    let _ = sqlx::query("DELETE FROM accounts WHERE id = $1")
                        .bind(acc_id)
                        .execute(&self.pool)
                        .await;
                }
                let undone = self
                    .svc
                    .rollback(tenant, run_id)
                    .await
                    .map(|_| "the install was put back as it was".to_string())
                    .unwrap_or_else(|r| {
                        format!(
                            "rolling back failed too ({r}): run `{} cutover rollback --run {run_id}`",
                            self.program
                        )
                    });
                return Err(format!("the cutover failed: {e}; {undone}"));
            }
        };
        let org: String = sqlx::query_scalar("SELECT name FROM tenants WHERE id = $1")
            .bind(tenant.as_uuid())
            .fetch_one(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Report {
            run_id: run_id.to_string(),
            state: "completed".into(),
            snapshot: prepared.snapshot.clone(),
            org_name: org,
            owner_email: email,
            account_created,
            signs_in_through: req.owner.signs_in.as_ref().map(|s| s.through.clone()),
            shared,
            kept,
            carried,
            refused,
            notes: self.notes(*tenant.as_uuid(), &req).await,
            data_dir: self.data_dir.clone(),
            key_from_env: env_value(env, "KORESTRA_SECRETS_KEY").is_some(),
            program: self.program,
            serve_settings: more().serve_settings(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn complete(
        &self,
        tenant: TenantId,
        owner: PrincipalId,
        identity: &OwnerIdentity,
        share: &[Uuid],
        org_name: Option<&str>,
        req: &RunRequest,
        prepared: &korestra_storage::cutover::Prepared,
    ) -> Result<(Vec<Uuid>, Vec<Uuid>, Vec<String>, Vec<String>), String> {
        let (shared, kept) = self
            .svc
            .adopt(tenant, prepared, owner, identity, share, org_name)
            .await
            .map_err(|e| e.to_string())?;
        let (carried, refused) = if req.carry {
            self.carry(tenant, owner, prepared.run_id, &req.env).await?
        } else {
            (vec![], vec![])
        };
        self.svc
            .move_files(tenant, prepared)
            .await
            .map_err(|e| e.to_string())?;
        // The key everything is sealed with, for shared mode's start.
        let key = crate::connections::secrets_key(true)?;
        crate::platform::check_secrets_key(&self.pool, &key, true).await?;
        self.svc
            .finish(tenant, prepared)
            .await
            .map_err(|e| e.to_string())?;
        Ok((shared, kept, carried, refused))
    }

    /// Write what local mode read from the environment and the install to
    /// where shared mode reads it; record every row written on the run.
    async fn carry(
        &self,
        tenant: TenantId,
        owner: PrincipalId,
        run_id: Uuid,
        env: &BTreeMap<String, String>,
    ) -> Result<(Vec<String>, Vec<String>), String> {
        let t = *tenant.as_uuid();
        let me = *owner.as_uuid();
        let install = crate::connections::load(&self.pool, t).await?;
        let more = more();
        let c = carry_from(env, &install, more.as_ref());
        let mut record: Record = BTreeMap::new();
        let mut carried = Vec::new();
        let mut refused = Vec::new();

        // The organization's model, whole, unless it has one.
        if !c.org.is_empty() {
            let existing = settings::load_org(&self.pool, t).await.unwrap_or_default();
            let has = ["LLM_API_KEY", "AWS_BEARER_TOKEN_BEDROCK"]
                .iter()
                .any(|k| existing.get(*k).is_some_and(|v| !v.trim().is_empty()));
            if has {
                refused.push("the organization's model: it already has one (kept)".into());
            } else {
                match settings::save_org(&self.pool, t, &c.org, Some(me)).await {
                    Ok(names) => {
                        for n in &names {
                            record
                                .entry("organization_settings")
                                .or_default()
                                .push(json!({"name": n}));
                        }
                        carried.push(format!("the organization's model: {}", names.join(", ")));
                    }
                    Err(e) => refused.push(format!("the organization's model: {e}")),
                }
            }
        }
        let (more_carried, more_refused) =
            more.carry_model(&self.pool, t, me, env, &mut record).await;
        carried.extend(more_carried);
        refused.extend(more_refused);
        // Each project.
        let projects: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT id, slug FROM projects WHERE tenant_id = $1 ORDER BY created_at",
        )
        .bind(t)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        // Logins: checked once.
        let mut logins_ok = Vec::new();
        for (connector, canonical, value) in &c.logins {
            let Some((_, cred)) = crate::connectors::credential(canonical) else {
                continue;
            };
            match check_login(canonical, value) {
                Ok(()) => logins_ok.push((*connector, *canonical, cred, value.as_str())),
                Err(e) => refused.push(format!("{canonical}: {e}")),
            }
        }
        let checked: Vec<Login> = logins_ok
            .iter()
            .map(|(connector, canonical, _, value)| (*connector, *canonical, *value))
            .collect();
        let after_projects = more
            .carry_logins(&self.pool, t, me, &checked, &mut record)
            .await?;
        for (project, slug) in &projects {
            let stored = self.project_names(t, *project).await;
            let mut knobs = Vec::new();
            for (name, value) in &c.knobs {
                if stored.contains(name) {
                    continue;
                }
                let one: Map<String, Value> = [(name.clone(), value.clone())].into_iter().collect();
                match settings::save_project(&self.pool, t, *project, &one, Some(me)).await {
                    Ok(_) => {
                        record
                            .entry(table_of(name))
                            .or_default()
                            .push(json!({"project": project, "name": name}));
                        knobs.push(name.clone());
                    }
                    Err(e) => refused.push(format!("{name} ({slug}): {e}")),
                }
            }
            if !knobs.is_empty() {
                carried.push(format!("{slug}: {}", knobs.join(", ")));
            }
            let enabled = crate::connectors::enabled_for(&self.pool, t, *project)
                .await
                .map_err(|e| e.to_string())?;
            let mut logins = Vec::new();
            for (connector, canonical, cred, value) in &logins_ok {
                if enabled.contains(*connector) && !stored.contains(cred.project) {
                    settings::put_project_secret_or_value(
                        &self.pool,
                        t,
                        *project,
                        cred.project,
                        Some(value),
                        Some(me),
                    )
                    .await?;
                    record
                        .entry(table_of(cred.project))
                        .or_default()
                        .push(json!({"project": project, "name": cred.project}));
                    logins.push(*canonical);
                }
            }
            if !logins.is_empty() {
                carried.push(format!("{slug}: the project's login {}", logins.join(", ")));
            }
            let vars = crate::variables::copy_install_to(&self.pool, t, *project, me).await?;
            let mcp = crate::mcp_servers::copy_install_to(&self.pool, t, *project).await?;
            let tools = crate::tool_switches::copy_install_to(&self.pool, t, *project).await?;
            for (table, list) in [
                ("project_variables", &vars),
                ("mcp_servers", &mcp),
                ("tool_switches", &tools),
            ] {
                for n in list {
                    record
                        .entry(table)
                        .or_default()
                        .push(json!({"project": project, "name": n}));
                }
            }
            if vars.len() + mcp.len() + tools.len() > 0 {
                carried.push(format!(
                    "{slug}: {} variable(s), {} MCP server(s), {} tool switch(es)",
                    vars.len(),
                    mcp.len(),
                    tools.len()
                ));
            }
        }
        carried.extend(after_projects);
        for (platform, (id, secret)) in &c.apps {
            let written = crate::platform::put_sign_in_app_if_absent(
                &self.pool,
                platform,
                id,
                secret.as_deref(),
            )
            .await?;
            for n in &written {
                record
                    .entry("platform_settings")
                    .or_default()
                    .push(json!({"name": n}));
            }
            if !written.is_empty() {
                carried.push(format!(
                    "your {platform} OAuth app as the server's sign-in app (register \
                     <the address browsers open>/api/v1/connectors/{platform}/oauth/callback \
                     with it, or <KORESTRA_PUBLIC_URL> plus that path when the variable is set)"
                ));
            }
        }
        self.svc
            .record(tenant, run_id, "carried", json!(record))
            .await
            .map_err(|e| e.to_string())?;
        Ok((carried, refused))
    }

    /// Names a project stores (settings and secrets).
    async fn project_names(&self, tenant: Uuid, project: Uuid) -> BTreeSet<String> {
        sqlx::query_scalar(
            "SELECT name FROM project_settings WHERE tenant_id = $1 AND project_id = $2
             UNION SELECT name FROM project_secrets WHERE tenant_id = $1 AND project_id = $2",
        )
        .bind(tenant)
        .bind(project)
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect()
    }

    /// What stays different in an organization.
    async fn notes(&self, tenant: Uuid, req: &RunRequest) -> Vec<String> {
        let env = &req.env;
        let mut ours = Notes::default();
        if env_value(env, "KORESTRA_WEB_FETCH").is_none()
            || env_value(env, "KORESTRA_WEB_SEARCH").is_none()
        {
            ours.web = Some(
                "reading web pages and the models' own web search are off unless a project \
                 turns them on (Settings → Agent; they were on by default \
                 locally)"
                    .into(),
            );
        }
        let command_servers: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM mcp_servers WHERE tenant_id = $1 AND kind = 'stdio'",
        )
        .bind(tenant)
        .fetch_one(&self.pool)
        .await
        .unwrap_or(0);
        if command_servers > 0 {
            ours.command_servers = Some(
                "MCP servers that run a command run on the server only with \
                 KORESTRA_ALLOW_COMMAND_MCP=on"
                    .into(),
            );
        }
        ours.invite = "invite people from Organization → Members".into();
        more().notes(&self.pool, tenant, env, ours).await
    }

    /// Undo a run (see `korestra_storage::cutover::CutoverService::rollback`).
    pub async fn rollback(&self, tenant: TenantId, run_id: Uuid) -> Result<String, String> {
        self.svc
            .rollback(tenant, run_id)
            .await
            .map_err(|e| e.to_string())
    }
}

/// The table a project value lands in.
fn table_of(name: &str) -> &'static str {
    if settings::def(name).is_none_or(|d| d.secret) {
        "project_secrets"
    } else {
        "project_settings"
    }
}

/// A login value as the platform issues it; OAuth tokens are Korestra's own.
fn check_login(canonical: &str, value: &str) -> Result<(), String> {
    if canonical.ends_with("_OAUTH") {
        return serde_json::from_str::<crate::connections::OAuthTokens>(value)
            .map(|_| ())
            .map_err(|_| {
                concat!("not a sign-in ", korestra_domain::product!(), " can read").to_string()
            });
    }
    crate::connectors::check_value(canonical, value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn an_api_key_model_is_the_organizations() {
        let c = carry_from(
            &env(&[
                ("LLM_PROVIDER", "bedrock"),
                ("AWS_BEARER_TOKEN_BEDROCK", "abc"),
                ("AWS_REGION", "us-east-1"),
                ("LLM_MODEL", "anthropic.claude"),
                ("LLM_REASONING_EFFORT", "high"),
            ]),
            &Default::default(),
            &NothingMore,
        );
        assert_eq!(c.org["LLM_PROVIDER"], "bedrock");
        assert_eq!(c.org["AWS_REGION"], "us-east-1");
        assert_eq!(c.org["LLM_MODEL"], "anthropic.claude");
        assert_eq!(c.knobs["LLM_REASONING_EFFORT"], "high");
        assert!(
            !c.knobs.contains_key("LLM_MODEL"),
            "the model is the organization's"
        );
    }

    #[test]
    fn a_model_without_its_key_is_not_carried() {
        let c = carry_from(
            &env(&[("LLM_PROVIDER", "openai"), ("LLM_MODEL", "gpt-5.5")]),
            &Default::default(),
            &NothingMore,
        );
        assert!(c.org.is_empty(), "{:?}", c.org);
    }

    #[test]
    fn the_agents_cache_lifetime_is_each_projects() {
        let c = carry_from(
            &env(&[("LLM_CACHE_TTL", "1h")]),
            &Default::default(),
            &NothingMore,
        );
        assert_eq!(c.knobs["LLM_CACHE_TTL"], "1h");
    }

    #[test]
    fn connector_switches_are_never_carried() {
        let c = carry_from(
            &env(&[
                ("KORESTRA_CONNECTOR_SLACK", "on"),
                ("GITHUB_TOKEN", "ghp_x"),
            ]),
            &Default::default(),
            &NothingMore,
        );
        assert!(c.knobs.is_empty(), "{:?}", c.knobs);
        assert_eq!(
            c.logins,
            vec![("github", "GITHUB_TOKEN", "ghp_x".to_string())]
        );
    }
}
