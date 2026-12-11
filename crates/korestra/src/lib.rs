// SPDX-License-Identifier: Apache-2.0
//! Korestra as a library: the whole program, and the parts another program
//! may supply when it embeds it.
//!
//! The program `korestra` is [`App`] with its defaults:
//!
//! ```no_run
//! fn main() -> std::process::ExitCode {
//!     korestra::App::new().run()
//! }
//! ```
//!
//! Every part has a default for one project, used by one person without
//! sign-in or by a team with accounts. A program that embeds Korestra names
//! the parts it supplies instead: who is asking and what they may do, which
//! projects exist, how people sign in, where a setting's value comes from,
//! where a command runs, which organizations the worker serves, more routes,
//! the middleware around them, and more commands.
//!
//! The internal crates are re-exported under one name ([`api`], [`domain`],
//! [`storage`], …), so a program that embeds Korestra depends on this crate
//! alone.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

pub use korestra_api as api;
pub use korestra_attachments as attachments;
pub use korestra_connector_confluence as connector_confluence;
pub use korestra_connector_github as connector_github;
pub use korestra_connector_google as connector_google;
pub use korestra_connector_http as connector_http;
pub use korestra_connector_jira as connector_jira;
pub use korestra_connector_slack as connector_slack;
pub use korestra_connectors as connectors;
pub use korestra_domain as domain;
pub use korestra_exec as exec;
pub use korestra_mcp as mcp;
pub use korestra_mcp_client as mcp_client;
pub use korestra_model as model;
pub use korestra_storage as storage;

pub use korestra_api::exec_place::ExecutionPlace;
pub use korestra_api::parts::{
    AccessPolicy, CallerResolver, Mode, Parts, ProjectDirectory, SignInMethod, Tenants,
};
pub use korestra_api::platform::ServerParts;
pub use korestra_api::route_actions::{Declared, RouteAction};
pub use korestra_api::settings::SettingsLayers;
pub use korestra_api::AppState;

mod cli;

/// This crate's version: what a program that embeds it was built with.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// What another program's commands ([`Commands`]) run with, found as this
/// program's own commands find it.
pub mod command {
    use std::path::{Path, PathBuf};

    /// The data directory: `explicit`, else `KORESTRA_DATA`, else the default.
    pub fn data_dir(explicit: Option<PathBuf>) -> PathBuf {
        crate::cli::default_data_dir(explicit)
    }

    /// The database's address: `explicit`, else the environment's.
    pub fn database_url(explicit: Option<String>) -> Result<String, String> {
        crate::cli::require_database_url(explicit)
    }

    /// A connection pool to the database.
    pub async fn pool(database_url: Option<String>) -> Result<sqlx::PgPool, String> {
        crate::cli::cli_pool(database_url).await
    }

    /// The project of `slug` in `tenant`: its id, and whether it was made
    /// now (with its folder under `data_dir`).
    pub async fn ensure_project(
        pool: &sqlx::PgPool,
        tenant: korestra_domain::TenantId,
        slug: &str,
        name: Option<&str>,
        description: Option<&str>,
        data_dir: &Path,
    ) -> Result<(korestra_domain::ProjectId, bool), String> {
        crate::cli::ensure_project(pool, tenant, slug, name, description, data_dir).await
    }

    /// The installation's identity in `data_dir`, made on first use.
    pub async fn identity(
        pool: &sqlx::PgPool,
        data_dir: &Path,
    ) -> Result<korestra_domain::RequestContext, String> {
        crate::cli::ensure_identity(pool, data_dir).await
    }
}

/// More command-line commands, beside the program's own.
pub trait Commands: Send + Sync {
    /// Add the commands to the program's command line.
    fn augment(&self, root: clap::Command) -> clap::Command;
    /// Run the command `matches` names when it is one of these; `None` when
    /// it is not.
    fn run(&self, matches: &clap::ArgMatches) -> Option<Result<String, String>>;
}

