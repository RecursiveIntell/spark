//! Realizations: a model reads across many notes at once and reports what
//! stands out — themes, connections, tensions, open loops.
//!
//! Scope is explicit: the caller chooses a cluster, a time window, whether
//! summaries are included, and a note cap. This module is the single owner of
//! "what the model sees" for those choices; the desktop command and the phone
//! bridge both call `build_input` so they read exactly the same thing.

use crate::db::Db;
use crate::models::{Idea, Provider, RealizePreview, RealizeScope, Realization, Summary};

/// Hard ceiling on the characters of note text sent to the model. Keeps a large
/// notebook from overflowing a local model's context and bounds latency.
pub const MAX_INPUT_CHARS: usize = 48_000;
/// Default and maximum number of notes read in one run.
pub const DEFAULT_MAX_IDEAS: i64 = 60;
pub const MAX_IDEAS_CAP: i64 = 200;
/// A note's latest summary is trimmed to this many characters.
pub const MAX_SUMMARY_CHARS: usize = 1_500;
/// Room reserved in the header for the scope sentence and the "left out" line.
const HEADER_RESERVE: usize = 500;

/// Keep the user question separate from the note corpus and place it last.
pub fn request_text(input: &RealizeInput, scope: &RealizeScope) -> String {
    match scope.question.as_deref() {
        Some(q) => format!("{}\n\n--- End of notes ---\n\nNotebook question:\n{}", input.text, q.trim()),
        None => input.text.clone(),
    }
}

/// What one run will send: the text, plus what it actually contained.
#[derive(Debug, serde::Serialize)]
struct SourceReceipt {
    note: usize,
    idea_id: String,
    revision: String,
    summary_id: Option<String>,
    partial: bool,
}

pub struct RealizeInput {
    pub text: String,
    sources: Vec<SourceReceipt>,
    pub idea_count: i64,
    pub total_notes: i64,
    pub excluded: i64,
    pub chars: usize,
    pub summaries: i64,
    pub truncated_input: bool,
}

