// SPDX-License-Identifier: Apache-2.0
//! The context window.
//!
//! A first run collects a lot, and a model's window is finite. Distillation
//! sizes its batches to the model, and when a provider still says "too long"
//! the batch is split rather than failed. The provider here is scripted; it
//! enforces a window the way a real one does.

use std::sync::{Arc, Mutex};

use korestra_api::distill::{distill_project, DistillLimits};
use korestra_model::{estimate_tokens, ModelService, Provider, ProviderFailure, ProviderResponse};

#[path = "../../korestra-storage/tests/pg_retrieval_harness.rs"]
mod harness;
#[path = "support/loop_world.rs"]
mod loop_world;
use loop_world::World;

const EMPTY: &str =
    r#"{"schema_version":"claim-extraction-v1","claims":[],"relationships":[],"needs_context":[]}"#;

/// Answers every prompt with no claims, and records how big each one was.
struct Measuring {
    sizes: Arc<Mutex<Vec<usize>>>,
    /// Refuse, like a provider, any prompt naming more than one of these.
    refuse_together: Vec<String>,
}

#[async_trait::async_trait]
impl Provider for Measuring {
    fn model_id(&self) -> String {
        "measuring".into()
    }
    async fn complete(&self, prompt: String) -> Result<ProviderResponse, ProviderFailure> {
        self.sizes.lock().unwrap().push(estimate_tokens(&prompt));
        let named = self
            .refuse_together
            .iter()
            .filter(|id| prompt.contains(id.as_str()))
            .count();
        if named > 1 {
            return Err(ProviderFailure::ContextTooLong(
                "Input is too long for requested model.".into(),
            ));
        }
        Ok(ProviderResponse {
            text: EMPTY.into(),
            cost_micros: 1,
            total_tokens: None,
            usage: Default::default(),
        })
    }
}

