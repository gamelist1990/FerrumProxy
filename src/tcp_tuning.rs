use tokio::net::TcpStream;
use tracing::{debug, warn};

#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::{fs, path::Path, process::Command};
#[cfg(target_os = "linux")]
use tracing::info;

#[cfg(target_os = "linux")]
const DEFAULT_QDISC: &str = "/proc/sys/net/core/default_qdisc";
#[cfg(target_os = "linux")]
const TCP_AVAILABLE_CONGESTION_CONTROL: &str =
    "/proc/sys/net/ipv4/tcp_available_congestion_control";
#[cfg(target_os = "linux")]
const TCP_CONGESTION_CONTROL: &str = "/proc/sys/net/ipv4/tcp_congestion_control";
#[cfg(target_os = "linux")]
const TCP_FASTOPEN: &str = "/proc/sys/net/ipv4/tcp_fastopen";
#[cfg(target_os = "linux")]
const TCP_SLOW_START_AFTER_IDLE: &str = "/proc/sys/net/ipv4/tcp_slow_start_after_idle";
#[cfg(target_os = "linux")]
const TCP_MTU_PROBING: &str = "/proc/sys/net/ipv4/tcp_mtu_probing";
#[cfg(target_os = "linux")]
const TCP_BASE_MSS: &str = "/proc/sys/net/ipv4/tcp_base_mss";
#[cfg(target_os = "linux")]
const TCP_THIN_LINEAR_TIMEOUTS: &str = "/proc/sys/net/ipv4/tcp_thin_linear_timeouts";
#[cfg(target_os = "linux")]
const TCP_EARLY_RETRANS: &str = "/proc/sys/net/ipv4/tcp_early_retrans";
#[cfg(target_os = "linux")]
const TCP_RECOVERY: &str = "/proc/sys/net/ipv4/tcp_recovery";
#[cfg(target_os = "linux")]
const TCP_SACK: &str = "/proc/sys/net/ipv4/tcp_sack";
#[cfg(target_os = "linux")]
const TCP_DSACK: &str = "/proc/sys/net/ipv4/tcp_dsack";
#[cfg(target_os = "linux")]
const TCP_NOTSENT_LOWAT_SYSCTL: &str = "/proc/sys/net/ipv4/tcp_notsent_lowat";
#[cfg(target_os = "linux")]
const TCP_RETRIES1: &str = "/proc/sys/net/ipv4/tcp_retries1";
#[cfg(target_os = "linux")]
const TCP_AUTOCORKING: &str = "/proc/sys/net/ipv4/tcp_autocorking";
#[cfg(target_os = "linux")]
const TCP_ECN: &str = "/proc/sys/net/ipv4/tcp_ecn";
#[cfg(target_os = "linux")]
const TCP_TW_REUSE: &str = "/proc/sys/net/ipv4/tcp_tw_reuse";
#[cfg(target_os = "linux")]
const TCP_NO_METRICS_SAVE: &str = "/proc/sys/net/ipv4/tcp_no_metrics_save";
#[cfg(target_os = "linux")]
const TCP_FRTO: &str = "/proc/sys/net/ipv4/tcp_frto";
#[cfg(target_os = "linux")]
const CORE_RMEM_MAX: &str = "/proc/sys/net/core/rmem_max";
#[cfg(target_os = "linux")]
const CORE_WMEM_MAX: &str = "/proc/sys/net/core/wmem_max";
#[cfg(target_os = "linux")]
const CORE_NETDEV_MAX_BACKLOG: &str = "/proc/sys/net/core/netdev_max_backlog";

