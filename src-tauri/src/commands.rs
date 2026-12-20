//! The typed Tauri command surface — the contract between UI and core.
use crate::db::Db;
use crate::llm::{self, ChatRequest};
use crate::models::*;
use crate::prompts;
use crate::theme;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager, State};

pub struct AppState {
    pub db: Db,
    /// run_id -> cancel flag. Set true to abort an in-flight stream.
    pub cancels: Mutex<HashMap<String, Arc<std::sync::atomic::AtomicBool>>>,
    /// Active dictation recording, if any.
    pub recording: Mutex<Option<crate::stt::Recording>>,
    /// True while the stopped WAV is being transcribed.
    pub dictation_transcribing: std::sync::atomic::AtomicBool,
    /// Unified global shortcuts manager (quick capture + dictation).
    pub global_shortcuts: crate::global_shortcuts::GlobalShortcuts,
    /// Single owner of shortcut dispatch semantics (hold/toggle rules).
    pub shortcuts: crate::shortcuts::ShortcutManager,
}

type CmdResult<T> = Result<T, String>;
fn e<E: std::fmt::Display>(err: E) -> String {
    err.to_string()
}

// ---- clusters ----
#[tauri::command]
pub fn list_clusters(state: State<'_, AppState>) -> CmdResult<Vec<Cluster>> {
    state.db.list_clusters().map_err(e)
}

pub(crate) fn sanitize_color(color: Option<String>) -> String {
    match color {
        Some(c)
            if c.len() == 7
                && c.starts_with('#')
                && c[1..].chars().all(|ch| ch.is_ascii_hexdigit()) =>
        {
            c
        }
        _ => "#798186".into(),
    }
}

#[tauri::command]
pub fn create_cluster(
    state: State<'_, AppState>,
    name: String,
    color: Option<String>,
    description: Option<String>,
) -> CmdResult<Cluster> {
    state
        .db
        .create_cluster(
            &name,
            &sanitize_color(color),
            &description.unwrap_or_default(),
        )
        .map_err(e)
}
#[tauri::command]
pub fn rename_cluster(state: State<'_, AppState>, id: String, name: String) -> CmdResult<()> {
    state.db.rename_cluster(&id, &name).map_err(e)
}
#[tauri::command]
pub fn archive_cluster(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    state.db.archive_cluster(&id).map_err(e)
}

// ---- ideas ----
#[tauri::command]
pub fn list_ideas(
    state: State<'_, AppState>,
    cluster_id: Option<String>,
    limit: Option<i64>,
) -> CmdResult<Vec<IdeaListItem>> {
    state
        .db
        .list_ideas(cluster_id.as_deref(), limit.unwrap_or(200))
        .map_err(e)
}
#[tauri::command]
pub fn get_idea(state: State<'_, AppState>, id: String) -> CmdResult<Option<Idea>> {
    state.db.get_idea(&id).map_err(e)
}
#[derive(Deserialize)]
pub struct NewIdea {
    pub cluster_id: Option<String>,
    pub title: Option<String>,
    pub body: Option<String>,
    pub tags: Option<Vec<String>>,
    pub source: Option<String>,
}
#[tauri::command]
pub fn create_idea(state: State<'_, AppState>, input: NewIdea) -> CmdResult<Idea> {
    state
        .db
        .create_idea(
            input.cluster_id.as_deref(),
            &input.title.unwrap_or_default(),
            &input.body.unwrap_or_default(),
            &input.tags.unwrap_or_default(),
            &input.source.unwrap_or_else(|| "app".into()),
        )
        .map_err(e)
}
#[derive(Deserialize)]
pub struct UpdateIdea {
    pub id: String,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub cluster_id: Option<String>,
    pub pinned: bool,
    /// `updated_at` the editor loaded. The write lands only if the row still has it.
    pub expected_updated_at: String,
}
#[tauri::command]
pub fn update_idea(state: State<'_, AppState>, input: UpdateIdea) -> CmdResult<String> {
    state
        .db
        .update_idea(crate::db::IdeaUpdate {
            id: &input.id,
            title: &input.title,
            body: &input.body,
            tags: &input.tags,
            cluster_id: input.cluster_id.as_deref(),
            pinned: input.pinned,
            expected_updated_at: &input.expected_updated_at,
        })
        .map_err(|err| match err {
            crate::db::IdeaWriteError::Missing => {
                "idea not found — it may have been deleted".to_string()
            }
            crate::db::IdeaWriteError::Conflict => "idea changed elsewhere".to_string(),
            crate::db::IdeaWriteError::Sqlite(other) => other.to_string(),
        })
}
#[tauri::command]
pub fn delete_idea(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    state.db.delete_idea(&id).map_err(e)
}
#[tauri::command]
pub fn search(
    state: State<'_, AppState>,
    query: String,
    limit: Option<i64>,
) -> CmdResult<Vec<SearchResult>> {
    state.db.search(&query, limit.unwrap_or(30)).map_err(e)
}
#[tauri::command]
pub fn count_ideas(state: State<'_, AppState>) -> CmdResult<i64> {
    state.db.count_ideas().map_err(e)
}

