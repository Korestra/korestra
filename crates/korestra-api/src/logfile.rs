// SPDX-License-Identifier: Apache-2.0
//! The log file.
//!
//! Everything `korestra serve` and `korestra worker` print to stderr
//! — the collection worker, extraction, notifications, errors — is also
//! written, timestamped, to `<data-dir>/logs/korestra.log`. Before this the only
//! record was the terminal that happened to be open.
//!
//! Nothing new is printed here: the file receives exactly what the process
//! already wrote to stderr, and no component prints a credential.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

/// Rotate when the file passes this size; keep this many old files.
pub const MAX_BYTES: u64 = 10 * 1024 * 1024;
pub const KEEP: usize = 3;

/// `<data-dir>/logs/korestra.log`.
pub fn log_path(data_dir: &Path) -> PathBuf {
    data_dir.join("logs").join("korestra.log")
}

/// Appends timestamped lines to the log file, rotating it by size.
pub struct LogWriter {
    path: PathBuf,
    file: std::fs::File,
    written: u64,
    max: u64,
    keep: usize,
}

impl LogWriter {
    pub fn open(path: &Path) -> std::io::Result<Self> {
        Self::open_with(path, MAX_BYTES, KEEP)
    }

    /// Rotate at `max` bytes, keeping `keep` old files.
    pub fn open_with(path: &Path, max: u64, keep: usize) -> std::io::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = open_append(path)?;
        let written = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut w = Self {
            path: path.to_path_buf(),
            file,
            written,
            max,
            keep,
        };
        if w.written >= w.max {
            w.rotate()?;
        }
        Ok(w)
    }

    /// One line, prefixed with the time it was written.
    pub fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        let stamped = format!(
            "{} {}\n",
            chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            line.trim_end_matches(['\r', '\n'])
        );
        self.file.write_all(stamped.as_bytes())?;
        self.written += stamped.len() as u64;
        if self.written >= self.max {
            self.rotate()?;
        }
        Ok(())
    }

    /// `korestra.log` → `korestra.log.1` → … → `korestra.log.<keep>` (dropped).
    fn rotate(&mut self) -> std::io::Result<()> {
        self.file.flush()?;
        for i in (1..self.keep).rev() {
            let from = numbered(&self.path, i);
            if from.exists() {
                std::fs::rename(&from, numbered(&self.path, i + 1))?;
            }
        }
        if self.keep == 0 {
            std::fs::remove_file(&self.path)?;
        } else {
            std::fs::rename(&self.path, numbered(&self.path, 1))?;
        }
        self.file = open_append(&self.path)?;
        self.written = 0;
        Ok(())
    }
}

fn numbered(path: &Path, i: usize) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(format!(".{i}"));
    PathBuf::from(s)
}

fn open_append(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Only the owner reads what the service printed.
        opts.mode(0o600);
    }
    opts.open(path)
}

/// Copy this process's stderr into the log file from now on, while still
/// writing it to the terminal (or journal) as before. Returns the path.
///
/// Unix only: stderr (fd 2) is pointed at a pipe whose reader thread writes
/// each line to the original stderr and to the file.
#[cfg(unix)]
pub fn tee_stderr(data_dir: &Path) -> Result<PathBuf, String> {
    use std::os::fd::FromRawFd;

    let path = log_path(data_dir);
    let mut writer = LogWriter::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: plain POSIX calls on descriptors this function owns; each
    // result is checked before the descriptor is used.
    let original = unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return Err(format!("pipe: {}", std::io::Error::last_os_error()));
        }
        let original = libc::dup(libc::STDERR_FILENO);
        if original < 0 {
            return Err(format!("dup: {}", std::io::Error::last_os_error()));
        }
        if libc::dup2(fds[1], libc::STDERR_FILENO) < 0 {
            return Err(format!("dup2: {}", std::io::Error::last_os_error()));
        }
        libc::close(fds[1]);
        original
    };
    // SAFETY: both descriptors were just created above and are owned here.
    let reader = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let mut terminal = unsafe { std::fs::File::from_raw_fd(original) };
    let handle = std::thread::Builder::new()
        .name("korestra-log".into())
        .spawn(move || {
            let mut lines = BufReader::new(reader);
            let mut line = String::new();
            loop {
                line.clear();
                match lines.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let _ = terminal.write_all(line.as_bytes());
                        let _ = writer.write_line(&line);
                    }
                }
            }
        })
        .map_err(|e| format!("log thread: {e}"))?;
    if let Ok(mut t) = TEE.lock() {
        *t = Some((original_for_restore(original), handle));
    }
    Ok(path)
}

/// The original stderr and the copying thread, for [`finish`].
#[cfg(unix)]
static TEE: std::sync::Mutex<Option<(libc::c_int, std::thread::JoinHandle<()>)>> =
    std::sync::Mutex::new(None);

