// SPDX-License-Identifier: Apache-2.0
//! Built-in accounts, their sessions, invitations and password resets, and
//! the organization rows a deployable shared mode creates.
//!
//! Two kinds of pool meet here:
//!
//! * the **platform pool** ([`PlatformStore`]) connects as the application
//!   role with NO tenant context. Row-level security hides every
//!   organization's rows from it; it reads the platform tables (which have no
//!   `tenant_id`) and the narrow `SECURITY DEFINER` lookups V40 installs;
//! * an **organization pool** (`connect_as_tenant`) carries one tenant on
//!   every connection. The free functions below that take a pool write or
//!   read that organization's own rows — and can reach no other.
//!
//! Capabilities (sessions, invitations, resets) are stored only as SHA-256
//! hashes, exactly as `shared_sessions` are.

use chrono::{DateTime, Duration, Utc};
use korestra_domain::authz::{MembershipStatus, ProjectRole, TenantRole};
use korestra_domain::{PrincipalId, ProjectId, TenantId};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::membership::{random_capability, token_hash, ResolvedPrincipal};

/// The issuer recorded on memberships of built-in accounts. Their subject is
/// the account id, so a provider-minted subject can never collide with one.
pub const BUILT_IN_ISSUER: &str = "korestra";

/// Failed sign-ins in a row that lock an account, and for how long.
pub const LOCK_AFTER_FAILURES: i32 = 10;
pub const LOCK_MINUTES: i64 = 15;

#[derive(Debug, thiserror::Error)]
pub enum AccountError {
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
    #[error("{0}")]
    Refused(String),
}

fn refused(msg: impl Into<String>) -> AccountError {
    AccountError::Refused(msg.into())
}

/// Lower-case and check an email address. Deliberately simple: the address
/// is an identifier here, not a deliverability claim.
pub fn normalize_email(email: &str) -> Result<String, AccountError> {
    let e = email.trim().to_lowercase();
    let ok = e.len() <= 254
        && e.split_once('@')
            .map(|(l, d)| {
                !l.is_empty() && d.contains('.') && !d.starts_with('.') && !d.ends_with('.')
            })
            .unwrap_or(false)
        && !e.chars().any(|c| c.is_whitespace() || c.is_control());
    if ok {
        Ok(e)
    } else {
        Err(refused(format!(
            "'{}' is not an email address",
            email.trim()
        )))
    }
}

/// Check a slug the way `tenants.slug` is used in URLs and sign-in.
pub fn normalize_slug(slug: &str) -> Result<String, AccountError> {
    let s = slug.trim().to_lowercase();
    let ok = (2..=48).contains(&s.len())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !s.starts_with('-')
        && !s.ends_with('-');
    if ok {
        Ok(s)
    } else {
        Err(refused(
            "an organization's short name is 2–48 lower-case letters, digits or '-'",
        ))
    }
}

/// A short name made from an organization's name ("Acme Corp" → "acme-corp").
pub fn slug_from_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= 40 {
            break;
        }
    }
    let out = out.trim_end_matches('-').to_string();
    if out.len() < 2 {
        "org".into()
    } else {
        out
    }
}

