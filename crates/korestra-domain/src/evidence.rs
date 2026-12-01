// SPDX-License-Identifier: Apache-2.0
//! Evidence object references and credential references.
//!
//! Domain crate depends on NO HTTP framework, NO database driver and NO
//! provider SDK. This module is pure parsing/validation only: it defines the
//! string shapes stored in `sources.credential_ref` and
//! `source_revisions.object_ref` and rejects anything that could leak a
//! secret value or escape the evidence root.
//!
//! Format contracts:
//! - `EvidenceObjectRef`: `<label>-obj://sha256/<64 lowercase hex>` — a
//!   content-addressed locator. The hex part MUST equal the SHA-256 of the
//!   stored bytes. No paths, no traversal, no second scheme.
//! - `CredentialRef`: `<label>-keychain://<account>` where `<account>` is
//!   `[A-Za-z0-9][A-Za-z0-9._:-]{0,127}` — a keychain lookup key only.
//!   Secret VALUES are never valid here.

use std::fmt;
use std::str::FromStr;

/// Content-addressed evidence object locator: `<label>-obj://sha256/<hex>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EvidenceObjectRef {
    /// Lowercase hex SHA-256 of the stored bytes.
    pub sha256_hex: String,
}

impl EvidenceObjectRef {
    /// `<label>-obj://sha256/`, with this installation's stored-format label.
    pub fn scheme_prefix() -> String {
        format!("{}-obj://sha256/", crate::stored::label())
    }

    pub fn new(sha256_hex: &str) -> Result<Self, ObjectRefError> {
        parse_object_ref(&format!("{}{}", Self::scheme_prefix(), sha256_hex))
    }

    pub fn as_str(&self) -> String {
        format!("{}{}", Self::scheme_prefix(), self.sha256_hex)
    }
}

impl fmt::Display for EvidenceObjectRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", Self::scheme_prefix(), self.sha256_hex)
    }
}

impl FromStr for EvidenceObjectRef {
    type Err = ObjectRefError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_object_ref(s)
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ObjectRefError {
    #[error("object ref must start with '{scheme}', got redacted ref", scheme = EvidenceObjectRef::scheme_prefix())]
    BadScheme,
    #[error("object ref hash must be 64 lowercase hex chars (sha256)")]
    BadHash,
    #[error("object ref must not contain path separators or traversal")]
    Traversal,
}

/// Parse and validate an evidence object reference string.
///
/// Never includes the offending value in the error (it may be attacker
/// controlled); errors describe the shape violation only.
pub fn parse_object_ref(s: &str) -> Result<EvidenceObjectRef, ObjectRefError> {
    let Some(hex) = s.strip_prefix(EvidenceObjectRef::scheme_prefix().as_str()) else {
        return Err(ObjectRefError::BadScheme);
    };
    // Reject anything beyond exactly 64 hex chars: no `/`, no `.`, no query.
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        || hex.contains('/')
        || hex.contains('.')
        || hex.contains('\\')
    {
        // Distinguish traversal attempts for the negative test without echoing input.
        if s.contains("..")
            || s.contains('/') && s.len() > EvidenceObjectRef::scheme_prefix().len() + 64
            || s.contains('\\')
        {
            return Err(ObjectRefError::Traversal);
        }
        return Err(ObjectRefError::BadHash);
    }
    Ok(EvidenceObjectRef {
        sha256_hex: hex.to_string(),
    })
}

/// Keychain lookup key only: `<label>-keychain://<account>`. Never a secret value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CredentialRef {
    /// Keychain account name (lookup key, not the secret).
    pub account: String,
}

impl CredentialRef {
    /// `<label>-keychain://`, with this installation's stored-format label.
    pub fn scheme_prefix() -> String {
        format!("{}-keychain://", crate::stored::label())
    }

    pub fn as_str(&self) -> String {
        format!("{}{}", Self::scheme_prefix(), self.account)
    }
}

impl fmt::Display for CredentialRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", Self::scheme_prefix(), self.account)
    }
}

