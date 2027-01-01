mod cli;
mod config;
mod env_sync;
mod git;
mod history;
mod ports;
mod runner;
mod tui;

use std::collections::hash_map::RandomState;
use std::env;
use std::fs;
use std::hash::BuildHasher;
use std::io::IsTerminal;
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clap::Parser;

use crate::cli::{Cli, Commands, HistoryArgs, InitArgs, RunArgs};
use crate::config::{
    generate_init_template, resolve_agent, resolve_test_command, DuelConfig, CONFIG_FILE_NAME,
    DEFAULT_TIMEOUT_SECS,
};
use crate::git::{
    apply_patch, clean_all, cleanup_worktrees, create_worktrees_with_options, discover_repo,
    find_repo_root_optional, generate_run_id, ApplyOutcome, WorktreeSetupOptions,
};
use crate::history::{
    aggregate_leaderboard, append_record, format_leaderboard_table, load_records,
    record_from_outcome, HistoryReport, Winner,
};
use crate::runner::{
    execute_duel, format_duration_short, ContenderResult, DuelOutcome, ExecutionStatus, RunOptions,
    TestStatus,
};
use crate::tui::{run_tui, UserDecision};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let no_color = env::var_os("NO_COLOR").is_some();

    match dispatch(cli, no_color).await {
        Ok(code) => code,
        Err(err) => {
            if no_color || !std::io::stderr().is_terminal() {
                eprintln!("error: {err:#}");
            } else {
                eprintln!("\x1b[1;31merror:\x1b[0m {err:#}");
            }
            ExitCode::FAILURE
        }
    }
}

