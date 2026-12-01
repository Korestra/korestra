// SPDX-License-Identifier: Apache-2.0
//! Local maintenance surface — backup, restore drill, service
//! integration status and upgrade readiness.
//!
//! Why these are API routes and not only CLI commands: the acceptance
//! criteria are about what an OWNER can rely on ("upgrade preserves
//! history", "uninstall does not silently erase data"). An owner who can only
//! verify recovery by reading a terminal will not verify it. So the UI gets a
//! server-computed view, and every number in it comes from the same services
//! the CLI uses.
//!
//! Safety rules encoded here:
//!
//! - **Restore is not exposed as a live API mutation.** A loopback HTTP
//!   request must not be able to overwrite the canonical ledger; that is an
//!   operator action with the service stopped. The route therefore VERIFIES
//!   an archive (read-only) and reports what a restore would do. The actual
//!   restore is `korestra restore`, deliberately CLI-only.
//!
//! - **No paths outside the data dir.** Archive paths are resolved under the
//!   configured backup root, so a crafted request cannot read or write
//!   arbitrary filesystem locations through the local service.
//!
//! - **No credentials in responses.** The database URL is never echoed; only
//!   whether one is configured.

use std::path::{Path, PathBuf};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::caller::Caller;
use crate::osintegration;
use crate::AppState;

/// Local install paths and connection settings needed by maintenance
/// operations. Carried in `AppState` so handlers never read process
/// environment directly (which would make them untestable and would let a
/// stray env var change behavior at runtime).
#[derive(Clone, Debug, Default)]
pub struct MaintenanceConfig {
    /// Private data dir (identity, session, evidence, service env file).
    pub data_dir: Option<PathBuf>,
    /// Ledger URL. Never serialized into a response.
    pub database_url: Option<String>,
    /// The loopback port this server answers on: a startup unit previewed
    /// here starts Korestra on it.
    pub port: Option<u16>,
}

impl MaintenanceConfig {
    /// Backups live under the data dir so they inherit its 0700 permissions.
    /// A backup written to a shared location would be a private-content leak.
    pub fn backup_root(&self) -> Option<PathBuf> {
        self.data_dir.as_ref().map(|d| d.join("backups"))
    }
}

type ApiError = (StatusCode, Json<serde_json::Value>);

fn unavailable(detail: &str) -> ApiError {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": "maintenance_unavailable", "detail": detail})),
    )
}

fn bad_request(detail: String) -> ApiError {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": "invalid_request", "detail": detail})),
    )
}

/// Resolve a caller-supplied archive name to a path INSIDE the backup root.
/// Rejects absolute paths and any `..` traversal: a loopback request must not
/// be able to point the service at arbitrary filesystem locations.
fn resolve_archive(root: &Path, name: &str) -> Result<PathBuf, ApiError> {
    let candidate = Path::new(name);
    if candidate.is_absolute() {
        return Err(bad_request(
            "archive must be a name inside the backup directory, not an absolute path".into(),
        ));
    }
    if candidate
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(bad_request("archive path may not contain '..'".into()));
    }
    let joined = root.join(candidate);
    // Defence in depth: after joining, the result must still be under root.
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let canonical = joined.canonicalize().unwrap_or_else(|_| joined.clone());
    if !canonical.starts_with(&canonical_root) {
        return Err(bad_request(
            "archive path escapes the backup directory".into(),
        ));
    }
    Ok(joined)
}

