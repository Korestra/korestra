// SPDX-License-Identifier: Apache-2.0
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use chrono::{DateTime, Utc};
use korestra_domain::{Component, ComponentId, Project, ProjectId, Slug, TenantId};
use sqlx::{PgPool, Row};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProjectStoreError {
    #[error("duplicate slug: {0}")]
    DuplicateSlug(String),
    #[error("stale settings update: expected {expected}, actual {actual}")]
    StaleSettingsVersion { expected: u32, actual: u32 },
    #[error("project {0} not found")]
    NotFound(String),
    #[error("cross-project component: expected {expected}, actual {actual}")]
    CrossProjectComponent { expected: String, actual: String },
    #[error("database error: {0}")]
    Database(String),
}

type ProjectMap = HashMap<(TenantId, ProjectId), Project>;
type ComponentMap = HashMap<(TenantId, ProjectId, ComponentId), Component>;

/// In-memory project and component store (thread-safe, zero-dependency).
/// Enforces composite tenant scoping, slug uniqueness and optimistic concurrency.
#[derive(Clone, Default)]
pub struct MemoryProjectStore {
    projects: Arc<RwLock<ProjectMap>>,
    components: Arc<RwLock<ComponentMap>>,
}

impl MemoryProjectStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn create_project(&self, project: &Project) -> Result<(), ProjectStoreError> {
        let mut projs = self.projects.write().unwrap_or_else(|e| e.into_inner());
        // Check duplicate slug in tenant
        for p in projs.values() {
            if p.tenant_id == project.tenant_id && p.slug == project.slug {
                return Err(ProjectStoreError::DuplicateSlug(project.slug.to_string()));
            }
        }
        projs.insert((project.tenant_id, project.id), project.clone());
        Ok(())
    }

    pub fn get_project(
        &self,
        tenant_id: TenantId,
        id: ProjectId,
    ) -> Result<Option<Project>, ProjectStoreError> {
        let projs = self.projects.read().unwrap_or_else(|e| e.into_inner());
        Ok(projs.get(&(tenant_id, id)).cloned())
    }

    pub fn get_project_by_slug(
        &self,
        tenant_id: TenantId,
        slug: &Slug,
    ) -> Result<Option<Project>, ProjectStoreError> {
        let projs = self.projects.read().unwrap_or_else(|e| e.into_inner());
        for p in projs.values() {
            if p.tenant_id == tenant_id && &p.slug == slug {
                return Ok(Some(p.clone()));
            }
        }
        Ok(None)
    }

    pub fn list_projects(
        &self,
        tenant_id: TenantId,
        include_archived: bool,
    ) -> Result<Vec<Project>, ProjectStoreError> {
        let projs = self.projects.read().unwrap_or_else(|e| e.into_inner());
        let mut list: Vec<Project> = projs
            .values()
            .filter(|p| p.tenant_id == tenant_id && (include_archived || !p.archived))
            .cloned()
            .collect();
        list.sort_by_key(|a| a.created_at);
        Ok(list)
    }

    pub fn update_project(
        &self,
        project: &Project,
        expected_version: u32,
    ) -> Result<(), ProjectStoreError> {
        let mut projs = self.projects.write().unwrap_or_else(|e| e.into_inner());
        let key = (project.tenant_id, project.id);
        let existing = projs
            .get(&key)
            .ok_or_else(|| ProjectStoreError::NotFound(project.id.to_string()))?;

        if existing.settings_version != expected_version {
            return Err(ProjectStoreError::StaleSettingsVersion {
                expected: expected_version,
                actual: existing.settings_version,
            });
        }

        // Check duplicate slug if slug changed
        if existing.slug != project.slug {
            for p in projs.values() {
                if p.tenant_id == project.tenant_id && p.id != project.id && p.slug == project.slug
                {
                    return Err(ProjectStoreError::DuplicateSlug(project.slug.to_string()));
                }
            }
        }

        projs.insert(key, project.clone());
        Ok(())
    }

    pub fn create_component(&self, component: &Component) -> Result<(), ProjectStoreError> {
        let projs = self.projects.read().unwrap_or_else(|e| e.into_inner());
        if !projs.contains_key(&(component.tenant_id, component.project_id)) {
            return Err(ProjectStoreError::NotFound(
                component.project_id.to_string(),
            ));
        }
        drop(projs);

        let mut comps = self.components.write().unwrap_or_else(|e| e.into_inner());
        // Check duplicate slug in project
        for c in comps.values() {
            if c.tenant_id == component.tenant_id
                && c.project_id == component.project_id
                && c.slug == component.slug
            {
                return Err(ProjectStoreError::DuplicateSlug(component.slug.to_string()));
            }
        }
        comps.insert(
            (component.tenant_id, component.project_id, component.id),
            component.clone(),
        );
        Ok(())
    }

    pub fn list_components(
        &self,
        tenant_id: TenantId,
        project_id: ProjectId,
    ) -> Result<Vec<Component>, ProjectStoreError> {
        let comps = self.components.read().unwrap_or_else(|e| e.into_inner());
        let mut list: Vec<Component> = comps
            .values()
            .filter(|c| c.tenant_id == tenant_id && c.project_id == project_id)
            .cloned()
            .collect();
        list.sort_by_key(|a| a.created_at);
        Ok(list)
    }

    pub fn get_component(
        &self,
        tenant_id: TenantId,
        project_id: ProjectId,
        id: ComponentId,
    ) -> Result<Option<Component>, ProjectStoreError> {
        let comps = self.components.read().unwrap_or_else(|e| e.into_inner());
        Ok(comps.get(&(tenant_id, project_id, id)).cloned())
    }
}

