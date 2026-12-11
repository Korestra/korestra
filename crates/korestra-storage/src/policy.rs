// SPDX-License-Identifier: Apache-2.0
//! The source-aware access policy.
//!
//! A project role decides what someone may do with a project. It does not
//! decide what they were allowed to SEE in the systems the project collects
//! from. A collector's credentials can reach a restricted Confluence space or
//! a private Jira project; without a policy of its own, Korestra would hand the
//! contents of both to anyone holding a project reader role — a strictly
//! wider audience than the source system grants.
//!
//! Three properties this module is built to hold:
//!
//! 1. **A project role cannot override restricted evidence.** The authorized
//!    source set is computed per principal and applied as a predicate inside
//!    the delivery query, under its `LIMIT`. There is no code path where a
//!    role is checked and the source ACL is not.
//! 2. **Suppression does not wait for editorial approval.** Revoking access
//!    bumps the tenant's policy epoch immediately. Nothing about that goes
//!    through the review queue, because access removal is not an editorial
//!    decision.
//! 3. **Derivatives die with the epoch.** Anything computed from authorized
//!    content records the epoch it was built under. A later epoch makes it
//!    unservable — that is how a revocation reaches a compiled context or an
//!    export that was produced before it.

use korestra_domain::{PrincipalId, ProjectId, TenantId};
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
    #[error(
        "this derivative was built under policy epoch {built}; the tenant is now at {current}"
    )]
    StaleEpoch { built: i64, current: i64 },
}

/// The set of sources a caller may read from, plus the epoch it was computed
/// under. Both travel together: a scope without its epoch cannot be checked
/// for staleness later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceScope {
    pub tenant: TenantId,
    pub project: ProjectId,
    pub principal: PrincipalId,
    pub sources: Vec<Uuid>,
    pub policy_epoch: i64,
}

impl SourceScope {
    /// Render for `korestra.visible_sources`. An empty scope renders as the empty
    /// string, which the SQL function reads as "no sources" — not as "unset".
    /// The `korestra.scope_enforced` switch is what distinguishes the two.
    pub fn as_setting(&self) -> String {
        self.sources
            .iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// One access-control entry, as the source system states it.
///
/// A struct rather than four positional strings: `set_acl(.., "principal",
/// "read", "deny", ..)` is a call that compiles and means the opposite of
/// what its author intended.
#[derive(Debug, Clone, Copy)]
pub struct AclEntry<'a> {
    /// `principal` | `group` | `everyone`
    pub subject_kind: &'a str,
    /// Principal uuid, group name, or `""` for `everyone`.
    pub subject_ref: &'a str,
    /// `read` | `deny`
    pub grant_kind: &'a str,
    /// Where this came from, e.g. `confluence:space-restrictions`. `unknown`
    /// is a real value and must not be read as an allow.
    pub provenance: &'a str,
}

impl<'a> AclEntry<'a> {
    pub fn read(subject_kind: &'a str, subject_ref: &'a str, provenance: &'a str) -> Self {
        Self {
            subject_kind,
            subject_ref,
            grant_kind: "read",
            provenance,
        }
    }

    pub fn deny(subject_kind: &'a str, subject_ref: &'a str, provenance: &'a str) -> Self {
        Self {
            subject_kind,
            subject_ref,
            grant_kind: "deny",
            provenance,
        }
    }
}

pub struct PolicyService {
    pool: PgPool,
}

impl PolicyService {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn policy_epoch(&self, tenant: TenantId) -> Result<i64, PolicyError> {
        let epoch: Option<i64> =
            sqlx::query_scalar("SELECT policy_epoch FROM tenant_policy WHERE tenant_id = $1")
                .bind(tenant.as_uuid())
                .fetch_optional(&self.pool)
                .await?;
        match epoch {
            Some(e) => Ok(e),
            None => {
                sqlx::query(
                    "INSERT INTO tenant_policy (tenant_id, policy_epoch, updated_at)
                     VALUES ($1, 1, NOW()) ON CONFLICT (tenant_id) DO NOTHING",
                )
                .bind(tenant.as_uuid())
                .execute(&self.pool)
                .await?;
                Ok(1)
            }
        }
    }

    /// Move the epoch forward. Called by every access change — a granted or
    /// revoked ACL, a group resync, a deprovision, a source removed.
    pub async fn bump_epoch(&self, tenant: TenantId) -> Result<i64, PolicyError> {
        self.policy_epoch(tenant).await?;
        let epoch: i64 = sqlx::query_scalar(
            "UPDATE tenant_policy SET policy_epoch = policy_epoch + 1, updated_at = NOW()
              WHERE tenant_id = $1 RETURNING policy_epoch",
        )
        .bind(tenant.as_uuid())
        .fetch_one(&self.pool)
        .await?;
        // Mark every outstanding derivative invalid in the same breath. The
        // epoch check alone would be enough to REFUSE them, but recording the
        // invalidation is what lets an operator see that a revocation landed.
        sqlx::query(
            "UPDATE derivatives SET invalidated_at = NOW()
              WHERE tenant_id = $1 AND policy_epoch < $2 AND invalidated_at IS NULL",
        )
        .bind(tenant.as_uuid())
        .bind(epoch)
        .execute(&self.pool)
        .await?;
        Ok(epoch)
    }

