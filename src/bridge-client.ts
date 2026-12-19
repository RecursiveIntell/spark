// Browser transport for the Tailscale web bridge.
//
// Runs only when Spark's UI is opened in a plain browser (an iPad or phone
// over the tailnet). The desktop app never loads this path. It implements the
// same operations the desktop `api` exposes, against the bridge's HTTP routes,
// with the device token sent as a bearer header.
//
// Desktop-only operations (dictation, global shortcuts, window
// control, quit) are not implemented here. They reject with a clear message,
// and the UI already guards those calls with try/catch.

export const DESKTOP_ONLY = "This feature is only available in the Spark desktop app.";

export interface BridgeConfig {
  baseUrl: string; // e.g. "https://desk.tail0example.ts.net:8444"
  token: string;   // the device token shown once at pairing
}

export class BridgeError extends Error {
  readonly status: number;
  constructor(status: number, message: string) {
    super(message);
    this.status = status;
  }
}

/** Build the request for one bridge call. Exported for tests. */
export function buildRequest(cfg: BridgeConfig, method: string, path: string, body?: unknown): { url: string; init: RequestInit } {
  const headers: Record<string, string> = { Authorization: `Bearer ${cfg.token}` };
  const init: RequestInit = { method, headers };
  if (body !== undefined) {
    headers["Content-Type"] = "application/json";
    init.body = JSON.stringify(body);
  }
  return { url: cfg.baseUrl.replace(/\/$/, "") + path, init };
}

async function call<T>(cfg: BridgeConfig, method: string, path: string, body?: unknown, fetchImpl: typeof fetch = fetch): Promise<T> {
  const { url, init } = buildRequest(cfg, method, path, body);
  const res = await fetchImpl(url, init);
  if (!res.ok) {
    let message = `request failed (${res.status})`;
    try {
      const data = await res.json();
      if (data && typeof data.error === "string") message = data.error;
    } catch { /* keep the generic message */ }
    throw new BridgeError(res.status, message);
  }
  if (res.status === 204) return undefined as T;
  return (await res.json()) as T;
}

/**
 * Parse Server-Sent Events text into {event, data} records. Pure, so it can be
 * tested without a network. Handles multi-line data and blank-line separators.
 */
export function parseSse(text: string): Array<{ event: string; data: string }> {
  const out: Array<{ event: string; data: string }> = [];
  for (const block of text.split(/\n\n/)) {
    let event = "message";
    const data: string[] = [];
    for (const line of block.split("\n")) {
      if (line.startsWith("event:")) event = line.slice(6).trim();
      else if (line.startsWith("data:")) data.push(line.slice(5).replace(/^ /, ""));
    }
    if (data.length) out.push({ event, data: data.join("\n") });
  }
  return out;
}

/**
 * Stream a summary. Calls `onEvent` for each spark:// event as it arrives and
 * resolves when the stream ends. Uses fetch streaming so tokens render live.
 */
export async function streamSummary(
  cfg: BridgeConfig,
  ideaId: string,
  body: { mode: string; provider_id?: string; model?: string; text?: string; run_id: string },
  onEvent: (event: string, data: unknown) => void,
  fetchImpl: typeof fetch = fetch,
): Promise<void> {
  return streamPost(cfg, `/api/ideas/${encodeURIComponent(ideaId)}/summarize`, body, "spark://error", onEvent, fetchImpl);
}