#[tokio::test]
async fn a_small_model_reads_a_big_first_run_in_batches_that_fit_it() {
    let mut w = World::new("smallwindow").await;
    for topic in ["billing", "payments", "refunds"] {
        let long = format!(
            "Decision about {topic}: {}",
            "details of the decision. ".repeat(110)
        );
        w.slack(&long).await;
    }
    let sizes = Arc::new(Mutex::new(Vec::new()));
    let model = ModelService::new(
        Box::new(Measuring {
            sizes: sizes.clone(),
            refuse_together: vec![],
        }),
        u64::MAX,
    )
    .with_context_window(4_000);
    let budget = model.input_budget_tokens();
    let report = distill_project(
        &w.pg.pool,
        &w.evidence,
        &model,
        "small",
        w.ctx(),
        w.project,
        DistillLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(report.revisions_sent, 3);
    assert_eq!(report.failed, 0, "{report:?}");
    let sizes = sizes.lock().unwrap().clone();
    assert_eq!(
        sizes.len(),
        3,
        "three long items do not fit one small window together: {sizes:?}"
    );
    assert!(
        sizes.iter().all(|s| *s <= budget),
        "every prompt fits the input budget {budget}: {sizes:?}"
    );
    assert!(
        !report.notes.iter().any(|n| n.contains("two halves")),
        "sized to the window up front, not rescued by splitting: {:?}",
        report.notes
    );

    // The same corpus against a large window is one call.
    let mut w2 = World::new("bigwindow").await;
    for topic in ["billing", "payments", "refunds"] {
        let long = format!(
            "Decision about {topic}: {}",
            "details of the decision. ".repeat(110)
        );
        w2.slack(&long).await;
    }
    let sizes = Arc::new(Mutex::new(Vec::new()));
    let model = ModelService::new(
        Box::new(Measuring {
            sizes: sizes.clone(),
            refuse_together: vec![],
        }),
        u64::MAX,
    )
    .with_context_window(200_000);
    distill_project(
        &w2.pg.pool,
        &w2.evidence,
        &model,
        "big",
        w2.ctx(),
        w2.project,
        DistillLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(sizes.lock().unwrap().len(), 1);
    w.finish().await;
    w2.finish().await;
}

#[tokio::test]
async fn a_batch_the_provider_calls_too_long_is_split_not_failed() {
    let mut w = World::new("split").await;
    let a = w
        .slack("Decision: invoices are numbered per legal entity, never globally.")
        .await;
    let b = w
        .slack("Decision: refunds are issued within five business days.")
        .await;
    let sizes = Arc::new(Mutex::new(Vec::new()));
    let model = ModelService::new(
        Box::new(Measuring {
            sizes: sizes.clone(),
            refuse_together: vec![a.to_string(), b.to_string()],
        }),
        u64::MAX,
    );
    let report = distill_project(
        &w.pg.pool,
        &w.evidence,
        &model,
        "picky",
        w.ctx(),
        w.project,
        DistillLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(report.failed, 0, "{report:?}");
    assert_eq!(
        sizes.lock().unwrap().len(),
        3,
        "together (refused), then each half"
    );
    assert!(
        report.notes.iter().any(|n| n.contains("two halves")),
        "{:?}",
        report.notes
    );
    let done: i64 =
        sqlx::query_scalar("SELECT count(*) FROM revision_distillations WHERE status = 'done'")
            .fetch_one(&w.pg.pool)
            .await
            .unwrap();
    assert_eq!(done, 2);
    w.finish().await;
}

/// The conflict comparison, too, is split when the provider calls it too long
/// — rather than every pair being shown as "comparison failed".
struct PickyComparer;

#[async_trait::async_trait]
impl Provider for PickyComparer {
    fn model_id(&self) -> String {
        "picky-comparer".into()
    }
    async fn complete(&self, prompt: String) -> Result<ProviderResponse, ProviderFailure> {
        if prompt.contains("conflict-classification-v1") {
            if prompt.contains("\"K2\"") {
                return Err(ProviderFailure::ContextTooLong("Input is too long".into()));
            }
            return Ok(ProviderResponse {
                text: serde_json::json!({"schema_version": "conflict-classification-v1",
                    "comparisons": [{"candidate_id": "K1", "related_id": "N1",
                                     "relationship": "contradiction", "reason": "differs"}]})
                .to_string(),
                cost_micros: 1,
                total_tokens: None,
                usage: Default::default(),
            });
        }
        // Extraction: the two claims the test planted, quoted verbatim.
        Ok(ProviderResponse {
            text: EXTRACTED.with(|e| e.borrow().clone()),
            cost_micros: 1,
            total_tokens: None,
            usage: Default::default(),
        })
    }
}

thread_local! {
    static EXTRACTED: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

#[tokio::test(flavor = "current_thread")]
async fn a_comparison_the_provider_calls_too_long_is_split_not_failed() {
    let mut w = World::new("splitcompare").await;
    w.approved(
        "v2 release",
        "ships on",
        "Friday",
        "The v2 release ships on Friday.",
    )
    .await;
    w.approved(
        "v3 release",
        "ships on",
        "June",
        "The v3 release ships in June.",
    )
    .await;
    let r1 = w.slack("Update: the v2 launch slips to Monday.").await;
    let r2 = w.slack("Update: the v3 launch slips to July.").await;
    EXTRACTED.with(|e| {
        *e.borrow_mut() = loop_world::extraction(vec![
            loop_world::claim(
                "c1",
                "v2 launch",
                "release date",
                "Monday",
                "The v2 launch slips to Monday.",
                r1,
                "the v2 launch slips to Monday",
            ),
            loop_world::claim(
                "c2",
                "v3 launch",
                "release date",
                "July",
                "The v3 launch slips to July.",
                r2,
                "the v3 launch slips to July",
            ),
        ])
    });
    let model = ModelService::new(Box::new(PickyComparer), u64::MAX);
    let report = distill_project(
        &w.pg.pool,
        &w.evidence,
        &model,
        "picky",
        w.ctx(),
        w.project,
        DistillLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(report.proposals_created, 2, "{report:?}");
    for item in w.open_items().await {
        assert_eq!(item["relationship"], "contradiction", "{item}");
        assert!(
            !item["missing_information"]
                .to_string()
                .contains("comparison failed"),
            "{item}"
        );
    }
    w.finish().await;
}

/// Answers one item at a time, and times out on anything bigger — like a
/// gateway that drops a long call (seen live: a 3-item batch timed out three
/// times, and the retry sent the same batch again, for ever).
struct SlowOnBatches {
    markers: Vec<String>,
    /// How a batch fails: a timeout, or an answer with no text (seen live
    /// the same day with reasoning effort "high").
    failure: fn() -> ProviderFailure,
}

#[async_trait::async_trait]
impl Provider for SlowOnBatches {
    fn model_id(&self) -> String {
        "slow".into()
    }
    async fn complete(&self, prompt: String) -> Result<ProviderResponse, ProviderFailure> {
        let named = self
            .markers
            .iter()
            .filter(|m| prompt.contains(m.as_str()))
            .count();
        if named > 1 {
            return Err((self.failure)());
        }
        Ok(ProviderResponse {
            text: EMPTY.into(),
            cost_micros: 1,
            total_tokens: None,
            usage: Default::default(),
        })
    }
}

#[tokio::test]
async fn a_batch_that_times_out_is_split_so_every_item_is_read() {
    let mut w = World::new("slowbatch").await;
    let markers: Vec<String> = ["ALPHA-MARK", "BRAVO-MARK", "CHARLIE-MARK"]
        .iter()
        .map(|m| m.to_string())
        .collect();
    for m in &markers {
        w.slack(&format!("Decision {m}: the depot opens at seven."))
            .await;
    }
    let model = ModelService::new(
        Box::new(SlowOnBatches {
            markers,
            failure: || ProviderFailure::Timeout,
        }),
        u64::MAX,
    );
    let report = distill_project(
        &w.pg.pool,
        &w.evidence,
        &model,
        "slow",
        w.ctx(),
        w.project,
        DistillLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(report.failed, 0, "{report:?}");
    assert_eq!(report.revisions_sent, 3, "{report:?}");
    assert!(
        report.notes.iter().any(|n| n.contains("timed out")),
        "the split is reported: {:?}",
        report.notes
    );
    w.finish().await;
}

#[tokio::test]
async fn a_batch_answered_with_no_text_is_split_so_every_item_is_read() {
    let mut w = World::new("emptybatch").await;
    let markers: Vec<String> = ["DELTA-MARK", "ECHO-MARK", "FOXTROT-MARK"]
        .iter()
        .map(|m| m.to_string())
        .collect();
    for m in &markers {
        w.slack(&format!("Decision {m}: the depot closes at nine."))
            .await;
    }
    let model = ModelService::new(
        Box::new(SlowOnBatches {
            markers,
            failure: || ProviderFailure::Empty,
        }),
        u64::MAX,
    );
    let report = distill_project(
        &w.pg.pool,
        &w.evidence,
        &model,
        "empty",
        w.ctx(),
        w.project,
        DistillLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(report.failed, 0, "{report:?}");
    w.finish().await;
}

/// Answers a batch with JSON that stops mid-string, marked complete — seen
/// live (`EOF while parsing a string at
/// line 1 column 4407`): the whole batch of five pages was quarantined.
struct CutsLongAnswers {
    markers: Vec<String>,
}

#[async_trait::async_trait]
impl Provider for CutsLongAnswers {
    fn model_id(&self) -> String {
        "cuts".into()
    }
    async fn complete(&self, prompt: String) -> Result<ProviderResponse, ProviderFailure> {
        let named = self
            .markers
            .iter()
            .filter(|m| prompt.contains(m.as_str()))
            .count();
        let text = if named > 1 {
            r#"{"schema_version":"claim-extraction-v1","claims":[{"temporary_id":"c1","statement":"The depot open"#.to_string()
        } else {
            EMPTY.to_string()
        };
        Ok(ProviderResponse {
            text,
            cost_micros: 1,
            total_tokens: None,
            usage: Default::default(),
        })
    }
}

#[tokio::test]
async fn a_batch_answered_with_a_cut_off_answer_is_split_so_every_item_is_read() {
    let mut w = World::new("cutbatch").await;
    let markers: Vec<String> = ["GOLF-MARK", "HOTEL-MARK", "INDIA-MARK"]
        .iter()
        .map(|m| m.to_string())
        .collect();
    for m in &markers {
        w.slack(&format!("Decision {m}: the depot opens at eight."))
            .await;
    }
    let model = ModelService::new(Box::new(CutsLongAnswers { markers }), u64::MAX);
    let report = distill_project(
        &w.pg.pool,
        &w.evidence,
        &model,
        "cuts",
        w.ctx(),
        w.project,
        DistillLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(report.failed, 0, "{report:?}");
    assert_eq!(report.revisions_sent, 3, "{report:?}");
    assert!(
        report.notes.iter().any(|n| n.contains("cut off")),
        "the split is reported: {:?}",
        report.notes
    );
    w.finish().await;
}
