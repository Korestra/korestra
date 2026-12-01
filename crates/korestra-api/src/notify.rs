// SPDX-License-Identifier: Apache-2.0
//! "…and need to inform me".
//!
//! After a pass, every open proposal is registered with the review router;
//! the ones nobody has been told about (or not for a day) are summarized by
//! meaning, recorded in `notifications` (V17) and delivered to the desktop
//! when one is available. A notification carries a project name and counts —
//! never a statement or a quote.

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Serialize;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::caller::{ApiError, Caller};
use crate::review::ReviewProposal;
use crate::AppState;

/// An item is re-announced at most once a day while it waits.
pub const RENOTIFY_WINDOW_SECS: i64 = 24 * 3600;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct NotificationCounts {
    /// Proposals that disagree with something recorded.
    pub conflicts: usize,
    /// Other changes to what is recorded.
    pub changes: usize,
    /// New statements with nothing recorded to compare against.
    pub new: usize,
    /// Everything open in the project, told about before or not.
    pub total_open: usize,
    /// Statements published automatically since the last notification and
    /// not yet acknowledged.
    #[serde(default)]
    pub added: usize,
    /// Conflicts the agent settled since the last notification, not
    /// yet seen.
    #[serde(default)]
    pub settled: usize,
    /// Findings the agent or chat reported since the last notification, still
    /// open.
    #[serde(default)]
    pub findings: usize,
}

/// What a notification says. Metadata only, by construction: there is no
/// field that could carry a statement or a quote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotificationMessage {
    pub project_id: Uuid,
    pub project_name: String,
    pub title: String,
    pub body: String,
    pub counts: NotificationCounts,
}

/// Where a notification is delivered. The in-app record is written whatever
/// a notifier says.
pub trait Notifier: Send + Sync {
    fn channel(&self) -> &'static str;
    fn deliver(&self, message: &NotificationMessage) -> Result<(), String>;
}

/// A program that can put a notification on the freedesktop session bus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopTool {
    /// `notify-send` (libnotify).
    NotifySend(PathBuf),
    /// `gdbus` (GLib; present on almost every desktop without libnotify).
    Gdbus(PathBuf),
    /// `dbus-send` (the reference D-Bus tools).
    DbusSend(PathBuf),
}

/// The desktop: whichever of `notify-send`, `gdbus` or `dbus-send` this
/// machine has.
pub struct DesktopNotifier {
    tool: DesktopTool,
    /// The session bus address to hand the program when the service's own
    /// environment lacks it (a user service started without it).
    bus: Option<String>,
}

/// A GVariant string literal, for `gdbus call` arguments.
fn gvariant_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

impl DesktopNotifier {
    /// The command line that delivers `message`. Arguments, never a shell:
    /// nothing in the message is interpreted.
    pub fn command(&self, message: &NotificationMessage) -> std::process::Command {
        const APP: &str = korestra_domain::product!();
        let mut cmd = match &self.tool {
            DesktopTool::NotifySend(path) => {
                let mut c = std::process::Command::new(path);
                c.arg(format!("--app-name={APP}"))
                    .arg("--icon=dialog-information")
                    .arg(&message.title)
                    .arg(&message.body);
                c
            }
            DesktopTool::Gdbus(path) => {
                let mut c = std::process::Command::new(path);
                c.args([
                    "call",
                    "--session",
                    "--dest",
                    "org.freedesktop.Notifications",
                    "--object-path",
                    "/org/freedesktop/Notifications",
                    "--method",
                    "org.freedesktop.Notifications.Notify",
                ])
                .arg(gvariant_string(APP))
                .arg("0")
                .arg(gvariant_string("dialog-information"))
                .arg(gvariant_string(&message.title))
                .arg(gvariant_string(&message.body))
                .arg("[]")
                .arg("{}")
                .arg("10000");
                c
            }
            DesktopTool::DbusSend(path) => {
                let mut c = std::process::Command::new(path);
                c.args([
                    "--session",
                    "--type=method_call",
                    "--dest=org.freedesktop.Notifications",
                    "/org/freedesktop/Notifications",
                    "org.freedesktop.Notifications.Notify",
                ])
                .arg(format!("string:{APP}"))
                .arg("uint32:0")
                .arg("string:dialog-information")
                .arg(format!("string:{}", message.title))
                .arg(format!("string:{}", message.body))
                .arg("array:string:")
                .arg("dict:string:string:")
                .arg("int32:10000");
                c
            }
        };
        if let Some(bus) = &self.bus {
            cmd.env("DBUS_SESSION_BUS_ADDRESS", bus);
        }
        cmd
    }

