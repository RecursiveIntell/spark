import assert from "node:assert/strict";
import test from "node:test";
import { buildRequest, parseSse, streamSummary, createBridgeApi, createBus, transcribeWav, BridgeError, DESKTOP_ONLY } from "../src/bridge-client.ts";

const cfg = { baseUrl: "https://desk.tail0example.ts.net:8444/", token: "tok-123" };

test("requests carry the device token and a normalized URL", () => {
  const { url, init } = buildRequest(cfg, "GET", "/api/ideas");
  assert.equal(url, "https://desk.tail0example.ts.net:8444/api/ideas");
  assert.equal((init.headers as Record<string, string>).Authorization, "Bearer tok-123");
  assert.equal(init.body, undefined);
});

test("JSON bodies are serialized with a content type", () => {
  const { init } = buildRequest(cfg, "POST", "/api/ideas", { title: "x" });
  assert.equal(init.body, JSON.stringify({ title: "x" }));
  assert.equal((init.headers as Record<string, string>)["Content-Type"], "application/json");
});

test("SSE parser reads event names and multi-line data", () => {
  const text = 'event: spark://token\ndata: {"delta":"hi"}\n\nevent: spark://done\ndata: {"a":\ndata: 1}\n\n';
  const parsed = parseSse(text);
  assert.equal(parsed.length, 2);
  assert.equal(parsed[0].event, "spark://token");
  assert.equal(parsed[1].event, "spark://done");
  assert.equal(parsed[1].data, '{"a":\n1}');
});

test("summary stream delivers tokens, done, in order, across chunk boundaries", async () => {
  const frames = [
    'event: spark://token\ndata: {"run_id":"r1","delta":"he"}\n\n',
    'event: spark://token\ndata: {"run_id":"r1","delta":"llo"}\n\nevent: spark://do',
    'ne\ndata: {"run_id":"r1","summary":{"content":"hello"}}\n\n',
  ];
  const encoder = new TextEncoder();
  const body = new ReadableStream({
    start(controller) {
      for (const f of frames) controller.enqueue(encoder.encode(f));
      controller.close();
    },
  });
  const fakeFetch = async () => new Response(body, { status: 200 });
  const seen: Array<[string, unknown]> = [];
  await streamSummary(cfg, "idea-1", { mode: "distill", run_id: "r1" }, (ev, data) => seen.push([ev, data]), fakeFetch as typeof fetch);
  assert.deepEqual(seen.map((s) => s[0]), ["spark://token", "spark://token", "spark://done"]);
  assert.equal((seen[1][1] as { delta: string }).delta, "llo");
});

test("summary request sends the client run_id so the UI can match events", async () => {
  let sent = "";
  const fakeFetch = async (_url: string, init: RequestInit) => {
    sent = String(init.body);
    return new Response(new ReadableStream({ start(c) { c.close(); } }), { status: 200 });
  };
  await streamSummary(cfg, "idea-1", { mode: "distill", run_id: "client-run-42" }, () => {}, fakeFetch as typeof fetch);
  assert.equal(JSON.parse(sent).run_id, "client-run-42");
});

test("a failed bridge call surfaces the server's error message", async () => {
  const fakeFetch = async () => new Response(JSON.stringify({ error: "idea changed elsewhere" }), { status: 409 });
  const api = createBridgeApi(cfg, fakeFetch as typeof fetch);
  await assert.rejects(api.updateIdea({ id: "i", title: "t", body: "b", tags: [], cluster_id: null, pinned: false, expected_updated_at: "x" }), (err: unknown) => {
    assert.ok(err instanceof BridgeError);
    assert.equal((err as BridgeError).status, 409);
    assert.equal((err as BridgeError).message, "idea changed elsewhere");
    return true;
  });
});

test("desktop-only operations reject clearly instead of calling the bridge", async () => {
  let called = false;
  const fakeFetch = async () => { called = true; return new Response("{}", { status: 200 }); };
  const api = createBridgeApi(cfg, fakeFetch as typeof fetch);
  await assert.rejects(api.dictationStatus(), new RegExp(DESKTOP_ONLY.slice(0, 20)));
  await assert.rejects(api.showCapture(), new RegExp(DESKTOP_ONLY.slice(0, 20)));
  assert.equal(called, false, "desktop-only calls must not reach the network");
});

test("list ideas passes the cluster filter and limit as query parameters", async () => {
  let url = "";
  const fakeFetch = async (u: string) => { url = u; return new Response("[]", { status: 200 }); };
  const api = createBridgeApi(cfg, fakeFetch as typeof fetch);
  await api.listIdeas("c-9", 50);
  assert.match(url, /cluster_id=c-9/);
  assert.match(url, /limit=50/);
});

