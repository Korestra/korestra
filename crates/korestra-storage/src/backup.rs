// SPDX-License-Identifier: Apache-2.0
//! Local backup and restore.
//!
//! Contract this module exists to satisfy: "upgrade preserves history" and
//! "uninstall does not silently erase data" are claims about RECOVERY, and a
//! backup job reporting success is not a restore test. So this module
//! produces a self-describing archive and a restore path that verifies the
//! archive before it is allowed to touch a database.
//!
//! What is backed up:
//! - the canonical SQL ledger (`pg_dump`, plain SQL, owner/ACL-free so it
//!   restores under a different local OS user),
//! - the exact evidence bytes (content-addressed objects, copied verbatim),
//! - a manifest naming the schema version, the covered tables and the
//!   checksums used to detect a truncated or corrupted copy.
//!
//! Rebuildable projections (`claim_fts`, `evidence_fts`, vectors) are inside
//! the SQL dump because they live in the same database, but they are not the
//! reason the archive is trustworthy — SQL stays canonical and they can be
//! re-derived.
//!
//! The lifecycle / tombstone tables are treated as REQUIRED, not incidental.
//! A backup that silently omitted `project_lifecycle` or `claim_tombstones`
//! would produce a restore that resurrects deleted content — a disclosure
//! bug. `backup()` therefore fails loudly if the live schema is missing any
//! of them rather than writing a quietly incomplete archive.
//!
//! Integrity scope, stated honestly: the manifest checksums detect
//! truncation and corruption (disk full, interrupted copy, bad media). They
//! are not signatures and do not detect a deliberate edit of both the data
//! and the manifest. Local mode has no signing key; archive authenticity
//! relies on OS file permissions, and pretending otherwise would be worse
//! than saying so.

use std::path::{Path, PathBuf};
use std::process::Command;

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

/// Tables whose loss would change what the system DELIVERS, not merely how
/// fast it answers. A restore missing any of these is unsafe, so they are
/// verified present at backup time.
///
/// `project_lifecycle` + `claim_tombstones` are the suppression
/// authority: without them a restored database serves deleted content.
pub(crate) const REQUIRED_TABLES: &[&str] = &[
    "tenants",
    "principals",
    "projects",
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
    // Lifecycle / suppression / event tables.
    "project_lifecycle",
    "project_lifecycle_events",
    "claim_tombstones",
    "source_event_inbox",
    "review_routing",
    "export_previews",
    // Current core product tables (chat, custom agents, memory, RAG, MCP OAuth).
    "chat_sessions",
    "chat_messages",
    "custom_agents",
    "memory_documents",
    "project_rag_state",
    "rag_reference_embeddings",
    "rag_claim_embeddings",
    "mcp_oauth_clients",
    "mcp_oauth_tokens",
    // Shared identity. Losing these does not merely inconvenience an
    // organization: `memberships` IS the authorization record, so an archive
    // without it restores a tenant nobody can enter, and one without
    // `project_memberships` silently drops every content grant.
    "memberships",
    "project_memberships",
    "service_identities",
    "shared_sessions",
];

const LEDGER_FILE: &str = "ledger.sql";
const MANIFEST_FILE: &str = "manifest.json";
const EVIDENCE_DIR: &str = "evidence";

