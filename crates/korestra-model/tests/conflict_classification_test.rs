// SPDX-License-Identifier: Apache-2.0
//! The conflict classifier returns labels for the pairs it was asked about,
//! and nothing else.

use korestra_domain::{PrincipalId, RequestContext, TenantId};
use korestra_model::{Budget, ConflictItem, ConflictRequest, GatewayError, ModelService};
use serde_json::json;

fn item(id: &str, status: &str, statement: &str) -> ConflictItem {
    ConflictItem {
        id: id.into(),
        status: status.into(),
        subject: "release".into(),
        predicate: "day".into(),
        value: json!(null),
        statement: statement.into(),
        kind: "decision".into(),
        modality: "asserted".into(),
        scope: None,
        valid_from: None,
        valid_to: None,
        source: None,
        recorded_at: None,
    }
}

fn request() -> ConflictRequest {
    ConflictRequest {
        context: RequestContext::new(TenantId::new(), PrincipalId::new()),
        purpose: "test".into(),
        candidates: vec![item("K1", "candidate", "It ships on Monday.")],
        related: vec![
            item("N1", "approved", "It ships on Friday."),
            item("N2", "pending", "QA signs off on Thursday."),
        ],
        pairs: vec![("K1".into(), "N1".into()), ("K1".into(), "N2".into())],
        policy_epoch: "1".into(),
        budget: Budget {
            max_total_cost_micros: 1_000_000,
        },
    }
}

#[tokio::test]
async fn only_asked_pairs_come_back_and_an_unknown_label_is_not_read_as_compatible() {
    let output = json!({"schema_version":"conflict-classification-v1","comparisons":[
        {"candidate_id":"K1","related_id":"N1","relationship":"Contradiction",
         "reason":"Monday vs Friday","reviewer_question":"Which day?"},
        {"candidate_id":"K1","related_id":"N2","relationship":"probably fine"},
        {"candidate_id":"K1","related_id":"N9","relationship":"duplicate"},
        {"candidate_id":"K1","related_id":"N1","relationship":"duplicate"}
    ]});
    let model = ModelService::with_fixture_output(format!("```json\n{output}\n```"));
    let out = model.run_conflict_classification(&request()).await.unwrap();
    assert_eq!(out.comparisons.len(), 2, "{:?}", out.comparisons);
    assert_eq!(out.comparisons[0].related_id, "N1");
    assert_eq!(
        out.comparisons[0].relationship, "contradiction",
        "labels are normalized, and the first answer for a pair wins"
    );
    assert_eq!(out.comparisons[0].reviewer_question, "Which day?");
    assert_eq!(out.comparisons[1].relationship, "insufficient_evidence");
    assert_eq!(out.record.prompt_id, "conflict-classification");
}

#[tokio::test]
async fn a_wrong_schema_is_refused_and_a_secret_never_leaves() {
    let model = ModelService::with_fixture_output(
        json!({"schema_version":"claim-extraction-v1","comparisons":[]}).to_string(),
    );
    assert!(matches!(
        model.run_conflict_classification(&request()).await,
        Err(GatewayError::MalformedOutput(_))
    ));

    let mut req = request();
    req.related[0].statement = "password: 'hunter2-not-real' is used on the box".into();
    let model = ModelService::with_fixture_output("{}".into());
    assert_eq!(
        model.run_conflict_classification(&req).await.unwrap_err(),
        GatewayError::SecretInEvidence
    );
    assert_eq!(
        model.provider_call_count().await,
        0,
        "refused before any call"
    );
}