    fn program(&self) -> &str {
        match &self.tool {
            DesktopTool::NotifySend(_) => "notify-send",
            DesktopTool::Gdbus(_) => "gdbus",
            DesktopTool::DbusSend(_) => "dbus-send",
        }
    }
}

impl Notifier for DesktopNotifier {
    fn channel(&self) -> &'static str {
        "desktop"
    }

    fn deliver(&self, message: &NotificationMessage) -> Result<(), String> {
        let mut child = self
            .command(message)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("could not run {}: {e}", self.program()))?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(status)) => {
                    let mut err = String::new();
                    if let Some(mut e) = child.stderr.take() {
                        use std::io::Read as _;
                        let _ = e.read_to_string(&mut err);
                    }
                    return Err(format!(
                        "{} exited with {status}: {}",
                        self.program(),
                        err.trim()
                    ));
                }
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(20))
                }
                Ok(None) => {
                    let _ = child.kill();
                    return Err(format!("{} did not finish within 5 s", self.program()));
                }
                Err(e) => return Err(e.to_string()),
            }
        }
    }
}

/// No delivery outside the app, with the reason recorded as the channel
/// status ("off", or why the desktop is not available).
pub struct InAppOnly {
    reason: String,
}

impl Notifier for InAppOnly {
    fn channel(&self) -> &'static str {
        "desktop"
    }
    fn deliver(&self, _message: &NotificationMessage) -> Result<(), String> {
        Err(self.reason.clone())
    }
}

impl InAppOnly {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

/// Where programs are looked for: `PATH`, then the standard directories a
/// service's reduced `PATH` often leaves out.
fn search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = korestra_domain::environment::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    for d in ["/usr/local/bin", "/usr/bin", "/bin"] {
        let d = PathBuf::from(d);
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    dirs
}

/// The first notifier program found, in order of preference.
pub fn find_desktop_tool(dirs: &[PathBuf]) -> Option<DesktopTool> {
    let find = |name: &str| dirs.iter().map(|dir| dir.join(name)).find(|p| p.is_file());
    find("notify-send")
        .map(DesktopTool::NotifySend)
        .or_else(|| find("gdbus").map(DesktopTool::Gdbus))
        .or_else(|| find("dbus-send").map(DesktopTool::DbusSend))
}

/// This user's session bus: the environment's, else the standard socket.
fn session_bus() -> Option<String> {
    if let Ok(addr) = korestra_domain::environment::var("DBUS_SESSION_BUS_ADDRESS") {
        if !addr.trim().is_empty() {
            return Some(addr);
        }
    }
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let uid = status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))?
        .split_whitespace()
        .next()?
        .to_string();
    let socket = PathBuf::from(format!("/run/user/{uid}/bus"));
    socket
        .exists()
        .then(|| format!("unix:path={}", socket.display()))
}

/// The desktop notifier for a machine with these program directories and
/// this session bus, or why there is none. The message of a machine without
/// a desktop is information, not a failure: notifications are in Inbox.
pub fn desktop_notifier(dirs: &[PathBuf], bus: Option<String>) -> Arc<dyn Notifier> {
    let Some(bus) = bus else {
        return Arc::new(InAppOnly::new(
            "not available on this machine (no desktop session) — notifications are shown in Inbox",
        ));
    };
    match find_desktop_tool(dirs) {
        Some(tool) => Arc::new(DesktopNotifier {
            tool,
            bus: Some(bus),
        }),
        None => Arc::new(InAppOnly::new(
            "not available on this machine (no notify-send, gdbus or dbus-send) — notifications are shown in Inbox",
        )),
    }
}

