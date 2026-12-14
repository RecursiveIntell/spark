import assert from "node:assert/strict";
import test from "node:test";
import {
  generateDeviceKey, proofMessage, signRequest, toHex, decideAuth, pairingCodeFromHash, redeemPairingCode,
  askToPair, pollPairingRequest, checkPairing, deviceLabel, type Identity,
} from "../src/bridge-auth.ts";

const code = "A".repeat(64);
const b64 = (u: Uint8Array) => u;

async function identity(): Promise<Identity> {
  const k = await generateDeviceKey();
  return { token: "t".repeat(64), privateKey: k.privateKey, publicKey: k.publicKey };
}

test("the device key is a real P-256 point and its private half cannot be exported", async () => {
  const k = await generateDeviceKey();
  assert.equal(k.publicKey.length, 130, "65 bytes as hex");
  assert.equal(k.publicKey.slice(0, 2), "04", "uncompressed point");
  assert.equal(k.privateKey.extractable, false);
  await assert.rejects(crypto.subtle.exportKey("pkcs8", k.privateKey), "a non-extractable key must refuse export");
  await assert.rejects(crypto.subtle.exportKey("jwk", k.privateKey));
});

test("a signature verifies against the public key and against nothing else", async () => {
  const k = await generateDeviceKey();
  const other = await generateDeviceKey();
  const headers = await signRequest(k.privateKey, "get", "/api/ideas?limit=5", 1_800_000_000_000);
  const msg = proofMessage("GET", "/api/ideas?limit=5", 1_800_000_000, headers["X-Spark-Nonce"]);
  const sig = Uint8Array.from(headers["X-Spark-Sig"].match(/../g)!.map((h) => parseInt(h, 16)));
  assert.equal(sig.length, 64, "r||s, the form the server expects");
  const pub = (hex: string) => crypto.subtle.importKey("raw", Uint8Array.from(hex.match(/../g)!.map((h) => parseInt(h, 16))), { name: "ECDSA", namedCurve: "P-256" }, false, ["verify"]);
  const algo = { name: "ECDSA", hash: "SHA-256" };
  assert.equal(await crypto.subtle.verify(algo, await pub(k.publicKey), sig, msg as BufferSource), true);
  assert.equal(await crypto.subtle.verify(algo, await pub(other.publicKey), sig, msg as BufferSource), false);
});

test("the signed message matches the server's format exactly", () => {
  const m = new TextDecoder().decode(proofMessage("get", "/api/x?a=1", 123, "nonce"));
  assert.equal(m, "spark-proof-v1\nGET\n/api/x?a=1\n123\nnonce");
});

test("every request gets a fresh nonce and the documented headers", async () => {
  const k = await generateDeviceKey();
  const a = await signRequest(k.privateKey, "GET", "/x");
  const b = await signRequest(k.privateKey, "GET", "/x");
  assert.notEqual(a["X-Spark-Nonce"], b["X-Spark-Nonce"]);
  assert.match(a["X-Spark-Nonce"], /^[0-9a-f]{32}$/);
  assert.match(a["X-Spark-Ts"], /^\d{10}$/);
});

test("a pairing code is read from the URL fragment only when well formed", () => {
  assert.equal(pairingCodeFromHash(`#pair=${code}`), code);
  assert.equal(pairingCodeFromHash("#pair=short"), null);
  assert.equal(pairingCodeFromHash("#pair=<script>" + "a".repeat(40)), null);
  assert.equal(pairingCodeFromHash("#token=" + code), null, "the old token link is not accepted");
});

test("a fresh pairing code beats a stored identity, so a new scan replaces an old pairing", async () => {
  assert.deepEqual(decideAuth(`#pair=${code}`, await identity()), { kind: "redeem", code });
  assert.deepEqual(decideAuth("", await identity()), { kind: "have-identity" });
  assert.deepEqual(decideAuth("", null), { kind: "needs-pairing" });
});

test("redeeming sends the code AND the public key, never a private key", async () => {
  let body = "";
  const f = async (_u: string, init: RequestInit) => { body = String(init.body); return new Response(JSON.stringify({ token: "t".repeat(64), device: "ipad" }), { status: 200 }); };
  const k = await generateDeviceKey();
  const out = await redeemPairingCode("https://h:8444/", code, k.publicKey, f as typeof fetch);
  const sent = JSON.parse(body);
  assert.equal(sent.code, code);
  assert.equal(sent.public_key, k.publicKey);
  assert.deepEqual(Object.keys(sent).sort(), ["code", "public_key"]);
  assert.equal(out.device, "ipad");
});

