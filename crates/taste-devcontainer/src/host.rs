//! This host's own resources, metered on the VMs' clock
//! ([`taste_core::activity::BUCKET`]): what the Resources view's first row
//! draws.
//!
//! The row's graphs are utilization, as every other row's are, but on a
//! fixed 0–100% scale, so the room above the line is the headroom. Its
//! colour is congestion rather than utilization: a host at full CPU with
//! nothing waiting is a host doing its work, and one whose builds stall on
//! memory is not, however busy each looks (David, 2026-12-07: "I'm mostly
//! interested in available headroom; what's congested"). So a graph turns
//! amber when the kernel's pressure-stall information says work is
//! waiting on its resource, or when free space is under a line the IDE
//! warns at; and red only for a failure — the disk guard pausing VMs, or
//! the kernel's out-of-memory killer having had to act — since red is for
//! failures and nothing else.

use std::path::Path;

use taste_core::activity::{Count, BUCKETS};

/// What the kernel says of this host at one moment: cumulative counters,
/// for the differences, and levels.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct HostStats {
    /// Jiffies spent busy, and in all, across every CPU.
    pub cpu_busy: u64,
    pub cpu_total: u64,
    pub memory_total_kib: u64,
    pub memory_available_kib: u64,
    pub swap_total_kib: u64,
    pub swap_free_kib: u64,
    /// Processes the out-of-memory killer has killed since boot.
    pub oom_kills: u64,
    /// Sectors read and written on the host's disks since boot.
    pub disk_sectors: u64,
    /// Bytes in and out of every interface but loopback since boot.
    pub network_bytes: u64,
    pub pressure: Pressure,
    /// The volume the VMs' disks are on.
    pub disk_free: u64,
    pub disk_total: u64,
}

/// The kernel's pressure-stall information, each the share of the last
/// minute (`avg60`, in percent) in which work waited on that resource:
/// `some` while at least one task did, `full` while every task did.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Pressure {
    pub cpu_some: f32,
    pub memory_some: f32,
    pub memory_full: f32,
    pub io_some: f32,
    pub io_full: f32,
}

/// Over this share of the last minute with some task waiting for a CPU,
/// the CPU is congested: more is runnable than the host has CPUs for.
pub const CPU_CONGESTED_PCT: f32 = 50.0;
/// Over this share with some task waiting on memory — reclaiming, or
/// faulting back what was swapped out — memory is congested.
pub const MEMORY_CONGESTED_PCT: f32 = 10.0;
/// Under this share of memory available, memory is low whatever the
/// pressure says yet.
pub const MEMORY_LOW_PCT: u64 = 10;
/// Over this share with every task waiting on the disks, I/O is congested.
pub const IO_CONGESTED_PCT: f32 = 10.0;

/// Read the host now, its disk being the volume `disk_dir` is on.
/// Blocking: a handful of `/proc` reads and a `statvfs`.
pub fn read(disk_dir: &Path) -> HostStats {
    let file = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    let (cpu_busy, cpu_total) = parse_cpu(&file("/proc/stat"));
    let meminfo = file("/proc/meminfo");
    let (disk_free, disk_total) = taste_core::environment::disk_room(disk_dir).unwrap_or((0, 0));
    let psi = |what: &str| parse_psi(&file(&format!("/proc/pressure/{what}")));
    let (cpu_some, _) = psi("cpu");
    let (memory_some, memory_full) = psi("memory");
    let (io_some, io_full) = psi("io");
    HostStats {
        cpu_busy,
        cpu_total,
        memory_total_kib: meminfo_kib(&meminfo, "MemTotal"),
        memory_available_kib: meminfo_kib(&meminfo, "MemAvailable"),
        swap_total_kib: meminfo_kib(&meminfo, "SwapTotal"),
        swap_free_kib: meminfo_kib(&meminfo, "SwapFree"),
        oom_kills: parse_oom_kills(&file("/proc/vmstat")),
        disk_sectors: parse_disk_sectors(&file("/proc/diskstats"), is_whole_disk),
        network_bytes: parse_network_bytes(&file("/proc/net/dev")),
        pressure: Pressure {
            cpu_some,
            memory_some,
            memory_full,
            io_some,
            io_full,
        },
        disk_free,
        disk_total,
    }
}