#[derive(Debug, Clone)]
pub struct Account {
    pub id: Uuid,
    pub email: String,
    pub display_name: Option<String>,
    pub password_hash: Option<String>,
    pub platform_admin: bool,
    pub disabled: bool,
    pub failed_logins: i32,
    pub locked_until: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

impl Account {
    pub fn is_locked(&self) -> bool {
        self.locked_until.map(|t| t > Utc::now()).unwrap_or(false)
    }
}

#[derive(Debug, Clone)]
pub struct NewAccount {
    pub email: String,
    pub display_name: Option<String>,
    pub password_hash: Option<String>,
    pub platform_admin: bool,
}

/// A live session: the account and the organization it is working in.
#[derive(Debug, Clone)]
pub struct AccountSession {
    pub session_id: Uuid,
    pub account: Account,
    pub current_org: Option<Uuid>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct OrgInfo {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub suspended: bool,
}

#[derive(Debug, Clone)]
pub struct OrgSummary {
    pub info: OrgInfo,
    pub members: i64,
    pub projects: i64,
    pub created_at: DateTime<Utc>,
}

/// One organization an account belongs to.
#[derive(Debug, Clone)]
pub struct OrgMembership {
    pub org_id: Uuid,
    pub org_name: String,
    pub org_slug: String,
    pub org_suspended: bool,
    pub principal_id: Uuid,
    pub role: TenantRole,
    pub status: MembershipStatus,
}

#[derive(Debug, Clone)]
pub struct NewInvite {
    pub org_id: Uuid,
    /// When set, only an account with this address may accept.
    pub email: Option<String>,
    pub org_role: TenantRole,
    /// Straight into a project with a project role.
    pub project: Option<(Uuid, ProjectRole)>,
    pub invited_by: Option<Uuid>,
    pub ttl_hours: i64,
}

#[derive(Debug, Clone)]
pub struct Invite {
    pub id: Uuid,
    pub org_id: Uuid,
    pub email: Option<String>,
    pub org_role: TenantRole,
    pub project: Option<(Uuid, ProjectRole)>,
    pub invited_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub used_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
}

const ACCOUNT_COLUMNS: &str = "id, email, display_name, password_hash, platform_admin, \
     disabled_at, failed_logins, locked_until, created_at";

fn account_from(r: &sqlx::postgres::PgRow) -> Account {
    Account {
        id: r.get("id"),
        email: r.get("email"),
        display_name: r.get("display_name"),
        password_hash: r.get("password_hash"),
        platform_admin: r.get("platform_admin"),
        disabled: r.get::<Option<DateTime<Utc>>, _>("disabled_at").is_some(),
        failed_logins: r.get("failed_logins"),
        locked_until: r.get("locked_until"),
        created_at: r.get("created_at"),
    }
}

fn org_from(r: &sqlx::postgres::PgRow) -> OrgInfo {
    OrgInfo {
        id: r.get("id"),
        name: r.get("name"),
        slug: r.get("slug"),
        suspended: r.get("suspended"),
    }
}

fn invite_from(r: &sqlx::postgres::PgRow) -> Invite {
    let project_id: Option<Uuid> = r.get("project_id");
    let project_role: Option<String> = r.get("project_role");
    Invite {
        id: r.get("id"),
        org_id: r.get("org_id"),
        email: r.get("email"),
        org_role: TenantRole::parse(r.get::<String, _>("org_role").as_str())
            .unwrap_or(TenantRole::Member),
        project: match (
            project_id,
            project_role.as_deref().and_then(ProjectRole::parse),
        ) {
            (Some(p), Some(role)) => Some((p, role)),
            _ => None,
        },
        invited_by: r.get("invited_by_account"),
        created_at: r.get("created_at"),
        expires_at: r.get("expires_at"),
        used_at: r.get("used_at"),
        revoked_at: r.get("revoked_at"),
    }
}

/// Accounts, sessions, invitations, resets and the definer lookups — all
/// through the platform pool.
#[derive(Clone)]
pub struct PlatformStore {
    pool: PgPool,
}

impl PlatformStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    // ---- accounts -------------------------------------------------------------