test("bus delivers to subscribers and unsubscribes cleanly", () => {
  const bus = createBus();
  const seen: unknown[] = [];
  const off = bus.on("e", (p) => seen.push(p));
  bus.emit("e", 1);
  off();
  bus.emit("e", 2);
  assert.deepEqual(seen, [1]);
});

test("summarize routes stream events onto the bus with the client run id", async () => {
  const enc = new TextEncoder();
  const body = new ReadableStream({ start(c) {
    c.enqueue(enc.encode('event: spark://token\ndata: {"run_id":"r9","delta":"x"}\n\n'));
    c.enqueue(enc.encode('event: spark://done\ndata: {"run_id":"r9","summary":{}}\n\n'));
    c.close();
  } });
  const bus = createBus();
  const events: string[] = [];
  bus.on("spark://token", () => events.push("token"));
  bus.on("spark://done", () => events.push("done"));
  const api = createBridgeApi(cfg, (async () => new Response(body, { status: 200 })) as typeof fetch, bus);
  const id = await api.summarize({ idea_id: "i", mode: "distill", run_id: "r9" });
  assert.equal(id, "r9");
  assert.deepEqual(events, ["token", "done"]);
});

test("a failed summary request emits an error event and rejects with the server's reason", async () => {
  const bus = createBus();
  let msg = "";
  bus.on("spark://error", (p) => { msg = p.message; });
  const api = createBridgeApi(cfg, (async () => new Response(JSON.stringify({ error: "provider is disabled" }), { status: 409 })) as typeof fetch, bus);
  await assert.rejects(api.summarize({ idea_id: "i", mode: "distill", run_id: "r1" }), /provider is disabled/);
  assert.equal(msg, "provider is disabled");
});

const sse = (text: string) => new ReadableStream({ start(c) { c.enqueue(new TextEncoder().encode(text)); c.close(); } });

test("a summary that fails mid-stream rejects, like the desktop command", async () => {
  const api = createBridgeApi(cfg, (async () => new Response(sse('event: spark://error\ndata: {"run_id":"r2","message":"model crashed"}\n\n'), { status: 200 })) as typeof fetch);
  await assert.rejects(api.summarize({ idea_id: "i", mode: "distill", run_id: "r2" }), /model crashed/);
});

test("a cancelled summary resolves quietly, like the desktop command", async () => {
  const api = createBridgeApi(cfg, (async () => new Response(sse('event: spark://error\ndata: {"run_id":"r3","message":"cancelled"}\n\n'), { status: 200 })) as typeof fetch);
  assert.equal(await api.summarize({ idea_id: "i", mode: "distill", run_id: "r3" }), "r3");
});

test("an idea deleted elsewhere reads as null, so the editor's recovery runs", async () => {
  const api = createBridgeApi(cfg, (async () => new Response(JSON.stringify({ error: "not found" }), { status: 404 })) as typeof fetch);
  assert.equal(await api.getIdea("gone"), null);
  const broken = createBridgeApi(cfg, (async () => new Response("{}", { status: 500 })) as typeof fetch);
  await assert.rejects(broken.getIdea("x"));
});

test("WAV upload sends audio/wav with the device token and returns the transcript", async () => {
  let seen: { ct?: string; auth?: string; len?: number } = {};
  const fakeFetch = async (_u: string, init: RequestInit) => {
    const h = init.headers as Record<string, string>;
    seen = { ct: h["Content-Type"], auth: h.Authorization, len: (init.body as Uint8Array).length };
    return new Response(JSON.stringify({ text: "hello world" }), { status: 200 });
  };
  const out = await transcribeWav(cfg, new Uint8Array(100), fakeFetch as typeof fetch);
  assert.equal(out.text, "hello world");
  assert.equal(seen.ct, "audio/wav");
  assert.equal(seen.auth, "Bearer tok-123");
  assert.equal(seen.len, 100);
});

test("a phone cannot reach the bridge's own admin controls", async () => {
  // The bridge client must never expose enable/pair/revoke. Those exist only as
  // desktop commands, so a paired device cannot mint tokens or turn the bridge off.
  const api = createBridgeApi(cfg, (async () => new Response("{}", { status: 200 })) as typeof fetch) as Record<string, unknown>;
  for (const name of ["bridgeSetEnabled", "bridgePairPhone", "bridgeRevokeDevice", "bridgeStatus"]) {
    assert.equal(api[name], undefined, `${name} must not exist on the browser client`);
  }
});


