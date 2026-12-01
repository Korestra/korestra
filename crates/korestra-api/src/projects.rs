// SPDX-License-Identifier: Apache-2.0
use std::str::FromStr;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use korestra_domain::{Project, ProjectError, ProjectId, ProjectManifest, Slug};
use korestra_storage::lifecycle::{LifecycleState, ProjectLifecycleService};
use korestra_storage::project_links::{LinkError, StoredLink};
use korestra_storage::ProjectStoreError;
use serde::{Deserialize, Serialize};

use crate::caller::Caller;
use crate::AppState;

/// A new project: a name, what it is about, and where agents should start.
/// Korestra chooses the folder;
/// the slug follows the name unless one is given.
#[derive(Debug, Deserialize)]
pub struct CreateProjectRequest {
    pub name: String,
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub links: Vec<String>,
    /// Connectors to turn on. Left out: in
    /// local mode every connector the install is signed in to, in shared
    /// mode none — beyond the kinds the links name, which are always on.
    #[serde(default)]
    pub connectors: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateProjectRequest {
    pub expected_version: u32,
    pub name: Option<String>,
    pub slug: Option<String>,
    pub description: Option<String>,
    pub archived: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct AddLinkRequest {
    pub url: String,
}

#[derive(Debug, Serialize)]
pub struct ErrorResponse {
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ErrorResponse {
    pub fn new(msg: impl Into<String>) -> Self {
        Self {
            error: msg.into(),
            detail: None,
        }
    }

    pub(crate) fn with_detail(error: &str, detail: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            detail: Some(detail.into()),
        }
    }
}

type Refusal = (StatusCode, Json<ErrorResponse>);

fn internal(e: impl std::fmt::Display) -> Refusal {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse::new(e.to_string())),
    )
}

/// A slug from a name: lowercase words joined by hyphens.
fn slug_from_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out: String = out.trim_end_matches('-').chars().take(60).collect();
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() {
        "project".into()
    } else {
        out
    }
}

/// Korestra's own folder for a project: `<data dir>/projects/<id>`, or a folder
/// under the system temporary directory when no data directory is known.
pub(crate) fn project_folder(state: &AppState, id: ProjectId) -> std::path::PathBuf {
    crate::inbox::project_folder(state, *id.as_uuid()).unwrap_or_else(|| {
        std::env::temp_dir()
            .join("korestra-projects")
            .join(id.to_string())
    })
}

/// `PROJECT.md` in the project's folder: what it is about and where it reads
/// from. Best effort — the ledger is canonical.
fn write_project_file(folder: &std::path::Path, project: &Project, links: &[StoredLink]) {
    let mut text = format!("# {}\n\n", project.name);
    if !project.description.trim().is_empty() {
        text.push_str(project.description.trim());
        text.push_str("\n\n");
    }
    text.push_str("## Sources\n\n");
    if links.is_empty() {
        text.push_str("No links yet.\n");
    }
    for l in links {
        text.push_str(&format!("- {} — {}\n", l.label, l.url));
    }
    if let Err(e) = std::fs::create_dir_all(folder)
        .and_then(|_| std::fs::write(folder.join("PROJECT.md"), text))
    {
        eprintln!("PROJECT.md for {} not written: {e}", project.slug);
    }
}

/// A project's links as it keeps them.
pub async fn links_of(state: &AppState, project: &Project) -> Result<Vec<StoredLink>, Refusal> {
    match state.pg.as_ref() {
        Some(pool) => {
            korestra_storage::project_links::list_links(pool, project.tenant_id, project.id)
                .await
                .map_err(internal)
        }
        None => Ok(Vec::new()),
    }
}

/// Authorization gate for the routes in this module.
///
/// `AppState::authorize` answers in the API's generic JSON error shape; these
/// routes answer in `ErrorResponse`. The translation lives here so every
/// route in the file goes through one call and none of them can forget it.
pub async fn gate(
    state: &AppState,
    caller: &Caller,
    project: Option<ProjectId>,
    action: korestra_domain::authz::Action,
) -> Result<(), (StatusCode, Json<ErrorResponse>)> {
    state
        .authorize(caller, project, action)
        .await
        .map_err(|(code, body)| {
            let detail = body
                .0
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("not permitted")
                .to_string();
            (
                code,
                Json(ErrorResponse::new(format!(
                    "{} is not permitted for this caller ({detail})",
                    action.as_str()
                ))),
            )
        })
}

