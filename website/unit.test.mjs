import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { session, request, submit } from "./public/demo.js";
import worker from "./worker.mjs";
const at = (path) => fileURLToPath(new URL(path, import.meta.url));

test("only fixed, empty, same-origin POSTs reach the private counters", async () => {
  const origin = "https://latchrun.nheer.io";
  const calls = [];
  const limits = [];
  const env = {
    COUNTERS: { record: async (action) => calls.push(action) > 0 },
    EVENT_LIMIT: { limit: async ({ key }) => ({ success: limits.push(key) > 0 }) },
  };
  const send = async (action, headers = {}, options = {}) =>
    (
      await worker.fetch(
        new Request((options.origin ?? origin) + "/_events/" + action, {
          method: "POST",
          headers: { Origin: origin, "Sec-Fetch-Site": "same-origin", "X-Site-Event": "1", ...headers },
          ...options,
        }),
        env,
      )
    ).status;
  for (const headers of [
    { DNT: "1" },
    { "Sec-GPC": "1" },
    { Origin: "https://example.org" },
    { "Sec-Fetch-Site": "same-site" },
    { "User-Agent": "HeadlessChrome" },
    { "User-Agent": "Googlebot/2.1" },
    { "X-Site-Event": "0" },
  ])
    assert.equal(await send("view", headers), 204);
  assert.equal(await send("run", {}, { body: "private text" }), 204);
  assert.equal(await send("view", {}, { origin: "https://latchrun.example.workers.dev" }), 204);
  assert.equal(await send("view?task=test"), 404);
  for (const action of ["other", "edit/1", "", "constructor"]) assert.equal(await send(action), 404);
  assert.equal(await send("view", {}, { method: "GET" }), 405);
  assert.deepEqual([calls, limits], [[], []]);
  const actions = ["view", "run", "deny", "inspect", "docs", "install", "github"];
  for (const action of actions) assert.equal(await send(action), 204);
  assert.deepEqual([calls, limits], [actions, actions]);
  env.EVENT_LIMIT.limit = async () => ({ success: false });
  assert.equal(await send("view"), 204);
  assert.deepEqual(calls, actions);
  env.EVENT_LIMIT.limit = async () => {
    throw Error("unavailable");
  };
  assert.equal(await send("view"), 503);
});

test("the production configuration needs a Worker name and keeps it out of Git", () => {
  const file = at(".wrangler/production.json");
  const kept = existsSync(file) ? readFileSync(file) : null;
  const configure = (name) => spawnSync(process.execPath, [at("config.mjs")], { env: { ...process.env, COUNTER_SERVICE: name } }).status;
  try {
    assert.notEqual(configure(""), 0);
    assert.notEqual(configure("https://example.org"), 0);
    assert.equal(configure("example-counters"), 0);
    const config = JSON.parse(readFileSync(file, "utf8"));
    assert.deepEqual(config.services, [{ binding: "COUNTERS", service: "example-counters", entrypoint: "LatchrunMetrics" }]);
    assert.equal(config.name, "latchrun");
    assert.equal(config.main, "../worker.mjs");
    assert.equal(config.assets.directory, "../dist");
    assert.deepEqual(config.ratelimits, [{ name: "EVENT_LIMIT", namespace_id: "16122083", simple: { limit: 120, period: 60 } }]);
    assert.deepEqual([config.workers_dev, config.preview_urls], [false, false]);
    assert.deepEqual(config.routes, [{ pattern: "latchrun.nheer.io", custom_domain: true }]);
    assert.equal(spawnSync("git", ["check-ignore", "-q", file], { cwd: at("..") }).status, 0);
  } finally {
    if (kept) writeFileSync(file, kept, { mode: 0o600 });
    else rmSync(file, { force: true });
  }
});

test("requests follow the public fake profile and cannot supply arbitrary arguments", () => {
  const profile = JSON.parse(readFileSync(at("../examples/fake.json"), "utf8"));
  assert.equal(profile.provider, "fake");
  assert.deepEqual(profile.commands, [{ executable: "/usr/bin/printenv", args: ["TEST_SECRET"] }]);
  assert.deepEqual(profile.credentials, { TEST_SECRET: "fake://demo" });
  const start = session();
  assert.throws(() => request(start, "repeat"));
  assert.throws(() => submit(start, "anything else"));
  assert.deepEqual(request(start, "match"), { id: "demo-1", argument: "TEST_SECRET" });
  const denial = submit(start, "change");
  assert.throws(() => request(denial, "repeat"));
  const approved = submit(denial, "match");
  assert.equal(approved.lastRun, "demo-2");
  assert.deepEqual(request(approved, "repeat"), request(denial, "match"));
  assert.deepEqual(submit(approved, "repeat").recent, [
    { id: "demo-2", decision: "duplicate_operation" },
    { id: "demo-2", decision: "succeeded" },
    { id: "demo-1", decision: "policy_denied" },
  ]);
  assert.deepEqual(start, session());
});

test("all paths through six requests keep counters and reserved IDs consistent", () => {
  function walk(state, used, depth) {
    if (!depth) return;
    for (const mode of ["match", "change", ...(used.size ? ["repeat"] : [])]) {
      const { id, argument } = request(state, mode);
      const next = submit(state, mode);
      const duplicate = used.has(id);
      const accepted = !duplicate && argument === "TEST_SECRET";
      assert.equal(next.executed, used.size + Number(accepted));
      assert.equal(next.denied, state.denied + Number(!duplicate && !accepted));
      assert.equal(next.duplicates, state.duplicates + Number(duplicate));
      assert.equal(next.recent[0].id, id);
      walk(next, accepted ? new Set(used).add(id) : used, depth - 1);
    }
  }
  walk(session(), new Set(), 6);
  let many = session();
  for (let i = 0; i < 50; i++) many = submit(many, "match");
  assert.equal(many.recent.length, 6);
  assert.equal(many.recent.at(-1).id, "demo-45");
});
