//! The typed Tauri command surface — the contract between UI and core.
use crate::db::Db;
use crate::llm::{self, ChatRequest};
use crate::models::*;
use crate::prompts;
use crate::theme;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager, State};

pub struct ActiveRecording {
    pub owner: String,
    pub id: String,
    pub recording: crate::stt::Recording,
}
pub struct QuitRequest {
    pub id: String,
    pub main_ready: bool,
    pub capture_ready: bool,
}
pub struct AppState {
    pub db: Db,
    /// run_id -> cancel flag. Set true to abort an in-flight stream.
    pub cancels: Mutex<HashMap<String, Arc<std::sync::atomic::AtomicBool>>>,
    /// Active dictation recording, if any.
    pub recording: Mutex<Option<ActiveRecording>>,
    /// True while the stopped WAV is being transcribed.
    pub dictation_transcribing: std::sync::atomic::AtomicBool,
    pub quit_request: Mutex<Option<QuitRequest>>,
    pub provider_updates: tokio::sync::Mutex<()>,
    pub triage_slots: tokio::sync::Semaphore,
    /// Unified global shortcuts manager (quick capture + dictation).
    pub global_shortcuts: crate::global_shortcuts::GlobalShortcuts,
    /// Wake-word detection with VAD.
    pub wake_word: crate::wake_word::WakeWordManager,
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
#[tauri::command]
pub fn create_cluster(state: State<'_, AppState>, name: String, color: Option<String>, description: Option<String>) -> CmdResult<Cluster> {
    state.db.create_cluster(&name, &color.unwrap_or_else(|| "#798186".into()), &description.unwrap_or_default()).map_err(e)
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
pub fn list_ideas(state: State<'_, AppState>, cluster_id: Option<String>, limit: Option<i64>) -> CmdResult<Vec<IdeaListItem>> {
    state.db.list_ideas(cluster_id.as_deref(), limit.unwrap_or(200)).map_err(e)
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
    #[serde(default)]
    pub dictation_sessions: Vec<String>,
    pub draft: Option<DraftAck>,
}
#[tauri::command]
pub fn create_idea(state: State<'_, AppState>, window: tauri::WebviewWindow, input: NewIdea) -> CmdResult<Idea> {
    if let Some(ack)=&input.draft { validate_draft_ack(ack)?; }
    state.db.create_idea_with_draft(
        input.cluster_id.as_deref(),
        &input.title.unwrap_or_default(),
        &input.body.unwrap_or_default(),
        &input.tags.unwrap_or_default(),
        &input.source.unwrap_or_else(|| "app".into()),
        window.label(),
        &input.dictation_sessions,
        input.draft.as_ref(),
    ).map_err(e)
}
#[derive(Deserialize)]
pub struct UpdateIdea {
    pub id: String,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub cluster_id: Option<String>,
    pub pinned: bool,
    pub expected_updated_at: String,
    #[serde(default)]
    pub dictation_sessions: Vec<String>,
    pub draft: Option<DraftAck>,
}
#[tauri::command]
pub fn update_idea(state: State<'_, AppState>, window: tauri::WebviewWindow, input: UpdateIdea) -> CmdResult<String> {
    if let Some(ack)=&input.draft { validate_draft_ack(ack)?; }
    state.db.update_idea_with_draft(&input.id, &input.title, &input.body, &input.tags, input.cluster_id.as_deref(), input.pinned, &input.expected_updated_at,window.label(),&input.dictation_sessions,input.draft.as_ref())
}
fn validate_draft_ack(ack:&DraftAck) -> CmdResult<()> {
    if uuid::Uuid::parse_str(&ack.id).is_err() || ack.generation<0 || ack.generation>9_007_199_254_740_991 {
        Err("invalid draft generation".into())
    } else { Ok(()) }
}

#[tauri::command]
pub fn stage_draft(state: State<'_,AppState>,window:tauri::WebviewWindow,ack:DraftAck,payload:DraftPayload) -> CmdResult<()> {
    validate_draft_ack(&ack)?;
    if payload.title.len()>65536 || payload.body.len()>8*1024*1024 || payload.tags.len()>100 || payload.tags.iter().any(|t|t.len()>4096) || payload.dictation_sessions.len()>100 {
        return Err("draft exceeds size limits".into());
    }
    state.db.stage_draft(window.label(),&ack,&payload).map_err(e)
}

#[tauri::command]
pub fn delete_idea(state: State<'_, AppState>, id: String, expected_revision: String) -> CmdResult<()> {
    state.db.trash_idea(&id,&expected_revision).map_err(|err| match err {
        rusqlite::Error::QueryReturnedNoRows => "idea changed or is already in Trash".into(),
        other => other.to_string()
    })
}
#[tauri::command]
pub fn list_trash(state: State<'_, AppState>) -> CmdResult<Vec<(String,String,String)>> {
    state.db.list_trash().map_err(e)
}
#[tauri::command]
pub fn restore_idea(state: State<'_, AppState>,id:String) -> CmdResult<()> {
    state.db.restore_idea(&id).map_err(e)
}
#[tauri::command]
pub fn purge_idea(state: State<'_, AppState>,id:String) -> CmdResult<()> {
    state.db.purge_idea(&id).map_err(e)
}
#[tauri::command]
pub fn search(state: State<'_, AppState>, query: String, limit: Option<i64>) -> CmdResult<Vec<SearchResult>> {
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
    prompts::MODES.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

// ---- providers / settings ----
#[tauri::command]
pub fn list_providers(state: State<'_, AppState>) -> CmdResult<Vec<ProviderView>> {
    Ok(state.db.list_providers().map_err(e)?.into_iter().map(ProviderView::from).collect())
}
/// Provider URLs receive the API key as a Bearer token. Require https, or
/// plain http only for loopback (local Ollama). Reject anything else so a
/// mistyped/pasted URL cannot silently exfiltrate the key (F-12).
fn require_inference_permission(url: &str, allow_remote: bool) -> CmdResult<()> {
    let parsed = reqwest::Url::parse(url.trim()).map_err(|_| "invalid base URL".to_string())?;
    // Only explicit loopback IP addresses qualify without consent. localhost
    // is resolved by the OS, and is not itself a guaranteed loopback address.
    if allow_remote || matches!(parsed.host_str(), Some("127.0.0.1" | "[::1]")) {
        Ok(())
    } else {
        Err("Remote provider access is disabled; enable it in Settings to send requests outside loopback".into())
    }
}

fn validate_base_url(url: &str) -> CmdResult<()> {
    let parsed = reqwest::Url::parse(url.trim()).map_err(|_| "invalid base URL".to_string())?;
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.query().is_some() || parsed.fragment().is_some() || parsed.host_str().is_none() {
        return Err("provider base URL must have a host and no credentials, query, or fragment".into());
    }
    let host = parsed.host_str().unwrap_or("");
    let loopback = host == "127.0.0.1" || host == "::1" || host == "[::1]";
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
async fn drain_secret_cleanup(db: &Db) -> bool {
    let Ok(pending)=db.pending_secret_cleanup() else { return false };
    for (slot,id,kind,endpoint) in pending {
        if crate::secrets::clear(&id,&kind,&endpoint,&slot).await.is_err() { continue; }
        if db.finish_secret_cleanup(&slot).is_err() { return false; }
    }
    db.pending_secret_cleanup().is_ok_and(|rows| rows.is_empty())
}

#[tauri::command]
pub async fn upsert_provider(state: State<'_, AppState>, input: ProviderInput) -> CmdResult<ProviderView> {
    let _guard=state.provider_updates.lock().await;
    if state.quit_request.lock().map_err(e)?.is_some() { return Err("quit in progress".into()); }
    validate_base_url(&input.base_url)?;
    if !matches!(input.kind.as_str(), "ollama" | "openai_compat") { return Err("unsupported provider kind".into()); }
    let id=input.id.filter(|s| !s.is_empty()).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if id.len()>128 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c=='-' || c=='_') {
        return Err("invalid provider id".into());
    }
    let old=state.db.get_provider(&id).map_err(e)?;
    let mut p=Provider {
        id:id.clone(), kind:input.kind, name:input.name,
        base_url:input.base_url.trim().trim_end_matches('/').to_string(),
        api_key:None,secret_slot:None,default_model:input.default_model.unwrap_or_default(),
        enabled:input.enabled.unwrap_or(true),
    };
    let key=input.api_key.filter(|k| !k.is_empty()).or_else(|| old.as_ref()
        .filter(|o| o.base_url==p.base_url && o.kind==p.kind).and_then(|o| o.api_key.clone()));
    if let Some(key)=key {
        crate::secrets::validate_key(&key)?;
        let slot=uuid::Uuid::new_v4().to_string();
        // Record cleanup intent before storing. If Spark crashes before the
        // provider transaction commits, no untracked secret is created.
        state.db.queue_secret_cleanup(&p,&slot).map_err(e)?;
        crate::secrets::store(&p,&slot,&key).await?;
        p.secret_slot=Some(slot);
    }
    state.db.upsert_provider(&p).map_err(e)?;
    if !drain_secret_cleanup(&state.db).await {
        eprintln!("Spark: detached Secret Service items pending cleanup");
    }
    state.db.get_provider(&id).map_err(e)?.map(ProviderView::from).ok_or("provider not found after upsert".into())
}
#[tauri::command]
pub async fn clear_provider_key(state: State<'_, AppState>, id: String) -> CmdResult<String> {
    let _guard=state.provider_updates.lock().await;
    if state.quit_request.lock().map_err(e)?.is_some() { return Err("quit in progress".into()); }
    state.db.clear_provider_key(&id).map_err(e)?;
    Ok(if drain_secret_cleanup(&state.db).await { "Credential removed".into() } else { "Credential detached; keyring cleanup pending".into() })
}
#[tauri::command]
pub async fn delete_provider(state: State<'_, AppState>, id: String) -> CmdResult<String> {
    let _guard=state.provider_updates.lock().await;
    if state.quit_request.lock().map_err(e)?.is_some() { return Err("quit in progress".into()); }
    if id=="ollama" { return Err("default local provider cannot be deleted".into()); }
    state.db.delete_provider(&id).map_err(e)?;
    Ok(if drain_secret_cleanup(&state.db).await { "Provider removed".into() } else { "Provider removed; keyring cleanup pending".into() })
}
#[tauri::command]
pub async fn retry_secret_cleanup(state: State<'_, AppState>) -> CmdResult<bool> {
    let _guard=state.provider_updates.lock().await;
    if state.quit_request.lock().map_err(e)?.is_some() { return Err("quit in progress".into()); }
    Ok(drain_secret_cleanup(&state.db).await)
}
#[tauri::command]
pub async fn list_models(state: State<'_, AppState>, provider_id: String) -> CmdResult<Vec<ModelInfo>> {
    let mut p = state.db.get_provider(&provider_id).map_err(e)?.ok_or("provider not found")?;
    validate_base_url(&p.base_url)?;
    require_inference_permission(&p.base_url, state.db.get_settings().map_err(e)?.allow_remote_inference)?;
    crate::secrets::resolve(&mut p).await?;
    require_inference_permission(&p.base_url, state.db.get_settings().map_err(e)?.allow_remote_inference)?;
    llm::list_models(&p).await.map_err(e)
}
#[tauri::command]
pub fn get_settings(state: State<'_, AppState>) -> CmdResult<Settings> {
    state.db.get_settings().map_err(e)
}
#[tauri::command]
pub fn set_setting(state: State<'_, AppState>, key: String, value: String) -> CmdResult<()> {
    match key.as_str() {
        "active_provider_id" => {
            let provider = state.db.get_provider(&value).map_err(e)?.ok_or("provider not found")?;
            if !provider.enabled { return Err("provider disabled".into()); }
        }
        "active_cluster_id" if !value.is_empty() => {
            if !state.db.list_clusters().map_err(e)?.iter().any(|cluster| cluster.id == value) {
                return Err("cluster is missing or archived".into());
            }
        }
        "summarize_mode_default" if !prompts::is_valid_mode(&value) => return Err("invalid summarize mode".into()),
        "follow_omarchy_theme" | "wake_word_enabled" | "allow_remote_inference" if !matches!(value.as_str(), "0" | "1") => return Err("invalid boolean setting".into()),
        "dictation_hotkey_mode" if !matches!(value.as_str(), "hold" | "toggle") => return Err("invalid hotkey mode".into()),
        "active_cluster_id" | "summarize_mode_default" | "follow_omarchy_theme" | "wake_word_enabled" | "dictation_hotkey_mode" | "active_model" | "allow_remote_inference" => {}
        _ => return Err("unknown or restricted setting".into()),
    }
    if value.len() > 4096 { return Err("setting exceeds size limit".into()); }
    if key == "wake_word_enabled" && value == "1" { return Err("Use the explicit one-shot wake listener control".into()); }
    state.db.set_setting(&key, &value).map_err(e)?;
    if key == "allow_remote_inference" && value == "0" {
        // Conservative revocation: stop outstanding summary requests, including
        // local requests, rather than leave a previously authorized remote run.
        for flag in state.cancels.lock().map_err(e)?.values() {
            flag.store(true, std::sync::atomic::Ordering::Release);
        }
    }
    Ok(())
}
#[tauri::command]
pub fn get_theme(state: State<'_, AppState>) -> CmdResult<ThemePalette> {
    let s = state.db.get_settings().map_err(e)?;
    Ok(if s.follow_omarchy_theme { theme::read_omarchy() } else { theme::default_palette() })
}

// ---- test connection ----
#[tauri::command]
pub async fn test_provider(state: State<'_, AppState>, provider_id: String, model: Option<String>) -> CmdResult<String> {
    let mut p = state.db.get_provider(&provider_id).map_err(e)?.ok_or("provider not found")?;
    validate_base_url(&p.base_url)?;
    require_inference_permission(&p.base_url, state.db.get_settings().map_err(e)?.allow_remote_inference)?;
    crate::secrets::resolve(&mut p).await?;
    require_inference_permission(&p.base_url, state.db.get_settings().map_err(e)?.allow_remote_inference)?;
    let model = model.filter(|m| !m.is_empty())
        .or_else(|| if p.default_model.is_empty() { None } else { Some(p.default_model.clone()) })
        .ok_or("no model to test")?;
    let req = ChatRequest { system: "You are terse.".into(), user: "Reply with exactly: OK".into(), model, temperature: 0.0 };
    let start = std::time::Instant::now();
    let out = llm::chat(&p, &req, |_| {}, || false).await.map_err(e)?;
    if out.truncated || out.content.trim() != "OK" { return Err("provider did not return a complete OK response".into()); }
    Ok(format!("ok in {}ms", start.elapsed().as_millis()))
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

struct RunRegistration<'a> {
    runs: &'a std::sync::Mutex<std::collections::HashMap<String, Arc<std::sync::atomic::AtomicBool>>>,
    id: String,
}
impl Drop for RunRegistration<'_> {
    fn drop(&mut self) {
        if let Ok(mut runs) = self.runs.lock() { runs.remove(&self.id); }
    }
}

#[tauri::command]
pub async fn summarize(app: AppHandle, state: State<'_, AppState>, input: SummarizeInput) -> CmdResult<String> {
    if state.quit_request.lock().map_err(e)?.is_some() { return Err("quit in progress".into()); }
    if !prompts::is_valid_mode(&input.mode) {
        return Err(format!("unknown mode: {}", input.mode));
    }
    let settings = state.db.get_settings().map_err(e)?;
    let provider_id = input.provider_id.unwrap_or_else(|| settings.active_provider_id.clone());
    let mut provider = state.db.get_provider(&provider_id).map_err(e)?.ok_or("provider not found")?;
    validate_base_url(&provider.base_url)?;
    require_inference_permission(&provider.base_url, settings.allow_remote_inference)?;
    if !provider.enabled { return Err("provider disabled".into()); }

    // Resolve the text to summarize.
    let idea = state.db.get_idea(&input.idea_id).map_err(e)?.ok_or("idea not found")?;
    let text = if idea.title.trim().is_empty() { idea.body.clone() } else { format!("{}\n\n{}", idea.title, idea.body) };
    if input.text.as_ref().is_some_and(|requested| requested != &text) {
        return Err("idea revision conflict; save the note before summarizing".into());
    }
    if text.len() > 1024 * 1024 { return Err("summary input exceeds 1 MiB".into()); }
    if text.trim().is_empty() {
        return Err("nothing to summarize — the buffer is empty".into());
    }

    // Resolve model: explicit > provider default > settings active > first available.
    let mut model = input.model.filter(|m| !m.is_empty())
        .or_else(|| if provider_id == settings.active_provider_id && !settings.active_model.is_empty() { Some(settings.active_model.clone()) } else { None })
        .or_else(|| if provider.default_model.is_empty() { None } else { Some(provider.default_model.clone()) });

    // Register the cancel flag BEFORE any await so an early Stop still works.
    let run_id = input.run_id
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let quit = state.quit_request.lock().map_err(e)?;
        if quit.is_some() { return Err("quit in progress".into()); }
        let mut runs = state.cancels.lock().map_err(e)?;
        if runs.contains_key(&run_id) { return Err("duplicate run id".into()); }
        if runs.len() >= 4 { return Err("too many active inference runs".into()); }
        runs.insert(run_id.clone(), cancel_flag.clone());
    }

    // Keep the registration alive until all persistence and event delivery
    // finish, including early returns and dropped futures.
    let _registration = RunRegistration { runs: &state.cancels, id: run_id.clone() };

    if let Err(err)=crate::secrets::resolve(&mut provider).await {

        return Err(err);
    }
    if let Err(err)=require_inference_permission(&provider.base_url, state.db.get_settings().map_err(e)?.allow_remote_inference) {

        return Err(err);
    }
    if model.is_none() {
        let list_future = llm::list_models(&provider);
        tokio::pin!(list_future);
        let listed = loop {
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {

                let _ = app.emit("spark://error", StreamError { run_id: run_id.clone(), message: "cancelled".into() });
                return Ok(run_id);
            }
            tokio::select! {
                result = &mut list_future => break result,
                _ = tokio::time::sleep(std::time::Duration::from_millis(150)) => {}
            }
        };
        match listed {
            Ok(models) if models.len() == 1 => model = models.first().map(|m| m.id.clone()),
            Ok(_) => return Err("select a model explicitly in Settings".into()),
            Err(err) => {

                return Err(err.to_string());
            }
        }
    }
    let model = match model {
        Some(m) => m,
        None => {

            return Err("no model available — install one in Ollama or set a model".into());
        }
    };

    let system = prompts::system_prompt(&input.mode);
    let phash = prompts::prompt_hash(&input.mode);
    use sha2::{Digest, Sha256};
    let receipt = SummaryReceipt {
        run_id: run_id.clone(),
        input_revision: idea.updated_at.clone(),
        input_hash: hex::encode(Sha256::digest(text.as_bytes())),
        prompt_hash_full: hex::encode(Sha256::digest(system.as_bytes())),
        system_prompt: system.clone(),
        provider_id: provider_id.clone(),
        provider_kind: provider.kind.clone(),
        base_url: provider.base_url.clone(),
        temperature: 0.3,
    };
    let req = ChatRequest { system, user: text, model: model.clone(), temperature: 0.3 };

    let app2 = app.clone();
    let rid = run_id.clone();
    let token_idea_id = input.idea_id.clone();
    let start = std::time::Instant::now();
    let result = llm::chat(&provider, &req, move |delta| {
        let _ = app2.emit("spark://token", StreamToken { run_id: rid.clone(), idea_id: token_idea_id.clone(), delta: delta.to_string() });
    }, || cancel_flag.load(std::sync::atomic::Ordering::Relaxed)).await;

    let latency = start.elapsed().as_millis() as i64;

    match result {
        Ok(out) => {
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = app.emit("spark://error", StreamError { run_id: run_id.clone(), message: "cancelled".into() });
                return Ok(run_id);
            }
            let summary = Summary {
                id: uuid::Uuid::new_v4().to_string(),
                idea_id: input.idea_id,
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
                status: if out.truncated { "truncated".into() } else { "ok".into() },
            };
            if let Err(err) = state.db.insert_summary_receipt(&summary, &receipt) {
                let message = err.to_string();
                let _ = app.emit("spark://error", StreamError { run_id: run_id.clone(), message: message.clone() });
                return Err(message);
            }
            let _ = app.emit("spark://done", StreamDone { run_id: run_id.clone(), summary });
            Ok(run_id)
        }
        Err(llm::LlmError::Cancelled) => {
            let _ = app.emit("spark://error", StreamError { run_id: run_id.clone(), message: "cancelled".into() });
            Ok(run_id)
        }
        Err(err) => {
            let msg = err.to_string();
            let _ = app.emit("spark://error", StreamError { run_id: run_id.clone(), message: msg.clone() });
            Err(msg)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_inference_requires_opt_in() {
        assert!(require_inference_permission("http://127.0.0.1:11434", false).is_ok());
        assert!(require_inference_permission("http://[::1]:11434", false).is_ok());
        assert!(require_inference_permission("https://example.com/v1", false).is_err());
        assert!(require_inference_permission("https://example.com/v1", true).is_ok());
    }

    #[test]
    fn base_url_validation() {
        // F-12: https anywhere; http only for loopback; reject the rest.
        assert!(validate_base_url("https://integrate.api.nvidia.com/v1").is_ok());
        assert!(validate_base_url("http://127.0.0.1:11434").is_ok());
        assert!(validate_base_url("http://localhost:11434").is_err());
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
    if let Some(flag) = state.cancels.lock().unwrap().get(&run_id) {
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(())
}

// ---- export ----
#[tauri::command]
pub fn save_markdown_file(state: State<'_, AppState>, id: String) -> CmdResult<String> {
    let md = export_idea_markdown_inner(&state, &id)?;
    let idea = state.db.get_idea(&id).map_err(e)?.ok_or("idea not found")?;
    let dir = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("Markdown")
        .join("spark");
    std::fs::create_dir_all(&dir).map_err(e)?;
    let slug_src = if idea.title.is_empty() { "idea" } else { &idea.title };
    let slug: String = slug_src
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let slug = if slug.is_empty() { "idea".to_string() } else { slug.chars().take(48).collect() };
    let dt = time::OffsetDateTime::now_utc();
    let date = format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}.{:03}",
        dt.year(), dt.month() as u8, dt.day(),
        dt.hour(), dt.minute(), dt.second(), dt.nanosecond() / 1_000_000,
    );
    let short_id: String = idea.id.chars().take(8).collect();
    write_unique_export(&dir, &slug, &date.to_string(), &short_id, &md).map(|p| p.display().to_string())
}

fn write_unique_export(dir: &std::path::Path, slug: &str, date: &str, short_id: &str, md: &str) -> Result<std::path::PathBuf, String> {
    let mut path = dir.join(format!("{slug}-{date}-{short_id}.md"));
    let mut n = 1u32;
    loop {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(mut file) => {
                use std::io::Write;
                if let Err(err) = file.write_all(md.as_bytes()) {
                    let _ = std::fs::remove_file(&path);
                    return Err(err.to_string());
                }
                if let Err(err) = file.sync_all() {
                    let _ = std::fs::remove_file(&path);
                    return Err(err.to_string());
                }
                return Ok(path);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                path = dir.join(format!("{slug}-{date}-{short_id}-{n}.md"));
                n += 1;
                if n > 999 { return Err("too many export collisions".into()); }
            }
            Err(err) => return Err(err.to_string()),
        }
    }
}

fn export_idea_markdown_inner(state: &State<'_, AppState>, id: &str) -> CmdResult<String> {
    let idea = state.db.get_idea(id).map_err(e)?.ok_or("idea not found")?;
    let summaries = state.db.list_summaries(id).map_err(e)?;
    let mut md = String::new();
    let title = if idea.title.is_empty() { "Untitled idea" } else { &idea.title };
    md.push_str(&format!("# {title}\n\n"));
    if !idea.tags.is_empty() {
        md.push_str(&format!("`{}`\n\n", idea.tags.join("` `")));
    }
    md.push_str(&idea.body);
    md.push_str("\n\n---\n\n");
    for s in &summaries {
        md.push_str(&format!("## Distillation — {} ({}, {})\n\n", s.mode, s.model, s.created_at));
        md.push_str(&format!("Status: {}\n\n",s.status));
        match state.db.get_summary_receipt(&s.id).map_err(e)? {
            Some(receipt) => {
                md.push_str(&format!("Run: {} · input revision: {} · input SHA-256: {} · prompt SHA-256: {}\n\n",receipt.run_id,receipt.input_revision,receipt.input_hash,receipt.prompt_hash_full));
                if receipt.input_revision != idea.updated_at { md.push_str("Generated from an older revision.\n\n"); }
            }
            None => md.push_str("Historical summary: exact input provenance unavailable.\n\n"),
        }
        md.push_str(&s.content);
        md.push_str("\n\n");
    }
    Ok(md)
}

#[tauri::command]
pub fn export_idea_markdown(state: State<'_, AppState>, id: String) -> CmdResult<String> {
    export_idea_markdown_inner(&state, &id)
}

// ---- dictation (STT via voxtype/parakeet on Vulkan) ----
/// True while any dictation recording/transcription is active (manual mic or hotkey).
/// Used by the wake-word listener to avoid starting a second pw-record on the same device.
pub fn dictation_is_active(state: &AppState) -> bool {
    state.recording.lock().map(|g| g.is_some()).unwrap_or(false)
        || state.dictation_transcribing.load(std::sync::atomic::Ordering::Acquire)
        || state.wake_word.busy()
}

#[tauri::command]
pub fn dictation_status(state: State<'_, AppState>) -> CmdResult<serde_json::Value> {
    let recording = state.recording.lock().unwrap().is_some();
    Ok(serde_json::json!({
        "recording": recording,
        "transcribing": state.dictation_transcribing.load(std::sync::atomic::Ordering::Acquire),
        "wake_word_active": state.wake_word.busy(),
        "recorder_available": crate::stt::recorder_available(),
        "transcriber_available": crate::stt::voxtype_available(),
    }))
}

#[tauri::command]
pub fn start_dictation(state: State<'_, AppState>, window: tauri::WebviewWindow) -> CmdResult<serde_json::Value> {
    start_dictation_inner(&state, window.label())
}
pub fn start_dictation_inner(state: &AppState, owner: &str) -> CmdResult<serde_json::Value> {
    let quit = state.quit_request.lock().map_err(e)?;
    if quit.is_some() { return Err("quit in progress".into()); }
    let mut guard = state.recording.lock().map_err(e)?;
    if state.dictation_transcribing.load(std::sync::atomic::Ordering::Acquire) {
        return Err("dictation transcription is still finishing".into());
    }
    if guard.is_some() || state.wake_word.busy() { return Err("microphone is already reserved".into()); }
    let rec = crate::stt::start().map_err(e)?;
    let id = uuid::Uuid::new_v4().to_string();
    *guard = Some(ActiveRecording { owner: owner.into(), id: id.clone(), recording: rec });
    Ok(serde_json::json!({"recording": true, "session_id": id}))
}
struct TranscribingGuard<'a>(&'a std::sync::atomic::AtomicBool);
impl Drop for TranscribingGuard<'_> {
    fn drop(&mut self) { self.0.store(false, std::sync::atomic::Ordering::Release); }
}