    pub async fn create_account(&self, new: &NewAccount) -> Result<Account, AccountError> {
        let email = normalize_email(&new.email)?;
        let name = new
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty());
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO accounts (id, email, display_name, password_hash, platform_admin,
                                   password_changed_at, created_at, updated_at)
             VALUES ($1,$2,$3,$4,$5, CASE WHEN $4 IS NULL THEN NULL ELSE NOW() END, NOW(), NOW())
             ON CONFLICT (email) DO NOTHING
             RETURNING {ACCOUNT_COLUMNS}"
        )))
        .bind(Uuid::new_v4())
        .bind(&email)
        .bind(name)
        .bind(new.password_hash.as_deref())
        .bind(new.platform_admin)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(r) => Ok(account_from(&r)),
            None => Err(refused("an account with this email already exists")),
        }
    }

    pub async fn account(&self, id: Uuid) -> Result<Option<Account>, AccountError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {ACCOUNT_COLUMNS} FROM accounts WHERE id = $1"
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(account_from))
    }

    pub async fn account_by_email(&self, email: &str) -> Result<Option<Account>, AccountError> {
        let Ok(email) = normalize_email(email) else {
            return Ok(None);
        };
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {ACCOUNT_COLUMNS} FROM accounts WHERE email = $1"
        )))
        .bind(email)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(account_from))
    }

    pub async fn accounts_by_ids(&self, ids: &[Uuid]) -> Result<Vec<Account>, AccountError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {ACCOUNT_COLUMNS} FROM accounts WHERE id = ANY($1)"
        )))
        .bind(ids)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(account_from).collect())
    }

    pub async fn set_password(&self, id: Uuid, hash: &str) -> Result<(), AccountError> {
        sqlx::query(
            "UPDATE accounts SET password_hash = $2, password_changed_at = NOW(),
                    failed_logins = 0, locked_until = NULL, updated_at = NOW()
              WHERE id = $1",
        )
        .bind(id)
        .bind(hash)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn set_display_name(&self, id: Uuid, name: Option<&str>) -> Result<(), AccountError> {
        sqlx::query("UPDATE accounts SET display_name = $2, updated_at = NOW() WHERE id = $1")
            .bind(id)
            .bind(name.map(str::trim).filter(|n| !n.is_empty()))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_platform_admin(&self, id: Uuid, admin: bool) -> Result<(), AccountError> {
        sqlx::query("UPDATE accounts SET platform_admin = $2, updated_at = NOW() WHERE id = $1")
            .bind(id)
            .bind(admin)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Disable or re-enable an account. Disabling ends every session it holds.
    pub async fn set_disabled(&self, id: Uuid, disabled: bool) -> Result<(), AccountError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "UPDATE accounts SET disabled_at = CASE WHEN $2 THEN NOW() ELSE NULL END,
                    updated_at = NOW() WHERE id = $1",
        )
        .bind(id)
        .bind(disabled)
        .execute(&mut *tx)
        .await?;
        if disabled {
            sqlx::query(
                "UPDATE account_sessions SET revoked_at = NOW()
                  WHERE account_id = $1 AND revoked_at IS NULL",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Record a sign-in attempt. A failure counts toward the lock
    /// ([`LOCK_AFTER_FAILURES`] in a row → locked [`LOCK_MINUTES`]); a
    /// success clears the count.
    pub async fn record_login(&self, id: Uuid, ok: bool) -> Result<(), AccountError> {
        if ok {
            sqlx::query(
                "UPDATE accounts SET failed_logins = 0, locked_until = NULL,
                        last_login_at = NOW(), updated_at = NOW() WHERE id = $1",
            )
            .bind(id)
            .execute(&self.pool)
            .await?;
        } else {
            sqlx::query(
                "UPDATE accounts
                    SET failed_logins = CASE
                            WHEN locked_until IS NOT NULL AND locked_until <= NOW() THEN 1
                            ELSE failed_logins + 1
                        END,
                        locked_until = CASE
                            WHEN (CASE
                                    WHEN locked_until IS NOT NULL AND locked_until <= NOW() THEN 1
                                    ELSE failed_logins + 1
                                  END) >= $2
                            THEN NOW() + make_interval(mins => $3::int)
                            ELSE NULL
                        END,
                        updated_at = NOW()
                  WHERE id = $1",
            )
            .bind(id)
            .bind(LOCK_AFTER_FAILURES)
            .bind(LOCK_MINUTES as i32)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    /// Accounts for the Korestra administrator's list, newest first; `query`
    /// narrows by email or name.
    pub async fn list_accounts(
        &self,
        query: Option<&str>,
        limit: i64,
    ) -> Result<Vec<Account>, AccountError> {
        let pattern = query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(|q| format!("%{}%", q.replace(['%', '_'], "").to_lowercase()));
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {ACCOUNT_COLUMNS} FROM accounts
              WHERE $1::text IS NULL OR email LIKE $1 OR lower(COALESCE(display_name, '')) LIKE $1
              ORDER BY created_at DESC LIMIT $2"
        )))
        .bind(pattern)
        .bind(limit.clamp(1, 500))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(account_from).collect())
    }

    pub async fn account_count(&self) -> Result<i64, AccountError> {
        Ok(sqlx::query_scalar("SELECT count(*) FROM accounts")
            .fetch_one(&self.pool)
            .await?)
    }

    // ---- sessions ---------------------------------------------------------------

    /// Mint a session. Returns the capability, handed out once and never
    /// stored.
    pub async fn create_session(
        &self,
        account: Uuid,
        current_org: Option<Uuid>,
        ttl_hours: i64,
    ) -> Result<String, AccountError> {
        let token = random_capability();
        sqlx::query(
            "INSERT INTO account_sessions
               (id, account_id, token_sha256, current_org, created_at, expires_at)
             VALUES ($1,$2,$3,$4,NOW(),$5)",
        )
        .bind(Uuid::new_v4())
        .bind(account)
        .bind(token_hash(&token))
        .bind(current_org)
        .bind(Utc::now() + Duration::hours(ttl_hours.max(1)))
        .execute(&self.pool)
        .await?;
        Ok(token)
    }

    /// Resolve a presented capability. The account is re-read on every call:
    /// a disabled account's sessions stop at once.
    pub async fn validate_session(
        &self,
        token: &str,
    ) -> Result<Option<AccountSession>, AccountError> {
        let row = sqlx::query(
            "SELECT s.id AS session_id, s.current_org, s.expires_at,
                    a.id, a.email, a.display_name, a.password_hash, a.platform_admin,
                    a.disabled_at, a.failed_logins, a.locked_until, a.created_at
               FROM account_sessions s
               JOIN accounts a ON a.id = s.account_id
              WHERE s.token_sha256 = $1 AND s.revoked_at IS NULL AND s.expires_at > NOW()
                AND a.disabled_at IS NULL",
        )
        .bind(token_hash(token))
        .fetch_optional(&self.pool)
        .await?;
        let Some(r) = row else { return Ok(None) };
        // Touch at most once a minute: a busy page would otherwise write on
        // every request.
        let session_id: Uuid = r.get("session_id");
        let _ = sqlx::query(
            "UPDATE account_sessions SET last_seen_at = NOW()
              WHERE id = $1 AND (last_seen_at IS NULL OR last_seen_at < NOW() - INTERVAL '1 minute')",
        )
        .bind(session_id)
        .execute(&self.pool)
        .await;
        Ok(Some(AccountSession {
            session_id,
            current_org: r.get("current_org"),
            expires_at: r.get("expires_at"),
            account: account_from(&r),
        }))
    }

    pub async fn set_session_org(&self, session: Uuid, org: Uuid) -> Result<(), AccountError> {
        sqlx::query("UPDATE account_sessions SET current_org = $2 WHERE id = $1")
            .bind(session)
            .bind(org)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn revoke_session(&self, token: &str) -> Result<bool, AccountError> {
        let n = sqlx::query(
            "UPDATE account_sessions SET revoked_at = NOW()
              WHERE token_sha256 = $1 AND revoked_at IS NULL",
        )
        .bind(token_hash(token))
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(n > 0)
    }

    /// End every session an account holds except, optionally, one.
    pub async fn revoke_account_sessions(
        &self,
        account: Uuid,
        keep: Option<Uuid>,
    ) -> Result<u64, AccountError> {
        Ok(sqlx::query(
            "UPDATE account_sessions SET revoked_at = NOW()
              WHERE account_id = $1 AND revoked_at IS NULL AND ($2::uuid IS NULL OR id <> $2)",
        )
        .bind(account)
        .bind(keep)
        .execute(&self.pool)
        .await?
        .rows_affected())
    }

    // ---- invitations ----------------------------------------------------------------

    pub async fn create_invite(&self, new: &NewInvite) -> Result<String, AccountError> {
        let email = match new
            .email
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty())
        {
            Some(e) => Some(normalize_email(e)?),
            None => None,
        };
        let token = random_capability();
        sqlx::query(
            "INSERT INTO account_invites
               (id, token_sha256, org_id, email, org_role, project_id, project_role,
                invited_by_account, created_at, expires_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,NOW(),$9)",
        )
        .bind(Uuid::new_v4())
        .bind(token_hash(&token))
        .bind(new.org_id)
        .bind(email)
        .bind(new.org_role.as_str())
        .bind(new.project.map(|(p, _)| p))
        .bind(new.project.map(|(_, r)| r.as_str()))
        .bind(new.invited_by)
        .bind(Utc::now() + Duration::hours(new.ttl_hours.max(1)))
        .execute(&self.pool)
        .await?;
        Ok(token)
    }

    /// An OPEN invitation (unused, unrevoked, unexpired) for this token.
    pub async fn invite(&self, token: &str) -> Result<Option<Invite>, AccountError> {
        let row = sqlx::query(
            "SELECT * FROM account_invites
              WHERE token_sha256 = $1 AND used_at IS NULL AND revoked_at IS NULL
                AND expires_at > NOW()",
        )
        .bind(token_hash(token))
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(invite_from))
    }

    /// Mark an invitation used. False when it was already used or revoked —
    /// the compare-and-set that makes a token one-use under a race.
    pub async fn mark_invite_used(&self, id: Uuid, account: Uuid) -> Result<bool, AccountError> {
        let n = sqlx::query(
            "UPDATE account_invites SET used_at = NOW(), used_by_account = $2
              WHERE id = $1 AND used_at IS NULL AND revoked_at IS NULL AND expires_at > NOW()",
        )
        .bind(id)
        .bind(account)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(n > 0)
    }

    /// Every invitation of one organization, newest first.
    pub async fn invites_for_org(&self, org: Uuid) -> Result<Vec<Invite>, AccountError> {
        let rows = sqlx::query(
            "SELECT * FROM account_invites WHERE org_id = $1 ORDER BY created_at DESC LIMIT 200",
        )
        .bind(org)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(invite_from).collect())
    }

    pub async fn revoke_invite(&self, org: Uuid, id: Uuid) -> Result<bool, AccountError> {
        let n = sqlx::query(
            "UPDATE account_invites SET revoked_at = NOW()
              WHERE id = $1 AND org_id = $2 AND used_at IS NULL AND revoked_at IS NULL",
        )
        .bind(id)
        .bind(org)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(n > 0)
    }

    // ---- password resets -----------------------------------------------------------

    pub async fn create_password_reset(
        &self,
        account: Uuid,
        created_by: Option<Uuid>,
        ttl_hours: i64,
    ) -> Result<String, AccountError> {
        let token = random_capability();
        sqlx::query(
            "INSERT INTO password_resets
               (id, account_id, token_sha256, created_by_account, created_at, expires_at)
             VALUES ($1,$2,$3,$4,NOW(),$5)",
        )
        .bind(Uuid::new_v4())
        .bind(account)
        .bind(token_hash(&token))
        .bind(created_by)
        .bind(Utc::now() + Duration::hours(ttl_hours.max(1)))
        .execute(&self.pool)
        .await?;
        Ok(token)
    }

    /// The account an open reset token is for, without using it up.
    pub async fn password_reset_account(&self, token: &str) -> Result<Option<Uuid>, AccountError> {
        Ok(sqlx::query_scalar(
            "SELECT account_id FROM password_resets
              WHERE token_sha256 = $1 AND used_at IS NULL AND expires_at > NOW()",
        )
        .bind(token_hash(token))
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Use a reset token: the account it was for, once.
    pub async fn consume_password_reset(&self, token: &str) -> Result<Option<Uuid>, AccountError> {
        Ok(sqlx::query_scalar(
            "UPDATE password_resets SET used_at = NOW()
              WHERE token_sha256 = $1 AND used_at IS NULL AND expires_at > NOW()
              RETURNING account_id",
        )
        .bind(token_hash(token))
        .fetch_optional(&self.pool)
        .await?)
    }

    // ---- definer lookups -------------------------------------------------------------

    pub async fn org_by_slug(&self, slug: &str) -> Result<Option<OrgInfo>, AccountError> {
        let row = sqlx::query("SELECT id, name, slug, suspended FROM korestra_org_by_slug($1)")
            .bind(slug.trim().to_lowercase())
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(org_from))
    }

    pub async fn org_by_id(&self, id: Uuid) -> Result<Option<OrgInfo>, AccountError> {
        let row = sqlx::query("SELECT id, name, slug, suspended FROM korestra_org_by_id($1)")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(org_from))
    }

    pub async fn list_orgs(&self) -> Result<Vec<OrgSummary>, AccountError> {
        let rows = sqlx::query(
            "SELECT id, name, slug, suspended, members, projects, created_at \
             FROM korestra_list_orgs()",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| OrgSummary {
                info: org_from(r),
                members: r.get("members"),
                projects: r.get("projects"),
                created_at: r.get("created_at"),
            })
            .collect())
    }

    /// Organizations the worker serves: shared and not suspended.
    pub async fn active_orgs(&self) -> Result<Vec<Uuid>, AccountError> {
        Ok(
            sqlx::query_scalar("SELECT id FROM korestra_active_tenants()")
                .fetch_all(&self.pool)
                .await?,
        )
    }

    /// The organizations an account belongs to, with its role and status.
    pub async fn memberships(&self, account: Uuid) -> Result<Vec<OrgMembership>, AccountError> {
        let rows = sqlx::query("SELECT * FROM korestra_account_memberships($1)")
            .bind(account)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(|r| OrgMembership {
                org_id: r.get("org_id"),
                org_name: r.get("org_name"),
                org_slug: r.get("org_slug"),
                org_suspended: r.get("org_suspended"),
                principal_id: r.get("principal_id"),
                role: TenantRole::parse(r.get::<String, _>("role").as_str())
                    .unwrap_or(TenantRole::Member),
                status: MembershipStatus::parse(r.get::<String, _>("status").as_str())
                    .unwrap_or(MembershipStatus::Deprovisioned),
            })
            .collect())
    }
}

