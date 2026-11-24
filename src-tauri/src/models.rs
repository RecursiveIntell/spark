//! Typed domain model. These structs are the contract between the Rust core and the UI.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cluster {
    pub id: String,
    pub name: String,
    pub color: String,
    pub description: String,
    pub created_at: String,
    pub archived: bool,
    pub idea_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Idea {
    pub id: String,
    pub cluster_id: Option<String>,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub pinned: bool,
    pub created_at: String,
    pub updated_at: String,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DraftAck {
    pub id: String,
    pub generation: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DraftPayload {
    pub idea_id: Option<String>,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    #[serde(default)]
    pub dictation_sessions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdeaListItem {
    pub id: String,
    pub cluster_id: Option<String>,
    pub title: String,
    pub preview: String,
    pub tags: Vec<String>,
    pub pinned: bool,
    pub updated_at: String,
    pub summary_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Summary {
    pub id: String,
    pub idea_id: String,
    pub mode: String,
    pub provider: String,
    pub model: String,
    pub prompt_hash: String,
    pub content: String,
    pub tokens_in: Option<i64>,
    pub tokens_out: Option<i64>,
    pub latency_ms: i64,
    pub created_at: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SummaryReceipt {
    pub run_id: String,
    pub input_revision: String,
    pub input_hash: String,
    pub prompt_hash_full: String,
    pub system_prompt: String,
    pub provider_id: String,
    pub provider_kind: String,
    pub base_url: String,
    pub temperature: f64,
}

#[derive(Clone)]
pub struct Provider {
    pub id: String,
    pub kind: String, // "ollama" | "openai_compat"
    pub name: String,
    pub base_url: String,
    pub api_key: Option<String>, // legacy DB field or resolved in memory
    pub secret_slot: Option<String>,
    pub default_model: String,
    pub enabled: bool,
}

/// Provider as exposed to the UI — the API key is never sent in full.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderView {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub base_url: String,
    pub has_key: bool,
    pub legacy_key: bool,
    pub default_model: String,
    pub enabled: bool,
}

impl From<Provider> for ProviderView {
    fn from(p: Provider) -> Self {
        ProviderView {
            id: p.id,
            kind: p.kind,
            name: p.name,
            base_url: p.base_url,
            has_key: p.secret_slot.is_some() || p.api_key.as_ref().is_some_and(|k| !k.is_empty()),
            legacy_key: p.api_key.is_some() && p.secret_slot.is_none(),
            default_model: p.default_model,
            enabled: p.enabled,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub allow_remote_inference: bool,
    pub active_provider_id: String,
    pub active_model: String,
    pub active_cluster_id: Option<String>,
    pub summarize_mode_default: String,
    pub follow_omarchy_theme: bool,
    pub dictation_hotkey_mode: String,
    pub wake_word_enabled: bool,
    pub wake_word_model_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub idea: IdeaListItem,
    pub snippet: String,
}

/// A streaming token event payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamToken {
    pub run_id: String,
    pub idea_id: String,
    pub delta: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamDone {
    pub run_id: String,
    pub summary: Summary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamError {
    pub run_id: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThemePalette {
    pub background: String,
    pub foreground: String,
    pub accent: String,
    pub highlight: String,
    pub selection: String,
    pub muted: String,
    pub darker_background: String,
    pub lighter_background: String,
    pub bright_foreground: String,
    pub source: String,
}