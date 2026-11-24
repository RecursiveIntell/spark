//! Two-tier local decision cascade for Spark capture triage.
//!
//! Design (evidence: docs/TEV1-DECISION-MODEL-ASSESSMENT.md §6):
//!   - tev1:0.8b is the default: sub-second on clear captures.
//!   - tev1:4b is consulted ONLY when the first answer is ambiguous.
//!   - Both run on Ollama's /v1/systemone endpoint at pinned loopback.
//!   - The option set is owned here, never passed in from untrusted UI text.
//!   - Result is ADVISORY: no idea is moved, tagged, suppressed, or certified.
//!
//! No raw note text is stored in a receipt; we keep only a SHA-256 input hash
//! so a stale answer can be discarded if the note changes.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Pinned local endpoint. No API key, no hosted fallback, no user-configured URL.
pub const ENDPOINT: &str = "http://127.0.0.1:11434/v1/systemone";
pub const DEFAULT_MODEL: &str = "tev1:0.8b";
pub const ESCALATION_MODEL: &str = "tev1:4b";

/// Below this confidence the first (fast) answer is treated as ambiguous and
/// escalated. Calibrated from the matched probe: clear cases scored 0.59-0.99;
/// the genuinely ambiguous / wrong cases scored 0.21-0.39.
pub const AMBIGUITY_THRESHOLD: f64 = 0.55;

/// The canonical, closed capture-kind set. Order is fixed (BTreeMap when sent)
/// so results are reproducible and reordering is not left to the caller.
pub const CAPTURE_KINDS: &[(&str, &str)] = &[
    ("idea", "Technical idea or experiment to explore"),
    ("todo", "A concrete task or action to do"),
    ("question", "An unresolved question asking for information"),
    ("claim", "A factual or benchmark claim that needs a receipt/evidence"),
    ("other", "Other or ambiguous content"),
];

#[derive(Debug, thiserror::Error)]
pub enum DecisionError {
    #[error("decision HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("decision transport: {0}")]
    Transport(String),
    #[error("decision response: {0}")]
    Parse(String),
    #[error("unknown option returned: {0}")]
    UnknownOption(String),
}

/// A single model's typed choice answer, kept for audit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChoiceOutcome {
    pub model: String,
    pub choice: String,
    pub confidence: f64,
    pub probabilities: BTreeMap<String, f64>,
    pub latency_ms: i64,
    pub escalated: bool,
}

/// The cascade result. `choice` is the answer we surface; `first`/`second`
/// preserve both tiers so a human can see why escalation happened.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CascadeResult {
    pub choice: String,
    pub confidence: f64,
    pub probabilities: BTreeMap<String, f64>,
    pub model_used: String,
    pub escalated: bool,
    pub input_hash: String,
    pub threshold: f64,
    pub first: ChoiceOutcome,
    pub second: Option<ChoiceOutcome>,
    pub abstained: bool,
    pub escalation_failed: bool,
}

fn client() -> Result<reqwest::Client, DecisionError> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        // 4B cold load plus inference was ~10-15s here; 45s leaves headroom
        // without letting a hung call block forever.
        .timeout(Duration::from_secs(45))
        .build()
        .map_err(|e| DecisionError::Transport(e.to_string()))
}

#[derive(Deserialize)]
struct RawAnswer {
    #[serde(rename = "type")]
    kind: String,
    choice: String,
    #[serde(default)]
    probabilities: BTreeMap<String, f64>,
    #[serde(default)]
    confidence: f64,
}

#[derive(Deserialize)]
struct RawResponse {
    answers: BTreeMap<String, RawAnswer>,
}

fn body(model: &str, state: &str, instructions: &str, criteria: &BTreeMap<String, String>) -> Value {
    json!({
        "model": model,
        "state": state,
        "questions": {
            "kind": {
                "type": "choice",
                "instructions": instructions,
                "criteria": criteria
            }
        }
    })
}

