// SPDX-License-Identifier: Apache-2.0
//! Written before `run_extraction_lenient` existed (RED first).
//!
//! The strict gateway rejects an ENTIRE model response if any one claim's
//! character offsets are off by one — and real models are bad at counting
//! characters. In practice that made every live extraction quarantine, so
//! collected evidence never became a proposal and Ask could never answer.
//!
//! The lenient mode keeps the safety property that matters — a quote must
//! appear VERBATIM in the supplied evidence, from a supplied revision id — and
//! stops trusting the model's arithmetic: offsets are recomputed
//! deterministically from the verbatim quote. A claim whose quote is not in
//! the evidence is dropped individually (and reported), instead of taking the
//! valid claims in the same response down with it.

use korestra_domain::{PrincipalId, RequestContext, TenantId};
use korestra_model::{ExtractionRequest, ModelService};

fn request(evidence: Vec<(&str, &str)>) -> ExtractionRequest {
    ExtractionRequest {
        context: RequestContext::new(TenantId::new(), PrincipalId::new()),
        purpose: "test".into(),
        evidence: evidence
            .into_iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect(),
        policy_epoch: "1".into(),
        budget: korestra_model::Budget {
            max_total_cost_micros: 10_000_000,
        },
        project: None,
    }
}

#[tokio::test]
async fn wrong_offsets_are_repaired_and_unsupported_quotes_are_dropped_individually() {
    let text = "Decision: API clients send the JWT in a `token` header.";
    // Offsets deliberately wrong for the first claim; the second claim quotes
    // text that is NOT in the evidence; wrapped in a markdown fence, as
    // models like to do.
    let output = r#"```json
{"schema_version":"claim-extraction-v1","claims":[
 {"temporary_id":"c1","subject_ref":null,"subject_label":"API auth","predicate":"token_header",
  "value":"token","statement":"API clients send the JWT in a `token` header.","kind":"decision",
  "modality":"asserted","scope":{"component":null,"environment":null,"customer_segment":null,"release":null},
  "valid_from":null,"valid_to":null,
  "evidence":[{"revision_id":"rev-1","start":3,"end":9,"quote":"API clients send the JWT in a `token` header"}],
  "uncertainty":[]},
 {"temporary_id":"c2","subject_ref":null,"subject_label":"API auth","predicate":"expiry",
  "value":"24h","statement":"Tokens expire after 24 hours.","kind":"decision","modality":"asserted",
  "scope":{"component":null,"environment":null,"customer_segment":null,"release":null},
  "valid_from":null,"valid_to":null,
  "evidence":[{"revision_id":"rev-1","start":0,"end":10,"quote":"tokens expire after 24 hours"}],
  "uncertainty":[]}
],"relationships":[],"needs_context":[]}
```"#;
    let svc = ModelService::with_fixture_output(output.to_string());
    let result = svc
        .run_extraction_lenient(&request(vec![("rev-1", text)]))
        .await
        .expect("a response with one good claim must not be thrown away");

    assert_eq!(result.accepted.len(), 1, "the verbatim claim is kept");
    let span = &result.accepted[0].evidence[0];
    let chars: Vec<char> = text.chars().collect();
    let at: String = chars[span.start..span.end].iter().collect();
    assert_eq!(
        at, span.quote,
        "offsets are recomputed from the verbatim quote"
    );

    assert_eq!(result.dropped.len(), 1, "the invented quote is dropped");
    assert!(result.dropped[0].reason.contains("not found verbatim"));
    assert_eq!(
        svc.approved_writes().await,
        0,
        "extraction never approves anything"
    );
}

#[tokio::test]
async fn an_invented_revision_id_is_still_refused() {
    let output = r#"{"schema_version":"claim-extraction-v1","claims":[
 {"temporary_id":"c1","subject_ref":null,"subject_label":"x","predicate":"p","value":"v",
  "statement":"s","kind":"decision","modality":"asserted",
  "scope":{"component":null,"environment":null,"customer_segment":null,"release":null},
  "valid_from":null,"valid_to":null,
  "evidence":[{"revision_id":"rev-INVENTED","start":0,"end":4,"quote":"real"}],"uncertainty":[]}
],"relationships":[],"needs_context":[]}"#;
    let svc = ModelService::with_fixture_output(output.to_string());
    let result = svc
        .run_extraction_lenient(&request(vec![("rev-1", "real text")]))
        .await
        .unwrap();
    assert!(result.accepted.is_empty());
    assert!(result.dropped[0].reason.contains("invented"));
}

#[test]
fn a_hard_coded_credential_in_source_code_is_recognised() {
    // The strict screen only knew `password=`. Source code writes it as an
    // object field, and a real test repository does hard-code one.
    assert!(korestra_model::contains_secret_shape(
        "mysql : { user: 'root', password: 'hunter2' }"
    ));
    assert!(korestra_model::contains_secret_shape(
        r#"module.exports = { jsonWebTokenKey : "s3cr3t" }"#
    ));
    assert!(korestra_model::contains_secret_shape(
        "-----BEGIN RSA PRIVATE KEY-----"
    ));
    // Prose that merely MENTIONS passwords is not a secret.
    assert!(!korestra_model::contains_secret_shape(
        "Passwords are hashed with bcrypt before they are stored."
    ));
    assert!(!korestra_model::contains_secret_shape(
        "password: required field"
    ));
}

/// Seen live: a model added `"needs_review": true` to a claim (and an
/// earlier answer put objects in a list of notes); the strict schema threw
/// the whole batch away. Extra fields are dropped and notes become text — a
/// formatting repair: the quote and id checks still decide what is kept.
#[tokio::test]
async fn extra_fields_and_object_notes_do_not_throw_a_batch_away() {
    let text = "Decision: API clients send the JWT in a `token` header.";
    let output = r#"{"schema_version":"claim-extraction-v1","claims":[
 {"temporary_id":"c1","subject_ref":null,"subject_label":"API auth","predicate":"token_header",
  "value":"token","statement":"API clients send the JWT in a `token` header.","kind":"decision",
  "modality":"asserted","scope":{"component":null,"environment":null,"customer_segment":null,"release":null,"team":"x"},
  "valid_from":null,"valid_to":null,"needs_review":true,"confidence":0.9,
  "evidence":[{"revision_id":"rev-1","start":0,"end":5,"quote":"API clients send the JWT in a `token` header","source":"slack"}],
  "uncertainty":[{"note":"header name may change"}, "plain note"]}
],"relationships":[],"needs_context":[{"question":"which clients?"}],"summary":"extra"}"#;
    let svc = ModelService::with_fixture_output(output.to_string());
    let result = svc
        .run_extraction_lenient(&request(vec![("rev-1", text)]))
        .await
        .expect("extra fields are not a reason to lose the batch");
    assert_eq!(result.accepted.len(), 1, "{:?}", result.dropped);
    let unc = &result.accepted[0].uncertainty;
    assert!(
        unc.iter().any(|u| u.contains("header name may change")),
        "{unc:?}"
    );
    assert!(unc.contains(&"plain note".to_string()));
}