// ---- summaries ----
#[tauri::command]
pub fn list_summaries(state: State<'_, AppState>, idea_id: String) -> CmdResult<Vec<Summary>> {
    state.db.list_summaries(&idea_id).map_err(e)
}
#[tauri::command]
pub fn delete_summary(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    state.db.delete_summary(&id).map_err(e)
}
#[tauri::command]
pub fn list_modes() -> Vec<(String, String)> {
    prompts::MODES
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

// ---- providers / settings ----
#[tauri::command]
pub fn list_providers(state: State<'_, AppState>) -> CmdResult<Vec<ProviderView>> {
    Ok(state
        .db
        .list_providers()
        .map_err(e)?
        .into_iter()
        .map(ProviderView::from)
        .collect())
}
/// Provider URLs receive the API key as a Bearer token. Require https, or
/// plain http only for loopback (local Ollama). Reject anything else so a
/// mistyped/pasted URL cannot silently exfiltrate the key (F-12).
fn validate_base_url(url: &str) -> CmdResult<()> {
    let parsed = reqwest::Url::parse(url.trim()).map_err(|_| "invalid base URL".to_string())?;
    let host = parsed.host_str().unwrap_or("");
    let loopback = host == "localhost" || host == "127.0.0.1" || host == "::1" || host == "[::1]";
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if loopback => Ok(()),
        "http" => Err("plain http is only allowed for localhost providers (the API key would travel unencrypted)".into()),
        other => Err(format!("unsupported URL scheme: {other}")),
    }
}

#[derive(Deserialize)]
pub struct ProviderInput {
    pub id: Option<String>,
    pub kind: String,
    pub name: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub default_model: Option<String>,
    pub enabled: Option<bool>,
}
#[tauri::command]
pub fn upsert_provider(
    state: State<'_, AppState>,
    input: ProviderInput,
) -> CmdResult<ProviderView> {
    validate_base_url(&input.base_url)?;
    let id = input
        .id
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let p = Provider {
        id: id.clone(),
        kind: input.kind,
        name: input.name,
        base_url: input.base_url,
        api_key: input.api_key.filter(|k| !k.is_empty()),
        default_model: input.default_model.unwrap_or_default(),
        enabled: input.enabled.unwrap_or(true),
    };
    state.db.upsert_provider(&p).map_err(e)?;
    Ok(state
        .db
        .get_provider(&id)
        .map_err(e)?
        .map(ProviderView::from)
        .ok_or("provider not found after upsert")?)
}
#[tauri::command]
pub fn delete_provider(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    state.db.delete_provider(&id).map_err(e)
}
#[tauri::command]
pub async fn list_models(
    state: State<'_, AppState>,
    provider_id: String,
) -> CmdResult<Vec<ModelInfo>> {
    let p = state
        .db
        .get_provider(&provider_id)
        .map_err(e)?
        .ok_or("provider not found")?;
    llm::list_models(&p).await.map_err(e)
}
#[tauri::command]
pub fn get_settings(state: State<'_, AppState>) -> CmdResult<Settings> {
    state.db.get_settings().map_err(e)
}
#[tauri::command]
pub fn set_setting(state: State<'_, AppState>, key: String, value: String) -> CmdResult<()> {
    state.db.set_setting(&key, &value).map_err(e)?;
    Ok(())
}
#[tauri::command]
pub fn get_theme(state: State<'_, AppState>) -> CmdResult<ThemePalette> {
    let s = state.db.get_settings().map_err(e)?;
    Ok(if s.follow_omarchy_theme {
        theme::read_omarchy()
    } else {
        theme::default_palette()
    })
}

// ---- test connection ----
fn choose_model(requested: Option<String>, p: &Provider, settings: &Settings) -> Option<String> {
    requested
        .filter(|m| !m.trim().is_empty())
        .or_else(|| {
            (p.id == settings.active_provider_id && !settings.active_model.is_empty())
                .then(|| settings.active_model.clone())
        })
        .or_else(|| (!p.default_model.is_empty()).then(|| p.default_model.clone()))
}

/// Send a one-line prompt to a provider and report the result. Shared by the
/// desktop command and the phone bridge, so both test the same way.
pub async fn test_provider_inner(
    db: &crate::db::Db,
    provider_id: &str,
    model: Option<String>,
) -> CmdResult<String> {
    let p = db
        .get_provider(provider_id)
        .map_err(e)?
        .ok_or("provider not found")?;
    let settings = db.get_settings().map_err(e)?;
    let model = match choose_model(model, &p, &settings) {
        Some(model) => model,
        None => {
            llm::list_models(&p)
                .await
                .map_err(e)?
                .into_iter()
                .next()
                .ok_or("no model to test")?
                .id
        }
    };
    let req = ChatRequest {
        system: "You are terse.".into(),
        history: Vec::new(),
        user: "Reply with exactly: OK".into(),
        model,
        temperature: 0.0,
    };
    let start = std::time::Instant::now();
    let out = llm::chat(&p, &req, |_| {}, || false).await.map_err(e)?;
    Ok(format!(
        "ok in {}ms — {:?}",
        start.elapsed().as_millis(),
        out.content.trim()
    ))
}

#[tauri::command]
pub async fn test_provider(
    state: State<'_, AppState>,
    provider_id: String,
    model: Option<String>,
) -> CmdResult<String> {
    test_provider_inner(&state.db, &provider_id, model).await
}

// ---- summarize (streaming) ----
#[derive(Deserialize)]
pub struct SummarizeInput {
    pub idea_id: String,
    pub mode: String,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    /// Optional explicit text override (e.g. summarize a selection or a cluster join).
    pub text: Option<String>,
    /// Caller-generated run id so the UI can correlate stream events BEFORE
    /// this command resolves (events arrive during the await, not after).
    pub run_id: Option<String>,
}