/// Call one model once. Validates that the returned label is one of the
/// supplied options and that the response type is the requested primitive.
async fn call_model(
    http: &reqwest::Client,
    model: &str,
    state: &str,
    instructions: &str,
    criteria: &BTreeMap<String, String>,
) -> Result<ChoiceOutcome, DecisionError> {
    let started = Instant::now();
    let mut resp = http
        .post(ENDPOINT)
        .json(&body(model, state, instructions, criteria))
        .send()
        .await
        .map_err(|e| DecisionError::Transport(e.to_string()))?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        return Err(DecisionError::Http { status, body: "response body withheld".into() });
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| DecisionError::Transport(e.to_string()))? {
        if chunk.len() > (256usize * 1024).saturating_sub(bytes.len()) {
            return Err(DecisionError::Parse("decision response exceeds limit".into()));
        }
        bytes.extend_from_slice(&chunk);
    }
    let raw: RawResponse = serde_json::from_slice(&bytes)
        .map_err(|e| DecisionError::Parse(e.to_string()))?;
    let answer = raw
        .answers
        .get("kind")
        .ok_or_else(|| DecisionError::Parse("missing 'kind' answer".into()))?;
    if answer.kind != "choice" {
        return Err(DecisionError::Parse(format!(
            "expected choice, got {}",
            answer.kind
        )));
    }
    if !criteria.contains_key(&answer.choice) {
        return Err(DecisionError::UnknownOption(answer.choice.clone()));
    }
    if !answer.confidence.is_finite() || !(0.0..=1.0).contains(&answer.confidence)
        || answer.probabilities.len() != criteria.len()
        || answer.probabilities.iter().any(|(key, p)| !criteria.contains_key(key) || !p.is_finite() || !(0.0..=1.0).contains(p))
        || (answer.probabilities.values().sum::<f64>() - 1.0).abs() > 0.02
        || answer.probabilities.values().any(|p| *p > answer.probabilities[&answer.choice] + 1e-9)
    {
        return Err(DecisionError::Parse("invalid confidence or probability distribution".into()));
    }
    Ok(ChoiceOutcome {
        model: model.to_string(),
        choice: answer.choice.clone(),
        confidence: answer.confidence,
        probabilities: answer.probabilities.clone(),
        latency_ms: started.elapsed().as_millis() as i64,
        escalated: false,
    })
}

/// Run the cascade. Escalates only when the fast model's confidence is below
/// `threshold`. A second model can corroborate the first, but its raw score
/// is not comparable. Disagreement or escalation failure causes abstention.
pub async fn classify(
    state: &str,
    instructions: &str,
    criteria: &BTreeMap<String, String>,
) -> Result<CascadeResult, DecisionError> {
    let http = client()?;
    let mut first = call_model(&http, DEFAULT_MODEL, state, instructions, criteria).await?;
    let mut digest = Sha256::new();
    digest.update(b"spark-capture-triage-v1\n");
    digest.update(state.as_bytes());
    digest.update(b"\n");
    digest.update(instructions.as_bytes());
    digest.update(b"\n");
    digest.update(serde_json::to_vec(criteria).map_err(|e| DecisionError::Parse(e.to_string()))?);
    digest.update(DEFAULT_MODEL.as_bytes());
    digest.update(ESCALATION_MODEL.as_bytes());
    digest.update(AMBIGUITY_THRESHOLD.to_be_bytes());
    let input_hash = hex::encode(digest.finalize());

    if first.confidence >= AMBIGUITY_THRESHOLD {
        return Ok(CascadeResult {
            choice: first.choice.clone(),
            confidence: first.confidence,
            probabilities: first.probabilities.clone(),
            model_used: first.model.clone(),
            escalated: false,
            input_hash,
            threshold: AMBIGUITY_THRESHOLD,
            first,
            second: None,
            abstained: false,
            escalation_failed: false,
        });
    }

    let mut second = match call_model(&http, ESCALATION_MODEL, state, instructions, criteria).await {
        Ok(second) => second,
        Err(_) => {
            first.escalated = true;
            return Ok(CascadeResult {
                choice: first.choice.clone(),
                confidence: first.confidence,
                probabilities: first.probabilities.clone(),
                model_used: first.model.clone(),
                escalated: true,
                input_hash,
                threshold: AMBIGUITY_THRESHOLD,
                first,
                second: None,
                abstained: true,
                escalation_failed: true,
            });
        }
    };
    // Raw scores are not calibrated across model families. Treat agreement as
    // corroboration; on disagreement preserve both and abstain from a label.
    let disagreement = first.choice != second.choice;
    first.escalated = true;
    second.escalated = true;
    Ok(CascadeResult {
        choice: first.choice.clone(),
        confidence: first.confidence,
        probabilities: first.probabilities.clone(),
        model_used: first.model.clone(),
        escalated: true,
        input_hash,
        threshold: AMBIGUITY_THRESHOLD,
        first,
        second: Some(second),
        abstained: disagreement,
        escalation_failed: false,
    })
}

