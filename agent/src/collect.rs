//! Linux-only metric collection, read directly from /proc and statvfs.
//! sysinfo is not used: it misreports memory and disk for this purpose.

use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::sync::mpsc as tokio_mpsc;

/// Interfaces that carry neither this machine's traffic nor its identity:
/// loopback, container and VM networks, and tunnels whose bytes reach the wire
/// a second time inside their carrier.
///
/// `tailscale` belongs to the tunnel group for the same reason `wg` does: it is
/// WireGuard under another name, on an interface not called `wg0`.
///
/// ponytail: a name list, so the next tunnel will be missed as well. The kernel
/// knows the answer -- a real NIC has /sys/class/net/<name>/device, a virtual
/// one does not -- but a card wrongly failing that test loses a node's entire
/// traffic, where a missing name only doubles it. Worth the swap only after
/// verification against every card in the fleet.
const SKIP_IFACES: &[&str] = &[
    "lo",
    "docker",
    "veth",
    "br-",
    "virbr",
    "tap",
    "tun",
    "wg",
    "tailscale",
    "cni",
    "flannel",
    "podman",
    "fwbr",
    "fwpr",
    "kube",
    "cali",
    "nerdctl",
    "zt",
];

/// Pseudo/virtual filesystems that must not count toward disk totals.
const SKIP_FSTYPES: &[&str] = &[
    "tmpfs",
    "devtmpfs",
    "proc",
    "sysfs",
    "cgroup",
    "cgroup2",
    "devpts",
    "mqueue",
    "hugetlbfs",
    "debugfs",
    "tracefs",
    "securityfs",
    "pstore",
    "bpf",
    "configfs",
    "fusectl",
    "binfmt_misc",
    "autofs",
    "squashfs",
    "ramfs",
    "efivarfs",
    "nsfs",
    "overlay",
    "fuse",
    "rpc_pipefs",
    // Remote storage. `//server/share` passes the device check that excludes
    // `server:/export`, so only the type list keeps a NAS out of this machine's
    // capacity. Each spelling needs its own entry: the flavour rule below
    // matches on a dot, so "nfs" does not cover "nfs4".
    "nfs",
    "nfs4",
    "cifs",
    "smb3",
    "ceph",
    "glusterfs",
    "9p",
    // The same kind, met less often. A list only names what it has seen, so
    // the disk figures are no longer gathered on the reporting thread either
    // (see `DiskProbe`): a type missed here costs a stale figure, not the
    // agent.
    "lustre",
    "gpfs",
    "afs",
    "davfs",
    "ocfs2",
    "gfs2",
    "beegfs",
    "vmhgfs",
];

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Facts {
    pub hostname: String,
    pub os: String,
    pub kernel: String,
    pub arch: String,
    pub virt: String,
    pub cpu_name: String,
    pub cpu_cores: u32,
    pub mem_total: u64,
    pub swap_total: u64,
    pub disk_total: u64,
    pub agent_version: String,
    /// The host's own addresses. The hub sees only the family the agent
    /// connected over, which on a dual-stack host is usually v6.
    pub ipv4: String,
    pub ipv6: String,
}

#[derive(Serialize, Debug, Clone, Default, PartialEq)]
pub struct Metrics {
    /// Identifies this boot. It changes on reboot, which is how the hub knows
    /// the kernel's byte counters restarted at zero.
    pub boot_id: String,
    pub uptime: u64,
    pub cpu: f32,
    pub load: [f32; 3],
    pub mem_total: u64,
    pub mem_used: u64,
    pub swap_total: u64,
    pub swap_used: u64,
    pub disk_total: u64,
    pub disk_used: u64,
    /// Kernel lifetime byte counters. The hub accumulates these; the agent
    /// stores nothing and does not attempt to survive a reboot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_rx_total: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_tx_total: Option<u64>,
    pub net_rx: u64,
    pub net_tx: u64,
    pub tcp: u32,
    pub udp: u32,
    pub procs: u32,
}

/// How long one report waits for the disk figures before going out with the
/// last ones it had. `statvfs` on local disks answers in well under a
/// millisecond; this is met only when a mount is slow to answer.
const DISK_WAIT: Duration = Duration::from_millis(200);

/// The disk figures, gathered on a thread of their own.
///
/// `statvfs` on a mount whose server has stopped answering does not return
/// until the server does, and nothing this side can do ends it sooner. On the
/// reporting thread that took CPU, memory and network down with it: the agent
/// kept running and reported nothing, and the hub's silence timeout ended the
/// session. [`SKIP_FSTYPES`] keeps the mounts known for it away from the call;
/// this is for the ones nobody listed.
///
/// At most one probe is under way. While it is, a report goes out at once with
/// the last figures -- disk totals move slowly -- and the next report after it
/// returns takes its answer.
/// Runs `statvfs` on a single reusable OS thread and awaits its answer
/// asynchronously on the Tokio runtime:
/// - No per-second OS thread churn (one worker serves the process lifetime).
/// - No `std::thread::sleep` blocking the single-threaded runtime, so a slow
///   mount never adds jitter to concurrent TCP probes.
/// - At most one probe is in flight; while it is stuck, reports go out with
///   the last known figures and absorb its result once it returns.
type DiskJob = Box<dyn FnOnce() -> (u64, u64) + Send>;

#[derive(Default)]
struct DiskProbe {
    last: (u64, u64),
    in_flight: bool,
    jobs: Option<std_mpsc::SyncSender<DiskJob>>,
    answers: Option<tokio_mpsc::UnboundedReceiver<(u64, u64)>>,
}

impl DiskProbe {
    fn ensure_worker(&mut self) {
        if self.jobs.is_some() {
            return;
        }
        let (job_tx, job_rx) = std_mpsc::sync_channel::<DiskJob>(1);
        let (ans_tx, ans_rx) = tokio_mpsc::unbounded_channel();
        std::thread::spawn(move || {
            while let Ok(job) = job_rx.recv() {
                if ans_tx.send(job()).is_err() {
                    break;
                }
            }
        });
        self.jobs = Some(job_tx);
        self.answers = Some(ans_rx);
    }

    /// The figures to report now: a fresh answer if one arrives within `wait`,
    /// otherwise the last one there was.
    async fn figures(&mut self, mounts: Vec<String>) -> (u64, u64) {
        self.figures_with(move || disk_usage(&mounts), DISK_WAIT).await
    }

