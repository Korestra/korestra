// SPDX-License-Identifier: Apache-2.0
//! `korestra` CLI (clap): `serve` starts the real secure loopback
//! launcher (identity + guards + nonce) and prints the fragment bootstrap URL.
//! Ctrl-C stops it. No placeholder server: it binds a real socket.

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use korestra_api::launch::{launch, LauncherConfig};
use std::path::PathBuf;

mod admin;
mod agent;
mod connector;
mod ops;

use admin::*;
use agent::*;
pub(crate) use connector::main;
use connector::*;
use ops::*;
pub(crate) use ops::{cli_pool, ensure_identity, ensure_project};

#[derive(Debug, Parser)]
#[command(name = "korestra", version, about = concat!(korestra_domain::product!(), " local tool"))]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print context identity information for this installation
    Info {
        /// Data directory (defaults to $KORESTRA_DATA or ./.korestra-data)
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Start the local loopback service
    Serve {
        /// Data directory (defaults to $KORESTRA_DATA or ./.korestra-data)
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Loopback port (0 = OS-chosen free port)
        #[arg(long, default_value_t = 8787)]
        port: u16,
        /// Deployment mode: 'local' (loopback, no login) or 'shared' (built-in
        /// accounts for a team; the first administrator is made on the setup
        /// screen, everything else is set in the app). Also $KORESTRA_MODE.
        #[arg(long)]
        mode: Option<String>,
        /// PostgreSQL URL for the collection ledger (defaults to $KORESTRA_DATABASE_URL).
        /// When omitted the service still starts; collection health reports it as unconfigured.
        #[arg(long)]
        database_url: Option<String>,
        /// SHARED MODE: bind address (default 127.0.0.1, or $KORESTRA_BIND).
        /// Local mode always binds loopback and ignores this.
        #[arg(long)]
        bind: Option<String>,
        /// SHARED MODE: pin the one URL browsers use, e.g.
        /// https://memory.example.com (or $KORESTRA_PUBLIC_URL). Optional. Unset,
        /// each address the browser opens is accepted (localhost, an IP, a
        /// hostname, or the reverse proxy's host).
        #[arg(long)]
        public_url: Option<String>,
        /// SHARED MODE: session lifetime in hours.
        #[arg(long, default_value_t = 12)]
        session_ttl_hours: i64,
    },
    /// Inspect and run durable collection jobs
    Jobs {
        #[command(subcommand)]
        command: JobsCommand,
        /// Data directory (defaults to $KORESTRA_DATA or ./.korestra-data)
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// PostgreSQL URL for the collection ledger (defaults to $KORESTRA_DATABASE_URL)
        #[arg(long)]
        database_url: Option<String>,
    },
    /// Ask the approved project memory a question (extractive, cited answers)
    Ask {
        /// Project id (UUID) or project slug
        #[arg(long)]
        project: String,
        /// Question text
        #[arg(long)]
        question: String,
        /// Include pending claims (always labeled pending; never treated as accepted)
        #[arg(long, default_value_t = false)]
        include_pending: bool,
        /// Data directory (defaults to $KORESTRA_DATA or ./.korestra-data)
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// PostgreSQL URL for the collection ledger (defaults to $KORESTRA_DATABASE_URL)
        #[arg(long)]
        database_url: Option<String>,
    },
    /// Search approved project memory (structured + lexical) in one project
    Search {
        /// Project id (UUID) or project slug
        #[arg(long)]
        project: String,
        /// Search text
        #[arg(long)]
        query: String,
        /// Bounded top-k
        #[arg(long, default_value_t = 20)]
        limit: u32,
        /// Data directory (defaults to $KORESTRA_DATA or ./.korestra-data)
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// PostgreSQL URL for the collection ledger (defaults to $KORESTRA_DATABASE_URL)
        #[arg(long)]
        database_url: Option<String>,
    },
    /// Compile the bounded coding context for a task at an explicit checkout
    Context {
        /// Project id (UUID) or project slug
        #[arg(long)]
        project: String,
        /// Task description
        #[arg(long)]
        task: String,
        /// Checkout branch (validated against the detected checkout)
        #[arg(long)]
        branch: String,
        /// Checkout commit (validated against the detected checkout)
        #[arg(long)]
        commit: String,
        /// Optional component scope
        #[arg(long)]
        component: Option<String>,
        /// Deterministic character budget
        #[arg(long, default_value_t = 8000)]
        budget_chars: u32,
        /// Data directory (defaults to $KORESTRA_DATA or ./.korestra-data)
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// PostgreSQL URL for the collection ledger (defaults to $KORESTRA_DATABASE_URL)
        #[arg(long)]
        database_url: Option<String>,
    },
    /// Generate the concise AGENTS.md pointer (read-only tool inventory +
    /// untrusted-content rule). Contains no session/token material.
    AgentsPointer {
        /// Output path (default: print to stdout)
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Back up the canonical ledger and exact evidence bytes
    Backup {
        /// Data directory (defaults to $KORESTRA_DATA or ./.korestra-data)
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// PostgreSQL URL for the collection ledger (defaults to $KORESTRA_DATABASE_URL)
        #[arg(long)]
        database_url: Option<String>,
        /// Archive output directory (default: <data-dir>/backups)
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Restore a backup archive. Run with the service STOPPED.
    Restore {
        /// Archive directory produced by `korestra backup`
        #[arg(long)]
        archive: PathBuf,
        /// Data directory (defaults to $KORESTRA_DATA or ./.korestra-data)
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// PostgreSQL URL to restore INTO (defaults to $KORESTRA_DATABASE_URL)
        #[arg(long)]
        database_url: Option<String>,
        /// Verify the archive only; make no changes. Always try this first.
        #[arg(long, default_value_t = false)]
        verify_only: bool,
        /// Allow restoring over a database that already holds data. Required
        /// for a real recovery into an existing cluster; refused otherwise so
        /// a mistyped URL cannot erase a live ledger.
        #[arg(long, default_value_t = false)]
        overwrite: bool,
    },
    /// Search every connected tool now for the project's names and topics
    /// (from its name and description), inside its links and beyond them,
    /// and show what was found.
    Discover {
        /// Project id or slug
        #[arg(long)]
        project: String,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        database_url: Option<String>,
    },
    /// Turn collected source text into PENDING review proposals, using the
    /// project's model (set on its Settings page). Nothing is published:
    /// approve proposals in the Review view, then Ask answers.
    Distill {
        /// Project id or slug
        #[arg(long)]
        project: String,
        /// Revisions to examine in this pass
        #[arg(long, default_value_t = 60)]
        max: usize,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        database_url: Option<String>,
    },
    /// The project agent.
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        database_url: Option<String>,
    },
    /// Project memory: withdraw it and rebuild it from the project's sources.
    Memory {
        #[command(subcommand)]
        command: MemoryCommand,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        database_url: Option<String>,
    },
    /// The references (RAG): everything collected, every recorded update,
    /// with who, when and what changed.
    References {
        #[command(subcommand)]
        command: ReferencesCommand,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        database_url: Option<String>,
    },
    /// Show a project's models (provider, effort, context window), set on its
    /// Settings page, and the models the chat provider offers. Never prints a
    /// key.
    Models {
        /// Project id or slug; the installation's project when it has one
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        database_url: Option<String>,
    },
    /// Read a URL the way chat's and the agent's `web_fetch` tool does and
    /// print what the model would see (KORESTRA_WEB_FETCH decides the addresses).
    WebFetch {
        url: String,
        /// Show only the parts of the page that contain these words
        #[arg(long)]
        query: Option<String>,
        /// Start at this character of the page's text
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// Connectors (GitHub, Atlassian, Slack, Google Drive, Google Chat): the
    /// install's logins (sealed in the database), your own OAuth apps, and
    /// which connectors a project uses.
    #[command(alias = "connection")]
    Connector {
        #[command(subcommand)]
        command: ConnectionCommand,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        database_url: Option<String>,
    },
    /// MCP servers the owner connects for the models (local mode): the
    /// `mcpServers` JSON other MCP hosts use, kept sealed in the database.
    McpServers {
        #[command(subcommand)]
        command: McpCommand,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        database_url: Option<String>,
    },
    /// Every tool chat and the project agent can use, and which are on;
    /// turn connector and MCP tools on or off (local mode).
    Tools {
        #[command(subcommand)]
        command: ToolsCommand,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        database_url: Option<String>,
    },
    /// Show the log file: what `korestra serve` and `korestra worker`
    /// printed, timestamped (`<data-dir>/logs/korestra.log`).
    Logs {
        /// Only lines that report a problem (failed, error, refused, lost …).
        #[arg(long)]
        errors: bool,
        /// How many lines to show.
        #[arg(long, default_value_t = 60)]
        lines: usize,
        /// Keep printing new lines as they are written (Ctrl-C to stop).
        #[arg(long, short = 'f')]
        follow: bool,
        /// The agent log (`<data-dir>/logs/agent.log`): what each agent run
        /// is doing now, step by step, and how long each call has taken.
        #[arg(long)]
        agent: bool,
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// The project's brief: what changed since your last brief (or the last
    /// 24 hours) — sources, statements added and taken out, open conflicts,
    /// watched places not read, agent errors with the fix. No model is used.
    Brief {
        /// Project id or slug
        #[arg(long)]
        project: String,
        /// The last N hours instead of since your last brief
        #[arg(long)]
        hours: Option<i64>,
        /// Start the next brief from now
        #[arg(long, default_value_t = false)]
        mark_read: bool,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        database_url: Option<String>,
    },
    /// Show what you were told about: recent review notifications for a
    /// project (counts only), newest first.
    Notifications {
        /// Project id or slug
        #[arg(long)]
        project: String,
        /// Mark them as read after listing
        #[arg(long, default_value_t = false)]
        mark_read: bool,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        database_url: Option<String>,
    },
    /// Tokens and cost of agent runs, your chats and memory rewrites, with
    /// totals (priced from LLM_PRICE_* settings, else the provider's model
    /// list)
    Usage {
        /// Project id or slug; every project when absent
        #[arg(long)]
        project: Option<String>,
        /// Today and the N − 1 days before it (days of --tz); 0 for all time
        #[arg(long, default_value_t = 30)]
        days: i64,
        /// Start of a range instead of --days (RFC 3339, e.g.
        /// 2026-10-27T09:30:00+05:30; included)
        #[arg(long)]
        from: Option<chrono::DateTime<chrono::Utc>>,
        /// End of the range (RFC 3339; not included)
        #[arg(long)]
        to: Option<chrono::DateTime<chrono::Utc>>,
        /// Time zone the days are counted in (IANA name); this machine's
        /// when absent
        #[arg(long)]
        tz: Option<String>,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        database_url: Option<String>,
    },
    /// The project: when it collects, where it looks and what it never reads
    Project {
        #[command(subcommand)]
        command: ProjectCommand,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        database_url: Option<String>,
    },
    /// Connect and inspect sources (GitHub, Jira, Slack, Confluence)
    Source {
        #[command(subcommand)]
        command: SourceCommand,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        database_url: Option<String>,
    },
    /// Run the collection worker only (no HTTP surface). The process a shared
    /// deployment runs beside its API replicas.
    Worker {
        /// Seconds between ticks
        #[arg(long, default_value_t = 30)]
        interval: u64,
        /// 'local' or 'shared' (every organization of a shared deployment;
        /// also $KORESTRA_MODE)
        #[arg(long)]
        mode: Option<String>,
        /// Run one pass and exit (for cron, CI or a smoke check)
        #[arg(long, default_value_t = false)]
        once: bool,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        database_url: Option<String>,
    },
    /// Migrate this local install to shared-organization mode
    Cutover {
        #[command(subcommand)]
        command: CutoverCommand,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        database_url: Option<String>,
    },
    /// Apply pending schema migrations.
    ///
    /// Run this with the database OWNER's URL. Shared mode connects as the
    /// non-owner application role, which has no DDL rights on purpose, so it
    /// verifies the schema at startup rather than changing it.
    Migrate {
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// The OWNER's PostgreSQL URL (not the application role's)
        #[arg(long)]
        database_url: Option<String>,
    },
    /// Manage organization membership (shared mode)
    Members {
        #[command(subcommand)]
        command: MembersCommand,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        database_url: Option<String>,
    },
    /// Install/remove the OS startup integration for the local service
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
        /// Data directory (defaults to $KORESTRA_DATA or ./.korestra-data)
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// PostgreSQL URL written to the PRIVATE env file, never the unit
        #[arg(long)]
        database_url: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ServiceCommand {
    /// Print the unit/plist that would be installed (no changes made)
    Preview {
        /// Loopback port for the generated unit
        #[arg(long, default_value_t = 8787)]
        port: u16,
    },
    /// Write the OS unit/plist and the private env file
    Install {
        /// Loopback port for the generated unit
        #[arg(long, default_value_t = 8787)]
        port: u16,
    },
    /// Remove the OS unit and the private env file. Data is PRESERVED unless
    /// --purge-data is passed explicitly.
    Uninstall {
        /// Also delete the data directory (identity, evidence, session).
        /// Irreversible; the SQL database is never dropped.
        #[arg(long, default_value_t = false)]
        purge_data: bool,
    },
    /// Report the detected manager and whether the unit is installed
    Status,
}

#[derive(Debug, Subcommand)]
enum ProjectCommand {
    /// A project's own settings, as its Settings page keeps them: the model,
    /// the agent and chat. With no flag, list what is set (a secret as set,
    /// never its value). A secret is read from standard input, one line per
    /// name, never from a flag (flags show in `ps` and shell history):
    /// `printf '%s\n' "$KEY" | korestra project settings --project x --set
    /// LLM_MODEL=m --secret-stdin LLM_API_KEY`.
    Settings {
        /// Project id or slug
        #[arg(long)]
        project: String,
        /// NAME=VALUE (repeatable)
        #[arg(long = "set")]
        set: Vec<String>,
        /// NAME to remove (repeatable)
        #[arg(long = "unset")]
        unset: Vec<String>,
        /// NAME of a secret whose value is the next line of stdin (repeatable)
        #[arg(long = "secret-stdin")]
        secret_stdin: Vec<String>,
    },
    /// When a project collects: once a day at a local time (a missed run
    /// happens as soon as the machine is on), or every N minutes. With neither
    /// flag, show the schedule.
    Schedule {
        /// Project id or slug
        #[arg(long)]
        project: String,
        /// Once a day at this local time, HH:MM (24-hour)
        #[arg(long, conflicts_with = "every")]
        daily: Option<String>,
        /// Every N minutes (5–10080)
        #[arg(long)]
        every: Option<i32>,
    },
    /// Where the project looks: `links` (only the sources you gave, and within each
    /// only what it points at — the default) or `dynamic` (your sources
    /// first, then anywhere your tokens can read). With no mode, show it.
    SearchMode {
        #[arg(long)]
        project: String,
        mode: Option<String>,
    },
    /// Places the project's agents never read: a repository, path or GitHub
    /// account; a Slack channel, DM, group DM or thread; a Jira project or
    /// issue; a Confluence space, page or folder — a link or an id
    /// (`slack:C0123ABCD`, `PAY-7`, `confluence:123456`). With neither flag,
    /// show the list.
    Excludes {
        #[arg(long)]
        project: String,
        /// A link or id to exclude (repeatable)
        #[arg(long)]
        add: Vec<String>,
        /// An entry to take off the list, as listed (repeatable)
        #[arg(long)]
        remove: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum AgentCommand {
    /// Run the project agent now: it reads the project's sources with
    /// tools and decides what to keep as a reference, what becomes memory and
    /// what to ignore.
    Run {
        #[arg(long)]
        project: String,
        /// Model calls this run may make (default KORESTRA_AGENT_MAX_STEPS or 150)
        #[arg(long)]
        steps: Option<usize>,
        /// "Check conflicts again": look for the answer to every open
        /// conflict in memory, the references and the linked sources
        #[arg(long, default_value_t = false)]
        verify_conflicts: bool,
    },
    /// A file for the next scheduled run or Run now only: evidence the run
    /// may quote, or context for how to do that run. Removed when the run
    /// ends. Without --file, lists them.
    NextFile {
        #[arg(long)]
        project: String,
        /// evidence (the run may quote it) or context (not a source)
        #[arg(long)]
        role: Option<String>,
        /// The file to give the next run
        #[arg(long)]
        file: Option<std::path::PathBuf>,
        #[arg(long)]
        note: Option<String>,
        /// Take a waiting file back, by its id
        #[arg(long)]
        remove: Option<uuid::Uuid>,
    },
    /// What the agent is told: on every run, and on the next run only
    /// (used by the next run that ends, then cleared). Without --always or
    /// --next, prints them; an empty value clears one.
    Instructions {
        #[arg(long)]
        project: String,
        #[arg(long)]
        always: Option<String>,
        #[arg(long)]
        next: Option<String>,
    },
    /// The project's recent agent runs, and the steps of the latest.
    Runs {
        #[arg(long)]
        project: String,
    },
    /// What the agent and chat told the owner — findings to check first, then
    /// what they needed and ideas for the product; mark one done or dismissed by its id.
    Feedback {
        #[arg(long)]
        project: String,
        #[arg(long, conflicts_with = "dismiss")]
        done: Option<uuid::Uuid>,
        #[arg(long)]
        dismiss: Option<uuid::Uuid>,
        /// Only this kind: finding, access, tool, source, instructions,
        /// other, feature, connector or prompt.
        #[arg(long)]
        kind: Option<String>,
    },
    /// The places the agent found and watches (projects that search
    /// everywhere); remove one (never watched again) or restore it by its id.
    Sources {
        #[arg(long)]
        project: String,
        #[arg(long, conflicts_with = "restore")]
        remove: Option<uuid::Uuid>,
        #[arg(long)]
        restore: Option<uuid::Uuid>,
    },
    /// What the project learned by itself: how to answer (read by chat) and
    /// what to read and keep (read by the agent). Without --answering or
    /// --collecting, prints them; an empty value clears one.
    Learned {
        #[arg(long)]
        project: String,
        #[arg(long)]
        answering: Option<String>,
        #[arg(long)]
        collecting: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum SourceCommand {
    /// Connect a source to a project
    Add {
        /// Project id or slug
        #[arg(long)]
        project: String,
        /// github | jira | slack | confluence
        #[arg(long)]
        provider: String,
        /// Repositories (owner/name), Jira keys, Confluence spaces or Slack
        /// channel ids, depending on the provider. Repeatable.
        #[arg(long = "value")]
        values: Vec<String>,
        /// Display name (defaults to the provider and its values)
        #[arg(long)]
        name: Option<String>,
        /// Minutes between collection passes
        #[arg(long, default_value_t = 60)]
        every: i32,
    },
    /// List a project's sources with their collection state
    List {
        #[arg(long)]
        project: String,
    },
    /// Re-read a project's sources in full on the next collection pass
    /// (for example after an upgrade, so a connector collects more).
    /// Nothing already collected is deleted or duplicated.
    Resync {
        #[arg(long)]
        project: String,
        /// Only this provider (github | jira | slack | confluence)
        #[arg(long)]
        provider: Option<String>,
    },
    /// Choose which Slack token a project's Slack source reads with:
    /// `bot` (the bot token on Connectors → Slack, the channels the bot was
    /// added to) or `user` (a person's own Slack login, everything that
    /// person can see). A `user` source
    /// is personal and never shared. The next pass reads it in full.
    SlackAuth {
        #[arg(long)]
        project: String,
        /// bot | user
        #[arg(long)]
        token: String,
        /// Also read direct messages and group DMs (personal token only)
        #[arg(long)]
        dms: bool,
        /// Keep the configured channel list instead of reading every
        /// conversation the token can see
        #[arg(long)]
        keep_channels: bool,
    },
    /// Whether the project agent reads your Slack DMs and group DMs for a
    /// project, beside its linked channels. They
    /// are read as you (your own Slack sign-in, never a bot), sent to the
    /// model like any source, and the source becomes personal. No flag: show
    /// the setting.
    SlackDms {
        #[arg(long)]
        project: String,
        #[arg(long, conflicts_with = "off")]
        on: bool,
        #[arg(long)]
        off: bool,
    },
}

#[derive(Debug, Subcommand)]
enum CutoverCommand {
    /// Report what a cutover would do. Changes nothing.
    Plan {
        /// Leave the install's model, settings and logins behind
        #[arg(long)]
        no_carry: bool,
    },
    /// Move this local install into a shared organization: the owner signs in
    /// with a built-in account, the files move into the organization's
    /// folder, and the model, settings, logins, variables and MCP servers
    /// become the organization's and the project's (a source read with the
    /// owner's user token stays theirs).
    Run {
        /// The owner's email address: their account in the organization
        #[arg(long)]
        owner_email: String,
        /// Read the new account's password from stdin (not needed when an
        /// account with that address exists). The first account on the
        /// server is its administrator.
        #[arg(long)]
        password_stdin: bool,
        /// The organization's name
        #[arg(long)]
        org_name: Option<String>,
        /// Source ids to make visible to the organization. Repeatable.
        /// Anything not named here stays personal (readable by you only).
        #[arg(long = "share")]
        share: Vec<uuid::Uuid>,
        /// Share every source that may be shared (never DMs)
        #[arg(long)]
        share_all: bool,
        /// Leave the install's model, settings and logins behind
        #[arg(long)]
        no_carry: bool,
    },
    /// Return the installation to local mode
    Rollback {
        #[arg(long)]
        run: uuid::Uuid,
    },
}

#[derive(Debug, Subcommand)]
enum MembersCommand {
    /// List members and their roles
    List,
    /// Grant a project role
    Grant {
        #[arg(long)]
        project: String,
        #[arg(long)]
        principal: uuid::Uuid,
        /// project_admin | reviewer | contributor | reader
        #[arg(long)]
        role: String,
    },
    /// Remove someone from the organization and end every session they hold
    Deprovision {
        #[arg(long)]
        principal: uuid::Uuid,
    },
    /// Create a purpose-bound machine identity (collector or worker)
    ServiceIdentity {
        #[arg(long)]
        name: String,
        /// collect | worker
        #[arg(long)]
        purpose: String,
        /// Required for `collect`: the one provider it may act for
        #[arg(long)]
        source_kind: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum McpCommand {
    /// The configuration (secrets hidden) and each server's state and tools.
    List,
    /// Replace the configuration with a JSON file (`-` reads stdin):
    /// {"mcpServers": {"name": {"command": …} | {"url": …}}}. A hidden value
    /// (••••••••) keeps what is stored.
    Set { file: PathBuf },
    /// Start (or reach) one server now and list its tools.
    Test { name: String },
}

#[derive(Debug, Subcommand)]
enum ToolsCommand {
    /// Every tool by connector and MCP server, on or off.
    List {
        /// Only the tools that are off.
        #[arg(long)]
        off: bool,
        /// Also say how to use each (the words the model is given).
        #[arg(long)]
        how: bool,
    },
    /// Turn tools on or off: `korestra tools set github_search_code
    /// mcp__deepwiki__ask_question --off`.
    Set {
        #[arg(required = true)]
        tools: Vec<String>,
        #[arg(long, conflicts_with = "off")]
        on: bool,
        #[arg(long)]
        off: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ConnectionCommand {
    /// Each connector: its login (whose, how, which account), what is set
    /// and where from, and your own OAuth apps.
    List,
    /// Move tokens an earlier version kept in the OS keychain into the
    /// database (sealed), once, and remove them from the keychain. The
    /// keychain may ask to be unlocked this one time.
    ImportKeychain,
    /// Set the install's login of a connector. Secrets are read from standard
    /// input, one per line, never from a flag (flags show in `ps` and shell
    /// history): `printf '%s\n' "$TOKEN" | korestra connector set github --token-stdin`.
    Set {
        /// github | atlassian | slack | google_drive | google_chat
        connector: String,
        /// Atlassian site, e.g. acme.atlassian.net
        #[arg(long)]
        site: Option<String>,
        /// Atlassian account email
        #[arg(long)]
        email: Option<String>,
        /// Read the token (GitHub token, Atlassian API token) from stdin
        #[arg(long)]
        token_stdin: bool,
        /// Read a Slack person's token (xoxp-…) from stdin
        #[arg(long)]
        user_token_stdin: bool,
        /// Read a Slack bot token (xoxb-…) from stdin
        #[arg(long)]
        bot_token_stdin: bool,
        /// Google: a service account's JSON key file
        #[arg(long)]
        service_account_file: Option<PathBuf>,
        /// Google: the Workspace user the service account acts as
        #[arg(long)]
        subject: Option<String>,
    },
    /// Your own OAuth app for a platform (local mode), for Sign in with …:
    /// `korestra connector app google --client-id X --client-secret-stdin`.
    App {
        /// github | atlassian | slack | google
        platform: String,
        #[arg(long)]
        client_id: Option<String>,
        /// Read the client secret from stdin (not needed when the app uses
        /// PKCE without a secret)
        #[arg(long)]
        client_secret_stdin: bool,
    },
    /// One read with the install's login, and what to fix.
    Test { connector: String },
    /// Disconnect: forget the install's login of a connector.
    Clear { connector: String },
    /// Turn a connector on for a project.
    Enable {
        connector: String,
        /// Project id or slug
        #[arg(long)]
        project: String,
    },
    /// Turn a connector off for a project (its links are kept, not read).
    Disable {
        connector: String,
        /// Project id or slug
        #[arg(long)]
        project: String,
    },
}

#[derive(Subcommand, Debug)]
enum MemoryCommand {
    /// Withdraw every current statement, close open review items, re-read
    /// every source from the start and read everything again. History is
    /// kept; a person's rejections stay in force. Needs a model.
    Rebuild {
        /// Project id or slug
        #[arg(long)]
        project: String,
        /// Confirm: the project's memory is withdrawn before it is rebuilt.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
enum ReferencesCommand {
    /// Index what was collected and not indexed yet (no model needed).
    Index {
        /// Project id or slug
        #[arg(long)]
        project: String,
    },
    /// Search the references the way chat's `search_sources` does.
    Search {
        /// Project id or slug
        #[arg(long)]
        project: String,
        /// Keywords (any of them may match)
        query: String,
        #[arg(long, default_value_t = 8)]
        limit: usize,
    },
}

#[derive(Subcommand, Debug)]
enum JobsCommand {
    /// Read a source again from the start: forget its saved position and
    /// queue a run now (for "the saved reading position is no longer valid").
    Reread {
        /// Project id or slug
        #[arg(long)]
        project: String,
        /// Source id, or its provider (github, jira, confluence, slack)
        #[arg(long)]
        source: String,
    },
    /// List recent jobs with their state
    List {
        /// Maximum rows to print
        #[arg(long, default_value_t = 20)]
        limit: i64,
    },
    /// Enqueue due schedule slots and run queued jobs once (then exit)
    RunOnce {
        /// Maximum jobs to process in this pass
        #[arg(long, default_value_t = 20)]
        max_jobs: usize,
        /// Collect NOW: make every enabled schedule due before this pass,
        /// instead of waiting for its next interval
        #[arg(long, default_value_t = false)]
        now: bool,
        /// Bounded catch-up slots per schedule
        #[arg(long, default_value_t = 7)]
        max_catch_up: usize,
    },
}

pub(crate) fn default_data_dir(explicit: Option<PathBuf>) -> PathBuf {
    explicit
        .or_else(|| {
            korestra_domain::environment::var("KORESTRA_DATA")
                .ok()
                .map(PathBuf::from)
        })
        .unwrap_or_else(korestra_domain::environment::default_data_dir)
}

/// Copy everything this process prints to stderr into the log file.
fn start_log(data_dir: &std::path::Path) {
    match korestra_api::logfile::init_agent_log(data_dir) {
        Ok(path) => eprintln!(
            "agent log: {} (`{} logs --agent -f` follows what the agent is doing)",
            path.display(),
            korestra_api::program()
        ),
        Err(e) => eprintln!("agent log not written: {e}"),
    }
    match korestra_api::logfile::tee_stderr(data_dir) {
        Ok(path) => eprintln!(
            "log file: {} (`{} logs --errors` shows what went wrong)",
            path.display(),
            korestra_api::program()
        ),
        Err(e) => eprintln!("log file not written: {e}"),
    }
}

/// `korestra tools …`.
fn run(cli: Cli) -> Result<String, String> {
    match cli.command {
        Command::Info { data_dir } => info_text(default_data_dir(data_dir)),
        Command::Serve {
            data_dir,
            port,
            mode,
            database_url,
            bind,
            public_url,
            session_ttl_hours,
        } => {
            let data_dir = default_data_dir(data_dir);
            start_log(&data_dir);
            serve(
                data_dir,
                port,
                mode,
                database_url,
                bind,
                public_url,
                session_ttl_hours,
            )
        }
        Command::Jobs {
            command,
            data_dir,
            database_url,
        } => jobs(default_data_dir(data_dir), database_url, command),
        Command::Ask {
            project,
            question,
            include_pending,
            data_dir,
            database_url,
        } => ask(
            default_data_dir(data_dir),
            database_url,
            project,
            question,
            include_pending,
        ),
        Command::Search {
            project,
            query,
            limit,
            data_dir,
            database_url,
        } => search(
            default_data_dir(data_dir),
            database_url,
            project,
            query,
            limit,
        ),
        Command::Context {
            project,
            task,
            branch,
            commit,
            component,
            budget_chars,
            data_dir,
            database_url,
        } => context(
            default_data_dir(data_dir),
            database_url,
            project,
            task,
            branch,
            commit,
            component,
            budget_chars,
        ),
        Command::Backup {
            data_dir,
            database_url,
            out,
        } => backup(default_data_dir(data_dir), database_url, out),
        Command::Restore {
            archive,
            data_dir,
            database_url,
            verify_only,
            overwrite,
        } => restore(
            default_data_dir(data_dir),
            database_url,
            archive,
            verify_only,
            overwrite,
        ),
        Command::Service {
            command,
            data_dir,
            database_url,
        } => service(default_data_dir(data_dir), database_url, command),
        // Finding the project is the agent's work.
        Command::Discover {
            project,
            data_dir,
            database_url,
        } => agent_cmd(
            default_data_dir(data_dir),
            database_url,
            AgentCommand::Run {
                project,
                steps: None,
                verify_conflicts: false,
            },
        ),
        // The batch reading pass is retired: reading is the agent's work.
        // Kept as an alias.
        Command::Distill {
            project,
            max: _,
            data_dir,
            database_url,
        } => agent_cmd(
            default_data_dir(data_dir),
            database_url,
            AgentCommand::Run {
                project,
                steps: None,
                verify_conflicts: false,
            },
        ),
        Command::Models {
            project,
            data_dir,
            database_url,
        } => models_cmd(default_data_dir(data_dir), database_url, project),
        Command::WebFetch { url, query, offset } => web_fetch_cmd(&url, query.as_deref(), offset),
        Command::Agent {
            command,
            data_dir,
            database_url,
        } => agent_cmd(default_data_dir(data_dir), database_url, command),
        Command::Memory {
            command,
            data_dir,
            database_url,
        } => memory_cmd(default_data_dir(data_dir), database_url, command),
        Command::References {
            command,
            data_dir,
            database_url,
        } => references_cmd(default_data_dir(data_dir), database_url, command),
        Command::Brief {
            project,
            hours,
            mark_read,
            data_dir,
            database_url,
        } => brief_cmd(
            default_data_dir(data_dir),
            database_url,
            project,
            hours,
            mark_read,
        ),
        Command::Notifications {
            project,
            mark_read,
            data_dir,
            database_url,
        } => notifications_cmd(default_data_dir(data_dir), database_url, project, mark_read),
        Command::Usage {
            project,
            days,
            from,
            to,
            tz,
            data_dir,
            database_url,
        } => usage_cmd(
            default_data_dir(data_dir),
            database_url,
            project,
            korestra_api::model_usage::Period {
                days,
                from,
                to,
                time_zone: tz
                    .or_else(|| iana_time_zone::get_timezone().ok())
                    .unwrap_or_else(|| "UTC".into()),
            },
        ),
        Command::Project {
            command,
            data_dir,
            database_url,
        } => project_cmd(default_data_dir(data_dir), database_url, command),
        Command::Source {
            command,
            data_dir,
            database_url,
        } => source_cmd(default_data_dir(data_dir), database_url, command),
        Command::Worker {
            interval,
            mode,
            once,
            data_dir,
            database_url,
        } => {
            let data_dir = default_data_dir(data_dir);
            start_log(&data_dir);
            if resolve_mode(mode) == "shared" {
                shared_worker_cmd(data_dir, database_url, interval, once)
            } else {
                worker_cmd(data_dir, database_url, interval, once)
            }
        }
        Command::Logs {
            errors,
            lines,
            follow,
            agent,
            data_dir,
        } => logs_cmd(default_data_dir(data_dir), errors, lines, follow, agent),
        Command::Connector {
            command,
            data_dir,
            database_url,
        } => connection_cmd(default_data_dir(data_dir), database_url, command),
        Command::McpServers {
            command,
            data_dir,
            database_url,
        } => mcp_cmd(default_data_dir(data_dir), database_url, command),
        Command::Tools {
            command,
            data_dir,
            database_url,
        } => tools_cmd(default_data_dir(data_dir), database_url, command),
        Command::Cutover {
            command,
            data_dir,
            database_url,
        } => cutover_cmd(default_data_dir(data_dir), database_url, command),
        Command::Migrate {
            data_dir,
            database_url,
        } => migrate_cmd(default_data_dir(data_dir), database_url),
        Command::Members {
            command,
            data_dir,
            database_url,
        } => members_cmd(default_data_dir(data_dir), database_url, command),
        Command::AgentsPointer { out } => {
            let text = korestra_mcp::agents_pointer(&korestra_mcp::tools::ToolRegistry::new());
            match out {
                Some(p) => std::fs::write(&p, &text)
                    .map(|_| format!("wrote {}", p.display()))
                    .map_err(|e| format!("write {}: {e}", p.display())),
                None => Ok(text),
            }
        }
    }
}

/// Resolve the ledger URL from flag or environment, failing closed.
///
/// `KORESTRA_DATABASE_URL` wins, then the conventional `DATABASE_URL`. The second
/// exists because that is what a `.env` written for anything else already
/// holds, and an operator who has one should not have to discover that this
/// tool wanted a differently-prefixed copy of the same value.
fn resolve_database_url(explicit: Option<String>) -> Result<String, String> {
    resolve_database_url_with(explicit, |k| korestra_domain::environment::var(k).ok())
}

/// `resolve_database_url` over any lookup. An EMPTY variable is not set — a
/// `.env` copied from `.env.example` has `KORESTRA_DATABASE_URL=` beside a filled
/// `DATABASE_URL`, and the empty one must not hide it.
fn resolve_database_url_with(
    explicit: Option<String>,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<String, String> {
    let from_env = |k: &str| lookup(k).filter(|v| !v.trim().is_empty());
    explicit
        .or_else(|| from_env("KORESTRA_DATABASE_URL"))
        .or_else(|| from_env("DATABASE_URL"))
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
        .ok_or_else(|| {
            "no collection database configured; pass --database-url, or set KORESTRA_DATABASE_URL \
             (or DATABASE_URL) — e.g. postgres://you@127.0.0.1:5432/korestra"
                .to_string()
        })
}

pub(crate) fn require_database_url(explicit: Option<String>) -> Result<String, String> {
    resolve_database_url(explicit)
}

/// Where an install keeps its evidence: `<data>/evidence` locally; in a
/// shared install, its organization's folder.
/// An
/// archive holds one evidence folder, so a shared install serving several
/// organizations is refused rather than backed up without its files.
fn evidence_root(data_dir: &std::path::Path) -> Result<PathBuf, String> {
    let shared = std::fs::read_to_string(data_dir.join("mode"))
        .map(|m| m.trim() == "shared")
        .unwrap_or(false);
    if !shared {
        return Ok(data_dir.join("evidence"));
    }
    let mut orgs: Vec<PathBuf> = std::fs::read_dir(data_dir.join("orgs"))
        .map(|d| {
            d.flatten()
                .map(|e| e.path().join("evidence"))
                .filter(|p| p.is_dir())
                .collect()
        })
        .unwrap_or_default();
    match orgs.len() {
        0 => Ok(data_dir.join("evidence")),
        1 => Ok(orgs.remove(0)),
        n => Err(format!(
            "this shared install keeps the files of {n} organizations; `korestra backup` archives \
             one evidence folder. Back up the database with pg_dump and {} with your file \
             backup instead",
            data_dir.join("orgs").display()
        )),
    }
}

/// Produce a verified backup archive.
#[cfg(test)]
mod tests {

    use super::*;

    /// A backup reads the evidence where the install keeps it: locally the
    /// data directory's, after a cutover the organization's folder; several
    /// organizations are refused rather than archived without their files.
    #[test]
    fn a_backup_reads_the_evidence_where_the_install_keeps_it() {
        let dir =
            std::env::temp_dir().join(format!("korestra-evidence-root-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(evidence_root(&dir).unwrap(), dir.join("evidence"));
        std::fs::write(dir.join("mode"), "shared").unwrap();
        let org = dir.join("orgs").join("org-a").join("evidence");
        std::fs::create_dir_all(&org).unwrap();
        assert_eq!(evidence_root(&dir).unwrap(), org);
        std::fs::create_dir_all(dir.join("orgs").join("org-b").join("evidence")).unwrap();
        let refused = evidence_root(&dir).unwrap_err();
        assert!(refused.contains("2 organizations"), "{refused}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The ledger URL resolves from the flag, then `KORESTRA_DATABASE_URL`, then
    /// the conventional `DATABASE_URL`, and the refusal names all of them.
    ///
    /// The last fallback matters in practice: a repository `.env` written for
    /// anything else already holds `DATABASE_URL`, and an operator who has one
    /// should not have to discover that this tool wanted a prefixed copy of
    /// the same value.
    #[test]
    fn the_database_url_falls_back_through_both_conventional_names() {
        // An explicit flag always wins.
        assert_eq!(
            resolve_database_url(Some("postgres://flag/x".into())).unwrap(),
            "postgres://flag/x"
        );
        // Whitespace is not a configuration.
        assert!(resolve_database_url(Some("   ".into())).is_err());
        // The refusal must name what to set AND show the shape.
        let err = resolve_database_url(Some(String::new())).unwrap_err();
        assert!(err.contains("KORESTRA_DATABASE_URL"), "{err}");
        assert!(err.contains("DATABASE_URL"), "{err}");
        assert!(err.contains("postgres://"), "{err}");
    }

    #[test]
    fn an_empty_variable_does_not_hide_the_other_one() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(name, _)| *name == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        let both = env(&[
            ("KORESTRA_DATABASE_URL", ""),
            ("DATABASE_URL", "postgres://env/x"),
        ]);
        assert_eq!(
            resolve_database_url_with(None, both).unwrap(),
            "postgres://env/x"
        );
        let prefixed = env(&[
            ("KORESTRA_DATABASE_URL", "postgres://p/x"),
            ("DATABASE_URL", "postgres://d/x"),
        ]);
        assert_eq!(
            resolve_database_url_with(None, prefixed).unwrap(),
            "postgres://p/x"
        );
        assert!(resolve_database_url_with(None, env(&[("KORESTRA_DATABASE_URL", "")])).is_err());
    }

    use clap::CommandFactory;

    #[test]
    fn cli_parses_info_and_serve() {
        Cli::command().debug_assert();
        let cli = Cli::try_parse_from(["korestra", "info"]).unwrap();
        assert!(matches!(cli.command, Command::Info { .. }));
        let cli = Cli::try_parse_from(["korestra", "serve", "--port", "9001"]).unwrap();
        match cli.command {
            Command::Serve { port, .. } => assert_eq!(port, 9001),
            _ => panic!("expected serve"),
        }
    }

    #[test]
    fn cli_rejects_unknown_command() {
        // negative case: unknown subcommand must fail parse, not silently pass
        Cli::try_parse_from(["korestra", "launch-rockets"]).unwrap_err();
    }

    #[test]
    fn info_creates_and_reports_non_null_identity() {
        let dir = std::env::temp_dir().join(format!("korestra-info-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let text = info_text(dir.clone()).unwrap();
        assert!(text.contains("tenant_id"));
        assert!(text.contains("principal_id"));
        assert_eq!(
            korestra_api::install::identity_file_mode(&dir).unwrap(),
            0o600
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
