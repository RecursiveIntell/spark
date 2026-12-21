//! Portable context pack v1.
//!
//! A self-describing JSON bundle assembled from one Spark idea and the evidence
//! Spark recorded about it (summaries and follow-up turns). The pack carries
//! provenance (source revision + SHA-256 of the exact input text) and never
//! promotes stale, truncated or legacy-provenance evidence to "current": such
//! items are excluded or flagged, and the manifest says the pack is incomplete
//! with the exact reasons.
//!
//! It is plain JSON with a manifest and a SHA-256 digest, so a generic agent can
//! consume it without Spark or Ares. Spark contributes context only; it does
//! not grant authority.

use crate::db::Db;
use crate::models::Idea;
use crate::prompts;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const SCHEMA_VERSION: &str = "spark.context_pack/v1";

/// Optional, caller-supplied framing. The pack never invents goals, constraints,
/// assumptions or inferences: whatever is not supplied stays empty.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PackHints {
    #[serde(default)]
    pub goals: Vec<String>,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub assumptions: Vec<String>,
    #[serde(default)]
    pub inferences: Vec<String>,
    #[serde(default)]
    pub unresolved_questions: Vec<String>,
    #[serde(default)]
    pub candidate_actions: Vec<String>,
    #[serde(default)]
    pub acceptance_gates: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    Summary,
    FollowUp,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PrimaryInput {
    pub idea_id: String,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub source: String,
    pub created_at: String,
    /// Spark's revision marker for the idea: `updated_at`.
    pub revision: String,
    pub input_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EvidenceRef {
    pub kind: EvidenceKind,
    pub id: String,
    /// `ok` or `truncated` (the provider ended without its terminal marker).
    pub status: String,
    /// Only evidence bound to the current revision and exact input text is included.
    pub freshness: String,
    pub source_revision: String,
    pub input_sha256: String,
    pub provider: String,
    pub model: String,
    pub prompt_hash: String,
    pub created_at: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema_version: String,
    pub pack_id: String,
    pub generated_at: String,
    pub source_idea_id: String,
    pub source_revision: String,
    pub input_sha256: String,
    pub evidence_count: usize,
    /// `complete` or `incomplete`.
    pub completeness: String,
    pub incomplete_reasons: Vec<String>,
    /// `sha256:<hex>` over the canonical JSON of this pack with `digest` empty.
    pub digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ContextPackV1 {
    pub manifest: Manifest,
    pub primary_inputs: Vec<PrimaryInput>,
    pub evidence_refs: Vec<EvidenceRef>,
    pub goals: Vec<String>,
    pub constraints: Vec<String>,
    pub assumptions: Vec<String>,
    pub inferences: Vec<String>,
    pub unresolved_questions: Vec<String>,
    pub candidate_actions: Vec<String>,
    pub acceptance_gates: Vec<String>,
}

/// The canonical text Spark sends to a model for an idea (`prompts::summary_source`).
pub fn canonical_input(idea: &Idea) -> String {
    canonical_text(&idea.title, &idea.body)
}

fn canonical_text(title: &str, body: &str) -> String {
    if title.is_empty() {
        body.to_owned()
    } else {
        format!("{title}\n\n{body}")
    }
}

/// SHA-256 over the canonical JSON of `pack` with the manifest digest emptied.
pub fn pack_digest(pack: &ContextPackV1) -> Result<String, String> {
    let mut copy = pack.clone();
    copy.manifest.digest.clear();
    let bytes = serde_json::to_vec(&copy).map_err(|e| e.to_string())?;
    Ok(format!("sha256:{}", hex::encode(Sha256::digest(&bytes))))
}

/// Verify the typed v1 digest and internal evidence bindings, not producer identity.
/// A consistent self-reported pack does not prove the underlying evidence is true.
pub fn verify_context_pack(pack: &ContextPackV1) -> Result<(), String> {
    let expected = pack_digest(pack)?;
    if pack.manifest.digest != expected {
        return Err(format!(
            "context pack digest mismatch: manifest {}, recomputed {expected}",
            pack.manifest.digest
        ));
    }
    let manifest = &pack.manifest;
    if manifest.schema_version != SCHEMA_VERSION {
        return Err("unsupported context pack schema".into());
    }
    let [primary] = pack.primary_inputs.as_slice() else {
        return Err("v1 context pack must contain exactly one primary input".into());
    };
    let input_hash = prompts::input_hash(&canonical_text(&primary.title, &primary.body));
    if primary.idea_id != manifest.source_idea_id
        || primary.revision != manifest.source_revision
        || primary.input_sha256 != input_hash
        || manifest.input_sha256 != input_hash
    {
        return Err("primary input does not match manifest provenance".into());
    }
    if manifest.evidence_count != pack.evidence_refs.len() {
        return Err("manifest evidence count does not match pack".into());
    }
    let mut seen = std::collections::HashSet::new();
    for evidence in &pack.evidence_refs {
        let kind = match &evidence.kind {
            EvidenceKind::Summary => "summary",
            EvidenceKind::FollowUp => "followup",
        };
        if evidence.id.is_empty() || !seen.insert((kind, evidence.id.as_str())) {
            return Err("invalid or duplicate evidence identity".into());
        }
        if evidence.freshness != "current"
            || evidence.source_revision != manifest.source_revision
            || evidence.input_sha256 != input_hash
        {
            return Err("evidence does not match current input provenance".into());
        }
    }
    let complete = manifest.incomplete_reasons.is_empty()
        && pack.evidence_refs.iter().all(|evidence| evidence.status == "ok");
    let valid_completeness = match manifest.completeness.as_str() {
        "complete" => complete,
        "incomplete" => !manifest.incomplete_reasons.is_empty(),
        _ => false,
    };
    if !valid_completeness {
        return Err("inconsistent context pack completeness".into());
    }
    Ok(())
}

/// Assemble a pack for one idea. Evidence that cannot be tied to the current
/// revision and exact input text is excluded and recorded as a reason; a
/// truncated current-turn item is kept but flagged and makes the pack incomplete.
pub fn build_context_pack(
    db: &Db,
    idea_id: &str,
    hints: &PackHints,
    generated_at: &str,
) -> Result<ContextPackV1, String> {
    let idea = db
        .get_idea(idea_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("idea {idea_id} was not found"))?;
    let text = canonical_input(&idea);
    let input_sha256 = prompts::input_hash(&text);
    let revision = idea.updated_at.clone();

    let mut evidence = Vec::new();
    let mut reasons: Vec<String> = Vec::new();
    let mut unresolved: Vec<String> = hints.unresolved_questions.clone();

    for summary in db.list_summaries(idea_id).map_err(|e| e.to_string())? {
        let bound = summary.source_revision.as_deref() == Some(revision.as_str())
            && summary.input_sha256.as_deref() == Some(input_sha256.as_str());
        if !bound {
            reasons.push(format!(
                "summary {} excluded: not bound to the current revision and input hash",
                summary.id
            ));
            continue;
        }
        if summary.status != "ok" {
            reasons.push(format!(
                "summary {} is {} (not a complete generation)",
                summary.id, summary.status
            ));
        }
        evidence.push(EvidenceRef {
            kind: EvidenceKind::Summary,
            id: summary.id,
            status: summary.status,
            freshness: "current".into(),
            source_revision: revision.clone(),
            input_sha256: input_sha256.clone(),
            provider: summary.provider,
            model: summary.model,
            prompt_hash: summary.prompt_hash,
            created_at: summary.created_at,
            content: summary.content,
        });
    }

    for turn in db.list_followups(idea_id).map_err(|e| e.to_string())? {
        let bound = turn.source_revision.as_deref() == Some(revision.as_str())
            && turn.input_sha256.as_deref() == Some(input_sha256.as_str());
        if !bound {
            reasons.push(format!(
                "follow-up {} excluded: not bound to the current revision and input hash",
                turn.id
            ));
            continue;
        }
        if turn.status != "ok" || turn.answer.trim().is_empty() {
            reasons.push(format!(
                "follow-up {} is unresolved (status {})",
                turn.id, turn.status
            ));
            if !turn.question.trim().is_empty() {
                unresolved.push(turn.question.clone());
            }
        }
        evidence.push(EvidenceRef {
            kind: EvidenceKind::FollowUp,
            id: turn.id,
            status: turn.status,
            freshness: "current".into(),
            source_revision: revision.clone(),
            input_sha256: input_sha256.clone(),
            provider: turn.provider,
            model: turn.model,
            prompt_hash: turn.prompt_hash,
            created_at: turn.created_at,
            content: format!("Q: {}\nA: {}", turn.question, turn.answer),
        });
    }

    let completeness = if reasons.is_empty() {
        "complete".to_string()
    } else {
        "incomplete".to_string()
    };

    let mut pack = ContextPackV1 {
        manifest: Manifest {
            schema_version: SCHEMA_VERSION.into(),
            pack_id: uuid::Uuid::new_v4().to_string(),
            generated_at: generated_at.into(),
            source_idea_id: idea.id.clone(),
            source_revision: revision.clone(),
            input_sha256: input_sha256.clone(),
            evidence_count: evidence.len(),
            completeness,
            incomplete_reasons: reasons,
            digest: String::new(),
        },
        primary_inputs: vec![PrimaryInput {
            idea_id: idea.id.clone(),
            title: idea.title.clone(),
            body: idea.body.clone(),
            tags: idea.tags.clone(),
            source: idea.source.clone(),
            created_at: idea.created_at.clone(),
            revision,
            input_sha256,
        }],
        evidence_refs: evidence,
        goals: hints.goals.clone(),
        constraints: hints.constraints.clone(),
        assumptions: hints.assumptions.clone(),
        inferences: hints.inferences.clone(),
        unresolved_questions: unresolved,
        candidate_actions: hints.candidate_actions.clone(),
        acceptance_gates: hints.acceptance_gates.clone(),
    };
    pack.manifest.digest = pack_digest(&pack)?;
    Ok(pack)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_memory;
    use crate::models::{FollowUp, Summary};

    fn seeded() -> (Db, Idea) {
        let db = open_memory().unwrap();
        let idea = db
            .create_idea(None, "Plan the import", "Read only files.", &[], "app")
            .unwrap();
        (db, idea)
    }

    fn summary(idea: &Idea, id: &str, status: &str, bound: bool) -> Summary {
        Summary {
            id: id.into(),
            idea_id: idea.id.clone(),
            input_sha256: bound.then(|| prompts::input_hash(&canonical_input(idea))),
            source_revision: bound.then(|| idea.updated_at.clone()),
            mode: "distill".into(),
            provider: "ollama".into(),
            model: "qwen".into(),
            prompt_hash: "ph".into(),
            content: "distilled".into(),
            tokens_in: None,
            tokens_out: None,
            latency_ms: 1,
            created_at: "2026-12-19T00:00:00Z".into(),
            status: status.into(),
        }
    }

    fn followup(idea: &Idea, id: &str, seq: i64, status: &str, answer: &str) -> FollowUp {
        FollowUp {
            id: id.into(),
            idea_id: idea.id.clone(),
            seq,
            question: format!("question {seq}"),
            answer: answer.into(),
            status: status.into(),
            source_revision: Some(idea.updated_at.clone()),
            input_sha256: Some(prompts::input_hash(&canonical_input(idea))),
            provider: "ollama".into(),
            model: "qwen".into(),
            prompt_hash: "ph".into(),
            tokens_in: None,
            tokens_out: None,
            latency_ms: 1,
            created_at: "2026-12-19T00:00:00Z".into(),
        }
    }

    #[test]
    fn a_current_pack_is_complete_and_its_digest_verifies() {
        let (db, idea) = seeded();
        db.insert_summary(&summary(&idea, "s1", "ok", true))
            .unwrap();
        db.append_followup(&followup(&idea, "f1", 1, "ok", "yes"), 0)
            .unwrap();
        let pack = build_context_pack(&db, &idea.id, &PackHints::default(), "2026-12-19T00:00:00Z")
            .unwrap();
        assert_eq!(pack.manifest.completeness, "complete");
        assert_eq!(pack.manifest.incomplete_reasons, Vec::<String>::new());
        assert_eq!(pack.evidence_refs.len(), 2);
        assert!(pack.manifest.digest.starts_with("sha256:"));
        verify_context_pack(&pack).unwrap();
    }

    #[test]
    fn stale_or_legacy_evidence_is_excluded_and_recorded_never_promoted() {
        let (db, idea) = seeded();
        db.insert_summary(&summary(&idea, "legacy", "ok", false))
            .unwrap();
        let pack = build_context_pack(&db, &idea.id, &PackHints::default(), "2026-12-19T00:00:00Z")
            .unwrap();
        assert_eq!(pack.evidence_refs.len(), 0);
        assert_eq!(pack.manifest.completeness, "incomplete");
        assert!(pack
            .manifest
            .incomplete_reasons
            .iter()
            .any(|r| r.contains("legacy")));
        verify_context_pack(&pack).unwrap();
    }

    #[test]
    fn a_changed_revision_makes_earlier_summaries_stale() {
        let (db, idea) = seeded();
        db.insert_summary(&summary(&idea, "s1", "ok", true))
            .unwrap();
        db.update_idea(crate::db::IdeaUpdate {
            id: &idea.id,
            title: "Plan the import",
            body: "Read only files. Ship today.",
            tags: &[],
            cluster_id: None,
            pinned: false,
            expected_updated_at: &idea.updated_at,
        })
        .unwrap();
        let pack = build_context_pack(&db, &idea.id, &PackHints::default(), "2026-12-19T00:00:00Z")
            .unwrap();
        assert_eq!(pack.evidence_refs, Vec::new());
        assert_eq!(pack.manifest.completeness, "incomplete");
        assert!(pack
            .manifest
            .incomplete_reasons
            .iter()
            .any(|r| r.contains("s1")));
    }

    #[test]
    fn a_truncated_current_summary_is_kept_but_flagged_incomplete() {
        let (db, idea) = seeded();
        db.insert_summary(&summary(&idea, "s1", "truncated", true))
            .unwrap();
        let pack = build_context_pack(&db, &idea.id, &PackHints::default(), "2026-12-19T00:00:00Z")
            .unwrap();
        assert_eq!(pack.evidence_refs.len(), 1);
        assert_eq!(pack.evidence_refs[0].status, "truncated");
        assert_eq!(pack.manifest.completeness, "incomplete");
    }

    #[test]
    fn an_unresolved_followup_question_is_surfaced_and_flagged() {
        let (db, idea) = seeded();
        db.append_followup(&followup(&idea, "f1", 1, "truncated", ""), 0)
            .unwrap();
        let pack = build_context_pack(&db, &idea.id, &PackHints::default(), "2026-12-19T00:00:00Z")
            .unwrap();
        assert_eq!(pack.manifest.completeness, "incomplete");
        assert_eq!(pack.unresolved_questions, vec!["question 1".to_string()]);
        verify_context_pack(&pack).unwrap();
    }

    #[test]
    fn digest_detects_tampering_and_hints_are_not_invented() {
        let (db, idea) = seeded();
        let hints = PackHints {
            goals: vec!["ship".into()],
            ..PackHints::default()
        };
        let mut pack = build_context_pack(&db, &idea.id, &hints, "2026-12-19T00:00:00Z").unwrap();
        assert_eq!(pack.goals, vec!["ship".to_string()]);
        assert!(pack.constraints.is_empty());
        assert!(pack.assumptions.is_empty());
        assert!(pack.inferences.is_empty());
        assert!(pack.candidate_actions.is_empty());
        assert!(pack.acceptance_gates.is_empty());
        pack.primary_inputs[0].body.push_str(" tampered");
        let err = verify_context_pack(&pack).unwrap_err();
        assert!(err.contains("digest mismatch"));
    }

    #[test]
    fn rehashed_inconsistent_packs_are_refused() {
        let (db, idea) = seeded();
        db.insert_summary(&summary(&idea, "s1", "ok", true))
            .unwrap();
        let pack = build_context_pack(&db, &idea.id, &PackHints::default(), "2026-12-19T00:00:00Z")
            .unwrap();
        let edits: [fn(&mut ContextPackV1); 10] = [
            |p| p.manifest.schema_version = "spark.context_pack/v2".into(),
            |p| p.primary_inputs.clear(),
            |p| p.primary_inputs[0].body.push_str(" changed"),
            |p| p.manifest.source_idea_id = "other".into(),
            |p| p.manifest.source_revision = "older".into(),
            |p| p.manifest.evidence_count += 1,
            |p| p.evidence_refs[0].freshness = "stale".into(),
            |p| p.evidence_refs[0].input_sha256 = "different".into(),
            |p| p.evidence_refs[0].status = "truncated".into(),
            |p| {
                let duplicate = p.evidence_refs[0].clone();
                p.evidence_refs.push(duplicate);
                p.manifest.evidence_count += 1;
            },
        ];
        for edit in edits {
            let mut altered = pack.clone();
            edit(&mut altered);
            altered.manifest.digest = pack_digest(&altered).unwrap();
            assert!(verify_context_pack(&altered).is_err());
        }
    }

    #[test]
    fn v1_rejects_unknown_fields_instead_of_ignoring_unbound_data() {
        let (db, idea) = seeded();
        let pack = build_context_pack(&db, &idea.id, &PackHints::default(), "2026-12-19T00:00:00Z")
            .unwrap();
        let mut json = serde_json::to_value(&pack).unwrap();
        json["manifest"]["extra"] = serde_json::json!("not covered");
        assert!(serde_json::from_value::<ContextPackV1>(json).is_err());
        let mut json = serde_json::to_value(&pack).unwrap();
        json["extra"] = serde_json::json!("not covered");
        assert!(serde_json::from_value::<ContextPackV1>(json).is_err());
    }

    #[test]
    fn an_unknown_idea_is_an_error_not_an_empty_pack() {
        let (db, _) = seeded();
        let err = build_context_pack(&db, "nope", &PackHints::default(), "x").unwrap_err();
        assert!(err.contains("not found"));
    }
}
