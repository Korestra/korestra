// SPDX-License-Identifier: Apache-2.0
//! The routes of the product, grouped by area.
//!
//! Each function returns the routes of one area as a router fragment over
//! [`AppState`]. The two ways to serve compose the fragments with their own
//! guards ([`crate::local_router`], [`crate::shared_router`]); a program that
//! embeds the server mounts the same fragments and adds its own routes through
//! [`crate::parts::Parts`].
//!
//! What each route needs of its caller is listed in [`crate::route_actions`].

use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post};
use axum::Router;

use crate::*;

/// The project: set it up, read and change it, archive it, export it.
pub fn projects() -> Router<AppState> {
    Router::new()
        .route(
            "/api/v1/project",
            get(projects::get_the_project).put(projects::put_the_project),
        )
        .route(
            "/api/v1/projects/{id}",
            get(projects::get_project)
                .patch(projects::update_project)
                .delete(lifecycle::delete_project),
        )
        .route(
            "/api/v1/projects/{id}/archive",
            post(lifecycle::archive_project),
        )
        .route(
            "/api/v1/projects/{id}/unarchive",
            post(lifecycle::unarchive_project),
        )
        .route(
            "/api/v1/projects/{id}/exports/preview",
            post(lifecycle::export_preview),
        )
        .route(
            "/api/v1/projects/{id}/manifest",
            get(projects::get_manifest),
        )
}

/// What the project reads: its links, uploads, discovery and schedule, the places it never reads.
pub fn sources() -> Router<AppState> {
    Router::new()
        .route("/api/v1/projects/{id}/links", post(projects::add_link))
        // Whether the project's Slack account reads its holder's DMs.
        .route(
            "/api/v1/projects/{id}/slack-dms",
            get(projects::get_slack_dms).put(projects::put_slack_dms),
        )
        .route(
            "/api/v1/projects/{id}/discovery",
            get(discovery::get_discovery),
        )
        .route(
            "/api/v1/projects/{id}/schedule",
            get(schedule::get_schedule).put(schedule::put_schedule),
        )
        .route(
            "/api/v1/projects/{id}/discovery/run",
            post(discovery::run_discovery),
        )
        .route(
            "/api/v1/projects/{id}/links/{link_id}",
            axum::routing::delete(projects::delete_link),
        )
        .route(
            "/api/v1/projects/{id}/uploads",
            get(uploads::list_uploads)
                .post(uploads::create_upload)
                .layer(DefaultBodyLimit::max(uploads::body_limit())),
        )
        .route(
            "/api/v1/projects/{id}/uploads/from-chat",
            post(uploads::create_from_chat),
        )
        .route(
            "/api/v1/projects/{id}/uploads/{upload_id}/content",
            get(uploads::get_upload_content),
        )
        .route(
            "/api/v1/projects/{id}/uploads/{upload_id}/read-again",
            post(uploads::read_again),
        )
        // Places the project's agents never read.
        .route(
            "/api/v1/projects/{id}/excludes",
            get(excludes::get_excludes).put(excludes::put_excludes),
        )
        .route(
            "/api/v1/projects/{id}/coverage",
            get(coverage::get_coverage),
        )
        .route(
            "/api/v1/projects/{id}/freshness",
            get(freshness::get_freshness).put(freshness::put_freshness),
        )
        .route("/api/v1/projects/{id}/repo-map", get(repo_map::get_map))
        .route("/api/v1/projects/{id}/clip", post(clip::clip))
        .route(
            "/api/v1/projects/{id}/intent/check",
            post(intent::post_check),
        )
}

