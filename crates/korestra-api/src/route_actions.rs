// SPDX-License-Identifier: Apache-2.0
//! What each route needs, in one table.
//!
//! Every route of the project and organization routers is listed here with
//! what a caller needs to reach it. The gate in front of the handlers asks the
//! access policy before a handler runs; the handlers ask again for what they
//! deliver. A route that is not listed is refused: adding a route means adding
//! its line here.

use axum::extract::{MatchedPath, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use korestra_domain::authz::Action;
use korestra_domain::ProjectId;

use crate::caller::Caller;
use crate::AppState;

/// What a route needs of its caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Declared {
    /// Reachable without a caller: status, and exchanges that carry their
    /// own one-use proof.
    Open,
    /// Any resolved caller. The handler decides what of its own the caller
    /// gets (their chats, their logins).
    Caller,
    /// The caller needs this action, on the project the address names or on
    /// the organization. Asked before the handler runs.
    Needs(Action),
}

/// One line of the table: method, route, what it needs.
pub type RouteAction = (&'static str, &'static str, Declared);

use Declared::{Caller as AnyCaller, Needs, Open};

/// The routes this crate serves.
pub static ROUTES: &[RouteAction] = &[
    // The handler asks (the project's members, or whoever grants its roles).
    ("GET", "/api/v1/projects/{id}/members", AnyCaller),
    (
        "PUT",
        "/api/v1/projects/{id}/members/{principal}",
        AnyCaller,
    ),
    // The handler asks (managing the agent).
    (
        "POST",
        "/api/v1/projects/{id}/agents/{agent}/reveal",
        AnyCaller,
    ),
    // The handler asks (reading or managing the project's sources).
    ("GET", "/api/v1/projects/{id}/slack-dms", AnyCaller),
    ("PUT", "/api/v1/projects/{id}/slack-dms", AnyCaller),
    ("GET", "/api/v1/connectors", AnyCaller),
    ("GET", "/api/v1/openapi.json", AnyCaller),
    ("PUT", "/api/v1/connectors/{id}", AnyCaller),
    ("DELETE", "/api/v1/connectors/{id}", AnyCaller),
    ("POST", "/api/v1/connectors/{id}/test", AnyCaller),
    ("POST", "/api/v1/connectors/{id}/oauth/start", AnyCaller),
    ("GET", "/api/v1/connectors/{id}/oauth/callback", Open),
    (
        "GET",
        "/api/v1/projects/{id}/connectors",
        Needs(Action::ManageProjectSettings),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/connectors/{connector}",
        Needs(Action::ManageProjectSettings),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}/connectors/{connector}/login",
        Needs(Action::ManageProjectSettings),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/connectors/{connector}/test",
        Needs(Action::ManageProjectSettings),
    ),
    ("GET", "/api/v1/projects/{id}/settings", AnyCaller),
    ("PUT", "/api/v1/projects/{id}/settings", AnyCaller),
    ("GET", "/healthz", Open),
    ("GET", "/readyz", Open),
    ("GET", "/api/v1/health/dependencies", Open),
    ("GET", "/api/v1/collection/health", AnyCaller),
    ("GET", "/api/v1/project", Needs(Action::ReadProjectMetadata)),
    ("PUT", "/api/v1/project", AnyCaller),
    (
        "GET",
        "/api/v1/projects/{id}",
        Needs(Action::ReadProjectMetadata),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/archive",
        Needs(Action::ManageSources),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/unarchive",
        Needs(Action::ManageSources),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/exports/preview",
        Needs(Action::Export),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/links",
        Needs(Action::ManageSources),
    ),
    ("GET", "/api/v1/projects/{id}/discovery", AnyCaller),
    ("GET", "/api/v1/projects/{id}/schedule", AnyCaller),
    (
        "PUT",
        "/api/v1/projects/{id}/schedule",
        Needs(Action::ManageSources),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/discovery/run",
        Needs(Action::ManageSources),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}/links/{link_id}",
        Needs(Action::ManageSources),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/manifest",
        Needs(Action::ReadContent),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/uploads",
        Needs(Action::ReadContent),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/uploads/from-chat",
        Needs(Action::ProposeClaim),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/uploads/{upload_id}/content",
        Needs(Action::ReadContent),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/uploads/{upload_id}/read-again",
        Needs(Action::ProposeClaim),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/proposals",
        Needs(Action::ProposeClaim),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/proposals/{proposal_id}/resolve",
        Needs(Action::ReviewDecide),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/delta",
        Needs(Action::ReadContent),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/review/batch",
        Needs(Action::ReviewDecide),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/review/inbox",
        Needs(Action::ReadContent),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/review/submissions",
        Needs(Action::ReviewDecide),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/review/submissions/{submission_id}",
        Needs(Action::ReadContent),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/memory",
        Needs(Action::ReadContent),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/memory",
        Needs(Action::ReviewDecide),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/agent/run",
        Needs(Action::ProposeClaim),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/agent/runs",
        Needs(Action::ReadContent),
    ),
    ("GET", "/api/v1/usage", Needs(Action::ReadProjectMetadata)),
    (
        "GET",
        "/api/v1/projects/{id}/agent/instructions",
        Needs(Action::ReadContent),
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/agent/instructions",
        Needs(Action::ManageSources),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/agent/next-files",
        Needs(Action::ReadContent),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/agent/next-files/{file_id}",
        Needs(Action::ReadContent),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}/agent/next-files/{file_id}",
        Needs(Action::ManageSources),
    ),
    ("GET", "/api/v1/projects/{id}/agent/feedback", AnyCaller),
    (
        "POST",
        "/api/v1/projects/{id}/agent/feedback/{feedback_id}",
        AnyCaller,
    ),
    ("GET", "/api/v1/projects/{id}/agent/sources", AnyCaller),
    (
        "POST",
        "/api/v1/projects/{id}/agent/sources/{source_id}",
        AnyCaller,
    ),
    ("GET", "/api/v1/projects/{id}/agent/learned", AnyCaller),
    ("PUT", "/api/v1/projects/{id}/agent/learned", AnyCaller),
    (
        "POST",
        "/api/v1/projects/{id}/conflicts/verify",
        Needs(Action::ProposeClaim),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/chat-actions/{action}/apply",
        AnyCaller,
    ),
    (
        "PATCH",
        "/api/v1/projects/{id}/chat-actions/{action}",
        AnyCaller,
    ),
    (
        "POST",
        "/api/v1/projects/{id}/chat-actions/{action}/dismiss",
        AnyCaller,
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/search-mode",
        Needs(Action::ManageSources),
    ),
    ("GET", "/api/v1/projects/{id}/memory/versions", AnyCaller),
    ("GET", "/api/v1/projects/{id}/memory/diff", AnyCaller),
    (
        "GET",
        "/api/v1/projects/{id}/memory/rebuild",
        Needs(Action::ReadContent),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/memory/rebuild",
        Needs(Action::ApproveRelease),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/distill",
        Needs(Action::ReadContent),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/distill",
        Needs(Action::ProposeClaim),
    ),
    ("GET", "/api/v1/models", Needs(Action::ReadProjectMetadata)),
    (
        "GET",
        "/api/v1/projects/{id}/notifications",
        Needs(Action::ReviewDecide),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/activity",
        Needs(Action::ManageProjectSettings),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/notifications/read",
        Needs(Action::ReviewDecide),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/search",
        Needs(Action::Search),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/references/search",
        Needs(Action::Search),
    ),
    ("POST", "/api/v1/projects/{id}/answers", Needs(Action::Ask)),
    ("POST", "/api/v1/projects/{id}/chat", AnyCaller),
    ("GET", "/api/v1/projects/{id}/agents", AnyCaller),
    ("POST", "/api/v1/projects/{id}/agents", AnyCaller),
    ("GET", "/api/v1/projects/{id}/agents/{agent}", AnyCaller),
    (
        "GET",
        "/api/v1/projects/{id}/agents/{agent}/runs",
        AnyCaller,
    ),
    (
        "POST",
        "/api/v1/projects/{id}/agents/{agent}/runs",
        AnyCaller,
    ),
    (
        "GET",
        "/api/v1/projects/{id}/agents/{agent}/schedules",
        AnyCaller,
    ),
    (
        "POST",
        "/api/v1/projects/{id}/agents/{agent}/schedules",
        AnyCaller,
    ),
    (
        "PUT",
        "/api/v1/projects/{id}/agents/{agent}/schedules/{schedule}",
        AnyCaller,
    ),
    (
        "POST",
        "/api/v1/projects/{id}/chats/{session_id}/approvals/{approval_id}",
        AnyCaller,
    ),
    (
        "POST",
        "/api/v1/projects/{id}/chats/{session_id}/questions/{question_id}",
        AnyCaller,
    ),
    ("GET", "/api/v1/projects/{id}/excludes", AnyCaller),
    (
        "PUT",
        "/api/v1/projects/{id}/excludes",
        Needs(Action::ManageProjectSettings),
    ),
    ("GET", "/api/v1/variables", AnyCaller),
    ("PUT", "/api/v1/variables", AnyCaller),
    (
        "GET",
        "/api/v1/projects/{id}/set-aside",
        Needs(Action::ReadContent),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/set-aside/decide",
        Needs(Action::ReviewDecide),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/coverage",
        Needs(Action::ReadContent),
    ),
    ("GET", "/api/v1/projects/{id}/brief", AnyCaller),
    ("GET", "/api/v1/projects/{id}/loops", AnyCaller),
    ("POST", "/api/v1/projects/{id}/loops", AnyCaller),
    (
        "POST",
        "/api/v1/projects/{id}/loops/{loop_id}/dismiss",
        AnyCaller,
    ),
    ("GET", "/api/v1/projects/{id}/freshness", AnyCaller),
    ("PUT", "/api/v1/projects/{id}/freshness", AnyCaller),
    (
        "GET",
        "/api/v1/projects/{id}/repo-map",
        Needs(Action::ReadContent),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/clip",
        Needs(Action::ManageSources),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/intent/check",
        Needs(Action::ReadContent),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/model/local-test",
        Needs(Action::ManageProjectSettings),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/model/test",
        Needs(Action::ManageProjectSettings),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/rag",
        Needs(Action::ReadProjectMetadata),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/rag/convert",
        Needs(Action::ManageProjectSettings),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/rag/models",
        Needs(Action::ManageProjectSettings),
    ),
    ("POST", "/api/v1/projects/{id}/brief/seen", AnyCaller),
    ("GET", "/api/v1/projects/{id}/chats", AnyCaller),
    ("POST", "/api/v1/projects/{id}/chats", AnyCaller),
    ("GET", "/api/v1/projects/{id}/chats/{session_id}", AnyCaller),
    (
        "POST",
        "/api/v1/projects/{id}/chats/{session_id}/messages",
        AnyCaller,
    ),
    (
        "GET",
        "/api/v1/projects/{id}/chats/{session_id}/files/{file_id}",
        AnyCaller,
    ),
    (
        "GET",
        "/api/v1/projects/{id}/chats/{session_id}/events",
        AnyCaller,
    ),
    (
        "POST",
        "/api/v1/projects/{id}/chats/{session_id}/stop",
        AnyCaller,
    ),
    (
        "POST",
        "/api/v1/projects/{id}/chats/{session_id}/compact",
        AnyCaller,
    ),
    ("POST", "/api/v1/projects/{id}/chat-attachments", AnyCaller),
    (
        "GET",
        "/api/v1/projects/{id}/chat-attachments/{file_id}",
        AnyCaller,
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}/chat-attachments/{file_id}",
        AnyCaller,
    ),
    (
        "POST",
        "/api/v1/projects/{id}/revoke",
        Needs(Action::Revoke),
    ),
    (
        "GET",
        "/api/v1/projects/{id}/claims/{claim_id}/history",
        Needs(Action::ReadContent),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/contexts",
        Needs(Action::ReadContent),
    ),
    ("GET", "/api/v1/maintenance/status", Needs(Action::Operate)),
    ("POST", "/api/v1/maintenance/backup", Needs(Action::Operate)),
    (
        "POST",
        "/api/v1/maintenance/backups/verify",
        Needs(Action::Operate),
    ),
    (
        "POST",
        "/api/v1/maintenance/service/preview",
        Needs(Action::Operate),
    ),
    ("GET", "/api/v1/connections", AnyCaller),
    ("DELETE", "/api/v1/connections/{provider}", AnyCaller),
    ("PUT", "/api/v1/connectors/apps/{platform}", AnyCaller),
    ("GET", "/api/v1/mcp-servers", AnyCaller),
    ("PUT", "/api/v1/mcp-servers", AnyCaller),
    ("PUT", "/api/v1/mcp-servers/{name}/always-allow", AnyCaller),
    ("POST", "/api/v1/mcp-servers/{name}/test", AnyCaller),
    ("GET", "/api/v1/tools", AnyCaller),
    ("PUT", "/api/v1/tools", AnyCaller),
    ("POST", "/api/v1/bootstrap", Open),
    ("POST", "/api/v1/session", Open),
    ("GET", "/api/v1/objects/{tenant}/{digest}", AnyCaller),
    ("POST", "/api/v1/auth/logout", Open),
    ("GET", "/api/v1/auth/me", Open),
    (
        "POST",
        "/api/v1/admin/members/{principal}",
        Needs(Action::ManageMembers),
    ),
    (
        "POST",
        "/api/v1/admin/members/{principal}/deprovision",
        Needs(Action::ManageMembers),
    ),
    (
        "POST",
        "/api/v1/admin/service-identities",
        Needs(Action::ManageTenant),
    ),
    (
        "DELETE",
        "/api/v1/projects/{id}",
        Needs(Action::ManageTenant),
    ),
    (
        "PATCH",
        "/api/v1/projects/{id}",
        Needs(Action::ManageSources),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/uploads",
        Needs(Action::ProposeClaim),
    ),
    (
        "POST",
        "/api/v1/projects/{id}/agent/next-files",
        Needs(Action::ManageSources),
    ),
    ("PUT", "/api/v1/projects/{id}/agents/{agent}", AnyCaller),
    ("DELETE", "/api/v1/projects/{id}/agents/{agent}", AnyCaller),
    (
        "DELETE",
        "/api/v1/projects/{id}/agents/{agent}/schedules/{schedule}",
        AnyCaller,
    ),
    ("PUT", "/api/v1/projects/{id}/chats/{session_id}", AnyCaller),
    (
        "DELETE",
        "/api/v1/projects/{id}/chats/{session_id}",
        AnyCaller,
    ),
];

