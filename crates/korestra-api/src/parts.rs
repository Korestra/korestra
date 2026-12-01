// SPDX-License-Identifier: Apache-2.0
//! The parts of the application another program may supply.
//!
//! The server answers four questions through the traits here: who is asking
//! ([`CallerResolver`]), may they do it ([`AccessPolicy`]), which projects
//! exist for them ([`ProjectDirectory`]) and how people sign in
//! ([`SignInMethod`]). Each has an implementation for the two ways the program
//! runs: without sign-in, where one owner on loopback may do everything, and
//! for a team, where people sign in and a role decides.
//!
//! A program that embeds the server passes its own implementations in
//! [`Parts`]; what it leaves out is answered by the implementations of this
//! module.

use std::sync::Arc;

use async_trait::async_trait;
use axum::http::request::Parts as RequestParts;
use axum::http::StatusCode;
use axum::Json;
use korestra_domain::authz::{authorize, Action, Decision, ServicePurpose};
use korestra_domain::{Project, ProjectId, RequestContext, TenantId};
use korestra_storage::membership::PgMembershipStore;
use korestra_storage::policy::SourceScope;

use crate::caller::{unauthorized, ApiError, Caller, CallerPrincipal};
use crate::AppState;

/// The way a process serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Without sign-in: one owner, loopback only.
    Local,
    /// With sign-in: accounts, roles, an organization.
    Shared,
}

impl Mode {
    /// The name the command line, the settings and the pages use.
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Local => "local",
            Mode::Shared => "shared",
        }
    }
}

/// What an action is done to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resource {
    /// The organization, or the whole installation without sign-in.
    Organization,
    /// One project and what it holds.
    Project(ProjectId),
}

impl Resource {
    /// The project, when the resource is one.
    pub fn project(self) -> Option<ProjectId> {
        match self {
            Resource::Organization => None,
            Resource::Project(p) => Some(p),
        }
    }
}

impl From<Option<ProjectId>> for Resource {
    fn from(project: Option<ProjectId>) -> Self {
        project.map_or(Resource::Organization, Resource::Project)
    }
}

/// A refusal of the policy: the reason, as the response names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused(pub String);

/// Who is asking.
#[async_trait]
pub trait CallerResolver: Send + Sync {
    /// The caller of a request that carries no resolved caller yet. `Err` is
    /// the answer the request gets.
    async fn resolve(&self, state: &AppState, parts: &RequestParts) -> Result<Caller, ApiError>;
}

/// May they do it.
#[async_trait]
pub trait AccessPolicy: Send + Sync {
    /// Whether `caller` may do `action` on `on`. `Ok(Err(_))` is a refusal with
    /// its reason; `Err(_)` means the answer could not be worked out.
    async fn can(
        &self,
        caller: &Caller,
        action: Action,
        on: Resource,
    ) -> Result<Result<(), Refused>, ApiError>;

    /// The sources `caller` may read in `project`. `None` is every source.
    ///
    /// Worked out for every request: a role taken away a second ago is
    /// already in force.
    async fn readable_sources(
        &self,
        caller: &Caller,
        project: ProjectId,
    ) -> Result<Option<SourceScope>, ApiError>;

    /// What the pages may show `caller` for `project`: its role and what it
    /// allows. `None` when the caller is not a person.
    async fn describe(&self, caller: &Caller, project: ProjectId) -> Option<serde_json::Value>;
}

/// Which projects exist for a caller.
#[async_trait]
pub trait ProjectDirectory: Send + Sync {
    /// The projects of the caller's tenant, before the access policy is asked
    /// about each.
    async fn projects(&self, state: &AppState, caller: &Caller) -> Result<Vec<Project>, ApiError>;

    /// Called in the caller's request after a project was made.
    async fn project_made(
        &self,
        state: &AppState,
        caller: &Caller,
        project: &Project,
    ) -> Result<(), ApiError>;

    /// Called when a person joined the organization. `to_a_project` says
    /// whether the invitation named a project and a role on it.
    async fn member_joined(
        &self,
        _pool: &sqlx::PgPool,
        _tenant: TenantId,
        _principal: korestra_domain::PrincipalId,
        _to_a_project: bool,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Routes for arranging projects, merged into the project routes of a
    /// server running in `mode`.
    fn routes(&self, _mode: Mode) -> axum::Router<AppState> {
        axum::Router::new()
    }

    /// What each of those routes needs (`route_actions.rs`).
    fn declared(&self) -> &'static [crate::route_actions::RouteAction] {
        &[]
    }