/// GET /api/v1/maintenance/status
///
/// One server-computed view of recovery readiness: is a ledger configured, is
/// an OS service integration installed, when was the last backup, and is the
/// schema at the version this build expects.
pub async fn status(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<impl IntoResponse, ApiError> {
    state
        .authorize(&caller, None, korestra_domain::authz::Action::Operate)
        .await?;
    let cfg = &state.maintenance;
    let manager = osintegration::detect();
    let home = korestra_domain::environment::var("HOME")
        .ok()
        .map(PathBuf::from);
    let unit = home
        .as_deref()
        .and_then(|h| osintegration::unit_path(&manager, h));
    let service_installed = unit.as_deref().map(|p| p.exists()).unwrap_or(false);

    // Backups: list archives with their manifests. A manifest that fails to
    // parse is reported as unreadable rather than omitted — a silently
    // skipped archive would look like "no backups", which is the opposite of
    // the truth an operator needs.
    let mut backups = Vec::new();
    if let Some(root) = cfg.backup_root() {
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                match korestra_storage::BackupService::read_manifest(&path) {
                    Ok(m) => backups.push(json!({
                        "name": name,
                        "created_at": m.created_at,
                        "schema_version": m.schema_version,
                        "tables": m.tables.len(),
                        "evidence_objects": m.evidence_objects,
                        "evidence_bytes": m.evidence_bytes,
                        "readable": true,
                    })),
                    Err(e) => backups.push(json!({
                        "name": name,
                        "readable": false,
                        "problem": e.to_string(),
                    })),
                }
            }
        }
    }
    backups.sort_by(|a, b| {
        b["created_at"]
            .as_str()
            .unwrap_or("")
            .cmp(a["created_at"].as_str().unwrap_or(""))
    });

    // Where each schema set stands; the number shown is Korestra's own set.
    let versions = match &state.pg {
        Some(pool) => korestra_storage::ledger::schema_versions(pool)
            .await
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let schema_version = versions
        .iter()
        .find(|(name, _, _)| name == korestra_storage::ledger::KORESTRA_SCHEMA.name)
        .and_then(|(_, applied, _)| *applied)
        .unwrap_or(0);
    let upgrade_needed = versions
        .iter()
        .any(|(_, applied, supported)| applied.unwrap_or(0) < *supported as i32);

    Ok((
        StatusCode::OK,
        Json(json!({
            // Never the URL itself.
            "ledger_configured": cfg.database_url.is_some(),
            "schema_version": schema_version,
            "supported_schema_version": korestra_storage::SUPPORTED_SCHEMA_VERSION,
            "upgrade_needed": upgrade_needed,
            "data_dir": cfg.data_dir.as_ref().map(|d| d.display().to_string()),
            "backup_root": cfg.backup_root().map(|d| d.display().to_string()),
            "backups": backups,
            "service": {
                "manager": manager.label(),
                "installed": service_installed,
                "unit_path": unit.map(|p| p.display().to_string()),
                // Starts Korestra where it runs now.
                "install_command": format!("{} service install --port {}", crate::program(), cfg.port.unwrap_or(8787)),
            },
            "restore_note": format!("restore is an operator action with the service stopped: `{} restore --archive <name>`", crate::program()),
        })),
    ))
}

/// POST /api/v1/maintenance/backup
///
/// Runs a real backup. Safe as an API mutation because it only READS the
/// ledger and writes a new archive directory; it cannot destroy data.
pub async fn create_backup(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<impl IntoResponse, ApiError> {
    state
        .authorize(&caller, None, korestra_domain::authz::Action::Operate)
        .await?;
    let cfg = &state.maintenance;
    let (Some(url), Some(root)) = (cfg.database_url.clone(), cfg.backup_root()) else {
        return Err(unavailable(
            "no ledger database or data directory configured; nothing to back up",
        ));
    };
    let evidence_root = state.evidence.root().to_path_buf();
    std::fs::create_dir_all(&root).map_err(|e| unavailable(&e.to_string()))?;

    let svc = korestra_storage::BackupService::new(url, evidence_root);
    let manifest = svc.backup(&root).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "backup_failed", "detail": e.to_string()})),
        )
    })?;

    let name = manifest
        .archive_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "name": name,
            "created_at": manifest.created_at,
            "schema_version": manifest.schema_version,
            "tables": manifest.tables.len(),
            "evidence_objects": manifest.evidence_objects,
            "evidence_bytes": manifest.evidence_bytes,
            "note": format!("archive verified by checksum; restore with `{} restore` while the service is stopped", crate::program()),
        })),
    ))
}