/// Chat: conversations, their messages, files and events, and what a turn waits on.
pub fn chat() -> Router<AppState> {
    Router::new()
        .route("/api/v1/models", get(llm::list_chat_models))
        .route("/api/v1/projects/{id}/chat", post(chat::chat))
        .route(
            "/api/v1/projects/{id}/chats/{session_id}/approvals/{approval_id}",
            post(chat::answer_approval),
        )
        // A question the turn waits on.
        .route(
            "/api/v1/projects/{id}/chats/{session_id}/questions/{question_id}",
            post(chat::answer_question),
        )
        .route(
            "/api/v1/projects/{id}/chats",
            get(chat::list_chats).post(chat::create_chat),
        )
        .route(
            "/api/v1/projects/{id}/chats/{session_id}",
            get(chat::get_chat)
                .put(chat::rename_chat)
                .delete(chat::delete_chat),
        )
        .route(
            "/api/v1/projects/{id}/chats/{session_id}/messages",
            post(chat::send_chat_message),
        )
        .route(
            "/api/v1/projects/{id}/chats/{session_id}/files/{file_id}",
            get(chat::download_chat_file),
        )
        .route(
            "/api/v1/projects/{id}/chats/{session_id}/events",
            get(chat::chat_events),
        )
        .route(
            "/api/v1/projects/{id}/chats/{session_id}/stop",
            post(chat::stop_chat),
        )
        .route(
            "/api/v1/projects/{id}/chats/{session_id}/compact",
            post(chat::compact_chat),
        )
        .route(
            "/api/v1/projects/{id}/chat-attachments",
            post(chat_attachments::upload)
                .layer(DefaultBodyLimit::max(chat_attachments::max_upload_bytes())),
        )
        .route(
            "/api/v1/projects/{id}/chat-attachments/{file_id}",
            get(chat_attachments::download).delete(chat_attachments::delete),
        )
}

/// The inbox: proposals and their review, what was set aside, actions a chat proposed.
pub fn inbox() -> Router<AppState> {
    Router::new()
        .route(
            "/api/v1/projects/{id}/proposals",
            post(review::create_proposal),
        )
        .route(
            "/api/v1/projects/{id}/proposals/{proposal_id}/resolve",
            post(review::resolve_proposal),
        )
        .route("/api/v1/projects/{id}/delta", get(review::get_delta))
        .route(
            "/api/v1/projects/{id}/review/batch",
            post(review::batch_review),
        )
        .route("/api/v1/projects/{id}/review/inbox", get(inbox::get_inbox))
        .route(
            "/api/v1/projects/{id}/review/submissions",
            post(inbox::create_submission),
        )
        .route(
            "/api/v1/projects/{id}/review/submissions/{submission_id}",
            get(inbox::get_submission),
        )
        .route(
            "/api/v1/projects/{id}/chat-actions/{action}/apply",
            post(chat_actions::apply_action),
        )
        .route(
            "/api/v1/projects/{id}/chat-actions/{action}",
            axum::routing::patch(chat_actions::update_draft),
        )
        .route(
            "/api/v1/projects/{id}/chat-actions/{action}/dismiss",
            post(chat_actions::dismiss_action),
        )
        .route(
            "/api/v1/projects/{id}/set-aside",
            get(set_aside::get_set_aside),
        )
        .route(
            "/api/v1/projects/{id}/set-aside/decide",
            post(set_aside::post_decide),
        )
}