/// The desktop when this machine has one and `KORESTRA_NOTIFY` is not `off`.
pub fn notifier_from_env() -> Arc<dyn Notifier> {
    let setting = crate::settings::var("KORESTRA_NOTIFY").unwrap_or_default();
    if matches!(
        setting.trim().to_ascii_lowercase().as_str(),
        "off" | "none" | "0" | "false"
    ) {
        return Arc::new(InAppOnly::new("off (KORESTRA_NOTIFY=off)"));
    }
    desktop_notifier(&search_dirs(), session_bus())
}

/// A notification's delivery, in words (`{"desktop": "delivered"}` →
/// `desktop: shown`).
pub fn describe_channels(channels: &serde_json::Map<String, serde_json::Value>) -> String {
    if channels.is_empty() {
        return "recorded in Inbox".into();
    }
    channels
        .iter()
        .map(|(channel, status)| {
            let status = status.as_str().unwrap_or("");
            let said = if status == "delivered" {
                "shown".to_string()
            } else {
                status.to_string()
            };
            format!("{channel}: {said}")
        })
        .collect::<Vec<_>>()
        .join("; ")
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct NotifyReport {
    /// Items that were due (never announced, or not for a day).
    pub due: usize,
    pub notification_id: Option<Uuid>,
    pub counts: NotificationCounts,
    /// Delivery outcome per channel.
    pub channels: serde_json::Map<String, serde_json::Value>,
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Compose the words of a notification from counts alone.
pub fn compose(
    project_id: Uuid,
    project_name: &str,
    counts: NotificationCounts,
) -> NotificationMessage {
    let due = counts.conflicts + counts.changes + counts.new + counts.added + counts.settled;
    let findings = plural(counts.findings, "finding", "findings");
    let title = if due == 0 && counts.findings > 0 {
        format!(
            "{product_name} · {project_name}: {findings} to check",
            product_name = korestra_domain::PRODUCT
        )
    } else {
        format!(
            "{product_name} · {project_name}: {} to review",
            plural(due, "item", "items"),
            product_name = korestra_domain::PRODUCT
        )
    };
    let mut parts = Vec::new();
    if counts.conflicts > 0 {
        parts.push(format!(
            "{} — say which statement is correct",
            plural(counts.conflicts, "conflict", "conflicts")
        ));
    }
    if counts.changes > 0 {
        parts.push(plural(counts.changes, "change", "changes"));
    }
    if counts.new > 0 {
        parts.push(format!("{} new to approve or reject", counts.new));
    }
    if counts.added > 0 {
        parts.push(format!(
            "{} added automatically — mark read or reject",
            counts.added
        ));
    }
    if counts.settled > 0 {
        parts.push(format!(
            "{} settled by the agent — mark read or reopen",
            plural(counts.settled, "conflict", "conflicts")
        ));
    }
    let mut body = parts.join(" · ");
    if due > 0 && counts.total_open > due - counts.added - counts.settled {
        body.push_str(&format!(" ({} waiting in total)", counts.total_open));
    }
    if due > 0 {
        body.push_str(concat!(
            ". Open the Inbox in ",
            korestra_domain::product!(),
            "."
        ));
    }
    if counts.findings > 0 {
        if due > 0 {
            body.push(' ');
        }
        body.push_str(&format!(
            "{findings} from the agent to check: open Agents → Agent feedback."
        ));
    }
    NotificationMessage {
        project_id,
        project_name: project_name.to_string(),
        title,
        body,
        counts,
    }
}

/// The notification pass for one project.
pub async fn notify_project(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    notifier: &dyn Notifier,
) -> Result<NotifyReport, sqlx::Error> {
    // Every open proposal is routed; anything decided is not.
    sqlx::query(
        r#"
        INSERT INTO review_routing (tenant_id, project_id, proposal_id, fingerprint, assignee,
                                    first_seen_at, notify_count, updated_at)
        SELECT p.tenant_id, p.project_id, p.id,
               COALESCE(NULLIF(p.payload->>'fingerprint', ''), p.id::text),
               NULL, p.created_at, 0, NOW()
          FROM proposals p
         WHERE p.tenant_id = $1 AND p.project_id = $2 AND p.status = 'open'
           AND NOT (COALESCE(p.payload, '{}'::jsonb) ? 'left_open_at')
           AND NOT EXISTS (SELECT 1 FROM review_routing r
                            WHERE r.tenant_id = p.tenant_id AND r.project_id = p.project_id
                              AND r.proposal_id = p.id)
        ON CONFLICT DO NOTHING
        "#,
    )
    .bind(tenant)
    .bind(project)
    .execute(pool)
    .await?;
    sqlx::query(
        r#"
        DELETE FROM review_routing r
         WHERE r.tenant_id = $1 AND r.project_id = $2
           AND NOT EXISTS (SELECT 1 FROM proposals p
                            WHERE p.tenant_id = r.tenant_id AND p.project_id = r.project_id
                              AND p.id = r.proposal_id AND p.status = 'open'
                              AND NOT (COALESCE(p.payload, '{}'::jsonb) ? 'left_open_at'))
        "#,
    )
    .bind(tenant)
    .bind(project)
    .execute(pool)
    .await?;

    let router = korestra_storage::ReviewRouter::new(pool.clone());
    let tenant_id = korestra_domain::TenantId::from_uuid(tenant);
    let project_id = korestra_domain::ProjectId::from_uuid(project);
    let due = router
        .due_notifications(tenant_id, project_id, RENOTIFY_WINDOW_SECS)
        .await
        .map_err(|e| match e {
            korestra_storage::RoutingError::Sql(e) => e,
        })?;
    // Published automatically since the last notification, still unread.
    let added = sqlx::query_scalar::<_, i64>(
        r#"
        SELECT count(*) FROM proposals p
         WHERE p.tenant_id = $1 AND p.project_id = $2 AND p.status = 'approved'
           AND p.auto_published_at IS NOT NULL AND p.acknowledged_at IS NULL
           AND p.auto_published_at > COALESCE(
                 (SELECT max(n.created_at) FROM notifications n
                   WHERE n.tenant_id = p.tenant_id AND n.project_id = p.project_id),
                 '-infinity'::timestamptz)
        "#,
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(pool)
    .await? as usize;
    // Conflicts the agent settled since the last notification, unseen.
    let settled = sqlx::query_scalar::<_, i64>(
        r#"
        SELECT count(*) FROM proposals p
         WHERE p.tenant_id = $1 AND p.project_id = $2 AND p.status = 'resolved'
           AND p.payload ? 'settled_by' AND p.acknowledged_at IS NULL
           AND p.updated_at > COALESCE(
                 (SELECT max(n.created_at) FROM notifications n
                   WHERE n.tenant_id = p.tenant_id AND n.project_id = p.project_id),
                 '-infinity'::timestamptz)
        "#,
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(pool)
    .await? as usize;
    // Findings reported since the last notification, still open.
    let findings = sqlx::query_scalar::<_, i64>(
        r#"
        SELECT count(*) FROM agent_feedback f
         WHERE f.tenant_id = $1 AND f.project_id = $2 AND f.kind = 'finding'
           AND f.status = 'open'
           AND f.first_seen_at > COALESCE(
                 (SELECT max(n.created_at) FROM notifications n
                   WHERE n.tenant_id = f.tenant_id AND n.project_id = f.project_id),
                 '-infinity'::timestamptz)
        "#,
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(pool)
    .await? as usize;
    let mut report = NotifyReport {
        due: due.len(),
        ..Default::default()
    };
    if due.is_empty() && added == 0 && settled == 0 && findings == 0 {
        return Ok(report);
    }
    let due_ids: Vec<Uuid> = due.iter().map(|n| n.proposal_id).collect();

    let rows: Vec<(serde_json::Value,)> = sqlx::query_as(
        "SELECT payload FROM proposals
          WHERE tenant_id = $1 AND project_id = $2 AND id = ANY($3) AND payload IS NOT NULL",
    )
    .bind(tenant)
    .bind(project)
    .bind(&due_ids)
    .fetch_all(pool)
    .await?;
    let mut counts = NotificationCounts {
        added,
        settled,
        findings,
        ..Default::default()
    };
    for (payload,) in rows {
        let Ok(p) = serde_json::from_value::<ReviewProposal>(payload) else {
            counts.changes += 1;
            continue;
        };
        if crate::review::is_conflict(&p) {
            counts.conflicts += 1;
        } else if p.relationship == "new" || p.relationship == "scoped_compatible" {
            counts.new += 1;
        } else {
            counts.changes += 1;
        }
    }
    counts.total_open = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM proposals WHERE tenant_id = $1 AND project_id = $2 AND status = 'open'",
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(pool)
    .await? as usize;
    let name: String =
        sqlx::query_scalar("SELECT name FROM projects WHERE tenant_id = $1 AND id = $2")
            .bind(tenant)
            .bind(project)
            .fetch_optional(pool)
            .await?
            .unwrap_or_else(|| "project".into());
    let message = compose(project, &name, counts.clone());

    let status = match notifier.deliver(&message) {
        Ok(()) => "delivered".to_string(),
        Err(e)
            if e.starts_with("off")
                || e.starts_with("unavailable")
                || e.starts_with("not available") =>
        {
            e
        }
        Err(e) => format!("failed: {e}"),
    };
    report.channels.insert(
        notifier.channel().to_string(),
        serde_json::Value::String(status),
    );

    let id = Uuid::new_v4();
    sqlx::query(
        r#"
        INSERT INTO notifications (tenant_id, project_id, id, kind, title, body, counts,
                                   proposal_ids, channels, created_at)
        VALUES ($1, $2, $3, 'review_needed', $4, $5, $6, $7, $8, NOW())
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(id)
    .bind(&message.title)
    .bind(&message.body)
    .bind(serde_json::to_value(&counts).unwrap_or_default())
    .bind(serde_json::json!(due_ids))
    .bind(serde_json::Value::Object(report.channels.clone()))
    .execute(pool)
    .await?;
    for pid in &due_ids {
        router
            .record_notified(tenant_id, project_id, *pid, RENOTIFY_WINDOW_SECS)
            .await
            .map_err(|e| match e {
                korestra_storage::RoutingError::Sql(e) => e,
            })?;
    }
    report.notification_id = Some(id);
    report.counts = counts;
    Ok(report)
}

/// Recent notifications of one project, newest first.
pub async fn recent(
    pool: &PgPool,
    tenant: Uuid,
    project: Uuid,
    limit: i64,
) -> Result<(i64, Vec<serde_json::Value>), sqlx::Error> {
    let unread: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notifications
          WHERE tenant_id = $1 AND project_id = $2 AND read_at IS NULL",
    )
    .bind(tenant)
    .bind(project)
    .fetch_one(pool)
    .await?;
    let rows = sqlx::query(
        "SELECT id, title, body, counts, channels, created_at, read_at FROM notifications
          WHERE tenant_id = $1 AND project_id = $2
          ORDER BY created_at DESC LIMIT $3",
    )
    .bind(tenant)
    .bind(project)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let items = rows
        .into_iter()
        .map(|r| {
            serde_json::json!({
                "id": r.get::<Uuid, _>("id"),
                "title": r.get::<String, _>("title"),
                "body": r.get::<String, _>("body"),
                "counts": r.get::<serde_json::Value, _>("counts"),
                "channels": r.get::<serde_json::Value, _>("channels"),
                "created_at": r.get::<chrono::DateTime<chrono::Utc>, _>("created_at"),
                "read_at": r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("read_at"),
            })
        })
        .collect();
    Ok((unread, items))
}

fn ledger(state: &AppState) -> Result<PgPool, ApiError> {
    state.pg.clone().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "ledger_unavailable"})),
        )
    })
}

