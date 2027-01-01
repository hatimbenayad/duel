use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

pub const CONFIG_FILE_NAME: &str = ".duel.toml";
pub const DEFAULT_TIMEOUT_SECS: u64 = 300;
pub const PROMPT_PLACEHOLDER: &str = "{prompt}";

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuelConfig {
    pub default_agent_a: Option<String>,
    pub default_agent_b: Option<String>,
    pub test_command: Option<String>,
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub copy_files: Vec<String>,
    /// Automatically copy gitignored `.env*` files into both worktrees with shifted non-colliding ports (default: true)
    #[serde(default = "default_true")]
    pub auto_env_sync: bool,
    /// Optional explicit `.env*` files to hydrate with non-colliding ports (auto-discovers gitignored `.env*` if empty)
    #[serde(default)]
    pub env_files: Vec<String>,
    /// Optional `.env` keys treated as shiftable local ports (defaults to PORT, API_PORT, VITE_PORT, etc.)
    #[serde(default)]
    pub port_keys: Vec<String>,
    /// Optional directories/files (e.g. `node_modules`, `.venv`) to symlink/junction into both worktrees
    #[serde(default)]
    pub symlinks: Vec<String>,
    #[serde(default)]
    pub agents: BTreeMap<String, AgentConfig>,
}

impl Default for DuelConfig {
    fn default() -> Self {
        Self {
            default_agent_a: None,
            default_agent_b: None,
            test_command: None,
            timeout_secs: None,
            copy_files: Vec::new(),
            auto_env_sync: true,
            env_files: Vec::new(),
            port_keys: Vec::new(),
            symlinks: Vec::new(),
            agents: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    pub command: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAgent {
    pub name: String,
    pub command_template: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreparedCommand {
    Direct { program: String, args: Vec<String> },
    Shell { script: String },
}

pub fn builtin_presets() -> &'static [(&'static str, &'static str)] {
    &[
        (
            "claude",
            "claude -p {prompt} --dangerously-skip-permissions",
        ),
        ("codex", "codex exec --full-auto {prompt}"),
        ("opencode", "opencode run {prompt}"),
        (
            "aider",
            "aider --message {prompt} --yes-always --no-auto-commits",
        ),
    ]
}

impl DuelConfig {
    pub fn load(repo_root: &Path) -> Result<Self> {
        let path = repo_root.join(CONFIG_FILE_NAME);
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let parsed: Self =
            toml::from_str(&raw).with_context(|| format!("failed to parse {}", path.display()))?;
        Ok(parsed)
    }
}

pub fn resolve_agent(spec: &str, config: &DuelConfig) -> Result<ResolvedAgent> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        bail!("agent specification cannot be empty");
    }

    if let Some(agent_cfg) = config.agents.get(trimmed) {
        let cmd = agent_cfg.command.trim();
        if cmd.is_empty() {
            bail!("configured agent '{trimmed}' has an empty command in {CONFIG_FILE_NAME}");
        }
        return Ok(ResolvedAgent {
            name: trimmed.to_string(),
            command_template: cmd.to_string(),
        });
    }

    for (name, template) in builtin_presets() {
        if *name == trimmed {
            return Ok(ResolvedAgent {
                name: (*name).to_string(),
                command_template: (*template).to_string(),
            });
        }
    }

    Ok(ResolvedAgent {
        name: trimmed.to_string(),
        command_template: trimmed.to_string(),
    })
}

pub fn detect_test_command(repo_root: &Path) -> Option<String> {
    if repo_root.join("Cargo.toml").is_file() {
        return Some("cargo test".to_string());
    }

    let package_json_path = repo_root.join("package.json");
    if package_json_path.is_file() {
        if let Ok(raw) = fs::read_to_string(&package_json_path) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(test_script) = val
                    .get("scripts")
                    .and_then(|s| s.get("test"))
                    .and_then(|t| t.as_str())
                {
                    let trimmed = test_script.trim();
                    if !trimmed.is_empty() && !trimmed.contains("no test specified") {
                        return Some("npm test".to_string());
                    }
                }
            }
        }
    }

    let python_markers = [
        "pyproject.toml",
        "pytest.ini",
        "setup.py",
        "requirements.txt",
    ];
    if python_markers.iter().any(|m| repo_root.join(m).is_file()) {
        return Some("pytest".to_string());
    }

    if repo_root.join("go.mod").is_file() {
        return Some("go test ./...".to_string());
    }

    None
}