#[tauri::command]
pub async fn summarize(
    app: AppHandle,
    state: State<'_, AppState>,
    input: SummarizeInput,
) -> CmdResult<String> {
    if !prompts::is_valid_mode(&input.mode) {
        return Err(format!("unknown mode: {}", input.mode));
    }
    let settings = state.db.get_settings().map_err(e)?;
    let provider_id = input
        .provider_id
        .unwrap_or_else(|| settings.active_provider_id.clone());
    let provider = state
        .db
        .get_provider(&provider_id)
        .map_err(e)?
        .ok_or("provider not found")?;
    if !provider.enabled {
        return Err("provider is disabled".into());
    }

    // Resolve the text to summarize.
    let idea = state
        .db
        .get_idea(&input.idea_id)
        .map_err(e)?
        .ok_or("idea not found")?;
    let (text, source_revision) = prompts::summary_source(&idea, input.text);
    let input_sha256 = prompts::input_hash(&text);
    if text.trim().is_empty() {
        return Err("nothing to summarize — the buffer is empty".into());
    }

    // Resolve model: explicit > selected model for this provider > provider default > first available.
    let mut model = choose_model(input.model, &provider, &settings);

    // Register the cancel flag BEFORE any await so an early Stop still works.
    let run_id = input
        .run_id
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let mut runs = state.cancels.lock().map_err(e)?;
        if runs.contains_key(&run_id) {
            return Err("summary run already active".into());
        }
        runs.insert(run_id.clone(), cancel_flag.clone());
    }

    if model.is_none() {
        let list_future = llm::list_models(&provider);
        tokio::pin!(list_future);
        let listed = loop {
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                if let Ok(mut m) = state.cancels.lock() {
                    m.remove(&run_id);
                }
                let _ = app.emit(
                    "spark://error",
                    StreamError {
                        run_id: run_id.clone(),
                        message: "cancelled".into(),
                    },
                );
                return Ok(run_id);
            }
            tokio::select! {
                result = &mut list_future => break result,
                _ = tokio::time::sleep(std::time::Duration::from_millis(150)) => {}
            }
        };
        match listed {
            Ok(models) => model = models.first().map(|m| m.id.clone()),
            Err(err) => {
                if let Ok(mut m) = state.cancels.lock() {
                    m.remove(&run_id);
                }
                return Err(err.to_string());
            }
        }
    }
    let model = match model {
        Some(m) => m,
        None => {
            if let Ok(mut m) = state.cancels.lock() {
                m.remove(&run_id);
            }
            return Err("no model available — install one in Ollama or set a model".into());
        }
    };

    let system = prompts::system_prompt(&input.mode);
    let phash = prompts::prompt_hash(&input.mode);
    let req = ChatRequest {
        system,
        history: Vec::new(),
        user: text,
        model: model.clone(),
        temperature: 0.3,
    };

    let app2 = app.clone();
    let rid = run_id.clone();
    let start = std::time::Instant::now();
    let result = llm::chat(
        &provider,
        &req,
        move |delta| {
            let _ = app2.emit(
                "spark://token",
                StreamToken {
                    run_id: rid.clone(),
                    delta: delta.to_string(),
                },
            );
        },
        || cancel_flag.load(std::sync::atomic::Ordering::Relaxed),
    )
    .await;

    if let Ok(mut cancels) = state.cancels.lock() {
        cancels.remove(&run_id);
    }
    let latency = start.elapsed().as_millis() as i64;
    // A Stop observed before the registry's removal wins over a successful
    // terminal frame. Once removed, finalization owns this run.
    let result = if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
        Err(llm::LlmError::Cancelled)
    } else {
        result
    };

    match result {
        Ok(out) => {
            let summary = Summary {
                id: uuid::Uuid::new_v4().to_string(),
                idea_id: input.idea_id,
                input_sha256: Some(input_sha256),
                source_revision,
                mode: input.mode,
                provider: provider.name.clone(),
                model,
                prompt_hash: phash,
                content: out.content,
                tokens_in: out.tokens_in,
                tokens_out: out.tokens_out,
                latency_ms: latency,
                created_at: time::OffsetDateTime::now_utc()
                    .format(&time::format_description::well_known::Rfc3339)
                    .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string()),
                status: if out.truncated {
                    "truncated".into()
                } else {
                    "ok".into()
                },
            };
            if summary.content.trim().is_empty() {
                // Emit the terminal event too, matching the bridge path, so
                // event-only listeners never hang waiting for a finish.
                let _ = app.emit(
                    "spark://error",
                    StreamError {
                        run_id: run_id.clone(),
                        message: "Model returned no summary text; nothing was saved".into(),
                    },
                );
                return Err("Model returned no summary text; nothing was saved".into());
            }
            state.db.insert_summary(&summary).map_err(e)?;
            let _ = app.emit(
                "spark://done",
                StreamDone {
                    run_id: run_id.clone(),
                    summary,
                },
            );
            Ok(run_id)
        }
        Err(llm::LlmError::Cancelled) => {
            let _ = app.emit(
                "spark://error",
                StreamError {
                    run_id: run_id.clone(),
                    message: "cancelled".into(),
                },
            );
            Ok(run_id)
        }
        Err(err) => {
            let msg = err.to_string();
            let _ = app.emit(
                "spark://error",
                StreamError {
                    run_id: run_id.clone(),
                    message: msg.clone(),
                },
            );
            Err(msg)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_color_rejects_css_injection() {
        assert_eq!(sanitize_color(Some("#de6145".into())), "#de6145");
        assert_eq!(
            sanitize_color(Some("red;background:url(https://evil)".into())),
            "#798186"
        );
        assert_eq!(sanitize_color(None), "#798186");
    }

    #[test]
    fn base_url_validation() {
        // F-12: https anywhere; http only for loopback; reject the rest.
        assert!(validate_base_url("https://integrate.api.nvidia.com/v1").is_ok());
        assert!(validate_base_url("http://127.0.0.1:11434").is_ok());
        assert!(validate_base_url("http://localhost:11434").is_ok());
        assert!(validate_base_url("http://evil.example.com/v1").is_err());
        assert!(validate_base_url("ftp://x/y").is_err());
        assert!(validate_base_url("not a url").is_err());
    }

    #[test]
    fn summarize_input_accepts_frontend_run_id() {
        let input: SummarizeInput = serde_json::from_value(serde_json::json!({
            "idea_id": "idea-1",
            "mode": "distill",
            "run_id": "run-1"
        }))
        .unwrap();
        assert_eq!(input.run_id.as_deref(), Some("run-1"));
    }
}

