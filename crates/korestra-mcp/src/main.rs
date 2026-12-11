// SPDX-License-Identifier: Apache-2.0
//! `korestra-mcp` — authenticated MCP server over stdio + OAuth 2.1 CLI.
//!
//! Commands:
//!   korestra-mcp login  --url <korestra-url> [--no-browser] [--token-file <path>]
//!   korestra-mcp status --url <korestra-url> [--token-file <path>]
//!   korestra-mcp logout --url <korestra-url> [--token-file <path>]
//!   korestra-mcp        --url <korestra-url> [--token <tok> | --token-file <path>]
//!
//! All diagnostics go to stderr; stdout carries ONLY JSON-RPC when serving MCP.

use std::path::PathBuf;
use std::sync::Arc;

use korestra_mcp::{
    default_token_file, interactive_login, logout, normalize_base_url, HttpTransport,
    KorestraProvider, McpServer, TokenManager, TokenStoreFile,
};

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn resolve_url(args: &[String]) -> Result<String, String> {
    let raw = arg_value(args, "--url")
        .or_else(|| arg_value(args, "--api-base"))
        .or_else(|| korestra_domain::environment::var("KORESTRA_URL").ok())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            "missing Korestra server URL: pass --url <https://...> or set KORESTRA_URL".to_string()
        })?;
    normalize_base_url(&raw)
}

fn resolve_token_file(args: &[String]) -> PathBuf {
    arg_value(args, "--token-file")
        .map(PathBuf::from)
        .unwrap_or_else(default_token_file)
}

fn print_help() {
    eprintln!(
        "korestra-mcp — authenticated MCP server for {product_name}\n\n\
         Usage:\n  \
         korestra-mcp login  --url <url> [--no-browser] [--token-file <path>]\n  \
         korestra-mcp status --url <url> [--token-file <path>]\n  \
         korestra-mcp logout --url <url> [--token-file <path>]\n  \
         korestra-mcp        --url <url> [--token <token>] [--token-file <path>]\n\n\
         Options:\n  \
         --url <url>          {product_name} server URL (or $KORESTRA_URL)\n  \
         --token <token>      Bearer access token (or $KORESTRA_TOKEN); overrides stored OAuth token\n  \
         --token-file <path>  OAuth token cache file (default: ~/.config/korestra/mcp-auth.json\n                       \
                               or $KORESTRA_MCP_TOKEN_FILE)\n  \
         --no-browser         (login) print the authorize URL without launching a browser\n\n\
         Protocol: MCP over stdio (newline-delimited JSON-RPC 2.0).\n\
         Remote Streamable HTTP MCP is also served directly by the {product_name} server at <url>/mcp.",
        product_name = korestra_domain::PRODUCT
    );
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if has_flag(&args, "--help") || has_flag(&args, "-h") {
        print_help();
        return;
    }

    match args.first().map(String::as_str) {
        Some("login") => {
            let sub = &args[1..];
            let url = match resolve_url(sub) {
                Ok(u) => u,
                Err(e) => {
                    eprintln!("korestra-mcp login: {e}");
                    std::process::exit(2);
                }
            };
            let token_file = resolve_token_file(sub);
            let open_browser = !has_flag(sub, "--no-browser");
            match interactive_login(&url, &token_file, open_browser).await {
                Ok(auth) => {
                    eprintln!(
                        "korestra-mcp: authorized for {} (expires {}, refresh token saved to {})",
                        auth.url,
                        auth.expires_at.to_rfc3339(),
                        token_file.display()
                    );
                }
                Err(e) => {
                    eprintln!("korestra-mcp login failed: {e}");
                    std::process::exit(1);
                }
            }
            return;
        }
        Some("logout") => {
            let sub = &args[1..];
            let url = match resolve_url(sub) {
                Ok(u) => u,
                Err(e) => {
                    eprintln!("korestra-mcp logout: {e}");
                    std::process::exit(2);
                }
            };
            let token_file = resolve_token_file(sub);
            match logout(&url, &token_file).await {
                Ok(true) => eprintln!("korestra-mcp: revoked and removed token for {url}"),
                Ok(false) => eprintln!("korestra-mcp: no stored token for {url}"),
                Err(e) => {
                    eprintln!("korestra-mcp logout failed: {e}");
                    std::process::exit(1);
                }
            }
            return;
        }
        Some("status") => {
            let sub = &args[1..];
            let url = match resolve_url(sub) {
                Ok(u) => u,
                Err(e) => {
                    eprintln!("korestra-mcp status: {e}");
                    std::process::exit(2);
                }
            };
            let token_file = resolve_token_file(sub);
            match TokenStoreFile::load(&token_file) {
                Ok(store) => match store.get(&url) {
                    Some(auth) => {
                        eprintln!(
                            "korestra-mcp: signed in to {}\n  client_id: {}\n  scope: {}\n  access_expires_at: {}\n  refresh_token: present\n  token_file: {}",
                            auth.url,
                            auth.client_id,
                            auth.scope,
                            auth.expires_at.to_rfc3339(),
                            token_file.display()
                        );
                    }
                    None => {
                        eprintln!(
                            "korestra-mcp: not signed in to {url} (run `korestra-mcp login --url {url}`)"
                        );
                        std::process::exit(1);
                    }
                },
                Err(e) => {
                    eprintln!("korestra-mcp status failed: {e}");
                    std::process::exit(1);
                }
            }
            return;
        }
        _ => {}
    }

    let url = match resolve_url(&args) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("korestra-mcp: {e}");
            std::process::exit(2);
        }
    };

    let client = match reqwest::Client::builder()
        .user_agent("korestra-mcp/0.1")
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(60))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("korestra-mcp: http client error: {e}");
            std::process::exit(1);
        }
    };

    let explicit_token = arg_value(&args, "--token")
        .or_else(|| korestra_domain::environment::var("KORESTRA_TOKEN").ok())
        .filter(|t| !t.trim().is_empty());

    let tokens = match explicit_token {
        Some(t) => match TokenManager::static_token(t) {
            Ok(tm) => Arc::new(tm),
            Err(e) => {
                eprintln!("korestra-mcp: {e}");
                std::process::exit(2);
            }
        },
        None => {
            let token_file = resolve_token_file(&args);
            match TokenManager::from_store(&url, token_file, client.clone()) {
                Ok(tm) => Arc::new(tm),
                Err(e) => {
                    eprintln!("korestra-mcp: {e}");
                    std::process::exit(1);
                }
            }
        }
    };

    let transport = match HttpTransport::new(&url, tokens, client) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("korestra-mcp: {e}");
            std::process::exit(1);
        }
    };
    let server = McpServer::new(KorestraProvider::new(transport));
    eprintln!("korestra-mcp: authenticated MCP server ready (stdio -> {url})");

    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    if let Err(e) = server.run(stdin, stdout).await {
        eprintln!("korestra-mcp: stdio loop ended: {e}");
    }
}
