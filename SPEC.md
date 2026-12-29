# `duel` — Architecture & Specification

## 1. Overview

`duel` is a local-first **Parallel Coding-Agent A/B Arena** CLI and TUI written in Rust. It executes the same prompt concurrently across two coding agents or models inside isolated temporary `git worktree`s branched off `HEAD`, automatically runs the repository's verification test suite on both contenders, and presents a side-by-side comparison TUI (or non-interactive scorecard) so the developer can pick a winner, cleanly apply its patch onto the main working tree, record the outcome locally, and tear down both sandboxes.

---

## 2. Non-Negotiable Principles

1. **100% Local-First & Harness-Agnostic**
   - Single native Rust binary with zero cloud dependencies, accounts, or proprietary APIs.
   - Works with any CLI coding agent (`claude`, `codex`, `opencode`, `aider`) or arbitrary custom command templates using `{prompt}` interpolation (plus `DUEL_PROMPT` environment injection).
2. **Zero Repo Pollution**
   - Both contenders run in detached temporary `git worktree`s under `<git-common-dir>/duel/runs/<run-id>/{contender-a,contender-b}`.
   - The main working tree is never mutated until the user explicitly chooses a winner (`1` or `2`) and confirms.
   - Teardown runs unconditionally on exit, winner apply, discard, error, or `Ctrl-C`.
3. **Automated Verification**
   - Runs a user-specified (`--test "<cmd>"`), config-specified (`test_command`), or auto-detected (`cargo test`, `npm test`, `pytest`, `go test ./...`) test command in each worktree after the agent finishes.
   - Captures exit code, pass/fail state, duration, and combined `stdout`/`stderr`. Skipped when `--no-test` is passed or no test command is configured/detected.
4. **Minimalist Aesthetic**
   - High-contrast dark monochrome + subtle blue/gold ANSI TUI.
   - Strictly honors the `NO_COLOR` environment variable (monochrome attributes only when set). Zero neon clutter.

---

## 3. CLI Contract (`src/cli.rs`)

Implemented with `clap` derive macros.

### 3.1 `duel run <prompt> [options]`

Runs two coding agents head-to-head on `<prompt>`.

| Flag / Arg | Type | Default | Description |
| --- | --- | --- | --- |
| `<prompt>` | `String` | required | Task prompt passed to both contenders. |
| `-a, --agent-a <spec>` | `Option<String>` | `.duel.toml` `default_agent_a` | First contender: preset name, `.duel.toml` agent key, or custom command template (`"claude -p {prompt}"`). |
| `-b, --agent-b <spec>` | `Option<String>` | `.duel.toml` `default_agent_b` | Second contender (same resolution rules). |
| `-t, --test <cmd>` | `Option<String>` | `.duel.toml` or auto-detected | Verification command run in both worktrees. |
| `--no-test` | `bool` | `false` | Skip automated verification (conflicts with `--test`). |
| `--timeout <secs>` | `Option<u64>` | `.duel.toml` or `300` | Per-agent execution timeout in seconds. |
| `--blind` | `bool` | `false` | Randomly assigns contenders to `Contender A` / `Contender B` and masks their names during execution and TUI review until after a decision is made. |
| `--no-tui` | `bool` | `false` | Prints a Markdown/ANSI comparison scorecard to `stdout`, records metrics, cleans up worktrees, and exits without launching the TUI. |
| `--allow-dirty` | `bool` | `false` | Permits running when the main working tree has uncommitted changes (emits a warning; worktrees still branch from `HEAD`). |

### 3.2 `duel init [--force]`

Generates a clean, commented `.duel.toml` in the repository root with:
- Default contenders (`default_agent_a`, `default_agent_b`)
- Auto-detected `test_command` (commented or populated)
- Default `timeout_secs`
- Example `copy_files` list (e.g., `.env.test`)
- `[agents.<name>]` table entries for common presets

Refuses to overwrite an existing `.duel.toml` unless `--force` is specified.