#[tauri::command]
pub fn cancel_summarize(state: State<'_, AppState>, run_id: String) -> CmdResult<()> {
    if let Ok(cancels) = state.cancels.lock() {
        if let Some(flag) = cancels.get(&run_id) {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    Ok(())
}

// ---- realizations: cross-note synthesis ----
#[derive(Deserialize)]
pub struct RealizeRequest {
    #[serde(default)]
    pub scope: crate::models::RealizeScope,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    /// Caller-generated id so stream events can be matched before the command resolves.
    pub run_id: Option<String>,
}

/// What the model would read for this scope, before any run.
#[tauri::command]
pub fn realize_scope_preview(
    state: State<'_, AppState>,
    scope: crate::models::RealizeScope,
) -> CmdResult<crate::models::RealizePreview> {
    let input = crate::realize::build_input(&state.db, &scope).map_err(e)?;
    Ok(input.preview())
}

#[tauri::command]
pub fn list_realizations(state: State<'_, AppState>) -> CmdResult<Vec<crate::models::Realization>> {
    state.db.list_realizations().map_err(e)
}

#[tauri::command]
pub fn delete_realization(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    state.db.delete_realization(&id).map_err(e)
}

#[tauri::command]
pub fn cancel_realize(state: State<'_, AppState>, run_id: String) -> CmdResult<()> {
    if let Ok(cancels) = state.cancels.lock() {
        if let Some(flag) = cancels.get(&run_id) {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    Ok(())
}

/// Have the model read across notes (within `scope`) and report what stands out.
/// Streams tokens on `spark://realize-token`, the saved record on
/// `spark://realize-done`, and failures on `spark://realize-error`.
#[tauri::command]
pub async fn realize(
    app: AppHandle,
    state: State<'_, AppState>,
    input: RealizeRequest,
) -> CmdResult<String> {
    let settings = state.db.get_settings().map_err(e)?;
    let provider_id = input
        .provider_id
        .unwrap_or_else(|| settings.active_provider_id.clone());
    let provider = state
        .db
        .get_provider(&provider_id)
        .map_err(e)?
        .ok_or("provider not found")?;
    if !provider.enabled {
        return Err("provider is disabled".into());
    }
    let built = crate::realize::build_input(&state.db, &input.scope).map_err(e)?;
    if built.idea_count == 0 {
        return Err("no notes to read in that scope".into());
    }
    let text = crate::realize::request_text(&built, &input.scope);

    let mut model = choose_model(input.model, &provider, &settings);
    let run_id = input
        .run_id
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let mut runs = state.cancels.lock().map_err(e)?;
        if runs.contains_key(&run_id) {
            return Err("realize run already active".into());
        }
        runs.insert(run_id.clone(), cancel_flag.clone());
    }

    if model.is_none() {
        let list_future = llm::list_models(&provider);
        tokio::pin!(list_future);
        let listed = loop {
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                if let Ok(mut m) = state.cancels.lock() {
                    m.remove(&run_id);
                }
                let _ = app.emit(
                    "spark://realize-error",
                    StreamError {
                        run_id: run_id.clone(),
                        message: "cancelled".into(),
                    },
                );
                return Ok(run_id);
            }
            tokio::select! {
                result = &mut list_future => break result,
                _ = tokio::time::sleep(std::time::Duration::from_millis(150)) => {}
            }
        };
        match listed {
            Ok(models) => model = models.first().map(|m| m.id.clone()),
            Err(err) => {
                if let Ok(mut m) = state.cancels.lock() {
                    m.remove(&run_id);
                }
                return Err(err.to_string());
            }
        }
    }
    let model = match model {
        Some(m) => m,
        None => {
            if let Ok(mut m) = state.cancels.lock() {
                m.remove(&run_id);
            }
            return Err("no model available — install one in Ollama or set a model".into());
        }
    };

    let req = ChatRequest {
        system: prompts::notebook_prompt(input.scope.question.is_some()),
        history: Vec::new(),
        user: text,
        model: model.clone(),
        temperature: 0.4,
    };
    let app2 = app.clone();
    let rid = run_id.clone();
    let start = std::time::Instant::now();
    let result = llm::chat(
        &provider,
        &req,
        move |delta| {
            let _ = app2.emit(
                "spark://realize-token",
                StreamToken {
                    run_id: rid.clone(),
                    delta: delta.to_string(),
                },
            );
        },
        || cancel_flag.load(std::sync::atomic::Ordering::Relaxed),
    )
    .await;
    if let Ok(mut cancels) = state.cancels.lock() {
        cancels.remove(&run_id);
    }
    let latency = start.elapsed().as_millis() as i64;
    // A Stop observed before the registry's removal wins over a successful
    // terminal frame. Once removed, finalization owns this run.
    let result = if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
        Err(llm::LlmError::Cancelled)
    } else {
        result
    };

    match result {
        Ok(out) => {
            if out.content.trim().is_empty() {
                let _ = app.emit(
                    "spark://realize-error",
                    StreamError {
                        run_id: run_id.clone(),
                        message: "Model returned no realizations; nothing was saved".into(),
                    },
                );
                return Err("Model returned no realizations; nothing was saved".into());
            }
            let realization = crate::realize::build_realization(
                &provider,
                model,
                &input.scope,
                &built,
                crate::realize::Generation {
                    content: out.content,
                    tokens_in: out.tokens_in,
                    tokens_out: out.tokens_out,
                    latency_ms: latency,
                    truncated: out.truncated,
                },
            );
            state.db.insert_realization(&realization).map_err(e)?;
            let _ = app.emit(
                "spark://realize-done",
                crate::models::RealizeDone {
                    run_id: run_id.clone(),
                    realization,
                },
            );
            Ok(run_id)
        }
        Err(llm::LlmError::Cancelled) => {
            let _ = app.emit(
                "spark://realize-error",
                StreamError {
                    run_id: run_id.clone(),
                    message: "cancelled".into(),
                },
            );
            Ok(run_id)
        }
        Err(err) => {
            let msg = err.to_string();
            let _ = app.emit(
                "spark://realize-error",
                StreamError {
                    run_id: run_id.clone(),
                    message: msg.clone(),
                },
            );
            Err(msg)
        }
    }
}

// ---- follow-up questions about one idea ----
#[derive(Deserialize)]
pub struct FollowUpInput {
    pub idea_id: String,
    pub question: String,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub run_id: Option<String>,
}

#[derive(Serialize, Clone)]
pub struct FollowUpDone {
    pub run_id: String,
    pub turn: crate::models::FollowUp,
}

#[tauri::command]
pub fn list_followups(state: State<'_, AppState>, idea_id: String) -> CmdResult<Vec<crate::models::FollowUp>> {
    state.db.list_followups(&idea_id).map_err(e)
}

#[tauri::command]
pub fn clear_followups(state: State<'_, AppState>, idea_id: String) -> CmdResult<usize> {
    state.db.clear_followups(&idea_id).map_err(e)
}

/// Ask a follow-up question about one idea. Streams `spark://followup-token`
/// and ends with exactly one `spark://followup-done` or `spark://followup-error`
/// for the run. The return value is the authoritative outcome: the saved turn,
/// `None` when cancelled, or an error. Cancel with `cancel_summarize`.
#[tauri::command]
pub async fn ask_followup(
    app: AppHandle,
    state: State<'_, AppState>,
    input: FollowUpInput,
) -> CmdResult<Option<crate::models::FollowUp>> {
    let run_id = input
        .run_id
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let fail = |message: String| {
        let _ = app.emit(
            "spark://followup-error",
            StreamError { run_id: run_id.clone(), message: message.clone() },
        );
        Err(message)
    };
    let prepared = match crate::followup::prepare(&state.db, &input.idea_id, &input.question, input.provider_id, input.model) {
        Ok(p) => p,
        Err(err) => return fail(err.to_string()),
    };
    let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let mut runs = state.cancels.lock().map_err(e)?;
        if runs.contains_key(&run_id) {
            return Err("run already active".into());
        }
        runs.insert(run_id.clone(), cancel_flag.clone());
    }
    let release = || {
        if let Ok(mut m) = state.cancels.lock() {
            m.remove(&run_id);
        }
    };
    let model = match prepared.model.clone() {
        Some(m) => m,
        None => match llm::list_models(&prepared.provider).await.map(|v| v.into_iter().next()) {
            Ok(Some(m)) => m.id,
            Ok(None) => {
                release();
                return fail("no model available — install one in Ollama or set a model".into());
            }
            Err(err) => {
                release();
                return fail(err.to_string());
            }
        },
    };
    let req = prepared.request(model.clone());
    let app2 = app.clone();
    let rid = run_id.clone();
    let flag = cancel_flag.clone();
    let start = std::time::Instant::now();
    let result = llm::chat(
        &prepared.provider,
        &req,
        move |delta| {
            let _ = app2.emit(
                "spark://followup-token",
                StreamToken { run_id: rid.clone(), delta: delta.to_string() },
            );
        },
        || flag.load(std::sync::atomic::Ordering::Relaxed),
    )
    .await;
    release();
    if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
        let _ = app.emit(
            "spark://followup-error",
            StreamError { run_id: run_id.clone(), message: "cancelled".into() },
        );
        return Ok(None);
    }
    let out = match result {
        Ok(out) => out,
        Err(llm::LlmError::Cancelled) => {
            let _ = app.emit(
                "spark://followup-error",
                StreamError { run_id: run_id.clone(), message: "cancelled".into() },
            );
            return Ok(None);
        }
        Err(err) => return fail(err.to_string()),
    };
    let latency = start.elapsed().as_millis() as i64;
    match crate::followup::finish(&state.db, &prepared, model, out, latency) {
        Ok(turn) => {
            let _ = app.emit("spark://followup-done", FollowUpDone { run_id: run_id.clone(), turn: turn.clone() });
            Ok(Some(turn))
        }
        Err(message) => fail(message),
    }
}