/// Project memory: statements, versions, rebuilds, questions answered from it.
pub fn memory() -> Router<AppState> {
    Router::new()
        .route(
            "/api/v1/projects/{id}/memory",
            get(memory::get_memory).post(inbox::rewrite_memory_now),
        )
        .route(
            "/api/v1/projects/{id}/search-mode",
            axum::routing::put(projects::put_search_mode),
        )
        .route(
            "/api/v1/projects/{id}/memory/versions",
            get(memory::get_versions),
        )
        .route("/api/v1/projects/{id}/memory/diff", get(memory::get_diff))
        .route(
            "/api/v1/projects/{id}/memory/rebuild",
            get(rebuild::rebuild_status).post(rebuild::start_rebuild),
        )
        .route(
            "/api/v1/projects/{id}/distill",
            get(distill::distill_status).post(distill::start_distill),
        )
        .route("/api/v1/projects/{id}/search", post(answers::search))
        .route(
            "/api/v1/projects/{id}/references/search",
            post(answers::search_references),
        )
        .route("/api/v1/projects/{id}/answers", post(answers::ask))
        .route("/api/v1/projects/{id}/brief", get(brief::get_brief))
        .route(
            "/api/v1/projects/{id}/loops",
            get(open_loops::get_loops).post(open_loops::post_loop),
        )
        .route(
            "/api/v1/projects/{id}/loops/{loop_id}/dismiss",
            post(open_loops::dismiss_loop),
        )
        .route("/api/v1/projects/{id}/brief/seen", post(brief::post_seen))
        .route("/api/v1/projects/{id}/revoke", post(answers::revoke_claim))
        .route(
            "/api/v1/projects/{id}/claims/{claim_id}/history",
            get(answers::claim_history),
        )
        .route(
            "/api/v1/projects/{id}/contexts",
            post(contexts::compile_context),
        )
}

/// The project agent and custom agents: runs, instructions, schedules.
pub fn agents() -> Router<AppState> {
    Router::new()
        // The administrator reads the value of one of an agent's variables.
        .route(
            "/api/v1/projects/{id}/agents/{agent}/reveal",
            post(custom_agents::reveal_value),
        )
        .route(
            "/api/v1/projects/{id}/agent/run",
            post(project_agent::start_agent_run),
        )
        .route(
            "/api/v1/projects/{id}/agent/runs",
            get(project_agent::list_agent_runs),
        )
        .route(
            "/api/v1/projects/{id}/agent/instructions",
            get(project_agent::get_instructions).put(project_agent::put_instructions),
        )
        .route(
            "/api/v1/projects/{id}/agent/next-files",
            get(next_files::list_files)
                .post(next_files::create_file)
                .layer(DefaultBodyLimit::max(uploads::body_limit())),
        )
        .route(
            "/api/v1/projects/{id}/agent/next-files/{file_id}",
            get(next_files::get_file).delete(next_files::delete_file),
        )
        .route(
            "/api/v1/projects/{id}/agent/feedback",
            get(agent_feedback::get_feedback),
        )
        .route(
            "/api/v1/projects/{id}/agent/feedback/{feedback_id}",
            post(agent_feedback::post_feedback_status),
        )
        .route(
            "/api/v1/projects/{id}/agent/sources",
            get(agent_sources::get_sources),
        )
        .route(
            "/api/v1/projects/{id}/agent/sources/{source_id}",
            post(agent_sources::post_source_status),
        )
        .route(
            "/api/v1/projects/{id}/agent/learned",
            get(agent_feedback::get_learned).put(agent_feedback::put_learned),
        )
        .route(
            "/api/v1/projects/{id}/conflicts/verify",
            post(project_agent::verify_conflicts),
        )
        // Custom agents: definitions, runs, schedules.
        .route(
            "/api/v1/projects/{id}/agents",
            get(custom_agents::list_agents).post(custom_agents::create_agent),
        )
        .route(
            "/api/v1/projects/{id}/agents/{agent}",
            get(custom_agents::get_agent)
                .put(custom_agents::update_agent)
                .delete(custom_agents::delete_agent),
        )
        .route(
            "/api/v1/projects/{id}/agents/{agent}/runs",
            get(custom_agents::list_runs).post(custom_agents::start_run),
        )
        .route(
            "/api/v1/projects/{id}/agents/{agent}/schedules",
            get(custom_agents::list_schedules).post(custom_agents::create_schedule),
        )
        .route(
            "/api/v1/projects/{id}/agents/{agent}/schedules/{schedule}",
            axum::routing::put(custom_agents::update_schedule)
                .delete(custom_agents::delete_schedule),
        )
}

/// What happened: the activity record and notifications.
pub fn activity() -> Router<AppState> {
    Router::new()
        .route(
            "/api/v1/projects/{id}/notifications",
            get(notify::list_notifications),
        )
        .route(
            "/api/v1/projects/{id}/activity",
            get(activity::get_activity),
        )
        .route(
            "/api/v1/projects/{id}/notifications/read",
            post(notify::mark_read),
        )
}

