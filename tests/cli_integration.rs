use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

fn duel_bin() -> &'static str {
    env!("CARGO_BIN_EXE_duel")
}

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("failed to execute git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_sample_repo() -> TempDir {
    let tmp = TempDir::new().unwrap();
    let p = tmp.path();
    git(p, &["init", "-b", "main"]);
    git(p, &["config", "user.name", "Duel Integration"]);
    git(p, &["config", "user.email", "integration@example.com"]);
    fs::write(
        p.join("Cargo.toml"),
        "[package]\nname = \"sample\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(p.join("app.txt"), "initial\n").unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "initial commit"]);
    tmp
}

#[test]
fn cli_init_generates_config_and_respects_force() {
    let repo = init_sample_repo();

    let out = Command::new(duel_bin())
        .current_dir(repo.path())
        .arg("init")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let cfg_path = repo.path().join(".duel.toml");
    assert!(cfg_path.is_file());
    let content = fs::read_to_string(&cfg_path).unwrap();
    assert!(content.contains("test_command = \"cargo test\""));
    assert!(content.contains("[agents.claude]"));
    assert!(content.contains("[agents.codex]"));

    // Second init without --force must fail cleanly.
    let second = Command::new(duel_bin())
        .current_dir(repo.path())
        .arg("init")
        .output()
        .unwrap();
    assert!(!second.status.success());

    // Init with --force succeeds.
    let forced = Command::new(duel_bin())
        .current_dir(repo.path())
        .args(["init", "--force"])
        .output()
        .unwrap();
    assert!(forced.status.success());
}

#[test]
fn cli_run_no_tui_dirty_guard_history_and_clean_teardown() {
    let repo = init_sample_repo();

    // Dirty the working tree and verify `duel run` refuses without --allow-dirty.
    fs::write(repo.path().join("app.txt"), "dirty local edit\n").unwrap();

    #[cfg(windows)]
    let (cmd_a, cmd_b, test_cmd) = (
        "echo alpha > answer.txt",
        "echo beta > answer.txt",
        "findstr /C:\"alpha\" answer.txt",
    );
    #[cfg(not(windows))]
    let (cmd_a, cmd_b, test_cmd) = (
        "printf 'alpha\\n' > answer.txt",
        "printf 'beta\\n' > answer.txt",
        "grep -q alpha answer.txt",
    );

    let refused = Command::new(duel_bin())
        .current_dir(repo.path())
        .env("NO_COLOR", "1")
        .args([
            "run",
            "write answer.txt",
            "-a",
            cmd_a,
            "-b",
            cmd_b,
            "-t",
            test_cmd,
            "--no-tui",
        ])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    let err_msg = String::from_utf8_lossy(&refused.stderr);
    assert!(
        err_msg.contains("--allow-dirty"),
        "unexpected stderr: {err_msg}"
    );

    // Clean working tree back to HEAD.
    git(repo.path(), &["checkout", "--", "app.txt"]);

    // Run duel in --no-tui mode with NO_COLOR=1.
    let run_out = Command::new(duel_bin())
        .current_dir(repo.path())
        .env("NO_COLOR", "1")
        .args([
            "run",
            "write answer.txt",
            "-a",
            cmd_a,
            "-b",
            cmd_b,
            "-t",
            test_cmd,
            "--no-tui",
        ])
        .output()
        .unwrap();
    assert!(
        run_out.status.success(),
        "duel run failed: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );

    let stdout = String::from_utf8_lossy(&run_out.stdout);
    assert!(stdout.contains("# DUEL SCORECARD"));
    assert!(stdout.contains("PASS"));
    assert!(stdout.contains("FAIL"));
    assert!(stdout.contains("answer.txt"));
    assert!(
        !stdout.contains('\x1b'),
        "NO_COLOR=1 should omit ANSI escapes"
    );

    // Main working tree must be completely untouched.
    assert!(!repo.path().join("answer.txt").exists());

    // All temporary worktrees must have been torn down.
    let wt_list = Command::new("git")
        .current_dir(repo.path())
        .args(["worktree", "list", "--porcelain"])
        .output()
        .unwrap();
    let wt_stdout = String::from_utf8_lossy(&wt_list.stdout);
    let wt_count = wt_stdout
        .lines()
        .filter(|l| l.starts_with("worktree "))
        .count();
    assert_eq!(
        wt_count, 1,
        "expected only main worktree left, got:\n{wt_stdout}"
    );

    // Run a second duel in --blind --no-tui mode and ensure identities stay masked in stdout.
    let blind_out = Command::new(duel_bin())
        .current_dir(repo.path())
        .env("NO_COLOR", "1")
        .args([
            "run",
            "blind prompt test",
            "-a",
            cmd_a,
            "-b",
            cmd_b,
            "--no-test",
            "--blind",
            "--no-tui",
        ])
        .output()
        .unwrap();
    assert!(blind_out.status.success());
    let blind_stdout = String::from_utf8_lossy(&blind_out.stdout);
    assert!(blind_stdout.contains("Contender A"));
    assert!(blind_stdout.contains("Contender B"));
    assert!(!blind_stdout.contains(cmd_a));
    assert!(!blind_stdout.contains(cmd_b));

    // Check `duel history` table and `duel history --limit 1 --json`.
    let hist_table = Command::new(duel_bin())
        .current_dir(repo.path())
        .env("NO_COLOR", "1")
        .arg("history")
        .output()
        .unwrap();
    assert!(hist_table.status.success());
    let hist_stdout = String::from_utf8_lossy(&hist_table.stdout);
    assert!(hist_stdout.contains("DUEL LEADERBOARD (2 local duels)"));
    assert!(hist_stdout.contains("Pass Rate"));
    assert!(!hist_stdout.contains('\x1b'));

    let hist_json = Command::new(duel_bin())
        .current_dir(repo.path())
        .args(["history", "--limit", "1", "--json"])
        .output()
        .unwrap();
    assert!(hist_json.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&hist_json.stdout).unwrap();
    assert_eq!(parsed["total_duels"], 1);
    assert_eq!(parsed["recent_runs"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["recent_runs"][0]["blind"], true);
    // Real agent names are preserved in history.jsonl even for blind runs (slot order is randomized).
    let mut recorded_names = vec![
        parsed["recent_runs"][0]["agent_a"]["name"]
            .as_str()
            .unwrap(),
        parsed["recent_runs"][0]["agent_b"]["name"]
            .as_str()
            .unwrap(),
    ];
    let mut expected_names = vec![cmd_a, cmd_b];
    recorded_names.sort();
    expected_names.sort();
    assert_eq!(recorded_names, expected_names);
}

#[test]
fn cli_works_from_nested_subdirectory() {
    let repo = init_sample_repo();
    let nested = repo.path().join("src").join("nested");
    fs::create_dir_all(&nested).unwrap();

    // `duel init` from nested subdir should create .duel.toml at repo root.
    let init_out = Command::new(duel_bin())
        .current_dir(&nested)
        .arg("init")
        .output()
        .unwrap();
    assert!(
        init_out.status.success(),
        "{}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    assert!(repo.path().join(".duel.toml").is_file());
    assert!(!nested.join(".duel.toml").exists());

    #[cfg(windows)]
    let (cmd_a, cmd_b) = ("echo a > nested_check.txt", "echo b > nested_check.txt");
    #[cfg(not(windows))]
    let (cmd_a, cmd_b) = (
        "printf 'a\\n' > nested_check.txt",
        "printf 'b\\n' > nested_check.txt",
    );

    let run_out = Command::new(duel_bin())
        .current_dir(&nested)
        .env("NO_COLOR", "1")
        .args([
            "run",
            "nested run test",
            "-a",
            cmd_a,
            "-b",
            cmd_b,
            "--no-test",
            "--no-tui",
            "--allow-dirty",
        ])
        .output()
        .unwrap();
    assert!(
        run_out.status.success(),
        "{}",
        String::from_utf8_lossy(&run_out.stderr)
    );

    let hist_out = Command::new(duel_bin())
        .current_dir(&nested)
        .args(["history", "--json"])
        .output()
        .unwrap();
    assert!(hist_out.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&hist_out.stdout).unwrap();
    assert_eq!(parsed["total_duels"], 1);
}

#[test]
fn cli_clean_removes_orphaned_duel_worktrees() {
    let repo = init_sample_repo();
    let orphan_wt = repo
        .path()
        .join(".git")
        .join("duel")
        .join("runs")
        .join("stale-run")
        .join("contender-a");
    fs::create_dir_all(orphan_wt.parent().unwrap()).unwrap();
    git(
        repo.path(),
        &[
            "worktree",
            "add",
            "--detach",
            orphan_wt.to_str().unwrap(),
            "HEAD",
        ],
    );
    assert!(orphan_wt.exists());

    let clean_out = Command::new(duel_bin())
        .current_dir(repo.path())
        .arg("clean")
        .output()
        .unwrap();
    assert!(
        clean_out.status.success(),
        "{}",
        String::from_utf8_lossy(&clean_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&clean_out.stdout);
    assert!(stdout.contains("Cleaned 1 worktree(s) and 1 run directory"));
    assert!(!orphan_wt.exists());
}

#[test]
fn cli_hydrates_gitignored_dotenv_with_disjoint_ports_without_leaking_to_diff() {
    let repo = init_sample_repo();
    fs::write(repo.path().join(".gitignore"), ".env\n.env.local\n").unwrap();
    git(repo.path(), &["add", ".gitignore"]);
    git(repo.path(), &["commit", "-m", "ignore env files"]);

    fs::write(
        repo.path().join(".env"),
        "# App ports\nPORT=4100\nAPI_PORT=8100\nNEXT_PUBLIC_APP_URL=http://localhost:4100/app\nDATABASE_URL=postgres://user:pass@localhost:5432/db\nAPI_SECRET=keep_me_intact\n",
    )
    .unwrap();

    #[cfg(windows)]
    let (cmd_a, cmd_b, test_cmd) = (
        "echo ENV_PORT=%PORT% OFFSET=%DUEL_PORT_OFFSET% > probe.txt && type .env >> probe.txt",
        "echo ENV_PORT=%PORT% OFFSET=%DUEL_PORT_OFFSET% > probe.txt && type .env >> probe.txt",
        "findstr /C:\"API_SECRET=keep_me_intact\" .env && findstr /C:\"localhost:5432\" .env && findstr /C:\"ENV_PORT=\" probe.txt",
    );
    #[cfg(not(windows))]
    let (cmd_a, cmd_b, test_cmd) = (
        "printf 'ENV_PORT=%s OFFSET=%s\\n' \"$PORT\" \"$DUEL_PORT_OFFSET\" > probe.txt && cat .env >> probe.txt",
        "printf 'ENV_PORT=%s OFFSET=%s\\n' \"$PORT\" \"$DUEL_PORT_OFFSET\" > probe.txt && cat .env >> probe.txt",
        "grep -q 'API_SECRET=keep_me_intact' .env && grep -q 'localhost:5432' .env && grep -q 'ENV_PORT=' probe.txt",
    );

    let out = Command::new(duel_bin())
        .current_dir(repo.path())
        .env("NO_COLOR", "1")
        .args([
            "run",
            "verify env sync",
            "-a",
            cmd_a,
            "-b",
            cmd_b,
            "-t",
            test_cmd,
            "--port-offset-a",
            "11",
            "--port-offset-b",
            "22",
            "--no-tui",
        ])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "duel run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Hydrated 1 .env file(s) with isolated ports"),
        "expected hydration notice in stderr: {stderr}"
    );
    assert!(
        stderr.contains("http://localhost:4111 (+11)"),
        "stderr={stderr}"
    );
    assert!(
        stderr.contains("http://localhost:4122 (+22)"),
        "stderr={stderr}"
    );
    assert!(
        stdout.matches("PASS").count() >= 2,
        "expected both contenders to pass verification, stdout={stdout}"
    );
    // Hydrated `.env` is gitignored and MUST NOT appear in changed files list.
    assert!(
        !stdout.contains("- `.env`"),
        "hydrated .env leaked into diff: {stdout}"
    );
    assert!(
        stdout.contains("- `probe.txt`"),
        "expected probe.txt in diff: {stdout}"
    );
}