fn db_error(e: sqlx::Error) -> ApiError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({"error": "notifications_failed", "detail": e.to_string()})),
    )
}

/// `GET /api/v1/projects/{id}/notifications`. Counts of what waits for
/// review are reviewer information, so the reviewer permission gates it.
pub async fn list_notifications(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state
        .authorize(
            &caller,
            Some(korestra_domain::ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ReviewDecide,
        )
        .await?;
    let pool = ledger(&state)?;
    let (unread, items) = recent(&pool, *caller.context.tenant_id.as_uuid(), project_id, 20)
        .await
        .map_err(db_error)?;
    Ok(Json(serde_json::json!({"unread": unread, "items": items})))
}

/// `POST /api/v1/projects/{id}/notifications/read` — mark all as read.
pub async fn mark_read(
    State(state): State<AppState>,
    caller: Caller,
    Path(project_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state
        .authorize(
            &caller,
            Some(korestra_domain::ProjectId::from_uuid(project_id)),
            korestra_domain::authz::Action::ReviewDecide,
        )
        .await?;
    let pool = ledger(&state)?;
    let marked = sqlx::query(
        "UPDATE notifications SET read_at = NOW()
          WHERE tenant_id = $1 AND project_id = $2 AND read_at IS NULL",
    )
    .bind(*caller.context.tenant_id.as_uuid())
    .bind(project_id)
    .execute(&pool)
    .await
    .map_err(db_error)?
    .rows_affected();
    Ok(Json(serde_json::json!({"marked": marked})))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_bin(names: &[&str]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("korestra-notify-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for n in names {
            std::fs::write(dir.join(n), b"").unwrap();
        }
        dir
    }

    /// The reported `{"desktop":"unavailable: notify-send not found (install
    /// libnotify-bin)"}`: a desktop without libnotify still has D-Bus.
    #[test]
    fn without_notify_send_the_desktop_is_reached_through_d_bus() {
        let dir = fake_bin(&["gdbus", "dbus-send"]);
        assert!(matches!(
            find_desktop_tool(std::slice::from_ref(&dir)),
            Some(DesktopTool::Gdbus(_))
        ));
        let dir = fake_bin(&["dbus-send"]);
        assert!(matches!(
            find_desktop_tool(std::slice::from_ref(&dir)),
            Some(DesktopTool::DbusSend(_))
        ));
        let dir = fake_bin(&["notify-send", "gdbus"]);
        assert!(matches!(
            find_desktop_tool(std::slice::from_ref(&dir)),
            Some(DesktopTool::NotifySend(_))
        ));
    }

    #[test]
    fn a_machine_without_a_desktop_says_so_as_information_not_failure() {
        let dir = fake_bin(&["gdbus"]);
        let n = desktop_notifier(&[dir], None);
        let status = n.deliver(&compose(Uuid::nil(), "P", NotificationCounts::default()));
        let said = status.unwrap_err();
        assert!(said.starts_with("not available"), "{said}");
        assert!(said.contains("Inbox"), "{said}");
        assert!(!said.contains("install"), "{said}");
    }

    #[test]
    fn gdbus_gets_quoted_gvariant_strings_and_the_session_bus() {
        let n = DesktopNotifier {
            tool: DesktopTool::Gdbus(PathBuf::from("/usr/bin/gdbus")),
            bus: Some("unix:path=/run/user/1000/bus".into()),
        };
        let mut m = compose(
            Uuid::nil(),
            "Pri's \\ project",
            NotificationCounts::default(),
        );
        m.body = "line one\nit's done".into();
        let cmd = n.command(&m);
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.contains(
                &concat!(
                    "'",
                    korestra_domain::product!(),
                    " · Pri\\'s \\\\ project: 0 items to review'"
                )
                .to_string()
            ),
            "{args:?}"
        );
        assert!(
            args.contains(&"'line one\\nit\\'s done'".to_string()),
            "{args:?}"
        );
        assert!(cmd
            .get_envs()
            .any(|(k, v)| k == "DBUS_SESSION_BUS_ADDRESS" && v.is_some()));
    }

    #[test]
    fn delivery_is_described_in_words() {
        let mut m = serde_json::Map::new();
        m.insert("desktop".into(), serde_json::json!("delivered"));
        assert_eq!(describe_channels(&m), "desktop: shown");
    }

    #[test]
    fn a_message_is_built_from_counts_alone() {
        let m = compose(
            Uuid::nil(),
            "Invoicing",
            NotificationCounts {
                conflicts: 2,
                changes: 0,
                new: 1,
                total_open: 7,
                added: 0,
                settled: 0,
                findings: 0,
            },
        );
        assert_eq!(
            m.title,
            concat!(
                korestra_domain::product!(),
                " · Invoicing: 3 items to review"
            )
        );
        assert_eq!(
            m.body,
            concat!("2 conflicts — say which statement is correct · 1 new to approve or reject (7 waiting in total). Open the Inbox in ", korestra_domain::product!(), ".")
        );
    }

    #[test]
    fn statements_added_automatically_are_announced_by_count() {
        let m = compose(
            Uuid::nil(),
            "Invoicing",
            NotificationCounts {
                added: 3,
                ..Default::default()
            },
        );
        assert_eq!(
            m.title,
            concat!(
                korestra_domain::product!(),
                " · Invoicing: 3 items to review"
            )
        );
        assert_eq!(
            m.body,
            concat!(
                "3 added automatically — mark read or reject. Open the Inbox in ",
                korestra_domain::product!(),
                "."
            )
        );
    }

    #[test]
    fn a_conflict_settled_by_a_newer_source_is_announced_by_count() {
        let m = compose(
            Uuid::nil(),
            "Invoicing",
            NotificationCounts {
                settled: 1,
                total_open: 2,
                ..Default::default()
            },
        );
        assert_eq!(
            m.body,
            concat!(
                "1 conflict settled by the agent — mark read or reopen (2 waiting in total). \
             Open the Inbox in ",
                korestra_domain::product!(),
                "."
            )
        );
    }

    #[test]
    fn a_finding_is_announced_by_count_and_points_at_agent_feedback() {
        let alone = compose(
            Uuid::nil(),
            "Invoicing",
            NotificationCounts {
                findings: 1,
                ..Default::default()
            },
        );
        assert_eq!(
            alone.title,
            concat!(
                korestra_domain::product!(),
                " · Invoicing: 1 finding to check"
            )
        );
        assert_eq!(
            alone.body,
            "1 finding from the agent to check: open Agents → Agent feedback."
        );
        let both = compose(
            Uuid::nil(),
            "Invoicing",
            NotificationCounts {
                new: 1,
                total_open: 1,
                findings: 2,
                ..Default::default()
            },
        );
        assert_eq!(
            both.title,
            concat!(
                korestra_domain::product!(),
                " · Invoicing: 1 item to review"
            )
        );
        assert_eq!(
            both.body,
            concat!(
                "1 new to approve or reject. Open the Inbox in ",
                korestra_domain::product!(),
                ". 2 findings from the agent to \
             check: open Agents → Agent feedback."
            )
        );
    }

    #[test]
    fn off_means_in_app_only() {
        let n = InAppOnly::new("off (KORESTRA_NOTIFY=off)");
        let m = compose(Uuid::nil(), "P", NotificationCounts::default());
        assert!(n.deliver(&m).unwrap_err().starts_with("off"));
    }
}
