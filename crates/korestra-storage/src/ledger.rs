// SPDX-License-Identifier: Apache-2.0
use korestra_domain::*;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use std::path::Path;
use uuid::Uuid;

use crate::{audit_migrations_dir, valid_migration_name};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LedgerError {
    #[error("migration error: {0}")]
    Migration(String),
    #[error("foreign key violation: {0}")]
    ForeignKeyViolation(String),
    #[error("duplicate revision: {0}")]
    DuplicateRevision(String),
    #[error("invalid evidence object ref: {0}")]
    InvalidObjectRef(String),
    #[error("invalid credential ref: {0}")]
    InvalidCredentialRef(String),
    #[error("stale proposal version: expected {expected}, actual {actual}")]
    StaleProposalVersion { expected: u32, actual: u32 },
    #[error("proposal not found: {0}")]
    ProposalNotFound(String),
    #[error("database error: {0}")]
    Database(String),
}

impl From<sqlx::Error> for LedgerError {
    fn from(err: sqlx::Error) -> Self {
        if let sqlx::Error::Database(ref dbe) = err {
            if dbe.is_foreign_key_violation() {
                return LedgerError::ForeignKeyViolation(dbe.message().to_string());
            }
            if dbe.is_unique_violation() {
                return LedgerError::DuplicateRevision(dbe.message().to_string());
            }
        }
        LedgerError::Database(err.to_string())
    }
}

/// What a database built by another installation type is told.
pub const OTHER_INSTALLATION: &str = "this data belongs to a different installation type";

/// One file of a schema set.
#[derive(Debug, Clone, Copy)]
pub struct SchemaFile {
    pub version: u32,
    pub description: &'static str,
    pub sql: &'static str,
}

/// Schema files applied in order and tracked in a table of their own.
#[derive(Debug, Clone, Copy)]
pub struct SchemaSet {
    pub name: &'static str,
    /// Its tracking table: `korestra_schema`, or `korestra_schema_<name>` for
    /// a set another program adds.
    pub table: &'static str,
    pub files: &'static [SchemaFile],
    /// What a database holding this schema's tables with no record of them
    /// is told (another program made it, and it was not converted). `None`:
    /// [`OTHER_INSTALLATION`].
    pub earlier: Option<&'static str>,
    /// Tables of this set whose loss would change what the program
    /// delivers: a backup refuses to start without them.
    pub required_tables: &'static [&'static str],
}

impl SchemaSet {
    /// The version this build brings the set to.
    pub fn supported(&self) -> u32 {
        self.files.iter().map(|f| f.version).max().unwrap_or(0)
    }
}

/// Korestra's own schema.
pub const KORESTRA_SCHEMA: SchemaSet = SchemaSet {
    name: "korestra",
    table: "korestra_schema",
    files: &[SchemaFile {
        version: 1,
        description: "baseline",
        sql: include_str!("../migrations/V1__baseline.sql"),
    }],
    earlier: None,
    required_tables: crate::backup::REQUIRED_TABLES,
};

static MORE_SETS: std::sync::RwLock<Vec<SchemaSet>> = std::sync::RwLock::new(Vec::new());

/// Add a schema set, applied after Korestra's (and after any added before).
pub fn add_schema_set(set: SchemaSet) {
    if let Ok(mut sets) = MORE_SETS.write() {
        if !sets.iter().any(|s| s.name == set.name) {
            sets.push(set);
        }
    }
}

fn more_sets() -> Vec<SchemaSet> {
    MORE_SETS.read().map(|s| s.clone()).unwrap_or_default()
}

/// Every schema set of this build, in the order they are applied.
pub fn schema_sets() -> Vec<SchemaSet> {
    std::iter::once(KORESTRA_SCHEMA)
        .chain(more_sets())
        .collect()
}

fn checksum_of(sql: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(sql.as_bytes());
    hex::encode(hasher.finalize())
}

/// A table every installation has: present with no tracking table, the
/// database was made by another program.
const FIRST_TABLE: &str = "tenants";

/// Refuse a database another installation type built: one tracked by a set
/// this build does not have, or one holding this schema's tables that no
/// tracking table records.
async fn check_installation(pool: &PgPool, sets: &[SchemaSet]) -> Result<(), LedgerError> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT tablename::text FROM pg_tables
          WHERE schemaname = 'public'
            AND (tablename = $1 OR tablename LIKE 'korestra\\_schema%')",
    )
    .bind(FIRST_TABLE)
    .fetch_all(pool)
    .await?;
    let ours = |t: &str| sets.iter().any(|s| s.table == t);
    if tables.iter().any(|t| t != FIRST_TABLE && !ours(t)) {
        return Err(LedgerError::Migration(OTHER_INSTALLATION.into()));
    }
    let tracked = tables.iter().any(|t| t == KORESTRA_SCHEMA.table);
    if tables.iter().any(|t| t == FIRST_TABLE) && !tracked {
        let said = sets.iter().rev().find_map(|s| s.earlier);
        return Err(LedgerError::Migration(
            said.unwrap_or(OTHER_INSTALLATION).to_string(),
        ));
    }
    Ok(())
}

