// SPDX-License-Identifier: Apache-2.0
//! The shared-mode authorization matrix.
//!
//! One place decides what a principal may do, and it is a pure function of
//! verified membership — never of a request header, never of a role name the
//! caller supplied. HTTP resolves *who* is calling (the session); SQL
//! resolves *what membership they hold*; this module resolves *whether that
//! membership permits the action*. Keeping the decision here means the API,
//! the MCP tools and the workers cannot drift into three different answers.
//!
//! Two rules in here are load-bearing and easy to get wrong:
//!
//! 1. **Administering a tenant is not reading its content.** A tenant admin
//!    manages members, sources and settings. Seeing project claims, evidence
//!    or answers requires a PROJECT role, which an admin can grant themselves
//!    — but that grant is then a recorded act, not an invisible consequence
//!    of the admin title.
//! 2. **A non-active membership can do nothing.** Deprovisioning is meant to
//!    end access immediately; a status check that only guarded *some* actions
//!    would leave the rest reachable.

use serde::{Deserialize, Serialize};

/// Tenant-wide role. Ordered from most to least privileged for reading, but
/// the ordering is deliberately NOT used as a numeric comparison: each action
/// names the roles that satisfy it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TenantRole {
    /// The organization owner. May do anything an admin may, plus release.
    Owner,
    /// Administers membership, sources and tenant settings. NOT a content
    /// reader by virtue of the title (see module docs).
    Admin,
    /// An ordinary member: content access comes from project roles.
    Member,
}

impl TenantRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Admin => "admin",
            Self::Member => "member",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "owner" => Some(Self::Owner),
            "admin" => Some(Self::Admin),
            "member" => Some(Self::Member),
            _ => None,
        }
    }
}

/// Role held on one project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectRole {
    /// Full control of one project, including release approval.
    ProjectAdmin,
    /// Decides review proposals; cannot release or manage membership.
    Reviewer,
    /// Reads content and proposes claims; cannot decide review.
    Contributor,
    /// Reads content only.
    Reader,
}

impl ProjectRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProjectAdmin => "project_admin",
            Self::Reviewer => "reviewer",
            Self::Contributor => "contributor",
            Self::Reader => "reader",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "project_admin" => Some(Self::ProjectAdmin),
            "reviewer" => Some(Self::Reviewer),
            "contributor" => Some(Self::Contributor),
            "reader" => Some(Self::Reader),
            _ => None,
        }
    }
}

/// Membership status. Anything other than `Active` is a closed door.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MembershipStatus {
    Active,
    /// Temporarily suspended (may be restored).
    Suspended,
    /// Removed from the organization. Sessions are revoked alongside.
    Deprovisioned,
    /// Invited but not yet accepted through a verified identity.
    Invited,
}

impl MembershipStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Suspended => "suspended",
            Self::Deprovisioned => "deprovisioned",
            Self::Invited => "invited",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "active" => Some(Self::Active),
            "suspended" => Some(Self::Suspended),
            "deprovisioned" => Some(Self::Deprovisioned),
            "invited" => Some(Self::Invited),
            _ => None,
        }
    }
}

/// Every action the shared API gates. Adding a route means adding an action
/// here; `Action::ALL` exists so tests can assert a property over all of them
/// (a new action that nobody guarded shows up immediately).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// List/see that a project exists and its non-content metadata.
    ReadProjectMetadata,
    /// See claims, evidence, citations — anything derived from source text.
    ReadContent,
    /// Retrieval/search over content.
    Search,
    /// Ask a question (retrieval + model exposure of content).
    Ask,
    /// Add a proposal to the review queue.
    ProposeClaim,
    /// Decide a review proposal (a human approval).
    ReviewDecide,
    /// Approve a release / publish approved memory.
    ApproveRelease,
    /// Register/modify/remove sources and their credentials.
    ManageSources,
    /// Invite, change roles for, or deprovision members.
    ManageMembers,
    /// Change tenant-wide settings (sign-in, policy).
    ManageTenant,
    /// Export content out of the system.
    Export,
    /// Suppress a claim (revocation). Deliberately NOT a review action.
    Revoke,
    /// Run backup/restore and other operator maintenance.
    Operate,
    /// Set a project's credentials, model and behaviour settings.
    ManageProjectSettings,
    /// Set one's own credentials (a person's Slack token).
    ManageOwnCredentials,
}

