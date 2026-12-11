// SPDX-License-Identifier: Apache-2.0
//! Work placed with nothing supplied: commands run on this machine without
//! sign-in, never on a server people sign in to, and an agent whose tags ask
//! for another place runs nowhere rather than here. There is nothing to pick
//! and no other place to choose.
//!
//! Installing a place is process-wide, so this file is one test.

use std::sync::Arc;

use korestra_api::custom_agents::{self, Place, RunSpec};
use korestra_api::exec_place::{self, ExecCtx, ThisMachine};
use uuid::Uuid;

fn spec(tags: &[&str]) -> RunSpec {
    RunSpec {
        id: Uuid::new_v4(),
        name: "probe".into(),
        instructions: String::new(),
        tags: tags.iter().map(|t| t.to_string()).collect(),
        commands: true,
        allowed: vec!["*".into()],
        max_calls: 1,
        variables: Default::default(),
        secret_names: Default::default(),
        files: Default::default(),
        unset_optional: Default::default(),
        mcp: vec![],
        model: None,
        effort: None,
    }
}

#[tokio::test]
async fn with_nothing_supplied_work_runs_here_or_nowhere() {
    exec_place::install(Arc::new(ThisMachine));
    let place = exec_place::installed();
    // Nothing here connects: the pool is never used by this machine's place.
    let pool = sqlx::PgPool::connect_lazy("postgres://nobody@127.0.0.1:1/none").unwrap();
    let (tenant, project) = (Uuid::new_v4(), Uuid::new_v4());

    // Tags choose nothing: only the plain one is taken.
    assert!(!place.takes_tags());
    assert_eq!(
        place.clean_tags(&[]).unwrap(),
        vec![exec_place::PLAIN_TAG.to_string()]
    );
    assert_eq!(
        place.clean_tags(&["gpu".to_string()]).unwrap_err(),
        exec_place::OTHER_INSTALLATION
    );
    assert_eq!(place.agent_note(), "");

    // Without sign-in a plain agent's commands run here...
    let here = custom_agents::place_for(&pool, tenant, project, &["default".into()], false).await;
    assert!(matches!(here, Place::Here), "{here:?}");
    let out = custom_agents::run_command(&spec(&["default"]), &here, "echo placed", None, Some(10))
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(0));
    assert!(out.stdout.contains("placed"));

    // ...and an agent whose tags ask for another place runs nowhere, saying
    // why, never here in silence.
    let tagged = custom_agents::place_for(&pool, tenant, project, &["gpu".into()], false).await;
    match &tagged {
        Place::Nowhere(why) => assert_eq!(why, exec_place::OTHER_INSTALLATION),
        other => panic!("{other:?}"),
    }
    let refused = custom_agents::run_command(&spec(&["gpu"]), &tagged, "echo never", None, None)
        .await
        .unwrap_err();
    assert_eq!(refused, exec_place::OTHER_INSTALLATION);

    // Where people sign in no command runs on the server.
    let team = custom_agents::place_for(&pool, tenant, project, &["default".into()], true).await;
    match &team {
        Place::Nowhere(why) => assert_eq!(why, exec_place::NOT_ON_THE_SERVER),
        other => panic!("{other:?}"),
    }
    assert!(
        custom_agents::ChatCommands::load(&pool, tenant, project, None, true, None)
            .await
            .is_none(),
        "a chat on a team server has nowhere to run a command"
    );

    // A chat's commands without sign-in: this machine, nothing to choose.
    let ctx = ExecCtx {
        pool: pool.clone(),
        tenant,
        project,
        person: None,
        shared: false,
    };
    assert!(place.choices(&ctx, None).await.is_none());
    let picked = place.pick(&ctx, Some(Uuid::new_v4()), &[]).await;
    match picked {
        Err((status, body)) => {
            assert_eq!(status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(body.0["error"], "no_such_place");
        }
        Ok(_) => panic!("a pick of a place nobody offers is refused"),
    }
    assert!(place.pick(&ctx, None, &[]).await.unwrap().is_none());
    assert!(place.connector_http("slack", true).await.unwrap().is_none());
    for work in [
        exec_place::Work::Command,
        exec_place::Work::Web,
        exec_place::Work::McpServer,
    ] {
        assert!(place.elsewhere(&ctx, work, &[]).await.is_none());
    }
}
