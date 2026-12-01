// SPDX-License-Identifier: Apache-2.0
//! Where work that touches a machine runs: a command, an MCP server that
//! runs a command, a web read, a connector's reads.
//!
//! By default all of it is done on the machine the program runs on, under
//! the guards of the way it serves: without sign-in commands run here; where
//! people sign in no command runs on the server. A program that sends work
//! to another place supplies an [`ExecutionPlace`] ([`install`]); what that
//! place is and how it is reached stay its own ([`Remote`]).

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use korestra_exec::exec::{CommandOutput, CommandSpec};
use korestra_exec::web::RawPage;
use korestra_mcp_client::{ToolInfo, ToolResult};

use crate::caller::ApiError;

/// The work and whose it is.
#[derive(Clone)]
pub struct ExecCtx {
    pub pool: PgPool,
    pub tenant: Uuid,
    pub project: Uuid,
    /// The person whose turn it is, if any.
    pub person: Option<Uuid>,
    /// Whether people sign in to this installation.
    pub shared: bool,
}

/// What kind of work is placed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Work {
    /// A command an agent or a chat runs.
    Command,
    /// A web page read for a chat or a run.
    Web,
    /// An MCP server that runs a command.
    McpServer,
}

/// Work done at a place other than this machine.
#[async_trait]
pub trait Remote: Send + Sync {
    /// A few words for a screen: where it runs.
    fn label(&self) -> String;
    /// A sentence for the model: where its commands run.
    fn describe(&self) -> String;
    async fn run_command(&self, spec: &CommandSpec) -> Result<CommandOutput, String>;
    async fn web_get(&self, url: &str, allow_private: bool) -> Result<RawPage, String>;
    /// The tools of the MCP server `entry`, started there under `key`.
    async fn mcp_tools(&self, key: &str, entry: &Value) -> Result<Vec<ToolInfo>, String>;
    async fn mcp_call(
        &self,
        key: &str,
        entry: &Value,
        tool: &str,
        arguments: Value,
    ) -> Result<ToolResult, String>;
    /// How long an MCP server there may take to start and list its tools.
    fn start_timeout(&self) -> Duration;
    /// Whether `error` means nobody there could be asked at all, rather than
    /// that the work failed there.
    fn unreachable(&self, error: &str) -> bool;
    /// What tells this place from others like it, where work keeps something
    /// per place (a server started there). `None`: one of its kind.
    fn distinct(&self) -> Option<String> {
        None
    }
}

/// A place a person picked for their message, checked.
pub trait Pick: Send + Sync {
    fn name(&self) -> &str;
    /// Identifier of this place, when it has one.
    fn id(&self) -> Option<Uuid> {
        None
    }
    /// The place, for work carrying `tags`.
    fn remote(&self, tags: Vec<String>) -> Arc<dyn Remote>;
}

/// Where one chat turn's commands may go beside this machine.
#[async_trait]
pub trait Choices: Send + Sync {
    /// Whether there is anywhere to run a command at all.
    fn available(&self) -> bool;
    /// `run_command`'s arguments for choosing, as its tool line shows them
    /// (each ending with `, `).
    fn arguments(&self) -> String;
    /// What the guide says about where commands run, and the places.
    fn guide(&self, shared: bool) -> String;
    /// The place and the tags a `run_command` call's `args` name, in the
    /// arguments [`Choices::arguments`] offers.
    fn picked(&self, args: &Value) -> (Option<String>, Vec<String>);
    /// Where one command goes from what the model passed: `named` place,
    /// `tags`. `Ok(None)`: this machine.
    async fn place(
        &self,
        ctx: &ExecCtx,
        named: Option<&str>,
        tags: &[String],
    ) -> Result<Option<Arc<dyn Remote>>, String>;
}

/// What a connector's reads elsewhere answered.
pub struct RemoteAnswer {
    pub status: u16,
    /// Lower-case names.
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

/// A connector's HTTP reads made at another place.
#[async_trait]
pub trait RemoteHttp: Send + Sync {
    /// How errors name where the reads are made.
    fn via(&self) -> String;
    /// The transport to read with; `direct` is what this machine would use,
    /// whose host and credential go along.
    fn transport(
        &self,
        direct: &korestra_connector_http::ReqwestTransport,
    ) -> korestra_connector_http::DynTransport;
    /// One bounded GET.
    async fn get(
        &self,
        url: &str,
        headers: Vec<(String, String)>,
        max_bytes: Option<usize>,
    ) -> Result<RemoteAnswer, String>;
}

/// Where work goes. Every method has an answer for "this machine only".
#[async_trait]
pub trait ExecutionPlace: Send + Sync {
    /// Where `work` of the project goes, carrying an agent's `tags`, when it
    /// does not run on this machine. `None`: this machine decides, under its
    /// own guards.
    async fn elsewhere(
        &self,
        ctx: &ExecCtx,
        work: Work,
        tags: &[String],
    ) -> Option<Arc<dyn Remote>>;

    /// Why an MCP server that runs a command is refused where people sign
    /// in, when this place has nowhere for it and the server's operator does
    /// not let it run on the server.
    fn command_servers_refused(&self) -> &'static str {
        "MCP servers that run a command run on this server only when its operator allows it \
         (KORESTRA_ALLOW_COMMAND_MCP=on). Or use a server with a url"
    }