    async fn figures_with(
        &mut self,
        probe: impl FnOnce() -> (u64, u64) + Send + 'static,
        wait: Duration,
    ) -> (u64, u64) {
        self.ensure_worker();
        // Drain any answer that arrived since the previous report.
        if let Some(rx) = &mut self.answers {
            while let Ok(figures) = rx.try_recv() {
                self.last = figures;
                self.in_flight = false;
            }
        }
        if !self.in_flight {
            if let Some(tx) = &self.jobs {
                if tx.try_send(Box::new(probe)).is_ok() {
                    self.in_flight = true;
                }
            }
        }
        if self.in_flight {
            if let Some(rx) = &mut self.answers {
                if let Ok(Some(figures)) = tokio::time::timeout(wait, rx.recv()).await {
                    self.last = figures;
                    self.in_flight = false;
                }
            }
        }
        self.last
    }
}

#[derive(Default)]
pub struct Collector {
    prev_cpu: Option<(u64, u64)>,
    prev_net: Option<(Instant, u64, u64)>,
    disk: DiskProbe,
}

impl Collector {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn facts(&mut self) -> Facts {
        let (v4, v6) = addresses();
        let mem = meminfo();
        let (cpu_name, cpu_cores) = cpuinfo();
        let (disk_total, _) = self.disk.figures(real_mount_points()).await;
        Facts {
            hostname: read_trim("/proc/sys/kernel/hostname").unwrap_or_else(|| "unknown".into()),
            os: os_pretty_name(),
            kernel: read_trim("/proc/sys/kernel/osrelease").unwrap_or_else(|| "unknown".into()),
            arch: std::env::consts::ARCH.into(),
            virt: virtualization(),
            cpu_name,
            cpu_cores,
            mem_total: mem.get("MemTotal").copied().unwrap_or(0),
            swap_total: mem.get("SwapTotal").copied().unwrap_or(0),
            disk_total,
            agent_version: crate::CODENAME.into(),
            ipv4: v4,
            ipv6: v6,
        }
    }

    pub async fn collect(&mut self) -> Metrics {
        let mem = meminfo();
        let (mem_total, mem_used) = mem_used(&mem);
        let (swap_total, swap_used) = swap_used(&mem);
        let (disk_total, disk_used) = self.disk.figures(real_mount_points()).await;
        let totals = parse_net_dev(&read_text("/proc/net/dev"));
        let (rx, tx) = self.sample_rate(totals, Instant::now());
        let (rx_total, tx_total) = totals.unzip();
        let (tcp, udp) = conn_counts();

        Metrics {
            boot_id: read_trim("/proc/sys/kernel/random/boot_id").unwrap_or_default(),
            uptime: uptime(),
            cpu: self.cpu_percent(),
            load: loadavg(),
            mem_total,
            mem_used,
            swap_total,
            swap_used,
            disk_total,
            disk_used,
            net_rx_total: rx_total,
            net_tx_total: tx_total,
            net_rx: rx,
            net_tx: tx,
            tcp,
            udp,
            procs: proc_count(),
        }
    }

    /// CPU busy share since the previous call. The first call has no baseline
    /// and reports 0 rather than a since-boot average.
    fn cpu_percent(&mut self) -> f32 {
        let Some(now) = cpu_jiffies() else {
            return 0.0;
        };
        let pct = self.prev_cpu.map_or(0.0, |prev| busy_percent(prev, now));
        self.prev_cpu = Some(now);
        pct
    }

    fn sample_rate(&mut self, totals: Option<(u64, u64)>, now: Instant) -> (u64, u64) {
        totals.map_or((0, 0), |(rx, tx)| self.net_rate(rx, tx, now))
    }

    fn net_rate(&mut self, rx: u64, tx: u64, now: Instant) -> (u64, u64) {
        let rate = match self.prev_net {
            Some((t, prx, ptx)) => {
                let secs = now.saturating_duration_since(t).as_secs_f64();
                if secs <= 0.0 {
                    (0, 0)
                } else {
                    // A counter that moved backwards means a reboot or a wrap:
                    // report no rate rather than a spurious spike.
                    (
                        (rx.saturating_sub(prx) as f64 / secs) as u64,
                        (tx.saturating_sub(ptx) as f64 / secs) as u64,
                    )
                }
            }
            None => (0, 0),
        };
        self.prev_net = Some((now, rx, tx));
        rate
    }
}

fn read_trim(path: &str) -> Option<String> {
    fs::read(path).ok().map(|bytes| String::from_utf8_lossy(&bytes).trim().to_owned())
}

/// A file as text, with any byte that is not UTF-8 replaced.
///
/// /proc is the kernel's to spell, and a name the local administrator gave an
/// interface or a mount point may hold such a byte. Read strictly, the error
/// costs the whole file: one oddly named interface used to leave the host with
/// no network figures at all, and one oddly named mount point with no disk.
pub(crate) fn read_text(path: &str) -> String {
    fs::read(path).map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).unwrap_or_default()
}

/// Parses /proc/meminfo into bytes keyed by field name.
fn meminfo() -> HashMap<String, u64> {
    parse_meminfo(&read_text("/proc/meminfo"))
}

fn parse_meminfo(text: &str) -> HashMap<String, u64> {
    text.lines()
        .filter_map(|line| {
            let (key, rest) = line.split_once(':')?;
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            Some((key.to_owned(), kb * 1024))
        })
        .collect()
}

/// `free(1)`'s used column: total minus the kernel's MemAvailable estimate.
/// sysinfo's `used_memory()` counts page cache as used and reads gigabytes high
/// on a host that has been up for a while.
fn mem_used(m: &HashMap<String, u64>) -> (u64, u64) {
    let g = |k: &str| m.get(k).copied().unwrap_or(0);
    let total = g("MemTotal");
    if total == 0 {
        return (0, 0);
    }
    // Absence selects the fallback, not a zero value: a host under real memory
    // pressure reports MemAvailable 0, and treating that as a missing field
    // would understate used memory precisely when it matters.
    let available =
        m.get("MemAvailable").copied().unwrap_or_else(|| g("MemFree") + g("Buffers") + g("Cached"));
    (total, total.saturating_sub(available))
}