// ---- export ----
/// The slug and short id used to name an export. Shared by the desktop file
/// and the phone download, so both get the same name.
pub fn export_slug(title: &str) -> String {
    let slug_src = if title.is_empty() { "idea" } else { title };
    let slug: String = slug_src
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if slug.is_empty() {
        "idea".to_string()
    } else {
        slug.chars().take(48).collect()
    }
}

/// The idea as Markdown plus a download filename. Used by the phone bridge.
pub fn export_markdown_for(db: &crate::db::Db, id: &str) -> CmdResult<(String, String)> {
    let md = export_idea_markdown_inner(db, id)?;
    let idea = db.get_idea(id).map_err(e)?.ok_or("idea not found")?;
    let short_id: String = idea.id.chars().take(8).collect();
    Ok((md, format!("{}-{}.md", export_slug(&idea.title), short_id)))
}

#[tauri::command]
pub fn save_markdown_file(state: State<'_, AppState>, id: String) -> CmdResult<String> {
    let md = export_idea_markdown_inner(&state.db, &id)?;
    let idea = state.db.get_idea(&id).map_err(e)?.ok_or("idea not found")?;
    let dir = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("Markdown")
        .join("spark");
    std::fs::create_dir_all(&dir).map_err(e)?;
    let slug = export_slug(&idea.title);
    let dt = time::OffsetDateTime::now_utc();
    let date = format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}.{:03}",
        dt.year(),
        dt.month() as u8,
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
        dt.nanosecond() / 1_000_000,
    );
    let short_id: String = idea.id.chars().take(8).collect();
    write_unique_export(&dir, &slug, &date.to_string(), &short_id, &md)
        .map(|p| p.display().to_string())
}

