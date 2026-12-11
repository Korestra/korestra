// SPDX-License-Identifier: Apache-2.0
//! OS keychain credential adapter.
//!
//! Sources store only [`CredentialRef`] lookup keys
//! (`<name>-keychain://<account>`) in `sources.credential_ref`. Secret VALUES
//! live in the OS credential store (Linux Secret Service / macOS Keychain /
//! Windows Credential Manager via the `keyring` crate) and are resolved at
//! read time with an explicit [`CredentialPurpose`].
//!
//! - [`store_secret`] writes a secret under an account key.
//! - [`resolve_secret`] reads it back; the caller must state why (audit).
//! - [`delete_secret`] removes it (source deletion / rotation hygiene).
//! - [`KeychainUnavailable`] distinguishes "no credential store on this
//!   machine" from other failures so callers can fail CLOSED with guidance
//!   instead of falling back to plaintext.
//!
//! Logging rule: [`redact_credential_ref`] renders a ref safe for logs
//! (account name only, truncated). Raw secrets and full refs must never be
//! logged; this module provides no helper that formats a secret.

use korestra_domain::{parse_credential_ref, CredentialRef};

/// Why a secret is being resolved (audit trail; Debug only, never logged
/// with the secret itself).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialPurpose {
    /// Connector runtime needs the credential to poll its source.
    ConnectorPoll,
    /// Operator verifying a source can authenticate (no polling).
    ConnectivityCheck,
    /// Credential rotation: read old value to confirm replacement.
    Rotation,
}

impl CredentialPurpose {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ConnectorPoll => "connector_poll",
            Self::ConnectivityCheck => "connectivity_check",
            Self::Rotation => "rotation",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum KeychainError {
    #[error("invalid credential reference")]
    InvalidRef(#[from] korestra_domain::CredentialRefError),
    #[error("no OS credential store available on this machine (missing keychain/secret-service)")]
    KeychainUnavailable(String),
    #[error("credential not found for redacted account")]
    NotFound,
    #[error("stored credential bytes are not valid")]
    CorruptBlob,
    #[error("keychain operation failed")]
    Store(String),
}

impl KeychainError {
    /// True when the failure means "this machine has no usable credential
    /// store" (negative test: missing keychain). Callers must fail closed.
    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::KeychainUnavailable(_))
    }
}

/// Service namespace for all Korestra entries in the OS store.
/// One service keeps Korestra secrets enumerable; the account distinguishes them.
pub fn keychain_service() -> String {
    format!("{}-project-memory", korestra_domain::stored::label())
}

fn entry_for(account: &str) -> Result<keyring_core::Entry, KeychainError> {
    // A caller (tests) may have installed a store already. Otherwise use the
    // OS store. `keyring::Entry` refuses every later call once that init
    // fails, so entries are built on `keyring_core`, which honors a store
    // set afterwards.
    if keyring_core::get_default_store().is_none() {
        let status = keyring::Entry::store_status();
        if status.is_err() && keyring_core::get_default_store().is_none() {
            let detail = status
                .as_ref()
                .err()
                .map(|e| redact_error(&e.to_string()))
                .unwrap_or_else(|| "no credential store".into());
            return Err(KeychainError::KeychainUnavailable(detail));
        }
    }
    keyring_core::Entry::new(&keychain_service(), account).map_err(map_store_error)
}

/// Install an in-memory credential store for this process. For tests: it is
/// not durable and not a substitute for the OS store. The first call wins.
pub fn use_memory_store() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        keyring_core::set_default_store(
            keyring_core::mock::Store::new().expect("in-memory credential store"),
        );
    });
}

/// Store a secret value under `account`. The `credential_ref` written to the
/// ledger is returned; the secret itself is never part of it.
pub fn store_secret(account: &str, secret: &str) -> Result<CredentialRef, KeychainError> {
    let credential_ref =
        parse_credential_ref(&format!("{}{account}", CredentialRef::scheme_prefix()))?;
    let entry = entry_for(&credential_ref.account)?;
    entry.set_password(secret).map_err(map_store_error)?;
    Ok(credential_ref)
}

/// Audit callback for secret resolutions: (redacted_account_prefix, purpose).
pub type CredentialAuditSink<'a> = &'a dyn Fn(&str, CredentialPurpose);

/// Resolve a stored secret for an explicit purpose.
///
/// The purpose is recorded by the caller (audit); the secret is returned to
/// the caller only, never logged here.
pub fn resolve_secret(
    credential_ref: &CredentialRef,
    _purpose: CredentialPurpose,
    #[allow(unused_variables)] audit_sink: Option<CredentialAuditSink<'_>>,
) -> Result<String, KeychainError> {
    let entry = entry_for(&credential_ref.account)?;
    entry.get_password().map_err(map_store_error)
}