/// `free(1)`'s Swap used column: `SwapTotal - SwapFree`, nothing more.
///
/// Subtracting `SwapCached` would imply that pages swapped back in had released
/// their slots. They have not -- the copy on the device still occupies blocks
/// until something else claims them -- and the result runs about a fifth low.
fn swap_used(m: &HashMap<String, u64>) -> (u64, u64) {
    let g = |k: &str| m.get(k).copied().unwrap_or(0);
    let total = g("SwapTotal");
    (total, total.saturating_sub(g("SwapFree")))
}

/// Busy share between two `(total, idle)` jiffy readings.
///
/// Split out of [`Collector::cpu_percent`] so the arithmetic can be asserted
/// directly rather than only against a live machine.
fn busy_percent(prev: (u64, u64), now: (u64, u64)) -> f32 {
    let ((pt, pi), (total, idle)) = (prev, now);
    if total <= pt {
        return 0.0;
    }
    let dt = (total - pt) as f32;
    let di = idle.saturating_sub(pi) as f32;
    ((dt - di) / dt * 100.0).clamp(0.0, 100.0)
}

fn cpu_jiffies() -> Option<(u64, u64)> {
    let stat = fs::read("/proc/stat").ok()?;
    parse_cpu_jiffies(&String::from_utf8_lossy(&stat))
}

fn parse_cpu_jiffies(text: &str) -> Option<(u64, u64)> {
    let line = text.lines().next()?.strip_prefix("cpu ")?;
    // A field that fails to parse fails the line. Dropping it silently, as a
    // filter_map would, shifts every later field one place left: idle and
    // iowait would read the values of their neighbours, and the length check
    // below could not tell -- a kernel that ever emitted such a line would be
    // reported as busy or idle by fields that are not those things.
    let v: Vec<u64> = line.split_whitespace().map(|f| f.parse::<u64>().ok()).collect::<Option<Vec<_>>>()?;
    if v.len() < 5 {
        return None;
    }
    // idle and iowait are both time the CPU did no work. guest and guest_nice
    // are already included in user and nice, so the sum stops before them
    // rather than counting that time twice.
    Some((v.iter().take(8).sum(), v[3] + v[4]))
}

fn loadavg() -> [f32; 3] {
    let text = read_text("/proc/loadavg");
    let mut it = text.split_whitespace();
    let mut next = || it.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
    [next(), next(), next()]
}

fn uptime() -> u64 {
    fs::read("/proc/uptime")
        .ok()
        .and_then(|bytes| String::from_utf8_lossy(&bytes).split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or(0.0) as u64
}

/// The first real address of each family the kernel reports. On a VPS these
/// are the public ones; behind NAT the v4 is private, which is what the machine
/// actually holds -- no external service is consulted.
///
/// Filtered by [`SKIP_IFACES`] alone, so a docker bridge cannot pass for the
/// machine's address. [`is_stacked`] is not applied here: it answers whether
/// bytes were already counted lower down, and a bridge holding the host address
/// is both stacked and this machine.
fn is_global_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    let cgnat = a == 100 && (64..=127).contains(&b);
    !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_unspecified()
        && !ip.is_broadcast()
        && !ip.is_documentation()
        && !ip.is_multicast()
        && !cgnat
}

fn is_global_v6(ip: Ipv6Addr) -> bool {
    let seg0 = ip.segments()[0];
    let ula = (seg0 & 0xfe00) == 0xfc00;
    let link_local = (seg0 & 0xffc0) == 0xfe80;
    !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast() && !ula && !link_local
}

/// Picks one IPv4 and one IPv6 address, preferring globally routable addresses
/// over private/ULA ones so dual-homed hosts with a cloud private NIC report
/// their public address rather than the internal one.
fn pick_addresses(ips: impl IntoIterator<Item = IpAddr>) -> (String, String) {
    let (mut v4_global, mut v4_fallback) = (None, None);
    let (mut v6_global, mut v6_fallback) = (None, None);
    for ip in ips {
        match ip {
            IpAddr::V4(v4) => {
                if is_global_v4(v4) {
                    v4_global.get_or_insert(v4);
                } else {
                    v4_fallback.get_or_insert(v4);
                }
            }
            IpAddr::V6(v6) => {
                if is_global_v6(v6) {
                    v6_global.get_or_insert(v6);
                } else {
                    v6_fallback.get_or_insert(v6);
                }
            }
        }
    }
    (
        v4_global.or(v4_fallback).map(|ip| ip.to_string()).unwrap_or_default(),
        v6_global.or(v6_fallback).map(|ip| ip.to_string()).unwrap_or_default(),
    )
}

fn addresses() -> (String, String) {
    let ips = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|iface| !skip_iface(&iface.name) && !iface.is_link_local() && iface.is_oper_up())
        .map(|iface| iface.ip());
    pick_addresses(ips)
}

/// Sums the kernel's lifetime byte counters, one count per byte on the wire.
/// A partial reading must not reset either the local or the hub baseline.
fn parse_net_dev(text: &str) -> Option<(u64, u64)> {
    let mut totals = None;
    for line in text.lines().skip(2).filter(|l| !l.trim().is_empty()) {
        let (name, rest) = line.split_once(':')?;
        if skip_iface(name.trim()) || is_stacked(name.trim()) {
            continue;
        }
        let f = rest.split_whitespace().map(|v| v.parse::<u64>().ok()).collect::<Option<Vec<_>>>()?;
        if f.len() < 16 {
            return None;
        }
        let (rx, tx) = totals.get_or_insert((0u64, 0u64));
        *rx = rx.saturating_add(f[0]);
        *tx = tx.saturating_add(f[8]);
    }
    totals
}

fn skip_iface(name: &str) -> bool {
    SKIP_IFACES.iter().any(|p| name.starts_with(p))
}

/// Stacked on top of another interface: bonds, bridges, VLAN children. The
/// kernel books one packet on both, so counting these would double the traffic
/// the hub bills.
///
/// A traffic rule only. These interfaces are where a host's own address most
/// often sits -- `vmbr0` on Proxmox, `bond0` where two ports form one link --
/// and whether bytes were already counted says nothing about address
/// ownership.
fn is_stacked(name: &str) -> bool {
    name.contains('.') || ["bond", "br", "vlan", "vmbr"].iter().any(|p| name.starts_with(p))
}