/// Low-delay TOS value (IPTOS_LOWDELAY) for interactive game packets.
const IPTOS_LOWDELAY: u32 = 0x10;
/// Unsent bytes threshold for interactive/game TCP streams on normal links (16 KiB).
#[cfg(target_os = "linux")]
pub const INTERACTIVE_TCP_NOTSENT_LOWAT: u32 = 16 * 1024;
/// Tighter unsent bytes threshold for mobile/wireless/lossy links (4 KiB).
#[cfg(target_os = "linux")]
const MOBILE_TCP_NOTSENT_LOWAT: u32 = 4 * 1024;
/// Ultra-tight unsent bytes threshold for slow/DSL/telephone/congested links (2 KiB).
/// Prevents chunk-load bursts from inflating ping on 1-3 Mbps uplinks/downlinks.
#[cfg(target_os = "linux")]
const SLOW_LINK_TCP_NOTSENT_LOWAT: u32 = 2 * 1024;
/// Unsent bytes threshold for bulk/HTTP TCP streams (128 KiB).
#[cfg(target_os = "linux")]
pub const BULK_TCP_NOTSENT_LOWAT: u32 = 128 * 1024;
/// Safe MSS cap for PPPoE (1492) / 4G-5G mobile (1420) / MAP-E links.
#[cfg(target_os = "linux")]
const MOBILE_TCP_MAXSEG: i32 = 1360;
/// Compact MSS cap for slow DSL/telephone/high-loss links to reduce wire
/// serialization delay and avoid carrier fragmentation.
#[cfg(target_os = "linux")]
const SLOW_LINK_TCP_MAXSEG: i32 = 1200;
/// Abort stalled/half-open TCP connections after 20s instead of Linux's ~15m default.
#[cfg(target_os = "linux")]
const TCP_USER_TIMEOUT_MS: u32 = 20_000;

/// Adaptive client link quality classification derived from Linux `TCP_INFO`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkProfile {
    Fast,
    MobileOrLossy,
    SlowOrDsl,
}

pub fn classify_link_profile(rtt_us: u32, rttvar_us: u32, total_retrans: u32) -> LinkProfile {
    if rtt_us >= 140_000 || rttvar_us >= 50_000 || total_retrans >= 5 {
        LinkProfile::SlowOrDsl
    } else if rtt_us >= 60_000 || rttvar_us >= 20_000 || total_retrans >= 1 {
        LinkProfile::MobileOrLossy
    } else {
        LinkProfile::Fast
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AdaptiveLinkState {
    pub profile: LinkProfile,
    prev_total_retrans: u32,
    initialized: bool,
}

impl Default for AdaptiveLinkState {
    fn default() -> Self {
        Self {
            profile: LinkProfile::Fast,
            prev_total_retrans: 0,
            initialized: false,
        }
    }
}

/// Inspects kernel `TCP_INFO` on a client-facing game socket and dynamically
/// tightens `TCP_NOTSENT_LOWAT` and `TCP_MAXSEG` for mobile, DSL/PPPoE, and
/// slow/lossy links using **interval delta retransmits** (not cumulative totals)
/// so transient loss on long-lived sessions does not permanently throttle the link.
pub fn adapt_client_tcp_for_link_quality(
    stream_fd: i32,
    state: &mut AdaptiveLinkState,
) -> LinkProfile {
    #[cfg(target_os = "linux")]
    {
        let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::tcp_info>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                stream_fd,
                libc::IPPROTO_TCP,
                libc::TCP_INFO,
                &mut info as *mut libc::tcp_info as *mut libc::c_void,
                &mut len,
            )
        };
        if rc != 0 {
            return state.profile;
        }
        let delta_retrans = if state.initialized {
            info.tcpi_total_retrans.saturating_sub(state.prev_total_retrans)
        } else {
            state.initialized = true;
            0
        };
        state.prev_total_retrans = info.tcpi_total_retrans;

        let next = classify_link_profile(info.tcpi_rtt, info.tcpi_rttvar, delta_retrans);
        if next == state.profile {
            return state.profile;
        }
        match next {
            LinkProfile::Fast => {
                set_linux_sockopt_i32(
                    stream_fd,
                    libc::IPPROTO_TCP,
                    libc::TCP_NOTSENT_LOWAT,
                    INTERACTIVE_TCP_NOTSENT_LOWAT as i32,
                    "TCP_NOTSENT_LOWAT",
                    "adaptive-fast",
                );
            }
            LinkProfile::MobileOrLossy => {
                set_linux_sockopt_i32(
                    stream_fd,
                    libc::IPPROTO_TCP,
                    libc::TCP_NOTSENT_LOWAT,
                    MOBILE_TCP_NOTSENT_LOWAT as i32,
                    "TCP_NOTSENT_LOWAT",
                    "adaptive-mobile",
                );
                set_linux_sockopt_i32(
                    stream_fd,
                    libc::IPPROTO_TCP,
                    libc::TCP_MAXSEG,
                    MOBILE_TCP_MAXSEG,
                    "TCP_MAXSEG",
                    "adaptive-mobile",
                );
            }
            LinkProfile::SlowOrDsl => {
                set_linux_sockopt_i32(
                    stream_fd,
                    libc::IPPROTO_TCP,
                    libc::TCP_NOTSENT_LOWAT,
                    SLOW_LINK_TCP_NOTSENT_LOWAT as i32,
                    "TCP_NOTSENT_LOWAT",
                    "adaptive-slow-dsl",
                );
                set_linux_sockopt_i32(
                    stream_fd,
                    libc::IPPROTO_TCP,
                    libc::TCP_MAXSEG,
                    SLOW_LINK_TCP_MAXSEG,
                    "TCP_MAXSEG",
                    "adaptive-slow-dsl",
                );
            }
        }
        debug!(
            "Adaptive TCP profile {:?} -> {:?} (rtt={}ms, rttvar={}ms, delta_retrans={}, total_retrans={})",
            state.profile,
            next,
            info.tcpi_rtt / 1000,
            info.tcpi_rttvar / 1000,
            delta_retrans,
            info.tcpi_total_retrans
        );
        state.profile = next;
        next
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = stream_fd;
        state.profile
    }
}

