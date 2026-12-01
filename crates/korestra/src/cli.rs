// SPDX-License-Identifier: Apache-2.0
//! `korestra` CLI (clap): `serve` starts the real secure loopback
//! launcher (identity + guards + nonce) and prints the fragment bootstrap URL.
//! Ctrl-C stops it. No placeholder server: it binds a real socket.

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use korestra_api::launch::{launch, LauncherConfig};
use std::path::PathBuf;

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
fn tools_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: ToolsCommand,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let identity = ensure_identity(&pool, &data_dir).await?;
        let tenant = *identity.tenant_id.as_uuid();
        let (only_off, how) = match command {
            ToolsCommand::List { off, how } => (off, how),
            ToolsCommand::Set { tools, on, off } => {
                if on == off {
                    return Err("say --on or --off".into());
                }
                let switches = tools.into_iter().map(|t| (t, on)).collect();
                korestra_api::tool_switches::set(
                    &pool,
                    tenant,
                    *identity.principal_id.as_uuid(),
                    &switches,
                )
                .await?;
                (false, false)
            }
        };
        let v = korestra_api::tool_switches::view(&pool, tenant).await;
        let mut out = format!(
            "{} of {} tools on\n",
            v["on"].as_u64().unwrap_or(0),
            v["total"].as_u64().unwrap_or(0)
        );
        for g in v["groups"].as_array().into_iter().flatten() {
            let tools: Vec<&serde_json::Value> = g["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|t| !only_off || t["enabled"] == false)
                .collect();
            if tools.is_empty() {
                continue;
            }
            out.push_str(&format!("\n{}\n", g["label"].as_str().unwrap_or("")));
            if let Some(note) = g["note"].as_str().filter(|n| !n.is_empty()) {
                out.push_str(&format!("  ({note})\n"));
            }
            for t in tools {
                out.push_str(&format!(
                    "  {:<4} {}{} — {}\n",
                    if t["switchable"] == false {
                        "always"
                    } else if t["enabled"] == true {
                        "on"
                    } else {
                        "off"
                    },
                    t["name"].as_str().unwrap_or(""),
                    if t["read_only"] == false {
                        " (may change things)"
                    } else {
                        ""
                    },
                    t["summary"].as_str().unwrap_or("")
                ));
                if how {
                    if let Some(h) = t["how"].as_str().filter(|h| !h.is_empty()) {
                        out.push_str(&format!("         {h}\n"));
                    }
                }
            }
        }
        Ok(out.trim_end().to_string())
    })
}

fn mcp_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: McpCommand,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let tenant = *ensure_identity(&pool, &data_dir).await?.tenant_id.as_uuid();
        let render = |v: &serde_json::Value| {
            let mut out = serde_json::to_string_pretty(&v["config"]).unwrap_or_default();
            out.push('\n');
            for s in v["servers"].as_array().into_iter().flatten() {
                out.push_str(&format!(
                    "{} ({}): {}{}\n",
                    s["name"].as_str().unwrap_or(""),
                    s["kind"].as_str().unwrap_or(""),
                    s["status"].as_str().unwrap_or(""),
                    s["error"]
                        .as_str()
                        .map(|e| format!(" — {e}"))
                        .unwrap_or_default()
                ));
                for t in s["tools"].as_array().into_iter().flatten() {
                    out.push_str(&format!(
                        "  {}{}\n",
                        t["name"].as_str().unwrap_or(""),
                        if t["read_only"] == true {
                            ""
                        } else {
                            "  (may change things)"
                        }
                    ));
                }
            }
            out
        };
        match command {
            McpCommand::List => {
                let v = korestra_api::mcp_servers::shown(&pool, tenant)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(render(&v))
            }
            McpCommand::Set { file } => {
                let text = if file.as_os_str() == "-" {
                    let mut t = String::new();
                    std::io::Read::read_to_string(&mut std::io::stdin(), &mut t)
                        .map_err(|e| e.to_string())?;
                    t
                } else {
                    std::fs::read_to_string(&file)
                        .map_err(|e| format!("{}: {e}", file.display()))?
                };
                let config: serde_json::Value =
                    serde_json::from_str(&text).map_err(|e| format!("not JSON: {e}"))?;
                let changed = korestra_api::mcp_servers::save(&pool, tenant, &config).await?;
                let v = korestra_api::mcp_servers::shown(&pool, tenant)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(format!(
                    "saved; changed or removed: {}\n(a running `korestra serve` starts them again on \
                     their next use)\n{}",
                    if changed.is_empty() {
                        "none".to_string()
                    } else {
                        changed.join(", ")
                    },
                    render(&v)
                ))
            }
            McpCommand::Test { name } => {
                let stored = korestra_api::mcp_servers::load(&pool, tenant)
                    .await
                    .map_err(|e| e.to_string())?;
                let s = stored
                    .into_iter()
                    .find(|s| s.name == name)
                    .ok_or_else(|| format!("no MCP server named {name:?}"))?;
                let entry = s.entry?;
                let live =
                    korestra_api::mcp_servers::connected(&pool, tenant, &name, &entry, true).await?;
                let mut out = format!("{name}: connected, {} tools\n", live.tools.len());
                for t in &live.tools {
                    out.push_str(&format!(
                        "  {}{}\n",
                        t.name,
                        if t.read_only == Some(true) {
                            ""
                        } else {
                            "  (may change things)"
                        }
                    ));
                }
                live.conn.close().await;
                Ok(out)
            }
        }
    })
}

/// `korestra connector …`.
fn connection_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: ConnectionCommand,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let identity = ensure_identity(&pool, &data_dir).await?;
        let tenant = *identity.tenant_id.as_uuid();
        // A sign-in renewed by `test` is kept where it came from.
        korestra_api::connections::register_pool(pool.clone());
        let render = |c: &serde_json::Value| {
            let login = &c["login"];
            let mut out = format!(
                "{} ({})\n  login: {}\n",
                c["name"].as_str().unwrap_or(""),
                c["id"].as_str().unwrap_or(""),
                if login["connected"] == true {
                    format!(
                        "connected by {}{}",
                        login["how"].as_str().unwrap_or("?"),
                        login["account"]
                            .as_str()
                            .map(|a| format!(" as {a}"))
                            .unwrap_or_default(),
                    )
                } else {
                    "not connected".to_string()
                }
            );
            for f in c["fields"].as_array().into_iter().flatten() {
                out.push_str(&format!(
                    "  {}: {}\n",
                    f["label"].as_str().unwrap_or(""),
                    match (&f["set"], f["secret"].as_bool(), f["value"].as_str()) {
                        (serde_json::Value::Bool(true), Some(false), Some(v)) => v.to_string(),
                        (serde_json::Value::Bool(true), _, _) =>
                            "set (sealed in the database)".into(),
                        _ => "not set".into(),
                    }
                ));
            }
            let sign_in = &c["sign_in"];
            if !sign_in.is_null() {
                out.push_str(&format!(
                    "  sign in: {}\n",
                    match sign_in["app_from"].as_str() {
                        Some(from) => format!("available (app from {from})"),
                        None => format!(
                            "needs an OAuth app: korestra connector app {}",
                            sign_in["platform"].as_str().unwrap_or("")
                        ),
                    }
                ));
            }
            out
        };
        match command {
            ConnectionCommand::ImportKeychain => {
                let moved = korestra_api::connections::import_from_keychain(&pool, tenant).await?;
                Ok(if moved.is_empty() {
                    "nothing to move: no token named for a connector was found in the OS keychain\n"
                        .to_string()
                } else {
                    format!(
                        "moved into the database (sealed) and removed from the keychain: {}\n",
                        moved.join(", ")
                    )
                })
            }
            ConnectionCommand::List => {
                let view = korestra_api::connectors::install_view(&pool, tenant).await?;
                let mut out: Vec<String> = view["connectors"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(render)
                    .collect();
                let apps: Vec<String> = view["apps"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|a| {
                        format!(
                            "  {}: {}",
                            a["name"].as_str().unwrap_or(""),
                            match a["in_use_from"].as_str() {
                                Some(from) => format!("from {from}"),
                                None => "none".into(),
                            }
                        )
                    })
                    .collect();
                out.push(format!("OAuth apps\n{}\n", apps.join("\n")));
                Ok(out.join("\n"))
            }
            ConnectionCommand::Set {
                connector,
                site,
                email,
                token_stdin,
                user_token_stdin,
                bot_token_stdin,
                service_account_file,
                subject,
            } => {
                let mut lines = std::io::stdin().lines();
                let mut read = |wanted: bool, what: &str| -> Result<Option<String>, String> {
                    if !wanted {
                        return Ok(None);
                    }
                    let line = lines
                        .next()
                        .ok_or(format!("expected the {what} on standard input"))?
                        .map_err(|e| e.to_string())?;
                    Ok(Some(line.trim().to_string()))
                };
                let mut values = serde_json::Map::new();
                let mut put = |name: &str, v: Option<String>| {
                    if let Some(v) = v {
                        values.insert(name.to_string(), serde_json::json!(v));
                    }
                };
                let token = read(token_stdin, "token")?;
                match connector.as_str() {
                    "github" => put("GITHUB_TOKEN", token),
                    "atlassian" => put("ATLASSIAN_TOKEN", token),
                    _ if token.is_some() => {
                        return Err(format!("{connector} has no --token-stdin"))
                    }
                    _ => {}
                }
                put("ATLASSIAN_SITE", site);
                put("ATLASSIAN_EMAIL", email);
                put(
                    "SLACK_USER_TOKEN",
                    read(user_token_stdin, "person's token")?,
                );
                put("SLACK_BOT_TOKEN", read(bot_token_stdin, "bot token")?);
                // The flags of login fields another program adds.
                let set = MATCHES
                    .get()
                    .and_then(|m| m.subcommand_matches("connector"))
                    .and_then(|m| m.subcommand_matches("set"));
                for more in korestra_api::connectors::more_logins() {
                    for flag in more.flags {
                        let wanted = set.is_some_and(|m| m.get_flag(flag.long));
                        put(flag.name, read(wanted, flag.what)?);
                    }
                }
                let google = connector.to_ascii_uppercase();
                if let Some(path) = service_account_file {
                    let key = std::fs::read_to_string(&path)
                        .map_err(|e| format!("{}: {e}", path.display()))?;
                    put(&format!("{google}_SERVICE_ACCOUNT"), Some(key));
                }
                put(&format!("{google}_SUBJECT"), subject);
                korestra_api::connections::apply_values(&pool, tenant, &connector, &values).await?;
                let view = korestra_api::connectors::install_view(&pool, tenant).await?;
                let c = view["connectors"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|c| c["id"] == connector.as_str())
                    .cloned()
                    .unwrap_or_default();
                Ok(format!(
                    "saved.\n{}\ncheck it with: korestra connector test {connector}",
                    render(&c)
                ))
            }
            ConnectionCommand::App {
                platform,
                client_id,
                client_secret_stdin,
            } => {
                let secret = if client_secret_stdin {
                    let line = std::io::stdin()
                        .lines()
                        .next()
                        .ok_or("expected the client secret on standard input")?
                        .map_err(|e| e.to_string())?;
                    Some(line.trim().to_string())
                } else {
                    None
                };
                korestra_api::connections::set_app(
                    &pool,
                    tenant,
                    &platform,
                    client_id.as_deref(),
                    secret.as_deref(),
                )
                .await?;
                Ok(format!(
                    "{platform}: OAuth app saved. Register this callback in it: \
                     http://127.0.0.1:<port>{} (Slack: http://localhost:<port>…)\n",
                    korestra_api::connector_oauth::callback_path(&platform)
                ))
            }
            ConnectionCommand::Test { connector } => {
                let t = korestra_api::connectors::test_install(tenant, &connector).await;
                Ok(format!(
                    "{connector}: {} — {}{}\n",
                    if t["ok"] == true { "ok" } else { "FAILED" },
                    t["said"].as_str().unwrap_or(""),
                    t["fix"]
                        .as_str()
                        .map(|f| format!("\n  fix: {f}"))
                        .unwrap_or_default()
                ))
            }
            ConnectionCommand::Clear { connector } => {
                korestra_api::connections::remove(&pool, tenant, &connector).await?;
                Ok(format!("{connector}: disconnected"))
            }
            ConnectionCommand::Enable { connector, project } => {
                let p = resolve_project(&pool, identity.tenant_id, &project).await?;
                korestra_api::connectors::set_enabled(
                    &pool,
                    tenant,
                    *p.as_uuid(),
                    &connector,
                    true,
                )
                .await?;
                Ok(format!("{connector}: on for {project}\n"))
            }
            ConnectionCommand::Disable { connector, project } => {
                let p = resolve_project(&pool, identity.tenant_id, &project).await?;
                korestra_api::connectors::set_enabled(
                    &pool,
                    tenant,
                    *p.as_uuid(),
                    &connector,
                    false,
                )
                .await?;
                Ok(format!(
                    "{connector}: off for {project} (its links are kept, not read)\n"
                ))
            }
        }
    })
}