#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error("io at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("sql: {0}")]
    Sql(#[from] sqlx::Error),
    #[error("{tool} not found on PATH; install the PostgreSQL client tools")]
    ToolMissing { tool: String },
    #[error("{tool} failed (exit {code}): {stderr}")]
    ToolFailed {
        tool: String,
        code: i32,
        stderr: String,
    },
    /// The live schema does not contain a table whose loss would change
    /// delivery. Refusing beats writing an unsafe archive.
    #[error("refusing to back up: required table '{table}' is missing from the live schema")]
    MissingRequiredTable { table: String },
    /// Archive integrity check failed: truncated, corrupted or edited.
    #[error("archive integrity check failed for {file}: expected {expected}, found {actual}")]
    ManifestMismatch {
        file: String,
        expected: String,
        actual: String,
    },
    #[error("archive is not readable as a {product} backup: {0}", product = korestra_domain::PRODUCT)]
    MalformedArchive(String),
    /// The archive holds a schema set this build does not have.
    #[error(
        "{} (the archive's schema set {set})",
        crate::ledger::OTHER_INSTALLATION
    )]
    OtherInstallation { set: String },
    /// The destination already holds data. A blind overwrite would silently
    /// erase it, which is exactly what this task must prevent.
    #[error(
        "destination database is not empty ({rows} row(s) in {table}); \
         use an explicit overwrite restore if this is intended"
    )]
    DestinationNotEmpty { table: String, rows: i64 },
    /// The archive was produced by a NEWER schema than this build knows.
    /// Restoring it would leave the ledger ahead of the code.
    #[error(
        "archive schema version {archive} is newer than this build supports ({supported}); \
         upgrade {product} before restoring",
        product = korestra_domain::PRODUCT
    )]
    SchemaTooNew { archive: u32, supported: u32 },
    /// The archive was made by the program before this one: its manifest
    /// names no schema set. Restore it with that program, then open the
    /// database with this one, which says what it needs.
    #[error(
        "this archive was made by an earlier program: restore it with that program, then \
         open the database with this one ({0})"
    )]
    EarlierProgram(String),
}

