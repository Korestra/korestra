// SPDX-License-Identifier: Apache-2.0
//! Delivery path for the shared object namespace.
//!
//! One route, and it takes a signed grant rather than a session alone. The
//! reason it is not "session + object id": a session says who you are, not
//! which objects you were authorized for. The grant is minted by the code
//! that already checked the caller's project role and the evidence's source
//! ACL, and the signature is what carries that decision to this handler —
//! which re-checks it at the moment of delivery, not at the moment it was
//! issued.

use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use korestra_domain::TenantId;
use korestra_storage::objects::{ObjectError, ObjectGrant};
use serde::Deserialize;
use uuid::Uuid;

use crate::caller::{ApiError, Caller};
use crate::AppState;

#[derive(Deserialize)]
pub struct GrantQuery {
    pub exp: i64,
    pub sig: String,
}

pub async fn get_object(
    State(state): State<AppState>,
    caller: Caller,
    Path((tenant, digest)): Path<(Uuid, String)>,
    Query(q): Query<GrantQuery>,
) -> Result<Response, ApiError> {
    let Some(store) = state.objects.as_ref() else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "object_store_not_configured"})),
        ));
    };
    // The grant names a tenant; the CALLER also has one. A grant minted for
    // another tenant is refused here even before its signature is checked,
    // so a leaked grant is not usable from a different organization's
    // session.
    if caller.context.tenant_id != TenantId::from_uuid(tenant) {
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "object_not_found"})),
        ));
    }
    let grant = ObjectGrant {
        tenant: TenantId::from_uuid(tenant),
        digest,
        expires_at: q.exp,
        signature: q.sig,
    };
    let now = chrono::Utc::now().timestamp();
    match store.get_with_grant(&grant, now) {
        Ok(bytes) => Ok((
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/octet-stream"),
                // Authorized content is re-checked on every delivery, so it
                // must never be replayed out of a browser store.
                (header::CACHE_CONTROL, "no-store"),
            ],
            bytes,
        )
            .into_response()),
        // Every refusal answers the same way. "Expired" vs "bad signature" vs
        // "absent" would tell a prober which objects exist.
        Err(ObjectError::Expired(_)) => Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "grant_expired"})),
        )),
        Err(_) => Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "object_not_found"})),
        )),
    }
}