impl FromStr for CredentialRef {
    type Err = CredentialRefError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_credential_ref(s)
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CredentialRefError {
    #[error("credential ref must start with '{scheme}'", scheme = CredentialRef::scheme_prefix())]
    BadScheme,
    #[error("credential ref account is empty or uses disallowed characters")]
    BadAccount,
    #[error("credential ref must not contain path separators, whitespace or secret-like content")]
    UnsafeAccount,
}

/// Parse and validate a credential reference string.
///
/// Rejects anything that looks like an embedded secret (whitespace, `/`,
/// `\`, `=`, URL query/fragment) or a path. Errors never echo the input.
pub fn parse_credential_ref(s: &str) -> Result<CredentialRef, CredentialRefError> {
    let Some(account) = s.strip_prefix(CredentialRef::scheme_prefix().as_str()) else {
        return Err(CredentialRefError::BadScheme);
    };
    if account.is_empty() || account.len() > 128 {
        return Err(CredentialRefError::BadAccount);
    }
    // Path separators / traversal / whitespace / URI-significant chars are
    // never valid in an account key; they indicate a path or pasted secret.
    if account.contains('/')
        || account.contains('\\')
        || account.contains("..")
        || account.chars().any(|c| c.is_whitespace())
        || account.contains('?')
        || account.contains('#')
        || account.contains('=')
    {
        return Err(CredentialRefError::UnsafeAccount);
    }
    let mut chars = account.chars();
    let first = chars.next().unwrap();
    if !(first.is_ascii_alphanumeric()) {
        return Err(CredentialRefError::BadAccount);
    }
    if !account
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':'))
    {
        return Err(CredentialRefError::BadAccount);
    }
    Ok(CredentialRef {
        account: account.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_ref_accepts_canonical_shape() {
        let hex = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        let r = parse_object_ref(&format!(
            "{label}-obj://sha256/{hex}",
            label = crate::stored::label()
        ))
        .unwrap();
        assert_eq!(r.sha256_hex, hex);
        assert_eq!(
            r.to_string(),
            format!("{label}-obj://sha256/{hex}", label = crate::stored::label())
        );
    }

    #[test]
    fn object_ref_rejects_wrong_scheme() {
        assert_eq!(
            parse_object_ref("file:///tmp/evil.bin").unwrap_err(),
            ObjectRefError::BadScheme
        );
        assert_eq!(
            parse_object_ref("https://example.com/x").unwrap_err(),
            ObjectRefError::BadScheme
        );
    }

    #[test]
    fn object_ref_rejects_short_uppercase_and_empty_hash() {
        assert_eq!(
            parse_object_ref(&format!("{}-obj://sha256/abc", crate::stored::label())).unwrap_err(),
            ObjectRefError::BadHash
        );
        assert_eq!(
            parse_object_ref(&format!(
                "{}-obj://sha256/9F86D081884C7D659A2FEAA0C55AD015A3BF4F1B2B0B822CD15D6C15B0F00A08",
                crate::stored::label()
            ))
            .unwrap_err(),
            ObjectRefError::BadHash
        );
        assert_eq!(
            parse_object_ref(&format!("{}-obj://sha256/", crate::stored::label())).unwrap_err(),
            ObjectRefError::BadHash
        );
    }

    #[test]
    fn object_ref_rejects_traversal_and_extra_path() {
        let hex = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        assert_eq!(
            parse_object_ref(&format!(
                "{label}-obj://sha256/{hex}/../evil",
                label = crate::stored::label()
            ))
            .unwrap_err(),
            ObjectRefError::Traversal
        );
        assert_eq!(
            parse_object_ref(&format!(
                "{}-obj://sha256/../../etc/passwd",
                crate::stored::label()
            ))
            .unwrap_err(),
            ObjectRefError::Traversal
        );
    }

    #[test]
    fn object_ref_errors_never_echo_input() {
        let evil = &format!(
            "{}-obj://sha256/SUPER-SECRET-ATTACKER-STRING",
            crate::stored::label()
        );
        let err = parse_object_ref(evil).unwrap_err();
        assert!(!err.to_string().contains("SUPER-SECRET"));
    }

    #[test]
    fn credential_ref_accepts_lookup_key() {
        let r = parse_credential_ref(&format!(
            "{}-keychain://github-pri-ci",
            crate::stored::label()
        ))
        .unwrap();
        assert_eq!(r.account, "github-pri-ci");
        assert_eq!(
            r.to_string(),
            format!("{}-keychain://github-pri-ci", crate::stored::label())
        );
    }

    #[test]
    fn credential_ref_rejects_bare_secrets_and_paths() {
        // Bare secret value (no scheme) must fail.
        assert_eq!(
            parse_credential_ref("ghp_supersecretvalue123").unwrap_err(),
            CredentialRefError::BadScheme
        );
        // Paths and traversal are never valid accounts.
        assert_eq!(
            parse_credential_ref(&format!("{}-keychain://../evil", crate::stored::label()))
                .unwrap_err(),
            CredentialRefError::UnsafeAccount
        );
        assert_eq!(
            parse_credential_ref(&format!("{}-keychain://a/b", crate::stored::label()))
                .unwrap_err(),
            CredentialRefError::UnsafeAccount
        );
        // Whitespace means a pasted secret or multi-word junk.
        assert_eq!(
            parse_credential_ref(&format!("{}-keychain://my secret", crate::stored::label()))
                .unwrap_err(),
            CredentialRefError::UnsafeAccount
        );
        // Query/fragment/= indicate embedded secret material.
        assert_eq!(
            parse_credential_ref(&format!(
                "{}-keychain://acct?token=abc",
                crate::stored::label()
            ))
            .unwrap_err(),
            CredentialRefError::UnsafeAccount
        );
    }

    #[test]
    fn credential_ref_rejects_empty_and_bad_chars() {
        assert_eq!(
            parse_credential_ref(&format!("{}-keychain://", crate::stored::label())).unwrap_err(),
            CredentialRefError::BadAccount
        );
        assert_eq!(
            parse_credential_ref(&format!("{}-keychain://-lead", crate::stored::label()))
                .unwrap_err(),
            CredentialRefError::BadAccount
        );
        assert_eq!(
            parse_credential_ref(&format!("{}-keychain://has space", crate::stored::label()))
                .unwrap_err(),
            CredentialRefError::UnsafeAccount
        );
    }

    #[test]
    fn credential_ref_errors_never_echo_secret() {
        let err = parse_credential_ref("ghp_topsecretleakedvalue").unwrap_err();
        assert!(!err.to_string().contains("ghp_topsecretleakedvalue"));
    }
}
