//! TCP listener addresses and their unambiguous browser targets, grouped by the processes of a tab.

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

#[cfg_attr(windows, path = "ports_windows.rs")]
#[cfg_attr(unix, path = "ports_unix.rs")]
mod platform;

/// A listening socket and the process that owns it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Listener {
    pid: u32,
    /// Linux may report the same socket inode under several PIDs. Windows reports ownership by PID.
    socket: u64,
    addr: SocketAddr,
}

impl Listener {
    fn new(pid: u32, socket: u64, addr: SocketAddr) -> Self {
        Self { pid, socket, addr: SocketAddr::new(addr.ip().to_canonical(), addr.port()) }
    }
}

/// A listener and the concrete address that reaches it from the browser.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub pid: u32,
    pub bound: SocketAddr,
    pub address: SocketAddr,
}

impl Endpoint {
    pub fn url(self) -> String {
        format!("http://{}", self.address)
    }
}

/// The machine's listening TCP sockets with an unambiguous browser address.
pub fn listeners() -> Vec<Endpoint> {
    browser_targets(platform::listeners())
}

fn browser_targets(listeners: Vec<Listener>) -> Vec<Endpoint> {
    // Address reuse can leave overlapping bindings. None marks an address with multiple sockets.
    let mut owners = HashMap::new();
    for &Listener { socket, addr, .. } in &listeners {
        owners
            .entry(addr)
            .and_modify(|owner| {
                if *owner != Some(socket) {
                    *owner = None;
                }
            })
            .or_insert(Some(socket));
    }

    listeners
        .into_iter()
        .filter_map(|Listener { pid, socket, addr }| {
            let (any, loopback) = match addr.ip() {
                IpAddr::V4(_) => (IpAddr::V4(Ipv4Addr::UNSPECIFIED), IpAddr::V4(Ipv4Addr::LOCALHOST)),
                // A link-local IPv6 address needs an interface zone, which browsers cannot open in a URL.
                IpAddr::V6(ip) if ip.is_unicast_link_local() => return None,
                IpAddr::V6(_) => (IpAddr::V6(Ipv6Addr::UNSPECIFIED), IpAddr::V6(Ipv6Addr::LOCALHOST)),
            };
            let bound_to_all = SocketAddr::new(any, addr.port());
            let target = if addr == bound_to_all { SocketAddr::new(loopback, addr.port()) } else { addr };
            let belongs_to_other = |addr| owners.get(&addr).is_some_and(|owner| *owner != Some(socket));
            if belongs_to_other(target) || belongs_to_other(bound_to_all) {
                return None;
            }
            Some(Endpoint { pid, bound: addr, address: target })
        })
        .collect()
}