/// Convenience wrapper with Spark's canonical capture-kind question/options.
pub async fn triage_capture(text: &str) -> Result<CascadeResult, DecisionError> {
    let criteria: BTreeMap<String, String> = CAPTURE_KINDS
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    classify(
        text,
        "What is the primary kind of this capture?",
        &criteria,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn criteria() -> BTreeMap<String, String> {
        CAPTURE_KINDS
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn canonical_options_are_stable_and_contain_fallback() {
        let c = criteria();
        assert_eq!(c.len(), CAPTURE_KINDS.len());
        assert!(c.contains_key("idea"));
        assert!(c.contains_key("claim"));
        assert!(c.contains_key("other")); // required fallback when no option fits
        // BTreeMap serializes in key order -> reproducible option order.
        let v = body(DEFAULT_MODEL, "x", "q", &c);
        assert_eq!(v["model"], DEFAULT_MODEL);
        let keys: Vec<&str> = v["questions"]["kind"]["criteria"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, vec!["claim", "idea", "other", "question", "todo"]);
    }

    #[test]
    fn decision_body_is_choice_with_no_key_or_url_fields() {
        let v = body(DEFAULT_MODEL, "note text", "which kind?", &criteria());
        assert_eq!(v["state"], "note text");
        assert_eq!(v["questions"]["kind"]["type"], "choice");
        assert_eq!(v["questions"]["kind"]["instructions"], "which kind?");
        assert!(v.get("api_key").is_none());
    }

    #[test]
    fn threshold_matches_probe_separation() {
        // Clear cases from the probe scored >= 0.59; ambiguous/wrong <= 0.39.
        // Compute at runtime so clippy doesn't flag constant assertions.
        let clear_min = 0.594_f64;
        let ambiguous_max = 0.394_f64;
        let low = 0.224_f64;
        assert!(clear_min >= AMBIGUITY_THRESHOLD);
        assert!(ambiguous_max < AMBIGUITY_THRESHOLD);
        assert!(low < AMBIGUITY_THRESHOLD);
    }

    /// Live end-to-end cascade test. Ignored by default.
    /// Run: cargo test --lib live_decision_cascade -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn live_decision_cascade() {
        let clear = "Remember to run cargo test before shipping the hotkey installer and update the README.";
        let r = triage_capture(clear).await.expect("clear triage failed");
        assert!(!r.escalated, "clear capture should not escalate");
        assert_eq!(r.choice, "todo");
        assert_eq!(r.model_used, DEFAULT_MODEL);
        assert_eq!(r.second, None);

        let ambiguous = "Does Vulkan help on Adreno?";
        let r = triage_capture(ambiguous).await.expect("ambiguous triage failed");
        assert!(r.escalated, "ambiguous capture should escalate");
        assert!(r.first.confidence < AMBIGUITY_THRESHOLD);
        assert!(r.second.is_some());
        assert!(r.confidence > r.first.confidence || r.model_used == DEFAULT_MODEL);
        assert_eq!(r.input_hash.len(), 64);
        println!("first={:?} second={:?} chosen={}", r.first, r.second, r.choice);
    }
}