#[tauri::command]
pub async fn stop_dictation(state: State<'_, AppState>, window: tauri::WebviewWindow, session_id: String) -> CmdResult<serde_json::Value> {
    stop_dictation_inner(&state, window.label(), &session_id).await
}
pub async fn stop_dictation_inner(state: &AppState, owner: &str, session_id: &str) -> CmdResult<serde_json::Value> {
    let rec = {
        let mut guard = state.recording.lock().map_err(e)?;
        let active = guard.as_ref().ok_or("not recording")?;
        if active.owner != owner || active.id != session_id { return Err("dictation session ownership mismatch".into()); }
        let rec = guard.take().ok_or("not recording")?;
        state.dictation_transcribing.store(true, std::sync::atomic::Ordering::Release);
        rec.recording
    };
    let _transcribing = TranscribingGuard(&state.dictation_transcribing);
    match crate::stt::stop_and_transcribe(rec).await {
        Ok((text, duration)) => {
            state.db.record_dictation(session_id,owner,&text,duration).map_err(e)?;
            Ok(serde_json::json!({"text":text,"duration_secs":duration,"session_id":session_id}))
        }
        Err(err) => Err(err.to_string()),
    }
}
pub fn cancel_owned_recording(state: &AppState, owner: &str, session_id: &str) -> CmdResult<()> {
    let mut guard = state.recording.lock().map_err(e)?;
    if guard.as_ref().is_some_and(|r| r.owner == owner && r.id == session_id) {
        if let Some(rec) = guard.take() { rec.recording.discard(); }
        Ok(())
    } else { Err("dictation session ownership mismatch".into()) }
}
#[tauri::command]
pub fn cancel_dictation(state: State<'_, AppState>, window: tauri::WebviewWindow, session_id: String) -> CmdResult<()> {
    cancel_owned_recording(&state,window.label(),&session_id)
}