/// `korestra logs`: the tail of the log file, or its problems only.
fn logs_cmd(
    data_dir: PathBuf,
    errors: bool,
    lines: usize,
    follow: bool,
    agent: bool,
) -> Result<String, String> {
    let path = if agent {
        korestra_api::logfile::agent_log_path(&data_dir)
    } else {
        korestra_api::logfile::log_path(&data_dir)
    };
    if !path.exists() {
        return Ok(format!(
            "no log yet at {} — it is written by `korestra serve` and `korestra worker`",
            path.display()
        ));
    }
    println!(
        "{}{}",
        path.display(),
        if errors { " (problems only)" } else { "" }
    );
    let shown = korestra_api::logfile::tail_path(&path, lines, errors);
    if shown.is_empty() {
        println!(
            "{}",
            if errors {
                "no problems logged"
            } else {
                "(empty)"
            }
        );
    }
    for line in &shown {
        println!("{line}");
    }
    if !follow {
        return Ok(String::new());
    }
    use std::io::{BufRead, Seek, SeekFrom};
    let file = std::fs::File::open(&path).map_err(|e| e.to_string())?;
    let mut reader = std::io::BufReader::new(file);
    reader.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                // A rotated file starts again from its beginning.
                if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0)
                    < reader.stream_position().unwrap_or(0)
                {
                    let file = std::fs::File::open(&path).map_err(|e| e.to_string())?;
                    reader = std::io::BufReader::new(file);
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            Ok(_) => {
                if !errors || korestra_api::logfile::is_problem(&line) {
                    print!("{line}");
                }
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// Pure decision logic, unit-testable without spawning anything.
fn info_text(data_dir: PathBuf) -> Result<String, String> {
    let identity = korestra_api::install::load_or_create(&data_dir).map_err(|e| e.to_string())?;
    Ok(format!(
        "korestra local install\ndata_dir: {}\ntenant_id: {}\nprincipal_id: {}",
        data_dir.display(),
        identity.tenant_id,
        identity.principal_id
    ))
}

/// The built web app the program serves, when the [`crate::App`] named one.
static WEB_ASSETS: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
/// The program's name: its checkout's directory, where its web app is built.
static PROGRAM: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
/// The parsed command line, for what another program added to it.
static MATCHES: std::sync::OnceLock<clap::ArgMatches> = std::sync::OnceLock::new();

/// Parse the command line with `app`'s commands added, and do what it says.
pub(crate) fn main(app: &crate::App) -> std::process::ExitCode {
    if let Some(dir) = &app.web_assets {
        let _ = WEB_ASSETS.set(dir.clone());
    }
    let _ = PROGRAM.set(app.program);
    let mut root = Cli::command().name(app.program).version(app.version);
    for more in &app.commands {
        root = more.augment(root);
    }
    // `connector set` reads what login fields another program adds.
    root = root.mut_subcommand("connector", |c| {
        c.mut_subcommand("set", |mut set| {
            for more in korestra_api::connectors::more_logins() {
                for flag in more.flags {
                    set = set.arg(
                        clap::Arg::new(flag.long)
                            .long(flag.long)
                            .action(clap::ArgAction::SetTrue)
                            .help(flag.help),
                    );
                }
            }
            set
        })
    });
    let matches = root.get_matches();
    let _ = MATCHES.set(matches.clone());
    let mut extra = None;
    for more in &app.commands {
        if let Some(result) = more.run(&matches) {
            extra = Some(result);
            break;
        }
    }
    let cli = match extra {
        Some(_) => None,
        None => Some(Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit())),
    };
    // Warnings to stderr (and so to `korestra.log` where it is copied); none was
    // ever kept before.
    korestra_api::logfile::install_stderr_warnings();
    // Model prices: LiteLLM's list, the saved copy or a download, wherever a
    // command prices a model.
    korestra_api::price_book::allow_downloads();
    let result = match (extra, cli) {
        (Some(result), _) => result,
        (None, Some(cli)) => run(cli),
        (None, None) => Err("nothing to do".into()),
    };
    match result {
        Ok(out) => {
            println!("{out}");
            korestra_api::logfile::finish();
            std::process::ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("{}: {err}", app.program);
            // Every line, the reason above included, reaches the terminal
            // and the log file before the process ends.
            korestra_api::logfile::finish();
            std::process::ExitCode::from(2)
        }
    }
}

/// One command of the program's own.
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
fn backup(
    data_dir: PathBuf,
    database_url: Option<String>,
    out: Option<PathBuf>,
) -> Result<String, String> {
    let database_url = require_database_url(database_url)?;
    // Default inside the private data dir: an archive holds source-derived
    // content, so it must not land somewhere world-readable.
    let out = out.unwrap_or_else(|| data_dir.join("backups"));
    let evidence_root = evidence_root(&data_dir)?;
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        std::fs::create_dir_all(&out).map_err(|e| format!("create {}: {e}", out.display()))?;
        let mut svc = korestra_storage::BackupService::new(database_url, evidence_root);
        if let Ok(key) = korestra_api::connections::secrets_key_in(&data_dir, false) {
            svc = svc.with_seal_key(key);
        }
        let m = svc.backup(&out).await.map_err(|e| e.to_string())?;
        Ok(format!(
            "backup complete\narchive: {}\nschema_version: {}\ntables: {}\nevidence_objects: {} ({} bytes)\nledger_sha256: {}\nrestore with: korestra restore --archive {} (service stopped)",
            m.archive_path.display(),
            m.schema_version,
            m.tables.len(),
            m.evidence_objects,
            m.evidence_bytes,
            m.ledger_sha256,
            m.archive_path.display(),
        ))
    })
}

/// Verify and optionally restore an archive.
fn restore(
    data_dir: PathBuf,
    database_url: Option<String>,
    archive: PathBuf,
    verify_only: bool,
    overwrite: bool,
) -> Result<String, String> {
    // Verification needs no database at all, so it runs before anything else
    // and works even when the ledger is unreachable.
    let manifest = korestra_storage::BackupService::verify(&archive).map_err(|e| e.to_string())?;
    let suppression_ok = ["project_lifecycle", "claim_tombstones"]
        .iter()
        .all(|t| manifest.tables.iter().any(|x| x == t));
    let header = format!(
        "archive verified\nschema_version: {}\ntables: {}\nevidence_objects: {}\nsuppression_tables_present: {}",
        manifest.schema_version,
        manifest.tables.len(),
        manifest.evidence_objects,
        suppression_ok,
    );
    if !suppression_ok {
        // Refuse rather than warn: restoring without these resurrects
        // deleted content.
        return Err(format!(
            "{header}\nREFUSING: this archive lacks the lifecycle/tombstone tables, so restoring \
             it would resurrect deleted content"
        ));
    }
    if verify_only {
        return Ok(format!("{header}\n(verify only; nothing was restored)"));
    }

    let database_url = require_database_url(database_url)?;
    let evidence_root = evidence_root(&data_dir)?;
    let mode = if overwrite {
        korestra_storage::RestoreMode::Overwrite
    } else {
        korestra_storage::RestoreMode::IntoEmpty
    };
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let mut svc = korestra_storage::BackupService::new(database_url, evidence_root);
        if let Ok(key) = korestra_api::connections::secrets_key_in(&data_dir, false) {
            svc = svc.with_seal_key(key);
        }
        let report = svc
            .restore(&archive, mode)
            .await
            .map_err(|e| e.to_string())?;
        Ok(format!(
            "{header}\nrestore complete\ntables_restored: {}\nevidence_objects_restored: {}\nschema_version: {}",
            report.tables_restored, report.evidence_objects_restored, report.schema_version
        ))
    })
}

/// OS startup integration.
fn service(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: ServiceCommand,
) -> Result<String, String> {
    use korestra_api::osintegration as osi;
    let manager = osi::detect();
    let home = korestra_domain::environment::var("HOME")
        .map(PathBuf::from)
        .map_err(|_| "HOME is not set; cannot locate the per-user unit directory".to_string())?;
    let database_url = resolve_database_url(database_url).ok();
    let exec = std::env::current_exe().map_err(|e| format!("current exe: {e}"))?;

    match command {
        ServiceCommand::Status => {
            let path = osi::unit_path(&manager, &home);
            let installed = path.as_deref().map(|p| p.exists()).unwrap_or(false);
            Ok(format!(
                "manager: {}\ninstalled: {installed}\nunit: {}",
                manager.label(),
                path.map(|p| p.display().to_string())
                    .unwrap_or_else(|| "n/a".into()),
            ))
        }
        ServiceCommand::Preview { port } => {
            let spec = osi::ServiceSpec {
                exec,
                data_dir,
                port,
                database_url,
                web_dist: web_dist(),
            };
            osi::unit_text(&manager, &spec)
                .ok_or_else(|| format!("no supported OS service manager: {}", manager.label()))
        }
        ServiceCommand::Install { port } => {
            let spec = osi::ServiceSpec {
                exec,
                data_dir,
                port,
                database_url,
                web_dist: web_dist(),
            };
            let report = osi::install(&manager, &home, &spec).map_err(|e| e.to_string())?;
            let state = if report.already_installed {
                "already installed (unchanged)"
            } else if report.replaced {
                "replaced existing unit"
            } else {
                "installed"
            };
            Ok(format!(
                "{state}\nmanager: {}\nunit: {}\nenv_file: {}\nactivate with:\n  {}",
                report.manager,
                report.unit_path.display(),
                report
                    .env_path
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "none (no database configured)".into()),
                report.activation_commands.join("\n  "),
            ))
        }
        ServiceCommand::Uninstall { purge_data } => {
            let report = osi::uninstall(&manager, &home, &data_dir, purge_data)
                .map_err(|e| e.to_string())?;
            Ok(format!(
                "unit_removed: {}\nenv_removed: {}\ndata_removed: {}\ndata_preserved: {}\n{}",
                report.unit_removed,
                report.env_removed,
                report.data_dir_removed,
                report
                    .data_dir_preserved
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "n/a".into()),
                report.notes.join("\n"),
            ))
        }
    }
}

