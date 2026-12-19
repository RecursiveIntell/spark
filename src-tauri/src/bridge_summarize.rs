//! Summarize over the Tailscale web bridge.
//!
//! Mirrors the desktop `summarize` command: same text resolution, same model
//! choice, same mode prompt and prompt hash, same truncation rule (a stream
//! that ends without its terminal marker is stored as `truncated`, never as
//! complete), and the same summary row in the same database.
//!
//! Output is streamed as Server-Sent Events with the desktop's event names
//! (`spark://token`, `spark://done`, `spark://error`), so the browser UI can
//! handle both transports with one code path. Provider keys never leave the PC:
//! the request names a provider id, and the key is read here.

use crate::db::Db;
use crate::llm::{self, ChatRequest};
use crate::models::{Provider, Settings, Summary};
use crate::prompts;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Cancel flags for in-flight bridge summaries, keyed by run id. Owned by the
/// bridge so it can be cancelled without touching the desktop's registry.
#[derive(Clone, Default)]
pub struct SummaryRuns(pub Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>);

/// Hard cap on concurrently running bridge summaries. Each run holds an SSE
/// channel whose buffer grows with unread events, so unbounded fan-out lets one
/// paired device exhaust memory. Refused runs get 429 and nothing is queued.
pub const MAX_CONCURRENT_RUNS: usize = 4;

#[derive(Deserialize)]
pub struct SummarizeBody {
    pub mode: String,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    /// Optional explicit text. When absent, the idea's title and body are used.
    pub text: Option<String>,
    /// Client-chosen id so the UI can match stream events to its request.
    pub run_id: Option<String>,
}

#[derive(Serialize)]
struct TokenEvent<'a> {
    run_id: &'a str,
    delta: &'a str,
}

#[derive(Serialize)]
struct ErrorEvent<'a> {
    run_id: &'a str,
    message: &'a str,
}

/// Same model precedence as the desktop: explicit > active model for the
/// active provider > provider default.
pub fn choose_model(requested: Option<String>, p: &Provider, settings: &Settings) -> Option<String> {
    requested
        .filter(|m| !m.trim().is_empty())
        .or_else(|| {
            (p.id == settings.active_provider_id && !settings.active_model.is_empty())
                .then(|| settings.active_model.clone())
        })
        .or_else(|| (!p.default_model.is_empty()).then(|| p.default_model.clone()))
}

/// Build the summary row exactly as the desktop does, including the
/// truncation status. A truncated generation is never reported as complete.
/// What the model produced, bundled so the summary builder takes one value
/// rather than a long list of positional arguments.
pub struct Generation {
    pub content: String,
    pub input_sha256: Option<String>,
    pub source_revision: Option<String>,
    pub tokens_in: Option<i64>,
    pub tokens_out: Option<i64>,
    pub latency_ms: i64,
    pub truncated: bool,
}

pub fn build_summary(
    idea_id: &str,
    mode: &str,
    provider: &Provider,
    model: String,
    gen: Generation,
) -> Summary {
    let Generation {
        content,
        input_sha256,
        source_revision,
        tokens_in,
        tokens_out,
        latency_ms,
        truncated,
    } = gen;
    Summary {
        id: uuid::Uuid::new_v4().to_string(),
        idea_id: idea_id.to_string(),
        input_sha256,
        source_revision,
        mode: mode.to_string(),
        provider: provider.name.clone(),
        model,
        prompt_hash: prompts::prompt_hash(mode),
        content,
        tokens_in,
        tokens_out,
        latency_ms,
        created_at: time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string()),
        status: if truncated { "truncated".into() } else { "ok".into() },
    }
}

fn error_response(status: StatusCode, message: &str) -> Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

