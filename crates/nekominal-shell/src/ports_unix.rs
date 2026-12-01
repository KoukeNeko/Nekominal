//! The TCP ports the programs of a tab listen on (a dev server), from the tables of the kernel (`/proc/net/tcp`, `tcp6`):
//! one look at the listeners of the machine, IPv4 and IPv6, per tick for every pane, filtered by the processes of each
//! pane's job.

use std::{
    collections::HashMap,
    fs,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use super::Listener;

/// The state `TCP_LISTEN` in the tables of the kernel.
const LISTEN: &str = "0A";

/// Procfs displays each 32-bit word of the address as a native-endian integer.
fn ip(hex: &str) -> Option<IpAddr> {
    if hex.len() == 8 {
        return Some(Ipv4Addr::from(u32::from_str_radix(hex, 16).ok()?.to_ne_bytes()).into());
    }
    if hex.len() != 32 {
        return None;
    }
    let mut bytes = [0; 16];
    for (word, slot) in hex.as_bytes().chunks_exact(8).zip(bytes.chunks_exact_mut(4)) {
        let value = u32::from_str_radix(std::str::from_utf8(word).ok()?, 16).ok()?;
        slot.copy_from_slice(&value.to_ne_bytes());
    }
    Some(Ipv6Addr::from(bytes).into())
}

/// The listening sockets of a table, by inode and bound address.
fn parse(table: &str) -> Vec<(u64, SocketAddr)> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.get(3) != Some(&LISTEN) {
                return None;
            }
            let (address, port) = fields.get(1)?.split_once(':')?;
            let port = u16::from_str_radix(port, 16).ok()?;
            Some((fields.get(9)?.parse().ok()?, SocketAddr::new(ip(address)?, port)))
        })
        .collect()
}

/// Every listening TCP socket of the machine, IPv4 and IPv6, that a process of the user holds.
pub(super) fn listeners() -> Vec<Listener> {
    let mut sockets = HashMap::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        if let Ok(text) = fs::read_to_string(table) {
            sockets.extend(parse(&text));
        }
    }
    if sockets.is_empty() {
        return Vec::new();
    }
    let mut found = Vec::new();
    let Ok(processes) = fs::read_dir("/proc") else { return found };
    for process in processes.flatten() {
        let Some(pid) = process.file_name().to_str().and_then(|name| name.parse::<u32>().ok()) else { continue };
        let Ok(descriptors) = fs::read_dir(process.path().join("fd")) else { continue };
        for descriptor in descriptors.flatten() {
            let Ok(target) = fs::read_link(descriptor.path()) else { continue };
            let inode = target
                .to_str()
                .and_then(|text| text.strip_prefix("socket:["))
                .and_then(|text| text.strip_suffix(']'))
                .and_then(|text| text.parse::<u64>().ok());
            if let Some(inode) = inode
                && let Some(&addr) = sockets.get(&inode)
            {
                found.push(Listener::new(pid, inode, addr));
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_listening_rows_of_a_table_give_a_port() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 00000000:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 12345 1 0000000000000000 100 0 0 10 0\n   1: 0100007F:A5C2 0100007F:1F90 01 00000000:00000000 00:00000000 00000000  1000        0 999 1 0000000000000000 20 4 30 10 -1\n";
        assert_eq!(parse(table), [(12345, "0.0.0.0:8080".parse().unwrap())]);
    }

    #[test]
    fn procfs_addresses_keep_the_ipv4_and_ipv6_bindings() {
        let ipv4 = format!("{:08X}", u32::from_ne_bytes([127, 0, 0, 1]));
        let ipv6 = format!("000000000000000000000000{:08X}", u32::from_ne_bytes([0, 0, 0, 1]));
        let table = format!("header\n0: {ipv4}:1435 remote 0A 0 0 0 0 0 7\n1: {ipv6}:1435 remote 0A 0 0 0 0 0 8\n");
        assert_eq!(parse(&table), [(7, "127.0.0.1:5173".parse().unwrap()), (8, "[::1]:5173".parse().unwrap())]);
    }
}
