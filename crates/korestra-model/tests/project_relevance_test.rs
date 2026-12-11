// SPDX-License-Identifier: Apache-2.0
//! A project is found and read by what it IS, not by where it was linked.
//!
//! - Extraction is told the project's name and description and may say which
//!   items are not about this project; nothing is taken from those.
//! - The search profile (names and topics to look for) comes from the name
//!   and description, and what the model returns is checked before use.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use korestra_domain::{PrincipalId, RequestContext, TenantId};
use korestra_model::{
    validate_search_terms, ExtractionRequest, ModelService, ProjectContext, Provider,
    ProviderFailure, ProviderResponse, SearchTermsRequest,
};

struct Capturing {
    prompts: Arc<Mutex<Vec<String>>>,
    reply: String,
}

#[async_trait]
impl Provider for Capturing {
    fn model_id(&self) -> String {
        "capturing".into()
    }
    async fn complete(&self, prompt: String) -> Result<ProviderResponse, ProviderFailure> {
        self.prompts.lock().unwrap().push(prompt);
        Ok(ProviderResponse {
            text: self.reply.clone(),
            cost_micros: 1,
            total_tokens: None,
            usage: Default::default(),
        })
    }
}

fn service(reply: &str) -> (ModelService, Arc<Mutex<Vec<String>>>) {
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let svc = ModelService::new(
        Box::new(Capturing {
            prompts: prompts.clone(),
            reply: reply.to_string(),
        }),
        u64::MAX,
    );
    (svc, prompts)
}

fn ctx() -> RequestContext {
    RequestContext::new(TenantId::new(), PrincipalId::new())
}

fn budget() -> korestra_model::Budget {
    korestra_model::Budget {
        max_total_cost_micros: 10_000_000,
    }
}

const OURS: &str = "Dahej plant: the reactor R-12 is cleaned every Monday.";
const THEIRS: &str = "Kandla depot: trucks unload at gate 3 only.";

#[tokio::test]
async fn extraction_is_told_the_project_and_takes_nothing_from_items_about_another() {
    let reply = r#"{"schema_version":"claim-extraction-v1","claims":[
      {"temporary_id":"c1","subject_ref":null,"subject_label":"reactor R-12","predicate":"cleaning",
       "value":"weekly","statement":"Reactor R-12 is cleaned every Monday.","kind":"requirement",
       "modality":"asserted","scope":{"component":null,"environment":null,"customer_segment":null,"release":null},
       "valid_from":null,"valid_to":null,
       "evidence":[{"revision_id":"rev-ours","start":0,"end":1,"quote":"the reactor R-12 is cleaned every Monday"}],
       "uncertainty":[]},
      {"temporary_id":"c2","subject_ref":null,"subject_label":"gate 3","predicate":"unloading",
       "value":"gate 3","statement":"Trucks unload at gate 3 only.","kind":"requirement",
       "modality":"asserted","scope":{"component":null,"environment":null,"customer_segment":null,"release":null},
       "valid_from":null,"valid_to":null,
       "evidence":[{"revision_id":"rev-theirs","start":0,"end":1,"quote":"trucks unload at gate 3 only"}],
       "uncertainty":[]}
    ],"relationships":[],"needs_context":[],
    "not_about_project":[{"revision_id":"rev-theirs","reason":"about the Kandla depot, another site"},
                         {"revision_id":"rev-owner","reason":"the owner put it here; kept"},
                         {"revision_id":"rev-invented","reason":"not supplied"}]}"#;
    let (svc, prompts) = service(reply);
    let request = ExtractionRequest {
        context: ctx(),
        purpose: "test".into(),
        evidence: vec![
            ("rev-ours".into(), OURS.into()),
            ("rev-theirs".into(), THEIRS.into()),
            ("rev-owner".into(), THEIRS.into()),
        ],
        policy_epoch: "1".into(),
        budget: budget(),
        project: Some(ProjectContext {
            name: "Shreenathji Chemicals".into(),
            description: "Operations of the Dahej plant.".into(),
            owner_items: vec!["rev-owner".into()],
        }),
    };
    let out = svc.run_extraction_lenient(&request).await.unwrap();

    let prompt = prompts.lock().unwrap()[0].clone();
    assert!(prompt.contains("PROJECT_DATA:"), "{prompt}");
    assert!(
        prompt.contains("Operations of the Dahej plant."),
        "{prompt}"
    );
    assert!(
        prompt.contains("not_about_project"),
        "the prompt asks for it"
    );
    assert!(
        prompt.find("PROJECT_DATA:") < prompt.find("EVIDENCE_DATA:"),
        "evidence stays last"
    );
    // claim-extraction v4.
    assert_eq!(out.record.prompt_version, "v4");

    assert_eq!(
        out.not_about_project
            .iter()
            .map(|n| (n.revision_id.as_str(), n.reason.as_str()))
            .collect::<Vec<_>>(),
        vec![("rev-theirs", "about the Kandla depot, another site")],
        "only supplied items can be set aside, never the owner's own"
    );
    assert_eq!(out.accepted.len(), 1, "{:?}", out.dropped);
    assert_eq!(out.accepted[0].temporary_id, "c1");
    assert!(
        out.dropped
            .iter()
            .any(|d| d.temporary_id == "c2" && d.reason.contains("not about this project")),
        "{:?}",
        out.dropped
    );
}