/// A pseudo filesystem, named outright or as a flavour of one such as
/// `fuse.lxcfs`. Matched against the field rather than by building `"{s}."` per
/// candidate, which would allocate a few hundred strings per second.
fn skip_fstype(fstype: &str) -> bool {
    SKIP_FSTYPES.iter().any(|s| fstype == *s || fstype.strip_prefix(s).is_some_and(|r| r.starts_with('.')))
}

/// Mount points backed by real storage, deduplicated by source device so a bind
/// mount or a second subvolume cannot double-count the same disk.
///
/// Re-read every sample rather than cached at startup, otherwise a disk attached
/// later stays invisible until the agent restarts. /proc/self/mounts is a few
/// kilobytes.
fn real_mount_points() -> Vec<String> {
    parse_mounts(&read_text("/proc/self/mounts"))
}

fn mount_rows(text: &str) -> Vec<(&str, &str, &str)> {
    text.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            (f.len() >= 3).then(|| (f[0], f[1], f[2]))
        })
        .collect()
}

/// Decodes the four octal escapes the Linux kernel writes into /proc/self/mounts
/// (`\040` space, `\011` tab, `\012` newline, `\134` backslash) in a single pass
/// so `\134040` decodes to `\040` rather than a backslash followed by a space.
fn unescape_mount_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            match &bytes[i + 1..i + 4] {
                b"040" => {
                    out.push(' ');
                    i += 4;
                    continue;
                }
                b"011" => {
                    out.push('\t');
                    i += 4;
                    continue;
                }
                b"012" => {
                    out.push('\n');
                    i += 4;
                    continue;
                }
                b"134" => {
                    out.push('\\');
                    i += 4;
                    continue;
                }
                _ => {}
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn parse_mounts(text: &str) -> Vec<String> {
    let mut seen = Vec::new();
    let mut out = Vec::new();
    let rows = mount_rows(text);
    for (i, &(dev, mount, fstype)) in rows.iter().enumerate() {
        // The table is in mount order and a path resolves to the last mount on
        // it, which is what statvfs below answers for. An earlier entry for the
        // same point remains listed but is no longer reachable: under
        // ProtectHome=yes a host whose /home is its own filesystem has that row
        // sitting beneath a tmpfs, and counting it would book the tmpfs's size
        // as /home's.
        if rows[i + 1..].iter().any(|(_, m, _)| *m == mount) {
            continue;
        }
        if skip_fstype(fstype) {
            continue;
        }
        if !dev.starts_with('/') && fstype != "zfs" && fstype != "btrfs" {
            continue;
        }
        // ZFS datasets and btrfs subvolumes share one pool's free space.
        let key = dev.split('/').next().filter(|_| fstype == "zfs").unwrap_or(dev).to_owned();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        out.push(unescape_mount_path(mount));
    }
    out
}

/// Mount points where a real filesystem sits beneath one this agent does not
/// count, so `statvfs` answers for the layer on top and the one below is absent
/// from the totals.
///
/// The `install.sh` unit sets `ProtectHome=yes`, which mounts a tmpfs over
/// /home. Where /home is its own filesystem, `df` on the host and the panel then
/// disagree by its entire size. Reported once at startup, since the discrepancy
/// is otherwise visible only in the totals themselves.
pub fn shadowed_mounts(text: &str) -> Vec<String> {
    let rows = mount_rows(text);
    rows.iter()
        .enumerate()
        .filter(|(i, (dev, mount, fstype))| {
            dev.starts_with('/')
                && !skip_fstype(fstype)
                && rows[i + 1..]
                    .iter()
                    .rfind(|(_, m, _)| m == mount)
                    .is_some_and(|(_, _, top)| skip_fstype(top))
        })
        .map(|(_, (_, mount, _))| unescape_mount_path(mount))
        .collect()
}

/// `used = total - free`, exactly what df reports. `total - available` would
/// charge ext4's 5% root reserve to the user and show a fresh disk several
/// percent full.
///
/// Blocking, which is why only a [`DiskProbe`] thread calls it. [`SKIP_FSTYPES`]
/// keeps the mounts that hang in D state until a server answers -- nfs, cifs,
/// ceph, fuse -- away from this call; the probe is what keeps the reporting
/// loop running should one get through the list all the same.
fn disk_usage(mounts: &[String]) -> (u64, u64) {
    let mut total = 0u64;
    let mut used = 0u64;
    for m in mounts {
        let Ok(s) = rustix::fs::statvfs(m.as_str()) else { continue };
        let bs = if s.f_frsize > 0 { s.f_frsize } else { s.f_bsize };
        total = total.saturating_add(s.f_blocks.saturating_mul(bs));
        used = used.saturating_add(s.f_blocks.saturating_sub(s.f_bfree).saturating_mul(bs));
    }
    (total, used)
}

/// Socket counts from /proc/net/sockstat, a handful of short lines. Counting
/// lines in /proc/net/tcp would read the whole connection table once a second --
/// hundreds of kilobytes on a busy host, for a number the kernel already keeps.
/// TIME_WAIT sockets live in the v4 `tw` counter for both families, so they are
/// added once.
fn conn_counts() -> (u32, u32) {
    parse_sockstat(&read_text("/proc/net/sockstat"), &read_text("/proc/net/sockstat6"))
}

fn parse_sockstat(v4: &str, v6: &str) -> (u32, u32) {
    let stat = |text: &str, prefix: &str, key: &str| {
        text.lines()
            .find_map(|line| {
                let mut fields = line.strip_prefix(prefix)?.split_whitespace();
                while let Some(word) = fields.next() {
                    if word == key {
                        return fields.next()?.parse::<u32>().ok();
                    }
                }
                None
            })
            .unwrap_or(0)
    };
    (
        stat(v4, "TCP:", "inuse") + stat(v4, "TCP:", "tw") + stat(v6, "TCP6:", "inuse"),
        stat(v4, "UDP:", "inuse") + stat(v6, "UDP6:", "inuse"),
    )
}

fn proc_count() -> u32 {
    fs::read_dir("/proc")
        .map(|d| {
            d.filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()))
                .count() as u32
        })
        .unwrap_or(0)
}