/// Inspect and run durable collection jobs without starting the HTTP server.
fn jobs(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: JobsCommand,
) -> Result<String, String> {
    // Same resolution as every other command. `jobs` used to read only
    // KORESTRA_DATABASE_URL, so with a `.env` holding DATABASE_URL, `korestra jobs
    // run-once` refused to start while every other command worked.
    let database_url = resolve_database_url(database_url)?;
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = sqlx::PgPool::connect(&database_url)
            .await
            .map_err(|e| format!("database connect: {e}"))?;
        korestra_storage::ledger::run_embedded_migrations(&pool)
            .await
            .map_err(|e| format!("migrations: {e:?}"))?;
        korestra_api::connections::register_pool(pool.clone());
        let evidence_dir = data_dir.join("evidence");
        std::fs::create_dir_all(&evidence_dir).map_err(|e| e.to_string())?;
        let evidence = std::sync::Arc::new(
            korestra_storage::EvidenceStore::open(&evidence_dir).map_err(|e| format!("{e:?}"))?,
        );
        match command {
            JobsCommand::Reread { project, source } => {
                let tenant = ensure_identity(&pool, &data_dir).await?.tenant_id;
                let proj = resolve_project(&pool, tenant, &project).await?;
                let sources = korestra_storage::sources::list_sources(&pool, tenant, proj)
                    .await
                    .map_err(|e| e.to_string())?;
                let found: Vec<_> = sources
                    .iter()
                    .filter(|s| s.id.to_string() == source || s.provider == source)
                    .collect();
                let [chosen] = found.as_slice() else {
                    return Err(format!(
                        "{} source(s) match '{source}' in {project}; give the source id (korestra source list --project {project})",
                        found.len()
                    ));
                };
                let (t, p, sid) = (*tenant.as_uuid(), *proj.as_uuid(), chosen.id);
                sqlx::query(
                    "DELETE FROM source_checkpoints WHERE tenant_id = $1 AND project_id = $2 AND source_id = $3",
                )
                .bind(t)
                .bind(p)
                .bind(sid)
                .execute(&pool)
                .await
                .map_err(|e| e.to_string())?;
                let now = chrono::Utc::now();
                let queued = korestra_storage::PgJobStore::new(pool.clone())
                    .enqueue_slot(
                        tenant,
                        proj,
                        korestra_domain::SourceId::from_uuid(sid),
                        now,
                        5,
                        now,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(format!(
                    "{} ({}): saved position cleared; {}",
                    chosen.name,
                    chosen.provider,
                    if queued.is_some() {
                        "a full read is queued now (items already recorded are not duplicated)"
                    } else {
                        "a run is already queued or running; it will read from the start"
                    }
                ))
            }
            JobsCommand::List { limit } => {
                // Which project and which source a job belongs to is the first
                // thing an operator needs; a bare job id tells them nothing.
                type Row = (String, String, String, i32, Option<String>, String);
                let rows: Vec<Row> = sqlx::query_as(
                        "SELECT p.slug, s.provider, j.state, j.attempt, j.last_error, \
                                to_char(j.updated_at, 'YYYY-MM-DD HH24:MI') \
                           FROM collection_jobs j \
                           JOIN sources s ON s.tenant_id = j.tenant_id AND s.project_id = j.project_id \
                                         AND s.id = j.source_id \
                           JOIN projects p ON p.tenant_id = j.tenant_id AND p.id = j.project_id \
                          ORDER BY j.updated_at DESC LIMIT $1",
                    )
                    .bind(limit)
                    .fetch_all(&pool)
                    .await
                    .map_err(|e| e.to_string())?;
                if rows.is_empty() {
                    return Ok("no jobs recorded".to_string());
                }
                let mut out = format!(
                    "{:<24} {:<11} {:<10} {:<3} {:<16} {}\n",
                    "project", "provider", "state", "try", "updated", "last error"
                );
                for (slug, provider, state, attempt, last_error, updated) in rows {
                    out.push_str(&format!(
                        "{slug:<24} {provider:<11} {state:<10} {attempt:<3} {updated:<16} {}\n",
                        last_error
                            .map(|e| e.chars().take(90).collect::<String>())
                            .unwrap_or_default()
                    ));
                }
                Ok(out)
            }
            JobsCommand::RunOnce {
                max_jobs,
                max_catch_up,
                now: collect_now,
            } => {
                let now = chrono::Utc::now();
                if collect_now {
                    sqlx::query(
                        "UPDATE collection_schedules SET next_run_at = NOW() - INTERVAL '1 second' \
                          WHERE enabled",
                    )
                    .execute(&pool)
                    .await
                    .map_err(|e| e.to_string())?;
                }
                let enq = korestra_storage::enqueue_due_slots(&pool, now, max_catch_up, 5)
                    .await
                    .map_err(|e| e.to_string())?;
                let store = std::sync::Arc::new(korestra_storage::PgJobStore::new(pool.clone()));
                let executor = std::sync::Arc::new(korestra_api::executor::CollectionExecutor::new(
                    pool.clone(),
                    evidence,
                    std::sync::Arc::new(korestra_api::factory::RealConnectorFactory),
                ));
                let jobs =
                    korestra_storage::JobRunner::new(store, executor, "korestra-jobs-cli".into(), 300);
                let report = jobs
                    .run_due(max_jobs, chrono::Utc::now())
                    .await
                    .map_err(|e| e.to_string())?;
                let mut out = format!(
                    "schedules_scanned={} jobs_enqueued={} slots_coalesced={} processed={} succeeded={} failed={} dead={}",
                    enq.schedules_scanned,
                    enq.jobs_enqueued,
                    enq.slots_coalesced,
                    report.processed,
                    report.succeeded,
                    report.failed,
                    report.dead_lettered
                );
                // "processed=0" reads like a failure when it is usually just
                // a schedule that is not due yet. Say which.
                if report.processed == 0 {
                    let next: Option<String> = sqlx::query_scalar(
                        "SELECT to_char(min(next_run_at), 'YYYY-MM-DD HH24:MI TZ') \
                           FROM collection_schedules WHERE enabled",
                    )
                    .fetch_one(&pool)
                    .await
                    .ok()
                    .flatten();
                    out.push_str(&match next {
                        Some(n) => format!(
                            "\nnothing was due; the next scheduled collection is at {n}. \
                             Use `korestra jobs run-once --now` to collect immediately."
                        ),
                        None => "\nno enabled schedules; connect a source with `korestra source add`"
                            .to_string(),
                    });
                }
                if report.failed > 0 || report.dead_lettered > 0 {
                    out.push_str("\nsome jobs failed; `korestra jobs list` shows which source and why");
                }
                Ok(out)
            }
        }
    })
}

/// Shared CLI database setup: connect, migrate, return the pool. The CLI
/// uses the SAME domain services as the API/UI — there is no separate
/// CLI authorization path.
pub(crate) async fn cli_pool(database_url: Option<String>) -> Result<sqlx::PgPool, String> {
    let database_url = resolve_database_url(database_url)?;
    let pool = sqlx::PgPool::connect(&database_url)
        .await
        .map_err(|e| format!("database connect: {e}"))?;
    korestra_storage::ledger::run_embedded_migrations(&pool)
        .await
        .map_err(|e| format!("migrations: {e:?}"))?;
    // Connections set in Korestra (sealed in the database) reach every command's
    // connectors.
    korestra_api::connections::register_pool(pool.clone());
    Ok(pool)
}

/// Resolve a project selector (UUID or slug) to (tenant, project) within
/// the local tenant. Unknown/unauthorized selectors fail closed.
async fn resolve_project(
    pool: &sqlx::PgPool,
    tenant: korestra_domain::TenantId,
    selector: &str,
) -> Result<korestra_domain::ProjectId, String> {
    if let Ok(id) = uuid::Uuid::parse_str(selector) {
        let row: Option<(uuid::Uuid,)> =
            sqlx::query_as("SELECT id FROM projects WHERE tenant_id=$1 AND id=$2")
                .bind(*tenant.as_uuid())
                .bind(id)
                .fetch_optional(pool)
                .await
                .map_err(|e| e.to_string())?;
        return row
            .map(|(id,)| korestra_domain::ProjectId::from_uuid(id))
            .ok_or_else(|| format!("project not found in this tenant: {selector}"));
    }
    let row: Option<(uuid::Uuid,)> =
        sqlx::query_as("SELECT id FROM projects WHERE tenant_id=$1 AND slug=$2")
            .bind(*tenant.as_uuid())
            .bind(selector)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
    row.map(|(id,)| korestra_domain::ProjectId::from_uuid(id))
        .ok_or_else(|| format!("project not found in this tenant: {selector}"))
}

/// Local identity (tenant) for CLI queries.
fn cli_tenant(data_dir: &std::path::Path) -> Result<korestra_domain::TenantId, String> {
    let identity = korestra_api::install::load_or_create(data_dir).map_err(|e| e.to_string())?;
    Ok(identity.tenant_id)
}

fn ask(
    data_dir: PathBuf,
    database_url: Option<String>,
    project: String,
    question: String,
    include_pending: bool,
) -> Result<String, String> {
    let tenant = cli_tenant(&data_dir)?;
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let proj = resolve_project(&pool, tenant, &project).await?;
        let principal = korestra_domain::PrincipalId::new(); // local implicit principal identity for service calls
        let ctx = korestra_domain::RequestContext::new(tenant, principal);
        let service = korestra_storage::answer::AnswerService::new(pool);
        let mut q = korestra_storage::answer::AnswerQuery::new(ctx, proj, &question);
        q.include_pending = include_pending;
        let answer = service
            .answer(&q)
            .await
            .map_err(|e| format!("answer failed: {e}"))?;
        let mut out = String::new();
        if answer.abstained {
            out.push_str(&format!(
                "No answer: {}\n",
                answer
                    .abstention_reason
                    .as_deref()
                    .unwrap_or("no supported evidence")
            ));
        }
        for s in &answer.sentences {
            out.push_str(&format!("- {} [{}]\n", s.text, s.support_label));
            for c in &s.citations {
                // Connector ids join their parts with control characters;
                // print them with a visible separator rather than as escapes.
                let locator: String = c
                    .locator
                    .split(|ch: char| ch.is_control())
                    .filter(|p| !p.is_empty())
                    .collect::<Vec<_>>()
                    .join(" > ");
                out.push_str(&format!(
                    "    source: {locator}  ({}, claim {}, revision {})\n",
                    c.review_status, c.claim_id, c.revision_id
                ));
                if !c.quote.trim().is_empty() {
                    out.push_str(&format!("    quote:  \"{}\"\n", c.quote.trim()));
                }
            }
        }
        if let Some(r) = &answer.release_id {
            out.push_str(&format!("release: {r}\n"));
        }
        if let Some(f) = &answer.freshness_note {
            out.push_str(&format!("freshness: {f}\n"));
        }
        Ok(out)
    })
}

fn search(
    data_dir: PathBuf,
    database_url: Option<String>,
    project: String,
    query: String,
    limit: u32,
) -> Result<String, String> {
    let tenant = cli_tenant(&data_dir)?;
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let proj = resolve_project(&pool, tenant, &project).await?;
        let ctx = korestra_domain::RequestContext::new(tenant, korestra_domain::PrincipalId::new());
        let service = korestra_storage::retrieval::RetrievalService::new(pool);
        service
            .rebuild_fts(tenant, proj)
            .await
            .map_err(|e| e.to_string())?;
        let res = service
            .lexical_search(
                &ctx,
                proj,
                &query,
                korestra_domain::ReviewMode::AcceptedCurrent,
            )
            .await
            .map_err(|e| format!("search failed: {e}"))?;
        let shown = res
            .items
            .iter()
            .take(limit.max(1) as usize)
            .collect::<Vec<_>>();
        if shown.is_empty() {
            return Ok("no matching approved claims (complete result — nothing hidden)".into());
        }
        let mut out = format!("{} hit(s):\n", shown.len());
        for i in &shown {
            out.push_str(&format!(
                "- {} {} {} [review={} lifecycle={}]\n",
                i.subject, i.predicate, i.object_value, i.review_status, i.lifecycle
            ));
        }
        Ok(out)
    })
}

#[allow(clippy::too_many_arguments)]
fn context(
    data_dir: PathBuf,
    database_url: Option<String>,
    project: String,
    task: String,
    branch: String,
    commit: String,
    component: Option<String>,
    budget_chars: u32,
) -> Result<String, String> {
    let tenant = cli_tenant(&data_dir)?;
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let proj = resolve_project(&pool, tenant, &project).await?;
        let repo = korestra_storage::context::RepoRef {
            checkout_root: std::env::current_dir().map_err(|e| e.to_string())?,
            branch,
            commit,
        };
        let compiler = korestra_storage::context::ContextCompiler::new(repo);
        let req = korestra_storage::context::CompileRequest {
            context: korestra_domain::RequestContext::new(
                tenant,
                korestra_domain::PrincipalId::new(),
            ),
            project_id: proj,
            task,
            branch: compiler_repo_branch(&compiler),
            commit: compiler_repo_commit(&compiler),
            component,
            budget_chars,
        };
        let compiled = compiler
            .compile(&req)
            .map_err(|e| format!("context failed: {e}"))?;
        serde_json::to_string_pretty(&compiled).map_err(|e| e.to_string())
    })
}

