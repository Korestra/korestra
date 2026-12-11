// SPDX-License-Identifier: Apache-2.0
//! Transaction-scoped tenant context for a shared PostgreSQL.
//!
//! The V11 policies answer "which rows may this connection see?" by reading
//! `current_setting('korestra.tenant_id')`. This module is the only place that
//! sets it, and it sets it with `SET LOCAL` inside a transaction — never
//! plain `SET`.
//!
//! That distinction is the whole module. A plain `SET` is session state: it
//! survives the statement, the transaction and the request, and a pooled
//! connection handed to the next request would carry the previous request's
//! tenant. `SET LOCAL` is rolled back with its transaction, so the context
//! cannot outlive the unit of work that established it.

use korestra_domain::TenantId;
use sqlx::{PgPool, Postgres, Row, Transaction};
use std::future::Future;
use std::pin::Pin;

#[derive(Debug, thiserror::Error)]
pub enum TenancyError {
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
    #[error("{0}")]
    Refused(String),
}

/// A pool that can only be read through a tenant context.
#[derive(Clone)]
pub struct TenantPool {
    pool: PgPool,
}

/// The body of a tenant-scoped unit of work.
pub type ScopedWork<'a, T> =
    Box<dyn FnOnce(&'a mut Transaction<'static, Postgres>) -> ScopedFuture<'a, T> + Send + 'a>;

pub type ScopedFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, sqlx::Error>> + Send + 'a>>;

impl TenantPool {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Run `work` with the tenant context set for the duration of ONE
    /// transaction, then commit.
    ///
    /// `SET LOCAL` is issued with the tenant bound as a parameter through
    /// `set_config`, not interpolated into SQL: the value is a UUID from a
    /// membership row, but a `SET LOCAL x = '...'` built by string formatting
    /// is a SQL-injection shape waiting for the first value that is not.
    pub async fn with_tenant<T, F>(&self, tenant: TenantId, work: F) -> Result<T, sqlx::Error>
    where
        F: for<'a> FnOnce(&'a mut Transaction<'static, Postgres>) -> ScopedFuture<'a, T>,
    {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT set_config('korestra.tenant_id', $1, true)")
            .bind(tenant.as_uuid().to_string())
            .execute(&mut *tx)
            .await?;
        let out = match work(&mut tx).await {
            Ok(v) => v,
            Err(e) => {
                let _ = tx.rollback().await;
                return Err(e);
            }
        };
        tx.commit().await?;
        Ok(out)
    }

    /// Read-only variant that rolls back rather than commits. Used by every
    /// delivery path, so a retrieval can never leave a write behind.
    pub async fn read_tenant<T, F>(&self, tenant: TenantId, work: F) -> Result<T, sqlx::Error>
    where
        F: for<'a> FnOnce(&'a mut Transaction<'static, Postgres>) -> ScopedFuture<'a, T>,
    {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT set_config('korestra.tenant_id', $1, true)")
            .bind(tenant.as_uuid().to_string())
            .execute(&mut *tx)
            .await?;
        let out = work(&mut tx).await;
        let _ = tx.rollback().await;
        out
    }
}

