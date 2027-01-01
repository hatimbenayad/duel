use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::watch;

use crate::config::{prepare_agent_command, PreparedCommand, ResolvedAgent};
use crate::git::{capture_diff, DiffSummary, WorktreePair};
use crate::ports::PortAllocation;

const MAX_CAPTURED_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContenderSlot {
    A,
    B,
}

impl ContenderSlot {
    pub fn index(self) -> usize {
        match self {
            Self::A => 0,
            Self::B => 1,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
        }
    }

    pub fn blind_label(self) -> &'static str {
        match self {
            Self::A => "Contender A",
            Self::B => "Contender B",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestStatus {
    Passed,
    Failed,
    Skipped,
    TimedOut,
}

impl TestStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Passed => "PASS",
            Self::Failed => "FAIL",
            Self::Skipped => "SKIP",
            Self::TimedOut => "TIMEOUT",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ContenderResult {
    pub agent_name: String,
    pub display_name: String,
    pub command_template: String,
    pub agent_exit_code: Option<i32>,
    pub agent_timed_out: bool,
    pub agent_error: Option<String>,
    pub agent_output: String,
    pub agent_duration: Duration,
    pub test_status: TestStatus,
    pub test_exit_code: Option<i32>,
    pub test_output: String,
    pub test_duration: Duration,
    pub total_duration: Duration,
    pub diff: DiffSummary,
}

#[derive(Debug, Clone)]
pub struct DuelOutcome {
    pub run_id: String,
    pub prompt: String,
    pub base_commit: String,
    pub blind: bool,
    pub test_command: Option<String>,
    pub contender_a: ContenderResult,
    pub contender_b: ContenderResult,
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub run_id: String,
    pub prompt: String,
    pub base_commit: String,
    pub agent_a: ResolvedAgent,
    pub agent_b: ResolvedAgent,
    pub test_command: Option<String>,
    pub timeout_secs: u64,
    pub blind: bool,
    pub no_color: bool,
    pub show_progress: bool,
}

#[derive(Debug)]
pub enum ExecutionStatus {
    Completed(Box<DuelOutcome>),
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContenderPhase {
    RunningAgent,
    RunningTests,
    CapturingDiff,
    Done,
}

impl ContenderPhase {
    fn label(self) -> &'static str {
        match self {
            Self::RunningAgent => "Running...",
            Self::RunningTests => "Testing...",
            Self::CapturingDiff => "Diffing...",
            Self::Done => "Finished",
        }
    }
}

#[derive(Debug, Clone)]
struct ContenderProgress {
    display_name: String,
    phase: ContenderPhase,
    started_at: Instant,
    finished_at: Option<Instant>,
    last_line: String,
    badge: Option<String>,
}

impl ContenderProgress {
    fn new(display_name: String) -> Self {
        Self {
            display_name,
            phase: ContenderPhase::RunningAgent,
            started_at: Instant::now(),
            finished_at: None,
            last_line: String::new(),
            badge: None,
        }
    }

    fn elapsed(&self) -> Duration {
        match self.finished_at {
            Some(end) => end.saturating_duration_since(self.started_at),
            None => self.started_at.elapsed(),
        }
    }
}

pub async fn execute_duel(opts: RunOptions, worktrees: &WorktreePair) -> Result<ExecutionStatus> {
    let display_a = if opts.blind {
        ContenderSlot::A.blind_label().to_string()
    } else {
        opts.agent_a.name.clone()
    };
    let display_b = if opts.blind {
        ContenderSlot::B.blind_label().to_string()
    } else {
        opts.agent_b.name.clone()
    };

    let progress = Arc::new(Mutex::new([
        ContenderProgress::new(display_a.clone()),
        ContenderProgress::new(display_b.clone()),
    ]));

    let (stop_tx, stop_rx) = watch::channel(false);
    let progress_task = if opts.show_progress {
        let p = Arc::clone(&progress);
        let no_color = opts.no_color;
        Some(tokio::spawn(async move {
            render_progress_loop(p, no_color, stop_rx).await;
        }))
    } else {
        None
    };

    let mut handle_a = tokio::spawn(run_single_contender(
        ContenderSlot::A,
        opts.agent_a.clone(),
        display_a,
        opts.prompt.clone(),
        worktrees.worktree_a.clone(),
        worktrees.ports_a.clone(),
        opts.base_commit.clone(),
        opts.test_command.clone(),
        Duration::from_secs(opts.timeout_secs),
        Arc::clone(&progress),
    ));

    let mut handle_b = tokio::spawn(run_single_contender(
        ContenderSlot::B,
        opts.agent_b.clone(),
        display_b,
        opts.prompt.clone(),
        worktrees.worktree_b.clone(),
        worktrees.ports_b.clone(),
        opts.base_commit.clone(),
        opts.test_command.clone(),
        Duration::from_secs(opts.timeout_secs),
        Arc::clone(&progress),
    ));

    let joined = tokio::select! {
        res = async { tokio::join!(&mut handle_a, &mut handle_b) } => Some(res),
        _ = tokio::signal::ctrl_c() => {
            handle_a.abort();
            handle_b.abort();
            None
        }
    };

    let _ = stop_tx.send(true);
    if let Some(pt) = progress_task {
        let _ = pt.await;
    }

    let Some((res_a, res_b)) = joined else {
        return Ok(ExecutionStatus::Interrupted);
    };

    let contender_a = res_a.context("contender A task panicked")??;
    let contender_b = res_b.context("contender B task panicked")??;

    Ok(ExecutionStatus::Completed(Box::new(DuelOutcome {
        run_id: opts.run_id,
        prompt: opts.prompt,
        base_commit: opts.base_commit,
        blind: opts.blind,
        test_command: opts.test_command,
        contender_a,
        contender_b,
    })))
}

#[allow(clippy::too_many_arguments)]
async fn run_single_contender(
    slot: ContenderSlot,
    agent: ResolvedAgent,
    display_name: String,
    prompt: String,
    worktree: PathBuf,
    ports: PortAllocation,
    base_commit: String,
    test_command: Option<String>,
    timeout: Duration,
    progress: Arc<Mutex<[ContenderProgress; 2]>>,
) -> Result<ContenderResult> {
    let overall_start = Instant::now();
    let idx = slot.index();

    // 1. Run coding agent
    let agent_start = Instant::now();
    let prepared = prepare_agent_command(&agent.command_template, &prompt);

    let (agent_exit_code, agent_timed_out, agent_error, agent_output) = match prepared {
        Ok(cmd_spec) => {
            let mut cmd = build_agent_tokio_command(&cmd_spec);
            cmd.current_dir(&worktree)
                .env("DUEL_PROMPT", &prompt)
                .env("DUEL_CONTENDER", slot.as_str())
                .env("DUEL_WORKTREE", &worktree)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            inject_port_env(&mut cmd, &ports);

            match run_streaming_command(cmd, timeout, Some((&progress, idx))).await {
                Ok(out) => (out.exit_code, out.timed_out, None, out.output),
                Err(err) => {
                    let msg = format!("{err:#}");
                    update_last_line(&progress, idx, &msg);
                    (None, false, Some(msg.clone()), msg)
                }
            }
        }
        Err(err) => {
            let msg = format!("{err:#}");
            update_last_line(&progress, idx, &msg);
            (None, false, Some(msg.clone()), msg)
        }
    };
    let agent_duration = agent_start.elapsed();

    // 2. Run verification test suite (if enabled and agent did not time out / fail to spawn)
    let test_start = Instant::now();
    let (test_status, test_exit_code, test_output) = if agent_timed_out {
        (
            TestStatus::TimedOut,
            None,
            format!(
                "Agent timed out after {}s; verification tests skipped.",
                timeout.as_secs()
            ),
        )
    } else if agent_error.is_some() {
        (
            TestStatus::Skipped,
            None,
            "Agent command failed to start; verification tests skipped.".to_string(),
        )
    } else if let Some(ref test_cmd) = test_command {
        set_phase(&progress, idx, ContenderPhase::RunningTests);
        update_last_line(&progress, idx, &format!("$ {test_cmd}"));

        let mut cmd = build_shell_command(test_cmd);
        cmd.current_dir(&worktree)
            .env("DUEL_CONTENDER", slot.as_str())
            .env("DUEL_WORKTREE", &worktree)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        inject_port_env(&mut cmd, &ports);

        match run_streaming_command(cmd, timeout, Some((&progress, idx))).await {
            Ok(out) if out.timed_out => (TestStatus::TimedOut, None, out.output),
            Ok(out) if out.exit_code == Some(0) => (TestStatus::Passed, out.exit_code, out.output),
            Ok(out) => (TestStatus::Failed, out.exit_code, out.output),
            Err(err) => (
                TestStatus::Failed,
                None,
                format!("Failed to start test command '{test_cmd}': {err:#}"),
            ),
        }
    } else {
        (
            TestStatus::Skipped,
            None,
            "Verification tests skipped.".to_string(),
        )
    };
    let test_duration = test_start.elapsed();

    // 3. Capture diff inside isolated worktree (including untracked files via git add -N .)
    set_phase(&progress, idx, ContenderPhase::CapturingDiff);
    let wt_for_diff = worktree.clone();
    let base_for_diff = base_commit.clone();
    let diff = tokio::task::spawn_blocking(move || capture_diff(&wt_for_diff, &base_for_diff))
        .await
        .context("diff capture task panicked")??;

    let total_duration = overall_start.elapsed();

    // Mark finished in progress tracker
    let badge = if agent_timed_out {
        "TIMEOUT".to_string()
    } else if agent_error.is_some() {
        "ERR".to_string()
    } else {
        test_status.label().to_string()
    };
    {
        if let Ok(mut guard) = progress.lock() {
            let p = &mut guard[idx];
            p.phase = ContenderPhase::Done;
            p.finished_at = Some(Instant::now());
            p.badge = Some(badge);
            p.last_line = format!(
                "+{} -{} across {} file{}",
                diff.insertions,
                diff.deletions,
                diff.files_changed,
                if diff.files_changed == 1 { "" } else { "s" }
            );
        }
    }

    Ok(ContenderResult {
        agent_name: agent.name,
        display_name,
        command_template: agent.command_template,
        agent_exit_code,
        agent_timed_out,
        agent_error,
        agent_output,
        agent_duration,
        test_status,
        test_exit_code,
        test_output,
        test_duration,
        total_duration,
        diff,
    })
}

struct CommandOutcome {
    exit_code: Option<i32>,
    timed_out: bool,
    output: String,
}

async fn run_streaming_command(
    mut cmd: Command,
    timeout: Duration,
    progress_target: Option<(&Arc<Mutex<[ContenderProgress; 2]>>, usize)>,
) -> Result<CommandOutcome> {
    let mut child = cmd.spawn().context("failed to spawn command")?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let output_buf = Arc::new(Mutex::new(String::new()));

    let out_task = stdout.map(|stream| {
        let buf = Arc::clone(&output_buf);
        let prog = progress_target.map(|(p, idx)| (Arc::clone(p), idx));
        tokio::spawn(async move {
            drain_stream(stream, buf, prog).await;
        })
    });

    let err_task = stderr.map(|stream| {
        let buf = Arc::clone(&output_buf);
        let prog = progress_target.map(|(p, idx)| (Arc::clone(p), idx));
        tokio::spawn(async move {
            drain_stream(stream, buf, prog).await;
        })
    });

    let (exit_code, timed_out) = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => (status.code(), false),
        Ok(Err(err)) => {
            return Err(err).context("failed while waiting for child process");
        }
        Err(_) => {
            kill_process_tree(&mut child).await;
            (None, true)
        }
    };

    // Drain reader tasks with a short cap so orphaned grandchildren cannot hang duel.
    let drain_cap = Duration::from_millis(750);
    if let Some(t) = out_task {
        let _ = tokio::time::timeout(drain_cap, t).await;
    }
    if let Some(t) = err_task {
        let _ = tokio::time::timeout(drain_cap, t).await;
    }

    let output = output_buf.lock().map(|g| g.clone()).unwrap_or_default();

    Ok(CommandOutcome {
        exit_code,
        timed_out,
        output,
    })
}

async fn drain_stream<R>(
    stream: R,
    buf: Arc<Mutex<String>>,
    progress: Option<(Arc<Mutex<[ContenderProgress; 2]>>, usize)>,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut reader = BufReader::new(stream);
    let mut raw_line = Vec::new();

    loop {
        raw_line.clear();
        match reader.read_until(b'\n', &mut raw_line).await {
            Ok(0) => break,
            Ok(_) => {
                let text = String::from_utf8_lossy(&raw_line);
                let cleaned = strip_ansi(&text);
                if let Ok(mut guard) = buf.lock() {
                    if guard.len() < MAX_CAPTURED_OUTPUT_BYTES {
                        let remaining = MAX_CAPTURED_OUTPUT_BYTES - guard.len();
                        if cleaned.len() <= remaining {
                            guard.push_str(&cleaned);
                        } else {
                            let safe_end = floor_char_boundary(&cleaned, remaining);
                            guard.push_str(&cleaned[..safe_end]);
                            guard.push_str("\n... [output truncated at 4 MiB] ...\n");
                        }
                    }
                }
                if let Some((ref prog, idx)) = progress {
                    let display_line = cleaned
                        .split('\r')
                        .rev()
                        .map(str::trim)
                        .find(|s| !s.is_empty());
                    if let Some(line) = display_line {
                        update_last_line(prog, idx, line);
                    }
                }
            }
            Err(_) => break,
        }
    }
}

async fn kill_process_tree(child: &mut Child) {
    #[cfg(windows)]
    {
        if let Some(pid) = child.id() {
            let _ = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
    }
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
}

fn inject_port_env(cmd: &mut Command, alloc: &PortAllocation) {
    if alloc.port_offset > 0 {
        cmd.env("DUEL_PORT_OFFSET", alloc.port_offset.to_string());
        cmd.env("DUEL_SLOT", alloc.slot.to_string());
    }
    if let Some(url) = alloc.preview_url() {
        cmd.env("DUEL_PREVIEW_URL", url);
    }
    for (key, port) in &alloc.ports {
        cmd.env(key, port.to_string());
    }
}

fn build_agent_tokio_command(spec: &PreparedCommand) -> Command {
    match spec {
        PreparedCommand::Direct { program, args } => {
            let mut cmd = Command::new(program);
            cmd.args(args);
            cmd
        }
        PreparedCommand::Shell { script } => build_shell_command(script),
    }
}

fn build_shell_command(script: &str) -> Command {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd");
        // `/S` causes cmd.exe to strip only the single outermost pair of quotes,
        // preserving all inner quotes verbatim without CRT `\"` escaping.
        cmd.raw_arg("/S")
            .raw_arg("/C")
            .raw_arg(format!("\"{script}\""));
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }
}

fn set_phase(progress: &Arc<Mutex<[ContenderProgress; 2]>>, idx: usize, phase: ContenderPhase) {
    if let Ok(mut guard) = progress.lock() {
        guard[idx].phase = phase;
    }
}

fn update_last_line(progress: &Arc<Mutex<[ContenderProgress; 2]>>, idx: usize, line: &str) {
    if let Ok(mut guard) = progress.lock() {
        guard[idx].last_line = sanitize_single_line(line, 120);
    }
}

async fn render_progress_loop(
    progress: Arc<Mutex<[ContenderProgress; 2]>>,
    no_color: bool,
    mut stop_rx: watch::Receiver<bool>,
) {
    let is_tty = std::io::stderr().is_terminal()
        && std::env::var("TERM")
            .map(|t| !t.eq_ignore_ascii_case("dumb"))
            .unwrap_or(true);

    if !is_tty {
        // Non-TTY: emit clean milestone lines only on finish.
        let _ = stop_rx.changed().await;
        if let Ok(guard) = progress.lock() {
            let mut stderr = std::io::stderr();
            for (i, p) in guard.iter().enumerate() {
                let slot = if i == 0 { "A" } else { "B" };
                let badge = p.badge.as_deref().unwrap_or(p.phase.label());
                let _ = writeln!(
                    stderr,
                    "[duel] [{slot}] {} — {} ({:.1}s) {}",
                    p.display_name,
                    badge,
                    p.elapsed().as_secs_f64(),
                    p.last_line
                );
            }
        }
        return;
    }

    let mut rendered_once = false;
    let mut interval = tokio::time::interval(Duration::from_millis(100));

    loop {
        tokio::select! {
            _ = interval.tick() => {
                draw_tty_progress(&progress, no_color, rendered_once);
                rendered_once = true;
            }
            _ = stop_rx.changed() => {
                draw_tty_progress(&progress, no_color, rendered_once);
                let _ = writeln!(std::io::stderr());
                break;
            }
        }
    }
}

fn draw_tty_progress(progress: &Arc<Mutex<[ContenderProgress; 2]>>, no_color: bool, move_up: bool) {
    let snapshot = match progress.lock() {
        Ok(g) => g.clone(),
        Err(_) => return,
    };

    let (blue, gold, green, red, dim, bold, reset) = if no_color {
        ("", "", "", "", "", "", "")
    } else {
        (
            "\x1b[34m", "\x1b[33m", "\x1b[32m", "\x1b[31m", "\x1b[2m", "\x1b[1m", "\x1b[0m",
        )
    };

    let term_width = crossterm::terminal::size()
        .map(|(w, _)| w as usize)
        .unwrap_or(100)
        .max(40);

    let mut stderr = std::io::stderr();
    if move_up {
        let _ = write!(stderr, "\x1b[2A");
    }

    for (i, p) in snapshot.iter().enumerate() {
        let slot_color = if i == 0 { blue } else { gold };
        let slot_tag = if i == 0 { "A" } else { "B" };
        let elapsed = format_duration_short(p.elapsed());
        let name = truncate_chars(&p.display_name, 22);

        let (status_color, status_text) = match p.badge.as_deref() {
            Some("PASS") => (green, "PASS      "),
            Some("FAIL") => (red, "FAIL      "),
            Some("TIMEOUT") => (red, "TIMEOUT   "),
            Some("ERR") => (red, "ERROR     "),
            Some("SKIP") => (dim, "SKIP      "),
            _ => (
                bold,
                match p.phase {
                    ContenderPhase::RunningAgent => "Running...",
                    ContenderPhase::RunningTests => "Testing...",
                    ContenderPhase::CapturingDiff => "Diffing...",
                    ContenderPhase::Done => "Done      ",
                },
            ),
        };

        let prefix_len = 4 + 22 + 2 + 10 + 2 + elapsed.len() + 3;
        let max_log = term_width.saturating_sub(prefix_len);
        let log_snippet = truncate_chars(&p.last_line, max_log);

        let _ = write!(
            stderr,
            "\r\x1b[2K{slot_color}{bold}[{slot_tag}]{reset} {name:<22}  {status_color}{status_text}{reset}  {dim}{elapsed}{reset}  {dim}{log_snippet}{reset}\n"
        );
    }
    let _ = stderr.flush();
}

pub fn format_duration_short(d: Duration) -> String {
    let secs = d.as_secs_f64();
    if secs < 60.0 {
        format!("{secs:>5.1}s")
    } else {
        let mins = (secs as u64) / 60;
        let rem = secs - (mins * 60) as f64;
        format!("{mins}m{:04.1}s", rem)
    }
}

/// Strips ANSI CSI and OSC escape sequences from terminal output so agent logs
/// render cleanly in the live status bar and TUI panes.
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    // CSI sequence ends with a byte in 0x40..=0x7E
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    // OSC sequence ends with BEL (\x07) or ST (\x1b\\)
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else {
            out.push(c);
        }
    }

    out
}