/// `/proc/stat`'s first line as (busy, total) jiffies. Idle is `idle` and
/// `iowait`; `guest` and `guest_nice` are already in `user` and `nice`, so
/// the total stops at `steal`.
fn parse_cpu(stat: &str) -> (u64, u64) {
    let Some(line) = stat.lines().find(|l| l.starts_with("cpu ")) else {
        return (0, 0);
    };
    let fields: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .take(8)
        .filter_map(|f| f.parse().ok())
        .collect();
    let total: u64 = fields.iter().sum();
    let idle = fields.get(3).copied().unwrap_or(0) + fields.get(4).copied().unwrap_or(0);
    (total.saturating_sub(idle), total)
}

/// One `/proc/meminfo` field, in KiB.
fn meminfo_kib(meminfo: &str, key: &str) -> u64 {
    meminfo
        .lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
        .unwrap_or(0)
}

/// `/proc/vmstat`'s `oom_kill`.
fn parse_oom_kills(vmstat: &str) -> u64 {
    vmstat
        .lines()
        .find_map(|line| line.strip_prefix("oom_kill "))
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or(0)
}

/// A `/proc/pressure/*` file's `avg60`s, as (some, full).
fn parse_psi(text: &str) -> (f32, f32) {
    let avg60 = |kind: &str| {
        text.lines()
            .find(|line| line.starts_with(kind))
            .and_then(|line| {
                line.split_whitespace()
                    .find_map(|field| field.strip_prefix("avg60="))
            })
            .and_then(|n| n.parse().ok())
            .unwrap_or(0.0)
    };
    (avg60("some"), avg60("full"))
}

/// Sectors read and written, summed over the devices `is_disk` admits.
fn parse_disk_sectors(diskstats: &str, is_disk: impl Fn(&str) -> bool) -> u64 {
    diskstats
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 10 || !is_disk(fields[2]) {
                return None;
            }
            let read: u64 = fields[5].parse().ok()?;
            let written: u64 = fields[9].parse().ok()?;
            Some(read + written)
        })
        .sum()
}

/// A device that is a disk of its own: listed under `/sys/block`, which a
/// partition is not, and none of the kinds that stand on another disk
/// (device-mapper's encryption and volumes, software RAID) or on memory,
/// whose sectors are counted where they land.
fn is_whole_disk(name: &str) -> bool {
    const LAYERED: [&str; 7] = ["loop", "ram", "zram", "dm-", "md", "sr", "nbd"];
    !LAYERED.iter().any(|prefix| name.starts_with(prefix))
        && Path::new("/sys/block").join(name).exists()
}

/// Bytes received and sent, summed over every interface but loopback.
fn parse_network_bytes(net_dev: &str) -> u64 {
    net_dev
        .lines()
        .filter_map(|line| {
            let (name, counters) = line.split_once(':')?;
            if name.trim() == "lo" {
                return None;
            }
            let fields: Vec<u64> = counters
                .split_whitespace()
                .filter_map(|f| f.parse().ok())
                .collect();
            Some(fields.first()? + fields.get(8)?)
        })
        .sum()
}

/// The host's last five minutes, and what it is now.
#[derive(Debug, Clone, PartialEq)]
pub struct HostUsage {
    /// Percent of the CPUs busy.
    pub cpu: [Count; BUCKETS],
    /// Percent of memory in use (all but what is available).
    pub memory: [Count; BUCKETS],
    /// Percent of the VMs' disk volume used.
    pub disk: [Count; BUCKETS],
    /// KiB/s in and out.
    pub network: [Count; BUCKETS],
    /// Processes the out-of-memory killer killed in each bucket.
    pub oom_kills: [Count; BUCKETS],
    pub now: Option<HostNow>,
    pub cpus: u32,
    /// The host's memory against what its VMs commit, read less often
    /// than the rest (it asks systemd), when it has been read.
    pub room: Option<crate::pool::MemoryRoom>,
}

