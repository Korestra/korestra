// SPDX-License-Identifier: Apache-2.0
//! Seen in the browser pass: right after `korestra serve`
//! started, the worker was already reading the new
//! project, but Review said nothing was running — the status knew only about
//! passes started by the API in this process — so "Read collected sources
//! now" looked like it did nothing.

#[path = "support/chat_fixture.rs"]
mod chat_fixture;
#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use chat_fixture::*;

#[tokio::test]
async fn review_says_a_pass_is_running_whoever_runs_it() {
    let f = fixture().await;
    let url = format!("/api/v1/projects/{}/distill", f.project);

    let (_, st) = call(&f.state, "GET", &url, None).await;
    assert_eq!(st["running"], false, "{st}");

    // Another process (the worker) holds the project's pass lock.
    let mut other = f.pg.pool.acquire().await.unwrap().detach();
    let (k1, k2) = korestra_api::pipeline::project_lock_key(*f.project.as_uuid());
    let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1, $2)")
        .bind(k1)
        .bind(k2)
        .fetch_one(&mut other)
        .await
        .unwrap();
    assert!(got);

    let (_, st) = call(&f.state, "GET", &url, None).await;
    assert_eq!(st["running"], true, "{st}");

    let _: bool = sqlx::query_scalar("SELECT pg_advisory_unlock($1, $2)")
        .bind(k1)
        .bind(k2)
        .fetch_one(&mut other)
        .await
        .unwrap();
    let (_, st) = call(&f.state, "GET", &url, None).await;
    assert_eq!(st["running"], false, "{st}");

    drop(other);
    std::fs::remove_dir_all(&f.dir).ok();
    f.pg.pool.close().await;
}