fn write_unique_export(
    dir: &std::path::Path,
    slug: &str,
    date: &str,
    short_id: &str,
    md: &str,
) -> Result<std::path::PathBuf, String> {
    let mut path = dir.join(format!("{slug}-{date}-{short_id}.md"));
    let mut n = 1u32;
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                use std::io::Write;
                if let Err(err) = file.write_all(md.as_bytes()) {
                    let _ = std::fs::remove_file(&path);
                    return Err(err.to_string());
                }
                return Ok(path);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                path = dir.join(format!("{slug}-{date}-{short_id}-{n}.md"));
                n += 1;
                if n > 999 {
                    return Err("too many export collisions".into());
                }
            }
            Err(err) => return Err(err.to_string()),
        }
    }
}

fn export_idea_markdown_inner(db: &crate::db::Db, id: &str) -> CmdResult<String> {
    let idea = db.get_idea(id).map_err(e)?.ok_or("idea not found")?;
    let summaries = db.list_summaries(id).map_err(e)?;
    let mut md = String::new();
    let title = if idea.title.is_empty() {
        "Untitled idea"
    } else {
        &idea.title
    };
    md.push_str(&format!("# {title}\n\n"));
    if !idea.tags.is_empty() {
        md.push_str(&format!("`{}`\n\n", idea.tags.join("` `")));
    }
    md.push_str(&idea.body);
    md.push_str("\n\n---\n\n");
    for s in summaries.iter().take(1) {
        md.push_str(&format!(
            "## Distillation — {} ({}, {})\n\n",
            s.mode, s.model, s.created_at
        ));
        let generation = if s.status == "truncated" { "Incomplete model output" } else { "Model-generated, not verified" };
        md.push_str(&format!("> {generation}.\n"));
        match (&s.input_sha256, &s.source_revision) {
            (Some(hash), Some(revision)) if revision == &idea.updated_at => {
                md.push_str(&format!("> Input SHA-256: `{hash}`; source revision: `{revision}`.\n"));
            }
            (Some(hash), _) => {
                md.push_str(&format!("> Input SHA-256: `{hash}`; not established to match the current saved note.\n"));
            }
            (None, _) => md.push_str("> Legacy output: exact input was not recorded.\n"),
        }
        md.push('\n');
        md.push_str(&s.content);
        md.push('\n');
    }
    Ok(md)
}

#[tauri::command]
pub fn export_idea_markdown(state: State<'_, AppState>, id: String) -> CmdResult<String> {
    export_idea_markdown_inner(&state.db, &id)
}

/// Portable context pack v1 for one idea, as pretty JSON with a manifest digest.
/// A generic consumer needs no Spark runtime; the pack is context only, not authority.
#[tauri::command]
pub fn export_context_pack(
    state: State<'_, AppState>,
    idea_id: String,
    hints: Option<crate::context_pack::PackHints>,
) -> CmdResult<String> {
    let generated_at = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .map_err(|err| err.to_string())?;
    let pack = crate::context_pack::build_context_pack(
        &state.db,
        &idea_id,
        &hints.unwrap_or_default(),
        &generated_at,
    )?;
    serde_json::to_string_pretty(&pack).map_err(|err| err.to_string())
}

/// Verify a portable context pack's manifest digest without trusting its producer.
/// Returns `{valid, pack_id, completeness, error?}`; a mismatch is `valid: false`,
/// not a silent pass.
#[tauri::command]
pub fn verify_context_pack(json: String) -> CmdResult<serde_json::Value> {
    let pack: crate::context_pack::ContextPackV1 =
        serde_json::from_str(&json).map_err(|err| format!("not a context pack: {err}"))?;
    let check = crate::context_pack::verify_context_pack(&pack);
    Ok(serde_json::json!({
        "valid": check.is_ok(),
        "pack_id": pack.manifest.pack_id,
        "completeness": pack.manifest.completeness,
        "error": check.err(),
    }))
}

