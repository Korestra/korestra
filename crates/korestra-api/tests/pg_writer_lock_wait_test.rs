// SPDX-License-Identifier: Apache-2.0
//! Shared-mode e2e: a Submit made while the agent's memory write
//! ran waited 84 s on `SELECT pg_advisory_lock(..)`, and that wait reached the
//! administrator's "Server problems" as an sqlx slow-statement warning. A
//! wait for the memory writer is expected, not a problem: it is taken by
//! asking again, never by one long statement.

use std::io::Write;
use std::sync::{Arc, Mutex};

use uuid::Uuid;

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
use harness::TempPostgres;

#[derive(Clone)]
struct Buf(Arc<Mutex<Vec<u8>>>);
impl Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn waiting_for_the_memory_writer_is_not_a_slow_statement() {
    let out = Arc::new(Mutex::new(Vec::<u8>::new()));
    let _guard =
        tracing::subscriber::set_default(korestra_api::logfile::WarnLines::new(Buf(out.clone())));
    let pg = TempPostgres::start().await.expect("postgres");
    let project = Uuid::new_v4();
    // Another writer holds the project.
    let mut holder = pg.pool.acquire().await.unwrap().detach();
    assert!(
        korestra_api::memory::try_writer_lock_for(&mut holder, project)
            .await
            .unwrap()
    );
    let pool = pg.pool.clone();
    let waiter = tokio::spawn(async move {
        korestra_api::memory::writer_lock(&pool, (Uuid::new_v4(), project), None).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(1_800)).await;
    assert!(
        !waiter.is_finished(),
        "it waits while the other write holds the project"
    );
    drop(holder);
    let lock = tokio::time::timeout(std::time::Duration::from_secs(10), waiter)
        .await
        .expect("it gets the project once the other write ends")
        .unwrap();
    assert!(lock.is_ok());
    let logged = String::from_utf8(out.lock().unwrap().clone()).unwrap();
    assert!(!logged.contains("slow statement"), "{logged}");
}
