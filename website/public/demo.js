// Mirror examples/fake.json. Only these three requests exist in the demo.
export function session() {
  return { executed: 0, denied: 0, duplicates: 0, lastRun: null, recent: [] };
}

export function request(state, mode) {
  if (mode === "repeat") {
    if (!state.lastRun) throw Error("Run the approved example first");
    return { id: state.lastRun, argument: "TEST_SECRET" };
  }
  if (mode !== "match" && mode !== "change") throw Error("Unknown request");
  const next = state.executed + state.denied + 1;
  return { id: "demo-" + next, argument: mode === "match" ? "TEST_SECRET" : "LANG" };
}

export function submit(state, mode) {
  const { id, argument } = request(state, mode);
  // Only the latest accepted ID is available for reuse. The real service
  // checks all reserved IDs before checking the policy.
  const decision = id === state.lastRun ? "duplicate_operation"
    : argument === "TEST_SECRET" ? "succeeded" : "policy_denied";
  const next = {
    ...state,
    recent: [{ id, decision }, ...state.recent.slice(0, 5)],
  };
  if (decision === "succeeded") {
    next.executed++;
    next.lastRun = id;
  } else if (decision === "policy_denied") next.denied++;
  else next.duplicates++;
  return next;
}
