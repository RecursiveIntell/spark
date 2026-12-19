//! Follow-up questions about a single idea.
//!
//! One conversation per idea. Each saved turn is a question and the model's
//! complete answer, written together in one transaction after the stream
//! finishes, so a cancelled, failed or empty generation leaves nothing behind.
//!
//! Both transports (desktop command and phone bridge) call `prepare` and
//! `finish`, so they resolve the same context, send the same request and store
//! the same row.
//!
//! What the model sees: the idea's current saved text, the most recent turns
//! of the conversation (oldest first), and the new question. A turn asked
//! about an earlier version of the note is labelled as such; an incomplete
//! answer is labelled incomplete. Nothing else in the notebook is sent.
//!
//! Provider handling (streaming, terminal detection, cancellation) is the
//! existing `llm` module. The Libraries `llm-pipeline` crate was considered
//! and not used here: its streaming OpenAI path does not report a missing
//! terminal marker and it has no mid-stream cancellation, both of which
//! Spark relies on.

use crate::db::{Db, FollowUpWrite};
use crate::llm::{ChatOutcome, ChatRequest, ChatTurn};
use crate::models::{FollowUp, Idea, Provider, Settings};
use crate::prompts;
use sha2::{Digest, Sha256};

/// Longest question accepted, in characters.
pub const MAX_QUESTION_CHARS: usize = 2000;
/// Earlier turns sent with a new question. Older turns stay saved and visible
/// but are not sent, which bounds the request size.
pub const MAX_CONTEXT_TURNS: usize = 6;
/// Concurrent follow-up runs one bridge will accept.
pub const MAX_BRIDGE_RUNS: usize = 4;

const FOLLOWUP_PROMPT: &str = "\
You are Spark, helping the author think through one of their own idea notes.
The note is given first. Then the author asks follow-up questions about it.
- Answer the question that was asked, directly and concisely.
- Ground answers in the note. Say clearly when something is not in the note, \
and label your own suggestions, inferences or outside knowledge as such.
- If the question is ambiguous, or needs information the note does not have, \
say what is missing and ask one short clarifying question instead of guessing.
- Earlier turns may have been asked about an earlier version of the note; \
the note shown now is the current version and wins where they differ.";

pub fn system_prompt(note: &str) -> String {
    format!(
        "{FOLLOWUP_PROMPT}\n\n{}\n\n<note>\n{note}\n</note>",
        prompts::evidence_rule()
    )
}

/// Stable hash of the follow-up instructions (not the note), stored per turn.
pub fn prompt_hash() -> String {
    let mut h = Sha256::new();
    h.update(b"spark-followup-v1\n");
    h.update(FOLLOWUP_PROMPT.as_bytes());
    h.update(b"\n");
    h.update(prompts::evidence_rule().as_bytes());
    hex::encode(h.finalize())[..16].to_string()
}

/// The note text exactly as sent to the model.
pub fn note_text(idea: &Idea) -> String {
    prompts::summary_source(idea, None).0
}

/// Earlier turns as chat history, newest `MAX_CONTEXT_TURNS`, oldest first.
pub fn history(turns: &[FollowUp], current_revision: &str) -> Vec<ChatTurn> {
    let start = turns.len().saturating_sub(MAX_CONTEXT_TURNS);
    let mut out = Vec::with_capacity((turns.len() - start) * 2);
    for t in &turns[start..] {
        let question = if t.source_revision.as_deref() == Some(current_revision) {
            t.question.clone()
        } else {
            format!("[Asked about an earlier version of the note]\n{}", t.question)
        };
        let answer = if t.status == "truncated" {
            format!("{}\n[This answer was cut off and is incomplete]", t.answer)
        } else {
            t.answer.clone()
        };
        out.push(ChatTurn { role: "user", content: question });
        out.push(ChatTurn { role: "assistant", content: answer });
    }
    out
}

/// Validate and normalise a question. Errors are user-facing.
pub fn clean_question(raw: &str) -> Result<String, String> {
    let q = raw.trim();
    if q.is_empty() {
        return Err("Type a question first".into());
    }
    if q.chars().count() > MAX_QUESTION_CHARS {
        return Err(format!("Questions are limited to {MAX_QUESTION_CHARS} characters"));
    }
    Ok(q.to_string())
}

/// Everything resolved before the model is called. The model name may still
/// be empty; the caller fills it from the provider's model list if so.
pub struct Prepared {
    pub idea_id: String,
    pub question: String,
    pub provider: Provider,
    pub model: Option<String>,
    pub source_revision: String,
    pub input_sha256: String,
    /// Sequence number of the last turn the model is shown.
    pub after_seq: i64,
    pub system: String,
    pub history: Vec<ChatTurn>,
}

