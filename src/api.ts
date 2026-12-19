// Typed wrapper over the Tauri command surface + streaming events.
import { invoke } from "@tauri-apps/api/core";
import { emitTo, listen as tauriListen, type UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { createBridgeApi, createBus, transcribeWav, DESKTOP_ONLY, type BridgeConfig } from "./bridge-client";
import {
  decideAuth, redeemPairingCode, askToPair, pollPairingRequest, checkPairing, generateDeviceKey, signRequest,
  indexedDbStore, deviceLabel, withoutFragment, isStandalone, requestPersistentStorage,
  type Identity,
} from "./bridge-auth";
import { startRecording, canRecord, type PhoneRecorder } from "./bridge-dictation";
import type { FollowUpTurn } from "./followup";
export type { FollowUpTurn } from "./followup";

// The desktop app runs inside Tauri. A phone or iPad opens the same UI in a
// plain browser, where there is no Tauri runtime and the Tailscale bridge is
// the backend instead. The desktop path below is unchanged.
const IN_TAURI = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
/** True when this UI is running in a phone/tablet browser through the bridge. */
export const IS_PHONE = !IN_TAURI;
if (IS_PHONE && typeof document !== "undefined") document.documentElement.classList.add("phone");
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
  input_sha256?: string | null; source_revision?: string | null;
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
}

export interface PairingRequestView { id: string; code: string; label: string; expires_in_secs: number; }
export interface PairingOffer { url: string; qr_svg: string; expires_in_secs: number; }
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

export interface NotebookScope { cluster_id: string | null; question?: string; }
export interface NotebookPreview { idea_count: number; total_notes: number; excluded: number; truncated_input: boolean; }
export interface NotebookResult { id: string; content: string; idea_count: number; truncated_input: boolean; status: string; scope: string; input_sha256?: string | null; source_manifest?: string | null; }
export interface NotebookRequest { scope: NotebookScope; run_id: string; }

const tauriApi = {
  notebookPreview: (scope: NotebookScope) => invoke<NotebookPreview>("realize_scope_preview", { scope }),
  runNotebook: (input: NotebookRequest) => invoke<string>("realize", { input }),
  cancelNotebook: (runId: string) => invoke<void>("cancel_realize", { runId }),
  notebookHistory: () => invoke<NotebookResult[]>("list_realizations"),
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

  // Follow-up questions about one idea. Resolves after the terminal event.
  listFollowUps: (ideaId: string) => invoke<FollowUpTurn[]>("list_followups", { ideaId }),
  clearFollowUps: (ideaId: string) => invoke<number>("clear_followups", { ideaId }),
  // Resolves with the saved turn, or null when cancelled; rejects on failure.
  askFollowUp: (input: { idea_id: string; question: string; provider_id?: string; model?: string; run_id: string }) =>
    invoke<FollowUpTurn | null>("ask_followup", { input }),
  cancelFollowUp: (runId: string) => invoke<void>("cancel_summarize", { runId }),

  exportMarkdown: (id: string) => invoke<string>("export_idea_markdown", { id }),
  saveMarkdownFile: (id: string) => invoke<string>("save_markdown_file", { id }),

  dictationStatus: () => invoke<DictationStatus>("dictation_status"),
  startDictation: () => invoke<{ recording: boolean }>("start_dictation"),
  stopDictation: () => invoke<{ text: string; duration_secs: number }>("stop_dictation"),
  cancelDictation: () => invoke<void>("cancel_dictation"),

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
  bridgeOfferPairing: (name: string) => invoke<PairingOffer>("bridge_offer_pairing", { name }),
  bridgePendingRequests: () => invoke<PairingRequestView[]>("bridge_pending_requests"),
  bridgeApproveRequest: (id: string, name: string) => invoke<void>("bridge_approve_request", { id, name }),
  bridgeDenyRequest: (id: string) => invoke<boolean>("bridge_deny_request", { id }),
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
const store = IN_TAURI ? null : indexedDbStore();

/** Resolves once this page has a working, paired device identity. */
export let bridgeReady: Promise<void> = Promise.resolve();

/** `fetch` that signs every request with this device's private key. */
function signedFetch(identity: { current: Identity | null }): typeof fetch {
  return (async (input: RequestInfo | URL, init?: RequestInit) => {
    const id = identity.current;
    if (!id) return fetch(input, init);
    const url = new URL(typeof input === "string" ? input : input instanceof URL ? input.href : input.url, window.location.origin);
    const method = (init?.method ?? "GET").toUpperCase();
    const proof = await signRequest(id.privateKey, method, url.pathname + url.search);
    const headers = new Headers(init?.headers);
    for (const [k, v] of Object.entries(proof)) headers.set(k, v);
    return fetch(input, { ...init, headers });
  }) as typeof fetch;
}

const wait = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));

