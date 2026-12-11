// SPDX-License-Identifier: Apache-2.0
//! Shared-mode membership, sessions and service identities in SQL.
//!
//! The rule this module exists to enforce: **a request's tenant is resolved
//! from stored membership, never from anything the caller sent.** There is no
//! function here that takes a tenant id from the wire. A caller presents a
//! session capability or a service token; the store looks up which principal
//! that is, and which tenant that principal belongs to.
//!
//! Sessions live here (not in a process) for two reasons: several API
//! replicas must agree on them, and `deprovision` must end every session a
//! person holds in one statement. Only SHA-256 hashes are stored, so reading
//! the table does not yield a usable capability.

use chrono::{DateTime, Duration, Utc};
use korestra_domain::authz::{
    Grants, MembershipStatus, ProjectRole, ServiceGrants, ServicePurpose, TenantRole,
};
use korestra_domain::{PrincipalId, ProjectId, TenantId};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum MembershipError {
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
    #[error("no membership for this identity")]
    NoMembership,
    #[error("only an owner may change or remove an owner")]
    OwnerOnly,
    #[error("an organization keeps at least one owner")]
    LastOwner,
    #[error("{0}")]
    Refused(String),
}

/// Hash a bearer capability for storage/lookup. The plaintext is never stored.
pub fn token_hash(token: &str) -> String {
    let mut h = Sha256::new();
    h.update(token.as_bytes());
    hex::encode(h.finalize())
}

/// A verified identity resolved to a principal inside exactly one tenant.
#[derive(Debug, Clone)]
pub struct ResolvedPrincipal {
    pub tenant_id: TenantId,
    pub principal_id: PrincipalId,
    pub tenant_role: TenantRole,
    pub status: MembershipStatus,
    pub issuer: String,
    pub subject: String,
    pub email: Option<String>,
    pub display_name: Option<String>,
}

/// A live session resolved from a presented capability.
#[derive(Debug, Clone)]
pub struct SessionPrincipal {
    pub session_id: Uuid,
    pub principal: ResolvedPrincipal,
    pub expires_at: DateTime<Utc>,
}

/// An authenticated non-human identity.
#[derive(Debug, Clone)]
pub struct ServiceIdentity {
    pub id: Uuid,
    pub tenant_id: TenantId,
    pub name: String,
    pub grants: ServiceGrants,
}

pub struct PgMembershipStore {
    pool: PgPool,
}

/// One more thing removing a member deletes or records, in the removal's own
/// transaction: given the tenant, the removed person, and the acting admin (if any).
pub type RemovalStep = for<'a> fn(
    &'a mut sqlx::Transaction<'static, sqlx::Postgres>,
    Uuid,
    Uuid,
    Option<Uuid>,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(), sqlx::Error>> + Send + 'a>,
>;

static REMOVAL_STEPS: std::sync::RwLock<Vec<RemovalStep>> = std::sync::RwLock::new(Vec::new());

/// Add a step to removing a member, for this process.
pub fn add_removal_step(step: RemovalStep) {
    if let Ok(mut s) = REMOVAL_STEPS.write() {
        s.push(step);
    }
}

