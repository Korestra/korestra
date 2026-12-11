// SPDX-License-Identifier: Apache-2.0
//! Settings a test gives the code the way the app keeps them: a project's own
//! values (its Settings page), in force for what runs inside [`scoped`]. The
//! environment is never where a project's model or login comes from.

#![allow(dead_code)]

use std::collections::HashMap;
use std::future::Future;
use std::sync::Mutex;

static VALUES: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

/// Set `name` to `value` for what runs in [`scoped`] from now on.
pub fn set(name: &str, value: &str) {
    VALUES
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(name.to_string(), value.to_string());
}

/// Unset `name`.
pub fn remove(name: &str) {
    if let Some(v) = VALUES.lock().unwrap().as_mut() {
        v.remove(name);
    }
}

/// Unset everything.
pub fn clear() {
    *VALUES.lock().unwrap() = None;
}

/// What is set now.
pub fn values() -> HashMap<String, String> {
    VALUES.lock().unwrap().clone().unwrap_or_default()
}

/// Run `f` with what is set now, as a project without sign-in has it.
pub async fn scoped<F: Future>(f: F) -> F::Output {
    korestra_api::settings::scoped(
        korestra_api::settings::ProjectScope::local(uuid::Uuid::nil(), uuid::Uuid::nil(), values()),
        f,
    )
    .await
}

/// Save `values` as the project's own settings (its Settings page, without
/// sign-in); `None` removes one.
pub async fn save_for_project(
    pool: &sqlx::PgPool,
    tenant: uuid::Uuid,
    project: uuid::Uuid,
    values: &[(&str, Option<&str>)],
) {
    let changes: serde_json::Map<String, serde_json::Value> = values
        .iter()
        .map(|(k, v)| {
            (
                k.to_string(),
                v.map_or(serde_json::Value::Null, serde_json::Value::from),
            )
        })
        .collect();
    korestra_api::settings::save_local_project(pool, tenant, project, &changes, None)
        .await
        .unwrap();
}
