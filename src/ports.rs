use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::net::{Ipv4Addr, TcpListener};

use anyhow::{bail, Result};

const MAX_AUTO_SLOT: u16 = 10_000;

/// Default `.env` keys treated as shiftable local service ports unless overridden in `.duel.toml`.
pub const DEFAULT_PORT_KEYS: &[&str] = &[
    "PORT",
    "WEB_PORT",
    "API_PORT",
    "VITE_PORT",
    "APP_PORT",
    "FRONTEND_PORT",
    "BACKEND_PORT",
    "NEXT_PUBLIC_PORT",
];

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PortAllocation {
    pub slot: u16,
    pub port_offset: u16,
    pub base_ports: BTreeMap<String, u16>,
    pub ports: BTreeMap<String, u16>,
}

impl PortAllocation {
    /// Build a map from managed `base_port -> allocated_port` for localhost URL rewriting.
    pub fn port_rewrite_map(&self) -> BTreeMap<u16, u16> {
        let mut map = BTreeMap::new();
        for (key, &base) in &self.base_ports {
            if let Some(&allocated) = self.ports.get(key) {
                map.insert(base, allocated);
            }
        }
        map
    }

    /// Pick the most intuitive primary preview URL from allocated ports.
    pub fn preview_url(&self) -> Option<String> {
        for preferred in [
            "PORT",
            "WEB_PORT",
            "VITE_PORT",
            "APP_PORT",
            "FRONTEND_PORT",
            "API_PORT",
        ] {
            if let Some(&port) = self.ports.get(preferred) {
                return Some(format!("http://localhost:{port}"));
            }
        }
        self.ports
            .values()
            .next()
            .map(|&port| format!("http://localhost:{port}"))
    }
}

/// Verify a port is currently free to bind on `127.0.0.1`.
pub fn is_port_free(port: u16) -> bool {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok()
}

/// Compute shifted ports for a given `offset`.
pub fn compute_ports_for_offset(
    base_ports: &BTreeMap<String, u16>,
    offset: u16,
) -> Result<BTreeMap<String, u16>> {
    let mut ports = BTreeMap::new();
    for (key, &base) in base_ports {
        let shifted = base.checked_add(offset).ok_or_else(|| {
            anyhow::anyhow!("port overflow computing {key} ({base} + {offset} > 65535)")
        })?;
        ports.insert(key.clone(), shifted);
    }
    Ok(ports)
}

/// Allocate two disjoint, verified-free port slots (one for Contender A, one for Contender B)
/// so parallel dev servers and E2E test suites never collide on `localhost`.
pub fn allocate_contender_pair(
    base_ports: &BTreeMap<String, u16>,
    explicit_offset_a: Option<u16>,
    explicit_offset_b: Option<u16>,
) -> Result<(PortAllocation, PortAllocation)> {
    allocate_contender_pair_with_probe(
        base_ports,
        explicit_offset_a,
        explicit_offset_b,
        is_port_free,
    )
}

pub fn allocate_contender_pair_with_probe<F>(
    base_ports: &BTreeMap<String, u16>,
    explicit_offset_a: Option<u16>,
    explicit_offset_b: Option<u16>,
    probe_free: F,
) -> Result<(PortAllocation, PortAllocation)>
where
    F: Fn(u16) -> bool,
{
    let effective_base = if base_ports.is_empty() {
        BTreeMap::from([("PORT".to_string(), 3000u16)])
    } else {
        base_ports.clone()
    };

    let mut used_slots = HashSet::new();
    let mut occupied_ports: HashSet<u16> = effective_base.values().copied().collect();

    let alloc_a = allocate_slot_with_probe(
        &effective_base,
        &used_slots,
        &occupied_ports,
        explicit_offset_a,
        &probe_free,
    )?;
    used_slots.insert(alloc_a.slot);
    occupied_ports.extend(alloc_a.ports.values().copied());

    let alloc_b = allocate_slot_with_probe(
        &effective_base,
        &used_slots,
        &occupied_ports,
        explicit_offset_b,
        &probe_free,
    )?;

    Ok((alloc_a, alloc_b))
}

pub fn allocate_slot_with_probe<F>(
    base_ports: &BTreeMap<String, u16>,
    used_slots: &HashSet<u16>,
    occupied_ports: &HashSet<u16>,
    explicit_offset: Option<u16>,
    probe_free: &F,
) -> Result<PortAllocation>
where
    F: Fn(u16) -> bool,
{
    if let Some(offset) = explicit_offset {
        if offset == 0 {
            bail!("port offset must be >= 1 to avoid colliding with primary worktree ports");
        }
        let ports = compute_ports_for_offset(base_ports, offset)?;
        let unique: BTreeSet<u16> = ports.values().copied().collect();

        for &port in &unique {
            if occupied_ports.contains(&port) {
                bail!(
                    "port {port} (offset +{offset}) collides with another active slot or base port"
                );
            }
            if !probe_free(port) {
                bail!("port {port} (offset +{offset}) is currently in use on 127.0.0.1");
            }
        }

        return Ok(PortAllocation {
            slot: offset,
            port_offset: offset,
            base_ports: base_ports.clone(),
            ports,
        });
    }

    for slot in 1..=MAX_AUTO_SLOT {
        if used_slots.contains(&slot) {
            continue;
        }
        let Ok(ports) = compute_ports_for_offset(base_ports, slot) else {
            break;
        };
        let unique: BTreeSet<u16> = ports.values().copied().collect();
        let all_available = unique
            .iter()
            .all(|&port| !occupied_ports.contains(&port) && probe_free(port));

        if all_available {
            return Ok(PortAllocation {
                slot,
                port_offset: slot,
                base_ports: base_ports.clone(),
                ports,
            });
        }
    }

    bail!("unable to find an available port slot within offsets 1..={MAX_AUTO_SLOT}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocates_disjoint_slots_for_contender_pair_skipping_busy_ports() {
        let base = BTreeMap::from([("PORT".to_string(), 3000), ("API_PORT".to_string(), 8080)]);
        // Pretend 8081 is already bound by an external local service.
        let (a, b) = allocate_contender_pair_with_probe(&base, None, None, |p| p != 8081).unwrap();

        assert_eq!(a.slot, 2);
        assert_eq!(a.ports["PORT"], 3002);
        assert_eq!(a.ports["API_PORT"], 8082);

        assert_eq!(b.slot, 3);
        assert_eq!(b.ports["PORT"], 3003);
        assert_eq!(b.ports["API_PORT"], 8083);

        // No port overlap between A and B.
        let a_set: HashSet<u16> = a.ports.values().copied().collect();
        let b_set: HashSet<u16> = b.ports.values().copied().collect();
        assert!(a_set.is_disjoint(&b_set));
    }

    #[test]
    fn skips_live_bound_tcp_port() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let busy_port = listener.local_addr().unwrap().port();
        let base = BTreeMap::from([("PORT".to_string(), busy_port - 1)]);

        let (a, b) = allocate_contender_pair(&base, None, None).unwrap();
        assert_ne!(a.ports["PORT"], busy_port);
        assert_ne!(b.ports["PORT"], busy_port);
        assert_ne!(a.ports["PORT"], b.ports["PORT"]);
        drop(listener);
    }
}