impl Default for HostUsage {
    fn default() -> Self {
        Self {
            cpu: [0; BUCKETS],
            memory: [0; BUCKETS],
            disk: [0; BUCKETS],
            network: [0; BUCKETS],
            oom_kills: [0; BUCKETS],
            now: None,
            cpus: crate::sizing::host_cpus(),
            room: None,
        }
    }
}

/// The host's latest reading, as the row's words and tooltips say it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HostNow {
    pub cpu_busy_pct: u16,
    pub memory_total_mib: u64,
    pub memory_available_mib: u64,
    pub swap_total_mib: u64,
    pub swap_used_mib: u64,
    pub disk_free: u64,
    pub disk_total: u64,
    pub disk_io_kib_s: u32,
    pub network_kib_s: u32,
    pub pressure: Pressure,
}

/// How a resource of the host stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Strain {
    Clear,
    /// Congested or running low: amber, with why.
    Congested(String),
    /// Something has failed for want of it: red, with what.
    Failed(String),
}

impl Strain {
    fn worst(self, other: Strain) -> Strain {
        match (&self, &other) {
            (Strain::Failed(_), _) => self,
            (_, Strain::Failed(_)) => other,
            (Strain::Congested(_), _) => self,
            _ => other,
        }
    }
}

impl HostUsage {
    /// One more reading: the series shift by a bucket and take it.
    pub fn push(&mut self, now: HostNow, oom_kills: u64) {
        fn shift(ring: &mut [Count], value: u64) {
            ring.rotate_left(1);
            if let Some(last) = ring.last_mut() {
                *last = Count::try_from(value).unwrap_or(Count::MAX);
            }
        }
        let used_pct = |free: u64, total: u64| {
            (total.saturating_sub(free) * 100 + total / 2)
                .checked_div(total)
                .unwrap_or(0)
        };
        shift(&mut self.cpu, u64::from(now.cpu_busy_pct));
        shift(
            &mut self.memory,
            used_pct(now.memory_available_mib, now.memory_total_mib),
        );
        shift(&mut self.disk, used_pct(now.disk_free, now.disk_total));
        shift(&mut self.network, u64::from(now.network_kib_s));
        shift(&mut self.oom_kills, oom_kills);
        self.now = Some(now);
    }

    /// Whether work is waiting for a CPU.
    pub fn cpu_strain(&self) -> Strain {
        let Some(now) = &self.now else {
            return Strain::Clear;
        };
        if now.pressure.cpu_some >= CPU_CONGESTED_PCT {
            return Strain::Congested(format!(
                "work waited for a CPU {:.0}% of the last minute",
                now.pressure.cpu_some
            ));
        }
        Strain::Clear
    }

    /// Whether the killer has had to act, and whether work is waiting on
    /// memory or little is left.
    pub fn memory_strain(&self) -> Strain {
        let killed: u32 = self.oom_kills.iter().map(|n| u32::from(*n)).sum();
        if killed > 0 {
            return Strain::Failed(format!(
                "the kernel killed {killed} process{} for memory in the last five minutes",
                if killed == 1 { "" } else { "es" }
            ));
        }
        let Some(now) = &self.now else {
            return Strain::Clear;
        };
        let mut strain = Strain::Clear;
        if now.memory_total_mib > 0
            && now.memory_available_mib * 100 < now.memory_total_mib * MEMORY_LOW_PCT
        {
            strain = Strain::Congested(format!(
                "{} available, under {MEMORY_LOW_PCT}% of the host's",
                gib(now.memory_available_mib << 20)
            ));
        }
        if now.pressure.memory_some >= MEMORY_CONGESTED_PCT {
            strain = strain.worst(Strain::Congested(format!(
                "work waited on memory {:.0}% of the last minute",
                now.pressure.memory_some
            )));
        }
        strain
    }

