use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::env_sync::{
    cleanup_worktree_symlinks, collect_base_ports, discover_env_files, hydrate_worktree,
    resolve_managed_port_keys, HydrateOptions,
};
use crate::ports::{allocate_contender_pair, PortAllocation};

static RUN_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct RepoContext {
    pub repo_root: PathBuf,
    pub git_common_dir: PathBuf,
    pub base_commit: String,
    pub is_dirty: bool,
}

impl RepoContext {
    pub fn duel_dir(&self) -> PathBuf {
        self.git_common_dir.join("duel")
    }

    pub fn runs_dir(&self) -> PathBuf {
        self.duel_dir().join("runs")
    }

    pub fn history_path(&self) -> PathBuf {
        self.duel_dir().join("history.jsonl")
    }
}

#[derive(Debug, Clone)]
pub struct WorktreePair {
    pub run_dir: PathBuf,
    pub worktree_a: PathBuf,
    pub worktree_b: PathBuf,
    pub ports_a: PortAllocation,
    pub ports_b: PortAllocation,
    pub symlinks: Vec<String>,
    pub env_files_hydrated: usize,
}

#[derive(Debug, Clone, Default)]
pub struct WorktreeSetupOptions {
    pub copy_files: Vec<String>,
    pub auto_env_sync: bool,
    pub env_files: Vec<String>,
    pub port_keys: Vec<String>,
    pub symlinks: Vec<String>,
    pub port_offset_a: Option<u16>,
    pub port_offset_b: Option<u16>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStat {
    pub path: String,
    pub insertions: usize,
    pub deletions: usize,
    pub binary: bool,
}

#[derive(Debug, Clone, Default)]
pub struct DiffSummary {
    pub files: Vec<FileStat>,
    pub files_changed: usize,
    pub insertions: usize,
    pub deletions: usize,
    pub unified_diff: String,
    pub raw_patch: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    Applied,
    Empty,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanReport {
    pub worktrees_removed: usize,
    pub run_dirs_removed: usize,
    pub pruned: bool,
}

pub fn discover_repo(cwd: &Path) -> Result<RepoContext> {
    let top_level = git_output_stdout(cwd, &["rev-parse", "--show-toplevel"])
        .context("not inside a git repository — run `duel` from within a git repo")?;
    let repo_root = PathBuf::from(top_level.trim());

    let common_raw = git_output_stdout(&repo_root, &["rev-parse", "--git-common-dir"])
        .context("failed to resolve git common directory")?;
    let common_path = PathBuf::from(common_raw.trim());
    let git_common_dir = if common_path.is_absolute() {
        common_path
    } else {
        repo_root.join(common_path)
    };
    let git_common_dir =
        normalize_path(fs::canonicalize(&git_common_dir).unwrap_or(git_common_dir));

    let base_commit = git_output_stdout(&repo_root, &["rev-parse", "--verify", "HEAD"])
        .context(
            "failed to resolve HEAD — make sure the repository has at least one commit before running `duel`",
        )?
        .trim()
        .to_string();

    let status = git_output_stdout(&repo_root, &["status", "--porcelain"])
        .context("failed to inspect working tree status")?;
    let is_dirty = !status.trim().is_empty();

    Ok(RepoContext {
        repo_root,
        git_common_dir,
        base_commit,
        is_dirty,
    })
}

pub fn find_repo_root_optional(cwd: &Path) -> Option<PathBuf> {
    git_output_stdout(cwd, &["rev-parse", "--show-toplevel"])
        .ok()
        .map(|s| PathBuf::from(s.trim()))
}

pub fn generate_run_id() -> String {
    let now = Utc::now();
    let seq = RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mix = (now.timestamp_subsec_nanos() as u64)
        ^ ((std::process::id() as u64) << 8)
        ^ seq.wrapping_mul(0x9e37_79b9);
    format!("{}-{:06x}", now.format("%Y%m%d-%H%M%S"), mix & 0xff_ffff)
}

#[allow(dead_code)]
pub fn create_worktrees(
    repo: &RepoContext,
    run_id: &str,
    copy_files: &[String],
) -> Result<(WorktreePair, Vec<String>)> {
    create_worktrees_with_options(
        repo,
        run_id,
        &WorktreeSetupOptions {
            copy_files: copy_files.to_vec(),
            auto_env_sync: false,
            ..Default::default()
        },
    )
}

pub fn create_worktrees_with_options(
    repo: &RepoContext,
    run_id: &str,
    setup: &WorktreeSetupOptions,
) -> Result<(WorktreePair, Vec<String>)> {
    let run_dir = repo.runs_dir().join(run_id);
    fs::create_dir_all(&run_dir)
        .with_context(|| format!("failed to create duel run directory {}", run_dir.display()))?;

    let worktree_a = run_dir.join("contender-a");
    let worktree_b = run_dir.join("contender-b");

    add_detached_worktree(&repo.repo_root, &worktree_a, &repo.base_commit)?;
    if let Err(err) = add_detached_worktree(&repo.repo_root, &worktree_b, &repo.base_commit) {
        let _ = remove_single_worktree(&repo.repo_root, &worktree_a);
        let _ = remove_dir_with_retry(&run_dir);
        let _ = prune_worktrees(&repo.repo_root);
        return Err(err);
    }

    let mut warnings = Vec::new();
    for rel in &setup.copy_files {
        match copy_into_worktrees(&repo.repo_root, rel, &[&worktree_a, &worktree_b]) {
            Ok(Some(warn)) => warnings.push(warn),
            Ok(None) => {}
            Err(err) => warnings.push(format!("copy_files '{rel}': {err}")),
        }
    }

    // Allocate two disjoint, TCP-verified free port slots for Contender A and Contender B.
    let managed_keys = resolve_managed_port_keys(&setup.port_keys);
    let env_files = if setup.auto_env_sync {
        discover_env_files(&repo.repo_root, &setup.env_files)
    } else {
        Vec::new()
    };
    let base_ports = collect_base_ports(&repo.repo_root, &env_files, &managed_keys);
    let (ports_a, ports_b) =
        match allocate_contender_pair(&base_ports, setup.port_offset_a, setup.port_offset_b) {
            Ok(pair) => pair,
            Err(err) => {
                let _ = remove_single_worktree(&repo.repo_root, &worktree_a);
                let _ = remove_single_worktree(&repo.repo_root, &worktree_b);
                let _ = remove_dir_with_retry(&run_dir);
                let _ = prune_worktrees(&repo.repo_root);
                return Err(err);
            }
        };

    // Hydrate gitignored `.env*` files (with shifted ports & rewritten localhost URLs)
    // and optional symlinks (`node_modules`, `.venv`) into both isolated worktrees.
    let mut env_files_hydrated = 0usize;
    if !env_files.is_empty() || !setup.symlinks.is_empty() {
        let opts_a = HydrateOptions::from_allocation(&ports_a, managed_keys.clone());
        let opts_b = HydrateOptions::from_allocation(&ports_b, managed_keys);

        match hydrate_worktree(
            &repo.repo_root,
            &worktree_a,
            &env_files,
            &setup.symlinks,
            &opts_a,
        ) {
            Ok(stats) => {
                env_files_hydrated = stats.files_written;
                warnings.extend(stats.warnings);
            }
            Err(err) => warnings.push(format!("env hydration (contender A): {err:#}")),
        }
        match hydrate_worktree(
            &repo.repo_root,
            &worktree_b,
            &env_files,
            &setup.symlinks,
            &opts_b,
        ) {
            Ok(stats) => {
                warnings.extend(stats.warnings);
            }
            Err(err) => warnings.push(format!("env hydration (contender B): {err:#}")),
        }
    }

    Ok((
        WorktreePair {
            run_dir,
            worktree_a,
            worktree_b,
            ports_a,
            ports_b,
            symlinks: setup.symlinks.clone(),
            env_files_hydrated,
        },
        warnings,
    ))
}

fn normalize_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{rest}"));
            }
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

fn add_detached_worktree(repo_root: &Path, worktree_path: &Path, base_commit: &str) -> Result<()> {
    let path_str = worktree_path.to_str().ok_or_else(|| {
        anyhow!(
            "worktree path is not valid UTF-8: {}",
            worktree_path.display()
        )
    })?;
    run_git(
        repo_root,
        &["worktree", "add", "--detach", path_str, base_commit],
    )
    .with_context(|| {
        format!(
            "failed to create git worktree at {}",
            worktree_path.display()
        )
    })?;
    Ok(())
}

fn copy_into_worktrees(
    repo_root: &Path,
    rel_spec: &str,
    worktrees: &[&PathBuf],
) -> Result<Option<String>> {
    let rel = Path::new(rel_spec);
    if rel.as_os_str().is_empty() {
        return Ok(None);
    }
    for comp in rel.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("path must be relative to the repository root without '..'");
            }
        }
    }

    let src = repo_root.join(rel);
    if !src.exists() {
        return Ok(Some(format!(
            "configured copy_files entry '{rel_spec}' does not exist in repo root; skipping"
        )));
    }

    for wt in worktrees {
        let dst = wt.join(rel);
        if src.is_dir() {
            copy_dir_recursive(&src, &dst)?;
        } else {
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&src, &dst).with_context(|| {
                format!("failed to copy {} to {}", src.display(), dst.display())
            })?;
        }
    }

    Ok(None)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else {
            fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

pub fn capture_diff(worktree: &Path, base_commit: &str) -> Result<DiffSummary> {
    // Mark untracked non-ignored files as intent-to-add so git diff includes them.
    run_git(worktree, &["add", "-N", "."])
        .with_context(|| format!("failed to run `git add -N .` in {}", worktree.display()))?;

    let numstat_raw =
        git_output_stdout(worktree, &["diff", "--numstat", "--no-color", base_commit])
            .context("failed to collect git diff --numstat")?;

    let files = parse_numstat(&numstat_raw);
    let files_changed = files.len();
    let insertions = files.iter().map(|f| f.insertions).sum();
    let deletions = files.iter().map(|f| f.deletions).sum();

    let unified_bytes = git_output_bytes(worktree, &["diff", "--no-color", base_commit])
        .context("failed to collect unified git diff")?;
    let unified_diff = String::from_utf8_lossy(&unified_bytes).into_owned();

    let raw_patch = git_output_bytes(worktree, &["diff", "--binary", "--no-color", base_commit])
        .context("failed to collect binary-safe git patch")?;

    Ok(DiffSummary {
        files,
        files_changed,
        insertions,
        deletions,
        unified_diff,
        raw_patch,
    })
}

pub fn parse_numstat(output: &str) -> Vec<FileStat> {
    let mut stats = Vec::new();
    for line in output.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let mut parts = line.splitn(3, '\t');
        let Some(ins_str) = parts.next() else {
            continue;
        };
        let Some(del_str) = parts.next() else {
            continue;
        };
        let Some(path) = parts.next() else {
            continue;
        };
        if ins_str == "-" && del_str == "-" {
            stats.push(FileStat {
                path: path.to_string(),
                insertions: 0,
                deletions: 0,
                binary: true,
            });
        } else {
            let insertions = ins_str.parse::<usize>().unwrap_or(0);
            let deletions = del_str.parse::<usize>().unwrap_or(0);
            stats.push(FileStat {
                path: path.to_string(),
                insertions,
                deletions,
                binary: false,
            });
        }
    }
    stats
}

