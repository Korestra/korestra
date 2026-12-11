// SPDX-License-Identifier: Apache-2.0
// Shared throwaway-PostgreSQL harness for integration tests.
// Small deliberate duplication of the TempPostgres pattern.

use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::Duration;

use sqlx::PgPool;

/// Claim a free loopback port by actually binding it, then release it for the
/// child to take.
///
/// The previous formula (`58500 + (pid % 100) * 10 + counter`) collided when
/// several test BINARIES ran concurrently under `cargo test --workspace`: two
/// processes whose pids differ by a multiple of 100 derive the same base, so
/// the second cluster fails to start and its tests fail intermittently — flaky
/// failures indistinguishable from real bugs.
///
/// Binding port 0 asks the OS for a port nobody else holds, which removes the
/// collision at its source. A small window remains between our release and the
/// child's bind, so `start` retries: a lost race costs one retry, not a failed
/// test.
fn claim_free_port() -> std::io::Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

pub struct TempPostgres {
    dir: PathBuf,
    child: Child,
    pub pool: PgPool,
    url: String,
}

impl TempPostgres {
    /// Connection URL for tests that must drive external tools (pg_dump /
    /// psql) rather than the sqlx pool.
    #[allow(dead_code)]
    pub fn url(&self) -> &str {
        &self.url
    }
}

impl TempPostgres {
    /// Start a throwaway cluster, retrying if another process wins the race
    /// for the port we just released.
    pub async fn start() -> Result<Self, Box<dyn std::error::Error>> {
        let mut last_err = None;
        for _ in 0..5 {
            match Self::start_once().await {
                Ok(pg) => return Ok(pg),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| "could not start postgres".into()))
    }

    async fn start_once() -> Result<Self, Box<dyn std::error::Error>> {
        let pg_bin_dir = if std::path::Path::new("/usr/lib/postgresql/18/bin/initdb").exists() {
            "/usr/lib/postgresql/18/bin"
        } else if std::path::Path::new("/usr/lib/postgresql/17/bin/initdb").exists() {
            "/usr/lib/postgresql/17/bin"
        } else {
            return Err("PostgreSQL binaries not found".into());
        };
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let base_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("target");
        let dir = base_dir.join(format!("test-pg-hybrid-{timestamp}-{seq}"));
        std::fs::create_dir_all(&dir)?;
        let status = Command::new(format!("{pg_bin_dir}/initdb"))
            .arg("-D")
            .arg(&dir)
            .arg("--auth-local=trust")
            .arg("--auth-host=trust")
            .arg("-U")
            .arg("korestra")
            .output()?;
        if !status.status.success() {
            return Err(
                format!("initdb failed: {}", String::from_utf8_lossy(&status.stderr)).into(),
            );
        }
        let port = claim_free_port()?;
        let log_path = dir.join("pg.log");
        let log_file = std::fs::File::create(&log_path)?;
        let mut child = Command::new(format!("{pg_bin_dir}/postgres"))
            .arg("-D")
            .arg(&dir)
            .arg("-p")
            .arg(port.to_string())
            .arg("-k")
            .arg("/tmp")
            .arg("-h")
            .arg("127.0.0.1")
            .stdout(log_file.try_clone()?)
            .stderr(log_file)
            .spawn()?;
        let url = format!("postgres://korestra@127.0.0.1:{port}/postgres");
        let mut pool = None;
        let mut exit_note = None;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(150)).await;
            if let Ok(Some(status)) = child.try_wait() {
                let log = std::fs::read_to_string(&log_path).unwrap_or_default();
                exit_note = Some(format!("postgres exited: {status}: {log}"));
                break;
            }
            if let Ok(p) = PgPool::connect(&url).await {
                if sqlx::query("SELECT 1").execute(&p).await.is_ok() {
                    pool = Some(p);
                    break;
                }
            }
        }
        let pool = match pool {
            Some(p) => p,
            None => {
                // Do not leak a half-started cluster or its data dir into the
                // retry: a stray postgres holding a port would make the next
                // attempt fail for a different reason.
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_dir_all(&dir);
                return Err(exit_note
                    .unwrap_or_else(|| "timeout waiting for postgres".to_string())
                    .into());
            }
        };
        Ok(Self {
            dir,
            child,
            pool,
            url,
        })
    }
}

impl Drop for TempPostgres {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