pub fn resolve_test_command(
    cli_test: Option<&str>,
    no_test: bool,
    config: &DuelConfig,
    repo_root: &Path,
) -> Option<String> {
    if no_test {
        return None;
    }
    if let Some(cmd) = cli_test {
        let trimmed = cmd.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Some(cmd) = &config.test_command {
        let trimmed = cmd.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    detect_test_command(repo_root)
}

pub fn generate_init_template(repo_root: &Path) -> String {
    let detected = detect_test_command(repo_root);
    let test_line = match detected {
        Some(cmd) => format!("test_command = \"{}\"", cmd.replace('"', "\\\"")),
        None => "# test_command = \"cargo test\"".to_string(),
    };

    format!(
        r#"# duel configuration — https://github.com/hatimbenayad/duel
# Local-first parallel coding-agent A/B arena.

# Default contenders used when -a / -b are omitted from `duel run`
default_agent_a = "claude"
default_agent_b = "codex"

# Verification command run inside both worktrees after each agent exits.
# Comment out or remove to use auto-detection (cargo test, npm test, pytest, go test ./...).
{test_line}

# Per-agent execution timeout in seconds
timeout_secs = {DEFAULT_TIMEOUT_SECS}

# Automatically hydrate gitignored `.env*` files into both worktrees with
# non-colliding, TCP-verified port offsets (and rewrite localhost:<port> URLs).
auto_env_sync = true

# Optional explicit `.env*` files to hydrate (auto-discovers gitignored `.env*` if empty)
# env_files = [".env", ".env.local"]

# Optional port keys to offset per contender (defaults to PORT, API_PORT, VITE_PORT, etc.)
# port_keys = ["PORT", "API_PORT", "VITE_PORT"]

# Optional heavy directories to symlink/junction into both worktrees instead of copying
# symlinks = ["node_modules"]

# Additional gitignored files (relative to repo root) to copy verbatim into each worktree
copy_files = [
    # ".env.test",
]

# Custom or overridden agent presets.
# Use {{prompt}} where the task prompt should be substituted.
# Every spawned agent also receives DUEL_PROMPT, DUEL_CONTENDER, and DUEL_WORKTREE in its environment.
[agents.claude]
command = "claude -p {{prompt}} --dangerously-skip-permissions"

[agents.codex]
command = "codex exec --full-auto {{prompt}}"

[agents.opencode]
command = "opencode run {{prompt}}"

[agents.aider]
command = "aider --message {{prompt}} --yes-always --no-auto-commits"
"#
    )
}

/// Prepare a command template for execution, preferring direct argv spawning
/// when no shell operators are used and falling back to the platform shell
/// when pipes, redirections, chaining, or shell builtins are present.
pub fn prepare_agent_command(template: &str, prompt: &str) -> Result<PreparedCommand> {
    let trimmed = template.trim();
    if trimmed.is_empty() {
        bail!("agent command template is empty");
    }

    if needs_shell(trimmed) {
        return Ok(PreparedCommand::Shell {
            script: render_shell_template(trimmed),
        });
    }

    let tokens = tokenize_command(trimmed)?;
    if tokens.is_empty() {
        bail!("agent command template produced no executable tokens");
    }

    let program = tokens[0].replace(PROMPT_PLACEHOLDER, prompt);
    if is_platform_shell_builtin(&program) {
        return Ok(PreparedCommand::Shell {
            script: render_shell_template(trimmed),
        });
    }

    // Leading environment assignment like `FOO=bar cmd ...` requires a shell.
    if program.contains('=') && !program.contains('/') && !program.contains('\\') {
        return Ok(PreparedCommand::Shell {
            script: render_shell_template(trimmed),
        });
    }

    let args = tokens[1..]
        .iter()
        .map(|tok| tok.replace(PROMPT_PLACEHOLDER, prompt))
        .collect();

    Ok(PreparedCommand::Direct { program, args })
}

fn needs_shell(template: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = template.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '\\' if in_double => {
                if matches!(chars.peek(), Some('"') | Some('\\')) {
                    chars.next();
                }
            }
            '\n' | '\r' => return true,
            '|' | '>' | '<' | ';' | '&' | '`' if !in_single && !in_double => return true,
            '$' if !in_single && matches!(chars.peek(), Some('(')) => return true,
            _ => {}
        }
    }
    false
}

fn is_platform_shell_builtin(program: &str) -> bool {
    #[cfg(windows)]
    {
        matches!(
            program.to_ascii_lowercase().as_str(),
            "echo" | "set" | "dir" | "type" | "copy" | "del" | "mkdir" | "rmdir" | "cd" | "rem"
        )
    }
    #[cfg(not(windows))]
    {
        matches!(program, "export" | "unset" | "cd" | "eval" | "source" | ".")
    }
}

/// Replaces `{prompt}` with a safe environment-variable expansion (`DUEL_PROMPT`),
/// avoiding shell injection and quoting issues across platforms.
fn render_shell_template(template: &str) -> String {
    #[cfg(windows)]
    {
        // In cmd.exe, `%DUEL_PROMPT%` expands the DUEL_PROMPT environment variable.
        // If `{prompt}` was wrapped in single quotes in a cross-platform template,
        // replace with `"%DUEL_PROMPT%"` so cmd treats it as one argument.
        let step1 = template.replace("'{prompt}'", "\"%DUEL_PROMPT%\"");
        let step2 = step1.replace("\"{prompt}\"", "\"%DUEL_PROMPT%\"");
        step2.replace(PROMPT_PLACEHOLDER, "\"%DUEL_PROMPT%\"")
    }
    #[cfg(not(windows))]
    {
        let step1 = template.replace("'{prompt}'", "\"$DUEL_PROMPT\"");
        let step2 = step1.replace("\"{prompt}\"", "\"$DUEL_PROMPT\"");
        step2.replace(PROMPT_PLACEHOLDER, "\"$DUEL_PROMPT\"")
    }
}