/// A project as READ paths serve it: the registry row plus the lifecycle
/// state the SQL ledger recorded.
///
/// `projects.archived` is a registry preference; `project_lifecycle.state` is
/// the canonical operational state, and a DELETED project also carries
/// `archived = true`. Serving only the flag let the UI present a deleted
/// project as merely archived, complete with an "Unarchive" control that
/// could never succeed. The flag stays in the payload (nothing is renamed);
/// `lifecycle` is what a caller should believe.
#[derive(Debug, Serialize)]
pub struct ProjectView {
    #[serde(flatten)]
    pub project: Project,
    pub lifecycle: &'static str,
    /// Where the project's agents start.
    pub links: Vec<StoredLink>,
    /// `links` (only what the person gave; the default) or `dynamic` (the
    /// links first, then anywhere the owner's tokens read).
    pub search_mode: String,
    /// What the caller may do in it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access: Option<serde_json::Value>,
}

impl ProjectView {
    /// Without a SQL ledger there is no lifecycle table, so the registry flag
    /// is all that exists: report `archived`/`active` and never invent
    /// `deleted`, which that mode cannot represent.
    fn from_flag(project: Project) -> Self {
        let lifecycle = if project.archived {
            LifecycleState::Archived.as_str()
        } else {
            LifecycleState::Active.as_str()
        };
        Self {
            project,
            lifecycle,
            links: Vec::new(),
            search_mode: "links".into(),
            access: None,
        }
    }

    /// A project with the lifecycle the ledger records for it.
    pub fn with_state(project: Project, state: Option<LifecycleState>) -> Self {
        match state {
            Some(s) => Self {
                project,
                lifecycle: s.as_str(),
                links: Vec::new(),
                search_mode: "links".into(),
                access: None,
            },
            None => Self::from_flag(project),
        }
    }

    /// The view as this server shows it: where people sign in, the folder on
    /// the server is not theirs to know.
    pub fn for_server(mut self, shared: bool) -> Self {
        if shared {
            self.project.local_path = String::new();
        }
        self
    }
}