#[derive(Debug, Deserialize)]
pub struct VerifyRequest {
    /// Archive directory name inside the backup root.
    pub archive: String,
}

/// POST /api/v1/maintenance/backups/verify
///
/// Read-only restore drill: verifies checksums and reports what a restore
/// would bring back. Deliberately does NOT restore — see module docs.
pub async fn verify_backup(
    State(state): State<AppState>,
    caller: Caller,
    Json(req): Json<VerifyRequest>,
) -> Result<impl IntoResponse, ApiError> {
    state
        .authorize(&caller, None, korestra_domain::authz::Action::Operate)
        .await?;
    let Some(root) = state.maintenance.backup_root() else {
        return Err(unavailable("no data directory configured"));
    };
    let path = resolve_archive(&root, &req.archive)?;

    match korestra_storage::BackupService::verify(&path) {
        Ok(m) => {
            // The lifecycle/tombstone set is what stops a restore from
            // resurrecting deleted content, so it is called out by name.
            let suppression_tables_present = ["project_lifecycle", "claim_tombstones"]
                .iter()
                .all(|t| m.tables.iter().any(|x| x == t));
            Ok((
                StatusCode::OK,
                Json(json!({
                    "verified": true,
                    "archive": req.archive,
                    "schema_version": m.schema_version,
                    "tables": m.tables,
                    "evidence_objects": m.evidence_objects,
                    "suppression_tables_present": suppression_tables_present,
                    "note": "verification is read-only; nothing was restored",
                })),
            ))
        }
        Err(e) => Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "verified": false,
                "archive": req.archive,
                "problem": e.to_string(),
                "note": "this archive must NOT be used for recovery",
            })),
        )),
    }
}

/// POST /api/v1/maintenance/service/preview
///
/// Returns the unit/plist text that WOULD be installed, plus the activation
/// commands. Preview only: installing an OS service is an operator action
/// performed by `korestra service install`, not something a page can do silently.
pub async fn service_preview(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<impl IntoResponse, ApiError> {
    state
        .authorize(&caller, None, korestra_domain::authz::Action::Operate)
        .await?;
    let cfg = &state.maintenance;
    let Some(data_dir) = cfg.data_dir.clone() else {
        return Err(unavailable("no data directory configured"));
    };
    let manager = osintegration::detect();
    let spec = osintegration::ServiceSpec {
        exec: std::env::current_exe().unwrap_or_else(|_| PathBuf::from(crate::program())),
        data_dir,
        port: cfg.port.unwrap_or(8787),
        database_url: cfg.database_url.clone(),
        web_dist: korestra_domain::environment::var("KORESTRA_WEB_DIST")
            .ok()
            .map(PathBuf::from),
    };
    let text = osintegration::unit_text(&manager, &spec);
    Ok((
        StatusCode::OK,
        Json(json!({
            "manager": manager.label(),
            "supported": text.is_some(),
            "unit_text": text,
            "install_command": format!("{} service install --port {}", crate::program(), spec.port),
            "note": "preview only; no service was installed or started",
        })),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_paths_cannot_escape_the_backup_root() {
        let root = std::env::temp_dir().join(format!("korestra-maint-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        // Traversal and absolute paths are refused: a loopback request must
        // not be able to make the service read arbitrary files.
        assert!(resolve_archive(&root, "../../etc/passwd").is_err());
        assert!(resolve_archive(&root, "/etc/passwd").is_err());
        assert!(resolve_archive(&root, "korestra-backup-20260919T101010Z").is_ok());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn backups_live_inside_the_private_data_dir() {
        // A backup outside the 0700 data dir would be a content leak.
        let cfg = MaintenanceConfig {
            data_dir: Some(PathBuf::from("/home/user/.korestra-data")),
            database_url: Some("postgres://u:p@localhost/db".into()),
            port: None,
        };
        assert_eq!(
            cfg.backup_root().unwrap(),
            PathBuf::from("/home/user/.korestra-data/backups")
        );
    }
}
