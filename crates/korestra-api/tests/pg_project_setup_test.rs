// SPDX-License-Identifier: Apache-2.0
//! Project setup from a description and links:
//!
//! * a new project is given a description and its sources as links;
//! * local path, include/exclude patterns and components are gone; Korestra keeps
//!   its own folder per project.

use axum::http::StatusCode;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
#[path = "support/loop_world.rs"]
mod loop_world;
use loop_world::World;

#[tokio::test]
async fn components_are_gone() {
    let w = World::new("nocomp").await;
    let (status, _) = w
        .call(
            "GET",
            &format!("/api/v1/projects/{}/components", w.project),
            None,
        )
        .await;
    assert!(
        status == StatusCode::NOT_FOUND || status == StatusCode::METHOD_NOT_ALLOWED,
        "{status}"
    );
    w.finish().await;
}
