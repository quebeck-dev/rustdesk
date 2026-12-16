use std::{
    collections::{HashMap, HashSet},
    fs,
    mem::{size_of, zeroed},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    sync::Mutex,
};

use hbb_common::libc;

pub const MAX_CONSECUTIVE_SKIPS: u32 = 20;

const MIN_NOTSENT_BUDGET_BYTES: u32 = 32 * 1024;
const MAX_NOTSENT_BUDGET_BYTES: u32 = 128 * 1024;
const TARGET_NOTSENT_QUEUE_MS: u64 = 40;

lazy_static::lazy_static! {
    static ref CONN_SOCKETS: Mutex<HashMap<i32, OwnedFd>> = Mutex::new(HashMap::new());
}

pub struct ConnSocketGuard(i32);

impl Drop for ConnSocketGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = CONN_SOCKETS.lock() {
            guard.remove(&self.0);
        }
    }
}

/// Prefix of Linux `struct tcp_info` (`/usr/include/linux/tcp.h`) through `tcpi_delivery_rate`.
#[repr(C)]
struct LinuxTcpInfo {
    tcpi_state: u8,
    tcpi_ca_state: u8,
    tcpi_retransmits: u8,
    tcpi_probes: u8,
    tcpi_backoff: u8,
    tcpi_options: u8,
    tcpi_wscale: u8,
    tcpi_flags: u8,
    tcpi_rto: u32,
    tcpi_ato: u32,
    tcpi_snd_mss: u32,
    tcpi_rcv_mss: u32,
    tcpi_unacked: u32,
    tcpi_sacked: u32,
    tcpi_lost: u32,
    tcpi_retrans: u32,
    tcpi_fackets: u32,
    tcpi_last_data_sent: u32,
    tcpi_last_ack_sent: u32,
    tcpi_last_data_recv: u32,
    tcpi_last_ack_recv: u32,
    tcpi_pmtu: u32,
    tcpi_rcv_ssthresh: u32,
    tcpi_rtt: u32,
    tcpi_rttvar: u32,
    tcpi_snd_ssthresh: u32,
    tcpi_snd_cwnd: u32,
    tcpi_advmss: u32,
    tcpi_reordering: u32,
    tcpi_rcv_rtt: u32,
    tcpi_rcv_space: u32,
    tcpi_total_retrans: u32,
    tcpi_pacing_rate: u64,
    tcpi_max_pacing_rate: u64,
    tcpi_bytes_acked: u64,
    tcpi_bytes_received: u64,
    tcpi_segs_out: u32,
    tcpi_segs_in: u32,
    tcpi_notsent_bytes: u32,
    tcpi_min_rtt: u32,
    tcpi_data_segs_in: u32,
    tcpi_data_segs_out: u32,
    tcpi_delivery_rate: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TcpQueueStats {
    pub notsent_bytes: u32,
    pub delivery_rate_bytes_per_sec: u64,
}

fn canonical_addr(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V6(v6) => {
            if let Some(v4) = v6.ip().to_ipv4_mapped() {
                SocketAddr::new(IpAddr::V4(v4), v6.port())
            } else {
                SocketAddr::V6(v6)
            }
        }
        SocketAddr::V4(_) => addr,
    }
}

fn sockaddr_to_socket_addr(storage: &libc::sockaddr_storage) -> Option<SocketAddr> {
    match storage.ss_family as i32 {
        libc::AF_INET => {
            let sin = unsafe { &*(storage as *const _ as *const libc::sockaddr_in) };
            let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
            Some(SocketAddr::new(IpAddr::V4(ip), u16::from_be(sin.sin_port)))
        }
        libc::AF_INET6 => {
            let sin6 = unsafe { &*(storage as *const _ as *const libc::sockaddr_in6) };
            let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
            Some(canonical_addr(SocketAddr::new(
                IpAddr::V6(ip),
                u16::from_be(sin6.sin6_port),
            )))
        }
        _ => None,
    }
}

fn fd_socket_addrs(fd: RawFd) -> Option<(SocketAddr, SocketAddr)> {
    let mut local: libc::sockaddr_storage = unsafe { zeroed() };
    let mut local_len = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    if unsafe { libc::getsockname(fd, &mut local as *mut _ as *mut libc::sockaddr, &mut local_len) }
        != 0
    {
        return None;
    }
    let mut peer: libc::sockaddr_storage = unsafe { zeroed() };
    let mut peer_len = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    if unsafe { libc::getpeername(fd, &mut peer as *mut _ as *mut libc::sockaddr, &mut peer_len) }
        != 0
    {
        return None;
    }
    Some((
        sockaddr_to_socket_addr(&local)?,
        sockaddr_to_socket_addr(&peer)?,
    ))
}

fn find_and_dup_tcp_fd(local_addr: SocketAddr, peer_addr: SocketAddr) -> Option<OwnedFd> {
    let want_local = canonical_addr(local_addr);
    let want_peer = canonical_addr(peer_addr);
    let entries = fs::read_dir("/proc/self/fd").ok()?;
    for entry in entries.flatten() {
        let Ok(fd) = entry.file_name().to_string_lossy().parse::<RawFd>() else {
            continue;
        };
        let Some((local, peer)) = fd_socket_addrs(fd) else {
            continue;
        };
        if peer == want_peer && (local == want_local || want_local.port() == 0) {
            let dup_fd = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
            if dup_fd >= 0 {
                return Some(unsafe { OwnedFd::from_raw_fd(dup_fd) });
            }
        }
    }
    None
}

