+++
schema_version = 1
id = "01M93EEQN6ARRJJC70CP8RSYYE"
title = "Session and cache lifetimes count time asleep"
date = "2026-12-05"
status = "accepted"
tags = ["security", "sessions"]
related_to = ["01M71A6RJ8ANBP9CY407AP4MAQ"]
+++

## Decision

Measure session and credential cache lifetimes with a suspend-aware monotonic clock (CLOCK_BOOTTIME on Linux, CLOCK_MONOTONIC on macOS), checked on every access. Unattended sessions keep their additional wall-clock deadline.

## Why

std::time::Instant stops while the machine sleeps, so closing a laptop lid extended grants and cached credentials past the expires_at reported to the operator. This replaces the monotonic-only behaviour of attended sessions described in the unattended access record.

## Consequences

- A session or cache can no longer outlive its reported lifetime across suspend.
- A command still running in a session that expired during sleep is cancelled on wake.
- Command timeouts still measure only time awake.
