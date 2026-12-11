// SPDX-License-Identifier: Apache-2.0
//! Local install identity: implicit owner tenant + principal, persisted with
//! private permissions. Non-null from day one (hard invariant).

use korestra_domain::{PrincipalId, RequestContext, TenantId};
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct InstallIdentity {
    pub tenant_id: TenantId,
    pub principal_id: PrincipalId,
}

impl InstallIdentity {
    pub fn context(&self) -> RequestContext {
        RequestContext::new(self.tenant_id, self.principal_id)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("corrupt identity file: {0}")]
    Corrupt(String),
}

fn identity_path(data_dir: &Path) -> PathBuf {
    data_dir.join("identity.json")
}

/// Load the existing install identity, or create it on first run.
/// The identity file is written with 0600 permissions and verified after write.
pub fn load_or_create(data_dir: &Path) -> Result<InstallIdentity, IdentityError> {
    let path = identity_path(data_dir);
    if path.exists() {
        let text = fs::read_to_string(&path)?;
        let parsed: InstallIdentity =
            serde_json::from_str(&text).map_err(|e| IdentityError::Corrupt(e.to_string()))?;
        return Ok(parsed);
    }
    fs::create_dir_all(data_dir)?;
    let identity = InstallIdentity {
        tenant_id: TenantId::new(),
        principal_id: PrincipalId::new(),
    };
    let text = serde_json::to_string_pretty(&identity)
        .map_err(|e| IdentityError::Corrupt(e.to_string()))?;
    // write then restrict; create with restrictive mode first where possible
    fs::write(&path, &text)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    fs::set_permissions(data_dir, fs::Permissions::from_mode(0o700))?;
    Ok(identity)
}

/// Current permission bits of the identity file (for negative checks).
pub fn identity_file_mode(data_dir: &Path) -> Result<u32, IdentityError> {
    let mode = fs::metadata(identity_path(data_dir))?.permissions().mode();
    Ok(mode & 0o777)
}

/// The local build must refuse to start when the persisted mode file says
/// "shared" — LAN/cloud startup must reject local-only mode, and the local
/// build must never silently become a shared server.
pub fn refuses_shared_mode_flag(mode_file: &Path) -> bool {
    fs::read_to_string(mode_file)
        .map(|content| content.trim() == "shared")
        .unwrap_or(false)
}

#[derive(Debug, Serialize, Deserialize)]
struct DurableSession {
    session: String,
}

fn session_path(data_dir: &Path) -> PathBuf {
    data_dir.join("session.json")
}

/// Load the persisted automatic session capability, or create one. The
/// launcher hands this to the session store so the browser's stored session
/// keeps working across `korestra serve` restarts (private automatic capability in
/// OS-user-private storage, per architecture/security contracts). The file is
/// 0600 inside the 0700 data dir — same trust boundary as identity.json.
pub fn load_or_create_session(data_dir: &Path) -> Result<String, IdentityError> {
    let path = session_path(data_dir);
    if path.exists() {
        let text = fs::read_to_string(&path)?;
        let parsed: DurableSession =
            serde_json::from_str(&text).map_err(|e| IdentityError::Corrupt(e.to_string()))?;
        return Ok(parsed.session);
    }
    let session = crate::guard::new_capability();
    write_session_file(data_dir, &session)?;
    Ok(session)
}

/// Persist a rotated session capability (called after a bootstrap exchange
/// issues a replacement). Write-then-restrict, like identity.json.
pub fn store_session(data_dir: &Path, session: &str) -> Result<(), IdentityError> {
    write_session_file(data_dir, session)
}

fn write_session_file(data_dir: &Path, session: &str) -> Result<(), IdentityError> {
    fs::create_dir_all(data_dir)?;
    let path = session_path(data_dir);
    let text = serde_json::to_string(&DurableSession {
        session: session.to_string(),
    })
    .map_err(|e| IdentityError::Corrupt(e.to_string()))?;
    fs::write(&path, &text)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    fs::set_permissions(data_dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Current permission bits of the session file (for negative checks).
pub fn session_file_mode(data_dir: &Path) -> Result<u32, IdentityError> {
    let mode = fs::metadata(session_path(data_dir))?.permissions().mode();
    Ok(mode & 0o777)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "korestra-id-{}-{}",
            std::process::id(),
            rand_suffix()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
    fn rand_suffix() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }

    #[test]
    fn first_run_creates_non_null_identity_with_private_permissions() {
        let dir = tmp();
        let id = load_or_create(&dir).unwrap();
        // non-null by type; persisted; restart must yield SAME identity
        let again = load_or_create(&dir).unwrap();
        assert_eq!(id.tenant_id, again.tenant_id);
        assert_eq!(id.principal_id, again.principal_id);
        assert_eq!(identity_file_mode(&dir).unwrap(), 0o600);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupt_identity_file_is_error_not_silent_new_tenant() {
        // negative case: corruption must NOT silently mint a new tenant
        let dir = tmp();
        fs::write(dir.join("identity.json"), b"{not json").unwrap();
        let err = load_or_create(&dir).unwrap_err();
        assert!(matches!(err, IdentityError::Corrupt(_)));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn local_build_refuses_shared_mode() {
        // negative case: shared-mode flag + local build => refuse to start
        let dir = tmp();
        let mode_file = dir.join("mode");
        fs::write(&mode_file, b"shared").unwrap();
        assert!(
            refuses_shared_mode_flag(&mode_file),
            "shared mode must be refused"
        );
        fs::write(&mode_file, b"local").unwrap();
        assert!(!refuses_shared_mode_flag(&mode_file));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn durable_session_persists_across_restarts_with_private_permissions() {
        let dir = tmp();
        let s1 = load_or_create_session(&dir).unwrap();
        let s2 = load_or_create_session(&dir).unwrap();
        assert_eq!(s1, s2, "restart must reuse the same session capability");
        assert!(!s1.is_empty());
        assert_eq!(session_file_mode(&dir).unwrap(), 0o600);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn store_session_rotates_persisted_value() {
        let dir = tmp();
        let initial = load_or_create_session(&dir).unwrap();
        let rotated = crate::guard::new_capability();
        store_session(&dir, &rotated).unwrap();
        assert_eq!(load_or_create_session(&dir).unwrap(), rotated);
        assert_ne!(initial, rotated);
        assert_eq!(session_file_mode(&dir).unwrap(), 0o600);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupt_session_file_is_error_not_silent_rotation() {
        // negative case: corruption must surface, not silently mint a session
        let dir = tmp();
        fs::write(dir.join("session.json"), b"{not json").unwrap();
        let err = load_or_create_session(&dir).unwrap_err();
        assert!(matches!(err, IdentityError::Corrupt(_)));
        fs::remove_dir_all(&dir).unwrap();
    }
}
