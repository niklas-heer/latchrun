const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { chromium, webkit } = require("playwright");

const origin = "https://latchrun.nheer.io";
const live = process.argv.includes("--live");
const policy = fs.readFileSync(path.join(__dirname, "public/_headers"), "utf8")
  .match(/Content-Security-Policy: (.*)/)[1];
const errors = [];

async function open(browser, options, mode) {
  const page = await browser.newPage({ reducedMotion: "reduce", ...options });
  page.setDefaultTimeout(5000);
  page.on("pageerror", (e) => errors.push(e.message));
  page.on("request", (r) => {
    const url = new URL(r.url());
    if (url.origin !== origin || url.pathname.startsWith("/_events/")) errors.push(url.pathname);
  });
  if (live) {
    await page.route("**/_events/**", route => route.abort());
  } else {
    // All non-static requests are errors, including any real counter calls.
    await page.route("**/*", (route) => {
      const url = new URL(route.request().url());
      if (url.origin !== origin || url.pathname.startsWith("/_events/")) return route.abort();
      const file = path.join(__dirname, "dist", url.pathname === "/" ? "index.html" : url.pathname);
      return route.fulfill({ path: file, headers: { "content-security-policy": policy } });
    });
  }
  if (mode) await page.addInitScript((mode) => {
    Object.defineProperties(navigator, {
      webdriver: { value: mode === "automated" },
      doNotTrack: { value: mode === "dnt" ? "1" : "0" },
      globalPrivacyControl: { value: mode === "gpc" },
    });
    if (mode === "hidden") Object.defineProperty(document, "visibilityState", { value: "hidden", configurable: true });
    window.sent = [];
    window.fetch = (url, init) => {
      window.sent.push([url, init]);
      return Promise.reject(Error("Offline"));
    };
    document.addEventListener("click", (e) => { if (e.target.closest("a")) e.preventDefault(); });
  }, mode);
  const response = await page.goto(origin + "/#demo");
  assert.equal(response.status(), 200);
  assert.equal(response.headers()["content-security-policy"], policy);
  if (live) {
    assert.equal(response.headers()["referrer-policy"], "no-referrer");
    assert.equal(response.headers()["x-frame-options"], undefined);
    assert.equal(response.headers()["set-cookie"], undefined);
  }
  await page.waitForSelector("#console");
  return page;
}

async function accessibility(page) {
  await page.evaluate(fs.readFileSync(require.resolve("axe-core/axe.min.js"), "utf8"));
  const issues = await page.evaluate(async () =>
    (await window.axe.run()).violations.map((v) => [v.id, v.nodes.map((n) => n.target)]));
  assert.deepEqual(issues, []);
}

async function privacy(browser) {
  for (const mode of ["normal", "automated", "dnt", "gpc", "hidden"]) {
    const page = await open(browser, {}, mode);
    if (mode === "hidden") {
      assert.deepEqual(await page.evaluate(() => window.sent), []);
      await page.evaluate(() => {
        delete document.visibilityState;
        document.dispatchEvent(new Event("visibilitychange"));
      });
    }
    await page.evaluate(() => Object.defineProperty(navigator, "clipboard",
      { value: { writeText: async (value) => { window.copiedCommand = value; } } }));
    // A denied request must never count as an approved run.
    await page.click('[value="change"] + span');
    await page.click("#run");
    const enabled = ["normal", "hidden"].includes(mode);
    assert.deepEqual(await page.evaluate(() => window.sent.map(([url]) => url)),
      enabled ? ["/_events/view", "/_events/deny"] : []);
    await page.click("#restart");
    for (let pass = 0; pass < 2; pass++) {
      await page.click("#run");
      await page.click('[value="change"] + span');
      await page.click("#run");
      await page.click("summary");
      await page.waitForSelector("#history tr");
      await page.click("#restart");
    }
    await page.click("#copy");
    assert.equal(await page.evaluate(() => window.copiedCommand), await page.textContent("#source"));
    await page.evaluate(() => { navigator.clipboard.writeText = async () => { throw Error("blocked"); }; });
    await page.click("#copy");
    assert.equal(await page.evaluate(() => getSelection().toString()), await page.textContent("#source"));
    await page.click("[data-event=docs]");
    await page.click("[data-event=github]");
    const expected = enabled
      ? ["view", "deny", "run", "inspect", "install", "docs", "github"] : [];
    assert.deepEqual(await page.evaluate(() => window.sent), expected.map((name) => ["/_events/" + name, {
      method: "POST", headers: { "X-Site-Event": "1" }, keepalive: true,
      credentials: "omit", referrerPolicy: "no-referrer", redirect: "error",
    }]));
    await page.close();
  }
}