/// Quote-aware tokenizer that preserves Windows backslashes (`C:\path\to\bin`)
/// while supporting single-quoted and double-quoted arguments.
fn tokenize_command(input: &str) -> Result<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                current.push(c);
            }
        } else if in_double {
            match c {
                '"' => in_double = false,
                '\\' if matches!(chars.peek(), Some('"') | Some('\\')) => {
                    if let Some(escaped) = chars.next() {
                        current.push(escaped);
                    }
                }
                _ => current.push(c),
            }
        } else {
            match c {
                c if c.is_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                '\'' => {
                    in_single = true;
                    in_token = true;
                }
                '"' => {
                    in_double = true;
                    in_token = true;
                }
                _ => {
                    current.push(c);
                    in_token = true;
                }
            }
        }
    }

    if in_single || in_double {
        bail!("unterminated quote in command template: {input}");
    }

    if in_token {
        tokens.push(current);
    }

    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn resolves_config_override_before_builtin_preset() {
        let mut cfg = DuelConfig::default();
        cfg.agents.insert(
            "claude".to_string(),
            AgentConfig {
                command: "claude -p {prompt} --model opus".to_string(),
            },
        );

        let resolved = resolve_agent("claude", &cfg).unwrap();
        assert_eq!(resolved.name, "claude");
        assert_eq!(resolved.command_template, "claude -p {prompt} --model opus");

        let codex = resolve_agent("codex", &cfg).unwrap();
        assert_eq!(codex.name, "codex");
        assert!(codex.command_template.contains("codex exec"));
    }

    #[test]
    fn resolves_custom_command_template() {
        let cfg = DuelConfig::default();
        let resolved = resolve_agent("my-agent --prompt {prompt}", &cfg).unwrap();
        assert_eq!(resolved.name, "my-agent --prompt {prompt}");
        assert_eq!(resolved.command_template, "my-agent --prompt {prompt}");
    }

    #[test]
    fn detects_test_commands_in_priority_order() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(detect_test_command(tmp.path()), None);

        fs::write(tmp.path().join("go.mod"), "module example.com/test\n").unwrap();
        assert_eq!(
            detect_test_command(tmp.path()),
            Some("go test ./...".to_string())
        );

        fs::write(tmp.path().join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
        assert_eq!(detect_test_command(tmp.path()), Some("pytest".to_string()));

        fs::write(
            tmp.path().join("package.json"),
            r#"{"scripts":{"test":"vitest run"}}"#,
        )
        .unwrap();
        assert_eq!(
            detect_test_command(tmp.path()),
            Some("npm test".to_string())
        );

        fs::write(tmp.path().join("Cargo.toml"), "[package]\nname='x'\n").unwrap();
        assert_eq!(
            detect_test_command(tmp.path()),
            Some("cargo test".to_string())
        );
    }

    #[test]
    fn ignores_default_npm_placeholder_test_script() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("package.json"),
            r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#,
        )
        .unwrap();
        assert_eq!(detect_test_command(tmp.path()), None);
    }

    #[test]
    fn prepares_direct_command_preserving_prompt_and_windows_paths() {
        let cmd = prepare_agent_command(
            r#"C:\tools\agent.exe -p {prompt} --flag "hello world""#,
            "fix the \"bug\" & add tests",
        )
        .unwrap();

        assert_eq!(
            cmd,
            PreparedCommand::Direct {
                program: r#"C:\tools\agent.exe"#.to_string(),
                args: vec![
                    "-p".to_string(),
                    "fix the \"bug\" & add tests".to_string(),
                    "--flag".to_string(),
                    "hello world".to_string(),
                ],
            }
        );
    }

    #[test]
    fn prepares_shell_command_when_redirection_present() {
        let cmd = prepare_agent_command("mytool {prompt} > out.txt", "hello").unwrap();
        match cmd {
            PreparedCommand::Shell { script } => {
                assert!(script.contains("DUEL_PROMPT"));
                assert!(script.contains("> out.txt"));
            }
            _ => panic!("expected shell command"),
        }
    }

    #[test]
    fn resolve_test_command_respects_no_test_and_precedence() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("Cargo.toml"), "[package]\nname='x'\n").unwrap();
        let cfg = DuelConfig {
            test_command: Some("cargo nextest run".to_string()),
            ..Default::default()
        };

        assert_eq!(resolve_test_command(None, true, &cfg, tmp.path()), None);
        assert_eq!(
            resolve_test_command(Some("cargo test --lib"), false, &cfg, tmp.path()),
            Some("cargo test --lib".to_string())
        );
        assert_eq!(
            resolve_test_command(None, false, &cfg, tmp.path()),
            Some("cargo nextest run".to_string())
        );
    }
}
