// SPDX-License-Identifier: Apache-2.0
//! Tenant-scoped provider identity.
//!
//! A source item is identified ONLY by the full namespace
//! `tenant / provider / account / native_id`. Provider numeric IDs collide
//! constantly across accounts (GitHub issue #42 exists in every repo, Jira
//! issue keys repeat across instances), so bare native IDs are NEVER keys.

use korestra_domain::TenantId;
use serde::{Deserialize, Serialize};

/// Fully-qualified identity of one source item within this tenant.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProviderIdentity {
    pub tenant_id: TenantId,
    #[serde(rename = "provider")]
    pub provider: String,
    /// Provider account/workspace/instance (GitHub org+repo pair, Jira
    /// instance, Confluence space root, ...). Case-insensitive per provider
    /// convention: normalized to lowercase for keying, original preserved.
    pub account: String,
    /// The provider's native item identifier (number, key, path, ...).
    pub native_id: String,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum IdentityError {
    #[error("provider must not be empty")]
    EmptyProvider,
    #[error("account must not be empty")]
    EmptyAccount,
    #[error("native_id must not be empty")]
    EmptyNativeId,
    #[error("identity parts must not contain the namespace separator character")]
    SeparatorInPart,
}

/// Internal namespace separator (unit-separator control char): cannot occur
/// in provider IDs in practice and cannot be confused by concatenation tricks
/// like ("a", "b/c") vs ("a/b", "c").
pub const NS_SEP: char = '\u{1f}';

impl ProviderIdentity {
    pub fn new(
        tenant_id: korestra_domain::TenantId,
        provider: &str,
        account: &str,
        native_id: &str,
    ) -> Self {
        Self {
            tenant_id,
            provider: provider.to_string(),
            account: account.to_string(),
            native_id: native_id.to_string(),
        }
    }

    /// Validate shape: no empty parts, no separator smuggling.
    pub fn validate(&self) -> Result<(), IdentityError> {
        if self.provider.trim().is_empty() {
            return Err(IdentityError::EmptyProvider);
        }
        if self.account.trim().is_empty() {
            return Err(IdentityError::EmptyAccount);
        }
        if self.native_id.trim().is_empty() {
            return Err(IdentityError::EmptyNativeId);
        }
        for (name, part) in [
            ("provider", &self.provider),
            ("account", &self.account),
            ("native_id", &self.native_id),
        ] {
            if part.contains(NS_SEP) {
                let _ = name; // error type is part-agnostic by design
                return Err(IdentityError::SeparatorInPart);
            }
        }
        Ok(())
    }

    /// Collision-free key within a tenant. Accounts are lowercased for keying
    /// (provider accounts are case-insensitive in practice); native_id case
    /// is preserved because some providers are case-sensitive.
    pub fn namespaced_key(&self) -> String {
        format!(
            "{provider}{NS_SEP}{account}{NS_SEP}{native}",
            provider = self.provider.to_lowercase(),
            account = self.account.to_lowercase(),
            native = self.native_id,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn same_native_id_in_different_accounts_never_collide() {
        let tenant = TenantId::from_uuid(Uuid::new_v4());
        let a = ProviderIdentity::new(tenant, "github", "org-one", "42");
        let b = ProviderIdentity::new(tenant, "github", "org-two", "42");
        assert_ne!(a.namespaced_key(), b.namespaced_key());
        // Same account, different case: one key (case-insensitive accounts).
        let c = ProviderIdentity::new(tenant, "GitHub", "Org-One", "42");
        assert_eq!(a.namespaced_key(), c.namespaced_key());
    }

    #[test]
    fn different_tenants_never_collide() {
        let a = ProviderIdentity::new(TenantId::from_uuid(Uuid::new_v4()), "github", "org", "42");
        let b = ProviderIdentity::new(TenantId::from_uuid(Uuid::new_v4()), "github", "org", "42");
        // Keys are tenant-relative; cross-tenant isolation is by tenant scoping
        // in the ledger, but the identity still records the tenant.
        assert_ne!(a.tenant_id, b.tenant_id);
    }

    #[test]
    fn separator_smuggling_rejected() {
        let tenant = TenantId::from_uuid(Uuid::new_v4());
        let evil = ProviderIdentity::new(tenant, "github", "or\u{1f}g", "42");
        assert_eq!(evil.validate().unwrap_err(), IdentityError::SeparatorInPart);
    }

    #[test]
    fn concatenation_ambiguity_is_impossible() {
        let tenant = TenantId::from_uuid(Uuid::new_v4());
        // ("a", "b/c") vs ("a/b", "c") must differ — slash is NOT the separator.
        let x = ProviderIdentity::new(tenant, "prov", "a", "b/c");
        let y = ProviderIdentity::new(tenant, "prov", "a/b", "c");
        assert_ne!(x.namespaced_key(), y.namespaced_key());
    }

    #[test]
    fn empty_parts_rejected() {
        let tenant = TenantId::from_uuid(Uuid::new_v4());
        assert_eq!(
            ProviderIdentity::new(tenant, "", "acct", "42")
                .validate()
                .unwrap_err(),
            IdentityError::EmptyProvider
        );
        assert_eq!(
            ProviderIdentity::new(tenant, "prov", " ", "42")
                .validate()
                .unwrap_err(),
            IdentityError::EmptyAccount
        );
        assert_eq!(
            ProviderIdentity::new(tenant, "prov", "acct", "")
                .validate()
                .unwrap_err(),
            IdentityError::EmptyNativeId
        );
    }
}