/// Real PostgreSQL adapter for Project and Component records.
/// Uses composite primary/foreign keys and optimistic concurrency version checks.
#[derive(Clone)]
pub struct PgProjectStore {
    pool: PgPool,
}

impl PgProjectStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn init_schema(&self) -> Result<(), ProjectStoreError> {
        crate::ledger::run_embedded_migrations(&self.pool)
            .await
            .map_err(|e| ProjectStoreError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn create_project(&self, project: &Project) -> Result<(), ProjectStoreError> {
        // Ensure parent tenant exists to satisfy composite foreign key
        let _ = sqlx::query(
            "INSERT INTO tenants (id, name, slug, mode, region, policy_version, created_at, updated_at)
             VALUES ($1, 'Default Tenant', $2, 'local', 'local', 1, NOW(), NOW())
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(*project.tenant_id.as_uuid())
        .bind(format!("tenant-{}", &project.tenant_id.to_string()[..8]))
        .execute(&self.pool)
        .await;

        let query = r#"
        INSERT INTO projects (
            tenant_id, id, name, slug, local_path,
            inclusion_patterns, exclusion_patterns,
            archived, settings_version, created_at, updated_at, description
        ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
        "#;

        let inc_json = serde_json::to_value(&project.inclusion_patterns)
            .map_err(|e| ProjectStoreError::Database(e.to_string()))?;
        let exc_json = serde_json::to_value(&project.exclusion_patterns)
            .map_err(|e| ProjectStoreError::Database(e.to_string()))?;

        let res = sqlx::query(query)
            .bind(*project.tenant_id.as_uuid())
            .bind(*project.id.as_uuid())
            .bind(&project.name)
            .bind(project.slug.as_str())
            .bind(&project.local_path)
            .bind(inc_json)
            .bind(exc_json)
            .bind(project.archived)
            .bind(project.settings_version as i32)
            .bind(project.created_at)
            .bind(project.updated_at)
            .bind(&project.description)
            .execute(&self.pool)
            .await;

        match res {
            Ok(_) => Ok(()),
            Err(sqlx::Error::Database(db_err)) if db_err.is_unique_violation() => {
                Err(ProjectStoreError::DuplicateSlug(project.slug.to_string()))
            }
            Err(e) => Err(ProjectStoreError::Database(e.to_string())),
        }
    }

    pub async fn get_project(
        &self,
        tenant_id: TenantId,
        id: ProjectId,
    ) -> Result<Option<Project>, ProjectStoreError> {
        let query = r#"
        SELECT tenant_id, id, name, slug, local_path,
               inclusion_patterns, exclusion_patterns,
               archived, settings_version, created_at, updated_at, description
        FROM projects
        WHERE tenant_id = $1 AND id = $2
        "#;

        let row = sqlx::query(query)
            .bind(*tenant_id.as_uuid())
            .bind(*id.as_uuid())
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| ProjectStoreError::Database(e.to_string()))?;

        match row {
            Some(r) => {
                let slug_str: String = r.get("slug");
                let slug = Slug::parse(&slug_str)
                    .map_err(|e| ProjectStoreError::Database(e.to_string()))?;
                let inc_val: serde_json::Value = r.get("inclusion_patterns");
                let exc_val: serde_json::Value = r.get("exclusion_patterns");
                let inc: Vec<String> = serde_json::from_value(inc_val).unwrap_or_default();
                let exc: Vec<String> = serde_json::from_value(exc_val).unwrap_or_default();
                let version: i32 = r.get("settings_version");
                let created: DateTime<Utc> = r.get("created_at");
                let updated: DateTime<Utc> = r.get("updated_at");

                Ok(Some(Project {
                    tenant_id,
                    id,
                    name: r.get("name"),
                    slug,
                    description: r.get("description"),
                    local_path: r.get("local_path"),
                    inclusion_patterns: inc,
                    exclusion_patterns: exc,
                    archived: r.get("archived"),
                    settings_version: version as u32,
                    created_at: created,
                    updated_at: updated,
                }))
            }
            None => Ok(None),
        }
    }

    pub async fn update_project(
        &self,
        project: &Project,
        expected_version: u32,
    ) -> Result<(), ProjectStoreError> {
        let query = r#"
        UPDATE projects SET
            name = $1,
            slug = $2,
            local_path = $3,
            inclusion_patterns = $4,
            exclusion_patterns = $5,
            archived = $6,
            settings_version = $7,
            updated_at = $8,
            description = $12
        WHERE tenant_id = $9 AND id = $10 AND settings_version = $11
        "#;

        let inc_json = serde_json::to_value(&project.inclusion_patterns)
            .map_err(|e| ProjectStoreError::Database(e.to_string()))?;
        let exc_json = serde_json::to_value(&project.exclusion_patterns)
            .map_err(|e| ProjectStoreError::Database(e.to_string()))?;

        let res = sqlx::query(query)
            .bind(&project.name)
            .bind(project.slug.as_str())
            .bind(&project.local_path)
            .bind(inc_json)
            .bind(exc_json)
            .bind(project.archived)
            .bind(project.settings_version as i32)
            .bind(project.updated_at)
            .bind(*project.tenant_id.as_uuid())
            .bind(*project.id.as_uuid())
            .bind(expected_version as i32)
            .bind(&project.description)
            .execute(&self.pool)
            .await;

        match res {
            Ok(result) => {
                if result.rows_affected() == 0 {
                    // Either row not found or settings_version didn't match
                    let check = self.get_project(project.tenant_id, project.id).await?;
                    match check {
                        Some(current) => Err(ProjectStoreError::StaleSettingsVersion {
                            expected: expected_version,
                            actual: current.settings_version,
                        }),
                        None => Err(ProjectStoreError::NotFound(project.id.to_string())),
                    }
                } else {
                    Ok(())
                }
            }
            Err(sqlx::Error::Database(db_err)) if db_err.is_unique_violation() => {
                Err(ProjectStoreError::DuplicateSlug(project.slug.to_string()))
            }
            Err(e) => Err(ProjectStoreError::Database(e.to_string())),
        }
    }

    pub async fn list_projects(
        &self,
        tenant_id: TenantId,
        include_archived: bool,
    ) -> Result<Vec<Project>, ProjectStoreError> {
        let query = if include_archived {
            r#"
            SELECT tenant_id, id, name, slug, local_path,
                   inclusion_patterns, exclusion_patterns,
                   archived, settings_version, created_at, updated_at, description
            FROM projects
            WHERE tenant_id = $1
            ORDER BY created_at ASC
            "#
        } else {
            r#"
            SELECT tenant_id, id, name, slug, local_path,
                   inclusion_patterns, exclusion_patterns,
                   archived, settings_version, created_at, updated_at, description
            FROM projects
            WHERE tenant_id = $1 AND archived = FALSE
            ORDER BY created_at ASC
            "#
        };

        let rows = sqlx::query(query)
            .bind(*tenant_id.as_uuid())
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ProjectStoreError::Database(e.to_string()))?;

        let mut list = Vec::new();
        for r in rows {
            let slug_str: String = r.get("slug");
            let slug =
                Slug::parse(&slug_str).map_err(|e| ProjectStoreError::Database(e.to_string()))?;
            let inc_val: serde_json::Value = r.get("inclusion_patterns");
            let exc_val: serde_json::Value = r.get("exclusion_patterns");
            let inc: Vec<String> = serde_json::from_value(inc_val).unwrap_or_default();
            let exc: Vec<String> = serde_json::from_value(exc_val).unwrap_or_default();
            let proj_id_raw: uuid::Uuid = r.get("id");
            let version: i32 = r.get("settings_version");
            let created: DateTime<Utc> = r.get("created_at");
            let updated: DateTime<Utc> = r.get("updated_at");

            list.push(Project {
                tenant_id,
                id: ProjectId::from_uuid(proj_id_raw),
                name: r.get("name"),
                slug,
                description: r.get("description"),
                local_path: r.get("local_path"),
                inclusion_patterns: inc,
                exclusion_patterns: exc,
                archived: r.get("archived"),
                settings_version: version as u32,
                created_at: created,
                updated_at: updated,
            });
        }
        Ok(list)
    }

    pub async fn create_component(&self, component: &Component) -> Result<(), ProjectStoreError> {
        let query = r#"
        INSERT INTO components (
            tenant_id, project_id, id, name, slug, relative_path, created_at
        ) VALUES ($1, $2, $3, $4, $5, $6, $7)
        "#;

        let res = sqlx::query(query)
            .bind(*component.tenant_id.as_uuid())
            .bind(*component.project_id.as_uuid())
            .bind(*component.id.as_uuid())
            .bind(&component.name)
            .bind(component.slug.as_str())
            .bind(&component.relative_path)
            .bind(component.created_at)
            .execute(&self.pool)
            .await;

        match res {
            Ok(_) => Ok(()),
            Err(sqlx::Error::Database(db_err)) => {
                if db_err.is_foreign_key_violation() {
                    Err(ProjectStoreError::NotFound(
                        component.project_id.to_string(),
                    ))
                } else if db_err.is_unique_violation() {
                    Err(ProjectStoreError::DuplicateSlug(component.slug.to_string()))
                } else {
                    Err(ProjectStoreError::Database(db_err.to_string()))
                }
            }
            Err(e) => Err(ProjectStoreError::Database(e.to_string())),
        }
    }

    pub async fn list_components(
        &self,
        tenant_id: TenantId,
        project_id: ProjectId,
    ) -> Result<Vec<Component>, ProjectStoreError> {
        let query = r#"
        SELECT tenant_id, project_id, id, name, slug, relative_path, created_at
        FROM components
        WHERE tenant_id = $1 AND project_id = $2
        ORDER BY created_at ASC
        "#;

        let rows = sqlx::query(query)
            .bind(*tenant_id.as_uuid())
            .bind(*project_id.as_uuid())
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ProjectStoreError::Database(e.to_string()))?;

        let mut list = Vec::new();
        for r in rows {
            let slug_str: String = r.get("slug");
            let slug =
                Slug::parse(&slug_str).map_err(|e| ProjectStoreError::Database(e.to_string()))?;
            let comp_id_raw: uuid::Uuid = r.get("id");
            let created: DateTime<Utc> = r.get("created_at");

            list.push(Component {
                tenant_id,
                project_id,
                id: ComponentId::from_uuid(comp_id_raw),
                name: r.get("name"),
                slug,
                relative_path: r.get("relative_path"),
                created_at: created,
            });
        }
        Ok(list)
    }