/// Make a project from a name, a description and links, with its folder, its
/// links' sources and the maker's role on it.
pub async fn make_project(
    state: &AppState,
    caller: &Caller,
    req: CreateProjectRequest,
) -> Result<ProjectView, (StatusCode, Json<ErrorResponse>)> {
    gate(
        state,
        caller,
        None,
        korestra_domain::authz::Action::ManageTenant,
    )
    .await?;
    let name = req.name.trim().to_string();
    if name.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::new("a project needs a name")),
        ));
    }
    let slug_text = req
        .slug
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| slug_from_name(&name));
    let slug = Slug::parse(&slug_text).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::new(format!("invalid slug: {e}"))),
        )
    })?;
    // Every link is understood before anything is created.
    // A field may hold several links, pasted together.
    let mut parsed: Vec<korestra_domain::ProjectLink> = Vec::new();
    let mut given = Vec::new();
    for entry in &req.links {
        given.extend(korestra_domain::parse_links(entry).map_err(|e| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(ErrorResponse::with_detail("invalid_link", e)),
            )
        })?);
    }
    for link in given {
        let same = |l: &korestra_domain::ProjectLink| {
            l.provider == link.provider
                && l.container.eq_ignore_ascii_case(&link.container)
                && l.page_id == link.page_id
        };
        if !parsed.iter().any(same) {
            parsed.push(link);
        }
    }
    if !parsed.is_empty() && state.pg.is_none() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse::with_detail(
                "ledger_unavailable",
                "links need the ledger database",
            )),
        ));
    }

    // The folder is Korestra's; its name is the project's id, known only now.
    let mut project = Project::new(
        caller.context.tenant_id,
        name,
        slug,
        &std::env::temp_dir().display().to_string(),
        vec![],
        vec![],
    )
    .map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::new(e.to_string())),
        )
    })?;
    let folder = project_folder(state, project.id);
    project.local_path = folder.display().to_string();
    project.description = req.description.trim().to_string();

    state
        .projects
        .create_project(&project)
        .await
        .map_err(|e| match e {
            ProjectStoreError::DuplicateSlug(s) => (
                StatusCode::CONFLICT,
                Json(ErrorResponse::new(format!("duplicate slug: {s}"))),
            ),
            other => internal(other),
        })?;

    // Who gets which role on it is the directory's to say.
    state
        .directory()
        .project_made(state, caller, &project)
        .await
        .map_err(|(code, body)| {
            let detail = body.0.to_string();
            (code, Json(ErrorResponse::new(detail)))
        })?;

    let mut links = Vec::new();
    if let Some(pool) = state.pg.as_ref() {
        for link in &parsed {
            match korestra_storage::project_links::add_link(
                pool,
                project.tenant_id,
                project.id,
                link,
            )
            .await
            {
                Ok(l) => links.push(l),
                // The same link twice in one form: once is enough.
                Err(LinkError::Duplicate(_)) => {}
                Err(e) => return Err(internal(e)),
            }
        }
        let tenant = *project.tenant_id.as_uuid();
        match &req.connectors {
            Some(ids) => {
                let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
                crate::connectors::enable(pool, tenant, *project.id.as_uuid(), &ids, None)
                    .await
                    .map_err(internal)?;
            }
            None if state.shared.is_none() => {
                crate::connectors::enable_connected(pool, tenant, *project.id.as_uuid())
                    .await
                    .map_err(internal)?;
            }
            None => {}
        }
        crate::settings::forget_project(tenant, *project.id.as_uuid());
        let slack: Vec<(uuid::Uuid, String)> = links
            .iter()
            .filter(|l| l.kind == "slack_channel")
            .map(|l| (l.id, l.container.clone()))
            .collect();
        name_slack_channels(state, pool, &project, &slack).await;
    }
    write_project_file(&folder, &project, &links);

    // The create response has the same shape as a read, so a client never
    // has to special-case the project it just made. A new project is active
    // by construction — nothing has archived or deleted it.
    let mut view = ProjectView::from_flag(project).for_server(state.shared.is_some());
    view.links = links;
    Ok(view)
}

/// The installation's project: the one made when it was set up.
pub async fn the_project(
    state: &AppState,
    tenant: korestra_domain::TenantId,
) -> Result<Option<Project>, (StatusCode, Json<ErrorResponse>)> {
    let all = state
        .projects
        .list_projects(tenant, true)
        .await
        .map_err(internal)?;
    let states = match state.pg.clone() {
        Some(pool) => ProjectLifecycleService::new(pool)
            .states(tenant)
            .await
            .map_err(internal)?,
        None => Default::default(),
    };
    Ok(all
        .into_iter()
        .filter(|p| states.get(p.id.as_uuid()).copied() != Some(LifecycleState::Deleted))
        .min_by_key(|p| p.created_at))
}

/// `GET /api/v1/project`: the project, or 404 before it is set up.
pub async fn get_the_project(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<ProjectView>, (StatusCode, Json<ErrorResponse>)> {
    gate(
        &state,
        &caller,
        None,
        korestra_domain::authz::Action::ReadProjectMetadata,
    )
    .await?;
    match the_project(&state, caller.context.tenant_id).await? {
        Some(p) => {
            // Where people sign in, what the caller may do in it, as the
            // project list says it.
            let access = match state.shared.is_some() {
                true => state.access(&caller, p.id).await,
                false => None,
            };
            let Json(mut view) = get_project(State(state), caller, Path(p.id.to_string())).await?;
            view.access = access;
            Ok(Json(view))
        }
        None => Err((
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::with_detail(
                "not_set_up",
                "this installation has no project yet: set it up first",
            )),
        )),
    }
}

