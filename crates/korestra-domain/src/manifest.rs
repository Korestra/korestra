// SPDX-License-Identifier: Apache-2.0
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::ids::TenantId;
use crate::project::{Component, Project};

/// Manifest schema for Korestra projects (spec pack deliverable).
/// Supports serialization to/from JSON and YAML.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectManifest {
    pub manifest_version: String,
    pub tenant_id: TenantId,
    pub project: ManifestProject,
    #[serde(default)]
    pub components: Vec<ManifestComponent>,
    pub sync: ManifestSync,
    #[serde(default)]
    pub sources: Vec<ManifestSource>,
    #[serde(default)]
    pub authority: BTreeMap<String, String>,
    pub settings: ManifestSettings,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestProject {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub local_path: String,
    #[serde(default)]
    pub owners: Vec<String>,
    #[serde(default)]
    pub reviewers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestComponent {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub relative_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestSync {
    pub interval_hours: u32,
    pub catch_up_on_start: bool,
    pub timezone: String,
}

impl Default for ManifestSync {
    fn default() -> Self {
        Self {
            interval_hours: 24,
            catch_up_on_start: true,
            timezone: "UTC".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestSource {
    #[serde(rename = "type")]
    pub source_type: String,
    pub required: bool,
    #[serde(default)]
    pub credential_ref: Option<String>,
    #[serde(default)]
    pub options: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestSettings {
    pub settings_version: u32,
    #[serde(default)]
    pub inclusion_patterns: Vec<String>,
    #[serde(default)]
    pub exclusion_patterns: Vec<String>,
    pub archived: bool,
}

impl ProjectManifest {
    pub fn from_project(project: &Project, components: &[Component]) -> Self {
        let manifest_project = ManifestProject {
            id: project.id.to_string(),
            slug: project.slug.to_string(),
            name: project.name.clone(),
            local_path: project.local_path.clone(),
            owners: Vec::new(),
            reviewers: Vec::new(),
        };

        let manifest_components = components
            .iter()
            .map(|c| ManifestComponent {
                id: c.id.to_string(),
                slug: c.slug.to_string(),
                name: c.name.clone(),
                relative_path: c.relative_path.clone(),
            })
            .collect();

        let mut authority = BTreeMap::new();
        authority.insert("issue_status".into(), "jira".into());
        authority.insert("implementation_behavior".into(), "github".into());
        authority.insert("architecture_intent".into(), "approved_decisions".into());
        authority.insert("operational_procedure".into(), "approved_runbooks".into());
        authority.insert("conversations".into(), "low".into());

        Self {
            manifest_version: "1.0".into(),
            tenant_id: project.tenant_id,
            project: manifest_project,
            components: manifest_components,
            sync: ManifestSync::default(),
            sources: Vec::new(),
            authority,
            settings: ManifestSettings {
                settings_version: project.settings_version,
                inclusion_patterns: project.inclusion_patterns.clone(),
                exclusion_patterns: project.exclusion_patterns.clone(),
                archived: project.archived,
            },
        }
    }

    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::slug::Slug;

    #[test]
    fn manifest_roundtrips_json() {
        let tenant = TenantId::new();
        let project = Project::new(
            tenant,
            "Payments Core".into(),
            Slug::parse("payments-core").unwrap(),
            "/home/user/projects/payments",
            vec!["src/**".into()],
            vec!["target/**".into()],
        )
        .unwrap();

        let comp = Component::new(
            tenant,
            &project,
            "Worker".into(),
            Slug::parse("worker").unwrap(),
            Some("crates/worker"),
        )
        .unwrap();

        let manifest = ProjectManifest::from_project(&project, &[comp]);
        let json = manifest.to_json().unwrap();
        let roundtrip = ProjectManifest::from_json(&json).unwrap();

        assert_eq!(manifest, roundtrip);
        assert_eq!(roundtrip.project.name, "Payments Core");
        assert_eq!(roundtrip.components.len(), 1);
        assert_eq!(roundtrip.components[0].slug, "worker");
        assert_eq!(roundtrip.settings.settings_version, 1);
    }
}