    pub async fn get_component(
        &self,
        tenant_id: TenantId,
        project_id: ProjectId,
        id: ComponentId,
    ) -> Result<Option<Component>, ProjectStoreError> {
        let row = sqlx::query(
            "SELECT tenant_id, project_id, id, name, slug, relative_path, created_at
               FROM components
              WHERE tenant_id = $1 AND project_id = $2 AND id = $3",
        )
        .bind(*tenant_id.as_uuid())
        .bind(*project_id.as_uuid())
        .bind(*id.as_uuid())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ProjectStoreError::Database(e.to_string()))?;
        let Some(r) = row else { return Ok(None) };
        let slug_str: String = r.get("slug");
        let slug =
            Slug::parse(&slug_str).map_err(|e| ProjectStoreError::Database(e.to_string()))?;
        Ok(Some(Component {
            tenant_id,
            project_id,
            id,
            name: r.get("name"),
            slug,
            relative_path: r.get("relative_path"),
            created_at: r.get("created_at"),
        }))
    }

    pub async fn get_project_by_slug(
        &self,
        tenant_id: TenantId,
        slug: &Slug,
    ) -> Result<Option<Project>, ProjectStoreError> {
        let row = sqlx::query("SELECT id FROM projects WHERE tenant_id = $1 AND slug = $2")
            .bind(*tenant_id.as_uuid())
            .bind(slug.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| ProjectStoreError::Database(e.to_string()))?;
        match row {
            Some(r) => {
                let id: uuid::Uuid = r.get("id");
                self.get_project(tenant_id, ProjectId::from_uuid(id)).await
            }
            None => Ok(None),
        }
    }
}