impl PgMembershipStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// The tenant a shared deployment serves. Exactly one tenant must be
    /// marked shared; zero or several is a configuration error the process
    /// refuses to guess its way past.
    /// The tenant a shared deployment serves.
    ///
    /// Read through `korestra_shared_tenant()`, a definer-owned function, because
    /// row-level security on `tenants` hides every row from a connection that
    /// has no tenant context — and at startup the process is trying to find
    /// out what its tenant context should be. The function discloses only the
    /// id, and only when exactly one tenant is marked shared.
    pub async fn shared_tenant(&self) -> Result<TenantId, MembershipError> {
        let id: Option<Uuid> = sqlx::query_scalar("SELECT korestra_shared_tenant()")
            .fetch_one(&self.pool)
            .await?;
        match id {
            Some(id) => Ok(TenantId::from_uuid(id)),
            None => Err(MembershipError::Refused(
                "no single tenant is enabled for shared mode; run `korestra cutover` on exactly one \
                 (this build serves one organization per process)"
                    .into(),
            )),
        }
    }

    // ---- membership ---------------------------------------------------------

    pub async fn set_tenant_role(
        &self,
        tenant: TenantId,
        principal: PrincipalId,
        role: TenantRole,
    ) -> Result<(), MembershipError> {
        sqlx::query(
            "UPDATE memberships SET role = $3, updated_at = NOW()
              WHERE tenant_id = $1 AND principal_id = $2",
        )
        .bind(tenant.as_uuid())
        .bind(principal.as_uuid())
        .bind(role.as_str())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Change an active member's organization role with transactional
    /// `owner_only` and `last_owner` enforcement (`SELECT ... FOR UPDATE`).
    pub async fn change_tenant_role(
        &self,
        tenant: TenantId,
        actor_role: TenantRole,
        principal: PrincipalId,
        role: TenantRole,
    ) -> Result<(), MembershipError> {
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query(
            "SELECT principal_id, role FROM memberships
              WHERE tenant_id = $1 AND status = 'active'
              FOR UPDATE",
        )
        .bind(tenant.as_uuid())
        .fetch_all(&mut *tx)
        .await?;
        let mut current: Option<TenantRole> = None;
        let mut owners: usize = 0;
        for r in &rows {
            let pid: Uuid = r.get("principal_id");
            let parsed = TenantRole::parse(r.get::<String, _>("role").as_str());
            if parsed == Some(TenantRole::Owner) {
                owners += 1;
            }
            if pid == *principal.as_uuid() {
                current = parsed;
            }
        }
        let current = current.ok_or(MembershipError::NoMembership)?;
        if (current == TenantRole::Owner || role == TenantRole::Owner)
            && actor_role != TenantRole::Owner
        {
            return Err(MembershipError::OwnerOnly);
        }
        if current == TenantRole::Owner && role != TenantRole::Owner && owners <= 1 {
            return Err(MembershipError::LastOwner);
        }
        sqlx::query(
            "UPDATE memberships SET role = $3, updated_at = NOW()
              WHERE tenant_id = $1 AND principal_id = $2 AND status = 'active'",
        )
        .bind(tenant.as_uuid())
        .bind(principal.as_uuid())
        .bind(role.as_str())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Deprovision an active member with transactional `owner_only` and
    /// `last_owner` enforcement (`SELECT ... FOR UPDATE`), ending all sessions
    /// and personal rows in the same transaction.
    pub async fn deprovision_checked(
        &self,
        tenant: TenantId,
        actor_role: TenantRole,
        actor: Option<PrincipalId>,
        principal: PrincipalId,
    ) -> Result<u64, MembershipError> {
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query(
            "SELECT principal_id, role FROM memberships
              WHERE tenant_id = $1 AND status = 'active'
              FOR UPDATE",
        )
        .bind(tenant.as_uuid())
        .fetch_all(&mut *tx)
        .await?;
        let mut current: Option<TenantRole> = None;
        let mut owners: usize = 0;
        for r in &rows {
            let pid: Uuid = r.get("principal_id");
            let parsed = TenantRole::parse(r.get::<String, _>("role").as_str());
            if parsed == Some(TenantRole::Owner) {
                owners += 1;
            }
            if pid == *principal.as_uuid() {
                current = parsed;
            }
        }
        let current = current.ok_or(MembershipError::NoMembership)?;
        if current == TenantRole::Owner {
            if actor_role != TenantRole::Owner {
                return Err(MembershipError::OwnerOnly);
            }
            if owners <= 1 {
                return Err(MembershipError::LastOwner);
            }
        }
        let killed =
            Self::deprovision_in_tx(&mut tx, tenant, principal, actor.map(|p| *p.as_uuid()))
                .await?;
        tx.commit().await?;
        Ok(killed)
    }

    pub async fn grant_project_role(
        &self,
        tenant: TenantId,
        project: ProjectId,
        principal: PrincipalId,
        role: ProjectRole,
        granted_by: Option<PrincipalId>,
    ) -> Result<(), MembershipError> {
        sqlx::query(
            "INSERT INTO project_memberships
               (tenant_id, project_id, principal_id, role, status, granted_by, created_at, updated_at)
             VALUES ($1,$2,$3,$4,'active',$5,NOW(),NOW())
             ON CONFLICT (tenant_id, project_id, principal_id)
             DO UPDATE SET role = EXCLUDED.role, status = 'active', updated_at = NOW()",
        )
        .bind(tenant.as_uuid())
        .bind(project.as_uuid())
        .bind(principal.as_uuid())
        .bind(role.as_str())
        .bind(granted_by.map(|p| *p.as_uuid()))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn revoke_project_role(
        &self,
        tenant: TenantId,
        project: ProjectId,
        principal: PrincipalId,
    ) -> Result<(), MembershipError> {
        sqlx::query(
            "UPDATE project_memberships SET status = 'deprovisioned', updated_at = NOW()
              WHERE tenant_id = $1 AND project_id = $2 AND principal_id = $3",
        )
        .bind(tenant.as_uuid())
        .bind(project.as_uuid())
        .bind(principal.as_uuid())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Grants for one principal in one project. A missing project membership
    /// row is `None`, not a default role.
    pub async fn grants_for(
        &self,
        resolved: &ResolvedPrincipal,
        project: Option<ProjectId>,
    ) -> Result<Grants, MembershipError> {
        let (project_role, project_status) = match project {
            None => (None, MembershipStatus::Active),
            Some(project) => {
                let row = sqlx::query(
                    "SELECT role, status FROM project_memberships
                      WHERE tenant_id = $1 AND project_id = $2 AND principal_id = $3",
                )
                .bind(resolved.tenant_id.as_uuid())
                .bind(project.as_uuid())
                .bind(resolved.principal_id.as_uuid())
                .fetch_optional(&self.pool)
                .await?;
                match row {
                    Some(r) => (
                        ProjectRole::parse(r.get::<String, _>("role").as_str()),
                        MembershipStatus::parse(r.get::<String, _>("status").as_str())
                            .unwrap_or(MembershipStatus::Deprovisioned),
                    ),
                    // No row: no project role. Never a silent default.
                    None => (None, MembershipStatus::Deprovisioned),
                }
            }
        };
        Ok(Grants::new(
            resolved.tenant_role,
            project_role,
            resolved.status,
            project_status,
        ))
    }

    /// Remove a person from the organization AND end every session they hold;
    /// their chats and personal values go, and whatever [`add_removal_step`]
    /// adds. One transaction: a deprovision that revoked the membership but
    /// left a session alive would be a door left open.
    pub async fn deprovision(
        &self,
        tenant: TenantId,
        principal: PrincipalId,
    ) -> Result<u64, MembershipError> {
        let mut tx = self.pool.begin().await?;
        let killed = Self::deprovision_in_tx(&mut tx, tenant, principal, None).await?;
        tx.commit().await?;
        Ok(killed)
    }

    async fn deprovision_in_tx(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        tenant: TenantId,
        principal: PrincipalId,
        actor: Option<Uuid>,
    ) -> Result<u64, MembershipError> {
        sqlx::query(
            "UPDATE memberships SET status = 'deprovisioned', updated_at = NOW()
              WHERE tenant_id = $1 AND principal_id = $2",
        )
        .bind(tenant.as_uuid())
        .bind(principal.as_uuid())
        .execute(&mut **tx)
        .await?;
        sqlx::query(
            "UPDATE project_memberships SET status = 'deprovisioned', updated_at = NOW()
              WHERE tenant_id = $1 AND principal_id = $2",
        )
        .bind(tenant.as_uuid())
        .bind(principal.as_uuid())
        .execute(&mut **tx)
        .await?;
        sqlx::query(
            "UPDATE principals SET status = 'deprovisioned', deprovisioned_at = NOW(),
                    updated_at = NOW()
              WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant.as_uuid())
        .bind(principal.as_uuid())
        .execute(&mut **tx)
        .await?;
        let killed = sqlx::query(
            "UPDATE shared_sessions SET revoked_at = NOW()
              WHERE tenant_id = $1 AND principal_id = $2 AND revoked_at IS NULL",
        )
        .bind(tenant.as_uuid())
        .bind(principal.as_uuid())
        .execute(&mut **tx)
        .await?
        .rows_affected();
        // Personal rows go with the person. Project memory stays.
        sqlx::query("DELETE FROM chat_sessions WHERE tenant_id = $1 AND principal_id = $2")
            .bind(tenant.as_uuid())
            .bind(principal.as_uuid())
            .execute(&mut **tx)
            .await?;
        // What another program keeps of the person goes in the same
        // transaction ([`add_removal_step`]).
        let steps: Vec<RemovalStep> = REMOVAL_STEPS.read().map(|s| s.clone()).unwrap_or_default();
        for step in steps {
            step(tx, *tenant.as_uuid(), *principal.as_uuid(), actor).await?;
        }
        Ok(killed)
    }

    // ---- sessions -----------------------------------------------------------

    /// Mint a session for a principal. Returns the plaintext capability,
    /// which is handed to the browser once and never stored.
    pub async fn create_session(
        &self,
        resolved: &ResolvedPrincipal,
        ttl_hours: i64,
    ) -> Result<(String, Uuid), MembershipError> {
        if resolved.status != MembershipStatus::Active {
            return Err(MembershipError::Refused(
                "only an active member may hold a session".into(),
            ));
        }
        let token = random_capability();
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO shared_sessions
               (tenant_id, id, principal_id, token_sha256, issuer, subject, created_at, expires_at)
             VALUES ($1,$2,$3,$4,$5,$6,NOW(),$7)",
        )
        .bind(resolved.tenant_id.as_uuid())
        .bind(id)
        .bind(resolved.principal_id.as_uuid())
        .bind(token_hash(&token))
        .bind(&resolved.issuer)
        .bind(&resolved.subject)
        .bind(Utc::now() + Duration::hours(ttl_hours))
        .execute(&self.pool)
        .await?;
        Ok((token, id))
    }

    /// Resolve a presented capability.
    ///
    /// The membership row is re-read on EVERY call and joined in the same
    /// query, so a role changed or revoked after the session was minted takes
    /// effect on the next request — the session carries no role snapshot.
    pub async fn validate_session(
        &self,
        token: &str,
    ) -> Result<Option<SessionPrincipal>, MembershipError> {
        let row = sqlx::query(
            "SELECT s.id AS session_id, s.expires_at, s.tenant_id, s.principal_id,
                    m.role, m.status, m.issuer, m.subject, p.email, p.display_name
               FROM shared_sessions s
               JOIN memberships m ON m.tenant_id = s.tenant_id AND m.principal_id = s.principal_id
               JOIN principals  p ON p.tenant_id = s.tenant_id AND p.id = s.principal_id
              WHERE s.token_sha256 = $1
                AND s.revoked_at IS NULL
                AND s.expires_at > NOW()",
        )
        .bind(token_hash(token))
        .fetch_optional(&self.pool)
        .await?;
        let Some(r) = row else { return Ok(None) };
        Ok(Some(SessionPrincipal {
            session_id: r.get("session_id"),
            expires_at: r.get("expires_at"),
            principal: ResolvedPrincipal {
                tenant_id: TenantId::from_uuid(r.get("tenant_id")),
                principal_id: PrincipalId::from_uuid(r.get("principal_id")),
                tenant_role: TenantRole::parse(r.get::<String, _>("role").as_str())
                    .unwrap_or(TenantRole::Member),
                status: MembershipStatus::parse(r.get::<String, _>("status").as_str())
                    .unwrap_or(MembershipStatus::Deprovisioned),
                issuer: r.get("issuer"),
                subject: r.get("subject"),
                email: r.get("email"),
                display_name: r.get("display_name"),
            },
        }))
    }

    pub async fn revoke_session(&self, token: &str) -> Result<bool, MembershipError> {
        let n = sqlx::query(
            "UPDATE shared_sessions SET revoked_at = NOW()
              WHERE token_sha256 = $1 AND revoked_at IS NULL",
        )
        .bind(token_hash(token))
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(n > 0)
    }

    // ---- login attempts (state / nonce / PKCE) -----------------------------

    // ---- service identities -------------------------------------------------

    pub async fn create_service_identity(
        &self,
        tenant: TenantId,
        name: &str,
        purpose: ServicePurpose,
        source_kind: &str,
        created_by: Option<PrincipalId>,
    ) -> Result<(String, Uuid), MembershipError> {
        let token = random_capability();
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO service_identities
               (tenant_id, id, name, purpose, source_kind, token_sha256, status, created_by, created_at)
             VALUES ($1,$2,$3,$4,$5,$6,'active',$7,NOW())",
        )
        .bind(tenant.as_uuid())
        .bind(id)
        .bind(name)
        .bind(purpose.as_str())
        .bind(source_kind)
        .bind(token_hash(&token))
        .bind(created_by.map(|p| *p.as_uuid()))
        .execute(&self.pool)
        .await?;
        Ok((token, id))
    }

    pub async fn authenticate_service(
        &self,
        token: &str,
    ) -> Result<Option<ServiceIdentity>, MembershipError> {
        let row = sqlx::query(
            "SELECT tenant_id, id, name, purpose, source_kind, status
               FROM service_identities
              WHERE token_sha256 = $1 AND revoked_at IS NULL",
        )
        .bind(token_hash(token))
        .fetch_optional(&self.pool)
        .await?;
        let Some(r) = row else { return Ok(None) };
        let Some(purpose) = ServicePurpose::parse(r.get::<String, _>("purpose").as_str()) else {
            return Ok(None);
        };
        Ok(Some(ServiceIdentity {
            id: r.get("id"),
            tenant_id: TenantId::from_uuid(r.get("tenant_id")),
            name: r.get("name"),
            grants: ServiceGrants {
                purpose,
                source_kind: r.get("source_kind"),
                status: MembershipStatus::parse(r.get::<String, _>("status").as_str())
                    .unwrap_or(MembershipStatus::Deprovisioned),
            },
        }))
    }

    /// Rotate a service token: the new token works immediately and the old
    /// one stops working in the same statement, so rotation has no window in
    /// which both or neither is valid.
    pub async fn rotate_service_identity(
        &self,
        tenant: TenantId,
        id: Uuid,
    ) -> Result<String, MembershipError> {
        let token = random_capability();
        let n = sqlx::query(
            "UPDATE service_identities SET token_sha256 = $3, rotated_at = NOW()
              WHERE tenant_id = $1 AND id = $2 AND revoked_at IS NULL",
        )
        .bind(tenant.as_uuid())
        .bind(id)
        .bind(token_hash(&token))
        .execute(&self.pool)
        .await?
        .rows_affected();
        if n == 0 {
            return Err(MembershipError::Refused(
                "no such active service identity".into(),
            ));
        }
        Ok(token)
    }

    pub async fn revoke_service_identity(
        &self,
        tenant: TenantId,
        id: Uuid,
    ) -> Result<(), MembershipError> {
        sqlx::query(
            "UPDATE service_identities SET revoked_at = NOW(), status = 'deprovisioned'
              WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant.as_uuid())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

/// 256 bits from the OS CSPRNG, hex-encoded. Used for session capabilities
/// and service tokens, and wherever a one-use secret is needed.
pub fn random_capability() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_capability_is_256_bits_of_entropy_and_never_repeats() {
        let a = random_capability();
        let b = random_capability();
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn the_stored_hash_is_not_the_capability() {
        let token = random_capability();
        let h = token_hash(&token);
        assert_ne!(h, token);
        assert_eq!(h, token_hash(&token), "hashing must be deterministic");
    }
}