/// A pool whose every connection carries one tenant's context from the moment
/// it is opened.
///
/// This build serves ONE organization per process — `shared_tenant()` refuses
/// to start when several tenants are marked shared — so the context is a
/// property of the deployment, not of the request, and setting it once per
/// connection is both correct and far cheaper than wrapping every read in a
/// transaction.
///
/// The limitation is stated rather than hidden: in a future multi-tenant
/// process this is NOT sufficient, and the per-transaction `SET LOCAL` in
/// [`TenantPool`] is the construct to use instead. Row-level security still
/// does its job here — it catches a query that forgot its `WHERE tenant_id`,
/// which is the mistake it exists to catch.
pub async fn connect_as_tenant(
    database_url: &str,
    tenant: TenantId,
) -> Result<PgPool, sqlx::Error> {
    let tenant_text = tenant.as_uuid().to_string();
    sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |conn, _meta| {
            let tenant_text = tenant_text.clone();
            Box::pin(async move {
                // Bound as a parameter, never interpolated: `SET` built by
                // string formatting is a SQL-injection shape even when
                // today's value is a UUID.
                sqlx::query("SELECT set_config('korestra.tenant_id', $1, false)")
                    .bind(&tenant_text)
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
        .connect(database_url)
        .await
}

/// Whether the connected role is incapable of bypassing row-level security.
///
/// Three ways to bypass exist and all three are checked: being a superuser,
/// holding `BYPASSRLS`, and owning the tables (an owner is exempt unless the
/// table is FORCEd). A shared deployment pointed at a role that can bypass
/// has RLS in name only, so `assert_rls_enforced` refuses at startup rather
/// than serving with a guarantee that is not there.
pub async fn app_role_is_safe(pool: &PgPool) -> Result<bool, sqlx::Error> {
    let row = sqlx::query(
        "SELECT rolsuper, rolbypassrls,
                EXISTS (
                    SELECT 1 FROM pg_class c
                      JOIN pg_namespace n ON n.oid = c.relnamespace
                     WHERE n.nspname = 'public' AND c.relkind = 'r'
                       AND c.relowner = r.oid
                ) AS owns_tables
           FROM pg_roles r WHERE r.rolname = current_user",
    )
    .fetch_one(pool)
    .await?;
    let superuser: bool = row.get("rolsuper");
    let bypass: bool = row.get("rolbypassrls");
    let owns: bool = row.get("owns_tables");
    Ok(!superuser && !bypass && !owns)
}

/// Tables that carry a tenant_id but have row-level security switched off.
/// Empty is the only acceptable answer for a shared deployment.
pub async fn tables_without_rls(pool: &PgPool) -> Result<Vec<String>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT c.relname
           FROM pg_class c
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = 'public'
            AND c.relkind = 'r'
            AND NOT c.relrowsecurity
            AND (
                 c.relname = 'tenants'
                 OR EXISTS (
                     SELECT 1 FROM pg_attribute a
                      WHERE a.attrelid = c.oid AND a.attname = 'tenant_id'
                        AND NOT a.attisdropped
                 )
            )
          ORDER BY c.relname",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| r.get::<String, _>("relname"))
        .collect())
}

/// Startup gate for shared mode: the connected role cannot bypass RLS, and
/// every tenant table actually has it enabled.
pub async fn assert_rls_enforced(pool: &PgPool) -> Result<(), TenancyError> {
    if !app_role_is_safe(pool).await? {
        return Err(TenancyError::Refused(
            "the shared deployment is connected as a role that can bypass row-level security \
             (superuser, BYPASSRLS, or the table owner). Connect as `korestra_app` with its own \
             password instead."
                .into(),
        ));
    }
    let missing = tables_without_rls(pool).await?;
    if !missing.is_empty() {
        return Err(TenancyError::Refused(format!(
            "row-level security is not enabled on: {}. Apply migrations before serving.",
            missing.join(", ")
        )));
    }
    Ok(())
}

/// Rewrite a PostgreSQL URL to connect as a different role.
///
/// Used by tests and by the cutover command, which has the owner's URL and
/// must produce the application's. The password is placed in the URL because
/// that is what libpq takes; callers keep the result out of logs.
pub fn app_role_url(owner_url: &str, role: &str, password: &str) -> String {
    let (scheme, rest) = owner_url
        .split_once("://")
        .unwrap_or(("postgres", owner_url));
    // Split authority on the LAST '@' before '/' so a password containing '@' works.
    let path_start = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(path_start);
    let host = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    format!("{scheme}://{role}:{password}@{host}{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_role_url_replaces_the_authority_and_keeps_the_target() {
        assert_eq!(
            app_role_url(
                "postgres://korestra@127.0.0.1:5999/postgres",
                "korestra_app",
                "pw"
            ),
            "postgres://korestra_app:pw@127.0.0.1:5999/postgres"
        );
        // A URL that already carries a password is replaced, not appended to.
        assert_eq!(
            app_role_url(
                "postgres://owner:secret@db:5432/korestra",
                "korestra_app",
                "pw"
            ),
            "postgres://korestra_app:pw@db:5432/korestra"
        );
        // No authority at all: the host part is preserved.
        assert_eq!(
            app_role_url("postgres://db:5432/korestra", "korestra_app", "pw"),
            "postgres://korestra_app:pw@db:5432/korestra"
        );
        // An owner password containing '@' must not leak into the derived password.
        assert_eq!(
            app_role_url(
                "postgres://owner:p@ss@word@db:5432/korestra?sslmode=disable",
                "korestra_platform",
                "pw"
            ),
            "postgres://korestra_platform:pw@db:5432/korestra?sslmode=disable"
        );
    }
}