/// Apply the files of one set that are not applied yet, each in its own
/// transaction; a file applied before must be unchanged.
async fn apply_set(
    pool: &PgPool,
    table: &str,
    files: &[(u32, String, String)],
) -> Result<Vec<u32>, LedgerError> {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE TABLE IF NOT EXISTS {table} (
            version INT PRIMARY KEY,
            description TEXT NOT NULL,
            checksum TEXT NOT NULL,
            applied_at TIMESTAMPTZ NOT NULL
        )"
    )))
    .execute(pool)
    .await?;
    let applied: std::collections::HashMap<i32, String> = sqlx::query_as::<_, (i32, String)>(
        sqlx::AssertSqlSafe(format!("SELECT version, checksum FROM {table}")),
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let mut newly_applied = Vec::new();
    for (version, description, sql) in files {
        let checksum = checksum_of(sql);
        if let Some(existing) = applied.get(&(*version as i32)) {
            if existing != &checksum {
                return Err(LedgerError::Migration(format!(
                    "checksum mismatch for {table} V{version}__{description}: expected \
                     {existing}, got {checksum}"
                )));
            }
            continue;
        }
        let mut tx = pool.begin().await?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.as_str()))
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                LedgerError::Migration(format!(
                    "failed executing {table} V{version}__{description}: {e}"
                ))
            })?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {table} (version, description, checksum, applied_at) \
             VALUES ($1, $2, $3, NOW())"
        )))
        .bind(*version as i32)
        .bind(description)
        .bind(&checksum)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        newly_applied.push(*version);
    }
    // The application's roles read where the schema stands, and nothing more,
    // whatever default privileges the schema gives a new table.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DO $$ BEGIN
            IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'korestra_app') THEN
                REVOKE ALL ON {table} FROM korestra_app;
                GRANT SELECT ON {table} TO korestra_app;
            END IF;
            IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'korestra_platform') THEN
                REVOKE ALL ON {table} FROM korestra_platform;
                GRANT SELECT ON {table} TO korestra_platform;
            END IF;
        END $$"
    )))
    .execute(pool)
    .await?;
    Ok(newly_applied)
}

fn embedded(set: &SchemaSet) -> Vec<(u32, String, String)> {
    set.files
        .iter()
        .map(|f| (f.version, f.description.to_string(), f.sql.to_string()))
        .collect()
}

/// Apply every schema set of this build, Korestra's first.
pub async fn run_embedded_migrations(pool: &PgPool) -> Result<Vec<u32>, LedgerError> {
    let sets = schema_sets();
    check_installation(pool, &sets).await?;
    let mut newly_applied = Vec::new();
    for set in &sets {
        newly_applied.extend(apply_set(pool, set.table, &embedded(set)).await?);
    }
    // A table a schema file added with a tenant column but without its
    // policy gets the standard one, whichever set added it.
    secure_tenant_tables(pool)
        .await
        .map_err(|e| LedgerError::Migration(format!("securing tenant tables: {e}")))?;
    use_stored_format(pool).await?;
    Ok(newly_applied)
}

/// Use the stored-format label this database records, before anything is
/// derived from it. See [`korestra_domain::stored`]. A database that records
/// none carries the default; an empty one, opened by a process that uses
/// another label, records that label first (everything it will hold is made
/// with it).
pub async fn use_stored_format(pool: &PgPool) -> Result<(), LedgerError> {
    use korestra_domain::stored;
    let recorded: Option<String> = sqlx::query_scalar("SELECT label FROM stored_format")
        .fetch_optional(pool)
        .await?;
    if let Some(label) = recorded {
        return stored::use_label(&label).map_err(LedgerError::Migration);
    }
    match stored::current() {
        Some(label) if label != stored::DEFAULT_LABEL => {
            let made: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM tenants)")
                .fetch_one(pool)
                .await?;
            if made {
                return Err(LedgerError::Migration(format!(
                    "this database's data carries the label '{}', and this process already \
                     uses '{label}': one process serves one label",
                    stored::DEFAULT_LABEL
                )));
            }
            sqlx::query("INSERT INTO stored_format (label) VALUES ($1) ON CONFLICT DO NOTHING")
                .bind(label)
                .execute(pool)
                .await?;
            Ok(())
        }
        _ => stored::use_label(stored::DEFAULT_LABEL).map_err(LedgerError::Migration),
    }
}