    /// Whether the guard has paused VMs for room, whether free space is
    /// under a line the IDE warns at, and whether work is waiting on the
    /// disks.
    pub fn disk_strain(&self) -> Strain {
        let Some(now) = &self.now else {
            return Strain::Clear;
        };
        if now.disk_total > 0 && now.disk_free < taste_core::environment::MIN_FREE_DISK_BYTES {
            return Strain::Failed(format!(
                "{} free, under the {} kept for the desktop: VMs writing to it are paused",
                gib(now.disk_free),
                gib(taste_core::environment::MIN_FREE_DISK_BYTES)
            ));
        }
        if now.disk_total > 0 && crate::sizing::disk_tier(now.disk_free).is_some() {
            return Strain::Congested(format!(
                "{} free; VMs writing to it are paused under {}",
                gib(now.disk_free),
                gib(taste_core::environment::MIN_FREE_DISK_BYTES)
            ));
        }
        if now.pressure.io_full >= IO_CONGESTED_PCT {
            return Strain::Congested(format!(
                "all work waited on the disks {:.0}% of the last minute",
                now.pressure.io_full
            ));
        }
        Strain::Clear
    }

    /// The row's words, the headroom: memory free, and the disk free,
    /// each a line its resource's strain colours. `None` before the first
    /// reading.
    pub fn headroom(&self) -> Option<(String, String)> {
        let now = self.now.as_ref()?;
        Some((
            format!("{} memory free", gib_short(now.memory_available_mib << 20)),
            format!("{} disk free", gib_short(now.disk_free)),
        ))
    }

    /// The CPU graph's tooltip.
    pub fn cpu_words(&self) -> String {
        let Some(now) = &self.now else {
            return "CPU".to_string();
        };
        let mut words = format!(
            "CPU — {}% idle of {} CPUs; {}% busy at the peak of the last five minutes. Work \
             waited for a CPU {:.0}% of the last minute",
            100u16.saturating_sub(now.cpu_busy_pct),
            self.cpus,
            peak(&self.cpu),
            now.pressure.cpu_some
        );
        if let Strain::Congested(why) = self.cpu_strain() {
            words = format!("CPU — congested: {why}\n\n{words}");
        }
        words
    }

    /// The memory graph's tooltip.
    pub fn memory_words(&self) -> String {
        let Some(now) = &self.now else {
            return "Memory".to_string();
        };
        let mut words = format!(
            "Memory — {} available of {}; {}% in use at the peak of the last five minutes",
            gib(now.memory_available_mib << 20),
            gib(now.memory_total_mib << 20),
            peak(&self.memory)
        );
        if let Some(room) = &self.room {
            let more = room.available_mib() / room.vm_mib.max(1);
            words.push_str(&format!(
                ". The VMs running commit {}; room for {more} more of {} each",
                gib(room.committed_mib << 20),
                gib(room.vm_mib << 20)
            ));
        }
        if now.swap_total_mib > 0 {
            words.push_str(&format!(
                ". Swap: {} of {} in use",
                gib(now.swap_used_mib << 20),
                gib(now.swap_total_mib << 20)
            ));
        }
        words.push_str(&format!(
            ". Work waited on memory {:.0}% of the last minute",
            now.pressure.memory_some
        ));
        match self.memory_strain() {
            Strain::Clear => words,
            Strain::Congested(why) => format!("Memory — congested: {why}\n\n{words}"),
            Strain::Failed(why) => format!("Memory — {why}\n\n{words}"),
        }
    }

    /// The disk graph's tooltip.
    pub fn disk_words(&self) -> String {
        let Some(now) = &self.now else {
            return "Disk".to_string();
        };
        let words = format!(
            "Disk — {} free of {}, the volume the VMs' disks grow into; {} read and written \
             now. All work waited on the disks {:.0}% of the last minute",
            gib(now.disk_free),
            gib(now.disk_total),
            rate(now.disk_io_kib_s),
            now.pressure.io_full
        );
        match self.disk_strain() {
            Strain::Clear => words,
            Strain::Congested(why) => format!("Disk — {why}\n\n{words}"),
            Strain::Failed(why) => format!("Disk — {why}\n\n{words}"),
        }
    }

    /// The network graph's tooltip.
    pub fn network_words(&self) -> String {
        let Some(now) = &self.now else {
            return "Network".to_string();
        };
        format!(
            "Network — {} now, {} at the peak of the last five minutes",
            rate(now.network_kib_s),
            rate(u32::from(peak(&self.network)))
        )
    }
}