/// The CLI validates against its OWN detected checkout: the branch/commit
/// arguments must match the working tree (never silently accepted).
fn compiler_repo_branch(_c: &korestra_storage::context::ContextCompiler) -> String {
    std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

fn compiler_repo_commit(_c: &korestra_storage::context::ContextCompiler) -> String {
    std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// `--mode`, else `KORESTRA_MODE`, else local.
fn resolve_mode(flag: Option<String>) -> String {
    if let Some(m) = flag {
        return m.trim().to_ascii_lowercase();
    }
    korestra_domain::environment::var("KORESTRA_MODE")
        .ok()
        .map(|m| m.trim().to_ascii_lowercase())
        .filter(|m| m == "shared" || m == "local")
        .unwrap_or_else(|| "local".to_string())
}

/// Starts the real server and runs until Ctrl-C. Returns after shutdown.
///
/// Shared-mode inputs that are secrets (`KORESTRA_OBJECT_MASTER_KEY`) come from
/// the environment, never from a flag: a flag is visible in `ps` output and in
/// the shell history of everyone on the host.
#[allow(clippy::too_many_arguments)]
fn serve(
    data_dir: PathBuf,
    port: u16,
    mode: Option<String>,
    database_url: Option<String>,
    bind: Option<String>,
    public_url: Option<String>,
    session_ttl_hours: i64,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        // Same resolution as every other command, but absence is not fatal
        // here: local mode still serves and reports the ledger as
        // unconfigured rather than refusing to start.
        let database_url = resolve_database_url(database_url).ok();
        let mode = resolve_mode(mode);
        let shared = mode == "shared";
        let config = LauncherConfig {
            data_dir,
            mode,
            port,
            database_url,
            bind: bind.or_else(|| korestra_domain::environment::var("KORESTRA_BIND").ok()),
            public_url: public_url
                .or_else(|| korestra_domain::environment::var("KORESTRA_PUBLIC_URL").ok()),
            object_master_key: korestra_domain::environment::var("KORESTRA_OBJECT_MASTER_KEY").ok(),
            session_ttl_hours,
        };
        let web_dist = web_dist();
        if shared {
            korestra_api::launch::serve_shared(config, web_dist.as_deref()).await?;
            return Ok("shutdown complete".to_string());
        }
        let launched = launch(config).await.map_err(|e| e.to_string())?;
        korestra_api::launch::serve(launched, web_dist.as_deref())
            .await
            .map_err(|e| e.to_string())?;
        Ok("shutdown complete".to_string())
    })
}

// ---------------------------------------------------------------------------
// Operator commands
// ---------------------------------------------------------------------------

/// Resolve or create the project the operator asked for.
///
/// Asking twice must not create a second project with a suffixed
/// slug — that is how an operator ends up with `my-project` and
/// `my-project-2` and no idea which one the sources hang off.
pub(crate) async fn ensure_project(
    pool: &sqlx::PgPool,
    tenant: korestra_domain::TenantId,
    slug: &str,
    name: Option<&str>,
    description: Option<&str>,
    data_dir: &std::path::Path,
) -> Result<(korestra_domain::ProjectId, bool), String> {
    if let Ok(existing) = resolve_project(pool, tenant, slug).await {
        return Ok((existing, false));
    }
    let parsed = korestra_domain::Slug::parse(slug).map_err(|e| format!("invalid slug: {e}"))?;
    let mut project = korestra_domain::Project::new(
        tenant,
        name.unwrap_or(slug).to_string(),
        parsed,
        &std::env::temp_dir().to_string_lossy(),
        vec![],
        vec![],
    )
    .map_err(|e| format!("invalid project: {e}"))?;
    // Korestra's own folder for the project.
    let folder = data_dir.join("projects").join(project.id.to_string());
    std::fs::create_dir_all(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    project.local_path = folder.display().to_string();
    project.description = description.unwrap_or_default().trim().to_string();
    let id = project.id;
    korestra_storage::PgProjectStore::new(pool.clone())
        .create_project(&project)
        .await
        .map_err(|e| format!("create project: {e}"))?;
    // It starts with every connector the install is signed in to.
    korestra_api::connectors::enable_connected(pool, *tenant.as_uuid(), *id.as_uuid()).await?;
    Ok((id, true))
}

/// Record the install identity so foreign keys that reference a principal can
/// be written. `korestra serve` does this too; a CLI-first workflow must not have
/// to start a server before it can create anything.
pub(crate) async fn ensure_identity(
    pool: &sqlx::PgPool,
    data_dir: &std::path::Path,
) -> Result<korestra_domain::RequestContext, String> {
    // The secrets key that seals connection tokens lives beside the data.
    korestra_api::connections::register_data_dir(data_dir);
    let identity = korestra_api::install::load_or_create(data_dir).map_err(|e| e.to_string())?;
    let ctx = identity.context();
    sqlx::query(
        "INSERT INTO tenants (id, name, slug, mode, region, policy_version, created_at, updated_at)
         VALUES ($1, 'Default Tenant', $2, 'local', 'local', 1, NOW(), NOW())
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(ctx.tenant_id.as_uuid())
    .bind(format!("tenant-{}", &ctx.tenant_id.to_string()[..8]))
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    sqlx::query(
        "INSERT INTO principals (tenant_id, id, identity_ref, role, status, created_at, updated_at)
         VALUES ($1, $2, $3, 'owner', 'active', NOW(), NOW())
         ON CONFLICT DO NOTHING",
    )
    .bind(ctx.tenant_id.as_uuid())
    .bind(ctx.principal_id.as_uuid())
    .bind(format!("local:{}", ctx.principal_id))
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    // The person this installation serves, for the settings layers.
    korestra_api::settings::layers().local_owner(
        pool,
        *ctx.tenant_id.as_uuid(),
        *ctx.principal_id.as_uuid(),
    );
    Ok(ctx)
}

fn agent_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: AgentCommand,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        match command {
            AgentCommand::Sources {
                project,
                remove,
                restore,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                for (sid, status) in [(remove, "removed"), (restore, "watching")] {
                    if let Some(sid) = sid {
                        let found = korestra_api::agent_sources::set_status(
                            &pool,
                            tenant,
                            id,
                            sid,
                            status,
                            *ctx.principal_id.as_uuid(),
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                        if !found {
                            return Err(format!("no watched place {sid} in this project"));
                        }
                    }
                }
                let items = korestra_api::agent_sources::list(&pool, tenant, id)
                    .await
                    .map_err(|e| e.to_string())?;
                if items.is_empty() {
                    return Ok("the agent watches no places for this project (it adds them \
                               only when the project searches everywhere)"
                        .into());
                }
                let mut out = String::new();
                for p in &items {
                    let last = p["last_checked_at"]
                        .as_str()
                        .map(|t| t.get(..10).unwrap_or(t).to_string())
                        .unwrap_or_else(|| "never".into());
                    out.push_str(&format!(
                        "{}  {:<8} {}\n    {}\n    why: {}\n    every {} day(s); last read {last}{}\n",
                        p["id"].as_str().unwrap_or(""),
                        p["status"].as_str().unwrap_or(""),
                        p["label"].as_str().unwrap_or(""),
                        p["url"].as_str().unwrap_or(""),
                        p["why"].as_str().unwrap_or(""),
                        p["check_every_days"].as_i64().unwrap_or(0),
                        match p["status_reason"].as_str().unwrap_or("") {
                            "" => String::new(),
                            r => format!("; {r}"),
                        }
                    ));
                }
                Ok(out.trim_end().to_string())
            }
            AgentCommand::Feedback {
                project,
                done,
                dismiss,
                kind,
            } => {
                let kind = kind
                    .as_deref()
                    .map(korestra_api::agent_feedback::normal_kind)
                    .transpose()?;
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                for (fid, status) in [(done, "done"), (dismiss, "dismissed")] {
                    if let Some(fid) = fid {
                        let found = korestra_api::agent_feedback::set_status(
                            &pool,
                            tenant,
                            id,
                            fid,
                            status,
                            *ctx.principal_id.as_uuid(),
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                        if !found {
                            return Err(format!("no feedback {fid} in this project"));
                        }
                    }
                }
                // Open findings come first.
                let items: Vec<serde_json::Value> =
                    korestra_api::agent_feedback::list(&pool, tenant, id)
                        .await
                        .map_err(|e| e.to_string())?
                        .into_iter()
                        .filter(|f| kind.as_deref().is_none_or(|k| f["kind"] == k))
                        .collect();
                if items.is_empty() {
                    return Ok(match kind {
                        Some(k) => format!("no {k} feedback"),
                        None => "the agent has asked for nothing".into(),
                    });
                }
                let mut out = String::new();
                for f in &items {
                    let target = f["target"].as_str().unwrap_or("");
                    out.push_str(&format!(
                        "{}  {:<9} {:<12} {}{}{}{}\n",
                        f["id"].as_str().unwrap_or(""),
                        f["status"].as_str().unwrap_or(""),
                        f["kind"].as_str().unwrap_or(""),
                        f["text"].as_str().unwrap_or("").replace('\n', "\n    "),
                        if target.is_empty() {
                            String::new()
                        } else {
                            format!(" [{target}]")
                        },
                        match f["times"].as_i64().unwrap_or(1) {
                            1 => String::new(),
                            n => format!(" ({n}×)"),
                        },
                        if f["origin"] == "chat" {
                            " (from a chat)"
                        } else {
                            ""
                        }
                    ));
                    for item in f["items"].as_array().into_iter().flatten() {
                        out.push_str(&format!(
                            "    · {}{}\n",
                            item["locator"].as_str().unwrap_or(""),
                            item["url"]
                                .as_str()
                                .map(|u| format!(" <{u}>"))
                                .unwrap_or_default()
                        ));
                    }
                }
                Ok(out)
            }
            AgentCommand::Learned {
                project,
                answering,
                collecting,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                let max = korestra_api::agent_feedback::MAX_LEARNED_CHARS;
                for text in [&answering, &collecting].into_iter().flatten() {
                    if text.trim().chars().count() > max {
                        return Err(format!("each guide is at most {max} characters"));
                    }
                }
                if answering.is_some() || collecting.is_some() {
                    korestra_api::agent_feedback::learn(
                        &pool,
                        tenant,
                        id,
                        None,
                        answering.as_deref(),
                        collecting.as_deref(),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                }
                let (a, c, at, run) = korestra_api::agent_feedback::learned(&pool, tenant, id)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(format!(
                    "how to answer (read by chat):\n{}\n\nwhat to read and keep (read by the agent):\n{}\n{}",
                    if a.is_empty() { "(nothing yet)" } else { &a },
                    if c.is_empty() { "(nothing yet)" } else { &c },
                    match (at, run) {
                        (Some(at), Some(_)) => format!("\nlast changed {at} by the agent"),
                        (Some(at), None) => format!("\nlast changed {at} by the owner"),
                        _ => String::new(),
                    }
                ))
            }
            AgentCommand::NextFile {
                project,
                role,
                file,
                note,
                remove,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                if let Some(path) = file {
                    let role = role.ok_or_else(|| {
                        "say --role evidence (the run may quote it) or --role context".to_string()
                    })?;
                    let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("file");
                    let saved = korestra_api::next_files::add_bytes(
                        &pool,
                        tenant,
                        id,
                        *ctx.principal_id.as_uuid(),
                        korestra_api::next_files::Incoming {
                            filename: name,
                            role: &role,
                            note: note.as_deref().unwrap_or(""),
                            bytes: &bytes,
                        },
                    )
                    .await?;
                    return Ok(format!(
                        "waiting for the next run: {} ({}, {})\n",
                        saved["filename"].as_str().unwrap_or(name),
                        saved["role"].as_str().unwrap_or(""),
                        saved["id"].as_str().unwrap_or("")
                    ));
                }
                if let Some(fid) = remove {
                    let gone = sqlx::query(
                        "DELETE FROM agent_next_files
                          WHERE tenant_id = $1 AND project_id = $2 AND id = $3
                            AND removed_at IS NULL",
                    )
                    .bind(tenant)
                    .bind(id)
                    .bind(fid)
                    .execute(&pool)
                    .await
                    .map_err(|e| e.to_string())?;
                    if gone.rows_affected() == 0 {
                        return Err("no such file waiting for a run".into());
                    }
                    return Ok("taken back; the next run will not see it\n".into());
                }
                korestra_api::next_files::summary(&pool, tenant, id)
                    .await
                    .map_err(|e| e.to_string())
            }
            AgentCommand::Instructions {
                project,
                always,
                next,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                let max = korestra_api::project_agent::MAX_INSTRUCTION_CHARS;
                for text in [&always, &next].into_iter().flatten() {
                    if text.trim().chars().count() > max {
                        return Err(format!("each instruction is at most {max} characters"));
                    }
                }
                if let Some(a) = &always {
                    sqlx::query(
                        "UPDATE projects SET agent_instructions_always = $3, updated_at = NOW()
                          WHERE tenant_id = $1 AND id = $2",
                    )
                    .bind(tenant)
                    .bind(id)
                    .bind(a.trim())
                    .execute(&pool)
                    .await
                    .map_err(|e| e.to_string())?;
                }
                if let Some(n) = &next {
                    sqlx::query(
                        "UPDATE projects SET agent_instructions_next = $3,
                                agent_instructions_next_at = CASE WHEN $3 = '' THEN NULL ELSE NOW() END,
                                updated_at = NOW()
                          WHERE tenant_id = $1 AND id = $2",
                    )
                    .bind(tenant)
                    .bind(id)
                    .bind(n.trim())
                    .execute(&pool)
                    .await
                    .map_err(|e| e.to_string())?;
                }
                let (a, n): (String, String) = sqlx::query_as(
                    "SELECT agent_instructions_always, agent_instructions_next FROM projects
                      WHERE tenant_id = $1 AND id = $2",
                )
                .bind(tenant)
                .bind(id)
                .fetch_one(&pool)
                .await
                .map_err(|e| e.to_string())?;
                let show = |t: &str| if t.is_empty() { "(none)".to_string() } else { t.to_string() };
                Ok(format!("every run: {}
next run only: {}
", show(&a), show(&n)))
            }
            AgentCommand::Run {
                project,
                steps,
                verify_conflicts,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                // With what the project set for itself, its model too.
                korestra_api::settings::in_local_project(&pool, *ctx.tenant_id.as_uuid(), *proj.as_uuid(), async {
                let (model, settings) = korestra_api::llm::extraction_model().await?.ok_or(
                    "no model configured: set one on the project's Settings → Model",
                )?;
                let evidence = korestra_storage::EvidenceStore::open(&data_dir.join("evidence"))
                    .map_err(|e| format!("evidence store: {e:?}"))?;
                let live = korestra_api::live::LiveConnectors::fresh(ctx.tenant_id).await;
                let mut opts = if verify_conflicts {
                    korestra_api::project_agent::RunOptions::verify_conflicts()
                } else {
                    korestra_api::project_agent::RunOptions::from_env("manual", false)
                };
                if let Some(n) = steps {
                    opts.max_steps = n.clamp(1, 500);
                }
                opts.notifier = Some(korestra_api::notify::notifier_from_env());
                eprintln!(
                    "running the {project} agent with {} (up to {} model calls; each can take a minute)",
                    settings.describe(),
                    opts.max_steps
                );
                let r = korestra_api::project_agent::run_project_agent(
                    &pool,
                    &evidence,
                    &model,
                    &settings.model,
                    Some(&live),
                    ctx,
                    *proj.as_uuid(),
                    opts,
                )
                .await
                .map_err(|e| e.to_string())?;
                let mut out = format!("{}\n", korestra_api::agent_worker::describe_run(&project, &Ok(r.clone())));
                if !r.summary.is_empty() {
                    out.push_str(&format!("summary: {}\n", r.summary));
                }
                if !r.notes.is_empty() {
                    out.push_str(&format!("notes for next run: {}\n", r.notes));
                }
                if let Some(m) = &r.memory {
                    out.push_str(&format!("memory document: {m}\n"));
                }
                out.push_str(&format!("steps: korestra agent runs --project {project}\n"));
                Ok::<String, String>(out)
                })
                .await
            }
            AgentCommand::Runs { project } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                let runs = sqlx::query(
                    "SELECT id, trigger, status, model_calls, references_stored, proposals, published,
                            set_aside, compactions, started_at, summary, input_tokens,
                            cache_read_tokens, cache_write_tokens, output_tokens,
                            cost_usd::float8 AS cost_usd
                       FROM agent_runs WHERE tenant_id = $1 AND project_id = $2
                      ORDER BY started_at DESC LIMIT 10",
                )
                .bind(tenant)
                .bind(id)
                .fetch_all(&pool)
                .await
                .map_err(|e| e.to_string())?;
                if runs.is_empty() {
                    return Ok("no agent runs yet — `korestra agent run --project <slug>`\n".into());
                }
                use sqlx::Row;
                let mut out = String::new();
                for r in &runs {
                    let at: chrono::DateTime<chrono::Utc> = r.get("started_at");
                    let usage = korestra_api::model_usage::TokenUsage {
                        calls: r.get::<i32, _>("model_calls") as u64,
                        input: r.get::<i64, _>("input_tokens") as u64,
                        cache_read: r.get::<i64, _>("cache_read_tokens") as u64,
                        cache_write: r.get::<i64, _>("cache_write_tokens") as u64,
                        cache_write_1h: 0,
                        output: r.get::<i64, _>("output_tokens") as u64,
                    };
                    let spent = korestra_api::model_usage::describe(&usage, r.get("cost_usd"));
                    out.push_str(&format!(
                        "{}  {:<8} {:<8} calls {:>3}  kept {:>3}  proposed {:>3}  published {:>3}  set aside {:>3}  compacted {}\n      tokens: {spent}\n",
                        at.format("%Y-%m-%d %H:%M"),
                        r.get::<String, _>("trigger"),
                        r.get::<String, _>("status"),
                        r.get::<i32, _>("model_calls"),
                        r.get::<i32, _>("references_stored"),
                        r.get::<i32, _>("proposals"),
                        r.get::<i32, _>("published"),
                        r.get::<i32, _>("set_aside"),
                        r.get::<i32, _>("compactions"),
                    ));
                }
                let latest: uuid::Uuid = runs[0].get("id");
                let steps = sqlx::query(
                    "SELECT n, kind, tool, detail, outcome FROM agent_steps
                      WHERE tenant_id = $1 AND project_id = $2 AND run_id = $3 ORDER BY n",
                )
                .bind(tenant)
                .bind(id)
                .bind(latest)
                .fetch_all(&pool)
                .await
                .map_err(|e| e.to_string())?;
                out.push_str("\nlatest run, step by step:\n");
                for s in steps {
                    let kind = s.get::<String, _>("kind");
                    // The model's reasoning, or what it wrote instead of a
                    // tool call: shown whole.
                    if kind == "thinking" || kind == "reply" {
                        out.push_str(&format!("{:>3}. {kind}:\n", s.get::<i32, _>("n")));
                        for line in s.get::<String, _>("detail").lines() {
                            out.push_str(&format!("       {line}\n"));
                        }
                        continue;
                    }
                    out.push_str(&format!(
                        "{:>3}. {} {} {} → {}\n",
                        s.get::<i32, _>("n"),
                        kind,
                        s.get::<String, _>("tool"),
                        s.get::<String, _>("detail").chars().take(120).collect::<String>(),
                        s.get::<String, _>("outcome").chars().take(160).collect::<String>()
                    ));
                }
                Ok(out)
            }
        }
    })
}

fn memory_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: MemoryCommand,
) -> Result<String, String> {
    let MemoryCommand::Rebuild { project, yes } = command;
    if !yes {
        return Err(format!(
            "this withdraws {project}'s current memory, closes its open review items, clears its \
             references and runs the agent afresh (history is kept; your rejections stay). Run \
             again with --yes."
        ));
    }
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
        // With what the project set for itself, its model too.
        let scope =
            korestra_api::settings::local_scope(&pool, *ctx.tenant_id.as_uuid(), *proj.as_uuid())
                .await;
        korestra_api::settings::maybe_scoped(scope, async {
            let (model, settings) = korestra_api::llm::extraction_model().await?.ok_or(
                "no model configured: set one on the project's Settings → Model. Nothing was \
                 withdrawn.",
            )?;
            let evidence = korestra_storage::EvidenceStore::open(&data_dir.join("evidence"))
                .map_err(|e| format!("evidence store: {e:?}"))?;
            let folder = data_dir.join("projects").join(proj.as_uuid().to_string());
            let started = korestra_api::rebuild::begin(&pool, ctx, *proj.as_uuid(), Some(folder))
                .await
                .map_err(|e| format!("not rebuilt: {e}"))?;
            eprintln!(
                "withdrew {} statement(s), closed {} review item(s), cleared {} reference(s); the \
             agent now reads the sources afresh with {} — model calls can take a minute each.",
                started.statements_withdrawn,
                started.proposals_closed,
                started.references_cleared,
                settings.describe()
            );
            let live = korestra_api::live::LiveConnectors::fresh(ctx.tenant_id).await;
            let mut opts = korestra_api::project_agent::RunOptions::from_env("rebuild", false);
            opts.max_steps = opts.max_steps.saturating_mul(2);
            opts.notifier = Some(korestra_api::notify::notifier_from_env());
            let r = korestra_api::rebuild::read_again(
                &pool,
                &evidence,
                &model,
                &settings.model,
                Some(&live),
                ctx,
                *proj.as_uuid(),
                started,
                opts,
            )
            .await;
            let mut out = format!("memory rebuild {}: {}\n", r.status, r.detail);
            if let Some(m) = &r.memory {
                out.push_str(&format!("memory document: {m}\n"));
            }
            Ok::<String, String>(out)
        })
        .await
    })
}

