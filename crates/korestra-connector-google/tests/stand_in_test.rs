// SPDX-License-Identifier: Apache-2.0
//! The Google client against a stand-in that answers as Google documents:
//! a service account's JWT bearer grant (RS256, `iss`/`scope`/`aud`/`sub`),
//! Drive search, export and comments, and Chat messages — with the minted
//! token on every read.

use std::sync::{Arc, Mutex};

use axum::extract::{Form, Query, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use korestra_connector_google::{ChatQuery, Endpoints, GoogleClient, ServiceAccountKey, DOCUMENT};
use serde_json::{json, Value};

fn keypair() -> (String, String) {
    let private = std::process::Command::new("openssl")
        .args([
            "genpkey",
            "-algorithm",
            "RSA",
            "-pkeyopt",
            "rsa_keygen_bits:2048",
        ])
        .output()
        .expect("openssl");
    let private = String::from_utf8(private.stdout).unwrap();
    let public = std::process::Command::new("openssl")
        .args(["pkey", "-pubout"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut c| {
            use std::io::Write;
            c.stdin.as_mut().unwrap().write_all(private.as_bytes())?;
            c.wait_with_output()
        })
        .unwrap();
    (private, String::from_utf8(public.stdout).unwrap())
}

#[derive(Default)]
struct Seen {
    claims: Option<Value>,
    queries: Vec<String>,
    bearers: Vec<String>,
}

type S = (Arc<Mutex<Seen>>, String, String);

async fn token(
    State((seen, public, base)): State<S>,
    Form(f): Form<Vec<(String, String)>>,
) -> Json<Value> {
    let grant = f
        .iter()
        .find(|(k, _)| k == "grant_type")
        .map(|(_, v)| v.clone());
    assert_eq!(
        grant.as_deref(),
        Some("urn:ietf:params:oauth:grant-type:jwt-bearer")
    );
    let assertion = f.iter().find(|(k, _)| k == "assertion").unwrap().1.clone();
    let mut v = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
    v.set_audience(&[format!("{base}/token")]);
    let claims = jsonwebtoken::decode::<Value>(
        &assertion,
        &jsonwebtoken::DecodingKey::from_rsa_pem(public.as_bytes()).unwrap(),
        &v,
    )
    .expect("an RS256 assertion signed with the service account's key")
    .claims;
    seen.lock().unwrap().claims = Some(claims);
    Json(json!({"access_token": "ya29.minted", "expires_in": 3600, "token_type": "Bearer"}))
}

fn bearer(seen: &Arc<Mutex<Seen>>, h: &HeaderMap) {
    seen.lock().unwrap().bearers.push(
        h.get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string(),
    );
}

async fn files(
    State((seen, _, _)): State<S>,
    h: HeaderMap,
    Query(q): Query<Vec<(String, String)>>,
) -> Json<Value> {
    bearer(&seen, &h);
    let query = q
        .iter()
        .find(|(k, _)| k == "q")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    seen.lock().unwrap().queries.push(query);
    Json(
        json!({"files": [{"id": "doc1", "name": "Plant 2 commissioning plan",
        "mimeType": DOCUMENT, "modifiedTime": "2026-10-01T10:00:00Z",
        "owners": [{"displayName": "Ann"}], "parents": ["f1"]}],
        "nextPageToken": "p2"}),
    )
}

async fn export(
    State((seen, _, _)): State<S>,
    h: HeaderMap,
    Query(q): Query<Vec<(String, String)>>,
) -> String {
    bearer(&seen, &h);
    assert!(q
        .iter()
        .any(|(k, v)| k == "mimeType" && v == "text/markdown"));
    "# Plan\n\nThe kiln starts in March.".into()
}

async fn messages(
    State((seen, _, _)): State<S>,
    h: HeaderMap,
    Query(q): Query<Vec<(String, String)>>,
) -> Json<Value> {
    bearer(&seen, &h);
    let filter = q
        .iter()
        .find(|(k, _)| k == "filter")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    seen.lock().unwrap().queries.push(filter);
    Json(json!({"messages": [{"name": "spaces/S1/messages/m1",
        "sender": {"name": "users/7", "displayName": "Raj", "type": "HUMAN"},
        "createTime": "2026-10-02T09:00:00Z", "text": "Kiln trial moved to April",
        "thread": {"name": "spaces/S1/threads/t1"}}]}))
}

#[tokio::test]
async fn a_service_account_mints_a_token_and_every_read_carries_it() {
    let (private, public) = keypair();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Seen::default()));
    let app = Router::new()
        .route("/token", post(token))
        .route("/drive/v3/files", get(files))
        .route("/drive/v3/files/doc1/export", get(export))
        .route("/chat/v1/spaces/S1/messages", get(messages))
        .with_state((seen.clone(), public, base.clone()));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let key = ServiceAccountKey::parse(
        &json!({"type": "service_account", "client_email": "korestra@acme.iam.gserviceaccount.com",
                "private_key": private})
        .to_string(),
    )
    .unwrap();
    let google = GoogleClient::with_service_account(
        key,
        Some("ann@acme.test".into()),
        &[korestra_connector_google::DRIVE_READONLY],
        Endpoints::at(&base),
    )
    .unwrap();
    let (found, next) = google
        .drive_search("kiln's plan", Some("2026-09-01T00:00:00Z"), 20, None)
        .await
        .unwrap();
    assert_eq!(found[0].name, "Plant 2 commissioning plan");
    assert_eq!(next.as_deref(), Some("p2"));
    let (kind, bytes) = google.drive_content(&found[0]).await.unwrap();
    assert!(
        String::from_utf8(bytes)
            .unwrap()
            .contains("kiln starts in March"),
        "{kind}"
    );
    let (msgs, _) = google
        .chat_messages(
            "S1",
            &ChatQuery {
                page_size: 50,
                thread: Some("t1".into()),
                after: Some("2026-10-01T00:00:00Z".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(msgs[0].sender, "Raj");
    assert_eq!(msgs[0].thread_id(), "t1");

    let seen = seen.lock().unwrap();
    let claims = seen.claims.as_ref().expect("one token minted");
    assert_eq!(claims["iss"], "korestra@acme.iam.gserviceaccount.com");
    assert_eq!(claims["sub"], "ann@acme.test");
    assert_eq!(claims["scope"], korestra_connector_google::DRIVE_READONLY);
    assert!(
        seen.bearers.iter().all(|b| b == "Bearer ya29.minted"),
        "{:?}",
        seen.bearers
    );
    assert_eq!(seen.bearers.len(), 3, "the token is minted once and reused");
    assert!(
        seen.queries[0].contains("fullText contains 'kiln\\'s plan'"),
        "{}",
        seen.queries[0]
    );
    assert!(seen.queries[0].contains("modifiedTime > '2026-09-01T00:00:00Z'"));
    assert!(seen.queries[0].contains("trashed = false"));
    assert_eq!(
        seen.queries[1],
        "createTime > \"2026-10-01T00:00:00Z\" AND thread.name = spaces/S1/threads/t1"
    );
}
