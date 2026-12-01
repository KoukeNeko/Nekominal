//! Windows listener tables from the IP Helper API.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use windows::Win32::NetworkManagement::IpHelper::{GetExtendedTcpTable, TCP_TABLE_OWNER_PID_LISTENER};

/// `AF_INET` and `AF_INET6`, without the WinSock bindings for two numbers.
const AF_INET: u32 = 2;
const AF_INET6: u32 = 23;
/// `MIB_TCPROW_OWNER_PID`: six u32 (state, address, port, remote address, remote port, pid).
const ROW_V4: usize = 24;
/// `MIB_TCP6ROW_OWNER_PID`: address (16), scope, port, remote address (16), remote scope, remote port, state, pid.
const ROW_V6: usize = 56;

use super::Listener;

fn u32_at(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

/// The port of a row: the low two bytes of its DWORD, in network order.
fn port(dw: u32) -> u16 {
    u16::from_be_bytes([dw as u8, (dw >> 8) as u8])
}

/// The rows of a `MIB_TCPTABLE_OWNER_PID` (`v6` false) or `MIB_TCP6TABLE_OWNER_PID` as the API writes it: a count,
/// then the rows. A count larger than the buffer gives the rows that fit.
fn parse(buf: &[u8], v6: bool) -> Vec<Listener> {
    let (size, port_at, pid_at) = if v6 { (ROW_V6, 20, 52) } else { (ROW_V4, 8, 20) };
    let count = u32_at(buf, 0).unwrap_or(0) as usize;
    (0..count)
        .map_while(|i| {
            let row = 4 + i * size;
            let pid = u32_at(buf, row + pid_at)?;
            let port = port(u32_at(buf, row + port_at)?);
            // The address bytes in both tables are in network order.
            let ip = if v6 {
                let bytes: [u8; 16] = buf.get(row..row + 16)?.try_into().ok()?;
                IpAddr::V6(Ipv6Addr::from(bytes))
            } else {
                let bytes: [u8; 4] = buf.get(row + 4..row + 8)?.try_into().ok()?;
                IpAddr::V4(Ipv4Addr::from(bytes))
            };
            Some(Listener::new(pid, u64::from(pid), SocketAddr::new(ip, port)))
        })
        .collect()
}

/// The table of one family, asked for again with more room while the listeners grow in between.
fn table(family: u32) -> Vec<Listener> {
    let mut size = 0u32;
    for _ in 0..3 {
        // u32 words keep the buffer aligned for the table.
        let mut buf = vec![0u32; (size as usize).div_ceil(4)];
        let ptr = (!buf.is_empty()).then(|| buf.as_mut_ptr().cast());
        // SAFETY: `size` is the length of `buf` in bytes, and the API writes no more than that.
        let error = unsafe { GetExtendedTcpTable(ptr, &mut size, false, family, TCP_TABLE_OWNER_PID_LISTENER, 0) };
        if error == 0 && ptr.is_some() {
            let bytes: Vec<u8> = buf.iter().flat_map(|w| w.to_le_bytes()).collect();
            return parse(&bytes, family == AF_INET6);
        }
        // ERROR_INSUFFICIENT_BUFFER (122) set `size`; anything else is no table.
        if error != 0 && error != 122 {
            break;
        }
    }
    Vec::new()
}

pub(super) fn listeners() -> Vec<Listener> {
    let mut all = table(AF_INET);
    all.extend(table(AF_INET6));
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listener(pid: u32, addr: &str) -> Listener {
        Listener::new(pid, u64::from(pid), addr.parse().unwrap())
    }

    fn word(buf: &mut Vec<u8>, value: u32) {
        buf.extend(value.to_le_bytes());
    }

    /// A port as the API stores it: network order in the low two bytes.
    fn raw_port(port: u16) -> u32 {
        u16::from_ne_bytes(port.to_be_bytes()) as u32
    }

    #[test]
    fn the_rows_of_an_ipv4_table_give_their_pid_and_port() {
        let mut buf = Vec::new();
        word(&mut buf, 2);
        for (pid, p) in [(4242u32, 5173u16), (7, 80)] {
            for value in [2, 0x0100_007f, raw_port(p), 0, 0, pid] {
                word(&mut buf, value);
            }
        }
        assert_eq!(parse(&buf, false), [listener(4242, "127.0.0.1:5173"), listener(7, "127.0.0.1:80")]);
        assert_eq!(parse(&buf[..buf.len() - 4], false), [listener(4242, "127.0.0.1:5173")], "a cut row is left out");
        assert!(parse(&[], false).is_empty());
    }

    #[test]
    fn the_rows_of_an_ipv6_table_give_their_pid_and_port() {
        let mut buf = Vec::new();
        word(&mut buf, 1);
        buf.extend("2001:db8::abcd".parse::<Ipv6Addr>().unwrap().octets());
        word(&mut buf, 0);
        word(&mut buf, raw_port(3000));
        buf.extend([0u8; 16]);
        for value in [0, 0, 2, 99] {
            word(&mut buf, value);
        }
        assert_eq!(buf.len(), 4 + ROW_V6);
        assert_eq!(parse(&buf, true), [listener(99, "[2001:db8::abcd]:3000")]);
    }

    #[test]
    fn the_port_is_the_low_two_bytes_in_network_order_whatever_the_high_ones() {
        assert_eq!(port(raw_port(8080)), 8080);
        assert_eq!((port(raw_port(1)), port(raw_port(65535)), port(raw_port(0x1234))), (1, 65535, 0x1234));
        // The API leaves the high bytes of the DWORD undefined.
        assert_eq!(port(0xDEAD_0000 | raw_port(8080)), 8080);
    }

    /// An IPv6 row of `MIB_TCP6ROW_OWNER_PID` listening on `p` for `pid`.
    fn row_v6(buf: &mut Vec<u8>, pid: u32, p: u16) {
        buf.extend([0u8; 16]);
        word(buf, 0);
        word(buf, raw_port(p));
        buf.extend([0xFFu8; 16]);
        for value in [7, raw_port(9999), 2, pid] {
            word(buf, value);
        }
    }

    #[test]
    fn an_ipv6_table_of_several_rows_and_a_short_buffer() {
        let mut buf = Vec::new();
        word(&mut buf, 3);
        for (pid, p) in [(1, 443), (2, 5173), (3, 8080)] {
            row_v6(&mut buf, pid, p);
        }
        let expected = [listener(1, "[::]:443"), listener(2, "[::]:5173"), listener(3, "[::]:8080")];
        assert_eq!(parse(&buf, true), expected, "the remote port and address are not taken");
        assert_eq!(parse(&buf[..4 + 2 * ROW_V6 + 10], true), expected[..2], "a count larger than the buffer");
        assert!(parse(&[3, 0], true).is_empty(), "not even a count");
    }
}