impl Action {
    pub const ALL: &'static [Action] = &[
        Action::ReadProjectMetadata,
        Action::ReadContent,
        Action::Search,
        Action::Ask,
        Action::ProposeClaim,
        Action::ReviewDecide,
        Action::ApproveRelease,
        Action::ManageSources,
        Action::ManageMembers,
        Action::ManageTenant,
        Action::Export,
        Action::Revoke,
        Action::Operate,
        Action::ManageProjectSettings,
        Action::ManageOwnCredentials,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadProjectMetadata => "read_project_metadata",
            Self::ReadContent => "read_content",
            Self::Search => "search",
            Self::Ask => "ask",
            Self::ProposeClaim => "propose_claim",
            Self::ReviewDecide => "review_decide",
            Self::ApproveRelease => "approve_release",
            Self::ManageSources => "manage_sources",
            Self::ManageMembers => "manage_members",
            Self::ManageTenant => "manage_tenant",
            Self::Export => "export",
            Self::Revoke => "revoke",
            Self::Operate => "operate",
            Self::ManageProjectSettings => "manage_project_settings",
            Self::ManageOwnCredentials => "manage_own_credentials",
        }
    }
}

/// The verified membership a decision is made against. Built only from stored
/// membership rows — there is deliberately no constructor that takes a role
/// name off the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grants {
    pub tenant_role: TenantRole,
    pub project_role: Option<ProjectRole>,
    pub status: MembershipStatus,
    /// Status of the project membership itself. A principal can be an active
    /// member of the tenant while their membership of one project is revoked.
    pub project_status: MembershipStatus,
}

impl Grants {
    pub fn new(
        tenant_role: TenantRole,
        project_role: Option<ProjectRole>,
        status: MembershipStatus,
        project_status: MembershipStatus,
    ) -> Self {
        Self {
            tenant_role,
            project_role,
            status,
            project_status,
        }
    }

    pub fn active(tenant_role: TenantRole, project_role: Option<ProjectRole>) -> Self {
        Self::new(
            tenant_role,
            project_role,
            MembershipStatus::Active,
            MembershipStatus::Active,
        )
    }

    pub fn suspended(tenant_role: TenantRole, project_role: Option<ProjectRole>) -> Self {
        Self::new(
            tenant_role,
            project_role,
            MembershipStatus::Suspended,
            MembershipStatus::Suspended,
        )
    }

    /// The project role that actually counts: a project membership that is
    /// not active grants nothing, even though the row still exists.
    pub fn effective_project_role(&self) -> Option<ProjectRole> {
        match self.project_status {
            MembershipStatus::Active => self.project_role,
            _ => None,
        }
    }
}

/// The outcome of an authorization question. A distinct type (rather than
/// `bool`) so a caller cannot accidentally use an un-inverted comparison, and
/// so the denial carries a stable machine-readable reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny(DenyReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenyReason {
    /// Tenant membership is not active (suspended/deprovisioned/invited).
    MembershipInactive,
    /// No project role, or the project membership is not active.
    NoProjectRole,
    /// A project role exists but is too weak for this action.
    ProjectRoleInsufficient,
    /// The tenant role is too weak for this administrative action.
    TenantRoleInsufficient,
}

impl Decision {
    pub fn is_allowed(self) -> bool {
        matches!(self, Decision::Allow)
    }

    pub fn is_denied(self) -> bool {
        !self.is_allowed()
    }

    pub fn reason(self) -> Option<DenyReason> {
        match self {
            Decision::Allow => None,
            Decision::Deny(r) => Some(r),
        }
    }
}