    /// Whether data that holds `held` projects is this directory's to open.
    fn holds(&self, _held: i64) -> bool {
        true
    }
}

/// The refusal of data another installation type made.
pub const OTHER_INSTALLATION: &str = korestra_storage::ledger::OTHER_INSTALLATION;

/// Refuse data the installed project directory does not open: more projects
/// than it holds (a deleted project counts for nothing).
pub async fn check_projects(
    pool: &sqlx::PgPool,
    directory: &dyn ProjectDirectory,
) -> Result<(), String> {
    let held: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM projects p
          WHERE NOT EXISTS (SELECT 1 FROM project_lifecycle l
                             WHERE l.tenant_id = p.tenant_id AND l.project_id = p.id
                               AND l.state = 'deleted')",
    )
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    if directory.holds(held) {
        Ok(())
    } else {
        Err(format!("{OTHER_INSTALLATION}: it holds {held} projects"))
    }
}

/// Which organizations a signed-in server runs scheduled work for.
#[async_trait]
pub trait Tenants: Send + Sync {
    /// The organizations, each a tenant of its own.
    async fn list(&self, server: &crate::platform::Platform) -> Result<Vec<uuid::Uuid>, String>;
}

/// The installation's one organization.
pub struct OneOrganization;

#[async_trait]
impl Tenants for OneOrganization {
    async fn list(&self, server: &crate::platform::Platform) -> Result<Vec<uuid::Uuid>, String> {
        let orgs = server
            .store
            .active_orgs()
            .await
            .map_err(|e| e.to_string())?;
        Ok(orgs.into_iter().take(1).collect())
    }
}

/// One way people sign in.
pub trait SignInMethod: Send + Sync {
    /// A short stable name: `password`.
    fn id(&self) -> &'static str;

    /// What the sign-in page needs to know about this method, merged into
    /// the answer of `/api/v1/auth/config`.
    fn describe<'a>(
        &'a self,
        server: &'a crate::platform::Platform,
    ) -> futures_util::future::BoxFuture<'a, serde_json::Map<String, serde_json::Value>>;

    /// Its routes, served beside the other sign-in routes.
    fn routes(&self) -> axum::Router<Arc<crate::platform::Platform>>;

    /// What it adds to the description of the organization `org` wherever
    /// one is shown ([`crate::platform::org_described`]). Nothing by default.
    fn describe_org<'a>(
        &'a self,
        _server: &'a crate::platform::Platform,
        _org: uuid::Uuid,
    ) -> futures_util::future::BoxFuture<'a, serde_json::Map<String, serde_json::Value>> {
        Box::pin(async { serde_json::Map::new() })
    }
}

/// The parts a program supplies. A part left `None` is answered by this
/// module's implementation for the way the process runs.
#[derive(Clone)]
pub struct Parts {
    pub callers: Option<Arc<dyn CallerResolver>>,
    pub policy: Option<Arc<dyn AccessPolicy>>,
    pub directory: Option<Arc<dyn ProjectDirectory>>,
    /// More routes, merged into the project routes of a server running in
    /// the given mode.
    pub routes: Vec<fn(Mode) -> axum::Router<AppState>>,
    /// What each of those routes needs (`route_actions.rs`). A route that is
    /// in no table is refused.
    pub declared: Vec<&'static [crate::route_actions::RouteAction]>,
    /// Routes of callers that carry their own credential, with their own
    /// state, merged into the loopback router beside the session and route
    /// checks (another program's own machines calling in).
    pub services: Vec<fn(&AppState) -> Option<axum::Router>>,
    /// Where those callers call: a request under one of these paths without
    /// an Origin presents its own credential instead of a session.
    pub service_paths: Vec<&'static str>,
    /// Middleware around every route the program serves, outermost last.
    pub around: Vec<fn(axum::Router) -> axum::Router>,
    /// Additions to the crate's own routes ([`crate::extend`]).
    pub extend: Vec<crate::extend::RouteExtension>,
}

static INSTALLED: std::sync::RwLock<Option<Parts>> = std::sync::RwLock::new(None);

/// Put `parts` in force for every server this process builds without naming
/// its own.
pub fn install(parts: Parts) {
    if let Ok(mut p) = INSTALLED.write() {
        *p = Some(parts);
    }
}

impl Parts {
    /// Which projects exist: the supplied directory, or the one project.
    pub fn directory(&self) -> Arc<dyn ProjectDirectory> {
        match &self.directory {
            Some(d) => d.clone(),
            None => Arc::new(OneProject),
        }
    }