test("a summary without a terminal event for its run emits an error and rejects", async () => {
  const frames = [
    'event: spark://token\ndata: {"run_id":"r","delta":"partial"}\n\n',
    'event: spark://done\ndata: {"run_id":"other","summary":{}}\n\n',
  ];
  for (const stream of [frames[0], frames.join("")]) {
    const bus = createBus();
    const errors: unknown[] = [];
    bus.on("spark://error", (error) => errors.push(error));
    const api = createBridgeApi(cfg, async () => new Response(stream), bus);
    await assert.rejects(
      api.summarize({ idea_id: "i", mode: "distill", run_id: "r" }),
      /Summary stream ended before a result arrived/,
    );
    assert.deepEqual(errors, [{ run_id: "r", message: "Summary stream ended before a result arrived" }]);
  }
});


test("a transport failure after the terminal frame preserves the reported outcome", async () => {
  for (const [event, payload, failure] of [
    ["spark://done", { summary: {} }, null],
    ["spark://error", { message: "cancelled" }, null],
    ["spark://error", { message: "provider failed" }, /provider failed/],
  ] as const) {
    const frame = new TextEncoder().encode(
      `event: ${event}\ndata: ${JSON.stringify({ run_id: "r", ...payload })}\n\n`,
    );
    let sent = false;
    const stream = new ReadableStream<Uint8Array>({
      pull(controller) {
        if (sent) {
          controller.error(new Error("late transport failure"));
          return;
        }
        sent = true;
        controller.enqueue(frame);
      },
    });
    const bus = createBus();
    const events: string[] = [];
    bus.on("spark://done", () => events.push("spark://done"));
    bus.on("spark://error", () => events.push("spark://error"));
    const api = createBridgeApi(cfg, async () => new Response(stream), bus);
    const result = api.summarize({ idea_id: "i", mode: "distill", run_id: "r" });
    if (failure) await assert.rejects(result, failure);
    else assert.equal(await result, "r");
    assert.deepEqual(events, [event]);
  }
});

const followUpApi = (text: string) => {
  const bus = createBus();
  const seen: Array<[string, unknown]> = [];
  for (const e of ["spark://followup-token", "spark://followup-done", "spark://followup-error"]) bus.on(e, (d) => seen.push([e, d]));
  let url = "";
  const api = createBridgeApi(cfg, (async (u: string) => { url = u; return new Response(sse(text), { status: 200 }); }) as unknown as typeof fetch, bus);
  return { api, seen, url: () => url };
};

test("a follow-up delivers tokens and exactly one done event", async () => {
  const { api, seen, url } = followUpApi(
    'event: spark://followup-token\ndata: {"run_id":"f1","delta":"ok"}\n\n' +
    'event: spark://followup-done\ndata: {"run_id":"f1","turn":{"answer":"ok"}}\n\n');
  const turn = await api.askFollowUp({ idea_id: "i 1", question: "why?", run_id: "f1" });
  assert.deepEqual(turn, { answer: "ok" });
  assert.match(url(), /\/api\/ideas\/i%201\/followups\/ask$/);
  assert.deepEqual(seen.map(([e]) => e), ["spark://followup-token", "spark://followup-done"]);
});

test("a token-only follow-up stream ends in one error, never a completion", async () => {
  const { api, seen } = followUpApi('event: spark://followup-token\ndata: {"run_id":"f1","delta":"part"}\n\n');
  await assert.rejects(api.askFollowUp({ idea_id: "i", question: "q", run_id: "f1" }), /nothing was saved/);
  const terminal = seen.filter(([e]) => e !== "spark://followup-token");
  assert.equal(terminal.length, 1);
  assert.equal(terminal[0][0], "spark://followup-error");
  assert.match(String((terminal[0][1] as { message: string }).message), /nothing was saved/);
});

test("follow-up frames for another run and frames after the terminal are dropped", async () => {
  const { api, seen } = followUpApi(
    'event: spark://followup-done\ndata: {"run_id":"other","turn":{}}\n\n' +
    'event: spark://followup-error\ndata: {"run_id":"f1","message":"boom"}\n\n' +
    'event: spark://followup-done\ndata: {"run_id":"f1","turn":{}}\n\n');
  await assert.rejects(api.askFollowUp({ idea_id: "i", question: "q", run_id: "f1" }), /boom/);
  assert.deepEqual(seen, [["spark://followup-error", { run_id: "f1", message: "boom" }]]);
});

test("a cancelled follow-up resolves to null, like the desktop command", async () => {
  const { api } = followUpApi('event: spark://followup-error\ndata: {"run_id":"f1","message":"cancelled"}\n\n');
  assert.equal(await api.askFollowUp({ idea_id: "i", question: "q", run_id: "f1" }), null);
});
