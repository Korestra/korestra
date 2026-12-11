// SPDX-License-Identifier: Apache-2.0
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Component as PathComponent, Path, PathBuf};

use crate::ids::{ComponentId, ProjectId, TenantId};
use crate::slug::Slug;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProjectError {
    #[error("empty path")]
    EmptyPath,
    #[error("path traversal detected: {0}")]
    PathTraversal(String),
    #[error("unsafe system path: {0}")]
    UnsafeSystemPath(String),
    #[error("invalid relative path: {0}")]
    InvalidRelativePath(String),
    #[error("duplicate slug: {0}")]
    DuplicateSlug(String),
    #[error("stale settings update: expected version {expected}, actual {actual}")]
    StaleSettingsVersion { expected: u32, actual: u32 },
    #[error(
        "cross-project component: expected project {expected_project}, actual {actual_project}"
    )]
    CrossProjectComponent {
        expected_project: ProjectId,
        actual_project: ProjectId,
    },
    #[error("cross-tenant access: expected tenant {expected_tenant}, actual {actual_tenant}")]
    CrossTenantAccess {
        expected_tenant: TenantId,
        actual_tenant: TenantId,
    },
    #[error("project {0} not found")]
    NotFound(ProjectId),
    #[error("project {0} is archived")]
    Archived(ProjectId),
}

const FORBIDDEN_ROOTS: &[&str] = &[
    "/", "/bin", "/boot", "/dev", "/etc", "/lib", "/lib64", "/proc", "/root", "/run", "/sbin",
    "/sys", "/usr", "/var",
];

/// Validate that a local project path is non-empty, absolute, safe from
/// directory traversal, and not an unsafe top-level system directory.
pub fn validate_local_path(raw: &str) -> Result<PathBuf, ProjectError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProjectError::EmptyPath);
    }
    if trimmed.contains('\0') {
        return Err(ProjectError::PathTraversal("contains null byte".into()));
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return Err(ProjectError::PathTraversal(format!(
            "path must be absolute: {trimmed}"
        )));
    }

    // Check for any traversal components ('..')
    for comp in path.components() {
        if matches!(comp, PathComponent::ParentDir) {
            return Err(ProjectError::PathTraversal(format!(
                "directory traversal in path: {trimmed}"
            )));
        }
    }

    // Normalize slashes and check forbidden system directories
    let normalized = trimmed.trim_end_matches('/');
    let check_str = if normalized.is_empty() {
        "/"
    } else {
        normalized
    };

    for forbidden in FORBIDDEN_ROOTS {
        if check_str == *forbidden {
            return Err(ProjectError::UnsafeSystemPath(format!(
                "forbidden system directory: {trimmed}"
            )));
        }
    }

    Ok(PathBuf::from(trimmed))
}