async fn dispatch(cli: Cli, no_color: bool) -> Result<ExitCode> {
    match cli.command {
        Commands::Init(args) => {
            cmd_init(args)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Clean => {
            cmd_clean()?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::History(args) => {
            cmd_history(args, no_color)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Run(args) => cmd_run(args, no_color).await,
    }
}

fn cmd_init(args: InitArgs) -> Result<()> {
    let cwd = env::current_dir().context("failed to determine current working directory")?;
    let target_dir = find_repo_root_optional(&cwd).unwrap_or(cwd);
    let config_path = target_dir.join(CONFIG_FILE_NAME);

    if config_path.exists() && !args.force {
        bail!(
            "{} already exists — pass `--force` to overwrite it",
            config_path.display()
        );
    }

    let content = generate_init_template(&target_dir);
    fs::write(&config_path, content)
        .with_context(|| format!("failed to write {}", config_path.display()))?;

    println!("Created {}", config_path.display());
    Ok(())
}

fn cmd_clean() -> Result<()> {
    let cwd = env::current_dir().context("failed to determine current working directory")?;
    let repo = discover_repo(&cwd)?;
    let report = clean_all(&repo)?;

    println!(
        "Cleaned {} worktree(s) and {} run director{} (git worktree metadata pruned).",
        report.worktrees_removed,
        report.run_dirs_removed,
        if report.run_dirs_removed == 1 {
            "y"
        } else {
            "ies"
        }
    );
    Ok(())
}

fn cmd_history(args: HistoryArgs, no_color: bool) -> Result<()> {
    let cwd = env::current_dir().context("failed to determine current working directory")?;
    let repo = discover_repo(&cwd)?;
    let records = load_records(&repo.history_path(), args.limit)?;
    let leaderboard = aggregate_leaderboard(&records);

    if args.json {
        let report = HistoryReport {
            total_duels: records.len(),
            leaderboard,
            recent_runs: records,
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        let use_color = !no_color && std::io::stdout().is_terminal();
        print!(
            "{}",
            format_leaderboard_table(&leaderboard, records.len(), use_color)
        );
    }

    Ok(())
}

async fn cmd_run(args: RunArgs, no_color: bool) -> Result<ExitCode> {
    let cwd = env::current_dir().context("failed to determine current working directory")?;
    let repo = discover_repo(&cwd)?;

    if repo.is_dirty {
        if !args.allow_dirty {
            bail!(
                "working tree has uncommitted changes — commit/stash them or re-run with `--allow-dirty` (worktrees branch off HEAD)"
            );
        }
        eprintln!(
            "warning: main working tree has uncommitted changes; worktrees will branch off HEAD ({})",
            short_sha(&repo.base_commit)
        );
    }

    let cfg = DuelConfig::load(&repo.repo_root)?;

    let spec_a = args
        .agent_a
        .or_else(|| cfg.default_agent_a.clone())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "missing first contender: specify `-a/--agent-a <spec>` or set `default_agent_a` in {CONFIG_FILE_NAME} (run `duel init`)"
            )
        })?;
    let spec_b = args
        .agent_b
        .or_else(|| cfg.default_agent_b.clone())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "missing second contender: specify `-b/--agent-b <spec>` or set `default_agent_b` in {CONFIG_FILE_NAME} (run `duel init`)"
            )
        })?;

    let (agent_a, agent_b) = {
        let a = resolve_agent(&spec_a, &cfg)?;
        let b = resolve_agent(&spec_b, &cfg)?;
        if args.blind && should_swap_for_blind() {
            (b, a)
        } else {
            (a, b)
        }
    };
    let test_command =
        resolve_test_command(args.test.as_deref(), args.no_test, &cfg, &repo.repo_root);
    let timeout_secs = args
        .timeout
        .or(cfg.timeout_secs)
        .unwrap_or(DEFAULT_TIMEOUT_SECS);
    if timeout_secs == 0 {
        bail!("--timeout must be at least 1 second");
    }

    let run_id = generate_run_id();
    let setup = WorktreeSetupOptions {
        copy_files: cfg.copy_files.clone(),
        auto_env_sync: cfg.auto_env_sync && !args.no_env_sync,
        env_files: cfg.env_files.clone(),
        port_keys: cfg.port_keys.clone(),
        symlinks: cfg.symlinks.clone(),
        port_offset_a: args.port_offset_a,
        port_offset_b: args.port_offset_b,
    };
    let (worktrees, copy_warnings) = create_worktrees_with_options(&repo, &run_id, &setup)?;
    for warn in copy_warnings {
        eprintln!("warning: {warn}");
    }
    if worktrees.env_files_hydrated > 0 {
        let port_a = worktrees
            .ports_a
            .preview_url()
            .unwrap_or_else(|| format!("+{}", worktrees.ports_a.port_offset));
        let port_b = worktrees
            .ports_b
            .preview_url()
            .unwrap_or_else(|| format!("+{}", worktrees.ports_b.port_offset));
        eprintln!(
            "[duel] Hydrated {} .env file(s) with isolated ports: [A] {} (+{}) | [B] {} (+{})",
            worktrees.env_files_hydrated,
            port_a,
            worktrees.ports_a.port_offset,
            port_b,
            worktrees.ports_b.port_offset,
        );
    }

    let opts = RunOptions {
        run_id: run_id.clone(),
        prompt: args.prompt.clone(),
        base_commit: repo.base_commit.clone(),
        agent_a,
        agent_b,
        test_command,
        timeout_secs,
        blind: args.blind,
        no_color,
        show_progress: true,
    };

    // Execute duel and ensure temporary worktrees are always cleaned up on every exit path.
    let run_result = execute_and_present(&repo, opts, &worktrees, args.no_tui, no_color).await;
    let cleanup_result = cleanup_worktrees(&repo, &worktrees);

    if let Err(cleanup_err) = cleanup_result {
        eprintln!("warning: {cleanup_err:#}");
    }

    run_result
}