/** Pairing UI is an overlay. It must not replace the page: the app's own shell
 *  (#app) has to still exist when pairing succeeds and startup continues. */
function showPairingScreen(html: string) {
  let overlay = document.getElementById("pair-overlay");
  if (!overlay) {
    overlay = document.createElement("div");
    overlay.id = "pair-overlay";
    overlay.setAttribute("role", "dialog");
    overlay.setAttribute("aria-modal", "true");
    overlay.style.cssText = "position:fixed;inset:0;z-index:2147483647;display:flex;align-items:center;justify-content:center;" +
      "padding:24px;box-sizing:border-box;overflow:auto;background:var(--bg,#0f1315);color:var(--fg-bright,#e6e6e6);font-family:inherit";
    overlay.innerHTML = '<div id="pair-box" style="max-width:420px;width:100%;line-height:1.5"></div>';
    document.body.appendChild(overlay);
  }
  (document.getElementById("pair-box") as HTMLElement).innerHTML = html;
}

function hidePairingScreen() {
  document.getElementById("pair-overlay")?.remove();
}

const esc = (t: string) => t.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]!));

function pairingMessage(title: string, body: string, extra = "") {
  showPairingScreen(`<h1 style="font-size:20px;margin:0 0 12px">${esc(title)}</h1><p style="margin:0 0 12px">${esc(body)}</p>${extra}`);
}

/** Never resolves: the app must not start without a paired identity. */
const never = () => new Promise<void>(() => {});

/** Pair by asking the desktop, showing a six-digit code both screens display. */
async function pairByApproval(baseUrl: string, identity: { current: Identity | null }): Promise<void> {
  const key = await generateDeviceKey();
  const label = deviceLabel(navigator.userAgent, navigator.maxTouchPoints, isStandalone());
  let req;
  try {
    req = await askToPair(baseUrl, key.publicKey, label);
  } catch (err) {
    pairingMessage("Could not reach Spark", err instanceof Error ? err.message : String(err),
      `<button id="retry" style="padding:10px 16px">Try again</button>`);
    document.getElementById("retry")!.onclick = () => location.reload();
    return never();
  }
  pairingMessage("Approve this device on your computer",
    "Open Spark on your computer, go to Settings, then Phone and iPad, and approve this device. Make sure the code below matches.",
    `<div style="font:700 40px/1.2 ui-monospace,monospace;letter-spacing:.15em;margin:8px 0 12px">${esc(req.code)}</div>
     <p style="margin:0;opacity:.7;font-size:13px">Waiting for approval. This request expires in ${Math.round(req.expires_in_secs / 60)} minutes.</p>`);
  const deadline = Date.now() + req.expires_in_secs * 1000;
  while (Date.now() < deadline) {
    await wait(2000);
    let state;
    try { state = await pollPairingRequest(baseUrl, req.id); } catch { continue; }
    if (state.status === "approved") {
      const id: Identity = { token: state.token, privateKey: key.privateKey, publicKey: key.publicKey };
      await store!.save(id);
      identity.current = id;
      void requestPersistentStorage();
      hidePairingScreen();
      return;
    }
    if (state.status === "gone") break;
  }
  pairingMessage("That request is over", "It expired or was declined on the computer.",
    `<button id="again" style="padding:10px 16px">Ask again</button>`);
  document.getElementById("again")!.onclick = () => location.reload();
  return never();
}