    /// Nothing supplied: every part is this module's own.
    pub fn standard() -> Self {
        Parts {
            callers: None,
            policy: None,
            directory: None,
            routes: Vec::new(),
            declared: Vec::new(),
            services: Vec::new(),
            service_paths: Vec::new(),
            around: Vec::new(),
            extend: Vec::new(),
        }
    }

    /// Wrap `router` in the middleware every route gets.
    pub fn wrap(&self, router: axum::Router) -> axum::Router {
        self.around.iter().fold(router, |r, layer| layer(r))
    }
}

impl Default for Parts {
    /// The parts a server is built with when none are named: the installed
    /// ones ([`install`]), else [`Parts::standard`].
    fn default() -> Self {
        if let Ok(p) = INSTALLED.read() {
            if let Some(p) = p.as_ref() {
                return p.clone();
            }
        }
        Parts::standard()
    }
}

impl std::fmt::Debug for Parts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Parts")
            .field("callers", &self.callers.is_some())
            .field("policy", &self.policy.is_some())
            .field("directory", &self.directory.is_some())
            .field("routes", &self.routes.len())
            .finish()
    }
}

impl AppState {
    /// The way this process serves.
    pub fn mode(&self) -> Mode {
        if self.shared.is_some() {
            Mode::Shared
        } else {
            Mode::Local
        }
    }

    /// Who is asking: the supplied resolver, or the one for this mode.
    pub fn callers(&self) -> Arc<dyn CallerResolver> {
        if let Some(c) = &self.parts.callers {
            return c.clone();
        }
        match &self.shared {
            None => Arc::new(LoopbackCaller),
            Some(_) => Arc::new(MemberCaller),
        }
    }

    /// May they do it: the supplied policy, or the one for this mode.
    pub fn policy(&self) -> Arc<dyn AccessPolicy> {
        if let Some(p) = &self.parts.policy {
            return p.clone();
        }
        match &self.shared {
            None => Arc::new(OwnerPolicy),
            Some(shared) => Arc::new(RolePolicy {
                members: PgMembershipStore::new(shared.members.pool().clone()),
                pool: self.pg.clone(),
            }),
        }
    }

    /// The routes the parts add to the project routes: the directory's and
    /// the supplied ones.
    pub fn part_routes(&self, mode: Mode) -> axum::Router<AppState> {
        let mut routes = self.directory().routes(mode);
        for more in &self.parts.routes {
            routes = routes.merge(more(mode));
        }
        routes
    }

    /// Which projects exist: the supplied directory, or the one project.
    pub fn directory(&self) -> Arc<dyn ProjectDirectory> {
        self.parts.directory()
    }
}

// ---------------------------------------------------------------------------
// Without sign-in
// ---------------------------------------------------------------------------

/// Without sign-in every request is the owner's.
pub struct LoopbackCaller;

#[async_trait]
impl CallerResolver for LoopbackCaller {
    async fn resolve(&self, state: &AppState, _parts: &RequestParts) -> Result<Caller, ApiError> {
        if state.shared.is_some() {
            // Never the owner where people sign in.
            return Err(unauthorized());
        }
        Ok(Caller::local(state.local_context))
    }
}

/// The owner may do everything; nobody else may do anything.
pub struct OwnerPolicy;

#[async_trait]
impl AccessPolicy for OwnerPolicy {
    async fn can(
        &self,
        caller: &Caller,
        _action: Action,
        _on: Resource,
    ) -> Result<Result<(), Refused>, ApiError> {
        match &caller.principal {
            CallerPrincipal::LocalOwner => Ok(Ok(())),
            // An identity of the signed-in kind reaching a process without
            // sign-in is a configuration error, not a permission to improvise.
            _ => Err(unauthorized()),
        }
    }

    async fn readable_sources(
        &self,
        _caller: &Caller,
        _project: ProjectId,
    ) -> Result<Option<SourceScope>, ApiError> {
        Ok(None)
    }

    async fn describe(&self, caller: &Caller, _project: ProjectId) -> Option<serde_json::Value> {
        matches!(caller.principal, CallerPrincipal::LocalOwner).then(|| {
            serde_json::json!({
                "role": null, "read": true, "review": true, "propose": true, "manage": true,
                "sources": true, "members": true, "org_admin": true,
            })
        })
    }
}

// ---------------------------------------------------------------------------
// With sign-in
// ---------------------------------------------------------------------------

/// A request header's value, when it is text.
pub fn header<'a>(parts: &'a RequestParts, name: &str) -> Option<&'a str> {
    parts
        .headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
}