### 3.3 `duel history [--limit <n>] [--json]`

Reads `<git-common-dir>/duel/history.jsonl` and displays a win-rate leaderboard:

```text
Agent | Wins | Losses | Pass Rate | Avg Diff Lines | Avg Time
```

- `--limit <n>`: Restricts aggregation to the most recent `n` duel entries.
- `--json`: Outputs structured JSON (`total_duels`, `leaderboard`, `recent_runs`) to `stdout`.

### 3.4 `duel clean`

Removes all leftover temporary worktrees under `<git-common-dir>/duel/runs/`, deletes empty run directories, and runs `git worktree prune`.

---

## 4. Configuration & Agent Resolution (`src/config.rs`)

Configuration is loaded from `<repo-root>/.duel.toml` if present.

```toml
default_agent_a = "claude"
default_agent_b = "codex"
test_command = "cargo test"
timeout_secs = 300
copy_files = [".env.test"]

[agents.claude]
command = "claude -p {prompt} --dangerously-skip-permissions"
```

### 4.1 Resolution Precedence
1. User-defined `[agents.<spec>]` entry in `.duel.toml`.
2. Built-in preset:
   - `claude`: `claude -p {prompt} --dangerously-skip-permissions`
   - `codex`: `codex exec --full-auto {prompt}`
   - `opencode`: `opencode run {prompt}`
   - `aider`: `aider --message {prompt} --yes-always --no-auto-commits`
3. Literal custom command template (e.g., `"my-agent --task {prompt}"`).

Every spawned agent also receives environment variables:
- `DUEL_PROMPT`: raw prompt text
- `DUEL_CONTENDER`: `"a"` or `"b"`
- `DUEL_WORKTREE`: absolute path to the contender's isolated worktree

### 4.2 Test Auto-Detection Order
When neither `--test`, `--no-test`, nor `.duel.toml`'s `test_command` is set:
1. `Cargo.toml` -> `cargo test`
2. `package.json` (with non-placeholder `scripts.test`) -> `npm test`
3. `pyproject.toml`, `pytest.ini`, `setup.py`, or `requirements.txt` -> `pytest`
4. `go.mod` -> `go test ./...`

---

## 5. Git Sandbox & Patch Pipeline (`src/git.rs`)

1. **Preflight**
   - Resolve `repo_root` (`git rev-parse --show-toplevel`), `git_common_dir` (`git rev-parse --git-common-dir`), and `base_commit` (`git rev-parse HEAD`).
   - Check `git status --porcelain`. If dirty and `--allow-dirty` is not set, fail fast with actionable guidance.
2. **Worktree Setup**
   - Create `<git-common-dir>/duel/runs/<run-id>/contender-a` and `contender-b` via `git worktree add --detach <path> <base_commit>`.
   - Copy relative files listed in `copy_files` from `repo_root` into each worktree (rejecting path traversal outside `repo_root`).
3. **Diff Capture**
   - Inside each worktree:
     1. Run `git add -N .` so untracked non-ignored files are included in diffs.
     2. Run `git diff --numstat --no-color <base_commit>` to calculate exact files touched, `+insertions`, and `-deletions` (capturing both uncommitted edits and any commits an agent created inside the worktree).
     3. Run `git diff --no-color <base_commit>` for display in the TUI/scorecard.
     4. Run `git diff --binary --no-color <base_commit>` as raw bytes for exact patch application.
4. **Winner Application**
   - Validate cleanly with `git apply --check` in `repo_root` (never force-overwriting).
   - If valid, apply via `git apply`.
   - If conflict occurs, do not mutate `repo_root`, persist the raw patch to `<git-common-dir>/duel/failed-<run-id>.patch`, and report the error.
5. **Teardown**
   - Run `git worktree remove --force <path>` for both worktrees, delete the `<run-id>` directory, and run `git worktree prune`.

---

## 6. Concurrent Execution Engine (`src/runner.rs`)