fn parse_cpuinfo(text: &str) -> (String, u32) {
    let lookup = |keys: &[&str]| {
        text.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            let v = v.trim();
            (!v.is_empty() && keys.contains(&k.trim())).then(|| v.to_owned())
        })
    };
    // x86 carries `model name`, RISC-V/MIPS/some ARM carry `Model`/`cpu model`,
    // and bare aarch64 VMs often emit only `Hardware` or `CPU part`.
    let name = lookup(&["model name", "Model", "cpu model"])
        .or_else(|| lookup(&["Hardware"]))
        .or_else(|| lookup(&["CPU part"]).map(|part| format!("ARM ({part})")))
        .unwrap_or_else(|| "unknown".into());
    let cores = text.lines().filter(|l| l.starts_with("processor")).count().max(1) as u32;
    (name, cores)
}

fn cpuinfo() -> (String, u32) {
    parse_cpuinfo(&read_text("/proc/cpuinfo"))
}

// `cores` above counts logical processors, hyperthreads included, because that
// is all /proc/cpuinfo names. A physical-core count needs the sysfs topology
// (`thread_siblings_list`), which guests and containers routinely hide; a
// 4-core/8-thread host therefore reports `cpu_cores: 8`. The panel's "核"
// reads as the same thing `nproc` prints, which is what an operator comparing
// the two expects.

fn os_pretty_name() -> String {
    fs::read("/etc/os-release")
        .ok()
        .and_then(|bytes| {
            String::from_utf8_lossy(&bytes)
                .lines()
                .find_map(|l| Some(l.strip_prefix("PRETTY_NAME=")?.trim_matches('"').to_owned()))
        })
        .unwrap_or_else(|| "Linux".into())
}