    /// Grant or deny one subject's access to one source.
    pub async fn set_acl(
        &self,
        tenant: TenantId,
        project: ProjectId,
        source: Uuid,
        entry: AclEntry<'_>,
    ) -> Result<(), PolicyError> {
        let AclEntry {
            subject_kind,
            subject_ref,
            grant_kind,
            provenance,
        } = entry;
        sqlx::query(
            "INSERT INTO source_acls
               (tenant_id, project_id, source_id, subject_kind, subject_ref, grant_kind,
                provenance, created_at, updated_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,NOW(),NOW())
             ON CONFLICT (tenant_id, project_id, source_id, subject_kind, subject_ref)
             DO UPDATE SET grant_kind = EXCLUDED.grant_kind,
                           provenance = EXCLUDED.provenance,
                           updated_at = NOW()",
        )
        .bind(tenant.as_uuid())
        .bind(project.as_uuid())
        .bind(source)
        .bind(subject_kind)
        .bind(subject_ref)
        .bind(grant_kind)
        .bind(provenance)
        .execute(&self.pool)
        .await?;
        // Writing any ACL closes the source's default. From here on it is
        // readable only by whoever is named, and removing the last name
        // leaves it readable by nobody — not readable by everybody.
        sqlx::query(
            "UPDATE sources SET acl_mode = 'restricted', updated_at = NOW()
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
        )
        .bind(tenant.as_uuid())
        .bind(project.as_uuid())
        .bind(source)
        .execute(&self.pool)
        .await?;
        // An access change takes effect now, not after a review.
        self.bump_epoch(tenant).await?;
        Ok(())
    }

