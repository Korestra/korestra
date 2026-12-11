// SPDX-License-Identifier: Apache-2.0
//! Contract test keeping the Rust `utoipa` OpenAPI schema, `apps/web/src/openapi.json`,
//! and `apps/web/src/api.generated.ts` strictly in sync.

use std::path::PathBuf;

#[test]
fn openapi_json_matches_checked_in_contract() {
    let generated = korestra_api::openapi::openapi_json();
    let parsed: serde_json::Value =
        serde_json::from_str(&generated).expect("generated OpenAPI must be valid JSON");
    assert_eq!(parsed["openapi"], "3.1.0");
    assert!(
        parsed["components"]["schemas"]["Project"].is_object(),
        "Project schema missing"
    );
    assert!(
        parsed["components"]["schemas"]["UploadReceipt"].is_object(),
        "UploadReceipt schema missing"
    );
    assert!(
        parsed["components"]["schemas"]["DiscoveryView"].is_object(),
        "DiscoveryView schema missing"
    );
    assert!(
        parsed["paths"]["/api/v1/project"].is_object(),
        "/api/v1/project path missing"
    );

    let spec_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../apps/web/src/openapi.json");
    if std::env::var("KORESTRA_UPDATE_OPENAPI").ok().as_deref() == Some("1") {
        std::fs::write(&spec_path, &generated).expect("write openapi.json");
        return;
    }

    let checked_in = std::fs::read_to_string(&spec_path).unwrap_or_else(|e| {
        panic!(
            "missing {} ({e}); run KORESTRA_UPDATE_OPENAPI=1 cargo test -p korestra-api --test openapi_contract_test",
            spec_path.display()
        )
    });
    assert_eq!(
        checked_in, generated,
        "apps/web/src/openapi.json drifted from Rust utoipa ApiDoc; regenerate with KORESTRA_UPDATE_OPENAPI=1 cargo test -p korestra-api --test openapi_contract_test && (cd apps/web && npm run gen:api-types)"
    );
}
