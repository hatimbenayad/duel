use clap::{Args, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "duel",
    version,
    about = "Parallel coding-agent A/B arena in isolated git worktrees",
    long_about = "Pit two AI coding agents head-to-head on your real repository in isolated temporary git worktrees, verify both with your test suite, compare side-by-side, and cleanly apply the winner."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Run two coding agents head-to-head on the same prompt
    Run(RunArgs),
    /// Generate a commented .duel.toml configuration file in the project root
    Init(InitArgs),
    /// Display a win-rate leaderboard across past local duels
    History(HistoryArgs),
    /// Remove leftover temporary duel worktrees and prune git metadata
    Clean,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Task prompt sent to both contenders
    pub prompt: String,

    /// First contender (preset name, .duel.toml agent, or command template with {prompt})
    #[arg(short = 'a', long = "agent-a", value_name = "SPEC")]
    pub agent_a: Option<String>,

    /// Second contender (preset name, .duel.toml agent, or command template with {prompt})
    #[arg(short = 'b', long = "agent-b", value_name = "SPEC")]
    pub agent_b: Option<String>,

    /// Verification test command to run in both worktrees (auto-detected if omitted)
    #[arg(
        short = 't',
        long = "test",
        value_name = "CMD",
        conflicts_with = "no_test"
    )]
    pub test: Option<String>,

    /// Skip automated verification tests
    #[arg(long = "no-test")]
    pub no_test: bool,

    /// Per-agent execution timeout in seconds (default: 300 or .duel.toml)
    #[arg(long = "timeout", value_name = "SECS")]
    pub timeout: Option<u64>,

    /// Hide agent names (Contender A vs Contender B) until after you pick a winner
    #[arg(long = "blind")]
    pub blind: bool,

    /// Print a Markdown/ANSI scorecard to stdout and exit without opening the TUI
    #[arg(long = "no-tui")]
    pub no_tui: bool,

    /// Proceed even if the main working tree has uncommitted changes
    #[arg(long = "allow-dirty")]
    pub allow_dirty: bool,

    /// Disable automatic gitignored .env* hydration and port rewriting into worktrees
    #[arg(long = "no-env-sync")]
    pub no_env_sync: bool,

    /// Explicit port offset for Contender A (auto-allocated if omitted)
    #[arg(long = "port-offset-a", value_name = "OFFSET")]
    pub port_offset_a: Option<u16>,

    /// Explicit port offset for Contender B (auto-allocated if omitted)
    #[arg(long = "port-offset-b", value_name = "OFFSET")]
    pub port_offset_b: Option<u16>,
}

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Overwrite an existing .duel.toml file
    #[arg(short = 'f', long = "force")]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct HistoryArgs {
    /// Only aggregate the most recent N duels
    #[arg(short = 'n', long = "limit", value_name = "N")]
    pub limit: Option<usize>,

    /// Emit structured JSON instead of a formatted table
    #[arg(long = "json")]
    pub json: bool,
}