/// Where each schema set stands: its name, the version applied (none:
/// never applied) and the version this build brings it to.
pub async fn schema_versions(
    pool: &PgPool,
) -> Result<Vec<(String, Option<i32>, u32)>, LedgerError> {
    let mut out = Vec::new();
    for set in schema_sets() {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_tables WHERE schemaname = 'public' AND tablename = $1)",
        )
        .bind(set.table)
        .fetch_one(pool)
        .await?;
        let applied: Option<i32> = if exists {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT max(version) FROM {}",
                set.table
            )))
            .fetch_one(pool)
            .await?
        } else {
            None
        };
        out.push((set.name.to_string(), applied, set.supported()));
    }
    Ok(out)
}

/// Whether every schema set of this build is applied as far as this build
/// brings it.
pub async fn schema_current(pool: &PgPool) -> Result<bool, LedgerError> {
    Ok(schema_versions(pool)
        .await?
        .iter()
        .all(|(_, applied, supported)| *applied == Some(*supported as i32)))
}

/// [`schema_versions`] in words: `korestra V1` (and each other set).
pub fn describe_versions(versions: &[(String, Option<i32>, u32)]) -> String {
    versions
        .iter()
        .map(|(name, applied, supported)| match applied {
            Some(v) if *v == *supported as i32 => format!("{name} V{v}"),
            Some(v) => format!("{name} V{v} (this build: V{supported})"),
            None => format!("{name} not applied (this build: V{supported})"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The schema files of this build: the `migrations` directory of the source
/// tree it was built from.
pub fn migrations_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations")
}

/// Apply Korestra's schema from a filesystem directory (`V{n}__{desc}.sql`,
/// contiguous from 1), then every schema set another program added.
pub async fn apply_migrations(pool: &PgPool, dir: &Path) -> Result<Vec<u32>, LedgerError> {
    let audited =
        audit_migrations_dir(dir).map_err(|errs| LedgerError::Migration(errs.join("; ")))?;
    let mut files_by_version = std::collections::BTreeMap::new();
    let entries = std::fs::read_dir(dir).map_err(|e| LedgerError::Migration(e.to_string()))?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if valid_migration_name(&name) {
            let num: u32 = name[1..name.find("__").unwrap()].parse().unwrap();
            let desc = name[name.find("__").unwrap() + 2..name.len() - 4].to_string();
            files_by_version.insert(num, (desc, entry.path()));
        }
    }
    let mut files = Vec::new();
    for version in audited {
        let (description, path) = files_by_version.get(&version).unwrap();
        let sql =
            std::fs::read_to_string(path).map_err(|e| LedgerError::Migration(e.to_string()))?;
        files.push((version, description.clone(), sql));
    }
    let sets = schema_sets();
    check_installation(pool, &sets).await?;
    let mut newly_applied = apply_set(pool, KORESTRA_SCHEMA.table, &files).await?;
    for set in more_sets() {
        newly_applied.extend(apply_set(pool, set.table, &embedded(&set)).await?);
    }
    // A table a schema file added with a tenant column but without its
    // policy gets the standard one, whichever set added it.
    secure_tenant_tables(pool)
        .await
        .map_err(|e| LedgerError::Migration(format!("securing tenant tables: {e}")))?;
    use_stored_format(pool).await?;
    Ok(newly_applied)
}

/// Tables that carry a tenant column and keep a policy of their own that is
/// not the standard one, with why. None today.
pub const OWN_TENANT_POLICY: &[(&str, &str)] = &[];

/// The standard tenant policy's condition: the row's tenant is the one the
/// session is working in.
const TENANT_CONDITION: &str =
    "tenant_id = (NULLIF(current_setting('korestra.tenant_id', true), ''))::uuid";

/// The tables of the `public` schema that carry a `tenant_id` column.
async fn tenant_tables(pool: &PgPool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT c.relname::text
           FROM pg_class c
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = 'public' AND c.relkind = 'r'
            AND EXISTS (SELECT 1 FROM pg_attribute a
                         WHERE a.attrelid = c.oid AND a.attname = 'tenant_id'
                           AND NOT a.attisdropped)
          ORDER BY 1",
    )
    .fetch_all(pool)
    .await
}

/// Every table that carries a tenant column and is not fully protected, with
/// what it lacks: row-level security, a policy, or the application role's
/// grants. Empty after every migration; a test of each product checks it.
pub async fn unprotected_tenant_tables(
    pool: &PgPool,
) -> Result<Vec<(String, &'static str)>, sqlx::Error> {
    let mut out = Vec::new();
    for table in tenant_tables(pool).await? {
        let (rls, policies): (bool, i64) = sqlx::query_as(
            "SELECT c.relrowsecurity,
                    (SELECT count(*) FROM pg_policy p WHERE p.polrelid = c.oid)
               FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
              WHERE n.nspname = 'public' AND c.relname = $1",
        )
        .bind(&table)
        .fetch_one(pool)
        .await?;
        let granted: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'korestra_app')
                 OR (has_table_privilege('korestra_app', format('public.%I', $1::text), 'SELECT')
                     AND has_table_privilege('korestra_app', format('public.%I', $1::text), 'INSERT'))",
        )
        .bind(&table)
        .fetch_one(pool)
        .await?;
        if !rls {
            out.push((table, "row-level security is off"));
        } else if policies == 0 {
            out.push((table, "no policy"));
        } else if !granted {
            out.push((table, "no grants for the application role"));
        }
    }
    Ok(out)
}