    /// Deliberately re-open a source to every member with a project role.
    ///
    /// Separate from `revoke_acl` because widening access should never be a
    /// side effect of narrowing it.
    pub async fn open_source(
        &self,
        tenant: TenantId,
        project: ProjectId,
        source: Uuid,
    ) -> Result<(), PolicyError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "DELETE FROM source_acls
              WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3",
        )
        .bind(tenant.as_uuid())
        .bind(project.as_uuid())
        .bind(source)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE sources SET acl_mode = 'open', updated_at = NOW()
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
        )
        .bind(tenant.as_uuid())
        .bind(project.as_uuid())
        .bind(source)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.bump_epoch(tenant).await?;
        Ok(())
    }

    /// Remove a subject's access to one source and suppress immediately.
    pub async fn revoke_acl(
        &self,
        tenant: TenantId,
        project: ProjectId,
        source: Uuid,
        subject_kind: &str,
        subject_ref: &str,
    ) -> Result<(), PolicyError> {
        sqlx::query(
            "DELETE FROM source_acls
              WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3
                AND subject_kind = $4 AND subject_ref = $5",
        )
        .bind(tenant.as_uuid())
        .bind(project.as_uuid())
        .bind(source)
        .bind(subject_kind)
        .bind(subject_ref)
        .execute(&self.pool)
        .await?;
        self.bump_epoch(tenant).await?;
        Ok(())
    }

    pub async fn set_groups(
        &self,
        tenant: TenantId,
        principal: PrincipalId,
        groups: &[String],
    ) -> Result<(), PolicyError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM principal_groups WHERE tenant_id = $1 AND principal_id = $2")
            .bind(tenant.as_uuid())
            .bind(principal.as_uuid())
            .execute(&mut *tx)
            .await?;
        for g in groups {
            sqlx::query(
                "INSERT INTO principal_groups (tenant_id, principal_id, group_name, synced_at)
                 VALUES ($1,$2,$3,NOW()) ON CONFLICT DO NOTHING",
            )
            .bind(tenant.as_uuid())
            .bind(principal.as_uuid())
            .bind(g)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        self.bump_epoch(tenant).await?;
        Ok(())
    }

    /// Compute which sources a principal may read in one project.
    ///
    /// Order of decision, and why:
    ///   1. a `personal` source is visible to nobody but its owner — the
    ///      install in local mode, and in an organization the principal the
    ///      cutover recorded (`owner_principal_id`; NULL is nobody). The
    ///      cutover decides audience, not this query;
    ///   2. an explicit DENY for the principal or any of their groups wins
    ///      over every grant, because a deny is a stated exclusion;
    ///   3. an explicit READ for the principal, a group, or `everyone`
    ///      admits;
    ///   4. a source still in `acl_mode = 'open'` — one nobody has ever
    ///      written an ACL for — is readable. That is the earlier behaviour
    ///      and it is preserved deliberately: a cut-over organization should
    ///      not lose all access the moment this table exists. Once any ACL is
    ///      written the source flips to `restricted` and stays there, so
    ///      revoking the last grant closes the source rather than re-opening
    ///      it. A test caught exactly that: deleting the only ACL row made a
    ///      restricted source world-readable again.
    pub async fn scope_for(
        &self,
        tenant: TenantId,
        project: ProjectId,
        principal: PrincipalId,
    ) -> Result<SourceScope, PolicyError> {
        let epoch = self.policy_epoch(tenant).await?;
        let rows = sqlx::query(
            r#"
            WITH my_groups AS (
                SELECT group_name FROM principal_groups
                 WHERE tenant_id = $1 AND principal_id = $3::uuid
            ),
            acl AS (
                SELECT a.source_id, a.grant_kind
                  FROM source_acls a
                 WHERE a.tenant_id = $1 AND a.project_id = $2
                   AND (
                        (a.subject_kind = 'principal' AND a.subject_ref = $3::uuid::text)
                     OR (a.subject_kind = 'group' AND a.subject_ref IN (SELECT group_name FROM my_groups))
                     OR  a.subject_kind = 'everyone'
                   )
            )
            SELECT s.id
              FROM sources s
             WHERE s.tenant_id = $1 AND s.project_id = $2
               AND NOT EXISTS (SELECT 1 FROM acl WHERE acl.source_id = s.id AND acl.grant_kind = 'deny')
               AND (
                    (s.visibility = 'shared'
                     AND (
                          EXISTS (SELECT 1 FROM acl WHERE acl.source_id = s.id AND acl.grant_kind = 'read')
                       OR s.acl_mode = 'open'
                     ))
                 OR (s.visibility = 'personal' AND s.owner_principal_id = $3::uuid)
               )
             ORDER BY s.id
            "#,
        )
        .bind(tenant.as_uuid())
        .bind(project.as_uuid())
        .bind(principal.as_uuid())
        .fetch_all(&self.pool)
        .await?;
        Ok(SourceScope {
            tenant,
            project,
            principal,
            sources: rows.into_iter().map(|r| r.get::<Uuid, _>("id")).collect(),
            policy_epoch: epoch,
        })
    }

    /// Record a derivative built under the current epoch.
    pub async fn record_derivative(
        &self,
        scope: &SourceScope,
        kind: &str,
    ) -> Result<Uuid, PolicyError> {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO derivatives
               (tenant_id, project_id, id, kind, policy_epoch, principal_id, created_at)
             VALUES ($1,$2,$3,$4,$5,$6,NOW())",
        )
        .bind(scope.tenant.as_uuid())
        .bind(scope.project.as_uuid())
        .bind(id)
        .bind(kind)
        .bind(scope.policy_epoch)
        .bind(scope.principal.as_uuid())
        .execute(&self.pool)
        .await?;
        Ok(id)
    }

    /// Re-check a derivative at the moment of delivery.
    ///
    /// This is the delivery-time recheck the contract asks for: a context
    /// compiled an hour ago, or a chat turn already on screen, is refused
    /// once the epoch has moved, without anyone having to find and delete it.
    pub async fn check_derivative(
        &self,
        tenant: TenantId,
        project: ProjectId,
        id: Uuid,
    ) -> Result<(), PolicyError> {
        let current = self.policy_epoch(tenant).await?;
        let built: Option<i64> = sqlx::query_scalar(
            "SELECT policy_epoch FROM derivatives
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
        )
        .bind(tenant.as_uuid())
        .bind(project.as_uuid())
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        let built = built.unwrap_or(0);
        if built < current {
            return Err(PolicyError::StaleEpoch { built, current });
        }
        Ok(())
    }
}

/// Apply a scope to an open transaction.
///
/// `SET LOCAL` (via `set_config(..., true)`) so it dies with the
/// transaction: a scope that outlived its query would hand the next borrower
/// of this pooled connection somebody else's permissions.
pub async fn apply_scope(
    tx: &mut Transaction<'static, Postgres>,
    scope: Option<&SourceScope>,
) -> Result<(), sqlx::Error> {
    let (enforced, list) = match scope {
        Some(s) => ("on", s.as_setting()),
        None => ("off", String::new()),
    };
    sqlx::query("SELECT set_config('korestra.scope_enforced', $1, true)")
        .bind(enforced)
        .execute(&mut **tx)
        .await?;
    sqlx::query("SELECT set_config('korestra.visible_sources', $1, true)")
        .bind(list)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_scope_renders_as_empty_not_as_unset() {
        let scope = SourceScope {
            tenant: TenantId::new(),
            project: ProjectId::new(),
            principal: PrincipalId::new(),
            sources: vec![],
            policy_epoch: 3,
        };
        assert_eq!(scope.as_setting(), "");

        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let two = SourceScope {
            sources: vec![a, b],
            ..scope
        };
        assert_eq!(two.as_setting(), format!("{a},{b}"));
    }
}
