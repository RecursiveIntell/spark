import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { chmod, mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import net from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';

function run(cmd: string, args: string[], env: NodeJS.ProcessEnv) {
  return new Promise<{ code: number | null; stdout: string; stderr: string }>((resolve) => {
    const child = spawn(cmd, args, { env: { ...process.env, ...env } });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (d) => { stdout += d; });
    child.stderr.on('data', (d) => { stderr += d; });
    child.on('close', (code) => resolve({ code, stdout, stderr }));
  });
}

async function withReceipt(body: string, text = 'hello idea') {
  const home = await mkdtemp(join(tmpdir(), 'spark-cli-'));
  const dir = join(home, 'spark');
  await mkdir(dir);
  const sock = join(dir, 'capture.sock');
  const server = net.createServer((socket) => {
    socket.on('data', () => socket.end(body));
  });
  await new Promise<void>((resolve, reject) => {
    server.once('error', reject);
    server.listen(sock, () => resolve());
  });
  try {
    return await run('bash', ['scripts/spark-cli', text], { XDG_DATA_HOME: home });
  } finally {
    server.close();
    await rm(home, { recursive: true, force: true });
  }
}

test('spark-cli exits 0 only when the receipt has an idea id', async () => {
  const ok = await withReceipt('{"ok":true,"idea_id":"idea-1","error":null}\n');
  assert.equal(ok.code, 0);
  assert.match(ok.stdout, /idea-1/);

  const rejected = await withReceipt('{"ok":false,"idea_id":null,"error":"db down"}\n');
  assert.equal(rejected.code, 1);
  assert.match(rejected.stderr, /db down/);
  assert.doesNotMatch(rejected.stdout, /captured/);
});

test('install-hotkey quotes paths that contain spaces or quotes', async () => {
  const home = await mkdtemp(join(tmpdir(), 'spark-hotkey-'));
  const binDir = join(home, "o'brien Spark");
  const bin = join(binDir, 'spark');
  await mkdir(join(home, '.config', 'hypr'), { recursive: true });
  await mkdir(binDir, { recursive: true });
  await writeFile(bin, '#!/bin/sh\n');
  await chmod(bin, 0o755);
  const conf = join(home, '.config', 'hypr', 'hyprland.conf');
  await writeFile(conf, '# empty\n');
  const result = await run('bash', ['scripts/install-hotkey.sh'], { HOME: home, SPARK_BIN: bin });
  assert.equal(result.code, 0, result.stderr);
  const text = await readFile(conf, 'utf8');
  const quoted = bin.replaceAll("'", "'\\''");
  assert.ok(text.includes(`sh -c '${quoted} --capture'`), text);
  assert.match(text, /# spark-quick-capture/);
  await rm(home, { recursive: true, force: true });
});
