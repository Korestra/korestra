// SPDX-License-Identifier: Apache-2.0
//! Shared execution contexts for project-scoped pipelines, agents, and chat turns.

use std::sync::Arc;

use korestra_domain::{ProjectId, RequestContext};
use korestra_model::ModelService;
use korestra_storage::policy::SourceScope;
use korestra_storage::EvidenceStore;
use sqlx::PgPool;
use uuid::Uuid;

/// Tenant + project identifier pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProjectScope {
    pub tenant: Uuid,
    pub project: Uuid,
}

impl ProjectScope {
    pub fn new(tenant: Uuid, project: Uuid) -> Self {
        Self { tenant, project }
    }

    pub fn from_context(context: RequestContext, project: Uuid) -> Self {
        Self {
            tenant: *context.tenant_id.as_uuid(),
            project,
        }
    }
}

/// Tenant + project + acting principal identifier triple.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActorScope {
    pub tenant: Uuid,
    pub project: Uuid,
    pub principal: Uuid,
}

impl ActorScope {
    pub fn new(tenant: Uuid, project: Uuid, principal: Uuid) -> Self {
        Self {
            tenant,
            project,
            principal,
        }
    }

    pub fn from_context(context: RequestContext, project: Uuid) -> Self {
        Self {
            tenant: *context.tenant_id.as_uuid(),
            project,
            principal: *context.principal_id.as_uuid(),
        }
    }
}

/// Borrowed execution context for project-agent and memory-rebuild runs.
#[derive(Clone, Copy)]
pub struct RunCtx<'a> {
    pub pool: &'a PgPool,
    pub evidence: &'a EvidenceStore,
    pub model: &'a ModelService,
    pub model_name: &'a str,
    pub live: Option<&'a dyn crate::live::LiveSources>,
    pub context: RequestContext,
    pub project: Uuid,
}

impl<'a> RunCtx<'a> {
    pub fn tenant(&self) -> Uuid {
        *self.context.tenant_id.as_uuid()
    }

    pub fn scope(&self) -> ProjectScope {
        ProjectScope {
            tenant: self.tenant(),
            project: self.project,
        }
    }
}

/// Owned execution context for spawned async chat turns and custom-agent runs.
pub struct OwnedRunCtx {
    pub pool: PgPool,
    pub evidence: Arc<EvidenceStore>,
    pub model: Option<(ModelService, String, Option<String>)>,
    pub live: Option<Arc<dyn crate::live::LiveSources>>,
    pub context: RequestContext,
    pub project: ProjectId,
    pub scope: Option<SourceScope>,
}