fn virtualization() -> String {
    if fs::metadata("/proc/vz").is_ok() {
        return "openvz".into();
    }
    if fs::metadata("/proc/xen").is_ok() {
        return "xen".into();
    }
    if fs::metadata("/.dockerenv").is_ok() {
        return "docker".into();
    }
    if let Some(t) = read_trim("/sys/hypervisor/type") {
        return t.to_lowercase();
    }
    for path in ["/sys/class/dmi/id/product_name", "/sys/class/dmi/id/sys_vendor"] {
        let Some(v) = read_trim(path) else { continue };
        let l = v.to_lowercase();
        for k in ["kvm", "vmware", "virtualbox", "qemu", "hyper-v", "xen", "bochs", "amazon", "google"] {
            if l.contains(k) {
                return k.into();
            }
        }
    }
    if read_text("/proc/cpuinfo").contains("hypervisor") {
        "vm".into()
    } else {
        "none".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_matches_free_not_sysinfo() {
        // Real /proc/meminfo from a 3.8 GiB host holding 2.5 GiB of cache.
        let m = parse_meminfo(
            "MemTotal:        4008884 kB\nMemFree:          602756 kB\nMemAvailable:    2947484 kB\n\
             Buffers:          129100 kB\nCached:          2351560 kB\nSReclaimable:     154008 kB\n\
             Shmem:              2176 kB\nSwapTotal:       1048572 kB\nSwapFree:         987264 kB\n\
             SwapCached:        13280 kB\n",
        );
        let (total, used) = mem_used(&m);
        assert_eq!(total, 4008884 * 1024);
        assert_eq!(used, (4008884 - 2947484) * 1024, "must match the `free` used column");
        // Counting cache as used would report ~3.3 GiB here.
        assert!(used < (total - g_cached(&m)), "page cache must not count as used");

        // free's Swap used column is total - free. SwapCached is not
        // subtracted: those pages still occupy their blocks on the device.
        let (st, su) = swap_used(&m);
        assert_eq!(st, 1048572 * 1024);
        assert_eq!(su, (1048572 - 987264) * 1024, "must match the `free` swap used column");
    }

    fn g_cached(m: &HashMap<String, u64>) -> u64 {
        m.get("Cached").copied().unwrap_or(0)
    }

    #[test]
    fn memory_falls_back_when_memavailable_is_absent() {
        let m = parse_meminfo("MemTotal: 1000 kB\nMemFree: 200 kB\nBuffers: 100 kB\nCached: 300 kB\n");
        assert_eq!(mem_used(&m), (1000 * 1024, 400 * 1024));
        assert_eq!(mem_used(&HashMap::new()), (0, 0));
    }

    #[test]
    fn cpu_percent_needs_a_baseline_then_uses_deltas() {
        assert_eq!(parse_cpu_jiffies("cpu  40 0 35 925 0 0 0 0 0 0\n"), Some((1000, 925)));
        // The last two columns are guest and guest_nice, already counted in
        // user and nice: 80 busy jiffies, not 1080.
        assert_eq!(parse_cpu_jiffies("cpu  10 10 10 10 10 10 10 10 500 500\n"), Some((80, 20)));
        assert!(parse_cpu_jiffies("garbage").is_none());
        // A malformed field fails the line rather than silently shifting the
        // columns: with the middle field dropped, idle would read 35 -- the
        // value of the column before it -- and the reading would look sound.
        assert!(parse_cpu_jiffies("cpu  40 0 x 35 925 0 0 0 0 0").is_none());

        // 100 more jiffies since the baseline, 25 idle => 75% busy. Asserted
        // against the function the binary runs rather than a copy of the
        // formula, which would not catch busy and idle being swapped.
        assert_eq!(busy_percent((1000, 925), (1100, 950)), 75.0);
        assert_eq!(busy_percent((1000, 925), (1100, 1025)), 0.0, "a fully idle interval is 0% busy");
        // A counter that moved backwards indicates a reboot, not 100% busy.
        assert_eq!(busy_percent((1000, 925), (500, 400)), 0.0);
        // The first call has no baseline, so it reports 0.
        assert_eq!(Collector::new().cpu_percent(), 0.0);
    }

    #[test]
    fn socket_counts_come_from_sockstat_not_the_connection_table() {
        let v4 = "sockets: used 226\nTCP: inuse 78 orphan 1 tw 7 alloc 85 mem 119\nUDP: inuse 2 mem 150\n";
        let v6 = "TCP6: inuse 1\nUDP6: inuse 4\n";
        // Matches counting lines in /proc/net/tcp{,6}: TIME_WAIT sockets are
        // held in the v4 `tw` field for both families.
        assert_eq!(parse_sockstat(v4, v6), (86, 6));
        assert_eq!(parse_sockstat("", ""), (0, 0));
    }

    /// One byte on the wire, counted once. Every line but eth0 is that same
    /// byte booked a second time: bond, bridge and VLAN are stacked over it,
    /// and a tunnel's payload leaves inside a packet eth0 has already counted.
    ///
    /// `tailscale0` is listed because it is the same tunnel as `wg0` under a
    /// different name.
    #[test]
    fn net_counts_a_wire_byte_once_however_many_devices_book_it() {
        let dev = "Inter-|   Receive\n face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed\n\
                   eth0: 1000 1 0 0 0 0 0 0 2000 2 0 0 0 0 0 0\n\
                     lo: 9999 1 0 0 0 0 0 0 9999 2 0 0 0 0 0 0\n\
              docker0: 5555 1 0 0 0 0 0 0 5555 2 0 0 0 0 0 0\n\
            veth9a1b2c: 5555 1 0 0 0 0 0 0 5555 2 0 0 0 0 0 0\n\
                  wg0: 300 1 0 0 0 0 0 0 400 2 0 0 0 0 0 0\n\
           tailscale0: 300 1 0 0 0 0 0 0 400 2 0 0 0 0 0 0\n\
                 tun0: 300 1 0 0 0 0 0 0 400 2 0 0 0 0 0 0\n\
                 tap0: 300 1 0 0 0 0 0 0 400 2 0 0 0 0 0 0\n\
                bond0: 1000 1 0 0 0 0 0 0 2000 2 0 0 0 0 0 0\n\
                  br0: 1000 1 0 0 0 0 0 0 2000 2 0 0 0 0 0 0\n\
                vmbr0: 1000 1 0 0 0 0 0 0 2000 2 0 0 0 0 0 0\n\
             eth0.100: 1000 1 0 0 0 0 0 0 2000 2 0 0 0 0 0 0\n\
              vlan100: 1000 1 0 0 0 0 0 0 2000 2 0 0 0 0 0 0\n";
        assert_eq!(parse_net_dev(dev), Some((1000, 2000)));
    }

    #[test]
    fn a_read_failure_does_not_change_the_baseline() {
        let mut c = Collector::new();
        let t = Instant::now();
        let base = 100u64 << 30;
        c.sample_rate(Some((base, base)), t);
        assert_eq!(c.sample_rate(parse_net_dev(""), t + Duration::from_secs(1)), (0, 0));
        assert_eq!(c.sample_rate(Some((base + 2, base + 4)), t + Duration::from_secs(2)), (1, 2));
        let msg = serde_json::to_value(Metrics::default()).unwrap();
        assert!(msg.get("net_rx_total").is_none() && msg.get("net_tx_total").is_none());
    }

    #[test]
    fn a_malformed_net_dev_line_counts_nothing_rather_than_the_wrong_columns() {
        let head = "Inter-|   Receive\n face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed\n";
        let good = "  eth0: 1000 1 0 0 0 0 0 0 2000 2 0 0 0 0 0 0\n";
        let bad = "  eth1: 1000 x 0 0 0 0 0 0 2000 2 0 0 0 0 0 0\n";
        assert_eq!(
            parse_net_dev(&format!("{head}{good}{bad}")),
            None,
            "a partial total would double count the recovered interface"
        );
    }

    /// The two questions asked of an interface name, and why one list cannot
    /// answer both: a bridge's bytes are a duplicate, while a bridge's address
    /// may be this machine's only address.
    #[test]
    fn a_stacked_device_loses_its_bytes_but_keeps_its_address() {
        for name in ["bond0", "br0", "vmbr0", "eth0.100", "vlan100"] {
            assert!(is_stacked(name), "{name}: the lower device already counted these bytes");
            assert!(!skip_iface(name), "{name} is where a host address lives");
        }
        // Neither this machine's traffic nor its address: container networks,
        // and tunnels whose payload leaves inside a packet eth0 has counted.
        for name in ["lo", "docker0", "veth9a1b2c", "br-6cd9538131d7", "virbr0", "wg0", "tun0", "tap0"] {
            assert!(skip_iface(name), "{name} is not this machine");
        }
        assert!(!skip_iface("eth0") && !is_stacked("eth0"), "the wire itself is what gets counted");
    }

    #[test]
    fn net_rate_is_zero_on_first_sample_and_after_a_reboot() {
        let mut c = Collector::new();
        let t0 = Instant::now();
        assert_eq!(c.net_rate(1000, 2000, t0), (0, 0));
        let t1 = t0 + std::time::Duration::from_secs(2);
        assert_eq!(c.net_rate(1200, 2400, t1), (100, 200));
        // Counter restarted: no negative value, no spurious spike.
        let t2 = t1 + std::time::Duration::from_secs(2);
        assert_eq!(c.net_rate(50, 60, t2), (0, 0));
    }

    /// Two independent guards reject a mount: its filesystem type, and whether
    /// its source looks like a device. Most entries trip both, so the table
    /// includes a line that only one of them catches.
    #[test]
    fn mounts_drop_pseudo_filesystems_and_duplicate_devices() {
        let mounts = parse_mounts(
            "/dev/vda1 / ext4 rw 0 0\n\
             proc /proc proc rw 0 0\n\
             tmpfs /run tmpfs rw 0 0\n\
             /dev/loop0 /snap/core24/1 squashfs ro 0 0\n\
             none /mnt/scratch ext4 rw 0 0\n\
             /dev/vda1 /var/lib/bind ext4 rw 0 0\n\
             overlay /var/lib/docker/overlay2/x/merged overlay rw 0 0\n\
             /dev/vdb1 /data xfs rw 0 0\n\
             /mnt/disk1:/mnt/disk2 /pool fuse.mergerfs rw 0 0\n\
             //nas/backup /mnt/nas cifs rw 0 0\n\
             tank/set1 /tank zfs rw 0 0\n\
             tank/set2 /tank/sub zfs rw 0 0\n",
        );
        // /snap/... is a real device holding a pseudo filesystem, rejected only
        // by the fstype list; one squashfs per snap would otherwise add a full
        // copy of each to the disk total. /mnt/scratch is the inverse, a real
        // filesystem whose source is not a path, caught only by the device
        // check. //nas/backup and the mergerfs pool are a third case: sources
        // that pass for a device while holding either remote storage or a second
        // view of mounts already counted. Only the fstype list excludes those,
        // and only `fuse` as a whole covers the pool. A block device behind a
        // fuse driver mounts as `fuseblk` and still counts.
        assert_eq!(mounts, vec!["/", "/data", "/tank"]);
    }

    /// `install.sh` runs this agent with `ProtectHome=yes`, which systemd
    /// implements by mounting a tmpfs over /home. Both rows remain in the table,
    /// but a path resolves to the upper one, so counting the row underneath
    /// would book the tmpfs's size -- half of RAM by default -- as that of a
    /// filesystem statvfs is never asked about.
    #[test]
    fn a_shadowed_filesystem_is_not_counted_as_the_one_mounted_over_it() {
        let table = "/dev/vda1 / ext4 rw 0 0\n\
                     /dev/vdb1 /home ext4 rw 0 0\n\
                     tmpfs /home tmpfs ro,size=409600k 0 0\n";
        assert_eq!(parse_mounts(table), vec!["/"]);
        // The shadowed mount is named, or the panel simply disagrees with df.
        assert_eq!(shadowed_mounts(table), vec!["/home"]);
        // A point mounted once is not shadowed, however many others exist.
        assert!(shadowed_mounts("/dev/vda1 / ext4 rw 0 0\ntmpfs /run tmpfs rw 0 0\n").is_empty());
    }

    #[tokio::test]
    async fn real_host_collection_is_sane() {
        let mut c = Collector::new();
        let f = c.facts().await;
        assert!(!f.hostname.is_empty() && f.cpu_cores >= 1 && f.mem_total > 0);
        // Whatever this host reports must parse, and a virtual bridge must not
        // be selected.
        assert!(f.ipv4.is_empty() || f.ipv4.parse::<std::net::Ipv4Addr>().is_ok());
        assert!(f.ipv6.is_empty() || f.ipv6.parse::<std::net::Ipv6Addr>().is_ok());
        assert!(!f.ipv4.is_empty() || !f.ipv6.is_empty(), "a reachable host has at least one address");
        // The prefix filter is the only guard keeping a docker bridge out.
        assert!(!f.ipv4.starts_with("172.17."), "a virtual bridge is not this machine's address");
        let m = c.collect().await;
        assert!(!m.boot_id.is_empty(), "boot_id drives reboot detection");
        assert!(m.mem_used > 0 && m.mem_used < m.mem_total);
        assert!(m.disk_used <= m.disk_total && m.disk_total > 0);
        assert!((0.0..=100.0).contains(&m.cpu));
    }

    /// A file of this test's own under the temp directory, removed with it.
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(bytes: &[u8]) -> Self {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "monitor-agent-proc-{}-{}.txt",
                std::process::id(),
                N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::write(&path, bytes).unwrap();
            Self(path)
        }

        fn text(&self) -> String {
            read_text(&self.0.to_string_lossy())
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    /// A name that is not UTF-8 costs its own line's name and nothing else:
    /// read strictly, it used to cost the whole file, and with it every
    /// interface's or every mount's figures.
    #[test]
    fn a_name_that_is_not_utf8_does_not_blank_the_rest_of_the_file() {
        let mut net =
            b"Inter-|   Receive                                                |  Transmit\n".to_vec();
        net.extend_from_slice(
            b" face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets\n",
        );
        net.extend_from_slice(b"    eth0: 1000 1 0 0 0 0 0 0 2000 1 0 0 0 0 0 0\n");
        net.extend_from_slice(b"     bad\xff\xfe: 9000 1 0 0 0 0 0 0 9000 1 0 0 0 0 0 0\n");
        net.extend_from_slice(b"    eth1: 300 1 0 0 0 0 0 0 400 1 0 0 0 0 0 0\n");
        let file = Scratch::new(&net);
        assert_eq!(
            parse_net_dev(&fs::read_to_string(&file.0).unwrap_or_default()),
            None,
            "read strictly, there is no text"
        );
        // The oddly named one is an interface like the others: its bytes count.
        assert_eq!(parse_net_dev(&file.text()), Some((10_300, 11_400)));

        let mut mounts = b"/dev/vda1 / ext4 rw 0 0\n".to_vec();
        mounts.extend_from_slice(b"/dev/vdb1 /mnt/data\xff xfs rw 0 0\n");
        let file = Scratch::new(&mounts);
        assert_eq!(parse_mounts(&fs::read_to_string(&file.0).unwrap_or_default()), Vec::<String>::new());
        assert_eq!(parse_mounts(&file.text()), vec!["/", "/mnt/data\u{FFFD}"]);
    }

    /// A probe that takes its time, and counts how many of it were started.
    fn slow_probe(
        started: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> impl FnOnce() -> (u64, u64) + Send + 'static {
        move || {
            started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(600));
            (100, 40)
        }
    }

    /// `statvfs` on a mount whose server has stopped answering does not return.
    /// The report must still go out without blocking the Tokio runtime, and
    /// must reuse its single worker thread rather than spawning one per tick.
    #[tokio::test]
    async fn the_figures_do_not_wait_for_a_mount_that_does_not_answer() {
        use std::sync::atomic::Ordering::SeqCst;
        let started = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut disk = DiskProbe::default();
        let t0 = Instant::now();
        let first = disk.figures_with(slow_probe(started.clone()), Duration::from_millis(20)).await;
        let second = disk.figures_with(slow_probe(started.clone()), Duration::from_millis(20)).await;
        assert_eq!((first, second), ((0, 0), (0, 0)), "nothing is known yet");
        assert!(t0.elapsed() < Duration::from_millis(300), "neither report waited for the mount");
        for _ in 0..200 {
            if started.load(SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(started.load(SeqCst), 1, "one probe under way, not one per report");

        tokio::time::sleep(Duration::from_millis(900)).await;
        let third = disk.figures_with(slow_probe(started.clone()), Duration::from_millis(20)).await;
        assert_eq!(third, (100, 40), "its answer goes out with the next report");
        assert_eq!(started.load(SeqCst), 2, "and the next probe starts only now");

        tokio::time::sleep(Duration::from_millis(900)).await;
        let fresh = disk.figures_with(|| (7, 3), Duration::from_millis(200)).await;
        assert_eq!(fresh, (7, 3), "a probe that answers in time is reported at once");
    }

    #[test]
    fn mount_escapes_shadow_order_arm_cpu_and_global_ip_selection() {
        assert_eq!(unescape_mount_path("/mnt/a\\040b\\011c\\134040d"), "/mnt/a b\tc\\040d");
        // Stack: real ext4 -> tmpfs -> real xfs on top => NOT shadowed because topmost is real!
        let restacked = "/dev/vda1 /data ext4 rw 0 0\n\
                         tmpfs /data tmpfs rw 0 0\n\
                         /dev/vdb1 /data xfs rw 0 0\n";
        assert!(shadowed_mounts(restacked).is_empty());
        // ARM64 cpuinfo without model name falls back cleanly.
        let arm =
            "processor\t: 0\nBogoMIPS\t: 48.00\nCPU part\t: 0xd0c\n\nprocessor\t: 1\nCPU part\t: 0xd0c\n";
        assert_eq!(parse_cpuinfo(arm), ("ARM (0xd0c)".into(), 2));
        // Global unicast wins over private/ULA addresses regardless of NIC order.
        let (v4, v6) = pick_addresses([
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
            IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
            IpAddr::V6("fd00::1".parse().unwrap()),
            IpAddr::V6("2606:4700::1".parse().unwrap()),
        ]);
        assert_eq!(v4, "1.1.1.1");
        assert_eq!(v6, "2606:4700::1");
    }

    #[test]
    fn remote_filesystems_met_less_often_are_left_out_too() {
        let mounts = parse_mounts(
            "/dev/sdk1 /scratch lustre rw 0 0\n\
             /dev/sdl1 /gpfs gpfs rw 0 0\n\
             /dev/sdm1 /afs afs rw 0 0\n\
             /dev/sdn1 /dav davfs rw 0 0\n\
             /dev/sdo1 /shared ocfs2 rw 0 0\n\
             /dev/sdp1 /cluster gfs2 rw 0 0\n\
             /dev/vda1 / ext4 rw 0 0\n",
        );
        assert_eq!(mounts, vec!["/"]);
    }
}

#[cfg(test)]
mod crosscheck {
    use super::*;

    /// The accuracy rule, checked against the tools it names. Constructed /proc
    /// text can only show that the arithmetic is right; it cannot show that the
    /// right field was read, which is the failure this agent exists to prevent.
    ///
    /// Every figure `free` and `df` report is compared, swap included: an
    /// omitted metric is one nothing verifies.
    ///
    /// The tolerance covers movement between the two readings and sits an order
    /// of magnitude below every wrong answer -- the root reserve `df` excludes
    /// and the page cache sysinfo counts as used are both gigabytes.
    ///
    /// Values are printed, so `cargo test crosscheck -- --nocapture` shows them.
    #[tokio::test]
    async fn memory_and_disk_agree_with_free_and_df_on_this_machine() {
        let mut c = Collector::new();
        let m = c.collect().await;
        let gib = |b: u64| b as f64 / 1024.0 / 1024.0 / 1024.0;
        println!("mem  used={:.2}G total={:.2}G", gib(m.mem_used), gib(m.mem_total));
        println!("disk used={:.2}G total={:.2}G", gib(m.disk_used), gib(m.disk_total));
        println!("swap used={:.2}G total={:.2}G", gib(m.swap_used), gib(m.swap_total));
        println!("net  rx_total={:?} tx_total={:?}", m.net_rx_total, m.net_tx_total);

        const TOLERANCE: u64 = 64 * 1024 * 1024;
        let close = |ours: u64, theirs: u64, what: &str| {
            let drift = ours.abs_diff(theirs);
            assert!(drift < TOLERANCE, "{what}: ours={ours} theirs={theirs} drift={drift}");
        };

        // free(1) row "Mem:": its used column is total - available, which is
        // what MemAvailable reports.
        let free = tool("free", &["-b"]);
        let mut row = free.lines().nth(1).expect("free prints a Mem: row").split_whitespace().skip(1);
        let parse = |v: Option<&str>| v.expect("free column").parse::<u64>().expect("a byte count");
        assert_eq!(m.mem_total, parse(row.next()), "MemTotal is not free's total");
        close(m.mem_used, parse(row.next()), "memory");

        // free(1) row "Swap:": total, used, free. The tolerance is far tighter
        // than for memory because the miscount it catches -- subtracting
        // SwapCached -- is single-digit MiB, which the memory tolerance would
        // admit. Swap moves slowly enough for a megabyte to suffice.
        const SWAP_TOLERANCE: u64 = 1024 * 1024;
        let mut row = free.lines().nth(2).expect("free prints a Swap: row").split_whitespace().skip(1);
        assert_eq!(m.swap_total, parse(row.next()), "SwapTotal is not free's swap total");
        let theirs = parse(row.next());
        let drift = m.swap_used.abs_diff(theirs);
        assert!(drift < SWAP_TOLERANCE, "swap: ours={} theirs={theirs} drift={drift}", m.swap_used);

        // df(1) counts the root reserve as free, which is f_bfree rather than
        // f_bavail. Compared against a single filesystem, since df is asked
        // about one while the metric sums every mount.
        let (disk_total, disk_used) = disk_usage(&["/".to_owned()]);
        let df = tool("df", &["-B1", "--output=size,used", "/"]);
        let mut row = df.lines().nth(1).expect("df prints a data row").split_whitespace();
        let parse = |v: Option<&str>| v.expect("df column").parse::<u64>().expect("a byte count");
        assert_eq!(disk_total, parse(row.next()), "f_blocks is not df's size");
        close(disk_used, parse(row.next()), "disk");
    }

    /// A missing tool is a failure rather than grounds for passing quietly:
    /// this test is worthless if it can skip the comparison it exists for.
    fn tool(program: &str, args: &[&str]) -> String {
        let out = std::process::Command::new(program)
            .args(args)
            .env("LC_ALL", "C")
            .output()
            .unwrap_or_else(|e| panic!("{program}(1) is what these numbers are checked against: {e}"));
        assert!(out.status.success(), "{program} exited with {}", out.status);
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}