pub fn tune_system_tcp() {
    #[cfg(target_os = "linux")]
    {
        tune_linux_bbr();
        tune_linux_fast_open();
        tune_linux_low_latency_sysctls();
    }

    #[cfg(not(target_os = "linux"))]
    {
        debug!("TCP BBR/TCP Fast Open auto tuning skipped: unsupported OS");
    }
}

pub fn apply_tcp_nodelay(stream: &TcpStream, context: &str) {
    if let Err(err) = stream.set_nodelay(true) {
        warn!("Failed to enable TCP_NODELAY for {context}: {err}");
    }
}

/// Apply comprehensive low-latency socket tuning for TCP streams.
///
/// On Linux we intentionally do NOT override `SO_SNDBUF`/`SO_RCVBUF` on TCP
/// sockets: setting them explicitly disables kernel TCP buffer autotuning
/// (`SOCK_SNDBUF_LOCK`) and causes multi-second bufferbloat for high-RTT/lossy
/// players. Instead, we let BBR + autotuning size the window dynamically while
/// bounding unsent queued data via `TCP_NOTSENT_LOWAT`, enabling `TCP_QUICKACK`,
/// `TCP_USER_TIMEOUT`, and `IPTOS_LOWDELAY`.
pub fn apply_tcp_low_latency(stream: &TcpStream, interactive: bool, context: &str) {
    apply_tcp_nodelay(stream, context);
    apply_tcp_keepalive(stream, context);
    apply_tcp_buffer_sizes(stream, context);

    // Mark only interactive game sockets with IPTOS_LOWDELAY (0x10) so Linux
    // `sch_fq` schedules game packets in Priority Band 0 ahead of HTTP/bulk traffic.
    let local_addr = if interactive {
        stream.local_addr().ok()
    } else {
        None
    };
    if let Some(local) = local_addr {
        if local.is_ipv4() {
            use socket2::SockRef;
            let sock = SockRef::from(stream);
            if let Err(err) = sock.set_tos(IPTOS_LOWDELAY) {
                debug!("Failed to set IP_TOS lowdelay for {context}: {err}");
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        let fd = stream.as_raw_fd();
        let lowat = if interactive {
            INTERACTIVE_TCP_NOTSENT_LOWAT
        } else {
            BULK_TCP_NOTSENT_LOWAT
        };
        set_linux_sockopt_i32(fd, libc::IPPROTO_TCP, libc::TCP_NOTSENT_LOWAT, lowat as i32, "TCP_NOTSENT_LOWAT", context);
        set_linux_sockopt_i32(fd, libc::IPPROTO_TCP, libc::TCP_QUICKACK, 1, "TCP_QUICKACK", context);
        set_linux_sockopt_i32(fd, libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT, TCP_USER_TIMEOUT_MS as i32, "TCP_USER_TIMEOUT", context);
        if interactive {
            // Per-socket thin-stream optimizations: 1-dupack fast retransmit and
            // linear retransmit timeouts prevent 200-1000ms stalls on mobile/DSL loss.
            set_linux_sockopt_i32(fd, libc::IPPROTO_TCP, libc::TCP_THIN_LINEAR_TIMEOUTS, 1, "TCP_THIN_LINEAR_TIMEOUTS", context);
            set_linux_sockopt_i32(fd, libc::IPPROTO_TCP, libc::TCP_THIN_DUPACK, 1, "TCP_THIN_DUPACK", context);
            if local_addr.is_some_and(|local| local.is_ipv6()) {
                set_linux_sockopt_i32(fd, libc::IPPROTO_IPV6, libc::IPV6_TCLASS, IPTOS_LOWDELAY as i32, "IPV6_TCLASS", context);
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = interactive;
    }
}

/// Re-arm Linux `TCP_QUICKACK` (which Linux resets after each ACK) to prevent
/// 40ms delayed-ACK stalls on interactive bidirectional game packets.
#[inline]
pub fn rearm_tcp_quickack(stream_fd: i32) {
    #[cfg(target_os = "linux")]
    unsafe {
        let one: libc::c_int = 1;
        libc::setsockopt(
            stream_fd,
            libc::IPPROTO_TCP,
            libc::TCP_QUICKACK,
            &one as *const libc::c_int as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = stream_fd;
    }
}

pub fn apply_tcp_buffer_sizes(stream: &TcpStream, context: &str) {
    // On Linux, keep TCP send/recv buffer autotuning unlocked so BBR can
    // right-size buffers per client RTT without introducing bufferbloat.
    #[cfg(target_os = "linux")]
    {
        let _ = (stream, context);
    }

    #[cfg(not(target_os = "linux"))]
    {
        use socket2::SockRef;
        const TARGET_BYTES: usize = 256 * 1024;

        let sock = SockRef::from(stream);
        if let Err(err) = sock.set_send_buffer_size(TARGET_BYTES) {
            warn!("Failed to enlarge TCP send buffer for {context}: {err}");
        }
        if let Err(err) = sock.set_recv_buffer_size(TARGET_BYTES) {
            warn!("Failed to enlarge TCP recv buffer for {context}: {err}");
        }
    }
}

pub fn apply_udp_buffer_sizes(socket: &tokio::net::UdpSocket, context: &str) {
    use socket2::SockRef;

    // Keep SO_RCVBUF large (4 MiB) so incoming chunk bursts never tail-drop in the kernel
    // receive ring, while bounding SO_SNDBUF to 512 KiB so stale chunk datagrams cannot
    // build multi-second send-queue bufferbloat ahead of tiny KeepAlive / NetworkStackLatency
    // and SCTP SACK packets (critical for Geyser forward-player-ping=true).
    const RECV_TARGET_BYTES: usize = 4 * 1024 * 1024;
    const SEND_TARGET_BYTES: usize = 512 * 1024;

    let sock = SockRef::from(socket);
    if let Err(err) = sock.set_send_buffer_size(SEND_TARGET_BYTES) {
        warn!("Failed to tune UDP send buffer for {context}: {err}");
    }
    if let Err(err) = sock.set_recv_buffer_size(RECV_TARGET_BYTES) {
        warn!("Failed to enlarge UDP recv buffer for {context}: {err}");
    }
    if let Ok(local) = socket.local_addr() {
        if local.is_ipv4() {
            if let Err(err) = sock.set_tos(IPTOS_LOWDELAY) {
                debug!("Failed to set UDP IP_TOS lowdelay for {context}: {err}");
            }
            #[cfg(target_os = "linux")]
            {
                // Disable DF-bit PMTUD blackholes on forwarded Bedrock/NetherNet UDP datagrams
                // crossing Tailscale (1280B MTU), PPPoE/MAP-E/DS-Lite, or 4G/5G links so a
                // 1400B datagram never triggers EMSGSIZE or stalls SCTP/KeepAlive delivery.
                set_linux_sockopt_i32(
                    socket.as_raw_fd(),
                    libc::IPPROTO_IP,
                    libc::IP_MTU_DISCOVER,
                    libc::IP_PMTUDISC_DONT,
                    "IP_MTU_DISCOVER",
                    context,
                );
            }
        }
        #[cfg(target_os = "linux")]
        if local.is_ipv6() {
            set_linux_sockopt_i32(
                socket.as_raw_fd(),
                libc::IPPROTO_IPV6,
                libc::IPV6_TCLASS,
                IPTOS_LOWDELAY as i32,
                "IPV6_TCLASS",
                context,
            );
        }
    }
    #[cfg(target_os = "linux")]
    {
        // TC_PRIO_INTERACTIVE (6) puts game UDP & KeepAlive packets in Band 0 of sch_fq
        // ahead of bulk TCP transfers.
        set_linux_sockopt_i32(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PRIORITY,
            6,
            "SO_PRIORITY",
            context,
        );
    }
}

pub fn apply_tcp_keepalive(stream: &TcpStream, context: &str) {
    use socket2::{SockRef, TcpKeepalive};
    use std::time::Duration;

    let sock = SockRef::from(stream);

    #[allow(unused_mut)]
    let mut ka = TcpKeepalive::new()
        .with_time(Duration::from_secs(15))
        .with_interval(Duration::from_secs(5));

    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "netbsd"))]
    {
        ka = ka.with_retries(3);
    }

    if let Err(err) = sock.set_tcp_keepalive(&ka) {
        warn!("Failed to configure TCP keepalive for {context}: {err}");
    }
}

#[cfg(target_os = "linux")]
fn tune_linux_bbr() {
    let mut available = match read_available_congestion_controls() {
        Some(value) => value,
        None => return,
    };

    if !available.split_whitespace().any(|name| name == "bbr") {
        match load_tcp_bbr_module() {
            Ok(()) => {
                available = match read_available_congestion_controls() {
                    Some(value) => value,
                    None => return,
                };
            }
            Err(err) => {
                info!(
                    "TCP BBR unavailable and tcp_bbr module could not be loaded automatically: {err}; available congestion controls: {available}"
                );
                return;
            }
        }
    }

    if !available.split_whitespace().any(|name| name == "bbr") {
        info!(
            "TCP BBR unavailable after module load attempt; available congestion controls: {available}"
        );
        return;
    }

    tune_linux_default_qdisc();

    let current = read_trimmed(TCP_CONGESTION_CONTROL).unwrap_or_default();
    if current == "bbr" {
        info!("TCP BBR already enabled");
        return;
    }

    match fs::write(TCP_CONGESTION_CONTROL, "bbr\n") {
        Ok(()) => info!("Enabled TCP BBR congestion control"),
        Err(err) => warn!(
            "TCP BBR is available but could not be enabled automatically: {err}. Run as an account allowed to write {TCP_CONGESTION_CONTROL}, or set it at the OS level."
        ),
    }
}

#[cfg(target_os = "linux")]
fn read_available_congestion_controls() -> Option<String> {
    match read_trimmed(TCP_AVAILABLE_CONGESTION_CONTROL) {
        Ok(value) => Some(value),
        Err(err) => {
            debug!("TCP BBR auto tuning skipped: failed to read available algorithms: {err}");
            None
        }
    }
}

#[cfg(target_os = "linux")]
fn load_tcp_bbr_module() -> Result<(), String> {
    let output = Command::new("modprobe")
        .arg("tcp_bbr")
        .output()
        .map_err(|err| format!("failed to run modprobe: {err}"))?;

    if output.status.success() {
        info!("Loaded tcp_bbr kernel module");
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Err(if stderr.is_empty() {
        format!("modprobe exited with {}: {stdout}", output.status)
    } else {
        format!("modprobe exited with {}: {stderr}", output.status)
    })
}

#[cfg(target_os = "linux")]
fn tune_linux_default_qdisc() {
    let current = read_trimmed(DEFAULT_QDISC).unwrap_or_default();
    if current == "fq" {
        info!("Linux default qdisc already set to fq");
        return;
    }

    match fs::write(DEFAULT_QDISC, "fq\n") {
        Ok(()) => info!("Set Linux default qdisc to fq for TCP BBR"),
        Err(err) => warn!(
            "TCP BBR is available but default qdisc could not be set to fq automatically: {err}. Run as an account allowed to write {DEFAULT_QDISC}, or set it at the OS level."
        ),
    }
}

#[cfg(target_os = "linux")]
fn tune_linux_fast_open() {
    let current = match read_trimmed(TCP_FASTOPEN) {
        Ok(value) => value,
        Err(err) => {
            debug!("TCP Fast Open auto tuning skipped: failed to read sysctl: {err}");
            return;
        }
    };

    let Ok(value) = current.parse::<u32>() else {
        warn!("TCP Fast Open auto tuning skipped: unexpected sysctl value {current:?}");
        return;
    };

    let desired = value | 0b11;
    if desired == value {
        info!("TCP Fast Open already enabled");
        return;
    }

    match fs::write(TCP_FASTOPEN, format!("{desired}\n")) {
        Ok(()) => info!("Enabled TCP Fast Open sysctl value {desired}"),
        Err(err) => warn!(
            "TCP Fast Open could not be enabled automatically: {err}. Run as an account allowed to write {TCP_FASTOPEN}, or set it at the OS level."
        ),
    }
}

#[cfg(target_os = "linux")]
fn set_linux_sockopt_i32(
    fd: i32,
    level: libc::c_int,
    optname: libc::c_int,
    value: i32,
    label: &str,
    context: &str,
) {
    let val: libc::c_int = value;
    let rc = unsafe {
        libc::setsockopt(
            fd,
            level,
            optname,
            &val as *const libc::c_int as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        debug!("Failed to set {label}={value} for {context}: {err}");
    }
}

#[cfg(target_os = "linux")]
fn tune_linux_low_latency_sysctls() {
    // Prevent cwnd collapse back to IW10 after short idle gaps (critical for high-RTT players).
    write_sysctl_exact(TCP_SLOW_START_AFTER_IDLE, "0", "tcp_slow_start_after_idle");
    // Always-on PLPMTUD starting from 1024B MSS so PPPoE/DSL/4G/5G/MAP-E/DS-Lite links
    // never hit a PMTUD blackhole stall.
    write_sysctl_exact(TCP_MTU_PROBING, "2", "tcp_mtu_probing");
    write_sysctl_exact(TCP_BASE_MSS, "1024", "tcp_base_mss");
    // Use linear retransmit timeouts on thin interactive streams (Minecraft) instead of exponential
    // backoff so lossy players recover fast instead of freezing for seconds.
    write_sysctl_exact(TCP_THIN_LINEAR_TIMEOUTS, "1", "tcp_thin_linear_timeouts");
    // Enable RACK-TLP, Early Retransmit, SACK/DSACK for fast recovery on high-jitter mobile/DSL.
    write_sysctl_exact(TCP_EARLY_RETRANS, "3", "tcp_early_retrans");
    write_sysctl_exact(TCP_RECOVERY, "1", "tcp_recovery");
    write_sysctl_exact(TCP_SACK, "1", "tcp_sack");
    write_sysctl_exact(TCP_DSACK, "1", "tcp_dsack");
    // Cap default unsent buffer globally to 16 KiB to stop pre-setsockopt bufferbloat.
    write_sysctl_exact(TCP_NOTSENT_LOWAT_SYSCTL, "16384", "tcp_notsent_lowat");
    // Re-evaluate routes/PMTU rapidly on mobile handover / cell switches.
    write_sysctl_exact(TCP_RETRIES1, "3", "tcp_retries1");
    // Disable kernel autocorking so small game packets are transmitted immediately.
    write_sysctl_exact(TCP_AUTOCORKING, "0", "tcp_autocorking");
    // Enable ECN and Forward RTO-Recovery for high-jitter wireless/mobile links.
    write_sysctl_exact(TCP_ECN, "1", "tcp_ecn");
    write_sysctl_exact(TCP_FRTO, "2", "tcp_frto");
    // Reuse TIME_WAIT sockets for fast reconnects and warm upstream pools.
    write_sysctl_exact(TCP_TW_REUSE, "1", "tcp_tw_reuse");
    // Do not poison future connections with stale bad RTT/cwnd metrics after a transient spike.
    write_sysctl_exact(TCP_NO_METRICS_SAVE, "1", "tcp_no_metrics_save");
    // Ensure kernel socket buffer ceiling can honor 4 MiB UDP buffers instead of clamping to 212 KiB.
    raise_sysctl_min(CORE_RMEM_MAX, 16 * 1024 * 1024, "net.core.rmem_max");
    raise_sysctl_min(CORE_WMEM_MAX, 16 * 1024 * 1024, "net.core.wmem_max");
    // Enlarge NIC receive backlog to absorb micro-bursts without dropping packets.
    raise_sysctl_min(CORE_NETDEV_MAX_BACKLOG, 4096, "net.core.netdev_max_backlog");
}

#[cfg(target_os = "linux")]
fn write_sysctl_exact(path: &str, desired: &str, name: &str) {
    let current = match read_trimmed(path) {
        Ok(value) => value,
        Err(err) => {
            debug!("Sysctl {name} tuning skipped: {err}");
            return;
        }
    };
    if current == desired {
        return;
    }
    match fs::write(path, format!("{desired}\n")) {
        Ok(()) => info!("Set Linux sysctl {name}={desired} (was {current})"),
        Err(err) => debug!("Could not set Linux sysctl {name}={desired}: {err}"),
    }
}

#[cfg(target_os = "linux")]
fn raise_sysctl_min(path: &str, min_value: u64, name: &str) {
    let current = match read_trimmed(path) {
        Ok(value) => value,
        Err(err) => {
            debug!("Sysctl {name} tuning skipped: {err}");
            return;
        }
    };
    let Ok(parsed) = current.parse::<u64>() else {
        return;
    };
    if parsed >= min_value {
        return;
    }
    match fs::write(path, format!("{min_value}\n")) {
        Ok(()) => info!("Raised Linux sysctl {name}={min_value} (was {parsed})"),
        Err(err) => debug!("Could not raise Linux sysctl {name}={min_value}: {err}"),
    }
}

#[cfg(target_os = "linux")]
fn read_trimmed(path: impl AsRef<Path>) -> std::io::Result<String> {
    Ok(fs::read_to_string(path)?.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_profile_classifies_fiber_mobile_and_slow_dsl() {
        assert_eq!(classify_link_profile(18_000, 3_000, 0), LinkProfile::Fast);
        assert_eq!(
            classify_link_profile(75_000, 8_000, 0),
            LinkProfile::MobileOrLossy
        );
        assert_eq!(
            classify_link_profile(30_000, 25_000, 0),
            LinkProfile::MobileOrLossy
        );
        assert_eq!(
            classify_link_profile(25_000, 5_000, 1),
            LinkProfile::MobileOrLossy
        );
        assert_eq!(
            classify_link_profile(160_000, 10_000, 0),
            LinkProfile::SlowOrDsl
        );
        assert_eq!(
            classify_link_profile(50_000, 60_000, 0),
            LinkProfile::SlowOrDsl
        );
        assert_eq!(
            classify_link_profile(40_000, 5_000, 5),
            LinkProfile::SlowOrDsl
        );
    }
}
