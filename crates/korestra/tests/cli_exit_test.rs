// SPDX-License-Identifier: Apache-2.0
//! A refused start must say why, on the terminal and in the log file.
//!
//! Found in the verification: since stderr is copied to
//! `<data-dir>/logs/korestra.log` by a thread, `korestra serve` refusing to start
//! printed nothing at all — the process exited before the thread copied the
//! reason (the shared-mode drill saw only the "log file:" line).

use std::process::Command;

#[test]
fn a_refused_start_says_why_on_screen_and_in_the_log() {
    let dir = std::env::temp_dir().join(format!("korestra-exit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let out = Command::new(env!("CARGO_BIN_EXE_korestra"))
        .args(["serve", "--mode", "shared", "--port", "0", "--data-dir"])
        .arg(dir.join("data"))
        .args(["--database-url", "postgres://nobody@127.0.0.1:1/none"])
        .env_remove("KORESTRA_PUBLIC_URL")
        .env_remove("KORESTRA_OBJECT_MASTER_KEY")
        .output()
        .expect("korestra runs");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("korestra: "),
        "the reason is on screen: {stderr}"
    );
    let log = std::fs::read_to_string(dir.join("data/logs/korestra.log")).unwrap_or_default();
    assert!(log.contains("korestra: "), "and in the log file: {log}");
    let _ = std::fs::remove_dir_all(&dir);
}