fn references_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: ReferencesCommand,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        let tenant = *ctx.tenant_id.as_uuid();
        let evidence = korestra_storage::EvidenceStore::open(&data_dir.join("evidence"))
            .map_err(|e| format!("evidence store: {e:?}"))?;
        match command {
            ReferencesCommand::Index { project } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let r = korestra_api::reference_index::index_all(
                    &pool,
                    &evidence,
                    tenant,
                    *proj.as_uuid(),
                )
                .await
                .map_err(|e| e.to_string())?;
                Ok(format!(
                    "indexed {} revision(s): {} entr{} ({} left out as possible credentials)\n",
                    r.revisions,
                    r.entries,
                    if r.entries == 1 { "y" } else { "ies" },
                    r.withheld
                ))
            }
            ReferencesCommand::Search {
                project,
                query,
                limit,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                korestra_api::reference_index::index_all(&pool, &evidence, tenant, *proj.as_uuid())
                    .await
                    .map_err(|e| e.to_string())?;
                let hits = korestra_api::reference_index::search(
                    &pool,
                    None,
                    tenant,
                    *proj.as_uuid(),
                    &query,
                    limit.clamp(1, 50),
                )
                .await
                .map_err(|e| e.to_string())?;
                if hits.is_empty() {
                    return Ok("no references match\n".into());
                }
                let mut out = String::new();
                for h in hits {
                    out.push_str(&format!(
                        "── {} {} ({})\n{}\n\n",
                        h.provider, h.source_name, h.entry_kind, h.body
                    ));
                }
                Ok(out)
            }
        }
    })
}

/// A schedule request in this machine's local time.
fn local_schedule_request(
    daily: Option<&str>,
    every: Option<i32>,
) -> korestra_api::schedule::ScheduleRequest {
    let offset = chrono::Local::now().offset().local_minus_utc() / 60;
    match daily {
        Some(at) => korestra_api::schedule::ScheduleRequest {
            mode: "daily".into(),
            every_minutes: None,
            at: Some(at.to_string()),
            utc_offset_minutes: Some(offset),
            timezone: korestra_domain::environment::var("TZ")
                .ok()
                .filter(|t| !t.trim().is_empty())
                .or_else(|| Some(korestra_api::schedule::offset_label(offset))),
        },
        None => korestra_api::schedule::ScheduleRequest {
            mode: "interval".into(),
            every_minutes: every,
            at: None,
            utc_offset_minutes: None,
            timezone: None,
        },
    }
}

/// A schedule in words, in this machine's local time.
fn describe_schedule(v: &serde_json::Value) -> String {
    let next = v["next_run_at"]
        .as_str()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "no source yet".into());
    if v["mode"] == "daily" {
        let utc = v["at_minute_utc"].as_i64().unwrap_or(0) as i32;
        let offset = chrono::Local::now().offset().local_minus_utc() / 60;
        let local = (utc + offset).rem_euclid(1440);
        format!(
            "collects once a day at {:02}:{:02} local time (set in {}; a run missed while \
             the machine was off happens as soon as it is on)\nnext collection: {next}\n",
            local / 60,
            local % 60,
            v["timezone"].as_str().unwrap_or("UTC")
        )
    } else {
        format!(
            "collects every {} minutes\nnext collection: {next}\n",
            v["every_minutes"]
        )
    }
}

