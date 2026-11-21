---
description: Split a large change into independent worktree lanes.
argument-hint: '[change]'
---

Split the requested change into independent lanes and run them in parallel.

1. Identify 2-30 pieces that can be changed without touching the same files.
2. Call `subagent` once with `tasks`. Each task is `{agent, task, owns, cwd}`.
3. `owns` is a repository-relative path or prefix the lane expects to change.
   Overlapping `owns` values produce a warning; adjust the split or accept the
   risk.
4. Use `worker` for writes and `explorer`/`reviewer` for read-only lanes.
5. Review the returned branches yourself. Nothing is merged automatically.

$ARGUMENTS
