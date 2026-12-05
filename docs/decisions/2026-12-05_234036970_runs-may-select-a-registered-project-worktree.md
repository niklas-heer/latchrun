+++
schema_version = 1
id = "01M9499F7A6CXPT0TKJ3DF6ZMD"
title = "Runs may select a registered project worktree"
date = "2026-12-05"
status = "accepted"
tags = ["security", "sandbox", "protocol"]
+++

## Decision

A run request may name a working_dir if the profile lists allowed_worktree_roots. Latchrun admits it only strictly inside a root, sharing the project's Git common directory and recorded by that repository as a worktree. It checks again before execution. In the sandbox the worktree and common directory are read-only unless write_paths grant more; protected project paths also apply to the worktree.

## Why

Coordinators create a fresh worktree per attempt, so a profile per path would break unattended work. A matching common directory alone can be forged with a hand-written .git file. Copying write grants into the worktree would let a symlink there widen them.

## Consequences

- One session serves any number of worktrees of one repository.
- Admitted worktree contents are trusted input to approved commands.
- Same-user processes can still race the final check.
- Sandboxed writes in worktrees need explicit grants that cover all worktrees below them.
- Worktree selection requires Git 2.31 or newer at a fixed path.