/// "$0.30 in / $1.20 out / $0.006 cache read / — cache write" per million.
fn prices_text(p: &korestra_api::model_usage::ModelPrices) -> String {
    let d = |v: Option<f64>| match v {
        Some(v) if v > 0.0 && v < 0.01 => format!("${v:.4}"),
        Some(v) => format!("${v:.2}"),
        None => "—".into(),
    };
    let hour = p
        .cache_write_1h
        .map(|v| format!(" / {} one-hour cache write", d(Some(v))))
        .unwrap_or_default();
    format!(
        "{} in / {} out / {} cache read / {} cache write{hour}",
        d(p.input),
        d(p.output),
        d(p.cache_read),
        d(p.cache_write)
    )
}

fn web_fetch_cmd(url: &str, query: Option<&str>, offset: usize) -> Result<String, String> {
    use korestra_api::web_fetch::{find, window, WebFetcher, CALL_CHARS};
    // What `korestra serve --mode local` would allow.
    let fetcher = WebFetcher::from_env(false)
        .ok_or("web_fetch is off (KORESTRA_WEB_FETCH=off); nothing was fetched")?;
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let mut page = rt.block_on(fetcher.fetch(url))?;
    // A file: its text, or what a model would be shown.
    if let Some(m) = korestra_api::web_fetch::read_file(&mut page)? {
        return Ok(format!(
            "url: {}\ncontent type: {}\nname: {}\n\nno text: a {} ({} bytes) a model that takes it \
             is shown{}\n",
            page.url,
            m.media_type,
            m.name,
            m.kind.as_str(),
            m.bytes.len(),
            m.note.map(|n| format!(" ({n})")).unwrap_or_default()
        ));
    }
    let (text, withheld) =
        korestra_api::web_fetch::without_secrets(&page.text).ok_or_else(|| {
            format!(
                "{} was withheld: it looks like it holds a credential",
                page.url
            )
        })?;
    let mut out = format!(
        "url: {}\ncontent type: {}\ntitle: {}\ncharacters: {}{}{}\n",
        page.url,
        page.content_type,
        page.title,
        text.chars().count(),
        if page.truncated {
            " (only the first 5 MiB were read)"
        } else {
            ""
        },
        if withheld > 0 {
            format!("\ncredential lines withheld: {withheld}")
        } else {
            String::new()
        }
    );
    match query.filter(|q| !q.trim().is_empty()) {
        Some(q) => {
            let (parts, matched) = find(&text, q, CALL_CHARS);
            out.push_str(&format!("parts with {q:?}: {matched}\n"));
            for (at, part) in parts {
                out.push_str(&format!("\n--- at offset {at}\n{part}\n"));
            }
        }
        None => {
            let (part, more) = window(&text, offset, CALL_CHARS);
            out.push_str(&format!("\n{part}\n"));
            if let Some(n) = more {
                out.push_str(&format!("\n… more: --offset {n}\n"));
            }
            if offset == 0 && !page.links.is_empty() {
                out.push_str("\nlinks:\n");
                for (t, u) in &page.links {
                    out.push_str(&format!("- {t}: {u}\n"));
                }
            }
        }
    }
    Ok(out)
}

/// `korestra project settings`: change what the project sets for itself, then
/// say what it sets (never a secret's value).
async fn project_settings_cmd(
    pool: &sqlx::PgPool,
    tenant: uuid::Uuid,
    project: uuid::Uuid,
    set: &[String],
    unset: &[String],
    secret_stdin: &[String],
) -> Result<String, String> {
    use korestra_api::settings::{def, Scope};
    let setting = |name: &str| {
        def(name)
            .filter(|d| d.scope == Scope::Project)
            .ok_or_else(|| format!("{name} is not a project's setting (docs/configuration.md)"))
    };
    let mut changes = serde_json::Map::new();
    for pair in set {
        let (name, value) = pair
            .split_once('=')
            .ok_or_else(|| format!("--set takes NAME=VALUE, got {pair:?}"))?;
        let name = name.trim();
        if setting(name)?.secret {
            return Err(format!(
                "{name} is a secret: give it on standard input (--secret-stdin {name}), never \
                 in a flag"
            ));
        }
        changes.insert(name.to_string(), serde_json::Value::from(value));
    }
    for name in unset {
        setting(name.trim())?;
        changes.insert(name.trim().to_string(), serde_json::Value::Null);
    }
    for name in secret_stdin {
        let name = name.trim();
        if !setting(name)?.secret {
            return Err(format!("{name} is not a secret: --set {name}=VALUE"));
        }
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .map_err(|e| format!("reading {name} from stdin: {e}"))?;
        let value = line.trim_end_matches(['\r', '\n']);
        if value.is_empty() {
            return Err(format!("no line on standard input for {name}"));
        }
        changes.insert(name.to_string(), serde_json::Value::from(value));
    }
    let mut out = String::new();
    if !changes.is_empty() {
        let changed =
            korestra_api::settings::save_local_project(pool, tenant, project, &changes, None)
                .await?;
        out.push_str(&format!("changed: {}\n", changed.join(", ")));
    }
    let values = korestra_api::settings::load_project(pool, tenant, project).await?;
    let mut names: Vec<&String> = values.keys().collect();
    names.sort();
    if names.is_empty() {
        out.push_str("nothing set: every setting has its default\n");
    }
    for name in names {
        let shown = match def(name) {
            Some(d) if d.secret => "(set)".to_string(),
            _ => values[name].clone(),
        };
        out.push_str(&format!("{name} = {shown}\n"));
    }
    Ok(out)
}

fn models_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    project: Option<String>,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        // The model is a project's: its own settings answer.
        korestra_api::price_book::use_data_dir(&data_dir);
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        let id = match &project {
            Some(p) => *resolve_project(&pool, ctx.tenant_id, p).await?.as_uuid(),
            None => sqlx::query_scalar::<_, uuid::Uuid>(
                "SELECT id FROM projects WHERE tenant_id = $1 AND NOT archived
                  ORDER BY created_at LIMIT 1",
            )
            .bind(ctx.tenant_id.as_uuid())
            .fetch_optional(&pool)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("no project yet: set one up in the app, then choose its model on Settings")?,
        };
        let scope = korestra_api::settings::local_scope(&pool, *ctx.tenant_id.as_uuid(), id).await;
        korestra_api::settings::maybe_scoped(scope, models_text()).await
    })
}

async fn models_text() -> Result<String, String> {
    {
        let mut out = String::new();
        for (label, role) in [
            (
                "extraction (worker, Review, korestra distill)",
                korestra_api::llm::Role::Extraction,
            ),
            ("chat (default)", korestra_api::llm::Role::Chat),
        ] {
            match korestra_api::llm::LlmSettings::from_env(role) {
                Ok(Some(s)) => {
                    let (tokens, source) = s.context_window().await;
                    out.push_str(&format!(
                        "{label}: {} — context {tokens} tokens ({source})\n",
                        s.describe()
                    ));
                    let (p, from) = s.prices().await;
                    out.push_str(&format!(
                        "  price per million tokens: {} ({from})\n",
                        prices_text(&p)
                    ));
                    out.push_str(&format!("  web search: {}\n", s.web_search_note()));
                }
                Ok(None) => out.push_str(&format!("{label}: not configured\n")),
                Err(e) => out.push_str(&format!("{label}: invalid settings — {e}\n")),
            }
        }
        out.push_str(&match korestra_api::price_book::store().status() {
            Some(s) => format!(
                "price list (LiteLLM): {} models, {} ({})\n",
                s.models,
                match &s.origin {
                    korestra_api::price_book::Origin::Downloaded(from) =>
                        format!("downloaded from {from}"),
                    korestra_api::price_book::Origin::Saved => "the saved copy".to_string(),
                },
                s.at.format("%Y-%m-%d %H:%M UTC")
            ),
            None => "price list (LiteLLM): not loaded (KORESTRA_PRICE_LIST=off, or no network and \
                     no saved copy)\n"
                .to_string(),
        });
        let offered = korestra_api::llm::chat_models().await;
        if let Some(note) = &offered.note {
            out.push_str(&format!("\nnote: {note}\n"));
        }
        if !offered.models.is_empty() {
            out.push_str(&format!(
                "\nmodels the chat screen offers ({}):\n",
                offered.provider.unwrap_or("?")
            ));
            for m in &offered.models {
                out.push_str(&format!(
                    "  {:<48} {:<34} {:>9}  {:<22} {}\n",
                    m.id,
                    m.label.clone().unwrap_or_default(),
                    m.context_tokens
                        .map(|t| t.to_string())
                        .unwrap_or_else(|| "?".into()),
                    m.efforts.join("/"),
                    if m.prices.is_empty() {
                        String::new()
                    } else {
                        prices_text(&m.prices)
                    }
                ));
            }
        }
        Ok(out)
    }
}

fn usage_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    project: Option<String>,
    period: korestra_api::model_usage::Period,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        let only = match &project {
            Some(p) => Some(*resolve_project(&pool, ctx.tenant_id, p).await?.as_uuid()),
            None => None,
        };
        let projects: std::collections::BTreeMap<uuid::Uuid, String> = sqlx::query_as(
            "SELECT id, name FROM projects WHERE tenant_id = $1 AND ($2::uuid IS NULL OR id = $2)",
        )
        .bind(ctx.tenant_id.as_uuid())
        .bind(only)
        .fetch_all(&pool)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .collect();
        let r = korestra_api::model_usage::report(
            &pool,
            *ctx.tenant_id.as_uuid(),
            *ctx.principal_id.as_uuid(),
            &projects,
            only,
            &period,
            korestra_api::model_usage::Paging::first(50),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(usage_text(&r))
    })
}

/// The usage report as text: totals by kind, each day, then each run, chat
/// and rewrite.
fn usage_text(r: &serde_json::Value) -> String {
    let n = |v: &serde_json::Value, k: &str| v[k].as_i64().unwrap_or(0);
    let cost = |v: &serde_json::Value| match v["cost_usd"].as_f64() {
        Some(c) if c > 0.0 && c < 0.1 => format!("${c:.4}"),
        Some(c) => format!("${c:.2}"),
        None => "unknown".into(),
    };
    let line = |v: &serde_json::Value| {
        format!(
            "calls {:>4}  in {:>10}  cache read {:>10}  cache write {:>9}  out {:>9}  {:>10}",
            n(v, "model_calls"),
            n(v, "input_tokens"),
            n(v, "cache_read_tokens"),
            n(v, "cache_write_tokens"),
            n(v, "output_tokens"),
            cost(v)
        )
    };
    let zone = r["range"]["time_zone"].as_str().unwrap_or("UTC");
    let at = |k: &str| {
        r["range"][k]
            .as_str()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
    };
    let period = match (at("from"), at("to")) {
        (None, None) => "all time".to_string(),
        (Some(from), None) => format!("since {from}"),
        (None, Some(to)) => format!("until {to}"),
        (Some(from), Some(to)) => format!("{from} to {to}"),
    };
    let mut out = format!("model usage — {period}, days in {zone}\n\n");
    for (k, label) in [
        ("agent_runs", "agent runs"),
        ("chats", "your chats"),
        ("memory_rewrites", "memory rewrites"),
    ] {
        let t = &r["by_kind"][k];
        out.push_str(&format!(
            "{label:<16} {:>4}  {}
",
            n(t, "count"),
            line(t)
        ));
    }
    let t = &r["totals"];
    out.push_str(&format!(
        "{:<16} {:>4}  {}
",
        "total",
        n(t, "count"),
        line(t)
    ));
    if n(t, "unpriced") > 0 {
        out.push_str(&format!(
            "  {} of them used a model with no known price (not in the total): set              LLM_PRICE_INPUT_PER_MTOK / _OUTPUT_ / _CACHE_READ_ / _CACHE_WRITE_ (and LLM_CHAT_PRICE_*)
",
            n(t, "unpriced")
        ));
    }
    let by_day = r["by_day"].as_array().cloned().unwrap_or_default();
    if !by_day.is_empty() {
        out.push_str(&format!("\nper day ({zone}):\n"));
        for d in &by_day {
            out.push_str(&format!(
                "  {}  runs {:>4}  replies {:>4}  rewrites {:>3}  {}\n",
                d["day"].as_str().unwrap_or(""),
                n(d, "agent_runs"),
                n(d, "chat_replies"),
                n(d, "memory_rewrites"),
                line(d)
            ));
        }
    }
    let when = |v: &serde_json::Value, k: &str| {
        v[k].as_str()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_default()
    };
    let runs = r["agent_runs"].as_array().cloned().unwrap_or_default();
    if !runs.is_empty() {
        out.push_str(
            "
agent runs:
",
        );
        for v in runs.iter().take(50) {
            out.push_str(&format!(
                "  {}  {:<20} {:<8} {:<8} {:<30} {}
",
                when(v, "started_at"),
                v["project"].as_str().unwrap_or(""),
                v["trigger"].as_str().unwrap_or(""),
                v["status"].as_str().unwrap_or(""),
                v["model"].as_str().unwrap_or(""),
                line(v)
            ));
        }
    }
    let chats = r["chats"].as_array().cloned().unwrap_or_default();
    if !chats.is_empty() {
        out.push_str(
            "
your chats:
",
        );
        for v in chats.iter().take(50) {
            out.push_str(&format!(
                "  {}  {:<20} {:<40} {}
",
                when(v, "last_at"),
                v["project"].as_str().unwrap_or(""),
                v["title"]
                    .as_str()
                    .unwrap_or("")
                    .chars()
                    .take(40)
                    .collect::<String>(),
                line(v)
            ));
        }
    }
    let rewrites = r["memory_rewrites"].as_array().cloned().unwrap_or_default();
    if !rewrites.is_empty() {
        out.push_str(
            "
memory rewrites (after Submit or publication):
",
        );
        for v in rewrites.iter().take(50) {
            out.push_str(&format!(
                "  {}  {:<20} {:<30} {}
",
                when(v, "created_at"),
                v["project"].as_str().unwrap_or(""),
                v["model"].as_str().unwrap_or(""),
                line(v)
            ));
        }
    }
    out.push_str(&format!(
        "
{}
",
        korestra_api::model_usage::COST_NOTE
    ));
    out
}

