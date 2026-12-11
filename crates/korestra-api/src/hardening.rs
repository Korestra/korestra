// SPDX-License-Identifier: Apache-2.0
//! The hardening defaults of a server people sign in to.
//!
//! The switches are read here so a shared deployment fails closed when the
//! operator has not opted in, and a local install keeps the behaviour the
//! owner already chose.

/// Shown to a model in place of a private conversation.
pub const CONFIDENTIAL_NOTE: &str = concat!(
    "[withheld: private conversation. It stays in ",
    korestra_domain::product!(),
    ". \
Set KORESTRA_REMOTE_EGRESS=confidential on this project to send it to the model.]"
);

pub fn switched_on(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "on" | "true" | "yes"
    )
}

pub fn switched_off(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "off" | "false" | "no"
    )
}

/// Publish statements that conflict with nothing. Unset: on locally, off in
/// shared mode.
pub fn auto_approve_enabled() -> bool {
    auto_approve_from(
        crate::settings::var("KORESTRA_AUTO_APPROVE").as_deref(),
        !crate::settings::from_environment(),
    )
}

pub fn auto_approve_from(explicit: Option<&str>, shared: bool) -> bool {
    match explicit.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) if switched_off(v) => false,
        Some(v) if switched_on(v) => true,
        Some(_) => !shared,
        None => !shared,
    }
}

/// Whether files attached in sources are listed and read:
/// on unless set off.
pub fn source_files_enabled() -> bool {
    !crate::settings::var("KORESTRA_SOURCE_FILES").is_some_and(|v| switched_off(&v))
}

/// Images from sources: on unless the project turns them off.
pub fn source_images_enabled() -> bool {
    source_images_from(crate::settings::var("KORESTRA_SOURCE_IMAGES").as_deref())
}

pub fn source_images_from(explicit: Option<&str>) -> bool {
    !explicit.is_some_and(switched_off)
}

/// Whether private conversations may be sent to the configured model.
/// Unset: yes in local mode, no in shared mode.
pub fn confidential_egress_allowed() -> bool {
    confidential_egress_from(
        crate::settings::var("KORESTRA_REMOTE_EGRESS").as_deref(),
        !crate::settings::from_environment(),
    )
}

pub fn confidential_egress_from(explicit: Option<&str>, shared: bool) -> bool {
    match explicit.map(str::trim).map(|v| v.to_ascii_lowercase()) {
        Some(v) if v == "confidential" || v == "restricted" => true,
        Some(v) if v == "internal" || v == "public" => false,
        Some(_) => false,
        None => !shared,
    }
}

/// Text that is a private conversation, not a mention of one in passing.
pub fn looks_confidential(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "\"conversation_kind\":\"im\"",
        "\"conversation_kind\": \"im\"",
        "\"conversation_kind\":\"mpim\"",
        "\"conversation_kind\": \"mpim\"",
        "\"conversation_kind\":\"private\"",
        "\"conversation_kind\": \"private\"",
        "slack direct message (",
        "slack group dm (",
        "slack private channel (",
        "\"space_type\":\"direct_message\"",
        "\"space_type\": \"direct_message\"",
        "\"space_type\":\"group_chat\"",
        "\"space_type\": \"group_chat\"",
    ];
    MARKERS.iter().any(|m| lower.contains(m))
}

/// Replace a private conversation when egress is not allowed. Other text is
/// returned unchanged.
pub fn withhold_confidential(text: &str, allow: bool) -> String {
    if allow || !looks_confidential(text) {
        text.to_string()
    } else {
        CONFIDENTIAL_NOTE.to_string()
    }
}

/// What to do with a tool that changes something outside Korestra.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideEffect {
    /// Read-only, or an interactive custom agent command on its allow-list.
    Run,
    /// A person is watching. Ask them.
    Ask,
    /// A schedule, or no approval channel. Do not run it.
    Refuse,
}

pub fn side_effect(read_only: bool, unattended: bool, person_present: bool) -> SideEffect {
    if read_only {
        SideEffect::Run
    } else if unattended || !person_present {
        SideEffect::Refuse
    } else {
        SideEffect::Ask
    }
}

/// A check another program makes before model work for a tenant starts (a
/// chat turn, an agent run): `Err((code, why))` refuses it.
pub type BeforeWork =
    for<'a> fn(
        &'a sqlx::PgPool,
        uuid::Uuid,
    ) -> futures_util::future::BoxFuture<'a, Result<(), (&'static str, String)>>;

static BEFORE_WORK: std::sync::RwLock<Vec<BeforeWork>> = std::sync::RwLock::new(Vec::new());

/// Add a check made before model work starts, for this process.
pub fn add_before_work(check: BeforeWork) {
    if let Ok(mut b) = BEFORE_WORK.write() {
        b.push(check);
    }
}

/// Make the checks of [`add_before_work`]; the first refusal is the answer.
pub async fn before_work(
    pool: &sqlx::PgPool,
    tenant: uuid::Uuid,
) -> Result<(), (&'static str, String)> {
    let checks: Vec<BeforeWork> = BEFORE_WORK.read().map(|b| b.clone()).unwrap_or_default();
    for check in checks {
        check(pool, tenant).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_mode_defaults_fail_closed() {
        assert!(!auto_approve_from(None, true));
        assert!(auto_approve_from(None, false));
        assert!(!auto_approve_from(Some("off"), false));
        assert!(auto_approve_from(Some("on"), true));
        // Files, images and videos are read in every mode.
        assert!(source_images_from(None));
        assert!(source_images_from(Some("on")));
        assert!(!source_images_from(Some("off")));
        assert!(!confidential_egress_from(None, true));
        assert!(confidential_egress_from(None, false));
        assert!(confidential_egress_from(Some("confidential"), true));
    }

    #[test]
    fn private_conversations_are_withheld_and_ordinary_text_is_not() {
        let dm = "Slack direct message (Alice):\nsee you at 7";
        assert!(looks_confidential(dm));
        assert_eq!(withhold_confidential(dm, false), CONFIDENTIAL_NOTE);
        assert_eq!(withhold_confidential(dm, true), dm);
        let ordinary = "Slack message in #eng:\nship the export";
        assert!(!looks_confidential(ordinary));
        assert_eq!(withhold_confidential(ordinary, false), ordinary);
        assert!(looks_confidential(
            r#"{"conversation_kind":"private","text":"payroll"}"#
        ));
    }

    #[test]
    fn write_tools_need_a_person_and_schedules_cannot_run_them() {
        assert_eq!(side_effect(true, true, false), SideEffect::Run);
        assert_eq!(side_effect(false, true, true), SideEffect::Refuse);
        assert_eq!(side_effect(false, false, false), SideEffect::Refuse);
        assert_eq!(side_effect(false, false, true), SideEffect::Ask);
    }
}
