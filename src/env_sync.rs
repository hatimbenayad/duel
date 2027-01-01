use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};

use crate::ports::{PortAllocation, DEFAULT_PORT_KEYS};

const CANDIDATE_ENV_FILES: &[&str] = &[
    ".env",
    ".env.local",
    ".env.development",
    ".env.development.local",
    ".env.test",
    ".env.test.local",
];

#[derive(Debug, Clone)]
pub struct HydrateOptions {
    pub managed_port_keys: BTreeSet<String>,
    pub port_offset: u16,
    pub allocated_ports: BTreeMap<String, u16>,
    pub port_rewrite_map: BTreeMap<u16, u16>,
}

impl HydrateOptions {
    pub fn from_allocation(alloc: &PortAllocation, managed_port_keys: BTreeSet<String>) -> Self {
        Self {
            managed_port_keys,
            port_offset: alloc.port_offset,
            allocated_ports: alloc.ports.clone(),
            port_rewrite_map: alloc.port_rewrite_map(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct HydrateStats {
    pub files_written: usize,
    pub port_keys_rewritten: usize,
    pub urls_rewritten: usize,
    pub symlinks_created: usize,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuoteStyle {
    None,
    Single,
    Double,
}

struct ParsedLine<'a> {
    prefix: &'a str,
    key: &'a str,
    quote: QuoteStyle,
    value: &'a str,
    suffix: &'a str,
}

/// Discover gitignored `.env*` files at the repository root (unless `configured_files` is non-empty).
/// Only gitignored files are auto-discovered so hydrated secrets can never leak into a winner diff.
pub fn discover_env_files(repo_root: &Path, configured_files: &[String]) -> Vec<PathBuf> {
    if !configured_files.is_empty() {
        return configured_files
            .iter()
            .map(PathBuf::from)
            .filter(|rel| repo_root.join(rel).is_file())
            .collect();
    }

    let mut found = Vec::new();
    for name in CANDIDATE_ENV_FILES {
        let rel = PathBuf::from(name);
        if repo_root.join(&rel).is_file() && is_gitignored(repo_root, name) {
            found.push(rel);
        }
    }
    found
}

fn is_gitignored(repo_root: &Path, rel: &str) -> bool {
    Command::new("git")
        .current_dir(repo_root)
        .args(["check-ignore", "-q", rel])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Resolve the set of managed port keys (defaults merged with any user-configured keys).
pub fn resolve_managed_port_keys(configured_keys: &[String]) -> BTreeSet<String> {
    if !configured_keys.is_empty() {
        return configured_keys.iter().cloned().collect();
    }
    DEFAULT_PORT_KEYS.iter().map(|s| (*s).to_string()).collect()
}

/// Scan discovered `.env*` files in `repo_root` to collect base `KEY -> port` mappings.
pub fn collect_base_ports(
    repo_root: &Path,
    env_files: &[PathBuf],
    managed_keys: &BTreeSet<String>,
) -> BTreeMap<String, u16> {
    let mut base_ports = BTreeMap::new();
    for rel in env_files {
        let path = repo_root.join(rel);
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        for (key, value) in extract_env_entries(&content) {
            if managed_keys.contains(&key) {
                if let Ok(port) = value.trim().parse::<u16>() {
                    if port > 0 {
                        base_ports.insert(key, port);
                    }
                }
            }
        }
    }
    base_ports
}

/// Extract `(KEY, value)` entries from `.env` text.
pub fn extract_env_entries(content: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    for (line, _) in split_lines_preserving_endings(content) {
        if let Some(parsed) = parse_env_line(line) {
            entries.push((parsed.key.to_string(), parsed.value.to_string()));
        }
    }
    entries
}

/// Hydrate `.env*` files and configured symlinks from `primary_worktree` into `target_worktree`.
pub fn hydrate_worktree(
    primary_worktree: &Path,
    target_worktree: &Path,
    env_files: &[PathBuf],
    symlinks: &[String],
    opts: &HydrateOptions,
) -> Result<HydrateStats> {
    let mut stats = HydrateStats::default();

    for rel in env_files {
        let src = primary_worktree.join(rel);
        if !src.is_file() {
            continue;
        }
        let dst = target_worktree.join(rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create directory {}", parent.display()))?;
        }

        let content = fs::read_to_string(&src)
            .with_context(|| format!("failed to read {}", src.display()))?;
        let (hydrated, ports_changed, urls_changed) = hydrate_env_content(&content, opts);

        fs::write(&dst, hydrated).with_context(|| format!("failed to write {}", dst.display()))?;

        stats.files_written += 1;
        stats.port_keys_rewritten += ports_changed;
        stats.urls_rewritten += urls_changed;
    }

    for link_rel in symlinks {
        let src = primary_worktree.join(link_rel);
        let dst = target_worktree.join(link_rel);
        if !src.exists() {
            stats.warnings.push(format!(
                "symlink source '{}' not found in repo root; skipped",
                link_rel
            ));
            continue;
        }
        if dst.exists() || dst.symlink_metadata().is_ok() {
            continue;
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        match create_symlink(&src, &dst) {
            Ok(()) => stats.symlinks_created += 1,
            Err(err) => stats
                .warnings
                .push(format!("failed to symlink '{}': {}", link_rel, err)),
        }
    }

    Ok(stats)
}

/// Safely unlink configured symlinks/junctions in a worktree before `git worktree remove`.
pub fn cleanup_worktree_symlinks(worktree_path: &Path, symlinks: &[String]) {
    for link_rel in symlinks {
        let dst = worktree_path.join(link_rel);
        let Ok(meta) = fs::symlink_metadata(&dst) else {
            continue;
        };

        #[cfg(unix)]
        {
            if meta.file_type().is_symlink() {
                let _ = fs::remove_file(&dst);
            }
        }

        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

            let attrs = meta.file_attributes();
            let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
            let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;

            if is_reparse || meta.file_type().is_symlink() {
                if is_dir {
                    let _ = fs::remove_dir(&dst);
                } else {
                    let _ = fs::remove_file(&dst);
                }
            }
        }
    }
}

/// Deterministically rewrite port keys and managed `localhost`/`127.0.0.1` URLs
/// while preserving comments, blank lines, ordering, line endings, quotes, and inline comments.
pub fn hydrate_env_content(content: &str, opts: &HydrateOptions) -> (String, usize, usize) {
    let lines = split_lines_preserving_endings(content);

    let mut effective_port_map = opts.port_rewrite_map.clone();
    for (line, _) in &lines {
        if let Some(parsed) = parse_env_line(line) {
            if opts.managed_port_keys.contains(parsed.key) {
                if let Ok(old_port) = parsed.value.trim().parse::<u16>() {
                    if let Some(target_port) = opts
                        .allocated_ports
                        .get(parsed.key)
                        .copied()
                        .or_else(|| old_port.checked_add(opts.port_offset))
                    {
                        effective_port_map.entry(old_port).or_insert(target_port);
                    }
                }
            }
        }
    }

    let mut out = String::with_capacity(content.len() + 32);
    let mut ports_rewritten = 0usize;
    let mut urls_rewritten = 0usize;

    for (line, ending) in &lines {
        if let Some(parsed) = parse_env_line(line) {
            let mut new_value = parsed.value.to_string();
            let mut modified = false;

            if opts.managed_port_keys.contains(parsed.key) {
                if let Ok(old_port) = parsed.value.trim().parse::<u16>() {
                    let target_port = opts
                        .allocated_ports
                        .get(parsed.key)
                        .copied()
                        .or_else(|| opts.port_rewrite_map.get(&old_port).copied())
                        .or_else(|| old_port.checked_add(opts.port_offset));

                    if let Some(new_port) = target_port {
                        if new_port != old_port {
                            new_value = new_port.to_string();
                            ports_rewritten += 1;
                            modified = true;
                        }
                    }
                }
            } else if !effective_port_map.is_empty() {
                let (rewritten, count) = rewrite_localhost_urls(parsed.value, &effective_port_map);
                if count > 0 {
                    new_value = rewritten;
                    urls_rewritten += count;
                    modified = true;
                }
            }

            if modified {
                write_rebuilt_line(&mut out, &parsed, &new_value, ending);
            } else {
                out.push_str(line);
                out.push_str(ending);
            }
        } else {
            out.push_str(line);
            out.push_str(ending);
        }
    }

    (out, ports_rewritten, urls_rewritten)
}

/// Rewrite `localhost:<port>` and `127.0.0.1:<port>` occurrences for managed ports only.
pub fn rewrite_localhost_urls(input: &str, port_map: &BTreeMap<u16, u16>) -> (String, usize) {
    if port_map.is_empty() {
        return (input.to_string(), 0);
    }

    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut replacements = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        let host_len = if starts_with_ignore_ascii_case(&bytes[i..], b"localhost:") {
            Some("localhost:".len())
        } else if bytes[i..].starts_with(b"127.0.0.1:") {
            Some("127.0.0.1:".len())
        } else {
            None
        };

        let valid_left_boundary = i == 0 || !is_host_char(bytes[i - 1]);

        if let (Some(hlen), true) = (host_len, valid_left_boundary) {
            let port_start = i + hlen;
            let mut port_end = port_start;
            while port_end < bytes.len() && bytes[port_end].is_ascii_digit() {
                port_end += 1;
            }

            if port_end > port_start {
                if let Ok(old_port) = input[port_start..port_end].parse::<u16>() {
                    if let Some(&new_port) = port_map.get(&old_port) {
                        out.push_str(&input[i..port_start]);
                        out.push_str(&new_port.to_string());
                        if new_port != old_port {
                            replacements += 1;
                        }
                        i = port_end;
                        continue;
                    }
                }
            }
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    (out, replacements)
}

fn write_rebuilt_line(out: &mut String, parsed: &ParsedLine<'_>, new_value: &str, ending: &str) {
    out.push_str(parsed.prefix);
    match parsed.quote {
        QuoteStyle::None => out.push_str(new_value),
        QuoteStyle::Single => {
            out.push('\'');
            out.push_str(new_value);
            out.push('\'');
        }
        QuoteStyle::Double => {
            out.push('"');
            out.push_str(new_value);
            out.push('"');
        }
    }
    out.push_str(parsed.suffix);
    out.push_str(ending);
}

fn parse_env_line(line: &str) -> Option<ParsedLine<'_>> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }

    let after_export = if let Some(rest) = trimmed.strip_prefix("export") {
        let ws_rest = rest.trim_start_matches([' ', '\t']);
        if ws_rest.len() < rest.len() {
            ws_rest
        } else {
            trimmed
        }
    } else {
        trimmed
    };

    let key_offset = line.len() - after_export.len();
    let eq_rel = after_export.find('=')?;
    let key_raw = &after_export[..eq_rel];
    let key = key_raw.trim_end_matches([' ', '\t']);
    if !is_valid_env_key(key) {
        return None;
    }

    let eq_abs = key_offset + eq_rel;
    let after_eq = &line[eq_abs + 1..];
    let rhs_ws = after_eq.len() - after_eq.trim_start_matches([' ', '\t']).len();
    let val_start = eq_abs + 1 + rhs_ws;
    let rhs = &line[val_start..];
    let prefix = &line[..val_start];

    if let Some(inner_and_rest) = rhs.strip_prefix('"') {
        let mut escaped = false;
        let mut close_idx = None;
        for (idx, ch) in inner_and_rest.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                close_idx = Some(idx);
                break;
            }
        }
        let close = close_idx?;
        let value = &inner_and_rest[..close];
        let suffix = &inner_and_rest[close + 1..];
        return Some(ParsedLine {
            prefix,
            key,
            quote: QuoteStyle::Double,
            value,
            suffix,
        });
    }

    if let Some(inner_and_rest) = rhs.strip_prefix('\'') {
        let close = inner_and_rest.find('\'')?;
        let value = &inner_and_rest[..close];
        let suffix = &inner_and_rest[close + 1..];
        return Some(ParsedLine {
            prefix,
            key,
            quote: QuoteStyle::Single,
            value,
            suffix,
        });
    }

    let mut comment_pos = None;
    let rhs_bytes = rhs.as_bytes();
    for (idx, &b) in rhs_bytes.iter().enumerate() {
        if b == b'#' && (idx == 0 || rhs_bytes[idx - 1] == b' ' || rhs_bytes[idx - 1] == b'\t') {
            comment_pos = Some(idx);
            break;
        }
    }

    let raw_val = match comment_pos {
        Some(pos) => &rhs[..pos],
        None => rhs,
    };
    let trimmed_val = raw_val.trim_end_matches([' ', '\t']);
    let suffix = &rhs[trimmed_val.len()..];

    Some(ParsedLine {
        prefix,
        key,
        quote: QuoteStyle::None,
        value: trimmed_val,
        suffix,
    })
}

fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_host_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-'
}

fn starts_with_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len() && haystack[..needle.len()].eq_ignore_ascii_case(needle)
}

fn split_lines_preserving_endings(content: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    let bytes = content.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'\n' {
            if i > start && bytes[i - 1] == b'\r' {
                out.push((&content[start..i - 1], "\r\n"));
            } else {
                out.push((&content[start..i], "\n"));
            }
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }

    if start < bytes.len() {
        out.push((&content[start..], ""));
    }

    out
}

fn create_symlink(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, dst)?;
        Ok(())
    }

    #[cfg(windows)]
    {
        if src.is_dir() {
            match std::os::windows::fs::symlink_dir(src, dst) {
                Ok(()) => Ok(()),
                Err(_) => {
                    let status = Command::new("cmd")
                        .args(["/C", "mklink", "/J"])
                        .arg(dst)
                        .arg(src)
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status()?;
                    if status.success() {
                        Ok(())
                    } else {
                        anyhow::bail!("unable to create directory symlink or junction");
                    }
                }
            }
        } else {
            std::os::windows::fs::symlink_file(src, dst).or_else(|_| {
                fs::hard_link(src, dst)
                    .map_err(|e| anyhow::anyhow!("symlink and hard_link both failed: {e}"))
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_formatting_and_rewrites_managed_ports_and_urls_only() {
        let input = "\
# Web & API config
PORT=3000 # primary web port
export API_PORT = \"8080\"  # backend api
NEXT_PUBLIC_APP_URL=\"http://localhost:3000/dashboard\"
CORS_ORIGINS='http://localhost:3000,http://127.0.0.1:8080'
DATABASE_URL=\"postgres://user:pass@localhost:5432/mydb\"
SECRET_WITH_HASH=abc#12345
";
        let opts = HydrateOptions {
            managed_port_keys: BTreeSet::from(["PORT".to_string(), "API_PORT".to_string()]),
            port_offset: 2,
            allocated_ports: BTreeMap::from([
                ("PORT".to_string(), 3002),
                ("API_PORT".to_string(), 8082),
            ]),
            port_rewrite_map: BTreeMap::from([(3000, 3002), (8080, 8082)]),
        };

        let (result, ports_changed, urls_changed) = hydrate_env_content(input, &opts);

        assert!(result.contains("PORT=3002 # primary web port\n"));
        assert!(result.contains("export API_PORT = \"8082\"  # backend api\n"));
        assert!(result.contains("NEXT_PUBLIC_APP_URL=\"http://localhost:3002/dashboard\"\n"));
        assert!(result.contains("CORS_ORIGINS='http://localhost:3002,http://127.0.0.1:8082'\n"));
        // Non-managed Postgres port 5432 must remain untouched.
        assert!(result.contains("DATABASE_URL=\"postgres://user:pass@localhost:5432/mydb\"\n"));
        assert!(result.contains("SECRET_WITH_HASH=abc#12345\n"));
        assert_eq!(ports_changed, 2);
        assert_eq!(urls_changed, 3);
    }
}