pub fn request_quit(app: &AppHandle) {
    let Some(state) = app.try_state::<AppState>() else { return };
    let id = uuid::Uuid::new_v4().to_string();
    if let Ok(mut request) = state.quit_request.lock() {
        if request.is_some() { return; }
        if dictation_is_active(&state)
            || state.cancels.lock().map(|runs| !runs.is_empty()).unwrap_or(true)
            || state.triage_slots.available_permits() == 0
            || state.provider_updates.try_lock().is_err()
        {
            let _ = app.emit("spark://dictation-close-blocked", ());
            return;
        }
        *request = Some(QuitRequest { id:id.clone(), main_ready:false, capture_ready:false });
    } else { return; }
    let _ = app.emit("spark://quit-requested", id.clone());
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(15)).await;
        if let Some(state) = app.try_state::<AppState>() {
            if let Ok(mut request) = state.quit_request.lock() {
                if request.as_ref().is_some_and(|q| q.id == id && !(q.main_ready && q.capture_ready)) {
                    *request = None;
                    let _ = app.emit("spark://quit-cancelled", id);
                }
            }
        }
    });
}
#[tauri::command]
pub fn approve_quit(app: AppHandle, state: State<'_, AppState>, window: tauri::WebviewWindow, request_id: String, ready: bool) -> CmdResult<()> {
    let should_exit = {
        let mut request = state.quit_request.lock().map_err(e)?;
        let q = request.as_mut().ok_or("no pending quit")?;
        if q.id != request_id { return Err("stale quit request".into()); }
        if !ready {
            *request = None;
            let _ = app.emit("spark://quit-cancelled", request_id);
            return Ok(());
        }
        match window.label() {
            "main" => q.main_ready = true,
            "capture" => q.capture_ready = true,
            _ => return Err("invalid quit voter".into()),
        }
        q.main_ready && q.capture_ready
    };
    if should_exit {
        if dictation_is_active(&state) || state.cancels.lock().map(|runs| !runs.is_empty()).unwrap_or(true) {
            *state.quit_request.lock().map_err(e)? = None;
            let _ = app.emit("spark://quit-cancelled", request_id);
            return Err("active operation prevents quit".into());
        }
        state.wake_word.stop()?;
        app.exit(0);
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
pub fn hide_capture(app: AppHandle, state: State<'_, AppState>) -> CmdResult<()> {
    if dictation_is_active(&state) { return Err("stop dictation before hiding capture".into()); }
    if let Some(w) = app.get_webview_window("capture") {
        let _ = w.hide();
    }
    Ok(())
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

#[tauri::command]
pub fn global_shortcuts_status(state: State<'_, AppState>) -> Vec<(String, String)> {
    crate::global_shortcuts::global_shortcuts_status(state)
}

// ---- capture-kind triage (advisory two-tier local decision cascade) ----
/// Classify a capture into a suggested kind. This is a SUGGESTION only: it
/// never moves, tags, suppresses, deletes, or certifies an idea, and never
/// attaches or confirms a receipt. The UI must show it as advisory with a
/// Dismiss action. No state is read from the UI beyond the note text itself.
#[tauri::command]
pub async fn triage_capture(state: State<'_, AppState>, idea_id: String, expected_revision: String) -> CmdResult<crate::decisions::CascadeResult> {
    let _permit = {
        let quit = state.quit_request.lock().map_err(e)?;
        if quit.is_some() { return Err("quit in progress".into()); }
        state.triage_slots.try_acquire().map_err(|_| "another triage is active")?
    };
    let idea = state.db.get_idea(&idea_id).map_err(e)?.ok_or("idea not found")?;
    if idea.updated_at != expected_revision { return Err("idea revision conflict".into()); }
    let text = if idea.title.trim().is_empty() { idea.body } else { format!("{}\n\n{}",idea.title,idea.body) };
    if text.trim().is_empty() || text.len() > 1024 * 1024 { return Err("invalid triage input size".into()); }
    let result = crate::decisions::triage_capture(&text).await.map_err(e)?;
    state.db.insert_decision_receipt(&idea_id,&expected_revision,&result).map_err(e)?;
    Ok(result)
}

// ---- one-shot local wake word ----
#[tauri::command]
pub async fn wake_word_start(state: State<'_, AppState>, app: AppHandle) -> CmdResult<String> {
    crate::wake_word::WakeWordManager::start(app,state.wake_word.clone()).await
}
#[tauri::command]
pub fn wake_word_stop(state: State<'_, AppState>) -> CmdResult<String> {
    state.wake_word.stop()
}
#[tauri::command]
pub fn wake_word_status(state: State<'_, AppState>) -> crate::wake_word::WakeWordStatus {
    state.wake_word.status()
}

#[cfg(test)]
mod export_tests {
    use super::write_unique_export;

    #[test]
    fn export_collision_never_truncates_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let first = write_unique_export(dir.path(), "idea", "20261119-120000.000", "12345678", "first").unwrap();
        let second = write_unique_export(dir.path(), "idea", "20261119-120000.000", "12345678", "second").unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read_to_string(first).unwrap(), "first");
        assert_eq!(std::fs::read_to_string(second).unwrap(), "second");
    }
}