/// `PUT /api/v1/project`: set the project up from a name, a description and
/// links; afterwards, change its name and description and add links.
pub async fn put_the_project(
    State(state): State<AppState>,
    caller: Caller,
    Json(req): Json<CreateProjectRequest>,
) -> Result<(StatusCode, Json<ProjectView>), (StatusCode, Json<ErrorResponse>)> {
    let Some(existing) = the_project(&state, caller.context.tenant_id).await? else {
        let view = make_project(&state, &caller, req).await?;
        return Ok((StatusCode::CREATED, Json(view)));
    };
    let id = existing.id.to_string();
    let name = Some(req.name.trim().to_string()).filter(|n| !n.is_empty() && *n != existing.name);
    let description =
        Some(req.description.trim().to_string()).filter(|d| *d != existing.description);
    if name.is_some() || description.is_some() {
        let _updated = update_project(
            State(state.clone()),
            caller.clone(),
            Path(id.clone()),
            Json(UpdateProjectRequest {
                expected_version: existing.settings_version,
                name,
                slug: None,
                description,
                archived: None,
            }),
        )
        .await?;
    }
    // Each entry whole: several links may be pasted in one, and one that is
    // no link is quoted whole.
    for url in req.links.iter().filter(|l| !l.trim().is_empty()).cloned() {
        match add_link(
            State(state.clone()),
            caller.clone(),
            Path(id.clone()),
            Json(AddLinkRequest { url }),
        )
        .await
        {
            Ok(_) => {}
            // A link the project already has: once is enough.
            Err((StatusCode::CONFLICT, _)) => {}
            Err(e) => return Err(e),
        }
    }
    let view = get_project(State(state), caller, Path(id)).await?;
    Ok((StatusCode::OK, view))
}

pub async fn get_project(
    State(state): State<AppState>,
    caller: Caller,
    Path(id_str): Path<String>,
) -> Result<Json<ProjectView>, (StatusCode, Json<ErrorResponse>)> {
    let proj_id = ProjectId::from_str(&id_str).map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("project not found")),
        )
    })?;
    gate(
        &state,
        &caller,
        Some(proj_id),
        korestra_domain::authz::Action::ReadProjectMetadata,
    )
    .await?;
    let not_found = || {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("project not found")),
        )
    };
    // Where people sign in, a project nobody gave the caller is not theirs to
    // see, by id no more than in the list: an organization owner or admin
    // sees it to grant roles.
    if state.shared.is_some()
        && matches!(caller.principal, crate::caller::CallerPrincipal::Human(_))
    {
        let access = state.access(&caller, proj_id).await;
        let shown = access
            .as_ref()
            .is_some_and(|a| a["read"] == true || a["org_admin"] == true);
        if !shown {
            return Err(not_found());
        }
    }

    let opt = state
        .projects
        .get_project(caller.context.tenant_id, proj_id)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse::new(e.to_string())),
            )
        })?;

    match opt {
        Some(p) => {
            let lifecycle = match state.pg.clone() {
                Some(pool) => Some(
                    ProjectLifecycleService::new(pool)
                        .state(caller.context.tenant_id, proj_id)
                        .await
                        .map_err(|e| {
                            (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(ErrorResponse::new(e.to_string())),
                            )
                        })?,
                ),
                None => None,
            };
            let links = links_of(&state, &p).await?;
            let mut view = ProjectView::with_state(p, lifecycle).for_server(state.shared.is_some());
            view.links = links;
            if let Some(pool) = state.pg.as_ref() {
                view.search_mode = search_mode(
                    pool,
                    *caller.context.tenant_id.as_uuid(),
                    *proj_id.as_uuid(),
                )
                .await;
            }
            Ok(Json(view))
        }
        None => Err((
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("project not found")),
        )),
    }
}

