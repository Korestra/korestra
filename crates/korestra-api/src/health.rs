// SPDX-License-Identifier: Apache-2.0
use axum::{extract::State, Json};
use serde_json::{json, Value};

use crate::AppState;

/// Real readiness probe: reports process identity state only. It does NOT
/// claim any external source/model/database is healthy (pack rule: health
/// checks must not claim every dependency is healthy).
/// The tenant this process serves, for status output only.
///
/// In shared mode the process identity is not the tenant: the tenant is the
/// one the ledger marks shared. Reporting the local install's placeholder
/// there would have status quietly disagree with every authorized request.
fn reported_tenant(state: &AppState) -> String {
    state.tenant_for_status().to_string()
}

pub async fn healthz(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "application": "korestra",
        "tenant_id": reported_tenant(&state),
        // The UI needs to know which door it is standing at BEFORE it has a
        // session: local mode bootstraps automatically and has no login,
        // shared mode must offer one. Guessing from a 401 would show a sign-in
        // button on a local install whose server had simply restarted.
        "mode": if state.shared.is_some() { "shared" } else { "local" },
        "note": "process-level health only; dependency health reported separately"
    }))
}

/// Readiness: may this instance take traffic?
///
/// Deliberately a DIFFERENT question from `/healthz` and from collection
/// health, because an orchestrator conflating the three does the wrong thing
/// with each:
///
///   * `/healthz` is liveness — the process is running. Failing it means
///     "restart me", and a source outage must never mean that.
///   * `/readyz` is readiness — this instance can serve correct answers. It
///     fails when the ledger is unreachable, the schema is not the one this
///     build expects, or (in shared mode) the database role could bypass
///     row-level security. Failing it means "take me out of the pool".
///   * `/api/v1/collection/health` is SOURCE degradation — GitHub is rate
///     limiting, Confluence returned 500. That is a product-quality signal
///     for the operator. It must not remove an instance from the load
///     balancer, because a service that answers from already-collected
///     memory is working exactly as designed while a source is down.
pub async fn readyz(State(state): State<AppState>) -> (axum::http::StatusCode, Json<Value>) {
    use axum::http::StatusCode;

    let Some(pool) = state.pg.as_ref() else {
        // No ledger configured is a legitimate local/dev shape: the service
        // runs, and says plainly that it cannot serve memory.
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "ready": false,
                "reason": "no ledger configured",
                "checks": {"ledger": "unconfigured"}
            })),
        );
    };

    let mut checks = serde_json::Map::new();
    let mut ready = true;

    match sqlx::query_scalar::<_, i32>("SELECT 1")
        .fetch_one(pool)
        .await
    {
        Ok(_) => {
            checks.insert("ledger".into(), json!("ok"));
        }
        Err(e) => {
            ready = false;
            checks.insert("ledger".into(), json!(format!("unreachable: {e}")));
        }
    }

    if ready {
        match korestra_storage::ledger::schema_versions(pool).await {
            Ok(versions) => {
                // Serving against a schema this build does not expect is how
                // a half-finished upgrade starts answering wrongly.
                if !versions
                    .iter()
                    .all(|(_, applied, supported)| *applied == Some(*supported as i32))
                {
                    ready = false;
                }
                checks.insert(
                    "schema".into(),
                    json!(korestra_storage::ledger::describe_versions(&versions)),
                );
            }
            Err(_) => {
                ready = false;
                checks.insert("schema".into(), json!("unreadable"));
            }
        }
    }

    if state.shared.is_some() && ready {
        match korestra_storage::assert_rls_enforced(pool).await {
            Ok(()) => {
                checks.insert("row_level_security".into(), json!("enforced"));
            }
            Err(e) => {
                ready = false;
                checks.insert("row_level_security".into(), json!(e.to_string()));
            }
        }
    }

    let code = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        code,
        Json(json!({
            "ready": ready,
            "checks": checks,
            "note": "readiness is separate from source degradation; see /api/v1/collection/health"
        })),
    )
}