pub fn register_tcp_socket(
    conn_id: i32,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
) -> ConnSocketGuard {
    if let Some(owned) = find_and_dup_tcp_fd(local_addr, peer_addr) {
        if let Ok(mut guard) = CONN_SOCKETS.lock() {
            guard.insert(conn_id, owned);
        }
    }
    ConnSocketGuard(conn_id)
}

pub fn read_tcp_queue_stats(fd: RawFd) -> Option<TcpQueueStats> {
    let mut info: LinuxTcpInfo = unsafe { zeroed() };
    let mut len = size_of::<LinuxTcpInfo>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            &mut info as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    if rc != 0 {
        return None;
    }
    // `tcpi_notsent_bytes` ends at byte 148; `tcpi_delivery_rate` ends at byte 168.
    if (len as usize) < 148 {
        return None;
    }
    let delivery_rate = if (len as usize) >= size_of::<LinuxTcpInfo>() {
        info.tcpi_delivery_rate
    } else {
        0
    };
    Some(TcpQueueStats {
        notsent_bytes: info.tcpi_notsent_bytes,
        delivery_rate_bytes_per_sec: delivery_rate,
    })
}

pub fn notsent_budget_bytes(delivery_rate_bytes_per_sec: u64) -> u32 {
    let target = delivery_rate_bytes_per_sec
        .saturating_mul(TARGET_NOTSENT_QUEUE_MS)
        / 1000;
    let clamped = target.clamp(
        MIN_NOTSENT_BUDGET_BYTES as u64,
        MAX_NOTSENT_BUDGET_BYTES as u64,
    );
    clamped as u32
}

pub fn is_queue_backed_up(stats: TcpQueueStats) -> bool {
    stats.notsent_bytes > notsent_budget_bytes(stats.delivery_rate_bytes_per_sec)
}

pub fn all_tracked_backed_up(conn_ids: &HashSet<i32>) -> bool {
    if conn_ids.is_empty() {
        return false;
    }
    let Ok(guard) = CONN_SOCKETS.lock() else {
        return false;
    };
    let mut tracked = 0usize;
    for id in conn_ids {
        let Some(fd) = guard.get(id) else {
            continue;
        };
        tracked += 1;
        match read_tcp_queue_stats(fd.as_raw_fd()) {
            Some(stats) if is_queue_backed_up(stats) => {}
            _ => return false,
        }
    }
    tracked > 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Write,
        net::{TcpListener, TcpStream},
    };

    #[test]
    fn budget_scales_with_delivery_rate_within_bounds() {
        // Low bandwidth (~1 Mbps = 125 KB/s): clamped to 32 KB minimum.
        assert_eq!(notsent_budget_bytes(125_000), MIN_NOTSENT_BUDGET_BYTES);
        // Mid bandwidth (~16 Mbps = 2 MB/s): 40ms = 80 KB.
        assert_eq!(notsent_budget_bytes(2_000_000), 80_000);
        // High bandwidth (~100 Mbps = 12.5 MB/s): clamped to 128 KB max.
        assert_eq!(notsent_budget_bytes(12_500_000), MAX_NOTSENT_BUDGET_BYTES);

        assert!(!is_queue_backed_up(TcpQueueStats {
            notsent_bytes: 32 * 1024,
            delivery_rate_bytes_per_sec: 125_000,
        }));
        assert!(is_queue_backed_up(TcpQueueStats {
            notsent_bytes: 32 * 1024 + 1,
            delivery_rate_bytes_per_sec: 125_000,
        }));
    }

    #[test]
    fn registers_loopback_socket_and_detects_unsent_send_queue() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let mut sender = TcpStream::connect(addr).expect("connect loopback");
        let _receiver = listener.accept().expect("accept loopback");
        sender.set_nonblocking(true).expect("set nonblocking");

        let conn_id = 999_123;
        let _guard = register_tcp_socket(
            conn_id,
            sender.local_addr().expect("sender local"),
            sender.peer_addr().expect("sender peer"),
        );
        let mut ids = HashSet::new();
        ids.insert(conn_id);
        assert!(!all_tracked_backed_up(&ids));

        // Fill kernel send buffer while receiver is not reading.
        let chunk = vec![0x5Au8; 64 * 1024];
        for _ in 0..256 {
            match sender.write(&chunk) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("unexpected write error: {e}"),
            }
        }

        let stats = {
            let guard = CONN_SOCKETS.lock().unwrap();
            let fd = guard
                .get(&conn_id)
                .expect("loopback socket should be registered");
            read_tcp_queue_stats(fd.as_raw_fd()).expect("TCP_INFO should succeed")
        };
        assert!(
            stats.notsent_bytes > MAX_NOTSENT_BUDGET_BYTES,
            "expected unsent bytes to exceed budget, got {:?}",
            stats
        );
        assert!(all_tracked_backed_up(&ids));
    }
}