pub fn apply_patch(repo: &RepoContext, run_id: &str, raw_patch: &[u8]) -> Result<ApplyOutcome> {
    if raw_patch.is_empty() || raw_patch.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(ApplyOutcome::Empty);
    }

    // Dry-run validation first — never force-overwrite or leave partial edits on conflict.
    if let Err(check_err) = run_git_with_stdin(
        &repo.repo_root,
        &["apply", "--check", "--whitespace=nowarn", "-"],
        raw_patch,
    ) {
        let rescue_path = repo.duel_dir().join(format!("failed-{run_id}.patch"));
        let _ = fs::create_dir_all(repo.duel_dir());
        let saved_note = match fs::write(&rescue_path, raw_patch) {
            Ok(()) => format!(
                "\nSaved winning patch to {} so no work was lost.",
                rescue_path.display()
            ),
            Err(_) => String::new(),
        };
        bail!(
            "patch cannot be applied cleanly to the main working tree (working tree was NOT modified):\n{check_err}{saved_note}"
        );
    }

    run_git_with_stdin(
        &repo.repo_root,
        &["apply", "--whitespace=nowarn", "-"],
        raw_patch,
    )
    .context("git apply failed")?;

    Ok(ApplyOutcome::Applied)
}

pub fn cleanup_worktrees(repo: &RepoContext, pair: &WorktreePair) -> Result<()> {
    let mut errors = Vec::new();
    for wt in [&pair.worktree_a, &pair.worktree_b] {
        if wt.exists() {
            if !pair.symlinks.is_empty() {
                cleanup_worktree_symlinks(wt, &pair.symlinks);
            }
            if let Err(e) = remove_single_worktree(&repo.repo_root, wt) {
                errors.push(e.to_string());
            }
        }
    }
    if pair.run_dir.exists() {
        if let Err(e) = remove_dir_with_retry(&pair.run_dir) {
            errors.push(format!(
                "failed to delete run directory {}: {e}",
                pair.run_dir.display()
            ));
        }
    }
    if let Err(e) = prune_worktrees(&repo.repo_root) {
        errors.push(e.to_string());
    }

    if errors.is_empty() {
        Ok(())
    } else {
        bail!("worktree cleanup encountered errors: {}", errors.join("; "))
    }
}