async function streamPost(
  cfg: BridgeConfig, path: string, body: { run_id: string }, errorEvent: string,
  onEvent: (event: string, data: unknown) => void, fetchImpl: typeof fetch,
): Promise<void> {
  const { url, init } = buildRequest(cfg, "POST", path, body);
  const res = await fetchImpl(url, init);
  if (!res.ok || !res.body) {
    let message = `stream request failed (${res.status})`;
    try { const d = await res.json(); if (typeof d?.error === "string") message = d.error; } catch { /* generic */ }
    throw new BridgeError(res.status, message);
  }
  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  for (;;) {
    const { value, done } = await reader.read();
    if (done) break;
    buffer += decoder.decode(value, { stream: true });
    // Only complete event blocks are parsed; the tail waits for more bytes.
    const cut = buffer.lastIndexOf("\n\n");
    if (cut === -1) continue;
    const complete = buffer.slice(0, cut + 2);
    buffer = buffer.slice(cut + 2);
    for (const rec of parseSse(complete)) {
      try {
        onEvent(rec.event, JSON.parse(rec.data));
      } catch {
        onEvent(errorEvent, { run_id: body.run_id, message: "malformed stream event" });
      }
    }
  }
}

/** Tiny in-page event bus. Stands in for Tauri events in the browser. */
export function createBus<TPayload = unknown>() {
  const handlers = new Map<string, Set<(payload: TPayload) => void>>();
  return {
    on(event: string, fn: (payload: TPayload) => void): () => void {
      let set = handlers.get(event);
      if (!set) handlers.set(event, (set = new Set()));
      set.add(fn);
      return () => { set!.delete(fn); };
    },
    emit(event: string, payload: TPayload) {
      for (const fn of [...(handlers.get(event) ?? [])]) fn(payload);
    },
  };
}
export type Bus = ReturnType<typeof createBus>;

/** Upload a WAV for transcription on the PC. Returns the transcript. */
export async function transcribeWav(cfg: BridgeConfig, wav: Uint8Array, fetchImpl: typeof fetch = fetch): Promise<{ text: string }> {
  const { url, init } = buildRequest(cfg, "POST", "/api/dictation");
  const headers = { ...(init.headers as Record<string, string>), "Content-Type": "audio/wav" };
  const res = await fetchImpl(url, { ...init, headers, body: wav as unknown as BodyInit });
  if (!res.ok) {
    let message = `transcription failed (${res.status})`;
    try { const d = await res.json(); if (typeof d?.error === "string") message = d.error; } catch { /* generic */ }
    throw new BridgeError(res.status, message);
  }
  return (await res.json()) as { text: string };
}