// ---- dictation (STT via voxtype/parakeet on Vulkan) ----
/// True while any dictation recording/transcription is active (manual mic or hotkey).
pub fn dictation_is_active(state: &AppState) -> bool {
    state.recording.lock().map(|g| g.is_some()).unwrap_or(false)
        || state
            .dictation_transcribing
            .load(std::sync::atomic::Ordering::Acquire)
}

#[tauri::command(async)]
pub fn dictation_status(state: State<'_, AppState>) -> CmdResult<serde_json::Value> {
    let recording = state
        .recording
        .lock()
        .map(|guard| guard.is_some())
        .unwrap_or(false);
    Ok(serde_json::json!({
        "recording": recording,
        "transcribing": state.dictation_transcribing.load(std::sync::atomic::Ordering::Acquire),
        "recorder_available": crate::stt::recorder_available(),
        "transcriber_available": crate::stt::voxtype_available(),
    }))
}

#[tauri::command(async)]
pub fn start_dictation(state: State<'_, AppState>) -> CmdResult<serde_json::Value> {
    start_dictation_inner(&state)
}

pub fn start_dictation_inner(state: &AppState) -> CmdResult<serde_json::Value> {
    let mut guard = state.recording.lock().map_err(e)?;
    if state
        .dictation_transcribing
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return Err("dictation transcription is still finishing".into());
    }
    if guard.is_some() {
        return Err("already recording".into());
    }
    let rec = crate::stt::start().map_err(|err| err.to_string())?;
    *guard = Some(rec);
    Ok(serde_json::json!({"recording": true}))
}

struct TranscribingGuard<'a>(&'a AppState);
impl Drop for TranscribingGuard<'_> {
    fn drop(&mut self) {
        self.0
            .dictation_transcribing
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

#[tauri::command]
pub async fn stop_dictation(state: State<'_, AppState>) -> CmdResult<serde_json::Value> {
    stop_dictation_inner(&state).await
}

pub async fn stop_dictation_inner(state: &AppState) -> CmdResult<serde_json::Value> {
    let rec = {
        let mut guard = state.recording.lock().map_err(e)?;
        let rec = guard.take().ok_or("not recording")?;
        state
            .dictation_transcribing
            .store(true, std::sync::atomic::Ordering::Release);
        rec
    };
    let _transcribing = TranscribingGuard(state);
    match crate::stt::stop_and_transcribe(rec).await {
        Ok((text, duration)) => Ok(serde_json::json!({"text": text, "duration_secs": duration})),
        Err(err) => Err(err.to_string()),
    }
}

#[tauri::command(async)]
pub fn cancel_dictation(state: State<'_, AppState>) -> CmdResult<()> {
    let rec = state.recording.lock().map_err(e)?.take();
    if let Some(rec) = rec {
        rec.discard();
    }
    Ok(())
}

// ---- window / capture ----
#[tauri::command]
pub fn show_capture(app: AppHandle) -> CmdResult<()> {
    if let Some(w) = app.get_webview_window("capture") {
        let _ = w.show();
        let _ = w.center();
        let _ = w.set_focus();
    }
    Ok(())
}
#[tauri::command]
pub fn hide_capture(app: AppHandle) -> CmdResult<()> {
    if let Some(w) = app.get_webview_window("capture") {
        let _ = w.hide();
    }
    Ok(())
}
/// Called by the main window once it has saved, after a quit request.
#[tauri::command]
pub async fn quit_app(app: AppHandle, state: State<'_, AppState>) -> CmdResult<()> {
    if dictation_is_active(&state) {
        return Err("Finish the voice recording before quitting".into());
    }
    app.exit(0);
    Ok(())
}

#[tauri::command]
pub fn capture_saved(app: AppHandle, idea_id: String, summarize: bool) -> CmdResult<()> {
    app.emit(
        "spark://captured",
        serde_json::json!({
            "idea_id": idea_id, "summarize": summarize, "show": false, "quick": true
        }),
    )
    .map_err(e)
}
#[tauri::command]
pub fn focus_main(app: AppHandle) -> CmdResult<()> {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.set_focus();
    }
    Ok(())
}

// ---- global shortcuts ----
#[tauri::command]
pub async fn configure_global_shortcut(app: AppHandle, action: String) -> CmdResult<String> {
    crate::global_shortcuts::configure_global_shortcut(app, action).await
}

#[tauri::command(async)]
pub fn global_shortcuts_status(
    state: State<'_, AppState>,
) -> Vec<crate::global_shortcuts::ShortcutBinding> {
    crate::global_shortcuts::global_shortcuts_status(state)
}

// ---- native (Hyprland) shortcut ownership ----
/// Whether this session can assign persistent Hyprland bindings.
#[tauri::command(async)]
pub fn native_shortcuts_available() -> bool {
    crate::hypr_keys::available()
}

/// Live Hyprland bindings for Spark's own actions.
#[tauri::command(async)]
pub fn native_shortcuts_status() -> CmdResult<Vec<crate::hypr_keys::ShortcutBinding>> {
    if !crate::hypr_keys::available() {
        return Err("Native Hyprland shortcuts are not available in this session".into());
    }
    crate::hypr_keys::status().map(|bindings| {
        bindings
            .into_iter()
            .map(|(action, trigger)| crate::hypr_keys::ShortcutBinding { action, trigger })
            .collect()
    })
}