/// The endpoints of `pids`, one per process and port, preferring loopback where available.
pub fn ports_of(listeners: &[Endpoint], pids: &[u32]) -> Vec<Endpoint> {
    let mut ports: Vec<_> = listeners.iter().copied().filter(|listener| pids.contains(&listener.pid)).collect();
    ports.sort_unstable_by_key(|endpoint| {
        let address = endpoint.address;
        (address.port(), endpoint.pid, !address.ip().is_loopback(), address, endpoint.bound != address)
    });
    ports.dedup_by_key(|endpoint| (endpoint.address.port(), endpoint.pid));
    let mut shown = HashSet::new();
    ports.retain(|endpoint| shown.insert(endpoint.address));
    ports
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listener(pid: u32, addr: &str) -> Listener {
        Listener::new(pid, u64::from(pid), addr.parse().unwrap())
    }

    fn addresses(endpoints: &[Endpoint]) -> Vec<SocketAddr> {
        endpoints.iter().map(|endpoint| endpoint.address).collect()
    }

    #[test]
    fn the_ports_of_a_job_keep_their_host_and_prefer_loopback_for_the_same_server() {
        let all = browser_targets(vec![
            listener(10, "192.168.0.10:8080"),
            listener(11, "[::]:5173"),
            listener(10, "0.0.0.0:3000"),
            listener(12, "127.0.0.1:5173"),
            listener(10, "[::1]:8080"),
        ]);
        let shown = ports_of(&all, &[10, 11]);
        assert_eq!(addresses(&shown), ["127.0.0.1:3000", "[::1]:5173", "[::1]:8080"].map(|addr| addr.parse().unwrap()));
        assert_eq!(shown[1].bound, "[::]:5173".parse().unwrap());
        assert_eq!(shown[1].url(), "http://[::1]:5173");
        assert_eq!(ports_of(&all, &[12])[0].url(), "http://127.0.0.1:5173");
        assert_eq!(ports_of(&all, &[11, 12]).len(), 2, "separate owners in one tab each get a badge");
        assert!(ports_of(&all, &[]).is_empty());
    }

    #[test]
    fn an_overlapping_bind_with_another_owner_has_no_unambiguous_target() {
        let all = browser_targets(vec![
            listener(10, "0.0.0.0:5173"),
            listener(11, "127.0.0.1:5173"),
            listener(12, "[::1]:5173"),
            listener(13, "127.0.0.1:3000"),
            listener(14, "127.0.0.1:3000"),
        ]);
        assert_eq!(all.iter().map(|endpoint| endpoint.pid).collect::<Vec<_>>(), [12]);
    }

    #[test]
    fn an_inherited_socket_is_visible_to_each_owner_and_only_once_per_tab() {
        let addr = "127.0.0.1:5173".parse().unwrap();
        let all = browser_targets(vec![Listener::new(1, 100, addr), Listener::new(2, 100, addr)]);
        assert_eq!(ports_of(&all, &[1])[0].pid, 1);
        assert_eq!(ports_of(&all, &[2])[0].pid, 2);
        assert_eq!(addresses(&ports_of(&all, &[1, 2])), [addr]);
    }

    #[test]
    fn many_ports_come_back_sorted_once_each() {
        let all = browser_targets(
            (0..5000u32)
                .map(|i| Listener::new(100 + i % 2, u64::from(100 + i % 2), ([127, 0, 0, 1], 60000 - (i % 2000) as u16).into()))
                .collect(),
        );
        let ports = ports_of(&all, &[100, 101]);
        assert_eq!(ports.len(), 2000);
        assert!(ports.windows(2).all(|w| w[0].address.port() < w[1].address.port()));
    }

    /// The port is ephemeral (`:0` lets the OS pick one): those count like any other.
    #[test]
    fn a_port_this_process_listens_on_over_ipv6_is_found() {
        let Ok(server) = std::net::TcpListener::bind("[::1]:0") else {
            eprintln!("no IPv6 loopback: skipped");
            return;
        };
        let addr = server.local_addr().unwrap();
        assert!(addresses(&ports_of(&listeners(), &[std::process::id()])).contains(&addr));
    }

    #[test]
    fn a_port_this_process_listens_on_is_found() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        assert!(addresses(&ports_of(&listeners(), &[std::process::id()])).contains(&addr));
    }

    #[test]
    fn the_same_port_number_reaches_each_real_listener_on_its_address() {
        use std::net::{TcpListener, TcpStream};

        let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = v4.local_addr().unwrap().port();
        let Ok(v6) = TcpListener::bind((Ipv6Addr::LOCALHOST, port)) else {
            eprintln!("no IPv6 loopback listener on the same port: skipped");
            return;
        };
        let actual = listeners();
        for server in [v4, v6] {
            let addr = server.local_addr().unwrap();
            let endpoint = actual.iter().find(|endpoint| endpoint.pid == std::process::id() && endpoint.bound == addr).unwrap();
            let _client = TcpStream::connect(endpoint.address).unwrap();
            server.set_nonblocking(true).unwrap();
            assert_eq!(server.accept().unwrap().0.local_addr().unwrap(), addr);
        }
    }
}
