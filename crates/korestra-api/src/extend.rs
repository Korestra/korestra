// SPDX-License-Identifier: Apache-2.0
//! Route extensions: what a program that embeds this crate adds to one of the
//! crate's routes — fields of the request's JSON body the handler does not
//! read, taken first, and fields it adds to the handler's JSON answer.
//!
//! The route gate (`route_actions::gate`) runs them, after it has asked the
//! access policy, around the handler of the route they name.

use std::collections::HashMap;

use axum::body::{to_bytes, Body};
use axum::extract::Request;
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::caller::{ApiError, Caller};
use crate::AppState;

/// The largest body an extension reads.
const MAX_BODY: usize = 16 * 1024 * 1024;

/// What an extension is given: the server's state, who is asking, and the
/// address's named parts (`{id}` → its value).
pub struct Asked<'a> {
    pub state: &'a AppState,
    pub caller: &'a Caller,
    pub params: &'a HashMap<String, String>,
}

/// Runs on the request's JSON body before the handler; what it removes the
/// handler does not see. What it returns is handed to [`After`].
pub type Before =
    for<'a> fn(Asked<'a>, &'a mut Value) -> BoxFuture<'a, Result<Option<Value>, ApiError>>;

/// Runs on the handler's JSON answer when the handler succeeded, with what
/// [`Before`] returned.
pub type After =
    for<'a> fn(Asked<'a>, Option<Value>, &'a mut Value) -> BoxFuture<'a, Result<(), ApiError>>;

/// One addition to one route of the crate.
#[derive(Clone, Copy)]
pub struct RouteExtension {
    pub method: &'static str,
    pub route: &'static str,
    pub before: Option<Before>,
    pub after: Option<After>,
}

/// The extensions `state` has for `method` `route`.
pub fn of(state: &AppState, method: &str, route: &str) -> Vec<RouteExtension> {
    state
        .parts
        .extend
        .iter()
        .filter(|e| e.method == method && e.route == route)
        .copied()
        .collect()
}

/// The named parts of `path` that `route` (`/a/{id}/b`) gives names to.
fn params(route: &str, path: &str) -> HashMap<String, String> {
    route
        .split('/')
        .zip(path.split('/'))
        .filter_map(|(r, p)| {
            let name = r.strip_prefix('{')?.strip_suffix('}')?;
            Some((name.to_string(), p.to_string()))
        })
        .collect()
}

fn failed(e: impl std::fmt::Display) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({"error": "invalid_request", "detail": e.to_string()})),
    )
        .into_response()
}

/// Run `next` with `extensions` around it, as `caller`.
pub async fn run(
    state: &AppState,
    caller: Caller,
    route: &str,
    extensions: Vec<RouteExtension>,
    req: Request,
    next: Next,
) -> Response {
    let (mut parts, body) = req.into_parts();
    let named = params(route, parts.uri.path());
    let asked = || Asked {
        state,
        caller: &caller,
        params: &named,
    };
    let mut notes: Vec<Option<Value>> = Vec::new();
    let body = if extensions.iter().any(|e| e.before.is_some()) {
        let bytes = match to_bytes(body, MAX_BODY).await {
            Ok(b) => b,
            Err(e) => return failed(e),
        };
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(mut json) => {
                for e in &extensions {
                    let note = match e.before {
                        Some(before) => match before(asked(), &mut json).await {
                            Ok(n) => n,
                            Err(e) => return e.into_response(),
                        },
                        None => None,
                    };
                    notes.push(note);
                }
                let out = serde_json::to_vec(&json).unwrap_or_default();
                parts
                    .headers
                    .insert(header::CONTENT_LENGTH, out.len().into());
                Body::from(out)
            }
            // Not JSON: the handler answers it as it would.
            Err(_) => Body::from(bytes),
        }
    } else {
        body
    };
    parts.extensions.insert(caller.clone());
    let response = next.run(Request::from_parts(parts, body)).await;
    if !response.status().is_success() || extensions.iter().all(|e| e.after.is_none()) {
        return response;
    }
    let (mut head, body) = response.into_parts();
    let bytes = match to_bytes(body, MAX_BODY).await {
        Ok(b) => b,
        Err(e) => return failed(e),
    };
    let Ok(mut json) = serde_json::from_slice::<Value>(&bytes) else {
        return Response::from_parts(head, Body::from(bytes));
    };
    for (i, e) in extensions.iter().enumerate() {
        if let Some(after) = e.after {
            let note = notes.get(i).cloned().flatten();
            if let Err(e) = after(asked(), note, &mut json).await {
                return e.into_response();
            }
        }
    }
    let out = serde_json::to_vec(&json).unwrap_or_default();
    head.headers
        .insert(header::CONTENT_LENGTH, out.len().into());
    Response::from_parts(head, Body::from(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_named_parts_of_an_address_are_found() {
        let p = params(
            "/api/v1/projects/{id}/connectors/{connector}",
            "/api/v1/projects/p-1/connectors/github",
        );
        assert_eq!(p["id"], "p-1");
        assert_eq!(p["connector"], "github");
        assert_eq!(p.len(), 2);
    }
}