pub fn clean_all(repo: &RepoContext) -> Result<CleanReport> {
    let mut report = CleanReport::default();
    let runs_dir = repo.runs_dir();

    if runs_dir.exists() {
        for entry in fs::read_dir(&runs_dir)
            .with_context(|| format!("failed to read {}", runs_dir.display()))?
        {
            let entry = entry?;
            let run_path = entry.path();
            if run_path.is_dir() {
                if let Ok(children) = fs::read_dir(&run_path) {
                    for child in children.flatten() {
                        let child_path = child.path();
                        if child_path.is_dir()
                            && remove_single_worktree(&repo.repo_root, &child_path).is_ok()
                        {
                            report.worktrees_removed += 1;
                        }
                    }
                }
                if remove_dir_with_retry(&run_path).is_ok() {
                    report.run_dirs_removed += 1;
                }
            }
        }
    }

    prune_worktrees(&repo.repo_root)?;
    report.pruned = true;
    Ok(report)
}

fn remove_single_worktree(repo_root: &Path, worktree_path: &Path) -> Result<()> {
    if let Some(path_str) = worktree_path.to_str() {
        let _ = run_git(repo_root, &["worktree", "remove", "--force", path_str]);
    }
    if worktree_path.exists() {
        remove_dir_with_retry(worktree_path)?;
    }
    Ok(())
}

