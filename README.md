# duel

[![CI](https://github.com/hatimbenayad/duel/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/hatimbenayad/duel/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/hatimbenayad/duel?color=2563eb)](https://github.com/hatimbenayad/duel/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)

> Parallel coding-agent A/B arena — pit two AI coding agents head-to-head on your real repo in isolated git worktrees and merge the winner.

![duel blind A/B coding-agent worktree arena TUI](docs/demo.png)

Instead of trusting synthetic benchmarks, `duel` runs the exact same prompt across two coding agents or models simultaneously inside isolated temporary `git worktree`s branched off `HEAD`, automatically runs your project's test suite on both, and opens a side-by-side TUI comparing test pass/fail, diff size, files touched, and elapsed time — then lets you press `1` or `2` to cleanly apply the winner and tear down both sandboxes.

## Features

- **100% Local-First & Harness-Agnostic:** Pure Rust single binary with zero cloud accounts or paid APIs. Works with `claude`, `codex`, `opencode`, `aider`, or any custom command template (`"my-agent -p {prompt}"`).
- **Zero Repo Pollution:** Both contenders execute in detached temporary `git worktree`s under `<git-common-dir>/duel/runs/<run-id>/`. Your main working tree is never touched until you confirm a winner, and `git apply --check` prevents force-overwriting on conflicts.
- **Automatic `.env` Hydration & Non-Colliding Ports:** Automatically copies gitignored `.env*` files into both worktrees, allocates two disjoint TCP-verified free port slots (e.g., `PORT=3001` vs `PORT=3002`), rewrites `localhost:<port>` / `127.0.0.1:<port>` URLs selectively (leaving Postgres `5432` & secrets untouched), injects `PORT` / `DUEL_PORT_OFFSET` / `DUEL_PREVIEW_URL` into both agent and test processes, and optionally symlinks `node_modules` / `.venv` — so parallel web apps & E2E tests never collide.
- **Automated Verification:** Runs `--test "<cmd>"`, `.duel.toml`'s `test_command`, or auto-detects `cargo test`, `npm test`, `pytest`, and `go test ./...` inside each worktree.
- **Blind Mode (`--blind`):** Randomly assigns the two contenders to `Contender A` / `Contender B` and masks their identities until after you choose a winner, eliminating brand bias.
- **Minimalist Side-by-Side TUI:** High-contrast dark monochrome + subtle blue/gold `ratatui` interface (fully respecting `NO_COLOR`) with independent or synchronized diff scrolling, test/agent log switching, and a merge confirmation modal.
- **Local Win-Rate Leaderboard:** Tracks wins, losses, test pass rate, average diff size, and average duration in `<git-common-dir>/duel/history.jsonl`.

## Installation

### Install Prebuilt Binary (No Rust Toolchain Needed)

**macOS (Apple Silicon):**
```sh
curl -fsSL https://github.com/hatimbenayad/duel/releases/latest/download/duel-v0.1.1-aarch64-apple-darwin.tar.gz | tar -xz
sudo mv duel /usr/local/bin/duel
```

**Linux (x86_64):**
```sh
curl -fsSL https://github.com/hatimbenayad/duel/releases/latest/download/duel-v0.1.1-x86_64-unknown-linux-gnu.tar.gz | tar -xz
sudo mv duel /usr/local/bin/duel
```

**Windows (PowerShell x64):**
```powershell
irm https://github.com/hatimbenayad/duel/releases/latest/download/duel-v0.1.1-x86_64-pc-windows-msvc.zip -OutFile duel.zip
Expand-Archive duel.zip -DestinationPath "$env:LOCALAPPDATA\duel" -Force
```


```bash
cargo install --path .
```

Or build the release binary directly:

```bash
cargo build --release
```

## Quick Start

```bash
# 1. Generate a starter .duel.toml in your project root
duel init

# 2. Pit two agents head-to-head on a real task
duel run "Add exponential backoff retry logic to the HTTP client" -a claude -b codex

# 3. Eliminate brand bias with blind evaluation
duel run "Fix the race condition in session refresh" -a claude -b opencode --blind

# 4. Run headlessly in CI or scripts
duel run "Refactor config parser" -a "claude -p {prompt}" -b "codex exec --full-auto {prompt}" --no-tui

# 5. View your local win-rate leaderboard
duel history
duel history --limit 20 --json

# 6. Clean up any leftover temporary worktrees
duel clean
```

## CLI Reference

### `duel run <prompt> [options]`

| Option | Description |
| --- | --- |
| `-a, --agent-a <spec>` | First contender (preset, `.duel.toml` agent key, or command template with `{prompt}`) |
| `-b, --agent-b <spec>` | Second contender |
| `-t, --test <cmd>` | Verification command run in both worktrees (auto-detected if omitted) |
| `--no-test` | Skip automated verification tests |
| `--timeout <secs>` | Per-agent execution timeout in seconds (default: `300`) |
| `--blind` | Mask contender identities (`Contender A` / `Contender B`) until after you decide |
| `--no-tui` | Print a Markdown/ANSI scorecard to `stdout` and exit |
| `--allow-dirty` | Allow running with uncommitted changes in the main working tree |

### `duel init [--force]`

Writes a commented `.duel.toml` to the repository root with auto-detected `test_command`, default contenders, `timeout_secs`, `copy_files`, and `[agents.<name>]` presets.

### `duel history [--limit <n>] [--json]`

Displays the local leaderboard (`Agent | Wins | Losses | Pass Rate | Avg Diff Lines | Avg Time`) from `<git-common-dir>/duel/history.jsonl`.

### `duel clean`

Removes leftover temporary worktrees under `<git-common-dir>/duel/runs/` and runs `git worktree prune`.

## Configuration (`.duel.toml`)

```toml
default_agent_a = "claude"
default_agent_b = "codex"
test_command = "cargo test"
timeout_secs = 300
copy_files = [".env.test"]

[agents.claude]
command = "claude -p {prompt} --dangerously-skip-permissions"

[agents.codex]
command = "codex exec --full-auto {prompt}"

[agents.opencode]
command = "opencode run {prompt}"

[agents.aider]
command = "aider --message {prompt} --yes-always --no-auto-commits"
```

Every spawned agent also receives `DUEL_PROMPT`, `DUEL_CONTENDER` (`a` or `b`), and `DUEL_WORKTREE` in its environment.

## TUI Keybindings

| Key | Action |
| --- | --- |
| `Tab` / `h` / `l` / `←` / `→` | Switch active pane |
| `j` / `k` / `↑` / `↓` | Scroll active pane (or both when sync is enabled) |
| `PgUp` / `PgDn` / `u` / `d` | Page scroll |
| `g` / `G` | Jump to top / bottom |
| `s` | Toggle synchronized scrolling |
| `w` | Toggle line wrapping |
| `[` / `]` | Horizontal scroll left / right (when unwrapped) |
| `t` | Toggle Diff vs. Test Output |
| `o` | Toggle Agent stdout/stderr log |
| `1` | Open apply confirmation modal for Contender A |
| `2` | Open apply confirmation modal for Contender B |
| `0` / `q` / `Esc` | Discard both and exit cleanly |

## Architecture & Development

See [SPEC.md](SPEC.md) for the full design specification.

This repository follows **GitFlow**:
- `main`: reserved strictly for tagged releases.
- `develop`: default integration branch.
- `feat/*`: feature branches cut from `develop`, using [Conventional Commits](https://www.conventionalcommits.org/).

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

## License

MIT — see [LICENSE](LICENSE).