/// Start a summary for an idea and stream it as SSE. Tokens arrive as
/// `spark://token`, the finished row as `spark://done`, and any failure as
/// `spark://error`. The provider call happens here, on the PC; the key never
/// leaves it.
async fn summarize(
    State((db, runs)): State<(Db, SummaryRuns)>,
    Path(idea_id): Path<String>,
    Json(body): Json<SummarizeBody>,
) -> Response {
    if !prompts::is_valid_mode(&body.mode) {
        return error_response(StatusCode::BAD_REQUEST, "unknown mode");
    }
    let settings = match db.get_settings() {
        Ok(s) => s,
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "database error"),
    };
    let provider_id = body
        .provider_id
        .clone()
        .unwrap_or_else(|| settings.active_provider_id.clone());
    let provider = match db.get_provider(&provider_id) {
        Ok(Some(p)) if p.enabled => p,
        Ok(Some(_)) => return error_response(StatusCode::CONFLICT, "provider is disabled"),
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "provider not found"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "database error"),
    };
    let idea = match db.get_idea(&idea_id) {
        Ok(Some(i)) => i,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "idea not found"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "database error"),
    };
    let (text, source_revision) = prompts::summary_source(&idea, body.text.clone());
    let input_sha256 = prompts::input_hash(&text);
    if text.trim().is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "nothing to summarize");
    }
    // Same fallback as the desktop: with nothing chosen, use the provider's
    // first listed model.
    let model = match choose_model(body.model.clone(), &provider, &settings) {
        Some(m) => m,
        None => match llm::list_models(&provider).await {
            Ok(models) => match models.into_iter().next() {
                Some(m) => m.id,
                None => {
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        "no model available — install one in Ollama or set a model",
                    )
                }
            },
            Err(err) => return error_response(StatusCode::BAD_GATEWAY, &err.to_string()),
        },
    };

    let run_id = body
        .run_id
        .clone()
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let cancel_flag = Arc::new(AtomicBool::new(false));
    {
        let Ok(mut m) = runs.0.lock() else {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "run registry unavailable");
        };
        if m.contains_key(&run_id) {
            return error_response(StatusCode::CONFLICT, "summary run already active");
        }
        if m.len() >= MAX_CONCURRENT_RUNS {
            return error_response(StatusCode::TOO_MANY_REQUESTS, "too many summary runs in progress");
        }
        m.insert(run_id.clone(), cancel_flag.clone());
    }

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
    let mode = body.mode.clone();
    let system = prompts::system_prompt(&mode);
    let req = ChatRequest {
        system,
        history: Vec::new(),
        user: text,
        model: model.clone(),
        temperature: 0.3,
    };
    let runs_for_task = runs.clone();
    let run_for_task = run_id.clone();
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        let tx_tokens = tx.clone();
        let rid = run_for_task.clone();
        let flag = cancel_flag.clone();
        let result = llm::chat(
            &provider,
            &req,
            move |delta| {
                let data = serde_json::to_string(&TokenEvent { run_id: &rid, delta }).unwrap_or_default();
                let _ = tx_tokens.send(Event::default().event("spark://token").data(data));
            },
            || flag.load(Ordering::Relaxed),
        )
        .await;
        match result {
            Ok(out) if !cancel_flag.load(Ordering::Relaxed) && out.content.trim().is_empty() => {
                // The desktop refuses to save an empty summary; so does the phone.
                let data = serde_json::to_string(&ErrorEvent {
                    run_id: &run_for_task,
                    message: "Model returned no summary text; nothing was saved",
                })
                .unwrap_or_default();
                let _ = tx.send(Event::default().event("spark://error").data(data));
            }
            Ok(out) if !cancel_flag.load(Ordering::Relaxed) => {
                let latency = started.elapsed().as_millis() as i64;
                let summary = build_summary(
                    &idea_id,
                    &mode,
                    &provider,
                    model,
                    Generation {
                        content: out.content,
                        input_sha256: Some(input_sha256),
                        source_revision,
                        tokens_in: out.tokens_in,
                        tokens_out: out.tokens_out,
                        latency_ms: latency,
                        truncated: out.truncated,
                    },
                );
                match db.insert_summary(&summary) {
                    Ok(()) => {
                        let data = serde_json::json!({ "run_id": run_for_task, "summary": summary }).to_string();
                        let _ = tx.send(Event::default().event("spark://done").data(data));
                    }
                    Err(_) => {
                        let data = serde_json::to_string(&ErrorEvent { run_id: &run_for_task, message: "could not save summary" }).unwrap_or_default();
                        let _ = tx.send(Event::default().event("spark://error").data(data));
                    }
                }
            }
            Ok(_) => {
                let data = serde_json::to_string(&ErrorEvent { run_id: &run_for_task, message: "cancelled" }).unwrap_or_default();
                let _ = tx.send(Event::default().event("spark://error").data(data));
            }
            Err(err) => {
                let data = serde_json::to_string(&ErrorEvent { run_id: &run_for_task, message: &err.to_string() }).unwrap_or_default();
                let _ = tx.send(Event::default().event("spark://error").data(data));
            }
        }
        if let Ok(mut m) = runs_for_task.0.lock() {
            m.remove(&run_for_task);
        }
    });

    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|event| (Ok::<_, Infallible>(event), rx))
    });
    Sse::new(stream).keep_alive(KeepAlive::default()).into_response()
}