/** The HTTP operations the phone UI uses. Mirrors the desktop `api` names. */
export function createBridgeApi(cfg: BridgeConfig, fetchImpl: typeof fetch = fetch, bus: Bus = createBus()) {
  const get = <T>(path: string) => call<T>(cfg, "GET", path, undefined, fetchImpl);
  const send = <T>(method: string, path: string, body?: unknown) => call<T>(cfg, method, path, body, fetchImpl);
  const desktopOnly = async () => { throw new Error(DESKTOP_ONLY); };
  return {
    listClusters: () => get<unknown[]>("/api/clusters"),
    createCluster: (name: string, color?: string, description?: string) =>
      send<unknown>("POST", "/api/clusters", { name, color, description }),
    renameCluster: (id: string, name: string) => send<void>("PUT", `/api/clusters/${encodeURIComponent(id)}/name`, { name }),
    archiveCluster: (id: string) => send<void>("POST", `/api/clusters/${encodeURIComponent(id)}/archive`),
    listIdeas: (clusterId: string | null, limit = 200) =>
      get<unknown[]>(`/api/ideas?${new URLSearchParams({ ...(clusterId ? { cluster_id: clusterId } : {}), limit: String(limit) })}`),
    // The desktop command returns null for an idea that no longer exists, and
    // the editor's "deleted elsewhere" recovery relies on that.
    getIdea: (id: string) => get<unknown | null>(`/api/ideas/${encodeURIComponent(id)}`)
      .catch((err: unknown) => { if (err instanceof BridgeError && err.status === 404) return null; throw err; }),
    createIdea: (input: { cluster_id?: string | null; title?: string; body?: string; tags?: string[]; source?: string }) =>
      send<unknown>("POST", "/api/ideas", input),
    updateIdea: (input: { id: string; title: string; body: string; tags: string[]; cluster_id: string | null; pinned: boolean; expected_updated_at: string }) =>
      // The desktop command returns the new updated_at as a plain string, and the
      // editor sends that string back as expected_updated_at on the next save.
      send<{ updated_at: string }>("PUT", `/api/ideas/${encodeURIComponent(input.id)}`, input).then((r) => r.updated_at),
    deleteIdea: (id: string) => send<void>("DELETE", `/api/ideas/${encodeURIComponent(id)}`),
    search: (query: string, limit = 30) => get<unknown[]>(`/api/search?${new URLSearchParams({ q: query, limit: String(limit) })}`),
    countIdeas: () => get<{ count: number }>("/api/count").then((r) => r.count),
    listSummaries: (ideaId: string) => get<unknown[]>(`/api/ideas/${encodeURIComponent(ideaId)}/summaries`),
    listModes: () => get<[string, string][]>("/api/modes"),
    listProviders: () => get<unknown[]>("/api/providers"),
    getSettings: () => get<unknown>("/api/settings"),
    summarize: async (input: { idea_id: string; mode: string; provider_id?: string; model?: string; text?: string; run_id?: string }) => {
      const runId = input.run_id || crypto.randomUUID();
      // A matching completion or cancellation terminates the summary.
      let terminal = false;
      let failure: string | null = null;
      try {
        await streamSummary(cfg, input.idea_id, { mode: input.mode, provider_id: input.provider_id, model: input.model, text: input.text, run_id: runId },
          (event, data) => {
            if (terminal || (data as { run_id?: string })?.run_id !== runId) return;
            if (event === "spark://done") terminal = true;
            if (event === "spark://error") {
              terminal = true;
              const message = String((data as { message?: unknown }).message ?? "summary failed");
              if (message !== "cancelled") failure = message;
            }
            bus.emit(event, data);
          }, fetchImpl);
        if (!terminal) throw new Error("Summary stream ended before a result arrived");
      } catch (err) {
        if (!terminal) {
          failure = err instanceof Error ? err.message : String(err);
          bus.emit("spark://error", { run_id: runId, message: failure });
        }
      }
      if (failure !== null) throw new Error(failure);
      return runId;
    },
    notebookPreview: (scope: unknown) => send("POST", "/api/realizations/preview", scope),
    notebookHistory: () => get("/api/realizations"),
    cancelNotebook: (runId: string) => send<void>("POST", `/api/realizations/${encodeURIComponent(runId)}/cancel`),
    runNotebook: async (input: { scope: unknown; run_id: string }) => {
      let terminal = false;
      await streamPost(cfg, "/api/realizations/run", input, "spark://realize-error", (event, data) => {
        if ((data as { run_id?: string })?.run_id !== input.run_id || terminal) return;
        if (event === "spark://realize-done" || event === "spark://realize-error") terminal = true;
        bus.emit(event, data);
      }, fetchImpl);
      if (!terminal) throw new Error("Notebook stream ended before a result arrived");
      return input.run_id;
    },
    cancelSummarize: (runId: string) => send<void>("POST", `/api/summaries/${encodeURIComponent(runId)}/cancel`),
    listFollowUps: (ideaId: string) => get<unknown[]>(`/api/ideas/${encodeURIComponent(ideaId)}/followups`),
    clearFollowUps: (ideaId: string) =>
      send<{ removed: number }>("DELETE", `/api/ideas/${encodeURIComponent(ideaId)}/followups`).then((r) => r.removed),
    cancelFollowUp: (runId: string) => send<void>("POST", `/api/followups/${encodeURIComponent(runId)}/cancel`),
    // Same outcome as the desktop command: the saved turn, null when
    // cancelled, or a rejection. Exactly one terminal event reaches the bus;
    // a stream that closes without one is a failure, never a saved answer.
    askFollowUp: async (input: { idea_id: string; question: string; provider_id?: string; model?: string; run_id: string }) => {
      const { idea_id, ...body } = input;
      let outcome: { turn: unknown } | { error: string } | null = null;
      const finish = (event: string, data: unknown) => {
        if (outcome || (data as { run_id?: string })?.run_id !== input.run_id) return;
        if (event === "spark://followup-done") outcome = { turn: (data as { turn?: unknown }).turn ?? null };
        else if (event === "spark://followup-error") outcome = { error: String((data as { message?: unknown }).message ?? "follow-up failed") };
        bus.emit(event, data);
      };
      try {
        await streamPost(cfg, `/api/ideas/${encodeURIComponent(idea_id)}/followups/ask`, body, "spark://followup-error", finish, fetchImpl);
      } catch (err) {
        finish("spark://followup-error", { run_id: input.run_id, message: err instanceof Error ? err.message : String(err) });
      }
      finish("spark://followup-error", { run_id: input.run_id, message: "The connection ended before the answer finished; nothing was saved." });
      const result = outcome as { turn: unknown } | { error: string } | null;
      if (result && "turn" in result) return result.turn as never;
      if (result && result.error === "cancelled") return null;
      throw new Error(result?.error ?? "follow-up failed");
    },
    deleteSummary: (id: string) => send<void>("DELETE", `/api/summaries/${encodeURIComponent(id)}`),

    // Display preferences a phone may change: summary type, provider/model choice,
    // active cluster, kind suggestions. The server refuses anything else.
    setSetting: (key: string, value: string) =>
      send<void>("PUT", `/api/settings/${encodeURIComponent(key)}`, { value }),
    getTheme: () => get<unknown>("/api/theme"),

    listModels: (providerId: string) => get<unknown[]>(`/api/providers/${encodeURIComponent(providerId)}/models`),
    testProvider: (providerId: string, model?: string) =>
      send<{ message: string }>("POST", `/api/providers/${encodeURIComponent(providerId)}/test`, { model }).then((r) => r.message),
    // A phone can change a provider's model or enabled state, or set its key.
    // It cannot change the URL, so it cannot redirect your key elsewhere.
    upsertProvider: (input: { id?: string; kind: string; name: string; base_url: string; api_key?: string | null; default_model?: string; enabled?: boolean }) => {
      if (!input.id) return Promise.reject(new Error("Adding a provider is only available in the Spark desktop app."));
      return send<unknown>("PATCH", `/api/providers/${encodeURIComponent(input.id)}`, {
        kind: input.kind, name: input.name, base_url: input.base_url,
        default_model: input.default_model, enabled: input.enabled,
        api_key: input.api_key ?? undefined,
      });
    },
    deleteProvider: () => Promise.reject(new Error("Removing a provider is only available in the Spark desktop app.")),

    exportMarkdownFile: async (id: string): Promise<{ text: string; filename: string }> => {
      const { url, init } = buildRequest(cfg, "GET", `/api/ideas/${encodeURIComponent(id)}/export`);
      const res = await fetchImpl(url, init);
      if (!res.ok) throw new BridgeError(res.status, `export failed (${res.status})`);
      const cd = res.headers.get("Content-Disposition") ?? "";
      const filename = /filename="([^"]+)"/.exec(cd)?.[1] ?? "spark-idea.md";
      return { text: await res.text(), filename };
    },
    triageCapture: (text: string) => send<unknown>("POST", "/api/triage", { text }),

    // Desktop-only: these never reach the bridge.
    dictationStatus: desktopOnly,
    startDictation: desktopOnly,
    stopDictation: desktopOnly,
    cancelDictation: desktopOnly,
    globalShortcutsStatus: desktopOnly,
    nativeShortcutsAvailable: async () => false,
    showCapture: desktopOnly,
    hideCapture: desktopOnly,
    focusMain: desktopOnly,
    quitApp: desktopOnly,
  };
}
