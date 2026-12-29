# duel

> Parallel coding-agent A/B arena — pit two AI coding agents head-to-head on your real repo in isolated git worktrees and merge the winner.

## Overview

Instead of trusting synthetic benchmarks, `duel` runs the exact same prompt across two coding agents or models simultaneously inside isolated temporary `git worktree`s, runs your project's test suite on both, and opens a side-by-side TUI comparing test pass/fail, diff size, files touched, and elapsed time — then lets you press `1` or `2` to apply the winner and cleanly tear down both sandboxes.

*Project initialization in progress. See `SPEC.md` on the `develop` / `feat/mvp-core` branches for the full architecture specification.*

## License

MIT — see [LICENSE](LICENSE).