/// With sign-in the session guard puts the caller on the request. What
/// reaches this resolver without one is a machine identity, or nobody.
pub struct MemberCaller;

impl MemberCaller {
    /// A machine identity presenting its token, if the request carries one.
    pub async fn service(members: &PgMembershipStore, parts: &RequestParts) -> Option<Caller> {
        let token = header(parts, "x-korestra-service-token").filter(|t| !t.is_empty())?;
        let identity = members.authenticate_service(token).await.ok()??;
        if identity.grants.status != korestra_domain::authz::MembershipStatus::Active {
            return None;
        }
        // A machine identity acts as itself: its principal row was made with it.
        let context = RequestContext::new(
            identity.tenant_id,
            korestra_domain::PrincipalId::from_uuid(identity.id),
        );
        Some(Caller {
            context,
            principal: CallerPrincipal::Service(Box::new(identity)),
        })
    }
}

#[async_trait]
impl CallerResolver for MemberCaller {
    async fn resolve(&self, state: &AppState, parts: &RequestParts) -> Result<Caller, ApiError> {
        // Fail closed: no resolved caller means no call.
        let shared = state.shared.as_ref().ok_or_else(unauthorized)?;
        Self::service(&shared.members, parts)
            .await
            .ok_or_else(unauthorized)
    }
}

/// The role matrix: the organization role and the role on the project,
/// re-read from the database on every call.
pub struct RolePolicy {
    pub members: PgMembershipStore,
    pub pool: Option<sqlx::PgPool>,
}

#[async_trait]
impl AccessPolicy for RolePolicy {
    async fn can(
        &self,
        caller: &Caller,
        action: Action,
        on: Resource,
    ) -> Result<Result<(), Refused>, ApiError> {
        match &caller.principal {
            CallerPrincipal::LocalOwner => Err(unauthorized()),
            CallerPrincipal::Human(resolved) => {
                let grants = self
                    .members
                    .grants_for(resolved, on.project())
                    .await
                    .map_err(|e| {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({
                                "error": "authorization_unavailable",
                                "detail": e.to_string()
                            })),
                        )
                    })?;
                Ok(match authorize(&grants, action) {
                    Decision::Allow => Ok(()),
                    Decision::Deny(reason) => Err(Refused(format!("{reason:?}"))),
                })
            }
            CallerPrincipal::Service(identity) => {
                // A machine identity exists to collect and to run jobs. It is
                // never a reader of content and never a reviewer, whatever
                // route it reaches.
                let permitted = matches!(action, Action::ReadProjectMetadata)
                    || (identity.grants.purpose == ServicePurpose::Worker
                        && matches!(action, Action::Operate));
                Ok(if permitted {
                    Ok(())
                } else {
                    Err(Refused("ServiceIdentityScope".into()))
                })
            }
        }
    }

    async fn readable_sources(
        &self,
        caller: &Caller,
        project: ProjectId,
    ) -> Result<Option<SourceScope>, ApiError> {
        let Some(pool) = self.pool.clone() else {
            // Without a ledger nothing can be authorized, so nothing is
            // delivered rather than everything.
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": "ledger_unavailable"})),
            ));
        };
        let scope = korestra_storage::policy::PolicyService::new(pool)
            .scope_for(
                caller.context.tenant_id,
                project,
                caller.context.principal_id,
            )
            .await
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "error": "policy_unavailable",
                        "detail": e.to_string()
                    })),
                )
            })?;
        Ok(Some(scope))
    }

    async fn describe(&self, caller: &Caller, project: ProjectId) -> Option<serde_json::Value> {
        let CallerPrincipal::Human(resolved) = &caller.principal else {
            return None;
        };
        let grants = self
            .members
            .grants_for(resolved, Some(project))
            .await
            .ok()?;
        let may = |action| matches!(authorize(&grants, action), Decision::Allow);
        let manage = may(Action::ManageProjectSettings);
        let org_admin = may(Action::ManageMembers);
        Some(serde_json::json!({
            "role": grants.effective_project_role().map(|r| r.as_str()),
            "read": may(Action::ReadContent),
            "review": may(Action::ReviewDecide),
            "propose": may(Action::ProposeClaim),
            "manage": manage,
            "sources": may(Action::ManageSources),
            "members": manage || org_admin,
            "org_admin": org_admin,
        }))
    }
}

// ---------------------------------------------------------------------------
// The project
// ---------------------------------------------------------------------------

fn internal(e: String) -> ApiError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({"error": "internal", "detail": e})),
    )
}