/// Validate that a component relative path does not escape the project root.
pub fn validate_component_relative_path(raw: &str) -> Result<String, ProjectError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProjectError::InvalidRelativePath("empty path".into()));
    }
    if trimmed.contains('\0') {
        return Err(ProjectError::InvalidRelativePath(
            "contains null byte".into(),
        ));
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(ProjectError::InvalidRelativePath(format!(
            "component path must be relative, not absolute: {trimmed}"
        )));
    }

    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            PathComponent::Normal(part) => {
                parts.push(part.to_string_lossy().to_string());
            }
            PathComponent::CurDir => {
                // Safe ignore
            }
            PathComponent::ParentDir => {
                return Err(ProjectError::PathTraversal(format!(
                    "directory traversal in component path: {trimmed}"
                )));
            }
            PathComponent::RootDir | PathComponent::Prefix(_) => {
                return Err(ProjectError::InvalidRelativePath(format!(
                    "invalid component path component: {trimmed}"
                )));
            }
        }
    }

    if parts.is_empty() {
        return Err(ProjectError::InvalidRelativePath(
            "path resolved to empty".into(),
        ));
    }

    Ok(parts.join("/"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub tenant_id: TenantId,
    pub id: ProjectId,
    pub name: String,
    pub slug: Slug,
    /// What the project is about, in the owner's words; agents read it first.
    #[serde(default)]
    pub description: String,
    /// Korestra's own folder for the project (`<data dir>/projects/<id>`).
    pub local_path: String,
    /// Unused (nothing read files by pattern); kept so
    /// existing rows load, no longer served.
    #[serde(default, skip_serializing)]
    pub inclusion_patterns: Vec<String>,
    #[serde(default, skip_serializing)]
    pub exclusion_patterns: Vec<String>,
    pub archived: bool,
    pub settings_version: u32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Component {
    pub tenant_id: TenantId,
    pub project_id: ProjectId,
    pub id: ComponentId,
    pub name: String,
    pub slug: Slug,
    pub relative_path: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSettingsUpdate {
    pub name: Option<String>,
    pub slug: Option<Slug>,
    #[serde(default)]
    pub description: Option<String>,
    pub local_path: Option<String>,
    pub inclusion_patterns: Option<Vec<String>>,
    pub exclusion_patterns: Option<Vec<String>>,
    pub archived: Option<bool>,
}

impl Project {
    pub fn new(
        tenant_id: TenantId,
        name: String,
        slug: Slug,
        raw_local_path: &str,
        inclusion_patterns: Vec<String>,
        exclusion_patterns: Vec<String>,
    ) -> Result<Self, ProjectError> {
        let valid_path = validate_local_path(raw_local_path)?;
        let now = Utc::now();
        Ok(Self {
            tenant_id,
            id: ProjectId::new(),
            name,
            slug,
            description: String::new(),
            local_path: valid_path.to_string_lossy().to_string(),
            inclusion_patterns,
            exclusion_patterns,
            archived: false,
            settings_version: 1,
            created_at: now,
            updated_at: now,
        })
    }

    pub fn update_settings(
        &mut self,
        expected_version: u32,
        update: ProjectSettingsUpdate,
    ) -> Result<(), ProjectError> {
        if self.settings_version != expected_version {
            return Err(ProjectError::StaleSettingsVersion {
                expected: expected_version,
                actual: self.settings_version,
            });
        }
        if let Some(n) = update.name {
            self.name = n;
        }
        if let Some(s) = update.slug {
            self.slug = s;
        }
        if let Some(d) = update.description {
            self.description = d;
        }
        if let Some(ref p) = update.local_path {
            let valid = validate_local_path(p)?;
            self.local_path = valid.to_string_lossy().to_string();
        }
        if let Some(inc) = update.inclusion_patterns {
            self.inclusion_patterns = inc;
        }
        if let Some(exc) = update.exclusion_patterns {
            self.exclusion_patterns = exc;
        }
        if let Some(arc) = update.archived {
            self.archived = arc;
        }
        self.settings_version += 1;
        self.updated_at = Utc::now();
        Ok(())
    }
}

impl Component {
    pub fn new(
        tenant_id: TenantId,
        project: &Project,
        name: String,
        slug: Slug,
        raw_rel_path: Option<&str>,
    ) -> Result<Self, ProjectError> {
        if project.tenant_id != tenant_id {
            return Err(ProjectError::CrossTenantAccess {
                expected_tenant: tenant_id,
                actual_tenant: project.tenant_id,
            });
        }
        let rel_path = match raw_rel_path {
            Some(p) => Some(validate_component_relative_path(p)?),
            None => None,
        };
        Ok(Self {
            tenant_id,
            project_id: project.id,
            id: ComponentId::new(),
            name,
            slug,
            relative_path: rel_path,
            created_at: Utc::now(),
        })
    }

    pub fn verify_scope(
        &self,
        tenant_id: TenantId,
        project_id: ProjectId,
    ) -> Result<(), ProjectError> {
        if self.tenant_id != tenant_id {
            return Err(ProjectError::CrossTenantAccess {
                expected_tenant: tenant_id,
                actual_tenant: self.tenant_id,
            });
        }
        if self.project_id != project_id {
            return Err(ProjectError::CrossProjectComponent {
                expected_project: project_id,
                actual_project: self.project_id,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_ids_survive_renames_and_updates() {
        let tenant = TenantId::new();
        let mut proj = Project::new(
            tenant,
            "Initial Name".into(),
            Slug::parse("initial-slug").unwrap(),
            "/home/user/projects/alpha",
            vec!["src/**".into()],
            vec!["target/**".into()],
        )
        .unwrap();

        let original_id = proj.id;
        assert_eq!(proj.settings_version, 1);

        // Rename and update slug
        proj.update_settings(
            1,
            ProjectSettingsUpdate {
                name: Some("New Name".into()),
                slug: Some(Slug::parse("new-slug").unwrap()),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(proj.id, original_id, "Stable ID must survive rename");
        assert_eq!(proj.name, "New Name");
        assert_eq!(proj.slug.as_str(), "new-slug");
        assert_eq!(proj.settings_version, 2);
    }

    #[test]
    fn path_validation_prevents_traversal_and_unsafe_paths() {
        // Traversal and unsafe attempts
        for bad in [
            "/home/user/../../etc/passwd",
            "../relative/path",
            "/home/user/projects/../",
            "/",
            "/etc",
            "/root",
            "/sys",
            "/proc",
            "/dev",
            "",
            "   ",
        ] {
            assert!(
                validate_local_path(bad).is_err(),
                "Path {bad:?} must be rejected"
            );
        }

        // Safe path accepted
        let safe = "/home/user/workspace/my-project";
        let valid = validate_local_path(safe).expect("valid safe path");
        assert_eq!(valid, PathBuf::from(safe));
    }

    #[test]
    fn component_relative_path_prevents_traversal() {
        for bad in [
            "../escaping",
            "/absolute/not/relative",
            "foo/../../bar",
            "",
            "   ",
        ] {
            assert!(
                validate_component_relative_path(bad).is_err(),
                "Component rel path {bad:?} must be rejected"
            );
        }

        // Valid relative paths
        assert_eq!(
            validate_component_relative_path("crates/api").unwrap(),
            "crates/api"
        );
        assert_eq!(
            validate_component_relative_path("./src/sub").unwrap(),
            "src/sub"
        );
    }

    #[test]
    fn stale_settings_update_fails() {
        let tenant = TenantId::new();
        let mut proj = Project::new(
            tenant,
            "Concurrency Test".into(),
            Slug::parse("concurrency-test").unwrap(),
            "/home/user/projects/test",
            vec![],
            vec![],
        )
        .unwrap();

        // Stale version (passing version 0 instead of 1)
        let err = proj
            .update_settings(
                0,
                ProjectSettingsUpdate {
                    name: Some("Stale Update".into()),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert_eq!(
            err,
            ProjectError::StaleSettingsVersion {
                expected: 0,
                actual: 1
            }
        );
    }

    #[test]
    fn cross_project_component_reference_fails() {
        let tenant = TenantId::new();
        let proj_a = Project::new(
            tenant,
            "Project A".into(),
            Slug::parse("proj-a").unwrap(),
            "/home/user/projects/a",
            vec![],
            vec![],
        )
        .unwrap();
        let proj_b = Project::new(
            tenant,
            "Project B".into(),
            Slug::parse("proj-b").unwrap(),
            "/home/user/projects/b",
            vec![],
            vec![],
        )
        .unwrap();

        let comp = Component::new(
            tenant,
            &proj_a,
            "Service A".into(),
            Slug::parse("service-a").unwrap(),
            Some("crates/service-a"),
        )
        .unwrap();

        // Scoping check for project B must fail
        let err = comp.verify_scope(tenant, proj_b.id).unwrap_err();
        assert_eq!(
            err,
            ProjectError::CrossProjectComponent {
                expected_project: proj_b.id,
                actual_project: proj_a.id,
            }
        );
    }
}