pub async fn update_project(
    State(state): State<AppState>,
    caller: Caller,
    Path(id_str): Path<String>,
    Json(req): Json<UpdateProjectRequest>,
) -> Result<Json<Project>, (StatusCode, Json<ErrorResponse>)> {
    let proj_id = ProjectId::from_str(&id_str).map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("project not found")),
        )
    })?;
    gate(
        &state,
        &caller,
        Some(proj_id),
        korestra_domain::authz::Action::ManageSources,
    )
    .await?;

    let mut project = match state
        .projects
        .get_project(caller.context.tenant_id, proj_id)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse::new(e.to_string())),
            )
        })? {
        Some(p) => p,
        None => {
            return Err((
                StatusCode::NOT_FOUND,
                Json(ErrorResponse::new("project not found")),
            ));
        }
    };

    let parsed_slug = if let Some(ref s) = req.slug {
        Some(Slug::parse(s).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::new(format!("invalid slug: {e}"))),
            )
        })?)
    } else {
        None
    };

    project
        .update_settings(
            req.expected_version,
            korestra_domain::ProjectSettingsUpdate {
                name: req.name,
                slug: parsed_slug,
                description: req.description.map(|d| d.trim().to_string()),
                archived: req.archived,
                ..Default::default()
            },
        )
        .map_err(|e| match e {
            ProjectError::StaleSettingsVersion { expected, actual } => (
                StatusCode::CONFLICT,
                Json(ErrorResponse::new(format!(
                    "stale settings update: expected {expected}, actual {actual}"
                ))),
            ),
            other => (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::new(other.to_string())),
            ),
        })?;

    state
        .projects
        .update_project(&project, req.expected_version)
        .await
        .map_err(|e| match e {
            ProjectStoreError::StaleSettingsVersion { expected, actual } => (
                StatusCode::CONFLICT,
                Json(ErrorResponse::new(format!(
                    "stale settings update: expected {expected}, actual {actual}"
                ))),
            ),
            ProjectStoreError::DuplicateSlug(s) => (
                StatusCode::CONFLICT,
                Json(ErrorResponse::new(format!("duplicate slug: {s}"))),
            ),
            other => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse::new(other.to_string())),
            ),
        })?;
    let links = links_of(&state, &project).await?;
    write_project_file(&project_folder(&state, project.id), &project, &links);

    if state.shared.is_some() {
        project.local_path = String::new();
    }
    Ok(Json(project))
}

/// Where Korestra looks for this project: `links` (the default) or `dynamic`.
pub async fn search_mode(pool: &sqlx::PgPool, tenant: uuid::Uuid, project: uuid::Uuid) -> String {
    sqlx::query_scalar("SELECT search_mode FROM projects WHERE tenant_id = $1 AND id = $2")
        .bind(tenant)
        .bind(project)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| "links".to_string())
}

/// Whether Korestra's agents may look beyond the project's links: the project
/// says `dynamic` and `KORESTRA_WIDE_SEARCH` (a project setting in shared mode) is
/// not off. Shared mode too since its credentials became the project's own.
pub async fn searches_widely(pool: &sqlx::PgPool, tenant: uuid::Uuid, project: uuid::Uuid) -> bool {
    crate::references::wide_search_enabled()
        && search_mode(pool, tenant, project).await == "dynamic"
}

#[derive(Debug, Deserialize)]
pub struct SearchModeRequest {
    pub mode: String,
}

/// `PUT /api/v1/projects/{id}/search-mode` `{"mode": "links" | "dynamic"}`.
pub async fn put_search_mode(
    State(state): State<AppState>,
    caller: Caller,
    Path(id_str): Path<String>,
    Json(req): Json<SearchModeRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ErrorResponse>)> {
    let proj_id = ProjectId::from_str(&id_str).map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("project not found")),
        )
    })?;
    gate(
        &state,
        &caller,
        Some(proj_id),
        korestra_domain::authz::Action::ManageSources,
    )
    .await?;
    let mode = req.mode.trim().to_ascii_lowercase();
    if mode != "links" && mode != "dynamic" {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::new(
                "mode must be 'links' (only the sources you gave) or 'dynamic' (your \
                 sources first, then anywhere your tokens read)",
            )),
        ));
    }
    let Some(pool) = state.pg.as_ref() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse::new("no database is connected")),
        ));
    };
    let changed = sqlx::query(
        "UPDATE projects SET search_mode = $3, updated_at = NOW()
          WHERE tenant_id = $1 AND id = $2",
    )
    .bind(caller.context.tenant_id.as_uuid())
    .bind(proj_id.as_uuid())
    .bind(&mode)
    .execute(pool)
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse::new(e.to_string())),
        )
    })?
    .rows_affected();
    if changed == 0 {
        return Err((
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("project not found")),
        ));
    }
    Ok(Json(serde_json::json!({
        "search_mode": mode,
        "shared_mode_stays_in_links": false,
    })))
}

#[derive(Debug, Deserialize)]
pub struct SlackDmsRequest {
    pub include: bool,
}

/// `GET /api/v1/projects/{id}/slack-dms`: whether the project agent reads the
/// owner's Slack group DMs for this project.
pub async fn get_slack_dms(
    State(state): State<AppState>,
    caller: Caller,
    Path(id_str): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ErrorResponse>)> {
    slack_dms_reply(&state, &caller, &id_str, None).await
}