// ---------------------------------------------------------------------------
// Organization-scoped: each function takes THAT organization's pool.
// ---------------------------------------------------------------------------

/// Create an organization row. `pool` must carry `org` as its tenant: under
/// row-level security that is the only connection allowed to write the row.
pub async fn create_org(
    pool: &PgPool,
    org: TenantId,
    name: &str,
    slug: &str,
    created_by: Option<Uuid>,
) -> Result<(), AccountError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 120 {
        return Err(refused(
            "an organization needs a name (up to 120 characters)",
        ));
    }
    let slug = normalize_slug(slug)?;
    let inserted = sqlx::query(
        "INSERT INTO tenants (id, name, slug, mode, region, policy_version, shared_enabled,
                              platform_org, created_by_account, created_at, updated_at)
         VALUES ($1,$2,$3,'shared','local',1,TRUE,TRUE,$4,NOW(),NOW())",
    )
    .bind(org.as_uuid())
    .bind(name)
    .bind(&slug)
    .bind(created_by)
    .execute(pool)
    .await;
    match inserted {
        Ok(_) => Ok(()),
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => Err(refused(format!(
            "the short name '{slug}' is taken; choose another"
        ))),
        Err(e) => Err(e.into()),
    }
}

pub async fn rename_org(pool: &PgPool, org: TenantId, name: &str) -> Result<(), AccountError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 120 {
        return Err(refused(
            "an organization needs a name (up to 120 characters)",
        ));
    }
    sqlx::query("UPDATE tenants SET name = $2, updated_at = NOW() WHERE id = $1")
        .bind(org.as_uuid())
        .bind(name)
        .execute(pool)
        .await?;
    Ok(())
}

