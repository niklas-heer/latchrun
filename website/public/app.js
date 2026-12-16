import { session, request, submit } from "./demo.js";

const one = (selector) => document.querySelector(selector);
const sent = new Set();

function count(action) {
  if (location.origin !== "https://latchrun.nheer.io" ||
      document.visibilityState !== "visible" || navigator.doNotTrack === "1" ||
      navigator.globalPrivacyControl || navigator.webdriver || sent.has(action)) return;
  sent.add(action);
  fetch("/_events/" + action, {
    method: "POST", headers: { "X-Site-Event": "1" }, keepalive: true,
    credentials: "omit", referrerPolicy: "no-referrer", redirect: "error",
  }).catch(() => {});
}

const outcomes = {
  succeeded: {
    title: "Command ran",
    output: "[REDACTED]",
    reason: "The argument matched. The process received the fake value and Latchrun masked it in the output. Try changing the argument or reusing the ID.",
  },
  policy_denied: {
    title: "Argument denied",
    output: "policy_denied",
    reason: "The rule allows TEST_SECRET only. Asking for LANG stops the request before the process starts. Select Match rule to try again.",
  },
  duplicate_operation: {
    title: "Already used",
    output: "duplicate_operation",
    reason: "Latchrun reserved this ID before the first run. It refuses to run the command again. Inspect activity to check the original outcome.",
  },
};

let state = session();
const mode = () => one("input:checked").value;
const repeat = one('[value="repeat"]');

function terminal(status, heading, output, reason) {
  one(".terminal").dataset.status = status;
  one("#outcome").textContent = heading;
  one("#output").textContent = output;
  one("#reason").textContent = reason;
}

function prepare() {
  const { id, argument } = request(state, mode());
  one("#argument").textContent = argument;
  one("#argument").classList.toggle("changed", argument !== "TEST_SECRET");
  one("#operation").textContent = id;
  one("#operation").classList.toggle("changed", mode() === "repeat");
  one("#run-label").textContent = "Run example";
  const hints = {
    match: "Run the command to see what the terminal prints. Once it succeeds you can try the same ID twice.",
    change: "The executable is the same. Will the profile allow a different argument?",
    repeat: "Imagine you lost the response. What happens if you submit the original request again?",
  };
  terminal("ready", "Ready to check", id, hints[mode()]);
}

function dashboard() {
  const total = state.executed + state.denied + state.duplicates;
  one("#total").textContent = total + (total === 1 ? " request" : " requests");
  for (const name of ["executed", "denied", "duplicates"]) one("#" + name).textContent = state[name];
  one("#history-caption").textContent = total === 0 ? "Run an example to add a request."
    : total > 6 ? "Last six requests, newest first" : "Requests, newest first";
  one("table").hidden = !total;
  const rows = state.recent.map(({ id, decision }) => {
    const row = document.createElement("tr");
    row.insertCell().textContent = id;
    row.insertCell().textContent = outcomes[decision].title;
    row.insertCell().textContent = decision === "succeeded" ? "0" : "n/a";
    return row;
  });
  one("#history").replaceChildren(...rows);
}

function restart() {
  state = session();
  one('[value="match"]').checked = true;
  repeat.disabled = true;
  one("#activity").open = false;
  prepare();
  dashboard();
}

one("fieldset").addEventListener("change", prepare);
one("#run").addEventListener("click", () => {
  const selected = mode();
  state = submit(state, selected);
  const { id, decision } = state.recent[0];
  const { title, output, reason } = outcomes[decision];
  const nextId = request(state, selected).id;
  one("#operation").textContent = nextId;
  terminal(decision, title, output, id + " · " + reason);
  repeat.disabled = !state.lastRun;
  one("#run-label").textContent = selected === "repeat"
    ? "Retry " + id : "Run as " + nextId;
  dashboard();
  count(decision === "succeeded" ? "run" : "deny");
});
one("#restart").addEventListener("click", restart);
one("#activity").addEventListener("toggle", (event) => {
  if (event.target.open) count("inspect");
});
one("#copy").addEventListener("click", async () => {
  const command = one("#source");
  try {
    await navigator.clipboard.writeText(command.textContent);
    one("#feedback").textContent = "Copied to clipboard.";
    count("install");
  } catch {
    const range = document.createRange();
    range.selectNodeContents(command);
    getSelection().removeAllRanges();
    getSelection().addRange(range);
    one("#feedback").textContent = "Copy the selected command manually.";
  }
});
for (const link of document.querySelectorAll("a[data-event]")) {
  link.addEventListener("click", () => count(link.dataset.event));
}

restart();
for (const selector of ["#console", "#restart", "#copy"]) one(selector).hidden = false;
document.addEventListener("visibilitychange", () => count("view"));
count("view");