fn brief_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    project: String,
    hours: Option<i64>,
    mark_read: bool,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
        let b = korestra_api::brief::build(&pool, ctx, proj, None, hours)
            .await
            .map_err(|e| e.to_string())?;
        let mut out = match b.since_kind.as_str() {
            "last_brief" => format!("since your last brief ({})\n", b.since.to_rfc3339()),
            "24h" => format!("in the last 24 hours (since {})\n", b.since.to_rfc3339()),
            _ => format!("since {}\n", b.since.to_rfc3339()),
        };
        let quiet = b.sources.is_empty()
            && b.added.is_empty()
            && b.withdrawn.is_empty()
            && b.conflicts.is_empty()
            && b.watched_not_read.is_empty()
            && b.errors.is_empty();
        if quiet {
            out.push_str("nothing changed\n");
        }
        if !b.added.is_empty() {
            out.push_str(&format!("added to memory ({}):\n", b.added_total));
            for s in &b.added {
                out.push_str(&format!("  + {}\n", s.statement));
            }
        }
        if !b.withdrawn.is_empty() {
            out.push_str(&format!("taken out of memory ({}):\n", b.withdrawn.len()));
            for s in &b.withdrawn {
                out.push_str(&format!(
                    "  - {} [{}]\n",
                    s.statement,
                    s.how.as_deref().unwrap_or("withdrawn")
                ));
            }
        }
        if !b.conflicts.is_empty() {
            out.push_str(&format!(
                "conflicts waiting for you ({}) — answer them in the Inbox:\n",
                b.conflicts.len()
            ));
            for c in &b.conflicts {
                out.push_str(&format!("  ? {}\n", c["title"].as_str().unwrap_or("")));
            }
        }
        if !b.sources.is_empty() {
            out.push_str("sources that changed:\n");
            for s in &b.sources {
                out.push_str(&format!("  {} — {} new\n", s.name, s.new_items));
            }
        }
        if !b.watched_not_read.is_empty() {
            out.push_str("watched places not read:\n");
            for w in &b.watched_not_read {
                out.push_str(&format!(
                    "  {} ({})\n",
                    w["label"].as_str().unwrap_or(""),
                    w["state"].as_str().unwrap_or("").replace('_', " ")
                ));
            }
        }
        if !b.errors.is_empty() {
            out.push_str("what went wrong:\n");
            for e in &b.errors {
                out.push_str(&format!(
                    "  {} — {}\n    what to do: {}\n",
                    e.what, e.explained.what, e.explained.fix
                ));
            }
        }
        if mark_read {
            korestra_api::brief::mark_seen(&pool, ctx, proj, b.generated_at)
                .await
                .map_err(|e| e.to_string())?;
            out.push_str("marked read: the next brief starts here\n");
        }
        Ok(out.trim_end().to_string())
    })
}

fn notifications_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    project: String,
    mark_read: bool,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
        let (unread, items) =
            korestra_api::notify::recent(&pool, *ctx.tenant_id.as_uuid(), *proj.as_uuid(), 20)
                .await
                .map_err(|e| e.to_string())?;
        let mut out = format!("{unread} unread\n");
        if items.is_empty() {
            out.push_str(
                "no notifications yet — they are recorded when a pass leaves work to review\n",
            );
        }
        for n in &items {
            out.push_str(&format!(
                "{} {} {}\n    {}\n    delivery: {}\n",
                n["created_at"].as_str().unwrap_or(""),
                if n["read_at"].is_null() {
                    "[unread]"
                } else {
                    "[read]  "
                },
                n["title"].as_str().unwrap_or(""),
                n["body"].as_str().unwrap_or(""),
                n["channels"]
                    .as_object()
                    .map(korestra_api::notify::describe_channels)
                    .unwrap_or_default()
            ));
        }
        if mark_read {
            let marked = sqlx::query(
                "UPDATE notifications SET read_at = NOW()
                  WHERE tenant_id = $1 AND project_id = $2 AND read_at IS NULL",
            )
            .bind(ctx.tenant_id.as_uuid())
            .bind(proj.as_uuid())
            .execute(&pool)
            .await
            .map_err(|e| e.to_string())?
            .rows_affected();
            out.push_str(&format!("marked {marked} as read\n"));
        }
        Ok(out)
    })
}

fn project_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: ProjectCommand,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        match command {
            ProjectCommand::Schedule {
                project,
                daily,
                every,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                if daily.is_some() || every.is_some() {
                    let req = local_schedule_request(daily.as_deref(), every);
                    let checked = korestra_api::schedule::validate(&req)?;
                    korestra_api::schedule::apply(&pool, tenant, id, &checked)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                let v = korestra_api::schedule::view(&pool, tenant, id)
                    .await
                    .map_err(|e| e.to_string())?
                    .ok_or("project not found")?;
                Ok(describe_schedule(&v))
            }
            ProjectCommand::Settings {
                project,
                set,
                unset,
                secret_stdin,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                project_settings_cmd(&pool, tenant, id, &set, &unset, &secret_stdin).await
            }
            ProjectCommand::Excludes {
                project,
                add,
                remove,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                let mut current: Vec<String> = korestra_api::excludes::Excludes::load(&pool, tenant, id)
                    .await
                    .map_err(|e| e.to_string())?
                    .entries()
                    .iter()
                    .map(|e| e.url.clone())
                    .collect();
                if !add.is_empty() || !remove.is_empty() {
                    current.retain(|u| !remove.iter().any(|r| r.trim() == u.as_str()));
                    for a in add {
                        if !current.contains(&a) {
                            current.push(a);
                        }
                    }
                    korestra_api::excludes::save(&pool, tenant, id, *ctx.principal_id.as_uuid(), &current)
                        .await?;
                }
                let list = korestra_api::excludes::Excludes::load(&pool, tenant, id)
                    .await
                    .map_err(|e| e.to_string())?;
                // What memory rests only on an excluded place goes, as in the UI.
                let mut withdrawn = Vec::new();
                if !list.is_empty() {
                    let evidence = korestra_storage::EvidenceStore::open(&data_dir.join("evidence"))
                        .map_err(|e| format!("{e:?}"))?;
                    withdrawn = korestra_api::excludes::withdraw_excluded(
                        &pool,
                        &evidence,
                        tenant,
                        id,
                        *ctx.principal_id.as_uuid(),
                        &list,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                }
                if list.is_empty() {
                    return Ok(format!("{project}: nothing is excluded\n"));
                }
                let mut out = format!("{project}: never read —\n");
                for e in list.entries() {
                    out.push_str(&format!("  {}  ({})\n", e.label, e.url));
                }
                for w in &withdrawn {
                    out.push_str(&format!(
                        "withdrawn from memory (rests only on excluded places): {}\n",
                        w["statement"].as_str().unwrap_or("")
                    ));
                }
                if !withdrawn.is_empty() {
                    out.push_str("the memory document is updated at the next run or Submit\n");
                }
                Ok(out)
            }
            ProjectCommand::SearchMode { project, mode } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let (tenant, id) = (*ctx.tenant_id.as_uuid(), *proj.as_uuid());
                if let Some(mode) = mode {
                    let mode = mode.trim().to_ascii_lowercase();
                    if mode != "links" && mode != "dynamic" {
                        return Err("mode must be `links` or `dynamic`".into());
                    }
                    sqlx::query(
                        "UPDATE projects SET search_mode = $3, updated_at = NOW()
                          WHERE tenant_id = $1 AND id = $2",
                    )
                    .bind(tenant)
                    .bind(id)
                    .bind(&mode)
                    .execute(&pool)
                    .await
                    .map_err(|e| e.to_string())?;
                }
                let mode = korestra_api::projects::search_mode(&pool, tenant, id).await;
                Ok(format!(
                    "{project}: {}\n",
                    if mode == "dynamic" {
                        "dynamic — your sources first, then anywhere your tokens can read (local mode)"
                    } else {
                        "links — only the sources you gave, and within each only what it points at"
                    }
                ))
            }

        }
    })
}

fn source_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: SourceCommand,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        match command {
            SourceCommand::Add {
                project,
                provider,
                values,
                name,
                every,
            } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let config = korestra_storage::sources::build_config(&provider, &values)
                    .map_err(|e| e.to_string())?;
                let new = korestra_storage::sources::NewSource {
                    name: name.unwrap_or_else(|| format!("{provider}: {}", values.join(", "))),
                    account: korestra_storage::sources::default_account(&provider, &values),
                    provider: provider.clone(),
                    config,
                    interval_minutes: every,
                };
                let id = korestra_storage::sources::add_source(&pool, ctx.tenant_id, proj, &new)
                    .await
                    .map_err(|e| e.to_string())?;
                korestra_storage::project_links::backfill_from_sources(&pool, ctx.tenant_id, proj)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(format!(
                    "connected {provider} to {project}\nsource id: {id}\n\
                     it will collect within one worker tick; run `korestra jobs run-once` to do it now"
                ))
            }
            SourceCommand::Resync { project, provider } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let n =
                    korestra_storage::sources::resync(&pool, ctx.tenant_id, proj, provider.as_deref())
                        .await
                        .map_err(|e| e.to_string())?;
                Ok(format!(
                    "{n} source(s) will be read in full on the next pass.\n\
                     Run it now with: korestra jobs run-once --now"
                ))
            }
            SourceCommand::SlackAuth {
                project,
                token,
                dms,
                keep_channels,
            } => {
                let as_user = match token.as_str() {
                    "user" => true,
                    "bot" => false,
                    other => return Err(format!("--token must be bot or user, not '{other}'")),
                };
                if dms && !as_user {
                    return Err("a bot token never reads direct messages; use --token user".into());
                }
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let n = korestra_storage::sources::set_slack_auth(
                    &pool,
                    ctx.tenant_id,
                    proj,
                    as_user,
                    dms,
                    !keep_channels,
                )
                .await
                .map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err(format!("{project} has no Slack source to switch"));
                }
                let creds = korestra_api::connections::resolved(ctx.tenant_id).await;
                let (var, set) = if as_user {
                    ("the person's Slack login", creds.slack_person().is_some())
                } else {
                    ("the Slack bot token", creds.slack_bot_token.is_some())
                };
                Ok(format!(
                    "{n} Slack source(s) now read with {var}{}{}; the next pass reads in full.\n\
                     {}Run it now with: korestra jobs run-once --now",
                    if as_user && dms { ", DMs included" } else { "" },
                    if as_user {
                        " (personal: never shared)"
                    } else {
                        ""
                    },
                    if set {
                        String::new()
                    } else {
                        format!(
                            "{var} is not set — add it on Connectors → Slack (or `korestra \
                             connector set slack`) first.\n"
                        )
                    }
                ))
            }
            SourceCommand::SlackDms { project, on, off } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                if on || off {
                    let n =
                        korestra_storage::sources::set_slack_dms(&pool, ctx.tenant_id, proj, on, true)
                            .await
                            .map_err(|e| e.to_string())?;
                    if n == 0 {
                        return Err(format!(
                            "{project} has no Slack source: add a Slack link first"
                        ));
                    }
                }
                let (sources, with_dms) =
                    korestra_storage::sources::slack_dms(&pool, ctx.tenant_id, proj)
                        .await
                        .map_err(|e| e.to_string())?;
                if sources == 0 {
                    return Ok(format!("{project} has no Slack source\n"));
                }
                let mut out = if with_dms == sources {
                    format!(
                        "{project}: your Slack DMs and group DMs are read, as you, beside the \
                         linked channels\n"
                    )
                } else {
                    format!("{project}: your Slack DMs and group DMs are not read\n")
                };
                if with_dms > 0
                    && korestra_api::connections::slack_person(ctx.tenant_id)
                        .await
                        .is_none()
                {
                    out.push_str(
                        "They need your own Slack sign-in: Connections → Slack (Sign in with \
                         Slack, an xoxp-… token or the browser session), or SLACK_USER_TOKEN.\n",
                    );
                }
                Ok(out)
            }
            SourceCommand::List { project } => {
                let proj = resolve_project(&pool, ctx.tenant_id, &project).await?;
                let rows = korestra_storage::sources::list_sources(&pool, ctx.tenant_id, proj)
                    .await
                    .map_err(|e| e.to_string())?;
                if rows.is_empty() {
                    return Ok("no sources connected — `korestra source add --help`".into());
                }
                let mut out =
                    String::from("provider    visibility  revisions  last success         name\n");
                for r in &rows {
                    out.push_str(&format!(
                        "{:<11} {:<11} {:<10} {:<20} {}\n",
                        r.provider,
                        r.visibility,
                        r.revisions,
                        r.last_success
                            .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                            .unwrap_or_else(|| "never".into()),
                        r.name
                    ));
                    if let Some(err) = &r.last_error {
                        out.push_str(&format!(
                            "            last error: {}\n",
                            &err[..err.len().min(160)]
                        ));
                    }
                }
                Ok(out)
            }
        }
    })
}

