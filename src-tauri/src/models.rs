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
    /// Full SHA-256 of the exact user text sent to the provider; absent for legacy rows.
    pub input_sha256: Option<String>,
    /// Idea revision only when the transmitted text exactly matched that stored revision.
    pub source_revision: Option<String>,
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
pub struct Provider {
    pub id: String,
    pub kind: String, // "ollama" | "openai_compat"
    pub name: String,
    pub base_url: String,
    pub api_key: Option<String>,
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
            has_key: p.api_key.as_deref().map(|k| !k.is_empty()).unwrap_or(false),
            default_model: p.default_model,
            enabled: p.enabled,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub active_provider_id: String,
    pub active_model: String,
    pub active_cluster_id: Option<String>,
    pub summarize_mode_default: String,
    pub follow_omarchy_theme: bool,
    pub triage_enabled: bool,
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

/// One saved follow-up exchange about an idea: the user's question and the
/// model's answer, recorded together once the answer completed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FollowUp {
    pub id: String,
    pub idea_id: String,
    /// Position in the idea's conversation, starting at 1.
    pub seq: i64,
    pub question: String,
    pub answer: String,
    /// "ok" or "truncated" (the provider ended without its terminal marker).
    pub status: String,
    /// The idea's `updated_at` when the question was asked.
    pub source_revision: Option<String>,
    /// SHA-256 of the exact note text sent with the question.
    pub input_sha256: Option<String>,
    pub provider: String,
    pub model: String,
    pub prompt_hash: String,
    pub tokens_in: Option<i64>,
    pub tokens_out: Option<i64>,
    pub latency_ms: i64,
    pub created_at: String,
}

/// A streaming token event payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamToken {
    pub run_id: String,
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

// ---- realizations: a model reads across notes and reports what stands out ----

/// What the model is allowed to read. Every field is optional so the caller can
/// narrow what it sees; the model never reads anything outside this scope.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RealizeScope {
    /// Optional question; absent means a cross-note distillation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    /// A cluster id, or None for every note.
    pub cluster_id: Option<String>,
    /// Only notes updated within this many days. None = all time.
    pub since_days: Option<i64>,
    /// Also include each note's latest summary.
    pub include_summaries: bool,
    /// Most notes to read. None = the default cap.
    pub max_ideas: Option<i64>,
}

/// What a run would read, shown before running so the operator can see the scope.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RealizePreview {
    /// Notes the model will actually read.
    pub idea_count: i64,
    /// Notes that match the scope before the note or size limit.
    pub total_notes: i64,
    /// Notes left out by the limit.
    pub excluded: i64,
    /// Characters of input text.
    pub chars: i64,
    /// Summaries that will be included.
    pub summaries: i64,
    /// True when not all matching notes were included.
    pub truncated_input: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Realization {
    pub id: String,
    pub content: String,
    pub provider: String,
    pub model: String,
    pub prompt_hash: String,
    /// JSON of the requested RealizeScope, not a record of the exact sources.
    pub scope: String,
    /// Full SHA-256 of the actual user message (including any question).
    pub input_sha256: Option<String>,
    /// JSON array of included source identities, revisions, and coverage.
    /// Absent for legacy generations; this does not retain deleted note text.
    pub source_manifest: Option<String>,
    pub idea_count: i64,
    pub chars: i64,
    pub summaries: i64,
    pub truncated_input: bool,
    pub tokens_in: Option<i64>,
    pub tokens_out: Option<i64>,
    pub latency_ms: i64,
    pub created_at: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RealizeDone {
    pub run_id: String,
    pub realization: Realization,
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