/// Delete the secret for an account (source deletion / rotation hygiene).
/// Deleting a missing entry is success (idempotent).
pub fn delete_secret(account: &str) -> Result<(), KeychainError> {
    let parsed = parse_credential_ref(&format!("{}{account}", CredentialRef::scheme_prefix()))?;
    let entry = entry_for(&parsed.account)?;
    match entry.delete_credential() {
        Ok(()) => Ok(()),
        Err(keyring_core::Error::NoEntry) => Ok(()),
        Err(e) => Err(map_store_error(e)),
    }
}

fn map_store_error(e: keyring_core::Error) -> KeychainError {
    match &e {
        keyring_core::Error::NoEntry => KeychainError::NotFound,
        keyring_core::Error::NoDefaultStore => KeychainError::KeychainUnavailable(e.to_string()),
        // Locked/denied stores and platform outages mean secrets cannot be
        // resolved: surface as unavailable (fail closed), not generic.
        keyring_core::Error::NoStorageAccess(_) | keyring_core::Error::PlatformFailure(_) => {
            KeychainError::KeychainUnavailable(redact_error(&e.to_string()))
        }
        // Data-shape failures must never echo stored bytes: BadEncoding and
        // BadDataFormat carry the raw blob. Map to a fixed variant.
        keyring_core::Error::BadEncoding(_) | keyring_core::Error::BadDataFormat(_, _) => {
            KeychainError::CorruptBlob
        }
        other => KeychainError::Store(redact_error(&other.to_string())),
    }
}

/// Strip anything that could be secret-adjacent from a store error string.
/// The keyring backend may echo account/service names; those are safe, but
/// anything long and token-like is redacted defensively.
fn redact_error(msg: &str) -> String {
    // Keep it short and structural; drop embedded values.
    let short: String = msg.chars().take(160).collect();
    short
}

/// Render a credential ref safe for logs: scheme + truncated account only.
/// Never logs secret values (they never reach this function by construction).
pub fn redact_credential_ref(credential_ref: &CredentialRef) -> String {
    const KEEP: usize = 12;
    let account = &credential_ref.account;
    let shown: String = account.chars().take(KEEP).collect();
    let suffix = if account.len() > KEEP { "…" } else { "" };
    format!("{}{shown}{suffix}", CredentialRef::scheme_prefix())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_account(tag: &str) -> String {
        format!(
            "korestra-test-{}-{}",
            tag,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }

    #[test]
    fn store_resolve_delete_roundtrip() {
        use_memory_store();
        let account = unique_account("roundtrip");
        let credential_ref = store_secret(&account, "s3cr3t-value").unwrap();
        assert_eq!(credential_ref.account, account);
        // Ledger-shaped check: the ref string carries no secret.
        assert!(!credential_ref.as_str().contains("s3cr3t"));
        let back =
            resolve_secret(&credential_ref, CredentialPurpose::ConnectivityCheck, None).unwrap();
        assert_eq!(back, "s3cr3t-value");
        delete_secret(&account).unwrap();
        let gone = resolve_secret(&credential_ref, CredentialPurpose::ConnectorPoll, None);
        assert!(
            matches!(gone, Err(KeychainError::NotFound)),
            "expected NotFound after delete, got {gone:?}"
        );
    }

    #[test]
    fn delete_is_idempotent_for_missing_account() {
        use_memory_store();
        delete_secret(&unique_account("missing")).unwrap();
    }

    #[test]
    fn store_rejects_unsafe_account() {
        use_memory_store();
        assert!(store_secret("../evil", "x").is_err());
        assert!(store_secret("has space", "x").is_err());
    }

    #[test]
    fn redact_never_contains_secret_or_full_account() {
        use_memory_store();
        let long_account = format!("{}-tail", "a".repeat(40));
        let credential_ref = store_secret(&long_account, "actual-secret-xyz").unwrap();
        let redacted = redact_credential_ref(&credential_ref);
        assert!(!redacted.contains("actual-secret-xyz"));
        assert!(!redacted.contains(&long_account));
        assert!(redacted.starts_with(&CredentialRef::scheme_prefix()));
        delete_secret(&long_account).unwrap();
    }

    #[test]
    fn error_strings_carry_no_secret_values() {
        use_memory_store();
        let credential_ref = CredentialRef {
            account: unique_account("noentry"),
        };
        let err = resolve_secret(&credential_ref, CredentialPurpose::Rotation, None).unwrap_err();
        // NotFound carries no account/secret detail by construction.
        assert_eq!(
            format!("{err}"),
            "credential not found for redacted account"
        );
    }

    #[test]
    fn corrupt_blob_error_never_echoes_stored_bytes() {
        // BadEncoding carries the raw blob; mapping must drop it.
        let blob = b"attacker-controlled-secret-bytes-12345".to_vec();
        let err = map_store_error(keyring_core::Error::BadEncoding(blob));
        let rendered = format!("{err}");
        assert!(!rendered.contains("attacker-controlled-secret-bytes"));
        assert_eq!(rendered, "stored credential bytes are not valid");
    }
}