/// The application: its parts, and [`App::run`] to parse the command line
/// and do what it says.
pub struct App {
    program: &'static str,
    version: &'static str,
    parts: Parts,
    server: ServerParts,
    settings: fn(Mode) -> Arc<dyn SettingsLayers>,
    place: Arc<dyn ExecutionPlace>,
    commands: Vec<Arc<dyn Commands>>,
    web_assets: Option<PathBuf>,
    providers: Vec<(&'static str, korestra_api::llm::MakeEndpoint)>,
    turn_sources: Option<korestra_api::chat::TurnSources>,
    agent_reads: Option<Arc<dyn korestra_api::project_agent::AgentReads>>,
    carry: Option<Arc<dyn korestra_api::cutover::CarryMore>>,
    schema_sets: Vec<korestra_storage::ledger::SchemaSet>,
    logins: Vec<korestra_api::connectors::MoreLogin>,
    agent_values: Option<Arc<dyn korestra_api::custom_agents::AgentValues>>,
    turn_mcp: Option<Arc<dyn korestra_api::mcp_servers::TurnMcpProvider>>,
    turn_variables: Option<Arc<dyn korestra_api::variables::TurnVariablesProvider>>,
    chat_others: Option<&'static str>,
    before_work: Vec<korestra_api::hardening::BeforeWork>,
    removal: Vec<korestra_storage::membership::RemovalStep>,
    rollback: Vec<korestra_storage::cutover::RollbackStep>,
    prompt_lines: Vec<korestra_model::PromptLine>,
    tool_words: Vec<korestra_api::tool_catalog::ToolWords>,
    texts: Vec<(&'static str, &'static str)>,
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl App {
    /// The program `korestra`: one project, used without sign-in or by a team
    /// with accounts and password sign-in; commands run on this machine.
    pub fn new() -> Self {
        App {
            program: "korestra",
            version: env!("CARGO_PKG_VERSION"),
            parts: Parts::standard(),
            server: ServerParts::standard(),
            settings: korestra_api::settings::StoredLayers::for_mode,
            place: Arc::new(korestra_api::exec_place::ThisMachine),
            commands: Vec::new(),
            web_assets: None,
            providers: Vec::new(),
            turn_sources: None,
            agent_reads: None,
            carry: None,
            schema_sets: Vec::new(),
            logins: Vec::new(),
            agent_values: None,
            turn_mcp: None,
            turn_variables: None,
            chat_others: None,
            before_work: Vec::new(),
            removal: Vec::new(),
            rollback: Vec::new(),
            prompt_lines: Vec::new(),
            tool_words: Vec::new(),
            texts: Vec::new(),
        }
    }

    /// The name and version the command line shows and errors start with.
    /// The name is also the directory of the program's checkout: its built
    /// web app is looked for in `<name>/apps/web/dist` too.
    pub fn name(mut self, program: &'static str, version: &'static str) -> Self {
        self.program = program;
        self.version = version;
        self
    }

    /// Who is asking, for a request that carries no resolved caller.
    pub fn caller_resolver(mut self, resolver: Arc<dyn CallerResolver>) -> Self {
        self.parts.callers = Some(resolver.clone());
        self.server.state.callers = Some(resolver);
        self
    }

    /// May they do it: asked before a handler runs and again before what it
    /// delivers.
    pub fn access_policy(mut self, policy: Arc<dyn AccessPolicy>) -> Self {
        self.parts.policy = Some(policy.clone());
        self.server.state.policy = Some(policy);
        self
    }

    /// Which projects exist and who belongs to each, with its own routes.
    pub fn project_directory(mut self, directory: Arc<dyn ProjectDirectory>) -> Self {
        self.parts.directory = Some(directory.clone());
        self.server.state.directory = Some(directory);
        self
    }

    /// One more way to sign in, beside a password.
    pub fn sign_in_method(mut self, method: Arc<dyn SignInMethod>) -> Self {
        self.server.sign_in.push(method);
        self
    }

    /// Where a setting's value comes from, for a process serving in each way.
    pub fn settings_source(mut self, layers: fn(Mode) -> Arc<dyn SettingsLayers>) -> Self {
        self.settings = layers;
        self
    }

    /// Where a command, an MCP server that runs a command, or a web read runs.
    pub fn execution_place(mut self, place: Arc<dyn ExecutionPlace>) -> Self {
        self.place = place;
        self
    }

    /// Where a new account of a signed-in server starts
    /// ([`api::platform::Placement`]).
    pub fn placement(mut self, placement: Arc<dyn korestra_api::platform::Placement>) -> Self {
        self.server.placement = Some(placement);
        self
    }

    /// Which organizations the worker of a signed-in server runs for.
    pub fn tenants(mut self, tenants: Arc<dyn Tenants>) -> Self {
        self.server.tenants = Some(tenants);
        self
    }

    /// More routes of a project's or the organization's, with what each
    /// needs of its caller. A route that is in no table is refused.
    pub fn routes(
        mut self,
        routes: fn(Mode) -> axum::Router<AppState>,
        declared: &'static [RouteAction],
    ) -> Self {
        self.parts.routes.push(routes);
        self.parts.declared.push(declared);
        self.server.state.routes.push(routes);
        self.server.state.declared.push(declared);
        self
    }

    /// Routes of callers that carry their own credential, with their own
    /// state, under `path`, beside the loopback server's session and route
    /// checks.
    pub fn services(
        mut self,
        services: fn(&AppState) -> Option<axum::Router>,
        path: &'static str,
    ) -> Self {
        self.parts.services.push(services);
        self.parts.service_paths.push(path);
        self.server.state.services.push(services);
        self.server.state.service_paths.push(path);
        self
    }

    /// More routes of a signed-in server as a whole, each applying its own
    /// state.
    pub fn server_routes(mut self, routes: fn(korestra_api::platform::P) -> axum::Router) -> Self {
        self.server.routes.push(routes);
        self
    }

    /// An addition to one of the crate's own routes: fields of its request
    /// read first, fields added to its answer ([`api::extend`]).
    pub fn extend_route(mut self, extension: korestra_api::extend::RouteExtension) -> Self {
        self.parts.extend.push(extension);
        self.server.state.extend.push(extension);
        self
    }

    /// Middleware around every route the program serves.
    pub fn around(mut self, layer: fn(axum::Router) -> axum::Router) -> Self {
        self.parts.around.push(layer);
        self.server.state.around.push(layer);
        self
    }

    /// The parts of the project and organization routes, whole.
    pub fn parts(mut self, parts: Parts) -> Self {
        self.server.state = parts.clone();
        self.parts = parts;
        self
    }

    /// The parts of a signed-in server, whole.
    pub fn server_parts(mut self, server: ServerParts) -> Self {
        self.parts = server.state.clone();
        self.server = server;
        self
    }

    /// More command-line commands.
    pub fn commands(mut self, commands: Arc<dyn Commands>) -> Self {
        self.commands.push(commands);
        self
    }

    /// The built web app to serve, instead of the one found beside the
    /// program.
    pub fn web_assets(mut self, dir: PathBuf) -> Self {
        self.web_assets = Some(dir);
        self
    }

    /// One more value of `LLM_PROVIDER` (and `LLM_CHAT_PROVIDER`): `name`
    /// asks `make` for its endpoint ([`api::llm::ModelEndpoint`]).
    pub fn model_provider(
        mut self,
        name: &'static str,
        make: korestra_api::llm::MakeEndpoint,
    ) -> Self {
        self.providers.push((name, make));
        self
    }

    /// The sources each chat turn reads beyond the project's links
    /// ([`api::chat::TurnSources`]).
    pub fn turn_sources(mut self, more: korestra_api::chat::TurnSources) -> Self {
        self.turn_sources = Some(more);
        self
    }

    /// What the project agent reads behind the project's own logins, where
    /// people sign in ([`api::project_agent::AgentReads`]).
    pub fn agent_reads(mut self, reads: Arc<dyn korestra_api::project_agent::AgentReads>) -> Self {
        self.agent_reads = Some(reads);
        self
    }

    /// More schema, applied after Korestra's own and tracked in its own table
    /// ([`storage::ledger::SchemaSet`]).
    pub fn schema_set(mut self, set: korestra_storage::ledger::SchemaSet) -> Self {
        self.schema_sets.push(set);
        self
    }

    /// What moving an installation into team use carries beside the
    /// installation's own settings ([`api::cutover::CarryMore`]).
    pub fn carry(mut self, more: Arc<dyn korestra_api::cutover::CarryMore>) -> Self {
        self.carry = Some(more);
        self
    }

    /// More login fields of a connector ([`api::connectors::MoreLogin`]).
    pub fn login_fields(mut self, more: korestra_api::connectors::MoreLogin) -> Self {
        self.logins.push(more);
        self
    }

    /// Where a person's values for agents' variables come from
    /// ([`api::custom_agents::AgentValues`]).
    pub fn agent_values(
        mut self,
        values: Arc<dyn korestra_api::custom_agents::AgentValues>,
    ) -> Self {
        self.agent_values = Some(values);
        self
    }

    /// Which MCP servers a chat or custom-agent turn connects
    /// ([`api::mcp_servers::TurnMcpProvider`]).
    pub fn turn_mcp(
        mut self,
        provider: Arc<dyn korestra_api::mcp_servers::TurnMcpProvider>,
    ) -> Self {
        self.turn_mcp = Some(provider);
        self
    }

    /// Additional command variables supplied for one caller's turn
    /// ([`api::variables::TurnVariablesProvider`]).
    pub fn turn_variables(
        mut self,
        provider: Arc<dyn korestra_api::variables::TurnVariablesProvider>,
    ) -> Self {
        self.turn_variables = Some(provider);
        self
    }

    /// Who besides its owner may read or ask in a chat, as SQL
    /// ([`storage::chat::set_others_mode`]).
    pub fn chat_others(mut self, sql: &'static str) -> Self {
        self.chat_others = Some(sql);
        self
    }

    /// A check made before model work starts ([`api::hardening::BeforeWork`]).
    pub fn before_work(mut self, check: korestra_api::hardening::BeforeWork) -> Self {
        self.before_work.push(check);
        self
    }

    /// One more step of removing a member ([`storage::membership::RemovalStep`]).
    pub fn removal_step(mut self, step: korestra_storage::membership::RemovalStep) -> Self {
        self.removal.push(step);
        self
    }

    /// One more step of rolling a move into team use back
    /// ([`storage::cutover::RollbackStep`]).
    pub fn rollback_step(mut self, step: korestra_storage::cutover::RollbackStep) -> Self {
        self.rollback.push(step);
        self
    }

    /// Lines added to the model's prompts, each right after the line of its
    /// prompt that it names ([`korestra_model::PromptLine`]): what the
    /// model should know about the parts this program supplies.
    pub fn prompt_lines(mut self, lines: &[korestra_model::PromptLine]) -> Self {
        self.prompt_lines.extend_from_slice(lines);
        self
    }

    /// Words added to tools' cards and to the guide the model reads
    /// ([`korestra_api::tool_catalog::ToolWords`]).
    pub fn tool_words(mut self, words: &[korestra_api::tool_catalog::ToolWords]) -> Self {
        self.tool_words.extend_from_slice(words);
        self
    }

    /// Other words for texts the program shows or gives the model, by key
    /// ([`korestra_api::texts`]): where they name a place on this program's
    /// screens.
    pub fn texts(mut self, texts: &[(&'static str, &'static str)]) -> Self {
        self.texts.extend_from_slice(texts);
        self
    }

    /// Put the parts in force for this process: what [`App::run`] does
    /// first, and what a program that serves without the command line calls
    /// before it builds a server.
    pub fn install(&self) {
        korestra_api::set_program(self.program);
        korestra_api::parts::install(self.parts.clone());
        korestra_api::platform::install_server_parts(self.server.clone());
        korestra_api::settings::choose(self.settings);
        korestra_api::settings::serve_as(Mode::Local);
        korestra_api::exec_place::install(self.place.clone());
        for (name, make) in &self.providers {
            korestra_api::llm::add_provider(name, *make);
        }
        if let Some(more) = self.turn_sources {
            korestra_api::chat::add_turn_sources(more);
        }
        if let Some(reads) = &self.agent_reads {
            korestra_api::project_agent::set_agent_reads(reads.clone());
        }
        if let Some(more) = &self.carry {
            korestra_api::cutover::install_carry(more.clone());
        }
        for set in &self.schema_sets {
            korestra_storage::ledger::add_schema_set(*set);
        }
        for more in &self.logins {
            korestra_api::connectors::add_login(*more);
        }
        if let Some(values) = &self.agent_values {
            korestra_api::custom_agents::set_agent_values(values.clone());
        }
        if let Some(mcp) = &self.turn_mcp {
            korestra_api::mcp_servers::set_turn_mcp(mcp.clone());
        }
        if let Some(vars) = &self.turn_variables {
            korestra_api::variables::set_turn_variables(vars.clone());
        }
        if let Some(sql) = self.chat_others {
            korestra_storage::chat::set_others_mode(sql);
        }
        for check in &self.before_work {
            korestra_api::hardening::add_before_work(*check);
        }
        for step in &self.removal {
            korestra_storage::membership::add_removal_step(*step);
        }
        for step in &self.rollback {
            korestra_storage::cutover::add_rollback_step(*step);
        }
        korestra_model::add_prompt_lines(&self.prompt_lines);
        korestra_api::tool_catalog::add_words(&self.tool_words);
        korestra_api::texts::add_texts(&self.texts);
    }

    /// Parse the command line and do what it says.
    pub fn run(self) -> ExitCode {
        self.install();
        cli::main(&self)
    }
}