/// Assign a persistent Hyprland chord to a Spark action.
#[tauri::command(async)]
pub fn native_shortcut_assign(action: String, chord: String) -> CmdResult<String> {
    if !crate::hypr_keys::available() {
        return Err("Native Hyprland shortcuts are not available in this session".into());
    }
    crate::hypr_keys::assign(&action, &chord)
}

/// Remove Spark's own Hyprland binding for an action.
#[tauri::command(async)]
pub fn native_shortcut_remove(action: String) -> CmdResult<String> {
    if !crate::hypr_keys::available() {
        return Err("Native Hyprland shortcuts are not available in this session".into());
    }
    crate::hypr_keys::remove(&action)
}

/// Translate a DOM `KeyboardEvent.code` into a chord Spark can assign.
#[tauri::command]
pub fn shortcut_chord_from_key(code: String) -> CmdResult<String> {
    crate::hypr_keys::dom_code_to_chord(&code)
}

/// A readable name for a keycode, for the Settings UI.
#[tauri::command]
pub fn shortcut_keycode_name(keycode: u32) -> String {
    crate::hypr_keys::keycode_name(keycode)
}

/// Read-only view of the shortcut dispatch state.
#[tauri::command]
pub fn shortcut_state(state: State<'_, AppState>) -> crate::shortcuts::ShortcutStateSnapshot {
    state.shortcuts.state()
}

// ---- capture-kind triage (advisory two-tier local decision cascade) ----
/// Classify a capture into a suggested kind. This is a SUGGESTION only: it
/// never moves, tags, suppresses, deletes, or certifies an idea, and never
/// attaches or confirms a receipt. The UI must show it as advisory with a
/// Dismiss action. No state is read from the UI beyond the note text itself.
#[tauri::command]
pub async fn triage_capture(
    state: State<'_, AppState>,
    text: String,
) -> CmdResult<crate::decisions::CascadeResult> {
    if !state.db.get_settings().map_err(e)?.triage_enabled {
        return Err("Kind suggestions are off in Settings".into());
    }
    crate::decisions::triage_capture(&text).await.map_err(e)
}

// ---- Tailscale web bridge: pairing (desktop-only) ----
/// Revoke a paired device. Its token stops working on the next request.
#[tauri::command]
pub fn bridge_revoke_device(name: String) -> CmdResult<bool> {
    crate::bridge_control::revoke(&name)
}

/// Paired device names. Never returns tokens or hashes.
#[tauri::command]
pub fn bridge_list_devices() -> CmdResult<Vec<String>> {
    let shared = crate::bridge_control::shared_devices()?;
    let reg = shared.read().map_err(|_| "device registry lock poisoned".to_string())?;
    Ok(reg.devices.iter().map(|d| d.name.clone()).collect())
}

/// The UI compiled into this binary, as a lookup the bridge can serve.
pub fn embedded_assets(app: &AppHandle) -> crate::bridge_server::AssetFn {
    let resolver = app.asset_resolver();
    Arc::new(move |path: &str| {
        resolver
            .get(path.to_string())
            .map(|a| (a.bytes.to_vec(), a.mime_type.to_string()))
    })
}

/// Bridge state for Settings: on/off, the phone URL, paired devices, and why it
/// cannot be enabled when Tailscale is missing.
#[tauri::command(async)]
pub fn bridge_status(state: State<'_, AppState>) -> CmdResult<crate::bridge_control::BridgeStatus> {
    Ok(crate::bridge_control::status(&state.db))
}

/// Turn the bridge on or off. Enabling publishes Spark to the tailnet over HTTPS.
#[tauri::command(async)]
pub fn bridge_set_enabled(
    app: AppHandle,
    state: State<'_, AppState>,
    enabled: bool,
) -> CmdResult<crate::bridge_control::BridgeStatus> {
    if enabled {
        crate::bridge_control::enable(&state.db, embedded_assets(&app))
    } else {
        crate::bridge_control::disable(&state.db)
    }
}

/// Create a one-time pairing link and QR code for a named device. Nothing
/// lasting is in it: the code works once and expires in minutes.
#[tauri::command(async)]
pub fn bridge_offer_pairing(
    state: State<'_, AppState>,
    name: String,
) -> CmdResult<crate::bridge_control::PairingOffer> {
    crate::bridge_control::offer_pairing(&state.db, &name)
}

/// Devices asking to be paired, each with the six-digit code both screens show.
#[tauri::command]
pub fn bridge_pending_requests() -> Vec<crate::bridge::RequestView> {
    crate::bridge_control::pending_requests()
}

/// Approve a pairing request under a name. Only a human at the desktop can do
/// this; no `/api` route reaches it.
#[tauri::command]
pub fn bridge_approve_request(id: String, name: String) -> CmdResult<()> {
    crate::bridge_control::approve_request(&id, &name)
}

#[tauri::command]
pub fn bridge_deny_request(id: String) -> bool {
    crate::bridge_control::deny_request(&id)
}

#[cfg(test)]
mod export_tests {
    use super::write_unique_export;

    #[test]
    fn export_collision_never_truncates_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let first = write_unique_export(
            dir.path(),
            "idea",
            "20261119-120000.000",
            "12345678",
            "first",
        )
        .unwrap();
        let second = write_unique_export(
            dir.path(),
            "idea",
            "20261119-120000.000",
            "12345678",
            "second",
        )
        .unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read_to_string(first).unwrap(), "first");
        assert_eq!(std::fs::read_to_string(second).unwrap(), "second");
    }
}
