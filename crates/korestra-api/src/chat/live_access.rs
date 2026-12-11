// SPDX-License-Identifier: Apache-2.0
//! Live connector access, scoping, Slack/Jira routing, and tool guides.

use std::collections::{BTreeMap, BTreeSet};

use sqlx::Row;
use uuid::Uuid;

use super::*;

impl<'a> Agent<'_, 'a> {
    /// The Slack workspace address the project's links name.
    pub(super) async fn slack_workspace_now(&self) -> Option<String> {
        let urls: Vec<String> = sqlx::query_scalar(
            "SELECT url FROM project_links
              WHERE tenant_id = $1 AND project_id = $2 AND provider = 'slack'",
        )
        .bind(self.turn.context.tenant_id.as_uuid())
        .bind(self.turn.project.as_uuid())
        .fetch_all(self.turn.pool)
        .await
        .ok()?;
        urls.iter().find_map(|u| slack_workspace_of(u))
    }

    /// A web link to what a live key names, when it can be built.
    pub(crate) fn live_url(&self, key: &str) -> Option<String> {
        live_url_on(
            key,
            crate::connections::atlassian_site_hint().as_deref(),
            self.slack_workspace.as_deref(),
        )
    }

    /// The project's sources this caller may read, with their configured
    /// containers. Scope applies inside the query, as for every other read.
    pub(super) async fn scoped_sources(&self) -> Result<Vec<ProjectSource>, ChatError> {
        let mut tx = self.turn.pool.begin().await?;
        korestra_storage::policy::apply_scope(&mut tx, self.turn.scope.as_ref()).await?;
        let rows = sqlx::query(
            "SELECT s.id, s.provider, s.name, s.config FROM sources s
              WHERE s.tenant_id = $1 AND s.project_id = $2
                AND (NOT korestra_scope_enforced() OR s.id = ANY (korestra_source_scope()))
                AND NOT coalesce((s.config->>'own_login')::boolean, false)
              ORDER BY s.provider, s.name",
        )
        .bind(self.turn.context.tenant_id.as_uuid())
        .bind(self.turn.project.as_uuid())
        .fetch_all(&mut *tx)
        .await?;
        drop(tx);
        // Only the connectors the project turned on are read at all.
        let enabled = crate::connectors::enabled_for(
            self.turn.pool,
            *self.turn.context.tenant_id.as_uuid(),
            *self.turn.project.as_uuid(),
        )
        .await?;
        Ok(rows
            .into_iter()
            .filter(|r| {
                let provider: String = r.get::<String, _>("provider");
                crate::connectors::of_kind(&provider).is_none_or(|c| enabled.contains(c.id))
            })
            .map(|r| {
                let provider: String = r.get::<String, _>("provider").to_lowercase();
                let config: serde_json::Value = r.get("config");
                let (mut slack_user, include_dms) = if provider == "slack" {
                    crate::factory::slack_auth(&config)
                } else {
                    (false, false)
                };
                let containers = containers(&provider, &config);
                // A source made from links names channels and no auth. With
                // no bot token but a way to read as the owner (Sign in with
                // Slack, xoxp-…, the browser web token + d cookie), those
                // channels are read as the owner; DMs stay out.
                if provider == "slack"
                    && !slack_user
                    && !containers.is_empty()
                    && self
                        .turn
                        .live
                        .is_some_and(|l| !l.available("slack") && l.available("slack-user"))
                {
                    slack_user = true;
                }
                ProjectSource {
                    id: r.get("id"),
                    containers,
                    name: r.get("name"),
                    provider,
                    slack_user,
                    include_dms,
                    own: false,
                }
            })
            .collect())
    }

    /// The live connection for `provider`, when this turn may use it: sources
    /// on, a configured source of that kind in scope, credentials present.
    pub(super) fn live_for(&self, provider: &str) -> Option<&'a dyn LiveSources> {
        let live = self.turn.live?;
        (self.sources_on()
            && self.sources.iter().any(|s| {
                s.provider == provider
                    && (Self::usable(s, live)
                        // A linked Jira filter needs no project list.
                        || (provider == "jira"
                            && self.scopes.has_jira_filters()
                            && live.available("jira"))
                        // Looking everywhere: a Slack source names no channel
                        // the owner's own token could not read anyway.
                        || (provider == "slack"
                            && self.wide_for("slack")
                            && live.available("slack-user")))
            }))
        .then_some(live)
    }

    /// A source a live tool may read through now: credentials for the token
    /// it uses, and something to read (a personal Slack token reads whatever
    /// that person can).
    pub(super) fn usable(s: &ProjectSource, live: &dyn LiveSources) -> bool {
        if s.own {
            return live.available(if s.provider == "slack" {
                "slack-user"
            } else {
                &s.provider
            });
        }
        if s.slack_user {
            live.available("slack-user")
        } else {
            live.available(&s.provider) && !s.containers.is_empty()
        }
    }

    /// The personal-token Slack source this turn may use, if any.
    ///
    /// Looking everywhere, the person's token is used whenever there is one
    /// — beside a bot source — and reaches all of Slack, DMs included.
    pub(super) fn user_slack(&self) -> Option<(Uuid, bool, Vec<String>)> {
        let live = self.turn.live?;
        let own = self
            .sources
            .iter()
            .find(|s| s.slack_user && Self::usable(s, live));
        if self.wide_for("slack") && live.available("slack-user") {
            let s = self
                .sources
                .iter()
                .find(|s| s.own && s.provider == "slack")
                .or(own)
                .or_else(|| self.sources.iter().find(|s| s.provider == "slack"))?;
            return Some((s.id, self.slack_dms, Vec::new()));
        }
        // The project agent: the DMs the project turned on. A person's
        // account in their own turn: their DMs, always.
        let dms = |s: &ProjectSource| self.slack_dms && (s.include_dms || !self.dms_switch);
        if let Some(s) = own {
            return Some((s.id, dms(s), s.containers.clone()));
        }
        // An account of the person asking beside a bot-read project: their own DMs
        // and group DMs only.
        if self.slack_dms && !self.dms_switch && live.available("slack-user") {
            let s = self.sources.iter().find(|s| s.provider == "slack")?;
            return Some((s.id, true, vec![DMS_ONLY.into()]));
        }
        None
    }

    /// Shared mode: the project's
    /// Slack account is its project admin's own, so the project agent reads
    /// its DMs and group DMs only when the project turned them on — looking
    /// everywhere too.
    pub(crate) fn dms_only_when_included(&mut self) {
        if !self
            .sources
            .iter()
            .any(|s| s.provider == "slack" && s.include_dms)
        {
            self.slack_dms = false;
        }
    }

    /// Why a DM is refused: how the owner includes them (the project agent's
    /// feedback names the fix), or that a person's turn never reads one.
    pub(super) fn dms_refused(&self, what: &str) -> String {
        if self.dms_switch {
            format!("{what}: {SLACK_DMS_HINT}")
        } else {
            slack_dms_private().into()
        }
    }

    /// Who may read a Slack conversation, and with which token: a bot source
    /// that names it, else the personal source — whose token Slack itself
    /// limits to what that person can see — with DMs only if it includes
    /// them. Returns (source, read as the person).
    pub(super) async fn slack_access(&mut self, channel: &str) -> Result<(Uuid, bool), String> {
        // The project agent with the project's DMs on: its DMs and group
        // DMs, one-to-one ones too.
        if self.slack_dms && self.dms_switch {
            return self.slack_reach(channel).await;
        }
        // DMs closed: never a DM or a group DM. A channel a bot source names
        // for the project is not asked about — a bot holds no person's DMs.
        if channel.starts_with('D') && !self.slack_dms {
            return Err(self.dms_refused("direct messages are not read"));
        }
        let (source, as_user) = self.slack_reach(channel).await?;
        // An account of the person asking in their own turn: Slack itself limits it
        // to what they can see, their own DMs included. Never the bot.
        if self.slack_dms && as_user {
            return Ok((source, true));
        }
        let named = !as_user
            && self.sources.iter().any(|s| {
                s.id == source && s.containers.iter().any(|c| c.eq_ignore_ascii_case(channel))
            });
        if !named {
            let kind = self.slack_kind(channel, as_user).await.map_err(|e| {
                format!(
                    "{e}; a conversation that cannot be checked is not read ({})",
                    self.dms_refused("it could be a direct message")
                )
            })?;
            if matches!(kind.as_str(), "im" | "mpim") {
                return Err(self.dms_refused("direct messages are not read"));
            }
            let linked = self.sources.iter().any(|s| {
                s.provider == "slack"
                    && s.containers.iter().any(|c| c.eq_ignore_ascii_case(channel))
            });
            if kind == "private" && !crate::settings::slack_is_own() && !linked {
                return Err(crate::texts::text(
                    "chat.slack-private-unlinked",
                    "the project's Slack login does not read private channels this project has \
                     not linked",
                )
                .into());
            }
        }
        Ok((source, as_user))
    }

    /// The source a message read with a login of the person asking is cited under:
    /// the project's in a channel linked whole or a linked thread, else
    /// `source`.
    pub(super) fn slack_source_for(&self, source: Uuid, channel: &str, thread: &str) -> Uuid {
        let Some(linked) = self
            .linked_source("slack", channel)
            .filter(|_| self.own_login("slack") && !channel.starts_with('D'))
        else {
            return source;
        };
        match self.scopes.slack_threads(channel) {
            Some(threads) if !threads.contains(thread) => source,
            _ => linked,
        }
    }

    /// `slack_access` before the private-conversation rule of a person's
    /// turn.
    pub(super) async fn slack_reach(&mut self, channel: &str) -> Result<(Uuid, bool), String> {
        let live = self.live_for("slack").ok_or("Slack is not available")?;
        let own_login = self.own_login("slack");
        // A channel linked only by a thread: the login of the person asking reads
        // past that thread, not the project's bot.
        let thread_only = own_login && self.scopes.slack_threads(channel).is_some();
        if let Some(s) = self.sources.iter().find(|s| {
            s.provider == "slack"
                && !s.slack_user
                && Self::usable(s, live)
                && s.containers.iter().any(|c| c.eq_ignore_ascii_case(channel))
        }) {
            if !thread_only {
                return Ok((s.id, false));
            }
        }
        // A channel the project links, read with the login of the person asking, is
        // the project's. Their DMs never are.
        if own_login && !thread_only && !channel.starts_with('D') {
            if let Some(id) = self.linked_source("slack", channel) {
                return Ok((id, true));
            }
        }
        let Some((source, include_dms, only)) = self.user_slack() else {
            // Looking everywhere: any conversation the bot can read, DMs
            // and group DMs it is in included — Slack decides.
            if self.wide_for("slack") {
                if let Some(s) = self
                    .sources
                    .iter()
                    .find(|s| s.provider == "slack" && !s.slack_user)
                {
                    return Ok((s.id, false));
                }
            }
            if channel.starts_with('D')
                || (self.dms_switch
                    && self.slack_kind(channel, false).await.as_deref() == Ok("mpim"))
            {
                return Err(self.dms_refused("direct messages are not read"));
            }
            return Err(format!(
                "{channel} is not one of this project's Slack channels"
            ));
        };
        // Looking everywhere: the person's token, and Slack says what it
        // may read.
        if self.wide_for("slack") {
            return Ok((source, true));
        }
        let listed = self.wide_for("slack")
            || only.is_empty()
            || only.iter().any(|c| c.eq_ignore_ascii_case(channel));
        // The owner's DMs, when included, are read beside the linked
        // channels.
        if listed && include_dms {
            return Ok((source, true));
        }
        if !listed && !include_dms && !channel.starts_with('D') {
            return Err(format!(
                "{channel} is not one of this project's Slack conversations"
            ));
        }
        let dm = channel.starts_with('D')
            || matches!(
                self.slack_kind(channel, true).await?.as_str(),
                "im" | "mpim"
            );
        if dm && !include_dms {
            return Err(self.dms_refused("direct messages are not included for this Slack source"));
        }
        if dm || listed {
            return Ok((source, true));
        }
        Err(format!(
            "{channel} is not one of this project's Slack conversations"
        ))
    }

    /// The project agent records what kind of conversation a message it may
    /// keep came from, so a kept DM is known as one and a person's turn
    /// never finds it.
    /// A kind Slack will not give stays unknown.
    /// A channel's name, asked once per turn; its id when Slack does not say
    /// (a DM, or a reader that cannot describe it).
    pub(super) async fn slack_label(&mut self, channel: &str, as_user: bool) -> String {
        if let Some(name) = self.slack_labels.get(channel) {
            return name.clone();
        }
        let name = match (channel.starts_with('D'), self.live_for("slack")) {
            (false, Some(live)) => live
                .slack_channel_name(channel, as_user)
                .await
                .ok()
                .flatten()
                .filter(|n| !n.trim().is_empty()),
            _ => None,
        }
        .unwrap_or_else(|| channel.to_string());
        self.slack_labels.insert(channel.to_string(), name.clone());
        name
    }

    pub(super) async fn note_slack_kind(&mut self, channel: &str, as_user: bool) {
        if !(self.slack_dms && self.dms_switch) || self.slack_kinds.contains_key(channel) {
            return;
        }
        if channel.starts_with('D') {
            self.slack_kinds.insert(channel.to_string(), "im".into());
            return;
        }
        let _ = self.slack_kind(channel, as_user).await;
    }

    /// What kind of conversation an id is, decided once per turn.
    /// Slack's own answer can fail where history reads (a private channel
    /// the token's scopes cannot "see"): then the owner's own conversation
    /// list decides — a DM or group DM they can read is one they are in, so
    /// it is listed with its kind, and one not listed is not their DM. A bot
    /// has no such list: its failure stands.
    pub(super) async fn slack_kind(
        &mut self,
        channel: &str,
        as_user: bool,
    ) -> Result<String, String> {
        if let Some(kind) = self.slack_kinds.get(channel) {
            return Ok(kind.clone());
        }
        let live = self.live_for("slack").ok_or("Slack is not available")?;
        let kind = match live.slack_kind(channel, as_user).await {
            Ok(kind) => kind,
            Err(e) if as_user => {
                let listed = live.slack_conversations(true).await.map_err(|l| {
                    format!(
                        "Slack could not describe {channel} ({e}) nor list your conversations ({l})"
                    )
                })?;
                for c in &listed {
                    self.slack_kinds.insert(c.id.clone(), c.kind.clone());
                }
                listed
                    .into_iter()
                    .find(|c| c.id.eq_ignore_ascii_case(channel))
                    .map(|c| c.kind)
                    .unwrap_or_else(|| "channel".into())
            }
            Err(e) => {
                return Err(format!(
                    "Slack could not describe {channel} to the bot ({e}): a private channel is \
                     visible only to its members — invite the app to it, or let {product_name} read Slack \
                     as the owner (Connectors)", product_name = korestra_domain::PRODUCT
                ))
            }
        };
        self.slack_kinds.insert(channel.to_string(), kind.clone());
        Ok(kind)
    }

    /// Display names for Slack user ids, fetched once per turn.
    pub(super) async fn slack_names(&mut self, as_user: bool) -> BTreeMap<String, String> {
        if self.slack_users.is_none() {
            let names = match self.live_for("slack") {
                Some(live) => live.slack_users(as_user).await.unwrap_or_default(),
                None => BTreeMap::new(),
            };
            self.slack_users = Some(names);
        }
        self.slack_users.clone().unwrap_or_default()
    }

    pub(super) fn all_containers(&self, provider: &str) -> Vec<String> {
        self.sources
            .iter()
            .filter(|s| s.provider == provider)
            .flat_map(|s| s.containers.iter().cloned())
            .collect()
    }

    /// The person reads `provider` with their login in this turn.
    pub(super) fn own_login(&self, provider: &str) -> bool {
        self.sources.iter().any(|s| s.own && s.provider == provider)
    }

    /// The source a read past the links is cited under, in a container the
    /// project links only in part: the asker's source when they read with a
    /// login of theirs, else `source`.
    pub(super) fn past_the_links(&self, provider: &str, source: Uuid) -> Uuid {
        self.sources
            .iter()
            .find(|s| s.own && s.provider == provider)
            .map_or(source, |s| s.id)
    }

    /// The project's source that names `container`, for a read that is
    /// inside the links.
    pub(super) fn linked_source(&self, provider: &str, container: &str) -> Option<Uuid> {
        self.sources
            .iter()
            .find(|s| {
                !s.own
                    && s.provider == provider
                    && s.containers
                        .iter()
                        .any(|c| c.eq_ignore_ascii_case(container))
            })
            .map(|s| s.id)
    }

    /// The configured (source, container) a request names — or the only one
    /// there is. Anything else is refused: the credentials may reach more,
    /// and that reach is not the caller's. A repository linked by paths only
    /// answers with the source of the person asking, a read inside those paths being
    /// the caller's to say.
    pub(super) fn container(&self, provider: &str, wanted: &str) -> Result<(Uuid, String), String> {
        let all: Vec<(Uuid, &String)> = self
            .sources
            .iter()
            .filter(|s| s.provider == provider)
            .flat_map(|s| s.containers.iter().map(move |c| (s.id, c)))
            .collect();
        let names = all
            .iter()
            .map(|(_, c)| c.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        if wanted.is_empty() {
            return match all.as_slice() {
                [(id, c)] => Ok((*id, (*c).clone())),
                _ => Err(format!("name one of: {names}")),
            };
        }
        if let Some((id, c)) = all.iter().find(|(_, c)| c.eq_ignore_ascii_case(wanted)) {
            let source = if provider == "github" && self.scopes.github_paths(c).is_some() {
                self.past_the_links(provider, *id)
            } else {
                *id
            };
            return Ok((source, (*c).clone()));
        }
        // Beyond the links: cited under the source of the person asking, else the
        // project's source of that kind.
        if self.wide_for(provider) {
            if let Some(s) = self
                .sources
                .iter()
                .find(|s| s.provider == provider && s.own)
                .or_else(|| self.sources.iter().find(|s| s.provider == provider))
            {
                return Ok((s.id, wanted.to_string()));
            }
        }
        Err(format!(
            "{wanted} is not one of this project's {provider} sources ({names})"
        ))
    }

    pub(super) fn source_of(&self, provider: &str, container: &str) -> Option<Uuid> {
        self.sources
            .iter()
            .find(|s| {
                s.provider == provider
                    && s.containers
                        .iter()
                        .any(|c| c.eq_ignore_ascii_case(container))
            })
            .or_else(|| {
                // Beyond the links with the login of the person asking: theirs alone.
                self.sources
                    .iter()
                    .find(|s| s.provider == provider && s.own)
            })
            .or_else(|| {
                // Beyond the links, or inside a linked Jira filter (its JQL,
                // not a project list, is the scope — checked per issue).
                (self.wide() || (provider == "jira" && self.scopes.has_jira_filters()))
                    .then(|| self.sources.iter().find(|s| s.provider == provider))
                    .flatten()
            })
            .map(|s| s.id)
    }

    /// Where a Jira search may look now, with linked boards read as their
    /// filters.
    pub(super) async fn jira_scope_now(
        &self,
        live: &dyn LiveSources,
    ) -> Result<crate::live::JiraScope, String> {
        if self.wide_for("jira") {
            return Ok(crate::live::JiraScope::default());
        }
        self.jira_links_now(live).await
    }

    /// The source an issue a login of the person asking read is cited under: theirs
    /// alone past the links, the project's inside them — a linked issue and
    /// its children, or a linked filter or board.
    /// A check that fails keeps it theirs.
    pub(super) async fn jira_source_for(
        &self,
        live: &dyn LiveSources,
        key: &str,
        source: Uuid,
    ) -> Uuid {
        let own = self.sources.iter().find(|s| s.own && s.provider == "jira");
        let project = self.sources.iter().find(|s| !s.own && s.provider == "jira");
        let (Some(own), Some(project)) = (own, project) else {
            return source;
        };
        match self.scopes.jira_issues(key.split('-').next().unwrap_or("")) {
            Some(issues) => {
                let issues: Vec<String> = issues.iter().cloned().collect();
                if issues.iter().any(|i| i == key)
                    || live.jira_under(key, &issues).await.unwrap_or(false)
                {
                    return project.id;
                }
            }
            // Its project is linked whole.
            None if source != own.id => return source,
            None => {}
        }
        if !self.scopes.has_jira_filters() {
            return own.id;
        }
        let Ok(scope) = self.jira_links_now(live).await else {
            return own.id;
        };
        let filters = scope
            .filters
            .iter()
            .map(|f| format!("({f})"))
            .collect::<Vec<_>>()
            .join(" OR ");
        match live.jira_matches(key, &filters).await {
            Ok(true) => project.id,
            _ => own.id,
        }
    }

    /// What the project's Jira links reach, with linked boards read as their
    /// filters.
    pub(super) async fn jira_links_now(
        &self,
        live: &dyn LiveSources,
    ) -> Result<crate::live::JiraScope, String> {
        let mut scope = self.scopes.jira_scope(&self.all_containers("jira"));
        let mut filters = Vec::new();
        for f in scope.filters {
            match f.strip_prefix("board:") {
                Some(board) => filters.push(live.jira_board_filter(board).await?),
                None => filters.push(f),
            }
        }
        scope.filters = filters;
        Ok(scope)
    }

    /// The `L…` id of the item `key` names: the same in every turn and run
    /// (`stable_live_id`), never another item's in this one.
    pub(super) fn live_id(&mut self, key: &str) -> String {
        if let Some(id) = self.live_ids.get(key) {
            return id.clone();
        }
        let id = stable_live_id(key, |candidate| self.live_keys.contains_key(candidate));
        self.live_ids.insert(key.to_string(), id.clone());
        self.live_keys.insert(id.clone(), key.to_string());
        id
    }

    /// The items a piece of feedback names, as Korestra knows them: only ids this
    /// turn or run handed out, with their locator and Korestra's own link.
    pub(crate) fn feedback_items(&self, ids: &[String]) -> Vec<serde_json::Value> {
        ids.iter()
            .filter_map(|id| {
                let c = self.cite.get(id)?;
                let mut item = serde_json::json!({"id": id, "locator": c.locator});
                if let Some(url) = &c.source_url {
                    item["url"] = serde_json::json!(url);
                }
                Some(item)
            })
            .take(crate::agent_feedback::MAX_FEEDBACK_ITEMS)
            .collect()
    }

    /// Keep what `id` was read as. When it was read before in this turn or
    /// run and has changed since, the words saying so.
    pub(crate) fn keep_record(&mut self, id: &str, rec: LiveRecord) -> Option<String> {
        let note = self
            .records
            .get(id)
            .and_then(|before| changed_note(before, &rec));
        self.reads_now.push(crate::own_words::Read {
            id: id.to_string(),
            text: rec.shown.clone(),
            place: Some(crate::own_words::Place::Item(rec.source, rec.key.clone())),
        });
        self.records.insert(id.to_string(), rec);
        note
    }

    /// Hand out (or reuse) the `L…` id for something read live.
    pub(super) fn live_item(
        &mut self,
        key: String,
        source: Uuid,
        locator: String,
        quote: &str,
        provider: &str,
    ) -> String {
        let id = self.live_id(&key);
        let url = self.live_url(&key);
        self.cite.insert(
            id.clone(),
            ReplyCitation {
                ref_id: id.clone(),
                kind: "live".into(),
                claim_id: None,
                revision_id: None,
                source_id: Some(source),
                locator,
                quote: truncate_chars(quote.trim(), SNIPPET_CHARS),
                label: format!("live · {provider}"),
                source_provider: Some(provider.to_string()),
                source_url: url,
                ..Default::default()
            },
        );
        id
    }

    /// Text read live, made safe to send: credential lines withheld, and
    /// withheld whole if it still looks like it carries one.
    pub(super) fn safe(text: &str) -> Option<String> {
        let (text, _) = withhold_secret_lines(text);
        (!korestra_model::contains_secret_shape(&text)).then_some(text)
    }

    /// The sources another program adds to this turn ([`add_turn_sources`]).
    pub(super) async fn add_turn_sources(&mut self) -> Result<(), ChatError> {
        let more = TURN_SOURCES.read().ok().and_then(|t| *t);
        let Some(more) = more else {
            return Ok(());
        };
        let found = more(
            self.turn.pool,
            *self.turn.context.tenant_id.as_uuid(),
            *self.turn.project.as_uuid(),
            &self.connectors_on,
        )
        .await?;
        for s in found {
            self.sources.push(ProjectSource {
                id: s.id,
                provider: s.provider,
                name: s.name,
                containers: vec![],
                slack_user: s.slack_user,
                include_dms: false,
                own: true,
            });
        }
        Ok(())
    }

    pub(super) async fn enabled_connectors(&self) -> Result<BTreeSet<String>, ChatError> {
        Ok(crate::connectors::enabled_for(
            self.turn.pool,
            *self.turn.context.tenant_id.as_uuid(),
            *self.turn.project.as_uuid(),
        )
        .await?)
    }

    /// CONNECTORS: the systems this project uses, and whether each can be
    /// read now. The prompts name no product;
    /// this is where the model learns what there is.
    pub(crate) fn connectors_guide(&self) -> String {
        // No live reads this turn (sources off, or nothing reads live): the
        // tools say what there is.
        if !self.sources_on() || self.turn.live.is_none() {
            return String::new();
        }
        let connect = if crate::settings::in_project_scope() {
            crate::texts::text(
                "chat.connect-login",
                "a project admin connects the project's login on Settings → Connectors",
            )
        } else {
            "the owner connects it on the Connectors page"
        };
        let mut lines = Vec::new();
        for c in crate::connectors::CONNECTORS
            .iter()
            .filter(|c| self.connectors_on.contains(c.id))
        {
            let connected = self.turn.live.is_some_and(|l| {
                c.kinds
                    .iter()
                    .any(|k| l.available(k) || (*k == "slack" && l.available("slack-user")))
            });
            let linked = self
                .sources
                .iter()
                .any(|s| c.kinds.contains(&s.provider.as_str()));
            let state = match (connected, linked) {
                (true, true) => "connected".to_string(),
                (true, false) => {
                    "connected, nothing linked yet — the project adds a link to read it".to_string()
                }
                (false, _) => format!("NOT connected — it cannot be read; {connect}"),
            };
            let private = if c.private.is_empty() {
                String::new()
            } else {
                format!(" Its {} are private.", c.private)
            };
            // A connected one's tools describe it below; one that cannot be
            // read is described here, so the model can say what is missing.
            let about = if connected && linked {
                String::new()
            } else {
                format!(" {}", c.about)
            };
            lines.push(format!("- {} ({state}).{about}{private}", c.name));
        }
        if lines.is_empty() {
            return "CONNECTORS: this project uses none — it reads only its memory, its \
                    references and what people upload.\n"
                .into();
        }
        format!(
            "CONNECTORS — the systems this project uses (no other system is connected):\n{}\n",
            lines.join("\n")
        )
    }

    /// The live tools on offer this turn, for the system message.
    pub(super) fn live_guide(&self) -> String {
        let mut out = String::new();
        // A section names what the turn may read, then its tools that are on,
        // each as the catalog says how to use it.
        // A write tool only where it may write.
        let lines = |provider: &str, offered: &dyn Fn(&str) -> bool| -> String {
            crate::tool_catalog::CATALOG
                .iter()
                .filter(|t| t.group == provider && offered(t.name) && !self.is_off(t.name))
                .filter(|t| !t.name.starts_with("propose_") || self.write_offered(t.name))
                .map(crate::tool_catalog::guide_line)
                .collect()
        };
        let mut section = |provider: &str, head: String, tools: String, tail: &str| {
            if self.live_for(provider).is_some() && !tools.is_empty() {
                out.push_str(&head);
                out.push_str(&tools);
                out.push_str(tail);
            }
        };
        let beyond = |p: &str| {
            if self.wide() {
                " — and anything else these credentials can read"
            } else if self.wide_for(p) {
                " — and anything else that login can read"
            } else {
                ""
            }
        };
        let cap_list = |items: &[String]| -> String {
            const MAX_SHOWN: usize = 30;
            if items.len() <= MAX_SHOWN {
                items.join(", ")
            } else {
                format!(
                    "{}, … (+{} more)",
                    items[..MAX_SHOWN].join(", "),
                    items.len() - MAX_SHOWN
                )
            }
        };
        let list = |p: &str| format!("{}{}", cap_list(&self.all_containers(p)), beyond(p));
        section(
            "github",
            format!(
                "Live GitHub (repositories: {}; the default branch as it is now):\n",
                list("github")
            ),
            lines("github", &|_| true),
            "GitHub Discussions, Projects and the wiki cannot be read (GitHub offers no REST API for them).\n",
        );
        section(
            "confluence",
            format!("Live Confluence (spaces: {}):\n", list("confluence")),
            lines("confluence", &|_| true),
            "",
        );
        section(
            "jira",
            format!("Live Jira (projects: {}):\n", list("jira")),
            lines("jira", &|_| true),
            "",
        );
        let personal = self.user_slack();
        let bot_channels: Vec<String> = self
            .sources
            .iter()
            .filter(|s| s.provider == "slack" && !s.slack_user)
            .flat_map(|s| s.containers.iter().cloned())
            .collect();
        // A person's turn without their account: no DMs at all.
        let no_dms = if self.dms_switch {
            format!("no group DMs or direct messages — {SLACK_DMS_HINT}")
        } else {
            format!("no direct messages or group DMs — {}", slack_dms_private())
        };
        let head = match &personal {
            Some((_, _, only)) if only.iter().any(|c| c == DMS_ONLY) => format!(
                "Live Slack: the direct messages and group DMs of the person asking, read with their \
                 Slack account; channels: {} (read with the bot)\n",
                cap_list(&bot_channels)
            ),
            Some((_, dms, only)) => format!(
                "Live Slack, read as {} ({}{}):\n",
                if self.dms_switch {
                    "the project's Slack account"
                } else if self.slack_dms {
                    "the person you are talking with (their own Slack account)"
                } else {
                    crate::texts::text("chat.slack-account.project", "the project's Slack account")
                },
                if only.is_empty() || self.wide_for("slack") {
                    "everything that Slack account can see".to_string()
                } else {
                    format!("conversations: {}", cap_list(only))
                },
                if *dms && self.dms_switch {
                    crate::texts::text(
                        "chat.slack-dms.agent",
                        ", and that account's direct messages and group DMs",
                    )
                    .to_string()
                } else if *dms {
                    ", and their direct messages and group DMs".to_string()
                } else {
                    format!("; {no_dms}")
                },
            ),
            None => format!(
                "Live Slack ({}):\n",
                if self.wide_for("slack") && self.slack_dms && self.dms_switch {
                    format!(
                        "every channel, and any direct message or group DM, the bot can read — Slack decides; the project's own: {}",
                        cap_list(&bot_channels)
                    )
                } else if self.wide_for("slack") {
                    format!(
                        "every channel the bot can read — Slack decides; the project's own: {}; {no_dms}",
                        cap_list(&bot_channels)
                    )
                } else {
                    format!("channels: {}; {no_dms}", cap_list(&bot_channels))
                }
            ),
        };
        // Slack's own search needs the owner's token; the list, that or
        // looking everywhere (the same rule as the calls).
        let personal_on = personal.is_some();
        let wide = self.wide_for("slack");
        section(
            "slack",
            head,
            lines("slack", &|name| match name {
                "slack_search" => personal_on,
                "slack_list_conversations" => personal_on || wide,
                _ => true,
            }),
            SLACK_PAGING,
        );
        section(
            "google_drive",
            format!(
                "Live Google Drive ({}):\n",
                if self.wide_for("google_drive") {
                    "every file the login can read".to_string()
                } else {
                    format!(
                        "the linked folders — with everything under them — and files: {}",
                        list("google_drive")
                    )
                }
            ),
            lines("google_drive", &|_| true),
            "",
        );
        section(
            "google_chat",
            format!(
                "Live Google Chat ({}; {}):\n",
                if self.wide_for("google_chat") {
                    "every space the login is in".to_string()
                } else {
                    format!("spaces: {}", list("google_chat"))
                },
                if self.dms_switch {
                    "never direct messages or group chats"
                } else if crate::settings::connector_is_own("google_chat") {
                    "and the direct messages and group chats of the person asking, read with their Google login"
                } else {
                    "no direct messages or group chats — they are read only with the Google login of the person asking"
                }
            ),
            lines("google_chat", &|_| true),
            "",
        );
        if !out.is_empty() {
            // A connector read with a login of the person asking has no such
            // limit.
            let limits = self
                .scopes
                .describe()
                .lines()
                .filter(|line| {
                    !self.sources.iter().any(|s| {
                        s.own && line.starts_with(crate::link_scope::limit_label(&s.provider))
                    })
                })
                .collect::<Vec<_>>()
                .join("\n");
            if !self.wide() && !limits.is_empty() {
                out.push_str(&format!(
                    "Inside the links, only what each link points at may be read:\n{limits}\n"
                ));
            }
            out.insert_str(
                0,
                "Live tools read the project's own systems as they are now, read-only; a \
                 propose_ tool listed with them only drafts a card the person applies. \
                 L items are live reads nobody has reviewed. An L id names one item for good — \
                 the same id in every run, and never another item — so notes may name items by \
                 id. A long item comes in parts (\"part\": offset, shown, characters); a part is \
                 not a different item. \"changed_since_earlier_read\" means the item itself \
                 changed since you read it.\n",
            );
        }
        out
    }

    /// A repository's listing at a branch, tag or commit (the default
    /// branch when `reference` is empty), fetched once per turn.
    pub(super) async fn tree_at(
        &mut self,
        repo: &str,
        reference: &str,
    ) -> Result<crate::live::GithubTree, String> {
        let reference = reference.trim();
        if reference.is_empty() {
            return self.tree(repo).await;
        }
        let key = format!("{repo}@{reference}");
        if let Some(t) = self.trees.get(&key) {
            return Ok(t.clone());
        }
        let live = self.live_for("github").ok_or("GitHub is not available")?;
        let tree = live.github_tree_at(repo, Some(reference)).await?;
        self.trees.insert(key, tree.clone());
        Ok(tree)
    }

    /// A repository's listing now, fetched once per turn.
    pub(super) async fn tree(&mut self, repo: &str) -> Result<crate::live::GithubTree, String> {
        if let Some(t) = self.trees.get(repo) {
            return Ok(t.clone());
        }
        let live = self.live_for("github").ok_or("GitHub is not available")?;
        let tree = live.github_tree(repo).await?;
        self.trees.insert(repo.to_string(), tree.clone());
        Ok(tree)
    }
}