/// Storage port for projects/components. Both the in-memory and PostgreSQL
/// adapters implement it so the API can select durability without changing
/// handler logic. Implementations are `Send + Sync` and tenant-scoped.
#[async_trait::async_trait]
pub trait ProjectStore: Send + Sync {
    async fn create_project(&self, project: &Project) -> Result<(), ProjectStoreError>;
    async fn get_project(
        &self,
        tenant_id: TenantId,
        id: ProjectId,
    ) -> Result<Option<Project>, ProjectStoreError>;
    async fn get_project_by_slug(
        &self,
        tenant_id: TenantId,
        slug: &Slug,
    ) -> Result<Option<Project>, ProjectStoreError>;
    async fn list_projects(
        &self,
        tenant_id: TenantId,
        include_archived: bool,
    ) -> Result<Vec<Project>, ProjectStoreError>;
    async fn update_project(
        &self,
        project: &Project,
        expected_version: u32,
    ) -> Result<(), ProjectStoreError>;
    async fn create_component(&self, component: &Component) -> Result<(), ProjectStoreError>;
    async fn list_components(
        &self,
        tenant_id: TenantId,
        project_id: ProjectId,
    ) -> Result<Vec<Component>, ProjectStoreError>;
    async fn get_component(
        &self,
        tenant_id: TenantId,
        project_id: ProjectId,
        id: ComponentId,
    ) -> Result<Option<Component>, ProjectStoreError>;
}