/// The line for a method and a route, in this crate's table or in the tables
/// the parts brought.
pub fn declared(state: &AppState, method: &str, route: &str) -> Option<Declared> {
    let find = |table: &[RouteAction]| {
        table
            .iter()
            .find(|(m, r, _)| *m == method && *r == route)
            .map(|(_, _, d)| *d)
    };
    find(ROUTES)
        .or_else(|| find(state.directory().declared()))
        .or_else(|| state.parts.declared.iter().find_map(|t| find(t)))
}

fn refusal(code: StatusCode, error: &str, detail: String) -> Response {
    (
        code,
        Json(serde_json::json!({"error": error, "detail": detail})),
    )
        .into_response()
}

/// The gate in front of every handler: the route must be in the table, and
/// where the table names an action the policy is asked for it first.
pub async fn gate(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let Some(route) = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_string())
    else {
        // No route matched: the router answers 404 itself.
        return next.run(req).await;
    };
    let method = req.method().as_str().to_string();
    let needs = match declared(&state, &method, &route) {
        Some(d) => d,
        // HEAD is answered by the GET route.
        None if method == "HEAD" => match declared(&state, "GET", &route) {
            Some(d) => d,
            None => return unlisted(&method, &route),
        },
        None => return unlisted(&method, &route),
    };
    let extensions = crate::extend::of(&state, &method, &route);
    let Needs(action) = needs else {
        if extensions.is_empty() || needs == Open {
            return next.run(req).await;
        }
        let (parts, body) = req.into_parts();
        let caller = match parts.extensions.get::<Caller>() {
            Some(c) => c.clone(),
            None => match state.callers().resolve(&state, &parts).await {
                Ok(c) => c,
                Err(e) => return e.into_response(),
            },
        };
        let req = Request::from_parts(parts, body);
        return crate::extend::run(&state, caller, &route, extensions, req, next).await;
    };
    let (mut parts, body) = req.into_parts();
    let caller = match parts.extensions.get::<Caller>() {
        Some(c) => c.clone(),
        None => match state.callers().resolve(&state, &parts).await {
            Ok(c) => c,
            Err(e) => return e.into_response(),
        },
    };
    // The project the address names. An id that does not parse is the
    // handler's to answer.
    let project = match parts.uri.path().strip_prefix("/api/v1/projects/") {
        Some(rest) => match rest
            .split('/')
            .next()
            .and_then(|s| s.parse::<uuid::Uuid>().ok())
        {
            Some(id) => Some(ProjectId::from_uuid(id)),
            None => return next.run(Request::from_parts(parts, body)).await,
        },
        None => None,
    };
    if let Err(e) = state.authorize(&caller, project, action).await {
        return e.into_response();
    }
    // A deleted project delivers nothing: its content routes answer 404. Its
    // own record stays readable, saying it is deleted (the projects list and
    // its detail pane show that state).
    let own_record = route == "/api/v1/projects/{id}";
    if let (Some(project), Some(pool), false) = (project, state.pg.clone(), own_record) {
        let lifecycle = korestra_storage::lifecycle::ProjectLifecycleService::new(pool)
            .state(caller.context.tenant_id, project)
            .await;
        if matches!(
            lifecycle,
            Ok(korestra_storage::lifecycle::LifecycleState::Deleted)
        ) {
            return refusal(
                StatusCode::NOT_FOUND,
                "project_not_found",
                "project not found".to_string(),
            );
        }
    }
    if !extensions.is_empty() {
        let req = Request::from_parts(parts, body);
        return crate::extend::run(&state, caller, &route, extensions, req, next).await;
    }
    parts.extensions.insert(caller);
    next.run(Request::from_parts(parts, body)).await
}