/// Give every table that carries a tenant column and has no policy the
/// standard one: row-level security on, the tenant policy, and the
/// application role's grants. Tables in [`OWN_TENANT_POLICY`] are left as
/// they are. Returns the tables it changed; on today's schema, none.
pub async fn secure_tenant_tables(pool: &PgPool) -> Result<Vec<String>, sqlx::Error> {
    let mut changed = Vec::new();
    for (table, _) in unprotected_tenant_tables(pool).await? {
        if OWN_TENANT_POLICY.iter().any(|(t, _)| *t == table) {
            continue;
        }
        let quoted = format!("public.\"{}\"", table.replace('"', "\"\""));
        let mut tx = pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "ALTER TABLE {quoted} ENABLE ROW LEVEL SECURITY"
        )))
        .execute(&mut *tx)
        .await?;
        let has_policy: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_policy p JOIN pg_class c ON c.oid = p.polrelid
                              JOIN pg_namespace n ON n.oid = c.relnamespace
                             WHERE n.nspname = 'public' AND c.relname = $1)",
        )
        .bind(&table)
        .fetch_one(&mut *tx)
        .await?;
        if !has_policy {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "CREATE POLICY korestra_tenant_isolation ON {quoted} \
                 USING ({TENANT_CONDITION}) WITH CHECK ({TENANT_CONDITION})"
            )))
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DO $$ BEGIN
                IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'korestra_app') THEN
                    GRANT SELECT, INSERT, UPDATE, DELETE ON {quoted} TO korestra_app;
                END IF;
             END $$"
        )))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        changed.push(table);
    }
    Ok(changed)
}

/// Canonical PostgreSQL storage adapter for Korestra ledger operations.
#[derive(Clone)]
pub struct PgLedgerStore {
    pool: PgPool,
}

