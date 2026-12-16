# Latchrun website

[Try a session](https://latchrun.nheer.io/#demo) runs entirely in the browser. The example uses the command from [the public fake profile](../examples/fake.json). Visitors can request the allowed argument, change it or reuse the most recent accepted ID.

The [simulation](public/demo.js) never runs a process, contacts a local service or reads credentials. The activity panel counts attempts and shows the latest six, including rejected requests. Only accepted commands reserve an ID. The real [dashboard](../docs/dashboard.md) lists operations and access decisions separately. Reload the page or choose **Start over** to clear the sample history.

## Build and check

Run these commands from the repository root with Node.js 24 or later. Building uses only Node. Browser checks also need npm, Playwright and axe-core.

```sh
mise run site
npm install --prefix website --no-save --package-lock=false playwright@1.63.0 axe-core@4.10.3
website/node_modules/.bin/playwright install chromium webkit
mise run test-site
```

The build copies the project icon and reads the version from Cargo.toml. The tests compare the simulation with the public profile and check all paths through six requests. Browser tests cover keyboard, touch, light and dark themes, clipboard fallback and blocked counters.

## Daily totals

The browser sends an empty same-origin POST to `/_events/<action>` at most once per action per page load. The Worker passes only the action name to a private service. No argument, operation ID, output or credential leaves the tab. Local previews, browser automation, hidden pages, Do Not Track and Global Privacy Control skip counting. The demo works when counters fail.

| Action | When it counts |
| --- | --- |
| `view` | Someone views the page |
| `run` | The simulation approves a sample request |
| `deny` | The simulation rejects a changed argument or a duplicate ID |
| `inspect` | They open the activity panel |
| `install` | They copy the Homebrew command successfully |
| `docs` | They follow a guide or profile link |
| `github` | They follow the repository link in the header |

## Publish and roll back

Publish the private counter Worker with the `LatchrunMetrics` entrypoint first. Check the custom domain and bindings with a placeholder service name.

```sh
COUNTER_SERVICE=sample-counters node website/deploy.mjs --dry-run
```

Sign in to Wrangler for the account that owns the domain and set `COUNTER_SERVICE` to the actual service name. The deploy task writes the binding to the ignored `website/.wrangler/production.json`. Check the live site without incrementing counters.

```sh
mise run deploy-site
node website/browser.test.cjs --live
```

To roll back, restore the previous version of the `latchrun` Worker in Cloudflare. Keep the private binding until every deployed version that uses it has retired.