#[tokio::test]
async fn without_a_project_the_prompt_has_no_project_section() {
    let (svc, prompts) = service(
        r#"{"schema_version":"claim-extraction-v1","claims":[],"relationships":[],"needs_context":[]}"#,
    );
    let request = ExtractionRequest {
        context: ctx(),
        purpose: "test".into(),
        evidence: vec![("rev-ours".into(), OURS.into())],
        policy_epoch: "1".into(),
        budget: budget(),
        project: None,
    };
    let out = svc.run_extraction_lenient(&request).await.unwrap();
    assert!(out.not_about_project.is_empty());
    assert!(!prompts.lock().unwrap()[0].contains("PROJECT_DATA:"));
}

#[tokio::test]
async fn search_terms_come_from_the_name_and_description() {
    let (svc, prompts) = service(
        r#"```json
{"names":["SCB backend","Shreenathji"],"topics":["Dahej plant","reactor R-12"]}
```"#,
    );
    let out = svc
        .run_search_terms(&SearchTermsRequest {
            context: ctx(),
            purpose: "test".into(),
            policy_epoch: "1".into(),
            budget: budget(),
            project_name: "Shreenathji Chemicals".into(),
            description: "Operations of the Dahej plant (SCB backend).".into(),
        })
        .await
        .unwrap();
    let prompt = prompts.lock().unwrap()[0].clone();
    assert!(prompt.contains("Operations of the Dahej plant"), "{prompt}");
    assert_eq!(
        out.names,
        vec!["Shreenathji Chemicals", "SCB backend", "Shreenathji"],
        "the name always comes first"
    );
    assert_eq!(out.topics, vec!["Dahej plant", "reactor R-12"]);
    assert_eq!(out.record.prompt_id, "search-terms");
}

#[test]
fn search_terms_are_checked_before_use() {
    let raw = serde_json::json!({
        "names": ["SCB", "scb backend", "SCB Backend", "a very long name with far too many words in it",
                  "ghp_abcdefghijklmnopqrstuvwxyz0123456789", "Plant One", "Plant Two", "Plant Three",
                  "Plant Four"],
        "topics": ["chemical", 42, "Dahej  plant", "x".repeat(61)]
    });
    let (names, topics) = validate_search_terms("Shreenathji Chemicals", &raw.to_string());
    assert_eq!(
        names,
        vec![
            "Shreenathji Chemicals",
            "scb backend",
            "Plant One",
            "Plant Two"
        ],
        "too short, duplicate, too wordy, credential-shaped and extra names are dropped"
    );
    assert_eq!(topics, vec!["chemical", "Dahej plant"]);

    let (names, topics) = validate_search_terms("Big", "not json");
    assert!(
        names.is_empty(),
        "a name too short to search for is not a term"
    );
    assert!(topics.is_empty());
}