impl Prepared {
    pub fn request(&self, model: String) -> ChatRequest {
        ChatRequest {
            system: self.system.clone(),
            history: self.history.clone(),
            user: self.question.clone(),
            model,
            temperature: 0.3,
        }
    }
}

/// Same precedence as summaries: explicit > active model for the active
/// provider > provider default.
fn choose_model(requested: Option<String>, p: &Provider, settings: &Settings) -> Option<String> {
    requested
        .filter(|m| !m.trim().is_empty())
        .or_else(|| {
            (p.id == settings.active_provider_id && !settings.active_model.is_empty())
                .then(|| settings.active_model.clone())
        })
        .or_else(|| (!p.default_model.is_empty()).then(|| p.default_model.clone()))
}

/// Typed failure so each transport can map it to its own status code.
#[derive(Debug, PartialEq, Eq)]
pub enum PrepareError {
    BadRequest(String),
    NotFound(String),
    Conflict(String),
    Internal(String),
}

impl std::fmt::Display for PrepareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadRequest(m) | Self::NotFound(m) | Self::Conflict(m) | Self::Internal(m) => f.write_str(m),
        }
    }
}

pub fn prepare(
    db: &Db,
    idea_id: &str,
    question: &str,
    provider_id: Option<String>,
    model: Option<String>,
) -> Result<Prepared, PrepareError> {
    let question = clean_question(question).map_err(PrepareError::BadRequest)?;
    let internal = |e: rusqlite::Error| PrepareError::Internal(format!("database error: {e}"));
    let settings = db.get_settings().map_err(internal)?;
    let provider_id = provider_id.unwrap_or_else(|| settings.active_provider_id.clone());
    let provider = db
        .get_provider(&provider_id)
        .map_err(internal)?
        .ok_or_else(|| PrepareError::NotFound("provider not found".into()))?;
    if !provider.enabled {
        return Err(PrepareError::Conflict("provider is disabled".into()));
    }
    let idea = db
        .get_idea(idea_id)
        .map_err(internal)?
        .ok_or_else(|| PrepareError::NotFound("idea not found".into()))?;
    let note = note_text(&idea);
    if note.trim().is_empty() {
        return Err(PrepareError::BadRequest("This idea is empty; write something before asking about it".into()));
    }
    let turns = db.list_followups(idea_id).map_err(internal)?;
    let after_seq = turns.last().map(|t| t.seq).unwrap_or(0);
    Ok(Prepared {
        idea_id: idea.id.clone(),
        question,
        model: choose_model(model, &provider, &settings),
        provider,
        source_revision: idea.updated_at.clone(),
        input_sha256: prompts::input_hash(&note),
        after_seq,
        system: system_prompt(&note),
        history: history(&turns, &idea.updated_at),
    })
}