/// Give an organization another short name (checked as a new one is: letters,
/// digits and dashes, unique). `Ok(false)` when another organization has it.
pub async fn set_org_slug(pool: &PgPool, org: TenantId, slug: &str) -> Result<bool, AccountError> {
    let slug = normalize_slug(slug)?;
    let taken: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM tenants WHERE slug = $1 AND id <> $2)")
            .bind(&slug)
            .bind(org.as_uuid())
            .fetch_one(pool)
            .await?;
    if taken {
        return Ok(false);
    }
    sqlx::query("UPDATE tenants SET slug = $2, updated_at = NOW() WHERE id = $1")
        .bind(org.as_uuid())
        .bind(&slug)
        .execute(pool)
        .await?;
    Ok(true)
}

pub async fn set_org_suspended(
    pool: &PgPool,
    org: TenantId,
    suspended: bool,
) -> Result<(), AccountError> {
    sqlx::query(
        "UPDATE tenants SET suspended_at = CASE WHEN $2 THEN NOW() ELSE NULL END,
                updated_at = NOW() WHERE id = $1",
    )
    .bind(org.as_uuid())
    .bind(suspended)
    .execute(pool)
    .await?;
    Ok(())
}

/// Make an account an ACTIVE member of `org` with `role`. Idempotent: an
/// existing principal for the account is reactivated with the new role (a
/// re-invitation after removal is a recorded act, not a second person).
pub async fn add_member(
    pool: &PgPool,
    org: TenantId,
    account: &Account,
    role: TenantRole,
) -> Result<PrincipalId, AccountError> {
    let mut tx = pool.begin().await?;
    let existing: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM principals WHERE tenant_id = $1 AND account_id = $2")
            .bind(org.as_uuid())
            .bind(account.id)
            .fetch_optional(&mut *tx)
            .await?;
    let principal = match existing {
        Some(id) => {
            sqlx::query(
                "UPDATE principals SET status = 'active', role = $3, email = $4,
                        display_name = COALESCE($5, display_name), deprovisioned_at = NULL,
                        updated_at = NOW()
                  WHERE tenant_id = $1 AND id = $2",
            )
            .bind(org.as_uuid())
            .bind(id)
            .bind(role.as_str())
            .bind(&account.email)
            .bind(account.display_name.as_deref())
            .execute(&mut *tx)
            .await?;
            let updated = sqlx::query(
                "UPDATE memberships SET role = $3, status = 'active',
                        accepted_at = COALESCE(accepted_at, NOW()), updated_at = NOW()
                  WHERE tenant_id = $1 AND principal_id = $2",
            )
            .bind(org.as_uuid())
            .bind(id)
            .bind(role.as_str())
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if updated == 0 {
                insert_membership(&mut tx, org, id, account, role).await?;
            }
            id
        }
        None => {
            let id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO principals
                   (tenant_id, id, identity_ref, role, status, subject, email, email_verified,
                    display_name, account_id, created_at, updated_at)
                 VALUES ($1,$2,$3,$4,'active',$5,$6,FALSE,$7,$8,NOW(),NOW())",
            )
            .bind(org.as_uuid())
            .bind(id)
            .bind(format!("account:{}", account.id))
            .bind(role.as_str())
            .bind(account.id.to_string())
            .bind(&account.email)
            .bind(account.display_name.as_deref())
            .bind(account.id)
            .execute(&mut *tx)
            .await?;
            insert_membership(&mut tx, org, id, account, role).await?;
            id
        }
    };
    tx.commit().await?;
    Ok(PrincipalId::from_uuid(principal))
}