pub fn summary_routes() -> Router<(Db, SummaryRuns)> {
    Router::new()
        .route("/api/ideas/{id}/summarize", post(summarize))
        .route("/api/summaries/{run_id}/cancel", post(cancel))
}

async fn cancel(
    State((_db, runs)): State<(Db, SummaryRuns)>,
    Path(run_id): Path<String>,
) -> Response {
    let flag = runs.0.lock().ok().and_then(|m| m.get(&run_id).cloned());
    match flag {
        Some(flag) => {
            flag.store(true, Ordering::Relaxed);
            StatusCode::NO_CONTENT.into_response()
        }
        None => error_response(StatusCode::NOT_FOUND, "no such run"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Provider;

    fn provider(id: &str, default_model: &str) -> Provider {
        Provider {
            id: id.into(),
            kind: "openai_compat".into(),
            name: "Hosted".into(),
            base_url: "https://example.com".into(),
            api_key: Some("sk-SECRET".into()),
            default_model: default_model.into(),
            enabled: true,
        }
    }

    fn settings(active_provider: &str, active_model: &str) -> Settings {
        Settings {
            active_provider_id: active_provider.into(),
            active_model: active_model.into(),
            active_cluster_id: None,
            summarize_mode_default: "distill".into(),
            follow_omarchy_theme: false,
            triage_enabled: false,
        }
    }

    #[test]
    fn explicit_model_beats_active_and_default() {
        let p = provider("p", "default-m");
        let s = settings("p", "active-m");
        assert_eq!(choose_model(Some("req-m".into()), &p, &s).as_deref(), Some("req-m"));
    }

    #[test]
    fn active_model_applies_only_to_the_active_provider() {
        let p = provider("other", "default-m");
        let s = settings("p", "active-m");
        assert_eq!(choose_model(None, &p, &s).as_deref(), Some("default-m"));
        let p2 = provider("p", "default-m");
        assert_eq!(choose_model(None, &p2, &s).as_deref(), Some("active-m"));
    }

    #[test]
    fn blank_requested_model_falls_through() {
        let p = provider("p", "default-m");
        let s = settings("p", "");
        assert_eq!(choose_model(Some("   ".into()), &p, &s).as_deref(), Some("default-m"));
    }

    #[test]
    fn truncated_generation_is_never_stored_as_ok() {
        let p = provider("p", "m");
        let ok = build_summary("i", "distill", &p, "m".into(), Generation { content: "done".into(), input_sha256: None, source_revision: None, tokens_in: None, tokens_out: None, latency_ms: 1, truncated: false });
        let cut = build_summary("i", "distill", &p, "m".into(), Generation { content: "half".into(), input_sha256: None, source_revision: None, tokens_in: None, tokens_out: None, latency_ms: 1, truncated: true });
        assert_eq!(ok.status, "ok");
        assert_eq!(cut.status, "truncated");
    }

    #[test]
    fn summary_records_the_prompt_hash_of_its_mode() {
        let p = provider("p", "m");
        let s = build_summary("i", "distill", &p, "m".into(), Generation { content: "x".into(), input_sha256: None, source_revision: None, tokens_in: None, tokens_out: None, latency_ms: 1, truncated: false });
        assert_eq!(s.prompt_hash, prompts::prompt_hash("distill"));
    }

    #[test]
    fn provider_key_is_not_part_of_the_summary_record() {
        let p = provider("p", "m");
        let s = build_summary("i", "distill", &p, "m".into(), Generation { content: "x".into(), input_sha256: None, source_revision: None, tokens_in: None, tokens_out: None, latency_ms: 1, truncated: false });
        let json = serde_json::to_string(&s).unwrap();
        assert!(!json.contains("sk-SECRET"), "{json}");
    }
}