/// The host's meter: the last raw reading, for the differences, and the
/// series so far.
#[derive(Debug, Default)]
pub struct HostMeter {
    last: Option<(std::time::Instant, HostStats)>,
    pub usage: HostUsage,
}

impl HostMeter {
    /// Take a reading made at `at`. The first one only sets the baseline.
    pub fn take(&mut self, at: std::time::Instant, stats: HostStats) {
        if let Some((then, before)) = self.last {
            let seconds = at.duration_since(then).as_secs_f64().max(0.001);
            let busy = stats.cpu_busy.saturating_sub(before.cpu_busy);
            let total = stats.cpu_total.saturating_sub(before.cpu_total);
            let cpu_busy_pct = (busy * 100 + total / 2)
                .checked_div(total)
                .unwrap_or(0)
                .min(100) as u16;
            let per_second_kib = |bytes: u64| ((bytes as f64 / 1024.0) / seconds).round() as u32;
            let now = HostNow {
                cpu_busy_pct,
                memory_total_mib: stats.memory_total_kib >> 10,
                memory_available_mib: stats.memory_available_kib >> 10,
                swap_total_mib: stats.swap_total_kib >> 10,
                swap_used_mib: stats.swap_total_kib.saturating_sub(stats.swap_free_kib) >> 10,
                disk_free: stats.disk_free,
                disk_total: stats.disk_total,
                disk_io_kib_s: per_second_kib(
                    stats.disk_sectors.saturating_sub(before.disk_sectors) * 512,
                ),
                network_kib_s: per_second_kib(
                    stats.network_bytes.saturating_sub(before.network_bytes),
                ),
                pressure: stats.pressure,
            };
            self.usage
                .push(now, stats.oom_kills.saturating_sub(before.oom_kills));
        }
        self.last = Some((at, stats));
    }
}

fn peak(series: &[Count]) -> Count {
    series.iter().copied().max().unwrap_or(0)
}

/// `184.2 GiB`, `612 MiB`.
fn gib(bytes: u64) -> String {
    const GIB: u64 = 1 << 30;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else {
        format!("{} MiB", bytes >> 20)
    }
}

/// `184 GiB`, `9.6 GiB`: a whole number once it is big enough that the
/// tenth says nothing.
fn gib_short(bytes: u64) -> String {
    const GIB: u64 = 1 << 30;
    if bytes >= 100 * GIB {
        format!("{} GiB", bytes / GIB)
    } else {
        gib(bytes)
    }
}