fn worker_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    interval: u64,
    once: bool,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let evidence = std::sync::Arc::new(
            korestra_storage::EvidenceStore::open(&data_dir.join("evidence"))
                .map_err(|e| format!("evidence store: {e:?}"))?,
        );
        let ctx = ensure_identity(&pool, &data_dir).await?;
        // The worker only runs the project agent.
        let worker = korestra_api::agent_worker::AgentWorker {
            context: ctx,
            notifier: korestra_api::notify::notifier_from_env(),
        };
        if once {
            let runs = korestra_api::agent_worker::run_due(&pool, &evidence, &worker).await;
            // Custom agents' schedules.
            for (what, r) in korestra_api::custom_agents::run_due(
                &pool,
                evidence.clone(),
                *ctx.tenant_id.as_uuid(),
            )
            .await
            {
                match r {
                    Ok(chat) => eprintln!("custom agent: {what} ran as chat {chat}"),
                    Err(e) => eprintln!("custom agent: {what}: {e}"),
                }
            }
            if runs.is_empty() {
                return Ok(
                    "no project's agent is due (korestra project schedule --project <slug>; \
                           korestra agent run --project <slug> runs one now)\n"
                        .into(),
                );
            }
            return Ok(runs
                .iter()
                .map(|(slug, r)| format!("{}\n", korestra_api::agent_worker::describe_run(slug, r)))
                .collect());
        }
        let prices = korestra_api::price_book::start(&data_dir);
        eprintln!("korestra worker: every {interval}s (Ctrl-C to stop)");
        eprintln!(
            "{}",
            korestra_api::agent_worker::AgentWorker::describe(true)
        );
        std::env::set_var("KORESTRA_WORKER_INTERVAL_SECS", interval.to_string());
        let schedules = korestra_api::custom_agents::spawn_schedule_loop(
            pool.clone(),
            evidence.clone(),
            *ctx.tenant_id.as_uuid(),
        );
        let handle = korestra_api::agent_worker::spawn_agent_loop(pool.clone(), evidence, worker);
        tokio::signal::ctrl_c().await.map_err(|e| e.to_string())?;
        handle.abort();
        schedules.abort();
        prices.abort();
        Ok("worker stopped".to_string())
    })
}

/// `korestra worker --mode shared`: every organization's scheduled agent runs,
/// without serving HTTP.
fn shared_worker_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    interval: u64,
    once: bool,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let config = LauncherConfig {
            data_dir: data_dir.clone(),
            mode: "shared".into(),
            port: 0,
            database_url: resolve_database_url(database_url).ok(),
            bind: None,
            public_url: korestra_domain::environment::var("KORESTRA_PUBLIC_URL").ok(),
            object_master_key: korestra_domain::environment::var("KORESTRA_OBJECT_MASTER_KEY").ok(),
            session_ttl_hours: 12,
        };
        let platform = korestra_api::launch::open_shared(&config).await?;
        if once {
            let runs = korestra_api::agent_worker::run_due_platform(&platform).await;
            for (what, r) in korestra_api::custom_agents::run_due_platform(&platform).await {
                match r {
                    Ok(chat) => eprintln!("custom agent: {what} ran as chat {chat}"),
                    Err(e) => eprintln!("custom agent: {what}: {e}"),
                }
            }
            platform.close().await;
            if runs.is_empty() {
                return Ok("no project's agent is due in any organization\n".into());
            }
            return Ok(runs
                .iter()
                .map(|(slug, r)| format!("{}\n", korestra_api::agent_worker::describe_run(slug, r)))
                .collect());
        }
        let prices = korestra_api::price_book::start(&data_dir);
        eprintln!(
            "korestra worker (shared): every {interval}s, every organization (Ctrl-C to stop)"
        );
        std::env::set_var("KORESTRA_WORKER_INTERVAL_SECS", interval.to_string());
        let handle = korestra_api::agent_worker::spawn_platform_loop(platform.clone());
        tokio::signal::ctrl_c().await.map_err(|e| e.to_string())?;
        handle.abort();
        prices.abort();
        platform.close().await;
        Ok("worker stopped".to_string())
    })
}

fn cutover_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: CutoverCommand,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let url = require_database_url(database_url.clone())?;
    rt.block_on(async move {
        let pool = cli_pool(Some(url.clone())).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        // The key the install sealed its values with lives beside the data.
        korestra_api::connections::register_data_dir(&data_dir);
        let cutover = korestra_api::cutover::Cutover::new(pool.clone(), data_dir.clone(), url)
            .program(PROGRAM.get().copied().unwrap_or("korestra"));
        // Only the machine's own variables: a project's or a person's settings
        // are stored, and move with the install.
        let env: std::collections::BTreeMap<String, String> = korestra_domain::environment::vars()
            .into_iter()
            .filter(|(name, _)| {
                korestra_api::settings::def(name)
                    .is_some_and(|d| d.scope == korestra_api::settings::Scope::Platform)
            })
            .collect();
        match command {
            CutoverCommand::Plan { no_carry } => {
                Ok(cutover.plan(ctx.tenant_id, &env, !no_carry).await?.report())
            }
            CutoverCommand::Run {
                owner_email,
                password_stdin,
                org_name,
                share,
                share_all,
                no_carry,
            } => {
                let password = if password_stdin {
                    let mut line = String::new();
                    std::io::stdin()
                        .read_line(&mut line)
                        .map_err(|e| format!("reading the password from stdin: {e}"))?;
                    Some(line.trim_end_matches(['\r', '\n']).to_string()).filter(|p| !p.is_empty())
                } else {
                    None
                };
                let report = cutover
                    .run(
                        ctx.tenant_id,
                        ctx.principal_id,
                        korestra_api::cutover::RunRequest {
                            owner: korestra_api::cutover::Owner {
                                email: owner_email,
                                password,
                                signs_in: None,
                            },
                            org_name,
                            share,
                            share_all,
                            carry: !no_carry,
                            env,
                        },
                    )
                    .await?;
                Ok(report.next_steps())
            }
            CutoverCommand::Rollback { run } => cutover.rollback(ctx.tenant_id, run).await,
        }
    })
}

fn migrate_cmd(data_dir: PathBuf, database_url: Option<String>) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        // `cli_pool` applies migrations; this command exists to make that an
        // explicit, named operator action rather than a side effect.
        let pool = cli_pool(database_url).await?;
        let _ = ensure_identity(&pool, &data_dir).await;
        let versions = korestra_storage::ledger::schema_versions(&pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(format!(
            "schema: {}",
            korestra_storage::ledger::describe_versions(&versions)
        ))
    })
}

fn members_cmd(
    data_dir: PathBuf,
    database_url: Option<String>,
    command: MembersCommand,
) -> Result<String, String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let pool = cli_pool(database_url).await?;
        let ctx = ensure_identity(&pool, &data_dir).await?;
        let members = korestra_storage::PgMembershipStore::new(pool.clone());
        // Shared-mode commands need the shared tenant, which is the one the
        // cutover marked. Falling back to the local tenant would quietly
        // administer the wrong organization.
        let tenant = members.shared_tenant().await.unwrap_or(ctx.tenant_id);
        match command {
            MembersCommand::List => {
                let rows = sqlx::query_as::<_, (uuid::Uuid, String, String, Option<String>)>(
                    "SELECT m.principal_id, m.role, m.status, p.email
                       FROM memberships m
                       JOIN principals p ON p.tenant_id = m.tenant_id AND p.id = m.principal_id
                      WHERE m.tenant_id = $1 ORDER BY m.role, p.email",
                )
                .bind(tenant.as_uuid())
                .fetch_all(&pool)
                .await
                .map_err(|e| e.to_string())?;
                if rows.is_empty() {
                    return Ok("no members yet — `korestra members invite --email …`".into());
                }
                let mut out =
                    String::from("role     status          email                     principal\n");
                for (id, role, status, email) in rows {
                    out.push_str(&format!(
                        "{role:<8} {status:<15} {:<25} {id}\n",
                        email.unwrap_or_default()
                    ));
                }
                Ok(out)
            }
            MembersCommand::Grant {
                project,
                principal,
                role,
            } => {
                let proj = resolve_project(&pool, tenant, &project).await?;
                let role = korestra_domain::authz::ProjectRole::parse(&role)
                    .ok_or("role must be project_admin, reviewer, contributor or reader")?;
                members
                    .grant_project_role(
                        tenant,
                        proj,
                        korestra_domain::PrincipalId::from_uuid(principal),
                        role,
                        Some(ctx.principal_id),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(format!("granted {} on {project}", role.as_str()))
            }
            MembersCommand::Deprovision { principal } => {
                let killed = members
                    .deprovision(tenant, korestra_domain::PrincipalId::from_uuid(principal))
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(format!(
                    "deprovisioned {principal}; {killed} live session(s) revoked"
                ))
            }
            MembersCommand::ServiceIdentity {
                name,
                purpose,
                source_kind,
            } => {
                let purpose = korestra_domain::authz::ServicePurpose::parse(&purpose)
                    .ok_or("purpose must be collect or worker")?;
                if purpose == korestra_domain::authz::ServicePurpose::Collect
                    && source_kind.as_deref().unwrap_or("").is_empty()
                {
                    return Err("a collector identity must name --source-kind".into());
                }
                let (token, id) = members
                    .create_service_identity(
                        tenant,
                        &name,
                        purpose,
                        source_kind.as_deref().unwrap_or(""),
                        Some(ctx.principal_id),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(format!(
                    "created service identity {name}\nid:    {id}\ntoken: {token}\n\n\
                     This token is shown ONCE; the ledger stores only its hash. \
                     Put it in your secret manager now."
                ))
            }
        }
    })
}

/// The built web UI, wherever it is (`korestra_api::launch::locate_web_dist`).
fn web_dist() -> Option<PathBuf> {
    if let Some(dir) = WEB_ASSETS.get() {
        return Some(dir.clone());
    }
    korestra_api::launch::locate_web_app(
        korestra_domain::environment::var_os("KORESTRA_WEB_DIST").map(PathBuf::from),
        &std::env::current_dir().unwrap_or_default(),
        std::env::current_exe().ok().as_deref(),
        PROGRAM.get().copied().unwrap_or("korestra"),
    )
}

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
