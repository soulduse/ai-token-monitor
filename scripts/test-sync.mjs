import assert from "node:assert/strict";
import { test } from "node:test";
import { createRequire } from "node:module";
import { build } from "esbuild";
import React, { act } from "react";
import { create } from "react-test-renderer";
import { sendSnapshot } from "../src/lib/snapshotSync.ts";
import { LeaderboardCache } from "../src/lib/leaderboardCache.ts";

test("missing or changed session never posts, auth errors remain retryable", async () => {
  let calls = 0;
  const send = (id, status, message) => sendSnapshot("a", async () => id && ({ user: { id }, access_token: "fixture" }), async token => {
    assert.equal(token, "fixture");
    ++calls;
    return { status, error: message ? { message } : null };
  });
  assert.equal(await send(undefined), "auth");
  assert.equal(await send("b"), "auth");
  assert.equal(calls, 0);
  assert.equal(await send("a", 400, "Not authenticated"), "auth");
  assert.equal(await send("a", 401), "auth");
  assert.equal(await send("a", 400, "Invalid provider"), "invalid");
  assert.equal(await send("a", 503), "transient");
  assert.equal(await send("a", 204), "ok");
});

test("failed reads, stale pending results, range invalidation and TTL", async t => {
  t.mock.timers.enable({ apis: ["Date"], now: 1000 });
  const cache = new LeaderboardCache();
  const read = fn => cache.read("combined", "01", "06", fn);
  await assert.rejects(read(async () => { throw Error(); }));
  let finish;
  const pending = read(() => new Promise(resolve => { finish = resolve; }));
  assert.equal(read(assert.fail), pending);
  cache.invalidate(() => true, "06");
  assert.equal(await read(async () => 9), 9);
  finish(1);
  await pending;
  cache.invalidate(() => true, "07");
  assert.equal(await read(assert.fail), 9);
  t.mock.timers.tick(1800000);
  assert.equal(await read(async () => 10), 10);
});

test("mounted list coalesces uploads and defers hidden reads, isolates accounts", async () => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;
  globalThis.window = new EventTarget();
  globalThis.document = new EventTarget();
  let calls = 0;
  const client = { rpc: async () => ({ data: [{ cost_usd: "1901", total_tokens: ++calls }] }) };
  const output = await build({
    entryPoints: ["src/hooks/useLeaderboardSync.ts"], bundle: true, write: false,
    format: "cjs", external: ["react"], plugins: [{ name: "offline", setup(b) {
      b.onResolve({ filter: /supabase$|useSnapshotUploader$/ }, args => ({ path: args.path, namespace: "fake" }));
      b.onLoad({ filter: /.*/, namespace: "fake" }, () => ({
        contents: 'export const supabase = mockClient; export const SNAPSHOT_UPLOADED_EVENT = "upload";'
      }));
    }}],
  });
  const mod = {};
  new Function("module", "require", "mockClient", output.outputFiles[0].text)(mod, createRequire(import.meta.url), client);
  let result, root;
  function View(props) { result = mod.exports.useLeaderboardSync(props); return null; }
  const render = (provider, userId = "a") => act(async () => {
    const element = React.createElement(View, { period: "today", provider, userId });
    if (root) root.update(element); else root = create(element);
  });
  const upload = provider => window.dispatchEvent(new CustomEvent("upload", {
    detail: { userId: "a", provider, today: result.dateRange.to, cost_usd: 161 }
  }));
  await render("combined");
  await render("claude");
  await render("combined");
  assert.equal(calls, 2);
  await act(async () => {
    upload("claude"); upload("codex");
    await new Promise(resolve => setTimeout(resolve, 600));
  });
  assert.equal(calls, 3);
  assert.equal(result.leaderboard[0].cost_usd, 1901);
  document.hidden = true;
  await act(async () => { upload("codex"); upload("claude"); });
  assert.equal(calls, 3);
  document.hidden = false;
  await act(async () => { document.dispatchEvent(new Event("visibilitychange")); });
  assert.equal(calls, 4);
  await render("combined", "b");
  assert.equal(calls, 5);
  assert.equal(result.loading, false);
  await act(async () => root.unmount());
});

test("watcher bursts after an auth rejection retry once with latest usage and stop on logout", async t => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;
  globalThis.window = new EventTarget();
  t.mock.timers.enable({ apis: ["Date", "setTimeout"], now: new Date(2026, 11, 20, 12) });
  const posts = [];
  let uploaded = 0;
  window.addEventListener("leaderboard-snapshot-uploaded", () => ++uploaded);
  const user = { id: "fixture" };
  const client = {
    auth: { getSession: async () => ({ data: { session: { user, access_token: "fake" } } }) },
    rpc: (_, args) => ({
      setHeader: async (name, value) => {
        posts.push([args.p_rows[0].total_tokens, name, value]);
        return posts.length === 1 ? { status: 400, error: { message: "Not authenticated" } }
          : { status: 204, error: null };
      },
    }),
  };
  const output = await build({
    entryPoints: ["src/hooks/useSnapshotUploader.ts"], bundle: true, write: false,
    format: "cjs", external: ["react"], plugins: [{ name: "offline", setup(b) {
      b.onResolve({ filter: /supabase$|devMode$|api\/core$/ }, args => ({ path: args.path, namespace: "fake" }));
      b.onLoad({ filter: /.*/, namespace: "fake" }, () => ({
        contents: 'export const supabase = mockClient; export const invoke = async () => "device"; export const isMockTauriSession = () => false;'
      }));
    }}],
  });
  const mod = {};
  new Function("module", "require", "mockClient", output.outputFiles[0].text)(mod, createRequire(import.meta.url), client);
  function Uploader(props) { mod.exports.useSnapshotUploader(props); return null; }
  let root;
  const update = (n, owner = user) => act(async () => {
    const daily = [{ date: "2026-12-20", tokens: { x: n }, cost_usd: 1, messages: 1, sessions: 1 }];
    const element = React.createElement(Uploader, { stats: { daily }, user: owner, optedIn: true, provider: "claude" });
    if (root) root.update(element); else root = create(element);
  });
  const tick = ms => act(async () => t.mock.timers.tick(ms));
  await update(1);
  await tick(500);
  for (const n of [2,3,4]) { await update(n); await tick(1000); }
  assert.equal(posts.length, 1);
  assert.equal(uploaded, 0);
  await tick(57000);
  assert.deepEqual(posts, [[1,"Authorization","Bearer fake"], [4,"Authorization","Bearer fake"]]);
  assert.equal(uploaded, 1);
  await update(5);
  await tick(500);
  await update(5, null);
  await tick(900000);
  assert.equal(posts.length, 2);
  await act(async () => root.unmount());
});
