// SPDX-License-Identifier: Apache-2.0
//! Collection health route.
//!
//! Counts and statuses come from stored records via
//! `korestra_storage::collection::collection_health`. When no database is
//! configured the endpoint says so honestly (503) instead of reporting zeros
//! as if collection were healthy.

use axum::{extract::State, http::StatusCode, Json};
use serde_json::{json, Value};

use crate::caller::Caller;
use crate::AppState;

pub async fn collection_health_route(
    State(state): State<AppState>,
    caller: Caller,
) -> (StatusCode, Json<Value>) {
    if let Err((code, body)) = state
        .authorize(&caller, None, korestra_domain::authz::Action::ManageSources)
        .await
    {
        return (code, body);
    }
    match &state.pg {
        Some(pool) => match korestra_storage::collection_health(pool).await {
            Ok(health) => (
                StatusCode::OK,
                Json(serde_json::to_value(health).unwrap_or_else(|_| json!({}))),
            ),
            Err(e) => {
                tracing::error!(error = %e, "collection health query failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({
                        "status": "unavailable",
                        "error": "collection health query failed",
                    })),
                )
            }
        },
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "unconfigured",
                "error": "no collection database configured; start `korestra serve --database-url <postgres-url>`",
            })),
        ),
    }
}