async function establishIdentity(baseUrl: string, identity: { current: Identity | null }): Promise<void> {
  let stored: Identity | null = null;
  try { stored = await store!.load(); } catch { /* storage unavailable: treated as unpaired */ }
  const step = decideAuth(window.location.hash, stored);

  if (step.kind === "redeem") {
    try {
      const key = await generateDeviceKey();
      const { token } = await redeemPairingCode(baseUrl, step.code, key.publicKey);
      const id: Identity = { token, privateKey: key.privateKey, publicKey: key.publicKey };
      await store!.save(id);
      identity.current = id;
      void requestPersistentStorage();
    } catch (err) {
      pairingMessage("Could not pair", err instanceof Error ? err.message : String(err));
      return never();
    } finally {
      // The one-time code must not linger in the address bar or history.
      history.replaceState(null, "", withoutFragment(window.location.pathname, window.location.search));
    }
    return;
  }

  if (step.kind === "needs-pairing") return pairByApproval(baseUrl, identity);

  identity.current = stored;
  const verdict = await checkPairing(baseUrl, stored!);
  if (verdict === "revoked") {
    await store!.clear().catch(() => {});
    identity.current = null;
    return pairByApproval(baseUrl, identity); // offer a fresh approval rather than a dead end
  }
  if (verdict === "clock") {
    pairingMessage("This device's clock is wrong", "Spark checks the time on every request. Turn on automatic date and time in your device settings, then reopen Spark.");
    return never();
  }
  // "ok", "offline" and "error" all keep the pairing: only an explicit refusal ends it.
}

function createBrowserApi(): typeof tauriApi {
  const identity: { current: Identity | null } = { current: null };
  const cfg: BridgeConfig = { baseUrl: window.location.origin, token: "" };
  const signed = signedFetch(identity);
  bridgeReady = establishIdentity(cfg.baseUrl, identity).then(() => { cfg.token = identity.current?.token ?? ""; });
  const bridge = createBridgeApi(cfg, signed, bus);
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
        const { text } = await transcribeWav(cfg, wav, signed);
        return { text, duration_secs: seconds };
      } finally { transcribing = false; }
    },
    cancelDictation: async () => { recorder?.cancel(); recorder = null; },
    hideMain: async () => {},
    // On a phone, "Export .md" saves the file to the phone (Files / Downloads).
    saveMarkdownFile: async (id: string) => {
      const { text, filename } = await bridge.exportMarkdownFile(id);
      const file = new File([text], filename, { type: "text/markdown" });
      // iOS and Android: the share sheet offers Save to Files, Notes, etc.
      const nav = navigator as Navigator & { canShare?: (d: ShareData) => boolean };
      if (nav.canShare?.({ files: [file] })) {
        try { await nav.share({ files: [file], title: filename }); return filename; }
        catch (err) { if ((err as DOMException)?.name === "AbortError") return "cancelled"; }
      }
      const href = URL.createObjectURL(file);
      const a = Object.assign(document.createElement("a"), { href, download: filename });
      document.body.append(a); a.click(); a.remove();
      setTimeout(() => URL.revokeObjectURL(href), 10_000);
      return filename;
    },
    exportMarkdown: async (id: string) => (await bridge.exportMarkdownFile(id)).text,
  };
  return { ...unavailable, ...bridge, ...dictation } as unknown as typeof tauriApi;
}

export const api: typeof tauriApi = IN_TAURI ? tauriApi : createBrowserApi();

export interface StreamToken { run_id: string; delta: string; }
export interface StreamDone { run_id: string; summary: Summary; }
export interface StreamError { run_id: string; message: string; }

export function onNotebookToken(fn: (t: StreamToken) => void) {
  return listen<StreamToken>("spark://realize-token", (e) => fn(e.payload));
}
export function onNotebookDone(fn: (d: { run_id: string; realization: NotebookResult }) => void) {
  return listen<{ run_id: string; realization: NotebookResult }>("spark://realize-done", (e) => fn(e.payload));
}
export function onNotebookError(fn: (e: StreamError) => void) {
  return listen<StreamError>("spark://realize-error", (e) => fn(e.payload));
}

export function onToken(fn: (t: StreamToken) => void): Promise<UnlistenFn> {
  return listen<StreamToken>("spark://token", (e) => fn(e.payload));
}
export function onDone(fn: (d: StreamDone) => void): Promise<UnlistenFn> {
  return listen<StreamDone>("spark://done", (e) => fn(e.payload));
}
export function onError(fn: (d: StreamError) => void): Promise<UnlistenFn> {
  return listen<StreamError>("spark://error", (e) => fn(e.payload));
}
export function onFollowUpEvent(fn: (event: string, data: unknown) => void): Promise<UnlistenFn[]> {
  return Promise.all(["spark://followup-token", "spark://followup-done", "spark://followup-error"].map(
    (name) => listen<unknown>(name, (e) => fn(name, e.payload))));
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