/// With sign-in, whoever makes a project is its project administrator: they
/// set its credentials and model. Without sign-in there is nobody to record.
/// For a [`ProjectDirectory::project_made`] to call.
pub async fn creator_administers(
    state: &AppState,
    caller: &Caller,
    project: &Project,
) -> Result<(), ApiError> {
    let (Some(shared), CallerPrincipal::Human(person)) = (state.shared.as_ref(), &caller.principal)
    else {
        return Ok(());
    };
    shared
        .members
        .grant_project_role(
            caller.context.tenant_id,
            project.id,
            person.principal_id,
            korestra_domain::authz::ProjectRole::ProjectAdmin,
            Some(person.principal_id),
        )
        .await
        .map_err(|e| internal(e.to_string()))
}

/// An installation has one project: the one made when it was set up. With
/// sign-in, a member of the organization is a member of the project: the role
/// on it comes with the invitation, and is reader when none was named.
pub struct OneProject;

impl OneProject {
    /// The project of `tenant` in the ledger, once it is set up.
    async fn project_id(
        pool: &sqlx::PgPool,
        tenant: TenantId,
    ) -> Result<Option<ProjectId>, String> {
        let id: Option<uuid::Uuid> = sqlx::query_scalar(
            "SELECT p.id FROM projects p
              WHERE p.tenant_id = $1
                AND NOT EXISTS (SELECT 1 FROM project_lifecycle l
                                 WHERE l.tenant_id = p.tenant_id AND l.project_id = p.id
                                   AND l.state = 'deleted')
              ORDER BY p.created_at LIMIT 1",
        )
        .bind(tenant.as_uuid())
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(id.map(ProjectId::from_uuid))
    }
}

#[async_trait]
impl ProjectDirectory for OneProject {
    /// One project, or none before it is set up.
    fn holds(&self, held: i64) -> bool {
        held <= 1
    }

    async fn projects(&self, state: &AppState, caller: &Caller) -> Result<Vec<Project>, ApiError> {
        let project = crate::projects::the_project(state, caller.context.tenant_id)
            .await
            .map_err(|(code, body)| {
                (
                    code,
                    Json(serde_json::json!({"error": "internal", "detail": body.0.error})),
                )
            })?;
        Ok(project.into_iter().collect())
    }

    /// Whoever set the project up administers it; the people who joined
    /// before become its readers.
    async fn project_made(
        &self,
        state: &AppState,
        caller: &Caller,
        project: &Project,
    ) -> Result<(), ApiError> {
        creator_administers(state, caller, project).await?;
        let (Some(shared), Some(pool)) = (state.shared.as_ref(), state.pg.as_ref()) else {
            return Ok(());
        };
        let members: Vec<uuid::Uuid> = sqlx::query_scalar(
            "SELECT m.principal_id FROM memberships m
              WHERE m.tenant_id = $1 AND m.status = 'active'
                AND NOT EXISTS (SELECT 1 FROM project_memberships pm
                                 WHERE pm.tenant_id = m.tenant_id AND pm.project_id = $2
                                   AND pm.principal_id = m.principal_id)",
        )
        .bind(caller.context.tenant_id.as_uuid())
        .bind(project.id.as_uuid())
        .fetch_all(pool)
        .await
        .map_err(|e| internal(e.to_string()))?;
        for principal in members {
            shared
                .members
                .grant_project_role(
                    caller.context.tenant_id,
                    project.id,
                    korestra_domain::PrincipalId::from_uuid(principal),
                    korestra_domain::authz::ProjectRole::Reader,
                    Some(caller.context.principal_id),
                )
                .await
                .map_err(|e| internal(e.to_string()))?;
        }
        Ok(())
    }

    async fn member_joined(
        &self,
        pool: &sqlx::PgPool,
        tenant: TenantId,
        principal: korestra_domain::PrincipalId,
        to_a_project: bool,
    ) -> Result<(), String> {
        if to_a_project {
            return Ok(());
        }
        let Some(project) = Self::project_id(pool, tenant).await? else {
            return Ok(());
        };
        let has_role: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM project_memberships
                             WHERE tenant_id = $1 AND project_id = $2 AND principal_id = $3)",
        )
        .bind(tenant.as_uuid())
        .bind(project.as_uuid())
        .bind(principal.as_uuid())
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
        if has_role {
            return Ok(());
        }
        PgMembershipStore::new(pool.clone())
            .grant_project_role(
                tenant,
                project,
                principal,
                korestra_domain::authz::ProjectRole::Reader,
                None,
            )
            .await
            .map_err(|e| e.to_string())
    }
}