async fn insert_membership(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: TenantId,
    principal: Uuid,
    account: &Account,
    role: TenantRole,
) -> Result<(), AccountError> {
    sqlx::query(
        "INSERT INTO memberships
           (tenant_id, principal_id, issuer, subject, role, status, invited_email,
            accepted_at, created_at, updated_at)
         VALUES ($1,$2,$3,$4,$5,'active',$6,NOW(),NOW(),NOW())",
    )
    .bind(org.as_uuid())
    .bind(principal)
    .bind(BUILT_IN_ISSUER)
    .bind(account.id.to_string())
    .bind(role.as_str())
    .bind(&account.email)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Link an existing principal (e.g. one another sign-in created) to an
/// account, so the account's session can resolve it.
pub async fn link_account(
    pool: &PgPool,
    org: TenantId,
    principal: PrincipalId,
    account: Uuid,
) -> Result<(), AccountError> {
    sqlx::query(
        "UPDATE principals SET account_id = $3, updated_at = NOW()
          WHERE tenant_id = $1 AND id = $2 AND (account_id IS NULL OR account_id = $3)",
    )
    .bind(org.as_uuid())
    .bind(principal.as_uuid())
    .bind(account)
    .execute(pool)
    .await?;
    Ok(())
}

/// The account's membership in the organization `pool` serves — re-read on
/// every request, so a changed role or a removal takes effect at once.
pub async fn resolve_member(
    pool: &PgPool,
    account: Uuid,
) -> Result<Option<ResolvedPrincipal>, AccountError> {
    let row = sqlx::query(
        "SELECT p.tenant_id, p.id AS principal_id, m.role, m.status, m.issuer, m.subject,
                p.email, p.display_name
           FROM principals p
           JOIN memberships m ON m.tenant_id = p.tenant_id AND m.principal_id = p.id
          WHERE p.account_id = $1",
    )
    .bind(account)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| ResolvedPrincipal {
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
    }))
}