impl PgLedgerStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn create_tenant(&self, tenant: &Tenant) -> Result<(), LedgerError> {
        let q = r#"
        INSERT INTO tenants (id, name, slug, mode, region, policy_version, created_at, updated_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
        "#;
        sqlx::query(q)
            .bind(*tenant.id.as_uuid())
            .bind(&tenant.name)
            .bind(tenant.slug.as_str())
            .bind(&tenant.mode)
            .bind(&tenant.region)
            .bind(tenant.policy_version as i32)
            .bind(tenant.created_at)
            .bind(tenant.updated_at)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn get_tenant(&self, id: TenantId) -> Result<Option<Tenant>, LedgerError> {
        let row = sqlx::query("SELECT id, name, slug, mode, region, policy_version, created_at, updated_at FROM tenants WHERE id = $1")
            .bind(*id.as_uuid())
            .fetch_optional(&self.pool)
            .await?;

        let Some(row) = row else { return Ok(None) };
        let slug_str: String = row.try_get("slug").unwrap();
        let slug = Slug::parse(&slug_str).map_err(|e| LedgerError::Database(e.to_string()))?;
        let pol: i32 = row.try_get("policy_version").unwrap();

        Ok(Some(Tenant {
            id: TenantId::from_uuid(row.try_get("id").unwrap()),
            name: row.try_get("name").unwrap(),
            slug,
            mode: row.try_get("mode").unwrap(),
            region: row.try_get("region").unwrap(),
            policy_version: pol as u32,
            created_at: row.try_get("created_at").unwrap(),
            updated_at: row.try_get("updated_at").unwrap(),
        }))
    }

    pub async fn create_principal(&self, principal: &Principal) -> Result<(), LedgerError> {
        let q = r#"
        INSERT INTO principals (tenant_id, id, identity_ref, role, status, created_at, updated_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7)
        "#;
        sqlx::query(q)
            .bind(*principal.tenant_id.as_uuid())
            .bind(*principal.id.as_uuid())
            .bind(&principal.identity_ref)
            .bind(&principal.role)
            .bind(&principal.status)
            .bind(principal.created_at)
            .bind(principal.updated_at)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn get_principal(
        &self,
        tenant_id: TenantId,
        id: PrincipalId,
    ) -> Result<Option<Principal>, LedgerError> {
        let row = sqlx::query(
            "SELECT tenant_id, id, identity_ref, role, status, created_at, updated_at FROM principals WHERE tenant_id = $1 AND id = $2"
        )
        .bind(*tenant_id.as_uuid())
        .bind(*id.as_uuid())
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else { return Ok(None) };
        Ok(Some(Principal {
            tenant_id: TenantId::from_uuid(row.try_get("tenant_id").unwrap()),
            id: PrincipalId::from_uuid(row.try_get("id").unwrap()),
            identity_ref: row.try_get("identity_ref").unwrap(),
            role: row.try_get("role").unwrap(),
            status: row.try_get("status").unwrap(),
            created_at: row.try_get("created_at").unwrap(),
            updated_at: row.try_get("updated_at").unwrap(),
        }))
    }

    pub async fn create_source(&self, source: &Source) -> Result<(), LedgerError> {
        // Validate credential_ref shape at the storage boundary: only
        // `<name>-keychain://<account>` lookup keys are persisted. Bare secrets
        // or paths fail here, before SQL.
        if let Some(cred) = source.credential_ref.as_deref() {
            korestra_domain::parse_credential_ref(cred)
                .map_err(|e| LedgerError::InvalidCredentialRef(e.to_string()))?;
        }
        let q = r#"
        INSERT INTO sources (tenant_id, project_id, id, provider, name, account, credential_ref, config, created_at, updated_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
        "#;
        sqlx::query(q)
            .bind(*source.tenant_id.as_uuid())
            .bind(*source.project_id.as_uuid())
            .bind(*source.id.as_uuid())
            .bind(&source.provider)
            .bind(&source.name)
            .bind(&source.account)
            .bind(source.credential_ref.as_deref())
            .bind(&source.config)
            .bind(source.created_at)
            .bind(source.updated_at)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn get_source(
        &self,
        tenant_id: TenantId,
        project_id: ProjectId,
        id: SourceId,
    ) -> Result<Option<Source>, LedgerError> {
        let row = sqlx::query(
            "SELECT tenant_id, project_id, id, provider, name, account, credential_ref, config, created_at, updated_at FROM sources WHERE tenant_id = $1 AND project_id = $2 AND id = $3"
        )
        .bind(*tenant_id.as_uuid())
        .bind(*project_id.as_uuid())
        .bind(*id.as_uuid())
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else { return Ok(None) };
        Ok(Some(Source {
            tenant_id: TenantId::from_uuid(row.try_get("tenant_id").unwrap()),
            project_id: ProjectId::from_uuid(row.try_get("project_id").unwrap()),
            id: SourceId::from_uuid(row.try_get("id").unwrap()),
            provider: row.try_get("provider").unwrap(),
            name: row.try_get("name").unwrap(),
            account: row.try_get("account").unwrap(),
            credential_ref: row.try_get("credential_ref").unwrap(),
            config: row.try_get("config").unwrap(),
            created_at: row.try_get("created_at").unwrap(),
            updated_at: row.try_get("updated_at").unwrap(),
        }))
    }

    pub async fn record_revision(&self, rev: &SourceRevision) -> Result<(), LedgerError> {
        // Validate refs at the storage boundary: malformed object_ref shapes
        // (traversal / wrong scheme) must fail before touching SQL, and the
        // content_hash MUST equal the object's digest when one is recorded.
        if let Some(obj) = rev.object_ref.as_deref() {
            korestra_domain::parse_object_ref(obj)
                .map_err(|e| LedgerError::InvalidObjectRef(e.to_string()))?;
            let expected = obj
                .strip_prefix(&korestra_domain::EvidenceObjectRef::scheme_prefix())
                .unwrap_or("");
            if rev.content_hash != expected {
                // content_hash doubles as the digest witness;
                // a mismatch means the ledger row does not describe the blob.
                return Err(LedgerError::InvalidObjectRef(format!(
                    "content_hash does not match object_ref digest for revision {}",
                    rev.id
                )));
            }
        }
        let q = r#"
        INSERT INTO source_revisions (
            tenant_id, project_id, source_id, id,
            native_version, item_ref, content_hash,
            event_timestamp, observed_timestamp, parent_revision_id,
            object_ref, metadata, created_at
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
        "#;
        let parent_uuid = rev.parent_revision_id.map(|p| *p.as_uuid());
        sqlx::query(q)
            .bind(*rev.tenant_id.as_uuid())
            .bind(*rev.project_id.as_uuid())
            .bind(*rev.source_id.as_uuid())
            .bind(*rev.id.as_uuid())
            .bind(&rev.native_version)
            .bind(&rev.item_ref)
            .bind(&rev.content_hash)
            .bind(rev.event_timestamp)
            .bind(rev.observed_timestamp)
            .bind(parent_uuid)
            .bind(rev.object_ref.as_deref())
            .bind(&rev.metadata)
            .bind(rev.created_at)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn get_revision(
        &self,
        tenant_id: TenantId,
        project_id: ProjectId,
        source_id: SourceId,
        id: RevisionId,
    ) -> Result<Option<SourceRevision>, LedgerError> {
        let row = sqlx::query(
            r#"
            SELECT tenant_id, project_id, source_id, id,
                   native_version, item_ref, content_hash,
                   event_timestamp, observed_timestamp, parent_revision_id,
                   object_ref, metadata, created_at
            FROM source_revisions
            WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3 AND id = $4
            "#,
        )
        .bind(*tenant_id.as_uuid())
        .bind(*project_id.as_uuid())
        .bind(*source_id.as_uuid())
        .bind(*id.as_uuid())
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else { return Ok(None) };
        let parent_u: Option<Uuid> = row.try_get("parent_revision_id").unwrap();
        Ok(Some(SourceRevision {
            tenant_id: TenantId::from_uuid(row.try_get("tenant_id").unwrap()),
            project_id: ProjectId::from_uuid(row.try_get("project_id").unwrap()),
            source_id: SourceId::from_uuid(row.try_get("source_id").unwrap()),
            id: RevisionId::from_uuid(row.try_get("id").unwrap()),
            native_version: row.try_get("native_version").unwrap(),
            item_ref: row.try_get("item_ref").unwrap(),
            content_hash: row.try_get("content_hash").unwrap(),
            event_timestamp: row.try_get("event_timestamp").unwrap(),
            observed_timestamp: row.try_get("observed_timestamp").unwrap(),
            parent_revision_id: parent_u.map(RevisionId::from_uuid),
            object_ref: row.try_get("object_ref").unwrap(),
            metadata: row.try_get("metadata").unwrap(),
            created_at: row.try_get("created_at").unwrap(),
        }))
    }

    pub async fn record_claim(&self, claim: &Claim) -> Result<(), LedgerError> {
        let q = r#"
        INSERT INTO claims (
            tenant_id, project_id, id, claim_version,
            subject, predicate, object_value,
            kind, modality, scope, status,
            effective_from, effective_to, recorded_at,
            created_at, updated_at
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
        "#;
        sqlx::query(q)
            .bind(*claim.tenant_id.as_uuid())
            .bind(*claim.project_id.as_uuid())
            .bind(*claim.id.as_uuid())
            .bind(claim.claim_version as i32)
            .bind(&claim.subject)
            .bind(&claim.predicate)
            .bind(&claim.object_value)
            .bind(&claim.kind)
            .bind(&claim.modality)
            .bind(&claim.scope)
            .bind(&claim.status)
            .bind(claim.effective_from)
            .bind(claim.effective_to)
            .bind(claim.recorded_at)
            .bind(claim.created_at)
            .bind(claim.updated_at)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn get_claim(
        &self,
        tenant_id: TenantId,
        project_id: ProjectId,
        id: ClaimId,
    ) -> Result<Option<Claim>, LedgerError> {
        let row = sqlx::query(
            r#"
            SELECT tenant_id, project_id, id, claim_version,
                   subject, predicate, object_value,
                   kind, modality, scope, status,
                   effective_from, effective_to, recorded_at,
                   created_at, updated_at
            FROM claims
            WHERE tenant_id = $1 AND project_id = $2 AND id = $3
            "#,
        )
        .bind(*tenant_id.as_uuid())
        .bind(*project_id.as_uuid())
        .bind(*id.as_uuid())
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else { return Ok(None) };
        let ver: i32 = row.try_get("claim_version").unwrap();
        Ok(Some(Claim {
            tenant_id: TenantId::from_uuid(row.try_get("tenant_id").unwrap()),
            project_id: ProjectId::from_uuid(row.try_get("project_id").unwrap()),
            id: ClaimId::from_uuid(row.try_get("id").unwrap()),
            claim_version: ver as u32,
            subject: row.try_get("subject").unwrap(),
            predicate: row.try_get("predicate").unwrap(),
            object_value: row.try_get("object_value").unwrap(),
            kind: row.try_get("kind").unwrap(),
            modality: row.try_get("modality").unwrap(),
            scope: row.try_get("scope").unwrap(),
            status: row.try_get("status").unwrap(),
            effective_from: row.try_get("effective_from").unwrap(),
            effective_to: row.try_get("effective_to").unwrap(),
            recorded_at: row.try_get("recorded_at").unwrap(),
            created_at: row.try_get("created_at").unwrap(),
            updated_at: row.try_get("updated_at").unwrap(),
        }))
    }

    pub async fn create_evidence_link(&self, link: &EvidenceLink) -> Result<(), LedgerError> {
        let q = r#"
        INSERT INTO evidence_links (
            tenant_id, project_id, claim_id, source_id, revision_id,
            id, locator, quote, support_relation, created_at
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
        "#;
        sqlx::query(q)
            .bind(*link.tenant_id.as_uuid())
            .bind(*link.project_id.as_uuid())
            .bind(*link.claim_id.as_uuid())
            .bind(*link.source_id.as_uuid())
            .bind(*link.revision_id.as_uuid())
            .bind(link.id)
            .bind(&link.locator)
            .bind(&link.quote)
            .bind(&link.support_relation)
            .bind(link.created_at)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn submit_proposal(&self, proposal: &Proposal) -> Result<(), LedgerError> {
        let q = r#"
        INSERT INTO proposals (
            tenant_id, project_id, id, proposal_version,
            title, description, status, owner_id,
            created_at, updated_at
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
        "#;
        sqlx::query(q)
            .bind(*proposal.tenant_id.as_uuid())
            .bind(*proposal.project_id.as_uuid())
            .bind(*proposal.id.as_uuid())
            .bind(proposal.proposal_version as i32)
            .bind(&proposal.title)
            .bind(&proposal.description)
            .bind(&proposal.status)
            .bind(*proposal.owner_id.as_uuid())
            .bind(proposal.created_at)
            .bind(proposal.updated_at)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn get_proposal(
        &self,
        tenant_id: TenantId,
        project_id: ProjectId,
        id: ProposalId,
    ) -> Result<Option<Proposal>, LedgerError> {
        let row = sqlx::query(
            "SELECT tenant_id, project_id, id, proposal_version, title, description, status, owner_id, created_at, updated_at FROM proposals WHERE tenant_id = $1 AND project_id = $2 AND id = $3"
        )
        .bind(*tenant_id.as_uuid())
        .bind(*project_id.as_uuid())
        .bind(*id.as_uuid())
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else { return Ok(None) };
        let ver: i32 = row.try_get("proposal_version").unwrap();
        Ok(Some(Proposal {
            tenant_id: TenantId::from_uuid(row.try_get("tenant_id").unwrap()),
            project_id: ProjectId::from_uuid(row.try_get("project_id").unwrap()),
            id: ProposalId::from_uuid(row.try_get("id").unwrap()),
            proposal_version: ver as u32,
            title: row.try_get("title").unwrap(),
            description: row.try_get("description").unwrap(),
            status: row.try_get("status").unwrap(),
            owner_id: PrincipalId::from_uuid(row.try_get("owner_id").unwrap()),
            created_at: row.try_get("created_at").unwrap(),
            updated_at: row.try_get("updated_at").unwrap(),
        }))
    }

    /// Recoverable evidence protocol: stage bytes to the object store, then
    /// record the revision row atomically. Crash semantics: a crash between
    /// blob commit and row insert leaves a valid-but-unreferenced object;
    /// [`EvidenceStore::recover`] promotes leftover staging files and
    /// unreferenced finals are safe to garbage-collect (never referenced by
    /// any revision). The reverse order (row first, blob later) is forbidden:
    /// it would leave revisions pointing at missing bytes.
    ///
    /// Validates that `rev.object_ref` is absent (it is derived here from the
    /// staged bytes) and that `rev.content_hash` equals the staged digest.
    pub async fn record_revision_with_evidence(
        &self,
        store: &crate::EvidenceStore,
        rev: &SourceRevision,
        evidence_bytes: &[u8],
    ) -> Result<korestra_domain::EvidenceObjectRef, LedgerError> {
        if rev.object_ref.is_some() {
            return Err(LedgerError::InvalidObjectRef(
                "record_revision_with_evidence derives object_ref; pass None".into(),
            ));
        }
        // Stage first: durable before any ledger mutation.
        let staged = store
            .stage(evidence_bytes)
            .map_err(|e| LedgerError::Database(format!("evidence stage: {e:?}")))?;
        let digest = staged.sha256_hex().to_string();
        if rev.content_hash != digest {
            // Staging file is a recoverable leftover, NOT deleted here:
            // `recover` will promote it if the caller retries with the
            // matching hash, or quarantine is never needed (bytes are valid,
            // only the caller's hash claim was wrong).
            return Err(LedgerError::InvalidObjectRef(format!(
                "content_hash does not match staged evidence digest for revision {}",
                rev.id
            )));
        }
        // Commit blob before the row: crash here is recoverable (orphan blob).
        let obj_ref = store
            .commit(&staged)
            .map_err(|e| LedgerError::Database(format!("evidence commit: {e:?}")))?;
        let mut with_ref = rev.clone();
        with_ref.object_ref = Some(obj_ref.as_str());
        // Row failed (e.g. duplicate revision): the committed blob is a
        // valid orphan — recoverable, never a dangling reference.
        self.record_revision(&with_ref).await?;
        Ok(obj_ref)
    }

    /// Transactional Unit-of-Work: Atomically record a review decision, advance
    /// proposal status and version, and persist an outbox event.
    /// Fails with StaleProposalVersion if expected proposal_version does not match.
    pub async fn execute_review_transaction(
        &self,
        decision: &ReviewDecision,
        new_proposal_status: &str,
        outbox_event: Option<&LedgerOutboxEntry>,
    ) -> Result<(), LedgerError> {
        let mut tx = self.pool.begin().await?;

        // 1. Lock and inspect existing proposal
        let row = sqlx::query(
            "SELECT proposal_version FROM proposals WHERE tenant_id = $1 AND project_id = $2 AND id = $3 FOR UPDATE"
        )
        .bind(*decision.tenant_id.as_uuid())
        .bind(*decision.project_id.as_uuid())
        .bind(*decision.proposal_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await?;

        let Some(row) = row else {
            return Err(LedgerError::ProposalNotFound(
                decision.proposal_id.to_string(),
            ));
        };

        let current_version: i32 = row.try_get("proposal_version").unwrap();
        if current_version as u32 != decision.proposal_version {
            return Err(LedgerError::StaleProposalVersion {
                expected: decision.proposal_version,
                actual: current_version as u32,
            });
        }

        // 2. Insert review decision
        let q_dec = r#"
        INSERT INTO review_decisions (
            tenant_id, project_id, proposal_id, id,
            proposal_version, actor_id, action, rationale, decided_at
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
        "#;
        sqlx::query(q_dec)
            .bind(*decision.tenant_id.as_uuid())
            .bind(*decision.project_id.as_uuid())
            .bind(*decision.proposal_id.as_uuid())
            .bind(*decision.id.as_uuid())
            .bind(decision.proposal_version as i32)
            .bind(*decision.actor_id.as_uuid())
            .bind(&decision.action)
            .bind(&decision.rationale)
            .bind(decision.decided_at)
            .execute(&mut *tx)
            .await?;

        // 3. Update proposal status and bump version
        let q_prop = r#"
        UPDATE proposals
        SET status = $1, proposal_version = proposal_version + 1, updated_at = NOW()
        WHERE tenant_id = $2 AND project_id = $3 AND id = $4
        "#;
        sqlx::query(q_prop)
            .bind(new_proposal_status)
            .bind(*decision.tenant_id.as_uuid())
            .bind(*decision.project_id.as_uuid())
            .bind(*decision.proposal_id.as_uuid())
            .execute(&mut *tx)
            .await?;

        // 4. Record outbox event if provided
        if let Some(event) = outbox_event {
            let q_outbox = r#"
            INSERT INTO ledger_outbox (tenant_id, project_id, id, event_type, payload, published, created_at)
            VALUES ($1, $2, $3, $4, $5, $6, $7)
            "#;
            sqlx::query(q_outbox)
                .bind(*event.tenant_id.as_uuid())
                .bind(*event.project_id.as_uuid())
                .bind(event.id)
                .bind(&event.event_type)
                .bind(&event.payload)
                .bind(event.published)
                .bind(event.created_at)
                .execute(&mut *tx)
                .await?;
        }

        tx.commit().await?;
        Ok(())
    }
}