fn unlisted(method: &str, route: &str) -> Response {
    refusal(
        StatusCode::FORBIDDEN,
        "route_not_classified",
        format!("{method} {route} is not in the table of what each route needs"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `.route(…)` of the routers this crate composes has its line.
    #[test]
    fn every_route_of_the_routers_is_in_the_table() {
        let mut missing = Vec::new();
        for (file, text) in [
            ("lib.rs", include_str!("lib.rs")),
            ("routes.rs", include_str!("routes.rs")),
            ("shared.rs", include_str!("shared.rs")),
        ] {
            let product = text.split("#[cfg(test)]").next().unwrap_or("");
            let mut rest = product;
            while let Some(at) = rest.find(".route(") {
                rest = &rest[at + ".route(".len()..];
                // The call ends at its closing parenthesis.
                let mut depth = 1;
                let call_end = rest
                    .char_indices()
                    .find(|&(_, c)| {
                        match c {
                            '(' => depth += 1,
                            ')' => depth -= 1,
                            _ => {}
                        }
                        depth == 0
                    })
                    .map_or(rest.len(), |(i, _)| i);
                let call = &rest[..call_end];
                let route = if call.trim_start().starts_with('"') {
                    let open = call.find('"').unwrap();
                    let close = call[open + 1..].find('"').unwrap();
                    call[open + 1..open + 1 + close].to_string()
                } else {
                    continue;
                };
                for (method, token) in [
                    ("GET", "get("),
                    ("POST", "post("),
                    ("PUT", "put("),
                    ("DELETE", "delete("),
                    ("PATCH", "patch("),
                ] {
                    if !call.contains(token) {
                        continue;
                    }
                    let listed = ROUTES.iter().any(|(m, r, _)| *m == method && *r == route);
                    if !listed {
                        missing.push(format!("{file}: {method} {route}"));
                    }
                }
            }
        }
        assert!(
            missing.is_empty(),
            "routes without a line in route_actions::ROUTES: {missing:#?}"
        );
    }

    /// The crate's table lists only routes the crate's own routers mount:
    /// a route that moved to another table leaves this one.
    #[test]
    fn every_line_of_the_table_is_a_route_of_the_crate() {
        let product: String = [
            include_str!("lib.rs"),
            include_str!("routes.rs"),
            include_str!("shared.rs"),
        ]
        .iter()
        .map(|t| t.split("#[cfg(test)]").next().unwrap_or(""))
        .collect();
        let stale: Vec<String> = ROUTES
            .iter()
            .filter(|(_, route, _)| !product.contains(&format!("\"{route}\"")))
            .map(|(m, r, _)| format!("{m} {r}"))
            .collect();
        assert!(
            stale.is_empty(),
            "lines for routes no router of the crate has: {stale:#?}"
        );
    }

    #[test]
    fn the_table_has_no_line_twice() {
        let mut seen = std::collections::BTreeSet::new();
        for (method, route, _) in ROUTES {
            assert!(
                seen.insert((method, route)),
                "{method} {route} is listed twice"
            );
        }
    }
}