#[async_trait::async_trait]
impl ProjectStore for MemoryProjectStore {
    async fn create_project(&self, project: &Project) -> Result<(), ProjectStoreError> {
        MemoryProjectStore::create_project(self, project)
    }
    async fn get_project(
        &self,
        tenant_id: TenantId,
        id: ProjectId,
    ) -> Result<Option<Project>, ProjectStoreError> {
        MemoryProjectStore::get_project(self, tenant_id, id)
    }
    async fn get_project_by_slug(
        &self,
        tenant_id: TenantId,
        slug: &Slug,
    ) -> Result<Option<Project>, ProjectStoreError> {
        MemoryProjectStore::get_project_by_slug(self, tenant_id, slug)
    }
    async fn list_projects(
        &self,
        tenant_id: TenantId,
        include_archived: bool,
    ) -> Result<Vec<Project>, ProjectStoreError> {
        MemoryProjectStore::list_projects(self, tenant_id, include_archived)
    }
    async fn update_project(
        &self,
        project: &Project,
        expected_version: u32,
    ) -> Result<(), ProjectStoreError> {
        MemoryProjectStore::update_project(self, project, expected_version)
    }
    async fn create_component(&self, component: &Component) -> Result<(), ProjectStoreError> {
        MemoryProjectStore::create_component(self, component)
    }
    async fn list_components(
        &self,
        tenant_id: TenantId,
        project_id: ProjectId,
    ) -> Result<Vec<Component>, ProjectStoreError> {
        MemoryProjectStore::list_components(self, tenant_id, project_id)
    }
    async fn get_component(
        &self,
        tenant_id: TenantId,
        project_id: ProjectId,
        id: ComponentId,
    ) -> Result<Option<Component>, ProjectStoreError> {
        MemoryProjectStore::get_component(self, tenant_id, project_id, id)
    }
}