async fn execute_and_present(
    repo: &git::RepoContext,
    opts: RunOptions,
    worktrees: &git::WorktreePair,
    no_tui: bool,
    no_color: bool,
) -> Result<ExitCode> {
    let blind = opts.blind;
    let status = execute_duel(opts, worktrees).await?;

    let outcome = match status {
        ExecutionStatus::Completed(o) => *o,
        ExecutionStatus::Interrupted => {
            eprintln!("Interrupted (Ctrl-C). Cleaned up both temporary worktrees.");
            return Ok(ExitCode::from(130));
        }
    };

    let use_tui = !no_tui && std::io::stdout().is_terminal() && std::io::stdin().is_terminal();

    if !use_tui {
        if !no_tui {
            eprintln!("note: stdout/stdin is not an interactive terminal; falling back to --no-tui scorecard.");
        }
        let use_color = !no_color && std::io::stdout().is_terminal();
        print!("{}", format_scorecard(&outcome, use_color));

        let record = record_from_outcome(&outcome, None);
        append_record(&repo.history_path(), &record)?;
        return Ok(ExitCode::SUCCESS);
    }

    let decision = run_tui(&outcome, no_color)?;

    match decision {
        UserDecision::ApplyA => {
            let apply_res = apply_patch(repo, &outcome.run_id, &outcome.contender_a.diff.raw_patch);
            match apply_res {
                Ok(apply_outcome) => {
                    let record = record_from_outcome(&outcome, Some(Winner::A));
                    append_record(&repo.history_path(), &record)?;
                    print_apply_summary(&outcome, Winner::A, apply_outcome, blind);
                    Ok(ExitCode::SUCCESS)
                }
                Err(err) => {
                    let record = record_from_outcome(&outcome, None);
                    let _ = append_record(&repo.history_path(), &record);
                    Err(err)
                }
            }
        }
        UserDecision::ApplyB => {
            let apply_res = apply_patch(repo, &outcome.run_id, &outcome.contender_b.diff.raw_patch);
            match apply_res {
                Ok(apply_outcome) => {
                    let record = record_from_outcome(&outcome, Some(Winner::B));
                    append_record(&repo.history_path(), &record)?;
                    print_apply_summary(&outcome, Winner::B, apply_outcome, blind);
                    Ok(ExitCode::SUCCESS)
                }
                Err(err) => {
                    let record = record_from_outcome(&outcome, None);
                    let _ = append_record(&repo.history_path(), &record);
                    Err(err)
                }
            }
        }
        UserDecision::Discard => {
            let record = record_from_outcome(&outcome, None);
            append_record(&repo.history_path(), &record)?;
            println!("Discarded both contenders. Main working tree was not modified.");
            if blind {
                print_blind_reveal(&outcome);
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn print_apply_summary(
    outcome: &DuelOutcome,
    winner: Winner,
    apply_outcome: ApplyOutcome,
    blind: bool,
) {
    let chosen = match winner {
        Winner::A => &outcome.contender_a,
        Winner::B => &outcome.contender_b,
    };
    let slot_label = match winner {
        Winner::A => "Contender A",
        Winner::B => "Contender B",
    };

    match apply_outcome {
        ApplyOutcome::Applied => {
            println!(
                "Applied {} ({}) to main working tree (+{} -{}, {} file{}).",
                slot_label,
                chosen.agent_name,
                chosen.diff.insertions,
                chosen.diff.deletions,
                chosen.diff.files_changed,
                if chosen.diff.files_changed == 1 {
                    ""
                } else {
                    "s"
                }
            );
        }
        ApplyOutcome::Empty => {
            println!(
                "Selected {} ({}), which made no file changes. Main working tree unchanged.",
                slot_label, chosen.agent_name
            );
        }
    }

    if blind {
        print_blind_reveal(outcome);
    }
}

fn print_blind_reveal(outcome: &DuelOutcome) {
    println!(
        "Blind reveal: Contender A = {}  |  Contender B = {}",
        outcome.contender_a.agent_name, outcome.contender_b.agent_name
    );
}

fn format_scorecard(outcome: &DuelOutcome, use_color: bool) -> String {
    let (bold, dim, blue, gold, green, red, reset) = if use_color {
        (
            "\x1b[1m", "\x1b[2m", "\x1b[34m", "\x1b[33m", "\x1b[32m", "\x1b[31m", "\x1b[0m",
        )
    } else {
        ("", "", "", "", "", "", "")
    };

    let a = &outcome.contender_a;
    let b = &outcome.contender_b;

    let status_badge = |res: &ContenderResult| -> String {
        let color = match res.test_status {
            TestStatus::Passed => green,
            TestStatus::Failed | TestStatus::TimedOut => red,
            TestStatus::Skipped => dim,
        };
        format!("{color}{bold}{}{reset}", res.test_status.label())
    };

    let exit_str = |res: &ContenderResult| -> String {
        if res.agent_timed_out {
            "TIMEOUT".to_string()
        } else if res.agent_error.is_some() {
            "ERROR".to_string()
        } else {
            match res.agent_exit_code {
                Some(c) => format!("{c}"),
                None => "signal".to_string(),
            }
        }
    };

    let mut out = String::new();
    out.push_str(&format!(
        "\n{bold}{blue}# DUEL SCORECARD{reset} {dim}(run {} · base {}){reset}\n",
        outcome.run_id,
        short_sha(&outcome.base_commit)
    ));
    out.push_str(&format!("**Prompt:** {}\n", outcome.prompt));
    out.push_str(&format!(
        "**Verification:** {}\n",
        outcome
            .test_command
            .as_deref()
            .unwrap_or("disabled / none detected")
    ));
    if outcome.blind {
        out.push_str(&format!(
            "{gold}**Mode:** Blind (agent identities hidden in output; recorded in `duel history`){reset}\n"
        ));
    }
    out.push('\n');

    out.push_str(&format!(
        "| Metric | {blue}{bold}[A] {}{reset} | {gold}{bold}[B] {}{reset} |\n",
        a.display_name, b.display_name
    ));
    out.push_str("| --- | --- | --- |\n");
    out.push_str(&format!(
        "| Verification | {} | {} |\n",
        status_badge(a),
        status_badge(b)
    ));
    out.push_str(&format!(
        "| Agent Exit | {} | {} |\n",
        exit_str(a),
        exit_str(b)
    ));
    out.push_str(&format!(
        "| Diff Size | +{} / -{} | +{} / -{} |\n",
        a.diff.insertions, a.diff.deletions, b.diff.insertions, b.diff.deletions
    ));
    out.push_str(&format!(
        "| Files Touched | {} | {} |\n",
        a.diff.files_changed, b.diff.files_changed
    ));
    out.push_str(&format!(
        "| Elapsed Time | {} (agent {}, test {}) | {} (agent {}, test {}) |\n",
        format_duration_short(a.total_duration).trim(),
        format_duration_short(a.agent_duration).trim(),
        format_duration_short(a.test_duration).trim(),
        format_duration_short(b.total_duration).trim(),
        format_duration_short(b.agent_duration).trim(),
        format_duration_short(b.test_duration).trim(),
    ));

    for (tag, res) in [("A", a), ("B", b)] {
        out.push_str(&format!(
            "\n### [{tag}] {} — Files Changed\n",
            res.display_name
        ));
        if res.diff.files.is_empty() {
            out.push_str("_No file changes._\n");
        } else {
            for f in &res.diff.files {
                if f.binary {
                    out.push_str(&format!("- `{}` (binary)\n", f.path));
                } else {
                    out.push_str(&format!(
                        "- `{}` (+{} / -{})\n",
                        f.path, f.insertions, f.deletions
                    ));
                }
            }
        }
        if let Some(ref err) = res.agent_error {
            out.push_str(&format!("\n> Agent error: {err}\n"));
        }
        if res.test_status == TestStatus::Failed && !res.test_output.trim().is_empty() {
            let tail: Vec<&str> = res
                .test_output
                .lines()
                .rev()
                .take(15)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            out.push_str("\n<details><summary>Test failure tail</summary>\n\n```text\n");
            out.push_str(&tail.join("\n"));
            out.push_str("\n```\n</details>\n");
        }
    }

    out
}

fn short_sha(sha: &str) -> &str {
    if sha.len() > 7 {
        &sha[..7]
    } else {
        sha
    }
}

fn should_swap_for_blind() -> bool {
    (RandomState::new().hash_one(0u8) & 1) == 1
}