/// `PUT /api/v1/projects/{id}/slack-dms` `{"include": true | false}`: the
/// project agent's Slack DMs and group DMs, in every mode — one-to-one ones
/// too, each conversation once. Local mode: the owner's, and the source
/// becomes personal. Shared mode: the project's Slack account (its project
/// admin's), and the source stays the project's — a personal one would be
/// in nobody else's scope.
pub async fn put_slack_dms(
    State(state): State<AppState>,
    caller: Caller,
    Path(id_str): Path<String>,
    Json(req): Json<SlackDmsRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ErrorResponse>)> {
    slack_dms_reply(&state, &caller, &id_str, Some(req.include)).await
}

async fn slack_dms_reply(
    state: &AppState,
    caller: &Caller,
    id_str: &str,
    set: Option<bool>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ErrorResponse>)> {
    let proj_id = ProjectId::from_str(id_str).map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("project not found")),
        )
    })?;
    gate(
        state,
        caller,
        Some(proj_id),
        if set.is_some() {
            korestra_domain::authz::Action::ManageSources
        } else {
            korestra_domain::authz::Action::ReadContent
        },
    )
    .await?;
    let Some(pool) = state.pg.as_ref() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse::new("no database is connected")),
        ));
    };
    let failed = |e: korestra_storage::sources::SourceError| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse::new(e.to_string())),
        )
    };
    let tenant = caller.context.tenant_id;
    if let Some(on) = set {
        let changed = korestra_storage::sources::set_slack_dms(
            pool,
            tenant,
            proj_id,
            on,
            state.shared.is_none(),
        )
        .await
        .map_err(failed)?;
        if changed == 0 && on {
            return Err((
                StatusCode::CONFLICT,
                Json(ErrorResponse::new(
                    "this project has no Slack source: add a Slack link first",
                )),
            ));
        }
    }
    let (sources, with_dms) = korestra_storage::sources::slack_dms(pool, tenant, proj_id)
        .await
        .map_err(failed)?;
    Ok(Json(serde_json::json!({
        "slack_sources": sources,
        "include": sources > 0 && with_dms == sources,
        // DMs are read with the owner's own Slack sign-in,
        // never a bot.
        "reads_as_you": crate::connections::slack_person(tenant).await.is_some(),
        "shared": state.shared.is_some(),
    })))
}

pub async fn get_manifest(
    State(state): State<AppState>,
    caller: Caller,
    Path(id_str): Path<String>,
) -> Result<Json<ProjectManifest>, (StatusCode, Json<ErrorResponse>)> {
    let proj_id = ProjectId::from_str(&id_str).map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("project not found")),
        )
    })?;
    gate(
        &state,
        &caller,
        Some(proj_id),
        korestra_domain::authz::Action::ReadContent,
    )
    .await?;

    let mut project = match state
        .projects
        .get_project(caller.context.tenant_id, proj_id)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse::new(e.to_string())),
            )
        })? {
        Some(p) => p,
        None => {
            return Err((
                StatusCode::NOT_FOUND,
                Json(ErrorResponse::new("project not found")),
            ));
        }
    };
    if state.shared.is_some() {
        project.local_path = String::new();
    }

    // Components were removed from the product; the manifest
    // keeps its shape with none.
    let manifest = ProjectManifest::from_project(&project, &[]);
    Ok(Json(manifest))
}

async fn existing(state: &AppState, caller: &Caller, id_str: &str) -> Result<Project, Refusal> {
    let not_found = || {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("project not found")),
        )
    };
    let proj_id = ProjectId::from_str(id_str).map_err(|_| not_found())?;
    gate(
        state,
        caller,
        Some(proj_id),
        korestra_domain::authz::Action::ManageSources,
    )
    .await?;
    state
        .projects
        .get_project(caller.context.tenant_id, proj_id)
        .await
        .map_err(internal)?
        .ok_or_else(not_found)
}

fn ledger(state: &AppState) -> Result<sqlx::PgPool, Refusal> {
    state.pg.clone().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse::with_detail(
                "ledger_unavailable",
                "links need the ledger database",
            )),
        )
    })
}