/// Decide whether `grants` permit `action`.
pub fn authorize(grants: &Grants, action: Action) -> Decision {
    // Rule 2: a non-active tenant membership can do nothing at all.
    if grants.status != MembershipStatus::Active {
        return Decision::Deny(DenyReason::MembershipInactive);
    }
    let project = grants.effective_project_role();
    let tenant = grants.tenant_role;

    use Action::*;
    use ProjectRole::*;
    use TenantRole::*;
    match action {
        // --- administrative actions: tenant role only, content not implied ---
        ManageTenant => match tenant {
            Owner | Admin => Decision::Allow,
            Member => Decision::Deny(DenyReason::TenantRoleInsufficient),
        },
        ManageMembers => match tenant {
            Owner | Admin => Decision::Allow,
            Member => Decision::Deny(DenyReason::TenantRoleInsufficient),
        },
        Operate => match tenant {
            Owner | Admin => Decision::Allow,
            Member => Decision::Deny(DenyReason::TenantRoleInsufficient),
        },
        // Managing sources is administrative, but a project admin manages the
        // sources of their own project.
        ManageSources => match (tenant, project) {
            (Owner | Admin, _) => Decision::Allow,
            (_, Some(ProjectAdmin)) => Decision::Allow,
            (_, Some(_)) => Decision::Deny(DenyReason::ProjectRoleInsufficient),
            (_, None) => Decision::Deny(DenyReason::TenantRoleInsufficient),
        },

        // A project's credentials and model: its project admin only. An
        // organization admin grants themselves the role first — a recorded
        // act.
        ManageProjectSettings => match project {
            Some(ProjectAdmin) => Decision::Allow,
            Some(_) => Decision::Deny(DenyReason::ProjectRoleInsufficient),
            None => Decision::Deny(DenyReason::NoProjectRole),
        },
        // Anyone active sets their own credentials.
        ManageOwnCredentials => Decision::Allow,

        // --- project metadata: any active member of the tenant may see that
        // --- a project exists; that is not its content.
        ReadProjectMetadata => Decision::Allow,

        // --- content: a PROJECT role is required, always ---
        ReadContent | Search | Ask => match project {
            Some(_) => Decision::Allow,
            None => Decision::Deny(DenyReason::NoProjectRole),
        },
        Export => match project {
            Some(ProjectAdmin | Reviewer) => Decision::Allow,
            Some(_) => Decision::Deny(DenyReason::ProjectRoleInsufficient),
            None => Decision::Deny(DenyReason::NoProjectRole),
        },
        ProposeClaim => match project {
            Some(ProjectAdmin | Reviewer | Contributor) => Decision::Allow,
            Some(Reader) => Decision::Deny(DenyReason::ProjectRoleInsufficient),
            None => Decision::Deny(DenyReason::NoProjectRole),
        },
        ReviewDecide => match project {
            Some(ProjectAdmin | Reviewer) => Decision::Allow,
            Some(_) => Decision::Deny(DenyReason::ProjectRoleInsufficient),
            None => Decision::Deny(DenyReason::NoProjectRole),
        },
        // Release publishes approved memory: the narrowest gate.
        ApproveRelease => match (tenant, project) {
            (Owner, _) => Decision::Allow,
            (_, Some(ProjectAdmin)) => Decision::Allow,
            (_, Some(_)) => Decision::Deny(DenyReason::ProjectRoleInsufficient),
            (_, None) => Decision::Deny(DenyReason::NoProjectRole),
        },
        // Revocation is suppression, not editorial approval: a reviewer or a
        // project admin can suppress immediately without a release gate.
        Revoke => match (tenant, project) {
            (Owner | Admin, _) => Decision::Allow,
            (_, Some(ProjectAdmin | Reviewer)) => Decision::Allow,
            (_, Some(_)) => Decision::Deny(DenyReason::ProjectRoleInsufficient),
            (_, None) => Decision::Deny(DenyReason::NoProjectRole),
        },
    }
}

/// What a non-human identity is allowed to do. A service identity is bound to
/// ONE purpose and ONE source kind; presenting it for anything else is
/// refused, so a leaked collector credential cannot read answers or decide
/// review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServicePurpose {
    /// Polls one source kind and writes revisions/evidence.
    Collect,
    /// Runs queued collection jobs.
    Worker,
}

