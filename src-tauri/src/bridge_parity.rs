//! Phone parity routes: the desktop features a phone can safely use.
//!
//! Each handler reuses the same function the desktop command uses, so there is
//! one implementation of every behaviour. The boundaries that make a phone a
//! guest rather than an administrator are enforced here and tested:
//!
//! - Settings: only an allowlist of display preferences can be written.
//! - Providers: a phone may change a provider's model, its enabled state, or
//!   set (never read) its API key. It may NOT create a provider, change its URL
//!   or kind, or delete one: a paired phone must not be able to redirect your
//!   API key to a server it controls.
//! - Export: the Markdown is returned to the phone as a download; nothing is
//!   written to the PC's disk on the phone's behalf.

use crate::db::Db;
use crate::models::{Provider, ProviderView};
use axum::{
    extract::{Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;

/// Settings a phone may change. Everything else (theme following, the bridge
/// itself, wake word, model paths) is the desktop's to decide.
pub const PHONE_SETTINGS: &[&str] = &[
    "summarize_mode_default",
    "active_provider_id",
    "active_model",
    "active_cluster_id",
    "triage_enabled",
];

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn db_error(context: &str, err: impl std::fmt::Display) -> Response {
    eprintln!("spark-bridge: {context}: {err}");
    error(StatusCode::INTERNAL_SERVER_ERROR, "database error")
}

/// Validate a setting write from a phone. Pure, so the policy is testable.
pub fn check_phone_setting(key: &str, value: &str) -> Result<(), String> {
    if !PHONE_SETTINGS.contains(&key) {
        return Err(format!("{key} can only be changed on the desktop"));
    }
    if value.len() > 256 || value.chars().any(|c| c.is_control()) {
        return Err("invalid value".into());
    }
    match key {
        "summarize_mode_default" if !crate::prompts::is_valid_mode(value) => {
            Err("unknown summary mode".into())
        }
        "triage_enabled" if value != "0" && value != "1" => Err("expected 0 or 1".into()),
        _ => Ok(()),
    }
}

#[derive(Deserialize)]
struct SettingBody {
    value: String,
}

async fn set_setting(
    State(db): State<Db>,
    Path(key): Path<String>,
    Json(body): Json<SettingBody>,
) -> Response {
    if let Err(e) = check_phone_setting(&key, &body.value) {
        return error(StatusCode::FORBIDDEN, &e);
    }
    if key == "active_provider_id" && !body.value.is_empty() {
        match db.get_provider(&body.value) {
            Ok(Some(_)) => {}
            Ok(None) => return error(StatusCode::NOT_FOUND, "provider not found"),
            Err(e) => return db_error("set_setting", e),
        }
    }
    match db.set_setting(&key, &body.value) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => db_error("set_setting", e),
    }
}

async fn get_theme(State(db): State<Db>) -> Response {
    match db.get_settings() {
        Ok(s) => Json(if s.follow_omarchy_theme {
            crate::theme::read_omarchy()
        } else {
            crate::theme::default_palette()
        })
        .into_response(),
        Err(e) => db_error("get_theme", e),
    }
}

fn provider(db: &Db, id: &str) -> Result<Provider, Box<Response>> {
    match db.get_provider(id) {
        Ok(Some(p)) => Ok(p),
        Ok(None) => Err(Box::new(error(StatusCode::NOT_FOUND, "provider not found"))),
        Err(e) => Err(Box::new(db_error("get_provider", e))),
    }
}

async fn list_models(State(db): State<Db>, Path(id): Path<String>) -> Response {
    let p = match provider(&db, &id) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    match crate::llm::list_models(&p).await {
        Ok(models) => Json(models).into_response(),
        Err(e) => error(StatusCode::BAD_GATEWAY, &e.to_string()),
    }
}

#[derive(Deserialize)]
struct TestBody {
    model: Option<String>,
}

async fn test_provider(
    State(db): State<Db>,
    Path(id): Path<String>,
    Json(body): Json<TestBody>,
) -> Response {
    match crate::commands::test_provider_inner(&db, &id, body.model).await {
        Ok(msg) => Json(json!({ "message": msg })).into_response(),
        Err(e) => error(StatusCode::BAD_GATEWAY, &e),
    }
}

/// What a phone may change about an existing provider.
#[derive(Deserialize)]
pub struct ProviderPatch {
    pub default_model: Option<String>,
    pub enabled: Option<bool>,
    /// A new key. Write-only: it is never returned. An empty string is ignored
    /// rather than clearing the key, so a blank field cannot wipe it by accident.
    pub api_key: Option<String>,
    /// Present only so a client sending the desktop's full shape is refused
    /// clearly instead of having these fields silently ignored.
    pub base_url: Option<String>,
    pub kind: Option<String>,
    pub name: Option<String>,
}

/// Apply a phone's patch to a provider. Pure, so the boundary is testable:
/// the URL, kind and name stay exactly as they were.
pub fn apply_provider_patch(mut p: Provider, patch: ProviderPatch) -> Result<Provider, String> {
    if patch.base_url.as_deref().is_some_and(|u| u != p.base_url)
        || patch.kind.as_deref().is_some_and(|k| k != p.kind)
        || patch.name.as_deref().is_some_and(|n| n != p.name)
    {
        return Err("a provider's address, type and name can only be changed on the desktop".into());
    }
    if let Some(m) = patch.default_model {
        if m.len() > 200 || m.chars().any(|c| c.is_control()) {
            return Err("invalid model name".into());
        }
        p.default_model = m;
    }
    if let Some(e) = patch.enabled {
        p.enabled = e;
    }
    if let Some(k) = patch.api_key.filter(|k| !k.trim().is_empty()) {
        if k.len() > 1024 || k.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err("invalid API key".into());
        }
        p.api_key = Some(k);
    }
    Ok(p)
}