/// One person in an organization, for the members list.
#[derive(Debug, Clone)]
pub struct MemberRow {
    pub principal_id: Uuid,
    pub account_id: Option<Uuid>,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub role: TenantRole,
    pub status: MembershipStatus,
    pub issuer: String,
    pub projects: Vec<(Uuid, ProjectRole)>,
}

pub async fn list_members(pool: &PgPool) -> Result<Vec<MemberRow>, AccountError> {
    let rows = sqlx::query(
        "SELECT p.id, p.account_id, COALESCE(p.email, m.invited_email) AS email, p.display_name,
                m.role, m.status, m.issuer
           FROM memberships m
           JOIN principals p ON p.tenant_id = m.tenant_id AND p.id = m.principal_id
          ORDER BY lower(COALESCE(p.email, m.invited_email, '')), p.id",
    )
    .fetch_all(pool)
    .await?;
    let grants = sqlx::query(
        "SELECT principal_id, project_id, role FROM project_memberships WHERE status = 'active'",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|r| {
            let id: Uuid = r.get("id");
            MemberRow {
                principal_id: id,
                account_id: r.get("account_id"),
                email: r.get("email"),
                display_name: r.get("display_name"),
                role: TenantRole::parse(r.get::<String, _>("role").as_str())
                    .unwrap_or(TenantRole::Member),
                status: MembershipStatus::parse(r.get::<String, _>("status").as_str())
                    .unwrap_or(MembershipStatus::Deprovisioned),
                issuer: r.get("issuer"),
                projects: grants
                    .iter()
                    .filter(|g| g.get::<Uuid, _>("principal_id") == id)
                    .filter_map(|g| {
                        ProjectRole::parse(g.get::<String, _>("role").as_str())
                            .map(|role| (g.get::<Uuid, _>("project_id"), role))
                    })
                    .collect(),
            }
        })
        .collect())
}

/// The people holding a role in one project.
pub async fn project_members(
    pool: &PgPool,
    project: ProjectId,
) -> Result<Vec<(Uuid, Option<String>, Option<String>, ProjectRole)>, AccountError> {
    let rows = sqlx::query(
        "SELECT p.id, p.email, p.display_name, pm.role
           FROM project_memberships pm
           JOIN principals p ON p.tenant_id = pm.tenant_id AND p.id = pm.principal_id
          WHERE pm.project_id = $1 AND pm.status = 'active'
          ORDER BY lower(COALESCE(p.email, '')), p.id",
    )
    .bind(project.as_uuid())
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .filter_map(|r| {
            ProjectRole::parse(r.get::<String, _>("role").as_str()).map(|role| {
                (
                    r.get::<Uuid, _>("id"),
                    r.get::<Option<String>, _>("email"),
                    r.get::<Option<String>, _>("display_name"),
                    role,
                )
            })
        })
        .collect())
}