/// A second descriptor of the original stderr: the first one belongs to the
/// copying thread.
#[cfg(unix)]
fn original_for_restore(original: libc::c_int) -> libc::c_int {
    // SAFETY: `original` is a valid descriptor owned by the copying thread;
    // `dup` only adds a reference to the same open file.
    unsafe { libc::dup(original) }
}

/// Before the process exits: point stderr back at the terminal, which closes
/// the pipe, and wait until everything written so far is on the terminal and
/// in the log file. Without this, the last lines — the reason a start was
/// refused — were lost when `exit` came first.
#[cfg(unix)]
pub fn finish() {
    let Some((original, handle)) = TEE.lock().ok().and_then(|mut t| t.take()) else {
        return;
    };
    use std::io::Write;
    let _ = std::io::stderr().flush();
    // SAFETY: `original` is a descriptor this module duplicated; replacing
    // STDERR_FILENO with it closes the pipe's last write end.
    unsafe {
        libc::dup2(original, libc::STDERR_FILENO);
        libc::close(original);
    }
    let _ = handle.join();
}

#[cfg(not(unix))]
pub fn finish() {}

#[cfg(not(unix))]
pub fn tee_stderr(data_dir: &Path) -> Result<PathBuf, String> {
    let _ = data_dir;
    Err("the log file is written on Unix only".into())
}

/// A `tracing` subscriber that writes WARN and ERROR events as one line each
/// (`WARN <target>: <message> key=value …`). Korestra had none, so every
/// `tracing::warn!` was dropped and a failed model call left no trace in
/// `korestra.log`.
pub struct WarnLines<W> {
    out: std::sync::Mutex<W>,
}

impl<W: Write> WarnLines<W> {
    pub fn new(out: W) -> Self {
        Self {
            out: std::sync::Mutex::new(out),
        }
    }
}

/// An event's message and its other fields, as text.
#[derive(Default)]
struct EventText {
    message: String,
    fields: String,
}

impl tracing::field::Visit for EventText {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.fields.push_str(&format!(" {}={value}", field.name()));
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields
                .push_str(&format!(" {}={value:?}", field.name()));
        }
    }
}

impl<W: Write + Send + 'static> tracing::Subscriber for WarnLines<W> {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::WARN
    }

    fn register_callsite(
        &self,
        metadata: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        if self.enabled(metadata) {
            tracing::subscriber::Interest::always()
        } else {
            tracing::subscriber::Interest::never()
        }
    }

    fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
        Some(tracing::level_filters::LevelFilter::WARN)
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut text = EventText::default();
        event.record(&mut text);
        let meta = event.metadata();
        let line = format!(
            "{} {}: {}{}\n",
            meta.level(),
            meta.target(),
            text.message,
            text.fields
        );
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        let _ = out.write_all(line.as_bytes());
        let _ = out.flush();
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

/// Send WARN and ERROR events to stderr for the life of the process — which
/// `korestra serve` and `korestra worker` copy into `korestra.log` (`tee_stderr`). Once.
pub fn install_stderr_warnings() {
    let _ = tracing::subscriber::set_global_default(WarnLines::new(std::io::stderr()));
}

/// Words that mark a line as a problem worth showing.
const PROBLEM_WORDS: &[&str] = &[
    "error",
    // `WarnLines`: every warning is one.
    "warn ",
    "failed",
    "fatal",
    "refused",
    "denied",
    "lost",
    "not recorded",
    "panicked",
    "transient",
    "unavailable",
];

pub fn is_problem(line: &str) -> bool {
    // The command that shows problems is not one (the startup line names it,
    // with the program's name).
    let lower = line.to_ascii_lowercase().replace(" logs --errors", "");
    PROBLEM_WORDS.iter().any(|w| lower.contains(w))
}

/// The last `n` lines of the log (only problems with `problems_only`),
/// oldest first. A missing file is an empty list.
pub fn tail(data_dir: &Path, n: usize, problems_only: bool) -> Vec<String> {
    tail_path(&log_path(data_dir), n, problems_only)
}

/// [`tail`] of any log file.
pub fn tail_path(path: &Path, n: usize, problems_only: bool) -> Vec<String> {
    let Ok(file) = std::fs::File::open(path) else {
        return vec![];
    };
    // Read at most the last 2 MB: enough for any tail worth showing.
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut reader = BufReader::new(file);
    if len > 2 * 1024 * 1024 {
        use std::io::{Seek, SeekFrom};
        let _ = reader.seek(SeekFrom::Start(len - 2 * 1024 * 1024));
        let mut partial = String::new();
        let _ = reader.read_line(&mut partial);
    }
    let mut keep: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    for line in reader.lines().map_while(Result::ok) {
        if problems_only && !is_problem(&line) {
            continue;
        }
        keep.push_back(line);
        if keep.len() > n {
            keep.pop_front();
        }
    }
    keep.into_iter().collect()
}