/// `12 KiB/s`, `3.4 MiB/s`.
fn rate(kib_s: u32) -> String {
    if kib_s >= 1024 {
        format!("{:.1} MiB/s", f64::from(kib_s) / 1024.0)
    } else {
        format!("{kib_s} KiB/s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn the_kernels_files_are_read_as_they_are_written() {
        let stat = "cpu  100 5 50 800 20 3 2 1 9 0\ncpu0 1 2 3 4 5 6 7 8 9 0\n";
        // Total stops at steal (100+5+50+800+20+3+2+1); idle is idle and
        // iowait.
        assert_eq!(parse_cpu(stat), (161, 981));
        let meminfo = "MemTotal:       65536000 kB\nMemFree:  1 kB\nMemAvailable:   32768000 kB\n";
        assert_eq!(meminfo_kib(meminfo, "MemAvailable"), 32_768_000);
        assert_eq!(meminfo_kib(meminfo, "Mem"), 0, "a field is named whole");
        assert_eq!(parse_oom_kills("pgfault 3\noom_kill 7\n"), 7);
        let psi = "some avg10=12.50 avg60=30.25 avg300=1.00 total=1\n\
                   full avg10=0.00 avg60=4.50 avg300=0.00 total=1\n";
        assert_eq!(parse_psi(psi), (30.25, 4.5));
        assert_eq!(
            parse_psi(""),
            (0.0, 0.0),
            "a kernel without PSI is unstrained"
        );
        let diskstats = " 259 0 nvme0n1 10 0 1000 0 20 0 3000 0 0 0 0\n \
                         259 1 nvme0n1p1 10 0 999 0 20 0 2999 0 0 0 0\n \
                         253 0 dm-0 10 0 900 0 20 0 2900 0 0 0 0\n";
        assert_eq!(
            parse_disk_sectors(diskstats, |name| name == "nvme0n1"),
            4000,
            "the disk's own line, not its partition's or the mapping over it"
        );
        let net = "Inter-|   Receive\n face |bytes packets\n\
                   lo: 999 1 0 0 0 0 0 0 999 1 0 0 0 0 0 0\n\
                   eth0: 100 1 0 0 0 0 0 0 50 1 0 0 0 0 0 0\n\
                   wlan0: 10 1 0 0 0 0 0 0 5 1 0 0 0 0 0 0\n";
        assert_eq!(parse_network_bytes(net), 165);
    }

    fn stats(busy: u64, total: u64) -> HostStats {
        HostStats {
            cpu_busy: busy,
            cpu_total: total,
            memory_total_kib: 64 << 20,
            memory_available_kib: 16 << 20,
            disk_free: 184 * GIB,
            disk_total: 930 * GIB,
            ..HostStats::default()
        }
    }

    #[test]
    fn a_reading_is_measured_against_the_one_before() {
        let mut meter = HostMeter::default();
        let start = std::time::Instant::now();
        meter.take(start, stats(0, 0));
        assert_eq!(meter.usage.now, None, "the first only sets the baseline");
        let mut next = stats(300, 1000);
        next.disk_sectors = 2048 * 5;
        next.oom_kills = 0;
        meter.take(start + std::time::Duration::from_secs(5), next);
        let now = meter.usage.now.unwrap();
        assert_eq!(now.cpu_busy_pct, 30);
        assert_eq!(now.disk_io_kib_s, 1024, "5 MiB in five seconds");
        assert_eq!(meter.usage.cpu[BUCKETS - 1], 30);
        assert_eq!(
            meter.usage.memory[BUCKETS - 1],
            75,
            "16 of 64 GiB available"
        );
        assert_eq!(meter.usage.disk[BUCKETS - 1], 80);
        assert_eq!(meter.usage.memory_strain(), Strain::Clear);
        assert_eq!(meter.usage.disk_strain(), Strain::Clear);
        assert_eq!(
            meter.usage.headroom(),
            Some((
                "16.0 GiB memory free".to_string(),
                "184 GiB disk free".to_string()
            ))
        );
    }

    #[test]
    fn congestion_is_amber_and_a_failure_red() {
        let mut usage = HostUsage::default();
        let now = HostNow {
            cpu_busy_pct: 100,
            memory_total_mib: 65536,
            memory_available_mib: 32768,
            swap_total_mib: 0,
            swap_used_mib: 0,
            disk_free: 184 * GIB,
            disk_total: 930 * GIB,
            disk_io_kib_s: 0,
            network_kib_s: 0,
            pressure: Pressure::default(),
        };
        usage.push(now, 0);
        assert_eq!(
            usage.cpu_strain(),
            Strain::Clear,
            "a CPU all busy with nothing waiting is doing its work"
        );
        let mut waiting = now;
        waiting.pressure.cpu_some = 80.0;
        waiting.pressure.memory_some = 15.0;
        usage.push(waiting, 0);
        assert!(matches!(usage.cpu_strain(), Strain::Congested(_)));
        assert!(matches!(usage.memory_strain(), Strain::Congested(_)));
        // A kill stays in the window's five minutes, and is a failure.
        usage.push(now, 1);
        usage.push(now, 0);
        assert!(
            matches!(usage.memory_strain(), Strain::Failed(why) if why.contains("killed 1 process "))
        );
        let mut low = now;
        low.disk_free = 40 * GIB;
        usage.push(low, 0);
        assert!(matches!(usage.disk_strain(), Strain::Congested(_)));
        let mut floor = now;
        floor.disk_free = 9 * GIB;
        usage.push(floor, 0);
        assert!(matches!(usage.disk_strain(), Strain::Failed(why) if why.contains("paused")));
        // The disk's tooltip leads with its failure.
        assert!(usage.disk_words().starts_with("Disk — 9.0 GiB free, under"));
    }
}