async fn patch_provider(
    State(db): State<Db>,
    Path(id): Path<String>,
    Json(patch): Json<ProviderPatch>,
) -> Response {
    let p = match provider(&db, &id) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    let updated = match apply_provider_patch(p, patch) {
        Ok(u) => u,
        Err(e) => return error(StatusCode::FORBIDDEN, &e),
    };
    if let Err(e) = db.upsert_provider(&updated) {
        return db_error("patch_provider", e);
    }
    match db.get_provider(&id) {
        Ok(Some(p)) => Json(ProviderView::from(p)).into_response(),
        Ok(None) => error(StatusCode::NOT_FOUND, "provider not found"),
        Err(e) => db_error("patch_provider", e),
    }
}

async fn delete_summary(State(db): State<Db>, Path(id): Path<String>) -> Response {
    match db.delete_summary(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => db_error("delete_summary", e),
    }
}

/// The idea as Markdown, sent to the phone as a file download. Same content the
/// desktop writes to ~/Markdown/spark, built by the same function.
async fn export_markdown(State(db): State<Db>, Path(id): Path<String>) -> Response {
    let (md, filename) = match crate::commands::export_markdown_for(&db, &id) {
        Ok(v) => v,
        Err(e) if e.contains("not found") => return error(StatusCode::NOT_FOUND, &e),
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    };
    (
        [
            (header::CONTENT_TYPE, "text/markdown; charset=utf-8".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
        ],
        md,
    )
        .into_response()
}

#[derive(Deserialize)]
struct TriageBody {
    text: String,
}

async fn triage(State(db): State<Db>, Json(body): Json<TriageBody>) -> Response {
    match db.get_settings() {
        Ok(s) if !s.triage_enabled => {
            return error(StatusCode::FORBIDDEN, "Kind suggestions are off in Settings")
        }
        Ok(_) => {}
        Err(e) => return db_error("triage", e),
    }
    if body.text.len() > 200_000 {
        return error(StatusCode::BAD_REQUEST, "text is too long");
    }
    match crate::decisions::triage_capture(&body.text).await {
        Ok(r) => Json(r).into_response(),
        Err(e) => error(StatusCode::BAD_GATEWAY, &e.to_string()),
    }
}

pub fn parity_routes() -> Router<Db> {
    Router::new()
        .route("/api/settings/{key}", put(set_setting))
        .route("/api/theme", get(get_theme))
        .route("/api/providers/{id}/models", get(list_models))
        .route("/api/providers/{id}/test", post(test_provider))
        .route("/api/providers/{id}", axum::routing::patch(patch_provider))
        .route("/api/summaries/{id}", delete(delete_summary))
        .route("/api/ideas/{id}/export", get(export_markdown))
        .route("/api/triage", post(triage))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p() -> Provider {
        Provider {
            id: "p".into(),
            kind: "openai_compat".into(),
            name: "Hosted".into(),
            base_url: "https://api.example.com/v1".into(),
            api_key: Some("sk-original".into()),
            default_model: "m1".into(),
            enabled: true,
        }
    }

    fn patch() -> ProviderPatch {
        ProviderPatch { default_model: None, enabled: None, api_key: None, base_url: None, kind: None, name: None }
    }

    #[test]
    fn a_phone_can_change_the_summary_mode_and_model_choice() {
        for (k, v) in [
            ("summarize_mode_default", "structure"),
            ("active_model", "llama3"),
            ("active_provider_id", "p"),
            ("active_cluster_id", ""),
            ("triage_enabled", "1"),
        ] {
            assert_eq!(check_phone_setting(k, v), Ok(()), "{k}");
        }
    }

    #[test]
    fn a_phone_cannot_change_desktop_only_settings() {
        for k in [
            "bridge_enabled",
            "bridge_bind",
            "bridge_port",
            "follow_omarchy_theme",
            "wake_word_enabled",
            "wake_word_model_path",
            "anything_else",
        ] {
            assert!(check_phone_setting(k, "1").is_err(), "{k} must be desktop-only");
        }
    }

    #[test]
    fn setting_values_are_validated() {
        assert!(check_phone_setting("summarize_mode_default", "not-a-mode").is_err());
        assert!(check_phone_setting("triage_enabled", "yes").is_err());
        assert!(check_phone_setting("active_model", "a\nb").is_err());
        assert!(check_phone_setting("active_model", &"x".repeat(300)).is_err());
    }

    #[test]
    fn a_phone_cannot_redirect_a_provider_to_another_server() {
        let mut bad = patch();
        bad.base_url = Some("https://attacker.example".into());
        assert!(apply_provider_patch(p(), bad).is_err());
        let mut bad = patch();
        bad.kind = Some("ollama".into());
        assert!(apply_provider_patch(p(), bad).is_err());
        let mut bad = patch();
        bad.name = Some("Renamed".into());
        assert!(apply_provider_patch(p(), bad).is_err());
    }

    #[test]
    fn sending_back_the_unchanged_url_is_allowed() {
        let mut ok = patch();
        ok.base_url = Some("https://api.example.com/v1".into());
        ok.default_model = Some("m2".into());
        assert_eq!(apply_provider_patch(p(), ok).unwrap().default_model, "m2");
    }

    #[test]
    fn a_phone_can_set_a_key_but_a_blank_field_never_wipes_it() {
        let mut set = patch();
        set.api_key = Some("sk-new".into());
        assert_eq!(apply_provider_patch(p(), set).unwrap().api_key.as_deref(), Some("sk-new"));
        let mut blank = patch();
        blank.api_key = Some("   ".into());
        assert_eq!(apply_provider_patch(p(), blank).unwrap().api_key.as_deref(), Some("sk-original"));
        let mut bad = patch();
        bad.api_key = Some("sk with spaces".into());
        assert!(apply_provider_patch(p(), bad).is_err());
    }

    #[test]
    fn model_and_enabled_changes_keep_url_kind_name_and_key() {
        let mut ch = patch();
        ch.default_model = Some("m9".into());
        ch.enabled = Some(false);
        let out = apply_provider_patch(p(), ch).unwrap();
        assert_eq!(out.base_url, "https://api.example.com/v1");
        assert_eq!(out.kind, "openai_compat");
        assert_eq!(out.name, "Hosted");
        assert_eq!(out.api_key.as_deref(), Some("sk-original"));
        assert!(!out.enabled);
    }
}