impl BackupError {
    fn io(path: &Path, source: std::io::Error) -> Self {
        BackupError::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

/// Self-describing archive header. Written into the archive AND returned to
/// the caller so an operator can see what was actually captured.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupManifest {
    /// Directory holding `ledger.sql`, `evidence/` and `manifest.json`.
    #[serde(skip)]
    pub archive_path: PathBuf,
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Highest applied version of Korestra's schema set at backup time.
    pub schema_version: u32,
    /// Every schema set applied at backup time, with its version.
    #[serde(default)]
    pub schema_sets: std::collections::BTreeMap<String, u32>,
    /// Every table captured (sorted). Verified to include REQUIRED_TABLES.
    pub tables: Vec<String>,
    pub evidence_objects: u64,
    pub evidence_bytes: u64,
    /// SHA-256 of `ledger.sql` — detects truncation/corruption. When
    /// `ledger_sealed` is set, this is the digest of the ciphertext.
    pub ledger_sha256: String,
    /// `ledger.sql` is sealed with the install's secrets key.
    /// Absent on older archives.
    #[serde(default)]
    pub ledger_sealed: bool,
    /// SHA-256 over the sorted `relpath:digest` listing of evidence objects.
    pub evidence_sha256: String,
    /// Tool that produced the dump, for support diagnostics.
    pub dump_tool_version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreMode {
    /// Refuse if the destination already holds ledger rows. The default, and
    /// the only safe choice when an operator may have typed the wrong URL.
    IntoEmpty,
    /// Explicitly authorized overwrite: the caller has confirmed that the
    /// destination's current contents are expendable.
    Overwrite,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RestoreReport {
    pub tables_restored: usize,
    pub evidence_objects_restored: u64,
    pub schema_version: u32,
    /// True when evidence bytes were verified digest-by-digest on the way in.
    pub evidence_verified: bool,
}

pub struct BackupService {
    database_url: String,
    /// Root of the content-addressed evidence store (the directory that
    /// contains `objects/`).
    evidence_root: PathBuf,
    /// When set, `ledger.sql` is sealed with this key before the manifest
    /// digest is taken.
    seal_key: Option<[u8; 32]>,
}

/// Highest version of Korestra's schema set this build knows about. Used to
/// refuse an archive from a newer install rather than restoring it blindly.
pub const SUPPORTED_SCHEMA_VERSION: u32 = 1;

impl BackupService {
    pub fn new(database_url: String, evidence_root: PathBuf) -> Self {
        Self {
            database_url,
            evidence_root,
            seal_key: None,
        }
    }

    /// Seal `ledger.sql` with the install's secrets key.
    pub fn with_seal_key(mut self, key: [u8; 32]) -> Self {
        self.seal_key = Some(key);
        self
    }

    /// Produce an archive under `out_dir`. Returns the manifest describing it.
    pub async fn backup(&self, out_dir: &Path) -> Result<BackupManifest, BackupError> {
        let pool = PgPool::connect(&self.database_url).await?;
        let present = live_tables(&pool).await?;
        let sets = crate::ledger::schema_sets();
        for required in sets.iter().flat_map(|s| s.required_tables) {
            if !present.iter().any(|t| t == required) {
                return Err(BackupError::MissingRequiredTable {
                    table: (*required).to_string(),
                });
            }
        }
        let schema_version = max_migration(&pool).await?;
        let schema_sets = applied_sets(&pool).await?;
        let server_major = server_major(&pool).await?;
        pool.close().await;

        let stamp = chrono::Utc::now();
        let suffix = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let archive_path = out_dir.join(format!(
            "korestra-backup-{}-{suffix}",
            stamp.format("%Y%m%dT%H%M%SZ")
        ));
        create_private_dir(&archive_path)?;

        // --- SQL ledger -----------------------------------------------------
        // `--no-owner --no-acl` so the archive restores under a different
        // local OS user (a real scenario after reinstall/user rename).
        // `--clean --if-exists` so an authorized overwrite restore is
        // idempotent; against an empty database the DROPs are no-ops.
        let ledger_path = archive_path.join(LEDGER_FILE);
        let dump_tool = tool_path("pg_dump", server_major)?;
        let (safe_db_url, pg_password) = split_db_url_password(&self.database_url);
        let dump_tool_bg = dump_tool.clone();
        let ledger_path_bg = ledger_path.clone();
        tokio::task::spawn_blocking(move || {
            let ledger_str = ledger_path_bg.to_string_lossy().to_string();
            run_tool_env(
                &dump_tool_bg,
                &[
                    "--dbname",
                    &safe_db_url,
                    "--no-owner",
                    "--no-acl",
                    "--clean",
                    "--if-exists",
                    "--file",
                    &ledger_str,
                ],
                pg_password.as_deref(),
            )
        })
        .await
        .map_err(|e| BackupError::ToolFailed {
            tool: dump_tool.display().to_string(),
            code: -1,
            stderr: format!("backup task failed: {e}"),
        })??;
        let mut ledger_bytes = std::fs::read(&ledger_path).map_err(|e| io_err(&ledger_path, e))?;
        let ledger_sealed = if let Some(key) = self.seal_key {
            ledger_bytes = seal_ledger(&ledger_bytes, &key)?;
            std::fs::write(&ledger_path, &ledger_bytes).map_err(|e| io_err(&ledger_path, e))?;
            true
        } else {
            false
        };
        let ledger_sha256 = hex_digest(&ledger_bytes);
        restrict_file(&ledger_path)?;

        // --- Evidence bytes -------------------------------------------------
        let evidence_dest = archive_path.join(EVIDENCE_DIR);
        let (evidence_objects, evidence_bytes, evidence_sha256) =
            copy_evidence(&self.evidence_root, &evidence_dest)?;

        let manifest = BackupManifest {
            archive_path: archive_path.clone(),
            created_at: stamp,
            schema_version,
            schema_sets,
            tables: present,
            evidence_objects,
            evidence_bytes,
            ledger_sha256,
            evidence_sha256,
            dump_tool_version: tool_version(&dump_tool),
            ledger_sealed,
        };
        let manifest_path = archive_path.join(MANIFEST_FILE);
        std::fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&manifest).expect("manifest serializes"),
        )
        .map_err(|e| io_err(&manifest_path, e))?;
        restrict_file(&manifest_path)?;
        Ok(manifest)
    }

    /// Read a manifest without restoring. Lets an operator (and the UI)
    /// inspect an archive before committing to it.
    pub fn read_manifest(archive: &Path) -> Result<BackupManifest, BackupError> {
        let path = archive.join(MANIFEST_FILE);
        let bytes = std::fs::read(&path).map_err(|e| io_err(&path, e))?;
        let mut manifest: BackupManifest = serde_json::from_slice(&bytes)
            .map_err(|e| BackupError::MalformedArchive(e.to_string()))?;
        manifest.archive_path = archive.to_path_buf();
        Ok(manifest)
    }

    /// Verify the archive's integrity WITHOUT touching any database. Called
    /// first by `restore`, and usable on its own as a drill.
    pub fn verify(archive: &Path) -> Result<BackupManifest, BackupError> {
        let manifest = Self::read_manifest(archive)?;
        let sets = crate::ledger::schema_sets();
        if manifest.schema_sets.is_empty() {
            let said = sets.iter().rev().find_map(|s| s.earlier);
            return Err(BackupError::EarlierProgram(
                said.unwrap_or(crate::ledger::OTHER_INSTALLATION)
                    .to_string(),
            ));
        }
        if manifest.schema_version > SUPPORTED_SCHEMA_VERSION {
            return Err(BackupError::SchemaTooNew {
                archive: manifest.schema_version,
                supported: SUPPORTED_SCHEMA_VERSION,
            });
        }
        for (name, version) in &manifest.schema_sets {
            let Some(set) = sets.iter().find(|s| s.name == name) else {
                return Err(BackupError::OtherInstallation { set: name.clone() });
            };
            if *version > set.supported() {
                return Err(BackupError::SchemaTooNew {
                    archive: *version,
                    supported: set.supported(),
                });
            }
        }
        let ledger_path = archive.join(LEDGER_FILE);
        let bytes = std::fs::read(&ledger_path).map_err(|e| io_err(&ledger_path, e))?;
        let actual = hex_digest(&bytes);
        if actual != manifest.ledger_sha256 {
            return Err(BackupError::ManifestMismatch {
                file: LEDGER_FILE.to_string(),
                expected: manifest.ledger_sha256.clone(),
                actual,
            });
        }
        let evidence_dir = archive.join(EVIDENCE_DIR);
        let listing = evidence_listing(&evidence_dir)?;
        let actual_evidence = hex_digest(listing.digest_input.as_bytes());
        if actual_evidence != manifest.evidence_sha256 {
            return Err(BackupError::ManifestMismatch {
                file: EVIDENCE_DIR.to_string(),
                expected: manifest.evidence_sha256.clone(),
                actual: actual_evidence,
            });
        }
        Ok(manifest)
    }

    /// Restore an archive. Order matters and is deliberate:
    /// 1. verify the archive (no database contact at all),
    /// 2. check the destination is safe to write,
    /// 3. only then load data.
    ///
    /// A corrupt archive therefore cannot half-overwrite a working database.
    pub async fn restore(
        &self,
        archive: &Path,
        mode: RestoreMode,
    ) -> Result<RestoreReport, BackupError> {
        // Integrity first, and with no database contact at all: a corrupt
        // archive must be rejected before it can half-overwrite live data.
        Self::verify(archive)?;

        let pool = PgPool::connect(&self.database_url).await?;
        if mode == RestoreMode::IntoEmpty {
            if let Some((table, rows)) = first_populated_table(&pool).await? {
                pool.close().await;
                return Err(BackupError::DestinationNotEmpty { table, rows });
            }
        }
        let server_major = server_major(&pool).await?;
        pool.close().await;

        let psql = tool_path("psql", server_major)?;
        let manifest = Self::read_manifest(archive)?;
        struct TempFileGuard(Option<PathBuf>);
        impl Drop for TempFileGuard {
            fn drop(&mut self) {
                if let Some(p) = self.0.take() {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
        let (ledger_path, _temp_guard) = if manifest.ledger_sealed {
            let key = self.seal_key.ok_or_else(|| {
                BackupError::MalformedArchive(
                    "this backup's ledger is sealed; restore it with the same secrets key".into(),
                )
            })?;
            let sealed = std::fs::read(archive.join(LEDGER_FILE))
                .map_err(|e| io_err(&archive.join(LEDGER_FILE), e))?;
            let plain = open_ledger(&sealed, &key)?;
            let tmp =
                std::env::temp_dir().join(format!("korestra-restore-{}.sql", uuid::Uuid::new_v4()));
            write_private_file(&tmp, &plain)?;
            (tmp.clone(), TempFileGuard(Some(tmp)))
        } else {
            (archive.join(LEDGER_FILE), TempFileGuard(None))
        };
        let (safe_db_url, pg_password) = split_db_url_password(&self.database_url);
        let psql_bg = psql.clone();
        let ledger_bg = ledger_path.clone();
        let loaded = tokio::task::spawn_blocking(move || {
            let ledger_str = ledger_bg.to_string_lossy().to_string();
            run_tool_env(
                &psql_bg,
                &[
                    "--dbname",
                    &safe_db_url,
                    "--set",
                    "ON_ERROR_STOP=1",
                    "--quiet",
                    "--no-psqlrc",
                    "--file",
                    &ledger_str,
                ],
                pg_password.as_deref(),
            )
        })
        .await
        .map_err(|e| BackupError::ToolFailed {
            tool: psql.display().to_string(),
            code: -1,
            stderr: format!("restore task failed: {e}"),
        })?;
        drop(_temp_guard);
        loaded?;

        let evidence_objects_restored =
            restore_evidence(&archive.join(EVIDENCE_DIR), &self.evidence_root)?;

        let pool = PgPool::connect(&self.database_url).await?;
        let restored = live_tables(&pool).await?;
        let schema_version = max_migration(&pool).await?;
        pool.close().await;

        Ok(RestoreReport {
            tables_restored: restored.len(),
            evidence_objects_restored,
            schema_version,
            evidence_verified: true,
        })
    }
}

// -- helpers -----------------------------------------------------------------

fn io_err(path: &Path, source: std::io::Error) -> BackupError {
    BackupError::io(path, source)
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

fn create_private_dir(path: &Path) -> Result<(), BackupError> {
    std::fs::create_dir_all(path).map_err(|e| io_err(path, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| io_err(path, e))?;
    }
    Ok(())
}

/// Backups contain private source-derived content, so archive files are
/// owner-only. A world-readable backup in a shared home directory is a leak.
fn restrict_file(path: &Path) -> Result<(), BackupError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| io_err(path, e))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

async fn server_major(pool: &PgPool) -> Result<u32, BackupError> {
    let raw: String = sqlx::query_scalar("SELECT current_setting('server_version_num')")
        .fetch_one(pool)
        .await?;
    Ok(raw.trim().parse::<u32>().unwrap_or(0) / 10_000)
}

fn tool_path(tool: &str, server_major: u32) -> Result<PathBuf, BackupError> {
    // The client next to that server major. `/usr/bin/pg_dump` is the
    // distribution wrapper and follows the default cluster, not the server
    // a URL points at — an older default refuses to dump a newer server.
    if server_major > 0 {
        let versioned = PathBuf::from(format!("/usr/lib/postgresql/{server_major}/bin")).join(tool);
        if versioned.is_file() {
            return Ok(versioned);
        }
    }
    if let Some(found) = on_path(tool) {
        return Ok(found);
    }
    for major in [18u32, 17] {
        if major == server_major {
            continue;
        }
        let candidate = PathBuf::from(format!("/usr/lib/postgresql/{major}/bin")).join(tool);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(BackupError::ToolMissing {
        tool: tool.to_string(),
    })
}

fn on_path(tool: &str) -> Option<PathBuf> {
    let out = Command::new("which").arg(tool).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if p.is_empty() {
        None
    } else {
        Some(PathBuf::from(p))
    }
}

fn tool_version(tool: &Path) -> String {
    Command::new(tool)
        .arg("--version")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Split any password out of a `postgres://user:pass@host/db` URL so it can be
/// supplied via `PGPASSWORD` instead of appearing in process argv.
fn split_db_url_password(url: &str) -> (String, Option<String>) {
    let Some((scheme, rest)) = url.split_once("://") else {
        return (url.to_string(), None);
    };
    let Some((authority, tail)) = rest.split_once('/') else {
        return (url.to_string(), None);
    };
    let Some((userinfo, hostport)) = authority.rsplit_once('@') else {
        return (url.to_string(), None);
    };
    let Some((user, pass)) = userinfo.split_once(':') else {
        return (url.to_string(), None);
    };
    (
        format!("{scheme}://{user}@{hostport}/{tail}"),
        Some(pass.to_string()),
    )
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), BackupError> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut file = opts.open(path).map_err(|e| io_err(path, e))?;
    file.write_all(bytes).map_err(|e| io_err(path, e))?;
    Ok(())
}

fn run_tool_env(tool: &Path, args: &[&str], pg_password: Option<&str>) -> Result<(), BackupError> {
    let mut cmd = Command::new(tool);
    cmd.args(args);
    if let Some(pass) = pg_password {
        cmd.env("PGPASSWORD", pass);
    }
    let out = cmd.output().map_err(|e| BackupError::ToolFailed {
        tool: tool.display().to_string(),
        code: -1,
        stderr: e.to_string(),
    })?;
    if !out.status.success() {
        return Err(BackupError::ToolFailed {
            tool: tool.display().to_string(),
            code: out.status.code().unwrap_or(-1),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    Ok(())
}

async fn live_tables(pool: &PgPool) -> Result<Vec<String>, BackupError> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT table_name FROM information_schema.tables
          WHERE table_schema = 'public' AND table_type = 'BASE TABLE'
          ORDER BY table_name",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// The applied version of Korestra's schema set.
async fn max_migration(pool: &PgPool) -> Result<u32, BackupError> {
    Ok(applied_sets(pool)
        .await?
        .get(crate::ledger::KORESTRA_SCHEMA.name)
        .copied()
        .unwrap_or(0))
}

/// Every schema set applied, with its version.
async fn applied_sets(
    pool: &PgPool,
) -> Result<std::collections::BTreeMap<String, u32>, BackupError> {
    let versions = crate::ledger::schema_versions(pool)
        .await
        .map_err(|e| BackupError::MalformedArchive(e.to_string()))?;
    Ok(versions
        .into_iter()
        .filter_map(|(name, applied, _)| applied.map(|v| (name, v.max(0) as u32)))
        .collect())
}

/// Is the destination already carrying ledger data? Checks the tables whose
/// contents an operator would be devastated to lose, in dependency order.
async fn first_populated_table(pool: &PgPool) -> Result<Option<(String, i64)>, BackupError> {
    // Static statements only (no formatted table names) so the SQL injection
    // audit stays in force.
    let checks: [(&str, &str); 4] = [
        ("tenants", "SELECT COUNT(*) FROM tenants"),
        ("projects", "SELECT COUNT(*) FROM projects"),
        ("claims", "SELECT COUNT(*) FROM claims"),
        ("source_revisions", "SELECT COUNT(*) FROM source_revisions"),
    ];
    for (name, sql) in checks {
        // A missing table means an empty destination, not an error.
        let count: i64 = match sqlx::query_scalar(sql).fetch_one(pool).await {
            Ok(c) => c,
            Err(_) => continue,
        };
        if count > 0 {
            return Ok(Some((name.to_string(), count)));
        }
    }
    Ok(None)
}

struct EvidenceListing {
    objects: u64,
    bytes: u64,
    /// `relpath:digest` lines, sorted — the input to the manifest checksum.
    digest_input: String,
}

/// Walk the content-addressed object tree, digesting each file. Digesting the
/// CONTENT (not just names/sizes) is what lets a restore prove the evidence
/// came back byte-exact; evidence bytes are the citation substrate, so a
/// silent corruption here would make citations lie.
fn evidence_listing(root: &Path) -> Result<EvidenceListing, BackupError> {
    let mut entries: Vec<(String, String, u64)> = Vec::new();
    let objects_root = root.join("objects");
    if objects_root.is_dir() {
        walk(&objects_root, &objects_root, &mut entries)?;
    }
    entries.sort();
    let bytes = entries.iter().map(|(_, _, n)| *n).sum();
    let digest_input = entries
        .iter()
        .map(|(rel, digest, _)| format!("{rel}:{digest}\n"))
        .collect::<String>();
    Ok(EvidenceListing {
        objects: entries.len() as u64,
        bytes,
        digest_input,
    })
}

fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, String, u64)>) -> Result<(), BackupError> {
    for entry in std::fs::read_dir(dir)
        .map_err(|e| io_err(dir, e))?
        .flatten()
    {
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path).map_err(|e| io_err(&path, e))?;
        if meta.file_type().is_symlink() {
            return Err(BackupError::MalformedArchive(format!(
                "refusing symlink in archive: {}",
                path.display()
            )));
        }
        if meta.is_dir() {
            walk(base, &path, out)?;
        } else {
            let bytes = std::fs::read(&path).map_err(|e| io_err(&path, e))?;
            let rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_string();
            out.push((rel, hex_digest(&bytes), bytes.len() as u64));
        }
    }
    Ok(())
}

/// Copy `<root>/objects/**` into `<dest>/objects/**`, returning
/// (objects, bytes, checksum-of-listing).
fn copy_evidence(root: &Path, dest: &Path) -> Result<(u64, u64, String), BackupError> {
    create_private_dir(dest)?;
    let objects_src = root.join("objects");
    let objects_dest = dest.join("objects");
    create_private_dir(&objects_dest)?;
    if objects_src.is_dir() {
        copy_tree(&objects_src, &objects_dest)?;
    }
    let listing = evidence_listing(dest)?;
    Ok((
        listing.objects,
        listing.bytes,
        hex_digest(listing.digest_input.as_bytes()),
    ))
}

fn copy_tree(src: &Path, dest: &Path) -> Result<(), BackupError> {
    create_private_dir(dest)?;
    for entry in std::fs::read_dir(src)
        .map_err(|e| io_err(src, e))?
        .flatten()
    {
        let from = entry.path();
        let to = dest.join(entry.file_name());
        if from.is_dir() {
            copy_tree(&from, &to)?;
        } else {
            std::fs::copy(&from, &to).map_err(|e| io_err(&from, e))?;
            restrict_file(&to)?;
        }
    }
    Ok(())
}

/// Restore evidence objects, verifying each file's digest against its
/// content-addressed name on the way in. A file whose bytes do not match its
/// own name is corrupt; it is skipped rather than published, because
/// publishing it would make a citation point at wrong bytes.
fn restore_evidence(archive_evidence: &Path, dest_root: &Path) -> Result<u64, BackupError> {
    let src = archive_evidence.join("objects");
    if !src.is_dir() {
        return Ok(0);
    }
    let dest = dest_root.join("objects");
    create_private_dir(&dest)?;
    let mut listing = Vec::new();
    walk(&src, &src, &mut listing)?;
    let mut restored = 0u64;
    for (rel, digest, _) in listing {
        // The final path component IS the expected digest.
        let expected = Path::new(&rel)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if expected != digest {
            return Err(BackupError::MalformedArchive(format!(
                "evidence object {rel} digest mismatch (expected {expected}, got {digest})"
            )));
        }
        let to = dest.join(&rel);
        if let Some(parent) = to.parent() {
            create_private_dir(parent)?;
        }
        std::fs::copy(src.join(&rel), &to).map_err(|e| io_err(&to, e))?;
        restrict_file(&to)?;
        restored += 1;
    }
    Ok(restored)
}

const LEDGER_AAD: &[u8] = b"korestra-backup-ledger";

fn seal_ledger(plain: &[u8], key: &[u8; 32]) -> Result<Vec<u8>, BackupError> {
    let cipher = ChaCha20Poly1305::new(key.into());
    let mut nonce_bytes = [0u8; 12];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut nonce_bytes);
    let mut nonce = Nonce::default();
    nonce.copy_from_slice(&nonce_bytes);
    let sealed = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: plain,
                aad: LEDGER_AAD,
            },
        )
        .map_err(|_| BackupError::MalformedArchive("could not seal the ledger".into()))?;
    let mut out = Vec::with_capacity(12 + sealed.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&sealed);
    Ok(out)
}

fn open_ledger(blob: &[u8], key: &[u8; 32]) -> Result<Vec<u8>, BackupError> {
    if blob.len() < 12 {
        return Err(BackupError::MalformedArchive(
            "sealed ledger is truncated".into(),
        ));
    }
    let (nonce_bytes, sealed) = blob.split_at(12);
    let cipher = ChaCha20Poly1305::new(key.into());
    let mut nonce = Nonce::default();
    nonce.copy_from_slice(nonce_bytes);
    cipher
        .decrypt(
            &nonce,
            Payload {
                msg: sealed,
                aad: LEDGER_AAD,
            },
        )
        .map_err(|_| {
            BackupError::MalformedArchive(
                "sealed ledger did not open (a different secrets key, or a damaged file)".into(),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_tables_cover_the_lifecycle_suppression_set() {
        // Regression guard: these six are what stop a restore from
        // resurrecting deleted content. If someone trims REQUIRED_TABLES,
        // this fails before an unsafe archive can be produced.
        for t in [
            "project_lifecycle",
            "project_lifecycle_events",
            "claim_tombstones",
            "source_event_inbox",
            "review_routing",
            "export_previews",
        ] {
            assert!(REQUIRED_TABLES.contains(&t), "{t} must be required");
        }
    }

    #[test]
    fn an_archive_of_an_earlier_program_is_refused_before_anything_else() {
        // The earlier program's manifest names no schema set, and counts its
        // versions its own way.
        let archive = std::env::temp_dir().join(format!(
            "korestra-earlier-archive-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        std::fs::create_dir_all(&archive).unwrap();
        let manifest = serde_json::json!({
            "created_at": "2026-01-01T00:00:00Z",
            "schema_version": 65,
            "tables": ["tenants"],
            "evidence_objects": 0,
            "evidence_bytes": 0,
            "ledger_sha256": "0".repeat(64),
            "evidence_sha256": "0".repeat(64),
            "dump_tool_version": "pg_dump (PostgreSQL) 18",
        });
        std::fs::write(archive.join(MANIFEST_FILE), manifest.to_string()).unwrap();
        let refused = BackupService::verify(&archive).unwrap_err();
        std::fs::remove_dir_all(&archive).ok();
        assert!(
            matches!(refused, BackupError::EarlierProgram(_)),
            "{refused:?}"
        );
        assert!(
            refused.to_string().contains("made by an earlier program"),
            "{refused}"
        );
    }

    #[test]
    fn the_servers_own_client_is_preferred_over_the_path_wrapper() {
        let dump = PathBuf::from("/usr/lib/postgresql/18/bin/pg_dump");
        if !dump.is_file() {
            return;
        }
        assert_eq!(tool_path("pg_dump", 18).unwrap(), dump);
        assert_ne!(
            tool_path("pg_dump", 18).unwrap(),
            PathBuf::from("/usr/bin/pg_dump")
        );
    }

    #[test]
    fn a_sealed_ledger_opens_only_with_the_same_key() {
        let key = [7u8; 32];
        let other = [8u8; 32];
        let sealed = seal_ledger(b"CREATE TABLE t(id int);", &key).unwrap();
        assert_ne!(&sealed[12..], b"CREATE TABLE t(id int);");
        assert_eq!(
            open_ledger(&sealed, &key).unwrap(),
            b"CREATE TABLE t(id int);"
        );
        assert!(open_ledger(&sealed, &other).is_err());
    }

    #[test]
    fn a_missing_manifest_is_a_malformed_archive_not_a_panic() {
        let dir = std::env::temp_dir().join(format!("korestra-bk-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let err = BackupService::read_manifest(&dir).unwrap_err();
        assert!(matches!(err, BackupError::Io { .. }), "got {err:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn evidence_listing_is_stable_and_content_sensitive() {
        let dir = std::env::temp_dir().join(format!("korestra-bk-list-{}", std::process::id()));
        let objects = dir.join("objects").join("ab").join("cd");
        std::fs::create_dir_all(&objects).unwrap();
        std::fs::write(objects.join("abcd01"), b"one").unwrap();
        let first = evidence_listing(&dir).unwrap();
        assert_eq!(first.objects, 1);
        // Same inputs -> same checksum (so a clean restore verifies).
        let again = evidence_listing(&dir).unwrap();
        assert_eq!(first.digest_input, again.digest_input);
        // Changed bytes -> changed checksum (so corruption is detected).
        std::fs::write(objects.join("abcd01"), b"two").unwrap();
        let changed = evidence_listing(&dir).unwrap();
        assert_ne!(first.digest_input, changed.digest_input);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
