+++
schema_version = 1
id = "01M9497V1EEFWMQ50W0GJQH6NX"
title = "Status-only runs discard output in the guardian"
date = "2026-12-05"
status = "accepted"
tags = ["security", "protocol"]
+++

## Decision

A run request may set status_only. The guardian then drains and discards stdout and stderr, and the service replies only with accepted and finished or error. It is a socket field with no CLI or MCP flag.

## Why

A coordinating tool must never hold command output in its own memory, and client-side discarding cannot promise that. Draining pipes, instead of using /dev/null, keeps command behaviour and exit codes the same as in other runs.

## Consequences

- Secrets in any encoding stay out of the caller through output; the exit code is still visible.
- Output of such a run cannot be recovered for debugging.
- Services without the field reject the request and run nothing.
