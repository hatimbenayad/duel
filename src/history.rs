use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::runner::{ContenderResult, DuelOutcome, TestStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Winner {
    A,
    B,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContenderRecord {
    pub name: String,
    pub command: String,
    pub agent_exit_code: Option<i32>,
    pub timed_out: bool,
    pub test_passed: Option<bool>,
    pub files_changed: usize,
    pub insertions: usize,
    pub deletions: usize,
    pub agent_duration_ms: u64,
    pub test_duration_ms: u64,
    pub total_duration_ms: u64,
}

impl From<&ContenderResult> for ContenderRecord {
    fn from(res: &ContenderResult) -> Self {
        let test_passed = match res.test_status {
            TestStatus::Passed => Some(true),
            TestStatus::Failed | TestStatus::TimedOut => Some(false),
            TestStatus::Skipped => None,
        };
        Self {
            name: res.agent_name.clone(),
            command: res.command_template.clone(),
            agent_exit_code: res.agent_exit_code,
            timed_out: res.agent_timed_out,
            test_passed,
            files_changed: res.diff.files_changed,
            insertions: res.diff.insertions,
            deletions: res.diff.deletions,
            agent_duration_ms: res.agent_duration.as_millis() as u64,
            test_duration_ms: res.test_duration.as_millis() as u64,
            total_duration_ms: res.total_duration.as_millis() as u64,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuelRecord {
    pub run_id: String,
    pub timestamp: DateTime<Utc>,
    pub prompt: String,
    pub base_commit: String,
    pub blind: bool,
    pub test_command: Option<String>,
    pub agent_a: ContenderRecord,
    pub agent_b: ContenderRecord,
    pub winner: Option<Winner>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaderboardRow {
    pub agent: String,
    pub wins: usize,
    pub losses: usize,
    pub duels: usize,
    pub tests_passed: usize,
    pub tests_run: usize,
    pub pass_rate: Option<f64>,
    pub avg_diff_lines: f64,
    pub avg_time_secs: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryReport {
    pub total_duels: usize,
    pub leaderboard: Vec<LeaderboardRow>,
    pub recent_runs: Vec<DuelRecord>,
}

pub fn record_from_outcome(outcome: &DuelOutcome, winner: Option<Winner>) -> DuelRecord {
    DuelRecord {
        run_id: outcome.run_id.clone(),
        timestamp: Utc::now(),
        prompt: outcome.prompt.clone(),
        base_commit: outcome.base_commit.clone(),
        blind: outcome.blind,
        test_command: outcome.test_command.clone(),
        agent_a: ContenderRecord::from(&outcome.contender_a),
        agent_b: ContenderRecord::from(&outcome.contender_b),
        winner,
    }
}

pub fn append_record(history_path: &Path, record: &DuelRecord) -> Result<()> {
    if let Some(parent) = history_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create history directory {}", parent.display()))?;
    }

    let mut line = serde_json::to_string(record).context("failed to serialize duel record")?;
    line.push('\n');

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(history_path)
        .with_context(|| format!("failed to open {}", history_path.display()))?;

    file.write_all(line.as_bytes())
        .with_context(|| format!("failed to write to {}", history_path.display()))?;
    Ok(())
}

pub fn load_records(history_path: &Path, limit: Option<usize>) -> Result<Vec<DuelRecord>> {
    if !history_path.exists() {
        return Ok(Vec::new());
    }

    let raw = fs::read_to_string(history_path)
        .with_context(|| format!("failed to read {}", history_path.display()))?;

    let mut records = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: DuelRecord = serde_json::from_str(trimmed).with_context(|| {
            format!(
                "corrupted JSONL record at {}:{}",
                history_path.display(),
                idx + 1
            )
        })?;
        records.push(rec);
    }

    if let Some(n) = limit {
        if records.len() > n {
            records = records.split_off(records.len() - n);
        }
    }

    Ok(records)
}

#[derive(Default)]
struct AgentAccum {
    wins: usize,
    losses: usize,
    duels: usize,
    tests_passed: usize,
    tests_run: usize,
    total_diff_lines: u64,
    total_time_ms: u64,
}

pub fn aggregate_leaderboard(records: &[DuelRecord]) -> Vec<LeaderboardRow> {
    let mut map: BTreeMap<String, AgentAccum> = BTreeMap::new();

    for rec in records {
        let pairs = [
            (
                &rec.agent_a,
                rec.winner == Some(Winner::A),
                rec.winner == Some(Winner::B),
            ),
            (
                &rec.agent_b,
                rec.winner == Some(Winner::B),
                rec.winner == Some(Winner::A),
            ),
        ];

        for (contender, won, lost) in pairs {
            let acc = map.entry(contender.name.clone()).or_default();
            acc.duels += 1;
            if won {
                acc.wins += 1;
            }
            if lost {
                acc.losses += 1;
            }
            if let Some(passed) = contender.test_passed {
                acc.tests_run += 1;
                if passed {
                    acc.tests_passed += 1;
                }
            }
            acc.total_diff_lines += (contender.insertions + contender.deletions) as u64;
            acc.total_time_ms += contender.total_duration_ms;
        }
    }

    let mut rows: Vec<LeaderboardRow> = map
        .into_iter()
        .map(|(agent, acc)| {
            let pass_rate = if acc.tests_run > 0 {
                Some((acc.tests_passed as f64 / acc.tests_run as f64) * 100.0)
            } else {
                None
            };
            let avg_diff_lines = if acc.duels > 0 {
                acc.total_diff_lines as f64 / acc.duels as f64
            } else {
                0.0
            };
            let avg_time_secs = if acc.duels > 0 {
                (acc.total_time_ms as f64 / 1000.0) / acc.duels as f64
            } else {
                0.0
            };

            LeaderboardRow {
                agent,
                wins: acc.wins,
                losses: acc.losses,
                duels: acc.duels,
                tests_passed: acc.tests_passed,
                tests_run: acc.tests_run,
                pass_rate,
                avg_diff_lines,
                avg_time_secs,
            }
        })
        .collect();

    rows.sort_by(|a, b| {
        let win_rate_a = win_rate(a);
        let win_rate_b = win_rate(b);
        win_rate_b
            .partial_cmp(&win_rate_a)
            .unwrap_or(Ordering::Equal)
            .then_with(|| b.wins.cmp(&a.wins))
            .then_with(|| {
                b.pass_rate
                    .unwrap_or(-1.0)
                    .partial_cmp(&a.pass_rate.unwrap_or(-1.0))
                    .unwrap_or(Ordering::Equal)
            })
            .then_with(|| {
                a.avg_time_secs
                    .partial_cmp(&b.avg_time_secs)
                    .unwrap_or(Ordering::Equal)
            })
            .then_with(|| a.agent.cmp(&b.agent))
    });

    rows
}

fn win_rate(row: &LeaderboardRow) -> f64 {
    let decided = row.wins + row.losses;
    if decided == 0 {
        -1.0
    } else {
        row.wins as f64 / decided as f64
    }
}

pub fn format_leaderboard_table(
    rows: &[LeaderboardRow],
    total_duels: usize,
    use_color: bool,
) -> String {
    if rows.is_empty() {
        return "No duel history recorded yet. Run `duel run \"<prompt>\" -a <agent1> -b <agent2>` to start your first duel.\n".to_string();
    }

    let (bold, dim, blue, gold, reset) = if use_color {
        ("\x1b[1m", "\x1b[2m", "\x1b[34m", "\x1b[33m", "\x1b[0m")
    } else {
        ("", "", "", "", "")
    };

    let headers = [
        "Agent",
        "Wins",
        "Losses",
        "Pass Rate",
        "Avg Diff Lines",
        "Avg Time",
    ];

    let formatted_rows: Vec<[String; 6]> = rows
        .iter()
        .map(|r| {
            let pass_str = match r.pass_rate {
                Some(pct) => format!("{pct:.0}% ({}/{})", r.tests_passed, r.tests_run),
                None => "N/A".to_string(),
            };
            [
                r.agent.clone(),
                r.wins.to_string(),
                r.losses.to_string(),
                pass_str,
                format!("{:.1}", r.avg_diff_lines),
                format!("{:.1}s", r.avg_time_secs),
            ]
        })
        .collect();

    let mut widths = headers.map(str::len);
    for row in &formatted_rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.len());
        }
    }

    let mut out = String::new();
    out.push_str(&format!(
        "{bold}{blue}DUEL LEADERBOARD{reset} {dim}({total_duels} local duel{}){reset}\n\n",
        if total_duels == 1 { "" } else { "s" }
    ));

    // Header line
    out.push_str(&format!(
        "{bold}{:<w0$} | {:>w1$} | {:>w2$} | {:>w3$} | {:>w4$} | {:>w5$}{reset}\n",
        headers[0],
        headers[1],
        headers[2],
        headers[3],
        headers[4],
        headers[5],
        w0 = widths[0],
        w1 = widths[1],
        w2 = widths[2],
        w3 = widths[3],
        w4 = widths[4],
        w5 = widths[5],
    ));

    // Separator
    out.push_str(&format!(
        "{dim}{:-<w0$}-+-{:-<w1$}-+-{:-<w2$}-+-{:-<w3$}-+-{:-<w4$}-+-{:-<w5$}{reset}\n",
        "",
        "",
        "",
        "",
        "",
        "",
        w0 = widths[0],
        w1 = widths[1],
        w2 = widths[2],
        w3 = widths[3],
        w4 = widths[4],
        w5 = widths[5],
    ));

    for (idx, row) in formatted_rows.iter().enumerate() {
        let name_style = if idx == 0 { gold } else { "" };
        out.push_str(&format!(
            "{name_style}{:<w0$}{reset} | {:>w1$} | {:>w2$} | {:>w3$} | {:>w4$} | {:>w5$}\n",
            row[0],
            row[1],
            row[2],
            row[3],
            row[4],
            row[5],
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
            w4 = widths[4],
            w5 = widths[5],
        ));
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_contender(
        name: &str,
        passed: Option<bool>,
        ins: usize,
        del: usize,
        ms: u64,
    ) -> ContenderRecord {
        ContenderRecord {
            name: name.to_string(),
            command: format!("{name} {{prompt}}"),
            agent_exit_code: Some(0),
            timed_out: false,
            test_passed: passed,
            files_changed: 1,
            insertions: ins,
            deletions: del,
            agent_duration_ms: ms,
            test_duration_ms: 0,
            total_duration_ms: ms,
        }
    }

    fn sample_record(id: &str, winner: Option<Winner>) -> DuelRecord {
        DuelRecord {
            run_id: id.to_string(),
            timestamp: Utc::now(),
            prompt: "implement feature".to_string(),
            base_commit: "abc1234".to_string(),
            blind: false,
            test_command: Some("cargo test".to_string()),
            agent_a: sample_contender("claude", Some(true), 20, 5, 10_000),
            agent_b: sample_contender("codex", Some(false), 40, 10, 15_000),
            winner,
        }
    }

    #[test]
    fn appends_loads_and_respects_limit() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("duel").join("history.jsonl");

        append_record(&path, &sample_record("r1", Some(Winner::A))).unwrap();
        append_record(&path, &sample_record("r2", Some(Winner::B))).unwrap();
        append_record(&path, &sample_record("r3", None)).unwrap();

        let all = load_records(&path, None).unwrap();
        assert_eq!(all.len(), 3);

        let last_two = load_records(&path, Some(2)).unwrap();
        assert_eq!(last_two.len(), 2);
        assert_eq!(last_two[0].run_id, "r2");
        assert_eq!(last_two[1].run_id, "r3");
    }

    #[test]
    fn aggregates_leaderboard_accurately() {
        let records = vec![
            sample_record("r1", Some(Winner::A)),
            sample_record("r2", Some(Winner::A)),
            sample_record("r3", Some(Winner::B)),
            sample_record("r4", None),
        ];

        let rows = aggregate_leaderboard(&records);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].agent, "claude");
        assert_eq!(rows[0].wins, 2);
        assert_eq!(rows[0].losses, 1);
        assert_eq!(rows[0].duels, 4);
        assert_eq!(rows[0].pass_rate, Some(100.0));
        assert!((rows[0].avg_diff_lines - 25.0).abs() < 0.01);
        assert!((rows[0].avg_time_secs - 10.0).abs() < 0.01);

        assert_eq!(rows[1].agent, "codex");
        assert_eq!(rows[1].wins, 1);
        assert_eq!(rows[1].losses, 2);
        assert_eq!(rows[1].pass_rate, Some(0.0));
        assert!((rows[1].avg_diff_lines - 50.0).abs() < 0.01);

        let table = format_leaderboard_table(&rows, records.len(), false);
        assert!(table.contains("Agent"));
        assert!(table.contains("Pass Rate"));
        assert!(table.contains("Avg Diff Lines"));
        assert!(table.contains("claude"));
        assert!(table.contains("codex"));
    }
}
