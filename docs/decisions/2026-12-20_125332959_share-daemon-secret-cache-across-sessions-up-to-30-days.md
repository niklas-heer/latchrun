+++
schema_version = 1
id = "01MA9R7E4ZR3QFHX20VHY0G9G3"
title = "Share daemon secret cache across sessions up to 30 days"
date = "2026-12-20"
status = "accepted"
tags = ["sessions", "cache", "productivity"]
related_to = ["01M71A6RJ8ANBP9CY407AP4MAQ", "01M93EEQN6ARRJJC70CP8RSYYE", "01M2XHZ6GDSMGWDK3D5DE9KC26"]
+++

## Decision

Cache resolved secrets in daemon memory by provider and reference for up to 30 days, reusing cached secrets across sessions and querying providers only for missing or expired ones.

## Why

Niklas uses Latchrun as a productivity-first secrets cache for AI agents across topics and sleep/wake cycles; 24-hour session caps, 15-minute attended cache limits, and per-session caches forced frequent re-authentication.

## Consequences

- New topics and sessions reuse already-cached secrets immediately and prompt providers only for newly needed ones.
- Sessions can opt into inheriting all currently cached daemon secrets (inherit_cache) and narrow per-rule resolution on demand.
- Resolved secrets stay in daemon RAM for up to 30 days across sleep/wake; a full OS reboot or explicit cache clear wipes them.
- Profiles can declare their own defaults (ttl_seconds, cache_ttl_seconds, command_scope, warm_on_start, extra_path, args_prefix, any_args) and extend or reload without losing cached secrets.