/// `POST /api/v1/projects/{id}/links` — add a link; its container is read
/// from the next collection pass.
pub async fn add_link(
    State(state): State<AppState>,
    caller: Caller,
    Path(id_str): Path<String>,
    Json(req): Json<AddLinkRequest>,
) -> Result<(StatusCode, Json<StoredLink>), Refusal> {
    let project = existing(&state, &caller, &id_str).await?;
    let pool = ledger(&state)?;
    // Several links may come pasted together: each is understood before any
    // is added, and one already linked does not stop the others.
    let parsed = korestra_domain::parse_links(&req.url).map_err(|e| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(ErrorResponse::with_detail("invalid_link", e)),
        )
    })?;
    if parsed.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(ErrorResponse::with_detail("invalid_link", "empty link")),
        ));
    }
    let mut first = None;
    let mut duplicates = Vec::new();
    let mut slack_channels = Vec::new();
    for link in &parsed {
        match korestra_storage::project_links::add_link(&pool, project.tenant_id, project.id, link)
            .await
        {
            Ok(stored) => {
                if stored.kind == "slack_channel" {
                    slack_channels.push((stored.id, stored.container.clone()));
                }
                first.get_or_insert(stored);
            }
            Err(LinkError::Duplicate(what)) => duplicates.push(what),
            Err(other) => return Err(internal(other)),
        }
    }
    // A link turned its connector on.
    crate::settings::forget_project(*project.tenant_id.as_uuid(), *project.id.as_uuid());
    name_slack_channels(&state, &pool, &project, &slack_channels).await;
    let Some(stored) = first else {
        return Err((
            StatusCode::CONFLICT,
            Json(ErrorResponse::with_detail(
                "duplicate_link",
                format!("{} already linked", duplicates.join(", ")),
            )),
        ));
    };
    let links = links_of(&state, &project).await?;
    write_project_file(&project_folder(&state, project.id), &project, &links);
    Ok((StatusCode::CREATED, Json(stored)))
}

/// Name new Slack channel links by the channel (`#general`) when the
/// project's own Slack login can read it; a channel it cannot read keeps its
/// id. A few seconds at most:
/// the link is added either way.
async fn name_slack_channels(
    state: &AppState,
    pool: &sqlx::PgPool,
    project: &korestra_domain::Project,
    channels: &[(uuid::Uuid, String)],
) {
    if channels.is_empty() {
        return;
    }
    let tenant = *project.tenant_id.as_uuid();
    let scope = crate::settings::project_model_scope(
        pool,
        tenant,
        *project.id.as_uuid(),
        state.shared.is_some(),
    )
    .await
    .ok()
    .flatten();
    crate::settings::maybe_scoped(scope, async {
        let live = crate::live::LiveConnectors::fresh(project.tenant_id).await;
        for (id, channel) in channels {
            let ask = async {
                for as_user in [true, false] {
                    if let Ok(Some(name)) =
                        crate::live::LiveSources::slack_channel_name(&live, channel, as_user).await
                    {
                        return Some(name);
                    }
                }
                None
            };
            if let Ok(Some(name)) =
                tokio::time::timeout(std::time::Duration::from_secs(5), ask).await
            {
                let label = format!("Slack channel #{}", name.trim_start_matches('#'));
                let _ = korestra_storage::project_links::set_label(
                    pool,
                    project.tenant_id,
                    project.id,
                    *id,
                    &label,
                )
                .await;
            }
        }
    })
    .await;
}

/// `DELETE /api/v1/projects/{id}/links/{link_id}` — stop reading a link's
/// container. What was collected from it stays.
pub async fn delete_link(
    State(state): State<AppState>,
    caller: Caller,
    Path((id_str, link_id)): Path<(String, uuid::Uuid)>,
) -> Result<StatusCode, Refusal> {
    let project = existing(&state, &caller, &id_str).await?;
    let pool = ledger(&state)?;
    korestra_storage::project_links::remove_link(&pool, project.tenant_id, project.id, link_id)
        .await
        .map_err(|e| match e {
            LinkError::NotFound => (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse::new("link not found")),
            ),
            other => internal(other),
        })?;
    let links = links_of(&state, &project).await?;
    write_project_file(&project_folder(&state, project.id), &project, &links);
    Ok(StatusCode::NO_CONTENT)
}