    /// Why a project may not read private addresses where people sign in,
    /// when this place reads no pages for it and the server's operator does
    /// not allow them.
    fn private_web_refused(&self) -> &'static str {
        "private addresses are not allowed on this server (KORESTRA_ALLOW_PRIVATE_FETCH)"
    }

    /// The variables this place gives the commands it runs, beside
    /// `KORESTRA_AGENT`: no variable of an agent or a project may take them.
    fn sets(&self) -> &'static [&'static str] {
        &[]
    }

    /// The place a person picked for a message, checked against `tags`.
    async fn pick(
        &self,
        _ctx: &ExecCtx,
        id: Option<Uuid>,
        _tags: &[String],
    ) -> Result<Option<Arc<dyn Pick>>, ApiError> {
        match id {
            None => Ok(None),
            Some(_) => Err((
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                axum::Json(serde_json::json!({
                    "error": "no_such_place",
                    "detail": "commands run on this machine: there is nothing to pick",
                })),
            )),
        }
    }

    /// Where a chat turn's commands may go beside this machine. `None`: only
    /// this machine.
    async fn choices(
        &self,
        _ctx: &ExecCtx,
        _picked: Option<Arc<dyn Pick>>,
    ) -> Option<Arc<dyn Choices>> {
        None
    }

    /// Where `connector`'s reads are made now; `own`: the login is the
    /// asker's own. `Ok(None)`: this machine.
    async fn connector_http(
        &self,
        _connector: &str,
        _own: bool,
    ) -> Result<Option<Arc<dyn RemoteHttp>>, String> {
        Ok(None)
    }

    /// Whether an agent's tags choose where its work goes. Where they do
    /// not, an agent that carries tags beyond the plain one cannot run.
    fn takes_tags(&self) -> bool {
        false
    }

    /// An agent's tags as stored. Where tags choose nothing, only the plain
    /// one is taken.
    fn clean_tags(&self, raw: &[String]) -> Result<Vec<String>, String> {
        if plain(raw) {
            Ok(vec![PLAIN_TAG.to_string()])
        } else {
            Err(OTHER_INSTALLATION.into())
        }
    }

    /// What an agent's tool line adds about the places its commands run.
    fn agent_note(&self) -> &'static str {
        ""
    }

    /// The tags kept for the agents `agents` of the project. An agent this
    /// answer leaves out carries the plain tag; where tags choose nothing,
    /// none are kept.
    async fn agent_tags(
        &self,
        _pool: &PgPool,
        _tenant: Uuid,
        _project: Uuid,
        _agents: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Vec<String>>, sqlx::Error> {
        Ok(std::collections::HashMap::new())
    }

    /// Keep an agent's tags, as [`ExecutionPlace::clean_tags`] made them, in
    /// the transaction that saves the agent. Where tags choose nothing there
    /// is nothing to keep.
    async fn keep_agent_tags(
        &self,
        _tx: &mut sqlx::PgConnection,
        _tenant: Uuid,
        _project: Uuid,
        _agent: Uuid,
        _tags: &[String],
    ) -> Result<(), sqlx::Error> {
        Ok(())
    }
}

/// The machine the program runs on, and nothing else.
pub struct ThisMachine;

#[async_trait]
impl ExecutionPlace for ThisMachine {
    async fn elsewhere(
        &self,
        _ctx: &ExecCtx,
        _work: Work,
        _tags: &[String],
    ) -> Option<Arc<dyn Remote>> {
        None
    }
}

static PLACE: RwLock<Option<Arc<dyn ExecutionPlace>>> = RwLock::new(None);

/// Install the place this process sends work to. Done once at start.
pub fn install(place: Arc<dyn ExecutionPlace>) {
    if let Ok(mut p) = PLACE.write() {
        *p = Some(place);
    }
}

/// The installed place, else the one a process gets when none is named.
pub fn installed() -> Arc<dyn ExecutionPlace> {
    if let Ok(p) = PLACE.read() {
        if let Some(p) = p.as_ref() {
            return p.clone();
        }
    }
    static DEFAULT: std::sync::OnceLock<Arc<dyn ExecutionPlace>> = std::sync::OnceLock::new();
    DEFAULT.get_or_init(|| Arc::new(ThisMachine)).clone()
}

/// Where `work` of the project whose settings are in force goes, when it
/// does not run here. Outside a project scope of stored values: nowhere else.
pub async fn for_scope(pool: &PgPool, work: Work) -> Option<Arc<dyn Remote>> {
    let scope = crate::settings::current()?;
    let ctx = ExecCtx {
        pool: pool.clone(),
        tenant: scope.tenant,
        project: scope.project?,
        person: scope.principal,
        shared: true,
    };
    installed().elsewhere(&ctx, work, &[]).await
}

/// The tag an agent carries when it names none.
pub const PLAIN_TAG: &str = "default";

/// Why an agent whose tags choose a place cannot run here.
pub const OTHER_INSTALLATION: &str = "needs a different installation type to run";

/// Why a command does not run where people sign in and no other place takes
/// it: never on the server.
pub const NOT_ON_THE_SERVER: &str = "commands do not run on a server people sign in to";

/// Whether `tags` ask for nothing beyond the plain place.
pub fn plain(tags: &[String]) -> bool {
    tags.iter()
        .all(|t| t.trim().is_empty() || t.trim() == PLAIN_TAG)
}
