# Embedding Korestra in your own program

The `korestra` crate is the whole program as a library. Its own `main` is one
line:

```rust
fn main() -> std::process::ExitCode {
    korestra::App::new().run()
}
```

`App::new()` has a default for every part: one project, used by one person on
this machine or by a team with accounts and password sign-in, commands run on
this machine, the crate's own schema. A program that embeds Korestra starts from
the same builder and supplies the parts it wants to change. Everything else —
the commands and their flags, both ways to serve, the worker, the web app —
stays as it is.

The internal crates are re-exported under one name (`korestra::api`,
`korestra::storage`, `korestra::model`, …), so a dependent names one crate.

## Dependencies

Add `korestra` (plus the helper crates used by your custom routes or traits) to
your `Cargo.toml`:

```toml
[dependencies]
korestra = { git = "https://github.com/Korestra/korestra", tag = "v0.1.0" }
# Or, against a local checkout:
# korestra = { path = "../korestra/crates/korestra" }
async-trait = "0.1"
axum = "0.8"
serde_json = "1.0"
```

## An example

A policy that lets people read and nothing else, and one more route
(`crates/korestra/tests/app_test.rs` runs exactly this):

```rust
use std::sync::Arc;
use axum::routing::get;
use korestra::api::caller::{ApiError, Caller};
use korestra::api::parts::{Refused, Resource};
use korestra::domain::{authz::Action, ProjectId};
use korestra::{AccessPolicy, App, AppState, Declared, Mode, RouteAction};

struct ReadOnly;

#[async_trait::async_trait]
impl AccessPolicy for ReadOnly {
    async fn can(&self, _: &Caller, action: Action, _: Resource)
        -> Result<Result<(), Refused>, ApiError> {
        Ok(match action {
            Action::ReadProjectMetadata | Action::ReadContent => Ok(()),
            _ => Err(Refused("read only".into())),
        })
    }
    async fn readable_sources(&self, _: &Caller, _: ProjectId)
        -> Result<Option<korestra::storage::policy::SourceScope>, ApiError> {
        Ok(None) // every source the project links
    }
    async fn describe(&self, _: &Caller, _: ProjectId) -> Option<serde_json::Value> {
        Some(serde_json::json!({"read": true}))
    }
}

async fn hello() -> &'static str { "hello" }

fn hello_routes(_: Mode) -> axum::Router<AppState> {
    axum::Router::new().route("/api/v1/hello", get(hello))
}

/// What each route needs of its caller.
static HELLO: &[RouteAction] = &[("GET", "/api/v1/hello", Declared::Caller)];

fn main() -> std::process::ExitCode {
    App::new()
        .name("my-korestra", env!("CARGO_PKG_VERSION"))
        .access_policy(Arc::new(ReadOnly))
        .routes(hello_routes, HELLO)
        .run()
}
```

Every route declares the action it needs (`RouteAction`), and the policy is
asked before the handler runs.

## The parts

| Builder method | What it decides | Default |
|---|---|---|
| `caller_resolver` | who is asking, from a request | the person at this machine; with sign-in, the session |
| `access_policy` | whether they may do something, and which sources they may read | one project: the owner may do everything; with sign-in, the roles |
| `sign_in_method` | one more way to sign in | email and password |
| `project_directory` | which projects exist and who belongs to each | the one project |
| `settings_source` | where a setting's value comes from | the environment and the project's own values; with sign-in, the stored values only |
| `execution_place` | where a command, a command MCP server or a web read runs | this machine |
| `tenants` | which tenants the worker serves | the installation's one |
| `routes`, `server_routes`, `extend_route`, `around` | more HTTP routes, more fields on a route's answer, and middleware around all routes | none |
| `schema_set` | more migrations, applied after the crate's own, tracked in their own table | none |
| `commands` | more subcommands | none |
| `model_provider` | another kind of model endpoint | OpenAI-compatible and Bedrock |
| `prompt_lines`, `tool_words`, `texts` | more lines in a prompt, more words on a tool's card, other words for a message | none |
| `web_assets` | which built web app to serve | `apps/web/dist` |

The builder has a few more parts for finer points (the crate's documentation,
`cargo doc -p korestra`, describes each). `App::install()` puts the parts in force without parsing a command line, for a
program or a test that builds a server itself; `App::run()` installs them and
does what the command line says.

## The web app

`apps/web` registers its pages, menus, settings tabs and texts in a registry
(`apps/web/src/registry.tsx`). Another package imports the app, registers more
— a page, a slot's component, other words for a text — and builds its own
bundle around it.

## Versions

The crate's public surface follows semantic versioning: a change that breaks a
program built on it raises the version, and `CHANGELOG.md` says what to change.