#[async_trait::async_trait]
impl ProjectStore for PgProjectStore {
    async fn create_project(&self, project: &Project) -> Result<(), ProjectStoreError> {
        PgProjectStore::create_project(self, project).await
    }
    async fn get_project(
        &self,
        tenant_id: TenantId,
        id: ProjectId,
    ) -> Result<Option<Project>, ProjectStoreError> {
        PgProjectStore::get_project(self, tenant_id, id).await
    }
    async fn get_project_by_slug(
        &self,
        tenant_id: TenantId,
        slug: &Slug,
    ) -> Result<Option<Project>, ProjectStoreError> {
        PgProjectStore::get_project_by_slug(self, tenant_id, slug).await
    }
    async fn list_projects(
        &self,
        tenant_id: TenantId,
        include_archived: bool,
    ) -> Result<Vec<Project>, ProjectStoreError> {
        PgProjectStore::list_projects(self, tenant_id, include_archived).await
    }
    async fn update_project(
        &self,
        project: &Project,
        expected_version: u32,
    ) -> Result<(), ProjectStoreError> {
        PgProjectStore::update_project(self, project, expected_version).await
    }
    async fn create_component(&self, component: &Component) -> Result<(), ProjectStoreError> {
        PgProjectStore::create_component(self, component).await
    }
    async fn list_components(
        &self,
        tenant_id: TenantId,
        project_id: ProjectId,
    ) -> Result<Vec<Component>, ProjectStoreError> {
        PgProjectStore::list_components(self, tenant_id, project_id).await
    }
    async fn get_component(
        &self,
        tenant_id: TenantId,
        project_id: ProjectId,
        id: ComponentId,
    ) -> Result<Option<Component>, ProjectStoreError> {
        PgProjectStore::get_component(self, tenant_id, project_id, id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_store_enforces_scoping_uniqueness_and_optimistic_locking() {
        let store = MemoryProjectStore::new();
        let tenant_a = TenantId::new();
        let tenant_b = TenantId::new();

        let mut proj1 = Project::new(
            tenant_a,
            "Alpha".into(),
            Slug::parse("alpha").unwrap(),
            "/home/user/projects/alpha",
            vec!["src/**".into()],
            vec![],
        )
        .unwrap();

        // 1. Create project
        store.create_project(&proj1).expect("create proj1");

        // 2. Duplicate slug in same tenant must fail
        let dup = Project::new(
            tenant_a,
            "Alpha Dup".into(),
            Slug::parse("alpha").unwrap(),
            "/home/user/projects/alpha-2",
            vec![],
            vec![],
        )
        .unwrap();
        let err = store.create_project(&dup).unwrap_err();
        assert_eq!(err, ProjectStoreError::DuplicateSlug("alpha".into()));

        // 3. Same slug in DIFFERENT tenant must succeed (tenant-scoped uniqueness)
        let other_tenant_proj = Project::new(
            tenant_b,
            "Alpha in B".into(),
            Slug::parse("alpha").unwrap(),
            "/home/user/projects/alpha-b",
            vec![],
            vec![],
        )
        .unwrap();
        store
            .create_project(&other_tenant_proj)
            .expect("tenant B alpha");

        // 4. Stable ID survives rename
        let orig_id = proj1.id;
        proj1
            .update_settings(
                1,
                korestra_domain::ProjectSettingsUpdate {
                    name: Some("Alpha Renamed".into()),
                    slug: Some(Slug::parse("alpha-renamed").unwrap()),
                    ..Default::default()
                },
            )
            .unwrap();
        store.update_project(&proj1, 1).expect("update project");

        let fetched = store.get_project(tenant_a, orig_id).unwrap().unwrap();
        assert_eq!(fetched.id, orig_id);
        assert_eq!(fetched.name, "Alpha Renamed");
        assert_eq!(fetched.settings_version, 2);

        // 5. Stale settings update rejected
        let stale_err = store.update_project(&proj1, 1).unwrap_err();
        assert_eq!(
            stale_err,
            ProjectStoreError::StaleSettingsVersion {
                expected: 1,
                actual: 2
            }
        );

        // 6. Cross-tenant access isolation
        assert!(store.get_project(tenant_b, orig_id).unwrap().is_none());

        // 7. Component creation and listing
        let comp = Component::new(
            tenant_a,
            &proj1,
            "API".into(),
            Slug::parse("api").unwrap(),
            Some("crates/api"),
        )
        .unwrap();
        store.create_component(&comp).expect("create component");

        let comps = store.list_components(tenant_a, proj1.id).unwrap();
        assert_eq!(comps.len(), 1);
        assert_eq!(comps[0].slug.as_str(), "api");

        // Cross-project listing returns empty
        let proj2 = Project::new(
            tenant_a,
            "Beta".into(),
            Slug::parse("beta").unwrap(),
            "/home/user/projects/beta",
            vec![],
            vec![],
        )
        .unwrap();
        store.create_project(&proj2).unwrap();
        assert!(store
            .list_components(tenant_a, proj2.id)
            .unwrap()
            .is_empty());
    }
}