/// Store a finished generation. An empty answer is refused and nothing is
/// written. A turn saved by another device meanwhile is reported, not merged.
pub fn finish(
    db: &Db,
    p: &Prepared,
    model: String,
    out: ChatOutcome,
    latency_ms: i64,
) -> Result<FollowUp, String> {
    if out.content.trim().is_empty() {
        return Err("Model returned no answer; nothing was saved".into());
    }
    let turn = FollowUp {
        id: uuid::Uuid::new_v4().to_string(),
        idea_id: p.idea_id.clone(),
        seq: 0,
        question: p.question.clone(),
        answer: out.content,
        status: if out.truncated { "truncated".into() } else { "ok".into() },
        source_revision: Some(p.source_revision.clone()),
        input_sha256: Some(p.input_sha256.clone()),
        provider: p.provider.name.clone(),
        model,
        prompt_hash: prompt_hash(),
        tokens_in: out.tokens_in,
        tokens_out: out.tokens_out,
        latency_ms,
        created_at: time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string()),
    };
    match db.append_followup(&turn, p.after_seq) {
        Ok(FollowUpWrite::Stored(t)) => Ok(*t),
        Ok(FollowUpWrite::Moved) => Err(
            "Another follow-up on this idea was saved while this one was running, so this answer was not saved. Ask again to include it.".into(),
        ),
        Ok(FollowUpWrite::Missing) => Err("This idea was deleted; the answer was not saved".into()),
        Err(e) => Err(format!("could not save the answer: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_memory;

    fn outcome(text: &str, truncated: bool) -> ChatOutcome {
        ChatOutcome { content: text.into(), tokens_in: Some(10), tokens_out: Some(5), truncated }
    }

    fn idea(db: &Db, body: &str) -> Idea {
        db.create_idea(Some("inbox"), "Title", body, &[], "app").unwrap()
    }

    /// Two real turns through the local Ollama: the second question depends on
    /// the first answer. Ignored by default; run with
    ///   SPARK_LIVE_MODEL=qwen3.5:4b cargo test --lib -- --ignored live_followup
    #[tokio::test]
    #[ignore]
    async fn live_followup_two_turns() {
        let model = std::env::var("SPARK_LIVE_MODEL").unwrap_or_else(|_| "qwen3.5:4b".into());
        let db = open_memory().unwrap();
        let a = db.create_idea(Some("inbox"), "Garden sensor", "Solar-powered soil moisture sensor using an ESP32 and LoRa. Not sure about battery size.", &[], "app").unwrap();
        for q in ["What radio does the note say it uses? One word.", "Repeat your previous answer in lowercase only."] {
            let p = prepare(&db, &a.id, q, None, Some(model.clone())).unwrap();
            let started = std::time::Instant::now();
            let out = crate::llm::chat(&p.provider, &p.request(model.clone()), |_| {}, || false).await.unwrap();
            let t = finish(&db, &p, model.clone(), out, started.elapsed().as_millis() as i64).unwrap();
            println!("Q{} ({} ms, {}): {}\n=> {}", t.seq, t.latency_ms, t.status, t.question, t.answer.trim());
        }
        let turns = db.list_followups(&a.id).unwrap();
        assert_eq!(turns.len(), 2);
        assert!(turns[0].answer.to_lowercase().contains("lora"), "{:?}", turns[0].answer);
    }

    #[test]
    fn question_bounds() {
        assert!(clean_question("   ").is_err());
        assert_eq!(clean_question("  why?  ").unwrap(), "why?");
        assert!(clean_question(&"x".repeat(MAX_QUESTION_CHARS)).is_ok());
        assert!(clean_question(&"x".repeat(MAX_QUESTION_CHARS + 1)).is_err());
    }

    #[test]
    fn prepare_sends_only_this_note_and_its_turns() {
        let db = open_memory().unwrap();
        let a = idea(&db, "alpha body");
        let b = idea(&db, "SECRET other note");
        let p = prepare(&db, &a.id, "what next?", None, Some("m".into())).unwrap();
        let req = p.request("m".into());
        let all = format!("{}{:?}{}", req.system, req.history, req.user);
        assert!(all.contains("alpha body"));
        assert!(!all.contains("SECRET"), "another idea leaked: {all}");
        assert_eq!(p.after_seq, 0);
        assert_eq!(p.source_revision, a.updated_at);
        let _ = b;
    }

    #[test]
    fn turns_append_in_order_and_feed_the_next_question() {
        let db = open_memory().unwrap();
        let a = idea(&db, "body");
        let p1 = prepare(&db, &a.id, "q1", None, Some("m".into())).unwrap();
        let t1 = finish(&db, &p1, "m".into(), outcome("a1", false), 1).unwrap();
        assert_eq!(t1.seq, 1);
        let p2 = prepare(&db, &a.id, "q2", None, Some("m".into())).unwrap();
        assert_eq!(p2.after_seq, 1);
        assert_eq!(p2.history, vec![
            ChatTurn { role: "user", content: "q1".into() },
            ChatTurn { role: "assistant", content: "a1".into() },
        ]);
        let t2 = finish(&db, &p2, "m".into(), outcome("a2", false), 1).unwrap();
        assert_eq!(t2.seq, 2);
        let all = db.list_followups(&a.id).unwrap();
        assert_eq!(all.iter().map(|t| t.question.as_str()).collect::<Vec<_>>(), ["q1", "q2"]);
    }

    #[test]
    fn empty_answer_is_not_saved() {
        let db = open_memory().unwrap();
        let a = idea(&db, "body");
        let p = prepare(&db, &a.id, "q", None, Some("m".into())).unwrap();
        assert!(finish(&db, &p, "m".into(), outcome("  \n", false), 1).is_err());
        assert!(db.list_followups(&a.id).unwrap().is_empty());
    }

    #[test]
    fn truncated_answer_is_saved_as_truncated_and_labelled_in_history() {
        let db = open_memory().unwrap();
        let a = idea(&db, "body");
        let p = prepare(&db, &a.id, "q", None, Some("m".into())).unwrap();
        let t = finish(&db, &p, "m".into(), outcome("half", true), 1).unwrap();
        assert_eq!(t.status, "truncated");
        let next = prepare(&db, &a.id, "q2", None, Some("m".into())).unwrap();
        assert!(next.history[1].content.contains("incomplete"));
    }

    #[test]
    fn concurrent_turn_is_rejected_not_interleaved() {
        let db = open_memory().unwrap();
        let a = idea(&db, "body");
        let phone = prepare(&db, &a.id, "from phone", None, Some("m".into())).unwrap();
        let desk = prepare(&db, &a.id, "from desk", None, Some("m".into())).unwrap();
        finish(&db, &desk, "m".into(), outcome("d", false), 1).unwrap();
        let err = finish(&db, &phone, "m".into(), outcome("p", false), 1).unwrap_err();
        assert!(err.contains("not saved"), "{err}");
        assert_eq!(db.list_followups(&a.id).unwrap().len(), 1);
    }

    #[test]
    fn deleted_idea_rejects_the_answer_and_cascades() {
        let db = open_memory().unwrap();
        let a = idea(&db, "body");
        let p = prepare(&db, &a.id, "q", None, Some("m".into())).unwrap();
        finish(&db, &p, "m".into(), outcome("a", false), 1).unwrap();
        let p2 = prepare(&db, &a.id, "q2", None, Some("m".into())).unwrap();
        db.delete_idea(&a.id).unwrap();
        assert!(finish(&db, &p2, "m".into(), outcome("a2", false), 1).is_err());
        assert!(db.list_followups(&a.id).unwrap().is_empty());
    }

    #[test]
    fn edited_note_marks_older_turns_and_sends_the_new_text() {
        let db = open_memory().unwrap();
        let a = idea(&db, "old body");
        let p = prepare(&db, &a.id, "q1", None, Some("m".into())).unwrap();
        finish(&db, &p, "m".into(), outcome("a1", false), 1).unwrap();
        db.update_idea(crate::db::IdeaUpdate {
            id: &a.id, title: "Title", body: "new body", tags: &[], cluster_id: Some("inbox"),
            pinned: false, expected_updated_at: &a.updated_at,
        }).unwrap();
        let p2 = prepare(&db, &a.id, "q2", None, Some("m".into())).unwrap();
        assert!(p2.system.contains("new body") && !p2.system.contains("old body"));
        assert!(p2.history[0].content.starts_with("[Asked about an earlier version"));
        assert_ne!(p2.source_revision, a.updated_at);
    }

    #[test]
    fn history_is_bounded_to_recent_turns() {
        let db = open_memory().unwrap();
        let a = idea(&db, "body");
        for i in 0..(MAX_CONTEXT_TURNS + 3) {
            let p = prepare(&db, &a.id, &format!("q{i}"), None, Some("m".into())).unwrap();
            finish(&db, &p, "m".into(), outcome(&format!("a{i}"), false), 1).unwrap();
        }
        let p = prepare(&db, &a.id, "last", None, Some("m".into())).unwrap();
        assert_eq!(p.history.len(), MAX_CONTEXT_TURNS * 2);
        assert_eq!(p.history[0].content, "q3");
        assert_eq!(db.list_followups(&a.id).unwrap().len(), MAX_CONTEXT_TURNS + 3);
    }

    #[test]
    fn clear_removes_only_that_ideas_conversation() {
        let db = open_memory().unwrap();
        let a = idea(&db, "a");
        let b = idea(&db, "b");
        for id in [&a.id, &b.id] {
            let p = prepare(&db, id, "q", None, Some("m".into())).unwrap();
            finish(&db, &p, "m".into(), outcome("x", false), 1).unwrap();
        }
        assert_eq!(db.clear_followups(&a.id).unwrap(), 1);
        assert!(db.list_followups(&a.id).unwrap().is_empty());
        assert_eq!(db.list_followups(&b.id).unwrap().len(), 1);
    }

    #[test]
    fn disabled_provider_and_empty_note_are_refused_before_dispatch() {
        let db = open_memory().unwrap();
        let empty = db.create_idea(Some("inbox"), "", "  ", &[], "app").unwrap();
        assert!(matches!(prepare(&db, &empty.id, "q", None, None), Err(PrepareError::BadRequest(_))));
        let a = idea(&db, "body");
        let mut p = db.get_provider("ollama").unwrap().unwrap();
        p.enabled = false;
        db.upsert_provider(&p).unwrap();
        assert!(matches!(prepare(&db, &a.id, "q", Some("ollama".into()), None), Err(PrepareError::Conflict(_))));
    }

    #[test]
    fn request_messages_are_system_history_then_question() {
        let p = Prepared {
            idea_id: "i".into(), question: "now?".into(), provider: open_memory().unwrap().get_provider("ollama").unwrap().unwrap(),
            model: None, source_revision: "r".into(), input_sha256: "h".into(), after_seq: 1,
            system: "SYS".into(),
            history: vec![ChatTurn { role: "user", content: "q1".into() }, ChatTurn { role: "assistant", content: "a1".into() }],
        };
        let msgs = crate::llm::chat_messages(&p.request("m".into()));
        let roles: Vec<_> = msgs.iter().map(|m| m["role"].as_str().unwrap().to_string()).collect();
        assert_eq!(roles, ["system", "user", "assistant", "user"]);
        assert_eq!(msgs[3]["content"], "now?");
    }
}