/// Model usage.
pub fn usage() -> Router<AppState> {
    Router::new().route("/api/v1/usage", get(model_usage::get_usage))
}

/// The project's settings and variables, and tests of its model.
pub fn settings() -> Router<AppState> {
    Router::new()
        // A project's credentials, model and knobs:
        // set by its project admin in shared mode; the environment, shown
        // read-only, in local mode.
        .route(
            "/api/v1/projects/{id}/settings",
            get(settings::get_project_settings).put(settings::put_project_settings),
        )
        // Project variables every command gets (local mode: the install's).
        .route(
            "/api/v1/variables",
            get(variables::get_variables).put(variables::put_variables),
        )
        .route(
            "/api/v1/projects/{id}/model/local-test",
            post(llm::test_local_endpoint),
        )
        .route(
            "/api/v1/projects/{id}/model/test",
            post(llm::test_project_model),
        )
        .route("/api/v1/projects/{id}/rag", get(rag::get_rag_status))
        .route(
            "/api/v1/projects/{id}/rag/convert",
            post(rag::start_rag_conversion),
        )
        .route(
            "/api/v1/projects/{id}/rag/models",
            post(rag::list_rag_embedding_models),
        )
}

/// Connectors: a project's sources and their sign-ins.
pub fn connectors() -> Router<AppState> {
    Router::new()
        .route(
            "/api/v1/connectors/{id}/oauth/start",
            post(connector_oauth::start),
        )
        .route(
            "/api/v1/connectors/{id}/oauth/callback",
            get(connector_oauth::callback),
        )
        .route(
            "/api/v1/projects/{id}/connectors",
            get(connectors::get_project),
        )
        .route(
            "/api/v1/projects/{id}/connectors/{connector}",
            axum::routing::put(connectors::put_project),
        )
        .route(
            "/api/v1/projects/{id}/connectors/{connector}/login",
            axum::routing::delete(connectors::delete_project_login),
        )
        .route(
            "/api/v1/projects/{id}/connectors/{connector}/test",
            post(connectors::test_project),
        )
}

/// Health, readiness and maintenance.
pub fn status() -> Router<AppState> {
    Router::new()
        .route("/healthz", get(health::healthz))
        .route("/readyz", get(health::readyz))
        .route(
            "/api/v1/health/dependencies",
            get(health::dependency_health),
        )
        .route(
            "/api/v1/collection/health",
            get(collection::collection_health_route),
        )
        .route("/api/v1/maintenance/status", get(maintenance::status))
        .route(
            "/api/v1/maintenance/backup",
            post(maintenance::create_backup),
        )
        .route(
            "/api/v1/maintenance/backups/verify",
            post(maintenance::verify_backup),
        )
        .route(
            "/api/v1/maintenance/service/preview",
            post(maintenance::service_preview),
        )
        .route("/api/v1/openapi.json", get(openapi::serve_openapi))
}

/// The caller's own connector logins: without sign-in, the installation's.
pub fn own_logins() -> Router<AppState> {
    Router::new()
        // Connectors: the caller's own logins (local: the
        // install's; shared: the person's), sign-in, and a project's
        // connectors.
        .route("/api/v1/connectors", get(connectors::list_install))
        .route(
            "/api/v1/connectors/{id}",
            axum::routing::put(connectors::put_own).delete(connectors::delete_own),
        )
        .route("/api/v1/connectors/{id}/test", post(connectors::test_own))
}

/// Every area: the routes both ways to serve have.
pub fn product() -> Router<AppState> {
    Router::new()
        .merge(projects())
        .merge(sources())
        .merge(chat())
        .merge(inbox())
        .merge(memory())
        .merge(agents())
        .merge(activity())
        .merge(usage())
        .merge(settings())
        .merge(connectors())
        .merge(status())
}
