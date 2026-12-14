// Typed wrapper over the Tauri command surface + streaming events.
import { invoke } from "@tauri-apps/api/core";
import { emitTo, listen as tauriListen, type UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { createBridgeApi, createBus, transcribeWav, DESKTOP_ONLY, type BridgeConfig } from "./bridge-client";
import { startRecording, canRecord, type PhoneRecorder } from "./bridge-dictation";

// The desktop app runs inside Tauri. A phone or iPad opens the same UI in a
// plain browser, where there is no Tauri runtime and the Tailscale bridge is
// the backend instead. The desktop path below is unchanged.
const IN_TAURI = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
const bus = createBus();

function listen<T>(event: string, handler: (e: { payload: T }) => void, opts?: { target: string }): Promise<UnlistenFn> {
  if (IN_TAURI) return tauriListen<T>(event, handler, opts);
  const off = bus.on(event, (payload) => handler({ payload: payload as T }));
  return Promise.resolve(off);
}

// The backend sends dictation-hotkey events to one window with emit_to. A
// plain listen() hears every target, so both windows would act on them.
function thisWindow() {
  return IN_TAURI ? { target: getCurrentWebviewWindow().label } : undefined;
}

export interface Cluster {
  id: string; name: string; color: string; description: string;
  created_at: string; archived: boolean; idea_count: number;
}
export interface Idea {
  id: string; cluster_id: string | null; title: string; body: string;
  tags: string[]; pinned: boolean; created_at: string; updated_at: string; source: string;
}
export interface IdeaListItem {
  id: string; cluster_id: string | null; title: string; preview: string;
  tags: string[]; pinned: boolean; updated_at: string; summary_count: number;
}
export interface Summary {
  id: string; idea_id: string; mode: string; provider: string; model: string;
  prompt_hash: string; content: string; tokens_in: number | null; tokens_out: number | null;
  latency_ms: number; created_at: string; status: string;
}
export interface ProviderView {
  id: string; kind: string; name: string; base_url: string;
  has_key: boolean; default_model: string; enabled: boolean;
}
export interface Settings {
  active_provider_id: string; active_model: string; active_cluster_id: string | null;
  summarize_mode_default: string; follow_omarchy_theme: boolean;
  triage_enabled: boolean;
  wake_word_enabled: boolean; wake_word_model_path: string | null;
}

export interface BridgeStatus {
  enabled: boolean; running: boolean; url: string | null; devices: string[]; problem: string | null;
}

export interface ShortcutBinding {
  action: string; trigger: string;
}

export interface ModelInfo { id: string; label: string; }
export interface SearchResult { idea: IdeaListItem; snippet: string; }
export interface ThemePalette {
  background: string; foreground: string; accent: string; highlight: string;
  selection: string; muted: string; darker_background: string;
  lighter_background: string; bright_foreground: string; source: string;
}
export interface DictationStatus {
  recording: boolean; transcribing: boolean; recorder_available: boolean; transcriber_available: boolean;
}

export interface WakeWordStatus {
  any_voice: boolean;
  enabled: boolean; state: string; wake_word: string;
  silence_timeout_secs: number; min_duration_secs: number; max_duration_secs: number;
  energy_threshold: number; min_trigger_frames: number;
  has_model: boolean; model_path: string | null;
}

// Advisory capture-kind cascade. NEVER auto-mutates an idea; UI must offer Dismiss.
// serde_json::Map<string,f64> arrives as a plain object keyed by option id.
export interface DecisionOutcome {
  model: string; choice: string; confidence: number;
  probabilities: Record<string, number>; latency_ms: number; escalated: boolean;
}
export interface TriageResult {
  choice: string; confidence: number; probabilities: Record<string, number>;
  model_used: string; escalated: boolean; input_hash: string; threshold: number;
  first: DecisionOutcome; second: DecisionOutcome | null;
}

const tauriApi = {
  listClusters: () => invoke<Cluster[]>("list_clusters"),
  createCluster: (name: string, color?: string, description?: string) =>
    invoke<Cluster>("create_cluster", { name, color, description }),
  renameCluster: (id: string, name: string) => invoke<void>("rename_cluster", { id, name }),
  archiveCluster: (id: string) => invoke<void>("archive_cluster", { id }),

  listIdeas: (clusterId: string | null, limit = 200) =>
    invoke<IdeaListItem[]>("list_ideas", { clusterId, limit }),
  getIdea: (id: string) => invoke<Idea | null>("get_idea", { id }),
  createIdea: (input: { cluster_id?: string | null; title?: string; body?: string; tags?: string[]; source?: string }) =>
    invoke<Idea>("create_idea", { input }),
  updateIdea: (input: { id: string; title: string; body: string; tags: string[]; cluster_id: string | null; pinned: boolean; expected_updated_at: string }) =>
    invoke<string>("update_idea", { input }),
  deleteIdea: (id: string) => invoke<void>("delete_idea", { id }),
  search: (query: string, limit = 30) => invoke<SearchResult[]>("search", { query, limit }),
  countIdeas: () => invoke<number>("count_ideas"),

  listSummaries: (ideaId: string) => invoke<Summary[]>("list_summaries", { ideaId }),
  deleteSummary: (id: string) => invoke<void>("delete_summary", { id }),
  listModes: () => invoke<[string, string][]>("list_modes"),

  listProviders: () => invoke<ProviderView[]>("list_providers"),
  upsertProvider: (input: { id?: string; kind: string; name: string; base_url: string; api_key?: string | null; default_model?: string; enabled?: boolean }) =>
    invoke<ProviderView>("upsert_provider", { input }),
  deleteProvider: (id: string) => invoke<void>("delete_provider", { id }),
  listModels: (providerId: string) => invoke<ModelInfo[]>("list_models", { providerId }),
  testProvider: (providerId: string, model?: string) => invoke<string>("test_provider", { providerId, model }),

  getSettings: () => invoke<Settings>("get_settings"),
  setSetting: (key: string, value: string) => invoke<void>("set_setting", { key, value }),
  getTheme: () => invoke<ThemePalette>("get_theme"),

  summarize: (input: { idea_id: string; mode: string; provider_id?: string; model?: string; text?: string; run_id?: string }) =>
    invoke<string>("summarize", { input }),
  cancelSummarize: (runId: string) => invoke<void>("cancel_summarize", { runId }),

  exportMarkdown: (id: string) => invoke<string>("export_idea_markdown", { id }),
  saveMarkdownFile: (id: string) => invoke<string>("save_markdown_file", { id }),

  dictationStatus: () => invoke<DictationStatus>("dictation_status"),
  startDictation: () => invoke<{ recording: boolean }>("start_dictation"),
  stopDictation: () => invoke<{ text: string; duration_secs: number }>("stop_dictation"),
  cancelDictation: () => invoke<void>("cancel_dictation"),

  // Wake word detection
  wakeWordStart: () => invoke<string>("wake_word_start"),
  wakeWordStop: () => invoke<string>("wake_word_stop"),
  wakeWordStatus: () => invoke<WakeWordStatus>("wake_word_status"),
  wakeWordSetConfig: (config: WakeWordStatus) => invoke<string>("wake_word_set_config", { config }),
  wakeWordEnroll: (modelPath: string, wakeWord: string, samplePaths: string[]) => invoke<string>("wake_word_enroll", { modelPath, wakeWord, samplePaths }),
  wakeWordEnrollRecord: (count: number, wakeWord: string) => invoke<string>("wake_word_enroll_record", { count, wakeWord }),

  // Unified global shortcuts (quick capture + dictation)
  configureGlobalShortcut: (action: string) => invoke<string>("configure_global_shortcut", { action }),
  globalShortcutsStatus: () => invoke<ShortcutBinding[]>("global_shortcuts_status"),

  // Native (Hyprland) shortcut ownership
  nativeShortcutsAvailable: () => invoke<boolean>("native_shortcuts_available"),
  nativeShortcutsStatus: () => invoke<ShortcutBinding[]>("native_shortcuts_status"),
  nativeShortcutAssign: (action: string, chord: string) =>
    invoke<string>("native_shortcut_assign", { action, chord }),
  nativeShortcutRemove: (action: string) => invoke<string>("native_shortcut_remove", { action }),
  shortcutChordFromKey: (code: string) => invoke<string>("shortcut_chord_from_key", { code }),
  shortcutKeycodeName: (keycode: number) => invoke<string>("shortcut_keycode_name", { keycode }),
  shortcutState: () => invoke<{ hold_owns_recording: boolean }>("shortcut_state"),

  // Tailscale web bridge (desktop only: it is what lets a phone open Spark)
  bridgeStatus: () => invoke<BridgeStatus>("bridge_status"),
  bridgeSetEnabled: (enabled: boolean) => invoke<BridgeStatus>("bridge_set_enabled", { enabled }),
  bridgePairPhone: (name: string) => invoke<string>("bridge_pair_phone", { name }),
  bridgeRevokeDevice: (name: string) => invoke<boolean>("bridge_revoke_device", { name }),

  showCapture: () => invoke<void>("show_capture"),
  hideCapture: () => invoke<void>("hide_capture"),
  hideMain: () => getCurrentWebviewWindow().hide(),
  focusMain: () => invoke<void>("focus_main"),
  captureSaved: (ideaId: string, summarize: boolean) => invoke<void>("capture_saved", { ideaId, summarize }),
  quitApp: () => invoke<void>("quit_app"),

  // Advisory only: returns a suggested kind; never moves/tags/certifies anything.
  triageCapture: (text: string) => invoke<TriageResult>("triage_capture", { text }),
};

// ---------------------------------------------------------------------------
// Browser (phone/iPad) backend: the Tailscale bridge.
// ---------------------------------------------------------------------------
const TOKEN_KEY = "spark.bridge.token";

/** Device token: URL fragment (never sent to a server) > saved > one-time prompt. */
function deviceToken(): string {
  const frag = new URLSearchParams(window.location.hash.replace(/^#/, "")).get("token");
  if (frag) {
    localStorage.setItem(TOKEN_KEY, frag);
    history.replaceState(null, "", window.location.pathname + window.location.search);
    return frag;
  }
  const saved = localStorage.getItem(TOKEN_KEY);
  if (saved) return saved;
  const typed = window.prompt("Paste this device's Spark token (shown once when the device was paired):") ?? "";
  if (typed.trim()) localStorage.setItem(TOKEN_KEY, typed.trim());
  return typed.trim();
}

function createBrowserApi(): typeof tauriApi {
  const cfg: BridgeConfig = { baseUrl: window.location.origin, token: deviceToken() };
  const bridge = createBridgeApi(cfg, fetch.bind(window), bus);
  // Anything not provided by the bridge fails clearly instead of calling Tauri.
  const unavailable = Object.fromEntries(
    Object.keys(tauriApi).map((k) => [k, () => Promise.reject(new Error(DESKTOP_ONLY))]),
  );
  let recorder: PhoneRecorder | null = null;
  let transcribing = false;
  const dictation = {
    dictationStatus: async () => ({ recording: recorder !== null, transcribing, recorder_available: canRecord(), transcriber_available: true }),
    startDictation: async () => {
      if (recorder) throw new Error("already recording");
      recorder = await startRecording();
      return { recording: true };
    },
    stopDictation: async () => {
      if (!recorder) throw new Error("not recording");
      const active = recorder;
      recorder = null;
      transcribing = true;
      try {
        const { wav, seconds } = await active.stop();
        const { text } = await transcribeWav(cfg, wav, fetch.bind(window));
        return { text, duration_secs: seconds };
      } finally { transcribing = false; }
    },
    cancelDictation: async () => { recorder?.cancel(); recorder = null; },
    hideMain: async () => {},
    saveMarkdownFile: () => Promise.reject(new Error(DESKTOP_ONLY)),
  };
  return { ...unavailable, ...bridge, ...dictation } as unknown as typeof tauriApi;
}

export const api: typeof tauriApi = IN_TAURI ? tauriApi : createBrowserApi();

export interface StreamToken { run_id: string; delta: string; }
export interface StreamDone { run_id: string; summary: Summary; }
export interface StreamError { run_id: string; message: string; }

export function onToken(fn: (t: StreamToken) => void): Promise<UnlistenFn> {
  return listen<StreamToken>("spark://token", (e) => fn(e.payload));
}
export function onDone(fn: (d: StreamDone) => void): Promise<UnlistenFn> {
  return listen<StreamDone>("spark://done", (e) => fn(e.payload));
}
export function onError(fn: (d: StreamError) => void): Promise<UnlistenFn> {
  return listen<StreamError>("spark://error", (e) => fn(e.payload));
}
export function onCaptured(fn: (d: { idea_id: string; summarize: boolean; show?: boolean; quick?: boolean }) => void): Promise<UnlistenFn> {
  return listen<{ idea_id: string; summarize: boolean; show?: boolean; quick?: boolean }>("spark://captured", (e) => fn(e.payload));
}
export function onMainClose(fn: () => void): Promise<UnlistenFn> {
  return listen("spark://close-main", () => fn(), thisWindow());
}
export function onCaptureClose(fn: () => void): Promise<UnlistenFn> {
  return listen("spark://close-capture", () => fn(), thisWindow());
}
export function requestMainQuit(): Promise<void> {
  return IN_TAURI ? emitTo("main", "spark://quit-requested", {}) : Promise.resolve();
}
export function onQuitRequested(fn: () => void): Promise<UnlistenFn> {
  return listen("spark://quit-requested", () => fn(), thisWindow());
}
export function onDictationCloseBlocked(fn: () => void): Promise<UnlistenFn> {
  return listen("spark://dictation-close-blocked", () => fn());
}
export interface DictationHotkeyResult { text: string; duration_secs: number; }
export function onDictationHotkeyStarted(fn: () => void): Promise<UnlistenFn> {
  return listen("spark://dictation-hotkey-started", () => fn(), thisWindow());
}
export function onDictationHotkeyTranscribing(fn: () => void): Promise<UnlistenFn> {
  return listen("spark://dictation-hotkey-transcribing", () => fn(), thisWindow());
}
export function onDictationHotkeyStopped(fn: (result: DictationHotkeyResult) => void): Promise<UnlistenFn> {
  return listen<DictationHotkeyResult>("spark://dictation-hotkey-stopped", (e) => fn(e.payload), thisWindow());
}
export function onDictationHotkeyError(fn: (message: string) => void): Promise<UnlistenFn> {
  return listen<string>("spark://dictation-hotkey-error", (e) => fn(e.payload), thisWindow());
}
type WakePrompt = {
  phase: "listening" | "transcribing" | "quiet" | "failed" | "draft"; text: string;
} | { phase: "saved"; text: string; id: string; updated: string };
export function onWakePrompt(fn: (prompt: WakePrompt) => void): Promise<UnlistenFn> {
  return listen<WakePrompt>("spark://wake-prompt", e => fn(e.payload), thisWindow());
}
export function onWakeWordRecordingStarted(fn: () => void): Promise<UnlistenFn> {
  return listen("spark://wake-word-recording-started", () => fn(), thisWindow());
}
export function onWakeWordTranscribing(fn: () => void): Promise<UnlistenFn> {
  return listen("spark://wake-word-transcribing", () => fn(), thisWindow());
}
export function onWakeWordTranscribed(fn: (text: string) => void): Promise<UnlistenFn> {
  return listen<string>("spark://wake-word-transcribed", (e) => fn(e.payload), thisWindow());
}
export function onWakeWordError(fn: (message: string) => void): Promise<UnlistenFn> {
  return listen<string>("spark://wake-word-error", (e) => fn(e.payload), thisWindow());
}

export function onWakeWordSettled(fn: () => void): Promise<UnlistenFn> {
  return listen("spark://wake-word-settled", () => fn(), thisWindow());
}