impl RealizeInput {
    pub fn preview(&self) -> RealizePreview {
        RealizePreview {
            idea_count: self.idea_count,
            total_notes: self.total_notes,
            excluded: self.excluded,
            chars: self.chars as i64,
            summaries: self.summaries,
            truncated_input: self.truncated_input,
        }
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Build the text sent to the model for this scope, using the current time.
pub fn build_input(db: &Db, scope: &RealizeScope) -> Result<RealizeInput, String> {
    build_input_at(db, scope, time::OffsetDateTime::now_utc())
}

/// Build the text for this scope as of `now` (separate so tests can pin time).
pub(crate) fn build_input_at(
    db: &Db,
    scope: &RealizeScope,
    now: time::OffsetDateTime,
) -> Result<RealizeInput, String> {
    if scope.question.as_deref().is_some_and(|q| q.trim().is_empty() || q.trim().chars().count() > 2_000) {
        return Err("Enter a question of 1–2,000 characters".into());
    }
    if scope.since_days.is_some_and(|d| !(1..=36_500).contains(&d)) {
        return Err("Choose a time window between 1 and 36,500 days".into());
    }
    let clusters = db.list_clusters().map_err(|e| e.to_string())?;
    let mut cluster_filter_name = None;
    if let Some(id) = scope.cluster_id.as_deref() {
        let Some(c) = clusters.iter().find(|c| c.id == id) else {
            return Err("cluster not found".into());
        };
        cluster_filter_name = Some(c.name.clone());
    }
    let names: std::collections::HashMap<String, String> =
        clusters.into_iter().map(|c| (c.id, c.name)).collect();

    let cluster_id = scope.cluster_id.as_deref();
    let rows = db.list_ideas(cluster_id, 100_000).map_err(|e| e.to_string())?;

    // Fetch full notes, applying the time window.
    let cutoff = scope
        .since_days
        .map(|d| now - time::Duration::days(d.max(0)));
    let mut notes: Vec<Idea> = Vec::new();
    for row in rows {
        let Some(idea) = db.get_idea(&row.id).map_err(|e| e.to_string())? else {
            continue;
        };
        if let Some(cutoff) = cutoff {
            if let Ok(ts) = time::OffsetDateTime::parse(
                &idea.updated_at,
                &time::format_description::well_known::Rfc3339,
            ) {
                if ts < cutoff {
                    continue;
                }
            }
        }
        notes.push(idea);
    }
    let total_notes = notes.len() as i64;

    let max_ideas = scope
        .max_ideas
        .unwrap_or(DEFAULT_MAX_IDEAS)
        .clamp(1, MAX_IDEAS_CAP);
    let cap_truncated = notes.len() as i64 > max_ideas;
    notes.truncate(max_ideas as usize);

    // Reserve the exact question suffix as well as the bounded header.
    let question_chars = scope.question.as_deref().map_or(0, |q| {
        "\n\n--- End of notes ---\n\nNotebook question:\n".chars().count() + q.trim().chars().count()
    });
    let budget = MAX_INPUT_CHARS.saturating_sub(HEADER_RESERVE + question_chars);
    let mut body = String::new();
    let mut body_chars = 0usize;
    let mut included = 0i64;
    let mut summaries = 0i64;
    let mut size_truncated = false;
    let mut sources = Vec::new();

    for (i, idea) in notes.iter().enumerate() {
        let mut summary: Option<Summary> = if scope.include_summaries {
            db.list_summaries(&idea.id)
                .map_err(|e| e.to_string())?
                .into_iter()
                .find(|s| {
                    s.status == "ok"
                        && s.source_revision.as_deref() == Some(idea.updated_at.as_str())
                        && s.input_sha256.is_some()
                })
        } else {
            None
        };
        let cluster = idea.cluster_id.as_deref().and_then(|id| names.get(id)).map(String::as_str);
        let mut block = render_note(i + 1, idea, cluster, summary.as_ref());
        let sep = if body.is_empty() { 0 } else { 2 }; // "\n\n"
        // Prefer more primary source material over secondary model output.
        if summary.is_some() && body_chars + sep + block.chars().count() > budget {
            summary = None;
            block = render_note(i + 1, idea, cluster, None);
        }
        let block_chars = block.chars().count();
        if body_chars + sep + block_chars > budget {
            let remaining = budget.saturating_sub(body_chars + sep);
            if remaining > 200 {
                let raw_block = render_note(i + 1, idea, cluster, None);
                let cut = truncate_chars(&raw_block, remaining.saturating_sub(12));
                if sep > 0 {
                    body.push_str("\n\n");
                }
                body.push_str(&cut);
                body.push_str("\n[truncated]");
                included += 1;
                sources.push(SourceReceipt {
                    note: i + 1, idea_id: idea.id.clone(), revision: idea.updated_at.clone(),
                    summary_id: None, partial: true,
                });
                // The partial block may not reach the appended summary.
                // Count only summaries whose complete rendered block was sent.
            }
            size_truncated = true;
            break;
        }
        if sep > 0 {
            body.push_str("\n\n");
        }
        body.push_str(&block);
        body_chars += sep + block_chars;
        included += 1;
        sources.push(SourceReceipt {
            note: i + 1, idea_id: idea.id.clone(), revision: idea.updated_at.clone(),
            summary_id: summary.as_ref().map(|s| s.id.clone()), partial: false,
        });
        if summary.is_some() {
            summaries += 1;
        }
    }

    let excluded = total_notes - included;
    let truncated_input = cap_truncated || size_truncated || excluded > 0;
    let text = if included == 0 {
        String::new()
    } else {
        let mut scope_parts = vec![match &cluster_filter_name {
            Some(name) => format!("only the cluster \"{}\"", truncate_chars(name, 100)),
            None => "all clusters".to_string(),
        }];
        scope_parts.push(match scope.since_days {
            Some(d) => format!("notes updated in the last {d} days"),
            None => "any date".to_string(),
        });
        if scope.include_summaries {
            scope_parts.push(format!("with {summaries} current-revision secondary summaries where available"));
        }
        let mut header = format!(
            "You are reading {} of {} notes from the author's Spark notebook ({}).\n",
            included,
            total_notes,
            scope_parts.join(", ")
        );
        if size_truncated {
            header.push_str("The size limit may have cut the final note; do not infer anything from omitted text.\n");
        }
        if excluded > 0 {
            header.push_str(&format!(
                "{excluded} more notes match the scope but were left out by the note or length limit; do not claim anything about them.\n"
            ));
        }
        header.push('\n');
        format!("{header}{body}")
    };
    let chars = text.chars().count();

    Ok(RealizeInput {
        text,
        sources,
        idea_count: included,
        total_notes,
        excluded,
        chars,
        summaries,
        truncated_input,
    })
}

fn render_note(n: usize, idea: &Idea, cluster: Option<&str>, summary: Option<&Summary>) -> String {
    let title = if idea.title.trim().is_empty() {
        "Untitled"
    } else {
        idea.title.trim()
    };
    let mut b = String::new();
    b.push_str(&format!("### Note {n}: {title}\n"));
    let mut meta: Vec<String> = Vec::new();
    if let Some(c) = cluster {
        meta.push(format!("cluster: {c}"));
    }
    meta.push(format!("updated: {}", idea.updated_at));
    if !idea.tags.is_empty() {
        meta.push(format!("tags: {}", idea.tags.join(", ")));
    }
    if idea.pinned {
        meta.push("pinned".to_string());
    }
    b.push_str(&meta.join(" · "));
    b.push('\n');
    let body = idea.body.trim();
    if !body.is_empty() {
        b.push_str(body);
        b.push('\n');
    }
    if let Some(s) = summary {
        let text = truncate_chars(s.content.trim(), MAX_SUMMARY_CHARS);
        let excerpt = if s.content.trim().chars().count() > MAX_SUMMARY_CHARS { " (excerpt; remainder omitted)" } else { "" };
        b.push_str(&format!("\nLatest summary ({}){excerpt} — unverified model output, not independent evidence:\n{}\n", s.mode, text));
    }
    b
}

/// What the model produced. Bundled so the builder takes one value.
pub struct Generation {
    pub content: String,
    pub tokens_in: Option<i64>,
    pub tokens_out: Option<i64>,
    pub latency_ms: i64,
    pub truncated: bool,
}

/// Build the stored realization row. Used by the desktop command and the bridge
/// so both record the same scope and counts.
pub fn build_realization(
    provider: &Provider,
    model: String,
    scope: &RealizeScope,
    input: &RealizeInput,
    gen: Generation,
) -> Realization {
    let Generation {
        content,
        tokens_in,
        tokens_out,
        latency_ms,
        truncated,
    } = gen;
    Realization {
        id: uuid::Uuid::new_v4().to_string(),
        content,
        provider: provider.name.clone(),
        model,
        prompt_hash: crate::prompts::notebook_prompt_hash(scope.question.is_some()),
        scope: serde_json::to_string(scope).unwrap_or_else(|_| "{}".into()),
        input_sha256: Some(crate::prompts::input_hash(&request_text(input, scope))),
        source_manifest: Some(serde_json::json!(input.sources).to_string()),
        idea_count: input.idea_count,
        chars: input.chars as i64,
        summaries: input.summaries,
        truncated_input: input.truncated_input,
        tokens_in,
        tokens_out,
        latency_ms,
        created_at: time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string()),
        status: if truncated { "truncated".into() } else { "ok".into() },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notebook_question_is_bounded_and_separate_from_the_corpus() {
        let db = crate::db::open_memory().unwrap();
        db.create_idea(None, "Pantry", "Use the spare shelving", &[], "app").unwrap();
        let scope = RealizeScope { question: Some("  What can we reuse?  ".into()), ..Default::default() };
        let built = build_input(&db, &scope).unwrap();
        let request = request_text(&built, &scope);
        assert!(request.starts_with(&built.text));
        assert!(request.ends_with("Notebook question:\nWhat can we reuse?"));
        assert_eq!(request_text(&built, &RealizeScope::default()), built.text);
        for invalid in ["   ".to_string(), "x".repeat(2_001)] {
            assert!(build_input(&db, &RealizeScope { question: Some(invalid), ..Default::default() }).is_err());
        }
    }

    fn note(db: &Db, cluster: &str, title: &str, body: &str) -> Idea {
        db.create_idea(Some(cluster), title, body, &[], "app").unwrap()
    }

    #[test]
    fn scope_narrows_to_one_cluster() {
        let db = crate::db::open_memory().unwrap();
        let work = db.create_cluster("work", "#ff0000", "").unwrap();
        let home = db.create_cluster("home", "#00ff00", "").unwrap();
        note(&db, &work.id, "Work note", "about work");
        note(&db, &home.id, "Home note", "about home");
        let input = build_input(&db, &RealizeScope { cluster_id: Some(work.id.clone()), ..Default::default() }).unwrap();
        assert_eq!(input.idea_count, 1);
        assert!(input.text.contains("Work note"));
        assert!(!input.text.contains("Home note"));
    }

    #[test]
    fn all_notes_are_read_when_no_cluster_is_chosen() {
        let db = crate::db::open_memory().unwrap();
        note(&db, "inbox", "One", "first");
        note(&db, "inbox", "Two", "second");
        let input = build_input(&db, &RealizeScope::default()).unwrap();
        assert_eq!(input.idea_count, 2);
        assert!(input.text.contains("One") && input.text.contains("Two"));
        assert_eq!(input.excluded, 0);
        assert!(!input.truncated_input);
    }

    #[test]
    fn unknown_cluster_is_an_error_not_silently_all_notes() {
        let db = crate::db::open_memory().unwrap();
        let err = build_input(&db, &RealizeScope { cluster_id: Some("nope".into()), ..Default::default() })
            .err()
            .unwrap();
        assert!(err.contains("cluster not found"), "{err}");
    }

    #[test]
    fn since_days_drops_older_notes() {
        let db = crate::db::open_memory().unwrap();
        note(&db, "inbox", "Mine", "body");
        let scope = RealizeScope { since_days: Some(7), ..Default::default() };

        let now = time::OffsetDateTime::now_utc();
        let input = build_input_at(&db, &scope, now).unwrap();
        assert_eq!(input.idea_count, 1, "a note written now is inside the window");

        // 30 days later the same 7-day window no longer contains it.
        let input = build_input_at(&db, &scope, now + time::Duration::days(30)).unwrap();
        assert_eq!(input.idea_count, 0);
        assert_eq!(input.excluded, 0, "a note outside the scope is not 'left out by the limit'");
        assert!(input.text.is_empty());
    }

    #[test]
    fn max_ideas_caps_and_reports_what_was_left_out() {
        let db = crate::db::open_memory().unwrap();
        for i in 0..5 {
            note(&db, "inbox", &format!("Note {i}"), "body");
        }
        let input = build_input(&db, &RealizeScope { max_ideas: Some(2), ..Default::default() }).unwrap();
        assert_eq!(input.idea_count, 2);
        assert_eq!(input.total_notes, 5);
        assert_eq!(input.excluded, 3);
        assert!(input.truncated_input);
        assert!(input.text.contains("3 more notes"), "{}", input.text);
        assert!(input.preview().excluded == 3);
    }

    #[test]
    fn the_character_limit_truncates_and_never_exceeds_the_cap() {
        let db = crate::db::open_memory().unwrap();
        let big = "x".repeat(40_000);
        note(&db, "inbox", "Big one", &big);
        note(&db, "inbox", "Big two", &big);
        note(&db, "inbox", "Big three", &big);
        let input = build_input(&db, &RealizeScope::default()).unwrap();
        assert!(input.truncated_input);
        assert!(input.chars <= MAX_INPUT_CHARS, "{} > {MAX_INPUT_CHARS}", input.chars);
        assert!(input.text.contains("[truncated]"), "the cut note is marked");
        assert!(input.excluded >= 1, "notes that did not fit are counted");
        assert_eq!(input.excluded, input.total_notes - input.idea_count);
    }

    #[test]
    fn full_question_request_respects_character_cap() {
        let db = crate::db::open_memory().unwrap();
        let cluster = db.create_cluster(&"c".repeat(1_000), "#ff0000", "").unwrap();
        note(&db, &cluster.id, "Big", &"x".repeat(60_000));
        let scope = RealizeScope { cluster_id: Some(cluster.id), question: Some("q".repeat(2_000)), ..Default::default() };
        let input = build_input(&db, &scope).unwrap();
        assert!(request_text(&input, &scope).chars().count() <= MAX_INPUT_CHARS);
        assert!(input.truncated_input);
    }

    #[test]
    fn a_long_note_is_cut_on_a_character_boundary() {
        let db = crate::db::open_memory().unwrap();
        let big = "é".repeat(60_000); // 2 bytes each: a byte-slice cut would panic
        note(&db, "inbox", "Accented", &big);
        let input = build_input(&db, &RealizeScope::default()).unwrap();
        assert!(input.chars <= MAX_INPUT_CHARS);
        assert!(input.text.contains("Accented"));
    }

    #[test]
    fn summaries_are_included_only_when_asked_and_only_the_latest() {
        let db = crate::db::open_memory().unwrap();
        let idea = note(&db, "inbox", "With summary", "body text");
        let mk = |id: &str, created: &str, content: &str| Summary {
            id: id.into(),
            idea_id: idea.id.clone(),
            input_sha256: Some(crate::prompts::input_hash(&format!("{}\n\n{}", idea.title, idea.body))),
            source_revision: Some(idea.updated_at.clone()),
            mode: "distill".into(),
            provider: "ollama".into(),
            model: "m".into(),
            prompt_hash: "h".into(),
            content: content.into(),
            tokens_in: None,
            tokens_out: None,
            latency_ms: 1,
            created_at: created.into(),
            status: "ok".into(),
        };
        db.insert_summary(&mk("old", "2026-01-01T00:00:00Z", "OLDER SUMMARY")).unwrap();
        db.insert_summary(&mk("new", "2026-01-02T00:00:00Z", "LATEST SUMMARY")).unwrap();
        let mut partial = mk("partial", "2026-01-03T00:00:00Z", "INCOMPLETE SUMMARY");
        partial.status = "truncated".into();
        db.insert_summary(&partial).unwrap();
        let mut stale = mk("stale", "2026-01-04T00:00:00Z", "STALE SUMMARY");
        stale.source_revision = Some("old revision".into());
        db.insert_summary(&stale).unwrap();

        let without = build_input(&db, &RealizeScope::default()).unwrap();
        assert!(!without.text.contains("LATEST SUMMARY"));
        assert_eq!(without.summaries, 0);

        let with = build_input(&db, &RealizeScope { include_summaries: true, ..Default::default() }).unwrap();
        assert!(with.text.contains("LATEST SUMMARY"));
        assert!(!with.text.contains("OLDER SUMMARY"));
        assert!(!with.text.contains("INCOMPLETE SUMMARY"));
        assert!(!with.text.contains("STALE SUMMARY"));
        assert!(with.text.contains("unverified model output"));
        assert_eq!(with.summaries, 1);
        assert!(with.text.contains("Latest summary (distill)"));
    }

    #[test]
    fn the_header_records_the_scope_and_the_counts() {
        let db = crate::db::open_memory().unwrap();
        let work = db.create_cluster("work", "#ff0000", "").unwrap();
        db.create_idea(Some(&work.id), "Note", "body", &["tag-a".to_string()], "app").unwrap();
        let input = build_input(&db, &RealizeScope { question: None, cluster_id: Some(work.id), since_days: Some(30), include_summaries: true, max_ideas: None }).unwrap();
        assert!(input.text.contains("You are reading 1 of 1 notes"));
        assert!(input.text.contains("only the cluster \"work\""));
        assert!(input.text.contains("last 30 days"));
        assert!(input.text.contains("0 current-revision secondary summaries"));
        assert!(input.text.contains("tags:"));
    }

    #[test]
    fn notes_show_title_cluster_tags_and_body() {
        let db = crate::db::open_memory().unwrap();
        let work = db.create_cluster("work", "#ff0000", "").unwrap();
        let idea = db.create_idea(Some(&work.id), "A title", "the body", &["tag-one".to_string()], "app").unwrap();
        let input = build_input(&db, &RealizeScope { cluster_id: Some(work.id), ..Default::default() }).unwrap();
        assert!(input.text.contains("### Note 1: A title"));
        assert!(input.text.contains("cluster: work"));
        assert!(input.text.contains("tags: tag-one"));
        assert!(input.text.contains("the body"));
        let _ = idea;
    }

    #[test]
    fn an_untitled_empty_note_is_still_sent_with_a_readable_title() {
        let db = crate::db::open_memory().unwrap();
        db.create_idea(Some("inbox"), "", "", &[], "app").unwrap();
        let input = build_input(&db, &RealizeScope::default()).unwrap();
        assert!(input.text.contains("### Note 1: Untitled"));
        assert_eq!(input.idea_count, 1);
    }

    #[test]
    fn build_realization_records_the_scope_and_the_truncation_rule() {
        let db = crate::db::open_memory().unwrap();
        note(&db, "inbox", "One", "body");
        let scope = RealizeScope { question: None, cluster_id: None, since_days: None, include_summaries: false, max_ideas: Some(1) };
        let input = build_input(&db, &scope).unwrap();
        let p = Provider { id: "p".into(), kind: "ollama".into(), name: "Ollama".into(), base_url: "http://127.0.0.1:11434".into(), api_key: None, default_model: "m".into(), enabled: true };
        let r = build_realization(&p, "m".into(), &scope, &input, Generation { content: "out".into(), tokens_in: Some(1), tokens_out: Some(2), latency_ms: 9, truncated: false });
        assert_eq!(r.status, "ok");
        assert_eq!(r.idea_count, 1);
        assert_eq!(r.input_sha256, Some(crate::prompts::input_hash(&request_text(&input, &scope))));
        let manifest: serde_json::Value = serde_json::from_str(r.source_manifest.as_deref().unwrap()).unwrap();
        assert_eq!(manifest[0]["note"], 1);
        assert_eq!(manifest[0]["partial"], false);
        assert!(manifest[0]["idea_id"].is_string());
        assert_eq!(r.prompt_hash, crate::prompts::realization_prompt_hash());
        let scope_back: RealizeScope = serde_json::from_str(&r.scope).unwrap();
        assert_eq!(scope_back.max_ideas, Some(1));
        let cut = build_realization(&p, "m".into(), &scope, &input, Generation { content: "out".into(), tokens_in: None, tokens_out: None, latency_ms: 9, truncated: true });
        assert_eq!(cut.status, "truncated");
        let json = serde_json::to_string(&r).unwrap();
        assert!(!json.contains("api_key"));
    }
}