- Runs both contenders concurrently on a `tokio` runtime.
- Streams real-time status updates (`Running...`, phase, elapsed timer, sanitized last output line) to `stderr` while contenders execute.
- Enforces `--timeout` per contender via `tokio::time::timeout` and terminates timed-out child processes cleanly (`kill_on_drop(true)` + explicit `kill()`).
- Captures `Ctrl-C` during execution to terminate child processes and guarantee worktree cleanup before exit.
- After each agent exits (and did not time out), executes the verification command inside that contender's worktree, capturing exit code, duration, and combined output.

---

## 7. Interactive Side-by-Side TUI (`src/tui.rs`)

Built with `ratatui` and `crossterm`.

### 7.1 Layout
- **Header Bar:** App title, prompt excerpt, optional `[BLIND]` indicator, active view mode (`DIFF` / `TESTS` / `AGENT LOG`), sync-scroll indicator.
- **Top Scorecard (2 columns):** Side-by-side summary cards for Contender A (subtle blue accent) and Contender B (subtle gold accent):
  - Display name (masked in `--blind` mode until post-decision reveal)
  - Verification badge (`PASS`, `FAIL`, `SKIP`, `TIMEOUT`)
  - Diff stats (`+insertions / -deletions`, files touched)
  - Elapsed duration (total + agent/test breakdown)
- **Split Diff / Output View (50% / 50%):**
  - Left pane: Contender A unified diff (or test output / agent logs)
  - Right pane: Contender B unified diff (or test output / agent logs)
- **Merge Confirmation Modal:** Centered overlay triggered on `1` or `2` listing changed files and diff stats before applying the patch.
- **Footer Help Bar:** Concise keybinding legend.

### 7.2 Keybindings
| Key | Action |
| --- | --- |
| `Tab` / `Left` / `Right` / `h` / `l` | Switch active pane (A <-> B) |
| `Up` / `Down` / `j` / `k` | Scroll active pane (or both when sync-scroll is on) |
| `PgUp` / `PgDn` / `u` / `d` | Page scroll |
| `g` / `G` | Jump to top / bottom |
| `s` | Toggle synchronized scrolling |
| `w` | Toggle line wrapping in split panes |
| `[` / `]` | Scroll horizontally left / right when unwrapped |
| `t` | Toggle Diff vs. Test Output view |
| `o` | Toggle Agent stdout/stderr log view |
| `1` | Open merge confirmation modal for Contender A |
| `2` | Open merge confirmation modal for Contender B |
| `0` / `q` / `Esc` | Discard both and exit cleanly (or cancel modal) |
| `Enter` / `y` (in modal) | Confirm and apply selected contender's patch |

---

## 8. History Storage (`src/history.rs`)

- Append-only JSON Lines file at `<git-common-dir>/duel/history.jsonl`.
- Each record stores `run_id`, UTC RFC3339 `timestamp`, `prompt`, `base_commit`, `blind`, `test_command`, per-contender metrics (`name`, `command`, `agent_exit_code`, `timed_out`, `test_passed`, `files_changed`, `insertions`, `deletions`, `agent_duration_ms`, `test_duration_ms`, `total_duration_ms`), and `winner` (`"a"`, `"b"`, or `null`).
- Always records the real agent names in `history.jsonl` even when `--blind` was active, so leaderboard statistics remain accurate.

---

## 9. Module Layout

```text
src/
├── main.rs         # CLI entry, command dispatch, non-TUI scorecard, reveal & teardown orchestration
├── cli.rs          # clap derive CLI definitions
├── config.rs       # .duel.toml schema, built-in agent presets, command template resolution, test auto-detector
├── git.rs          # git preflight, worktree create/remove/prune, diff capture, safe patch apply
├── runner.rs       # tokio parallel agent & test execution, live progress streaming, timeout & Ctrl-C handling
├── history.rs      # history.jsonl recorder & win-rate leaderboard aggregator
└── tui.rs          # ratatui side-by-side scorecard, diff/log viewer, merge confirmation modal
```