test("redeem failures tell the user what to do", async () => {
  await assert.rejects(redeemPairingCode("https://h", code, "04", (async () => new Response("{}", { status: 401 })) as typeof fetch), /expired or was already used.*new QR/);
  await assert.rejects(redeemPairingCode("https://h", code, "04", (async () => new Response(JSON.stringify({ token: "x" }), { status: 200 })) as typeof fetch), /no token/);
});

test("asking to pair sends the public key and a label, and returns the code to show", async () => {
  let sent: any;
  const f = async (_u: string, init: RequestInit) => { sent = JSON.parse(String(init.body)); return new Response(JSON.stringify({ id: "i".repeat(64), code: "123456", expires_in_secs: 300 }), { status: 200 }); };
  const r = await askToPair("https://h", "04ab", "iPad app", f as typeof fetch);
  assert.deepEqual(sent, { public_key: "04ab", label: "iPad app" });
  assert.equal(r.code, "123456");
});

test("polling reports pending, approved, and gone", async () => {
  const resp = (status: number, body: object) => (async () => new Response(JSON.stringify(body), { status })) as typeof fetch;
  assert.deepEqual(await pollPairingRequest("https://h", "id", resp(200, { status: "pending" })), { status: "pending" });
  assert.deepEqual(await pollPairingRequest("https://h", "id", resp(200, { status: "approved", token: "tok", device: "iPad" })), { status: "approved", token: "tok", device: "iPad" });
  assert.deepEqual(await pollPairingRequest("https://h", "id", resp(404, { status: "gone" })), { status: "gone" });
});

test("revocation is detected, but a wrong clock and being offline are not mistaken for it", async () => {
  const id = await identity();
  const reply = (status: number, body: object) => (async () => new Response(JSON.stringify(body), { status })) as typeof fetch;
  assert.equal(await checkPairing("https://h", id, reply(200, { ok: true })), "ok");
  assert.equal(await checkPairing("https://h", id, reply(401, { reason: "unauthorized" })), "revoked");
  assert.equal(await checkPairing("https://h", id, reply(401, { reason: "clock" })), "clock");
  assert.equal(await checkPairing("https://h", id, reply(401, { reason: "proof_required" })), "error", "a missing-proof reply must never wipe the pairing");
  assert.equal(await checkPairing("https://h", id, (async () => { throw new TypeError("network"); }) as typeof fetch), "offline");
  assert.equal(await checkPairing("https://h", id, reply(500, {})), "error");
});

test("the pairing check is itself signed, with the bearer token", async () => {
  const id = await identity();
  let seen: Record<string, string> = {};
  const f = async (_u: string, init: RequestInit) => { seen = init.headers as Record<string, string>; return new Response("{}", { status: 200 }); };
  await checkPairing("https://h", id, f as typeof fetch);
  assert.equal(seen.Authorization, `Bearer ${id.token}`);
  assert.ok(seen["X-Spark-Sig"] && seen["X-Spark-Nonce"] && seen["X-Spark-Ts"]);
});

test("device labels distinguish iPad, iPhone, Android and installed apps", () => {
  assert.equal(deviceLabel("Mozilla/5.0 (iPad; CPU OS 17_0)", 5, false), "iPad");
  assert.equal(deviceLabel("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)", 5, true), "iPad app", "iPadOS reports itself as a Mac");
  assert.equal(deviceLabel("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)", 0, false), "Phone", "a real Mac is not an iPad");
  assert.equal(deviceLabel("Mozilla/5.0 (iPhone; CPU iPhone OS 17_0)", 5, false), "iPhone");
  assert.equal(deviceLabel("Mozilla/5.0 (Linux; Android 14; SM-F741B) Mobile", 5, false), "Android phone");
  assert.equal(deviceLabel("Mozilla/5.0 (Linux; Android 14; Tab)", 5, true), "Android tablet app");
});

test("the token is never handled by script cookies or localStorage any more", async () => {
  const src = await (await import("node:fs/promises")).readFile(new URL("../src/bridge-auth.ts", import.meta.url), "utf8");
  const code = src.split("\n").filter((l) => !l.trim().startsWith("//")).join("\n");
  assert.equal(/document\.cookie/.test(code), false, "no cookie: iOS copies cookies into a new app, but not the key");
  assert.equal(/localStorage/.test(code), false, "no localStorage: the key lives in IndexedDB");
});

test("the pairing screen is an overlay and never replaces the page, so the app can start after approval", async () => {
  const src = await (await import("node:fs/promises")).readFile(new URL("../src/api.ts", import.meta.url), "utf8");
  const fn = src.slice(src.indexOf("function showPairingScreen"), src.indexOf("function hidePairingScreen"));
  assert.equal(/document\.body\.innerHTML\s*=/.test(fn), false, "replacing body.innerHTML deletes #app and crashes startup");
  assert.match(fn, /position:fixed/);
  assert.match(src, /function hidePairingScreen/);
});