fn sanitize_single_line(input: &str, max_chars: usize) -> String {
    let cleaned: String = input
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    truncate_chars(cleaned.trim(), max_chars)
}

pub fn truncate_chars(input: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = input.chars().count();
    if count <= max_chars {
        input.to_string()
    } else if max_chars <= 1 {
        "…".to_string()
    } else {
        let mut s: String = input.chars().take(max_chars - 1).collect();
        s.push('…');
        s
    }
}

fn floor_char_boundary(s: &str, mut index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    while index > 0 && !s.is_char_boundary(index) {
        index -= 1;
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{cleanup_worktrees, create_worktrees, discover_repo};
    use std::fs;
    use std::process::Command as StdCommand;
    use tempfile::TempDir;

    fn init_repo() -> TempDir {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path();
        StdCommand::new("git")
            .current_dir(p)
            .args(["init", "-b", "main"])
            .status()
            .unwrap();
        StdCommand::new("git")
            .current_dir(p)
            .args(["config", "user.name", "Duel Test"])
            .status()
            .unwrap();
        StdCommand::new("git")
            .current_dir(p)
            .args(["config", "user.email", "test@example.com"])
            .status()
            .unwrap();
        fs::write(p.join("README.md"), "# Test\n").unwrap();
        StdCommand::new("git")
            .current_dir(p)
            .args(["add", "."])
            .status()
            .unwrap();
        StdCommand::new("git")
            .current_dir(p)
            .args(["commit", "-m", "init"])
            .status()
            .unwrap();
        tmp
    }

    #[test]
    fn strips_ansi_csi_and_osc_sequences() {
        let raw = "\x1b[32mPASS\x1b[0m \x1b]0;window title\x07hello\x1b[1;34m world\x1b[0m";
        assert_eq!(strip_ansi(raw), "PASS hello world");
    }

    #[tokio::test]
    async fn executes_two_contenders_in_parallel_and_scores_tests() {
        let tmp = init_repo();
        let repo = discover_repo(tmp.path()).unwrap();
        let (worktrees, _) = create_worktrees(&repo, "runner-test-01", &[]).unwrap();

        #[cfg(windows)]
        let (cmd_a, cmd_b, test_cmd) = (
            "echo pass_a > result.txt",
            "echo fail_b > result.txt",
            "findstr /C:\"pass_a\" result.txt",
        );
        #[cfg(not(windows))]
        let (cmd_a, cmd_b, test_cmd) = (
            "printf 'pass_a\\n' > result.txt",
            "printf 'fail_b\\n' > result.txt",
            "grep -q pass_a result.txt",
        );

        let opts = RunOptions {
            run_id: "runner-test-01".to_string(),
            prompt: "create result.txt".to_string(),
            base_commit: repo.base_commit.clone(),
            agent_a: ResolvedAgent {
                name: "mock-a".to_string(),
                command_template: cmd_a.to_string(),
            },
            agent_b: ResolvedAgent {
                name: "mock-b".to_string(),
                command_template: cmd_b.to_string(),
            },
            test_command: Some(test_cmd.to_string()),
            timeout_secs: 30,
            blind: true,
            no_color: true,
            show_progress: false,
        };

        let status = execute_duel(opts, &worktrees).await.unwrap();
        let outcome = match status {
            ExecutionStatus::Completed(o) => o,
            ExecutionStatus::Interrupted => panic!("unexpected interrupt"),
        };

        assert_eq!(outcome.contender_a.display_name, "Contender A");
        assert_eq!(outcome.contender_a.agent_name, "mock-a");
        assert_eq!(outcome.contender_a.test_status, TestStatus::Passed);
        assert_eq!(outcome.contender_a.diff.files_changed, 1);

        assert_eq!(outcome.contender_b.display_name, "Contender B");
        assert_eq!(outcome.contender_b.agent_name, "mock-b");
        assert_eq!(outcome.contender_b.test_status, TestStatus::Failed);
        assert_eq!(outcome.contender_b.diff.files_changed, 1);

        cleanup_worktrees(&repo, &worktrees).unwrap();
    }

    #[tokio::test]
    async fn enforces_per_agent_timeout() {
        let tmp = init_repo();
        let repo = discover_repo(tmp.path()).unwrap();
        let (worktrees, _) = create_worktrees(&repo, "timeout-test-01", &[]).unwrap();

        #[cfg(windows)]
        let (slow_cmd, fast_cmd) = (
            "powershell -NoProfile -Command \"Start-Sleep -Seconds 15\"",
            "echo quick > fast.txt",
        );
        #[cfg(not(windows))]
        let (slow_cmd, fast_cmd) = ("sleep 15", "echo quick > fast.txt");

        let opts = RunOptions {
            run_id: "timeout-test-01".to_string(),
            prompt: "timeout check".to_string(),
            base_commit: repo.base_commit.clone(),
            agent_a: ResolvedAgent {
                name: "slow".to_string(),
                command_template: slow_cmd.to_string(),
            },
            agent_b: ResolvedAgent {
                name: "fast".to_string(),
                command_template: fast_cmd.to_string(),
            },
            test_command: None,
            timeout_secs: 1,
            blind: false,
            no_color: true,
            show_progress: false,
        };

        let status = execute_duel(opts, &worktrees).await.unwrap();
        let outcome = match status {
            ExecutionStatus::Completed(o) => o,
            ExecutionStatus::Interrupted => panic!("unexpected interrupt"),
        };

        assert!(outcome.contender_a.agent_timed_out);
        assert_eq!(outcome.contender_a.test_status, TestStatus::TimedOut);
        assert!(!outcome.contender_b.agent_timed_out);
        assert_eq!(outcome.contender_b.diff.files_changed, 1);

        cleanup_worktrees(&repo, &worktrees).unwrap();
    }
}