fn remove_dir_with_retry(path: &Path) -> Result<()> {
    let mut last_err = None;
    for attempt in 0..4 {
        match fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 3 {
                    thread::sleep(Duration::from_millis(60 * (attempt + 1) as u64));
                }
            }
        }
    }
    Err(anyhow!(
        "could not remove {}: {}",
        path.display(),
        last_err.unwrap()
    ))
}

fn prune_worktrees(repo_root: &Path) -> Result<()> {
    run_git(repo_root, &["worktree", "prune"]).context("failed to run `git worktree prune`")
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<()> {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .with_context(|| format!("failed to spawn git {:?}", args))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        bail!("git {} failed: {}", args.join(" "), detail);
    }
    Ok(())
}

fn git_output_stdout(cwd: &Path, args: &[&str]) -> Result<String> {
    let bytes = git_output_bytes(cwd, args)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn git_output_bytes(cwd: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .with_context(|| format!("failed to spawn git {:?}", args))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!("git {} failed: {}", args.join(" "), stderr);
    }
    Ok(output.stdout)
}

fn run_git_with_stdin(cwd: &Path, args: &[&str], stdin_bytes: &[u8]) -> Result<()> {
    let mut child = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to spawn git {:?}", args))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(stdin_bytes)
            .context("failed to write patch to git stdin")?;
    }

    let output = child.wait_with_output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        bail!("{detail}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn init_test_repo() -> TempDir {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path();
        run_git(p, &["init", "-b", "main"]).unwrap();
        run_git(p, &["config", "user.name", "Duel Test"]).unwrap();
        run_git(p, &["config", "user.email", "test@example.com"]).unwrap();
        fs::write(p.join(".gitignore"), ".env.test\n").unwrap();
        fs::write(p.join("hello.txt"), "line1\nline2\n").unwrap();
        run_git(p, &["add", "."]).unwrap();
        run_git(p, &["commit", "-m", "initial"]).unwrap();
        tmp
    }

    #[test]
    fn parses_numstat_including_binary() {
        let raw = "10\t2\tsrc/main.rs\n-\t-\tassets/logo.png\n5\t0\tnew file.txt\n";
        let stats = parse_numstat(raw);
        assert_eq!(stats.len(), 3);
        assert_eq!(stats[0].insertions, 10);
        assert_eq!(stats[0].deletions, 2);
        assert!(!stats[0].binary);
        assert!(stats[1].binary);
        assert_eq!(stats[2].path, "new file.txt");
    }

    #[test]
    fn worktree_lifecycle_diff_untracked_and_apply() {
        let tmp = init_test_repo();
        fs::write(tmp.path().join(".env.test"), "SECRET=1\n").unwrap();

        let repo = discover_repo(tmp.path()).unwrap();
        assert!(!repo.is_dirty);

        let (pair, warnings) =
            create_worktrees(&repo, "test-run-01", &[".env.test".to_string()]).unwrap();
        assert!(warnings.is_empty());
        assert!(pair.worktree_a.join(".env.test").is_file());
        assert!(pair.worktree_b.join(".env.test").is_file());

        // Modify tracked file and add a new untracked file in contender A.
        fs::write(pair.worktree_a.join("hello.txt"), "line1\nchanged\nline3\n").unwrap();
        fs::write(pair.worktree_a.join("added.txt"), "brand new\n").unwrap();

        let diff_a = capture_diff(&pair.worktree_a, &repo.base_commit).unwrap();
        assert_eq!(diff_a.files_changed, 2);
        assert_eq!(diff_a.insertions, 3);
        assert_eq!(diff_a.deletions, 1);
        assert!(diff_a.unified_diff.contains("brand new"));

        // Ensure main repo is untouched before applying.
        assert!(!tmp.path().join("added.txt").exists());
        assert_eq!(
            fs::read_to_string(tmp.path().join("hello.txt")).unwrap(),
            "line1\nline2\n"
        );

        // Apply contender A's patch cleanly.
        let outcome = apply_patch(&repo, "test-run-01", &diff_a.raw_patch).unwrap();
        assert_eq!(outcome, ApplyOutcome::Applied);
        assert_eq!(
            fs::read_to_string(tmp.path().join("added.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "brand new\n"
        );
        assert!(fs::read_to_string(tmp.path().join("hello.txt"))
            .unwrap()
            .contains("changed"));

        // Clean up worktrees.
        cleanup_worktrees(&repo, &pair).unwrap();
        assert!(!pair.worktree_a.exists());
        assert!(!pair.worktree_b.exists());
        assert!(!pair.run_dir.exists());
    }

    #[test]
    fn captures_diff_even_if_agent_committed_inside_worktree() {
        let tmp = init_test_repo();
        let repo = discover_repo(tmp.path()).unwrap();
        let (pair, _) = create_worktrees(&repo, "commit-run", &[]).unwrap();

        fs::write(pair.worktree_a.join("hello.txt"), "committed change\n").unwrap();
        run_git(&pair.worktree_a, &["add", "hello.txt"]).unwrap();
        run_git(&pair.worktree_a, &["commit", "-m", "agent commit"]).unwrap();

        let diff = capture_diff(&pair.worktree_a, &repo.base_commit).unwrap();
        assert_eq!(diff.files_changed, 1);
        assert!(diff.unified_diff.contains("committed change"));

        cleanup_worktrees(&repo, &pair).unwrap();
    }

    #[test]
    fn clean_all_removes_leftover_worktrees() {
        let tmp = init_test_repo();
        let repo = discover_repo(tmp.path()).unwrap();
        let (pair, _) = create_worktrees(&repo, "orphan-run", &[]).unwrap();
        assert!(pair.worktree_a.exists());

        let report = clean_all(&repo).unwrap();
        assert_eq!(report.worktrees_removed, 2);
        assert_eq!(report.run_dirs_removed, 1);
        assert!(report.pruned);
        assert!(!pair.run_dir.exists());
    }

    #[test]
    fn apply_patch_refuses_to_overwrite_on_conflict_and_saves_rescue_patch() {
        let tmp = init_test_repo();
        let repo = discover_repo(tmp.path()).unwrap();
        let (pair, _) = create_worktrees(&repo, "conflict-run", &[]).unwrap();

        // Contender edits line2 -> contender_edit
        fs::write(pair.worktree_a.join("hello.txt"), "line1\ncontender_edit\n").unwrap();
        let diff = capture_diff(&pair.worktree_a, &repo.base_commit).unwrap();

        // Main working tree independently modifies line2 -> local_uncommitted_edit
        fs::write(
            tmp.path().join("hello.txt"),
            "line1\nlocal_uncommitted_edit\n",
        )
        .unwrap();

        let err = apply_patch(&repo, "conflict-run", &diff.raw_patch).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("working tree was NOT modified"));

        // Local working tree must remain intact.
        assert_eq!(
            fs::read_to_string(tmp.path().join("hello.txt")).unwrap(),
            "line1\nlocal_uncommitted_edit\n"
        );
        // Rescue patch must be saved.
        assert!(repo.duel_dir().join("failed-conflict-run.patch").is_file());

        cleanup_worktrees(&repo, &pair).unwrap();
    }
}