// ---------------------------------------------------------------------------
// The agent log
// ---------------------------------------------------------------------------

/// The agent log rotates at 2.5 MB and keeps one old file: at most 5 MB.
pub const AGENT_LOG_MAX_BYTES: u64 = 5 * 1024 * 1024 / 2;

/// `<data-dir>/logs/agent.log`: what every agent run is doing, step by step
/// (model call, tool, publication, memory rewrite), and a "still running"
/// line while one call takes long — so a run that seems stuck says where.
pub fn agent_log_path(data_dir: &Path) -> PathBuf {
    data_dir.join("logs").join("agent.log")
}

static AGENT_LOG: std::sync::Mutex<Option<LogWriter>> = std::sync::Mutex::new(None);

/// Start writing the agent log under `data_dir`. Without it (tests, other
/// commands) [`agent_info`] writes nothing.
pub fn init_agent_log(data_dir: &Path) -> Result<PathBuf, String> {
    let path = agent_log_path(data_dir);
    let writer = LogWriter::open_with(&path, AGENT_LOG_MAX_BYTES, 1)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if let Ok(mut w) = AGENT_LOG.lock() {
        *w = Some(writer);
    }
    Ok(path)
}

/// One line of the agent log, for the run whose id starts with `run`.
pub fn agent_info(run: &str, message: &str) {
    if let Ok(mut w) = AGENT_LOG.lock() {
        if let Some(w) = w.as_mut() {
            let short: String = run.chars().take(8).collect();
            let _ = w.write_line(&format!("[{short}] {message}"));
        }
    }
}

/// The last `n` lines of the agent log.
pub fn agent_tail(data_dir: &Path, n: usize) -> Vec<String> {
    tail_path(&agent_log_path(data_dir), n, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("korestra-log-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn lines_are_timestamped_and_problems_can_be_picked_out() {
        let d = dir();
        let mut w = LogWriter::open(&log_path(&d)).unwrap();
        w.write_line("collection worker: processed=1 succeeded=1")
            .unwrap();
        w.write_line("collection worker: job error: lease lost\n")
            .unwrap();
        // Korestra's own startup line names `korestra logs --errors`: not a problem
        // (Activity showed it as one, with the full path, at every start).
        w.write_line(
            "log file: /data/logs/korestra.log (`korestra logs --errors` shows what went wrong)",
        )
        .unwrap();
        let all = tail(&d, 10, false);
        assert_eq!(all.len(), 3);
        assert!(
            all[0].contains("T") && all[0].ends_with("succeeded=1"),
            "{all:?}"
        );
        let problems = tail(&d, 10, true);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("lease lost"));
    }

    #[test]
    fn a_full_log_rotates_and_keeps_three_old_files() {
        let d = dir();
        let path = log_path(&d);
        let mut w = LogWriter::open(&path).unwrap();
        let line = "x".repeat(1024 * 1024);
        for _ in 0..45 {
            w.write_line(&line).unwrap();
        }
        assert!(numbered(&path, 1).exists());
        assert!(numbered(&path, 3).exists());
        assert!(!numbered(&path, 4).exists());
        assert!(std::fs::metadata(&path).unwrap().len() < MAX_BYTES);
    }

    #[test]
    fn the_agent_log_stays_under_five_megabytes() {
        let d = dir();
        let path = agent_log_path(&d);
        let mut w = LogWriter::open_with(&path, AGENT_LOG_MAX_BYTES, 1).unwrap();
        let line = "y".repeat(100 * 1024);
        for _ in 0..200 {
            w.write_line(&line).unwrap();
        }
        let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        assert!(numbered(&path, 1).exists());
        assert!(!numbered(&path, 2).exists());
        assert!(size(&path) + size(&numbered(&path, 1)) < 5 * 1024 * 1024 + 200 * 1024);
    }

    #[test]
    fn warnings_become_log_lines_that_count_as_problems() {
        let out = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let sink = SharedBuf(out.clone());
        tracing::subscriber::with_default(WarnLines::new(sink), || {
            tracing::warn!(
                model = %"us.anthropic.claude-opus-5-5",
                custom_agent = true,
                "chat: the model could not compose a reply: {}",
                "the provider answered with no text"
            );
            tracing::debug!("not kept");
        });
        let text = String::from_utf8(out.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1, "{text}");
        assert!(
            lines[0].starts_with(
                "WARN korestra_api::logfile::tests: chat: the model could not compose a reply: \
                 the provider answered with no text"
            ),
            "{text}"
        );
        assert!(
            lines[0].contains("model=us.anthropic.claude-opus-5-5"),
            "{text}"
        );
        assert!(lines[0].contains("custom_agent=true"), "{text}");
        assert!(is_problem(lines[0]));
    }

    #[derive(Clone)]
    struct SharedBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
}