impl ServicePurpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Collect => "collect",
            Self::Worker => "worker",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "collect" => Some(Self::Collect),
            "worker" => Some(Self::Worker),
            _ => None,
        }
    }
}

/// A service identity's authorization: purpose-bound, source-bound, and
/// never a content reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceGrants {
    pub purpose: ServicePurpose,
    /// Source kind (provider) this identity may act for, e.g. "github".
    pub source_kind: String,
    pub status: MembershipStatus,
}

/// Decide whether a service identity may act for `provider` under `purpose`.
pub fn authorize_service(
    grants: &ServiceGrants,
    purpose: ServicePurpose,
    provider: &str,
) -> Decision {
    if grants.status != MembershipStatus::Active {
        return Decision::Deny(DenyReason::MembershipInactive);
    }
    if grants.purpose != purpose {
        return Decision::Deny(DenyReason::TenantRoleInsufficient);
    }
    // A worker is not bound to a provider; a collector is bound to exactly one.
    if purpose == ServicePurpose::Collect && !grants.source_kind.eq_ignore_ascii_case(provider) {
        return Decision::Deny(DenyReason::TenantRoleInsufficient);
    }
    Decision::Allow
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_and_status_strings_round_trip() {
        for r in [TenantRole::Owner, TenantRole::Admin, TenantRole::Member] {
            assert_eq!(TenantRole::parse(r.as_str()), Some(r));
        }
        for r in [
            ProjectRole::ProjectAdmin,
            ProjectRole::Reviewer,
            ProjectRole::Contributor,
            ProjectRole::Reader,
        ] {
            assert_eq!(ProjectRole::parse(r.as_str()), Some(r));
        }
        for s in [
            MembershipStatus::Active,
            MembershipStatus::Suspended,
            MembershipStatus::Deprovisioned,
            MembershipStatus::Invited,
        ] {
            assert_eq!(MembershipStatus::parse(s.as_str()), Some(s));
        }
        // negative: an unknown role name never parses into a privilege
        assert_eq!(TenantRole::parse("superuser"), None);
        assert_eq!(ProjectRole::parse("admin"), None);
        assert_eq!(MembershipStatus::parse("ok"), None);
    }

    #[test]
    fn a_revoked_project_membership_grants_nothing_even_while_the_row_exists() {
        let g = Grants::new(
            TenantRole::Member,
            Some(ProjectRole::ProjectAdmin),
            MembershipStatus::Active,
            MembershipStatus::Deprovisioned,
        );
        assert!(authorize(&g, Action::ReadContent).is_denied());
        assert!(authorize(&g, Action::ReviewDecide).is_denied());
        // tenant membership is still active, so project metadata is visible
        assert!(authorize(&g, Action::ReadProjectMetadata).is_allowed());
    }

    #[test]
    fn an_invited_but_unaccepted_member_has_no_access_yet() {
        let g = Grants::new(
            TenantRole::Admin,
            Some(ProjectRole::ProjectAdmin),
            MembershipStatus::Invited,
            MembershipStatus::Invited,
        );
        for a in Action::ALL {
            assert!(authorize(&g, *a).is_denied(), "invited must not do {a:?}");
        }
    }

    #[test]
    fn a_collector_service_identity_cannot_stray_to_another_source_or_purpose() {
        let g = ServiceGrants {
            purpose: ServicePurpose::Collect,
            source_kind: "github".into(),
            status: MembershipStatus::Active,
        };
        assert!(authorize_service(&g, ServicePurpose::Collect, "github").is_allowed());
        assert!(authorize_service(&g, ServicePurpose::Collect, "GitHub").is_allowed());
        // negative: same purpose, different source
        assert!(authorize_service(&g, ServicePurpose::Collect, "jira").is_denied());
        // negative: a collector is not a worker
        assert!(authorize_service(&g, ServicePurpose::Worker, "github").is_denied());
        // negative: a revoked service identity is dead immediately
        let revoked = ServiceGrants {
            status: MembershipStatus::Deprovisioned,
            ..g.clone()
        };
        assert!(authorize_service(&revoked, ServicePurpose::Collect, "github").is_denied());
    }
}