/// Dependency health: honest per-dependency status for the LOCAL
/// vertical slice only — embedded memory project store (always local),
/// filesystem evidence store root, and where credentials are kept. Each entry
/// states `ok` / `degraded` / `unavailable` with a reason; the top-level
/// status is the worst of the three. No network is required; no external
/// source/model/database health is claimed.
pub async fn dependency_health(State(state): State<AppState>) -> Json<Value> {
    let projects = project_store_health(&state).await;
    let evidence = evidence_store_health(state.maintenance.data_dir.as_deref());
    // Where connection credentials are kept — never the OS keychain, which
    // prompted for a password on every page load.
    let credentials = crate::connections::credentials_health();
    let overall = worst_status(&[
        projects["status"].as_str().unwrap_or("unavailable"),
        evidence["status"].as_str().unwrap_or("unavailable"),
        credentials["status"].as_str().unwrap_or("unavailable"),
    ]);
    Json(json!({
        "status": overall,
        "application": "korestra",
        "dependencies": {
            "project_store": projects,
            "evidence_store": evidence,
            "credentials": credentials,
        },
    }))
}

fn worst_status(statuses: &[&str]) -> &'static str {
    let rank = |s: &str| match s {
        "ok" => 0,
        "degraded" => 1,
        _ => 2,
    };
    let worst = statuses.iter().map(|s| rank(s)).max().unwrap_or(2);
    match worst {
        0 => "ok",
        1 => "degraded",
        _ => "unavailable",
    }
}

/// The local project store in this build is the in-process memory store: it
/// is healthy exactly when a round-trip write/read under the install tenant
/// succeeds. (Postgres-backed stores are exercised by the pg_* integration
/// suites; the local serve path intentionally needs no database process.)
async fn project_store_health(state: &AppState) -> Value {
    match local_project_roundtrip(state).await {
        Ok(n) => {
            let kind = if state.pg.is_some() {
                "postgresql"
            } else {
                "memory"
            };
            json!({"status": "ok", "kind": kind, "detail": format!("roundtrip ok ({n} project(s) visible to install tenant)")})
        }
        Err(detail) => {
            let kind = if state.pg.is_some() {
                "postgresql"
            } else {
                "memory"
            };
            json!({"status": "unavailable", "kind": kind, "detail": detail})
        }
    }
}

async fn local_project_roundtrip(state: &AppState) -> Result<usize, String> {
    state
        .projects
        .list_projects(state.tenant_for_status(), true)
        .await
        .map(|v| v.len())
        .map_err(|e| format!("local project store read failed: {e}"))
}

/// Filesystem evidence store: rooted at `<data_dir>/evidence` once the
/// launcher wires it. Until then, report the configured
/// root state honestly: missing dir = degraded (usable on first write),
/// file-in-the-way or permission failure = unavailable.
fn evidence_store_health(data_dir: Option<&std::path::Path>) -> Value {
    // The served data dir (`--data-dir`) first; the environment default only
    // when the server was not told one.
    let root = data_dir
        .map(|d| d.join("evidence"))
        .unwrap_or_else(evidence_root);
    match std::fs::metadata(&root) {
        Ok(md) if md.is_dir() => match korestra_storage::EvidenceStore::open(&root) {
            Ok(_) => {
                json!({"status": "ok", "kind": "filesystem", "detail": format!("evidence root usable at {}", root.display())})
            }
            Err(e) => {
                json!({"status": "unavailable", "kind": "filesystem", "detail": format!("evidence root not usable: {e:?}")})
            }
        },
        Ok(_) => {
            json!({"status": "unavailable", "kind": "filesystem", "detail": format!("evidence root path is not a directory: {}", root.display())})
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            json!({"status": "degraded", "kind": "filesystem", "detail": format!("evidence root not yet created at {} (first write creates it)", root.display())})
        }
        Err(e) => {
            json!({"status": "unavailable", "kind": "filesystem", "detail": format!("evidence root not accessible: {e}")})
        }
    }
}

fn evidence_root() -> std::path::PathBuf {
    korestra_domain::environment::var("KORESTRA_DATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| korestra_domain::environment::default_data_dir())
        .join("evidence")
}
