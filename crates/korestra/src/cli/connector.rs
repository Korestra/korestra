// SPDX-License-Identifier: Apache-2.0
//! Connector, tool-switch, MCP, connection, and log CLI commands.

use std::path::PathBuf;

use super::*;

pub(super) fn tools_cmd(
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

pub(super) fn mcp_cmd(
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
pub(super) fn connection_cmd(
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
pub(super) fn logs_cmd(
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
pub(super) fn info_text(data_dir: PathBuf) -> Result<String, String> {
    let identity = korestra_api::install::load_or_create(&data_dir).map_err(|e| e.to_string())?;
    Ok(format!(
        "korestra local install\ndata_dir: {}\ntenant_id: {}\nprincipal_id: {}",
        data_dir.display(),
        identity.tenant_id,
        identity.principal_id
    ))
}

/// The built web app the program serves, when the [`crate::App`] named one.
pub(super) static WEB_ASSETS: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
/// The program's name: its checkout's directory, where its web app is built.
pub(super) static PROGRAM: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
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