async function desktop(browser) {
  const page = await open(browser, { viewport: { width: 1440, height: 980 } });
  assert.equal(await page.locator("link[rel=canonical]").getAttribute("href"), origin + "/");
  for (const href of ["https://nheer.io/?v=1", "https://github.com/niklas-heer/latchrun",
    "https://github.com/niklas-heer/latchrun/blob/main/examples/fake.json",
    "https://github.com/niklas-heer/latchrun#try-it-without-a-vault"])
    assert.ok(await page.locator('a[href="' + href + '"]').count(), href);
  assert.equal(await page.isDisabled('[value="repeat"]'), true);
  assert.equal(await page.innerText(".rule"), "/usr/bin/printenv TEST_SECRET");
  assert.equal(await page.innerText("#total"), "0 requests");
  await accessibility(page);
  await page.focus('[value="match"]');
  await page.keyboard.press("Tab");
  await page.keyboard.press("Enter");
  assert.equal(await page.innerText("#output"), "[REDACTED]");
  assert.equal(await page.isDisabled('[value="repeat"]'), false);
  assert.match(await page.innerText("#reason"), /^demo-1/);
  assert.equal(await page.innerText("#operation"), "demo-2");
  await page.keyboard.press("Shift+Tab");
  await page.keyboard.press("ArrowRight");
  assert.equal(await page.innerText("#argument"), "LANG");
  await page.keyboard.press("Tab");
  await page.keyboard.press("Space");
  assert.equal(await page.innerText("#output"), "policy_denied");
  await page.keyboard.press("Shift+Tab");
  await page.keyboard.press("ArrowRight");
  assert.equal(await page.innerText("#operation"), "demo-1");
  await page.keyboard.press("Tab");
  await page.keyboard.press("Enter");
  assert.equal(await page.innerText("#output"), "duplicate_operation");
  await page.keyboard.press("Tab");
  await page.keyboard.press("Enter");
  await page.waitForSelector("#history tr");
  assert.deepEqual(await page.locator("dd").allTextContents(), ["1", "1", "1"]);
  assert.deepEqual(await page.locator("#history tr td:first-child").allTextContents(), ["demo-1", "demo-2", "demo-1"]);
  assert.deepEqual(await page.locator("#history tr td:last-child").allTextContents(), ["n/a", "n/a", "0"]);
  await accessibility(page);
  await page.emulateMedia({ colorScheme: "dark" });
  await accessibility(page);
  for (const width of [320, 360, 390, 430, 640, 641, 768, 850, 851, 920, 1024, 1440, 1920]) {
    await page.setViewportSize({ width, height: 900 });
    for (const action of ["match", "change", "repeat"]) {
      await page.click('[value="' + action + '"] + span');
      await page.click("#run");
      const overflow = await page.evaluate(() => Array.from(document.querySelectorAll(
        "body, .hero, h1, header, .bar, #demo, .request, .terminal, .command, .flow, .activity-body, .choices, .notes, .copy-line, footer"
      )).filter((el) => el.scrollWidth > el.clientWidth + 1).map((el) => el.id || el.className || el.nodeName));
      assert.deepEqual(overflow, [], width + " " + action + " " + overflow);
    }
  }
  assert.equal(await page.locator("#history tr").count(), 6);
  await page.click("#restart");
  assert.equal(await page.innerText("#total"), "0 requests");
  assert.equal(await page.isDisabled('[value="repeat"]'), true);
  assert.equal(await page.locator("#history tr").count(), 0);
  assert.deepEqual(await page.context().cookies(), []);
  if (live) {
    assert.equal((await page.request.get(origin + "/unknown-page/")).status(), 404);
    const res = await page.request.post(origin + "/_events/view", {
      headers: { Origin: origin, "Sec-Fetch-Site": "same-origin", "X-Site-Event": "1", DNT: "1" },
    });
    assert.equal(res.status(), 204);
  }
  await page.close();
}

async function touch(browser) {
  const page = await open(browser, { viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true });
  await page.tap('[value="change"] + span');
  await page.tap("#run");
  assert.equal(await page.innerText("#output"), "policy_denied");
  assert.equal(await page.isDisabled('[value="repeat"]'), true);
  await page.tap('[value="match"] + span');
  await page.tap("#run");
  assert.equal(await page.innerText("#output"), "[REDACTED]");
  await page.tap('[value="repeat"] + span');
  await page.tap("#run");
  assert.equal(await page.innerText("#output"), "duplicate_operation");
  await page.tap("summary");
  await page.waitForSelector("#history tr");
  assert.deepEqual(await page.locator("dd").allTextContents(), ["1", "1", "1"]);
  await page.reload();
  assert.equal(await page.innerText("#total"), "0 requests");
  await page.close();
}

(async () => {
  for (const engine of [chromium, webkit]) {
    const browser = await engine.launch();
    try {
      if (engine === chromium) {
        await desktop(browser);
        if (!live) await privacy(browser);
      }
      await touch(browser);
    } finally { await browser.close(); }
    assert.deepEqual(errors, []);
    console.log(engine.name(), live ? "live" : "local", "passed");
  }
})().catch((e) => { console.error(e); process.exitCode = 1; });
