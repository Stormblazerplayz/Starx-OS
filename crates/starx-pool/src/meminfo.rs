//! System memory: /proc/meminfo, zram, and the cgroup the caller lives in.
//!
//! Sizes are bytes everywhere in this crate. The kernel prints kB in
//! /proc/meminfo; the conversion happens once, here.

use crate::fsx::Fs;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MemInfo {
    pub total: u64,
    pub free: u64,
    /// What a new allocation could get without pushing anything into swap:
    /// free memory plus the page cache and slab the kernel would give back.
    /// `MemFree` alone is the wrong number -- on an idle machine it is small
    /// because the kernel is using the rest as cache, and it says "full".
    pub available: u64,
    pub buffers: u64,
    pub cached: u64,
    pub shmem: u64,
    pub swap_total: u64,
    pub swap_free: u64,
    /// `MemAvailable` was missing (kernels before 3.14), so `available` is
    /// free + buffers + cached, which over-counts a little.
    pub estimated_available: bool,
}

impl MemInfo {
    pub fn used(&self) -> u64 {
        self.total.saturating_sub(self.available)
    }
}

/// `None` if the text has no `MemTotal`, i.e. is not a /proc/meminfo.
pub fn parse_meminfo(text: &str) -> Option<MemInfo> {
    let mut m = MemInfo::default();
    let mut have_total = false;
    let mut have_avail = false;
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else { continue };
        let mut it = rest.split_whitespace();
        let Some(n) = it.next().and_then(|v| v.parse::<u64>().ok()) else { continue };
        let bytes = match it.next() {
            Some("kB") => n.saturating_mul(1024),
            _ => n,
        };
        match key {
            "MemTotal" => {
                m.total = bytes;
                have_total = true;
            }
            "MemFree" => m.free = bytes,
            "MemAvailable" => {
                m.available = bytes;
                have_avail = true;
            }
            "Buffers" => m.buffers = bytes,
            "Cached" => m.cached = bytes,
            "Shmem" => m.shmem = bytes,
            "SwapTotal" => m.swap_total = bytes,
            "SwapFree" => m.swap_free = bytes,
            _ => {}
        }
    }
    if !have_total {
        return None;
    }
    if !have_avail {
        m.available = (m.free + m.buffers + m.cached).min(m.total);
        m.estimated_available = true;
    }
    Some(m)
}

pub fn read_meminfo(fs: &dyn Fs) -> Option<MemInfo> {
    parse_meminfo(&fs.read("/proc/meminfo")?)
}

// ------------------------------------------------------------------------- zram

/// Compressed swap held in RAM. It adds no memory: its backing is the RAM it
/// is carved from. What it does is let cold anonymous pages take less room, so
/// it is reported beside the pool and not added to it.
#[derive(Clone, Debug, PartialEq)]
pub struct Zram {
    pub device: String,
    pub disksize: u64,
    /// Bytes stored, before compression.
    pub orig: u64,
    pub compressed: u64,
    /// What it costs in RAM right now, compression and bookkeeping included.
    pub mem_used: u64,
}

impl Zram {
    pub fn ratio(&self) -> Option<f64> {
        if self.compressed == 0 {
            None
        } else {
            Some(self.orig as f64 / self.compressed as f64)
        }
    }
}

pub fn read_zram(fs: &dyn Fs) -> Vec<Zram> {
    let mut out = Vec::new();
    for name in fs.list("/sys/block") {
        let is_zram = name.strip_prefix("zram").map(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).unwrap_or(false);
        if !is_zram {
            continue;
        }
        let base = format!("/sys/block/{name}");
        let disksize = fs.read(&format!("{base}/disksize")).and_then(|s| s.trim().parse().ok()).unwrap_or(0);
        if disksize == 0 {
            // A zram device nobody sized: it holds nothing and costs nothing.
            continue;
        }
        let mm = fs.read(&format!("{base}/mm_stat")).unwrap_or_default();
        let mut v = mm.split_whitespace().map(|x| x.parse::<u64>().unwrap_or(0));
        let (orig, compressed, mem_used) = (v.next().unwrap_or(0), v.next().unwrap_or(0), v.next().unwrap_or(0));
        out.push(Zram { device: name, disksize, orig, compressed, mem_used });
    }
    out
}

// ----------------------------------------------------------------------- cgroup

/// The tightest memory limit between the caller and the root of the cgroup
/// tree. A service with `MemoryMax=` can be killed at a number that has
/// nothing to do with `MemAvailable`, so the pool shows both.
#[derive(Clone, Debug, PartialEq)]
pub struct Cgroup {
    pub path: String,
    pub max: u64,
    pub current: u64,
}

impl Cgroup {
    pub fn headroom(&self) -> u64 {
        self.max.saturating_sub(self.current)
    }
}

pub fn read_cgroup(fs: &dyn Fs) -> Option<Cgroup> {
    let own = fs.read("/proc/self/cgroup")?;
    // cgroup v2 is the line "0::/path". A v1 system has one line per
    // controller and no "0::" line; the pool says nothing rather than guess.
    let mut path = own.lines().find_map(|l| l.strip_prefix("0::"))?.trim().to_string();
    let mut best: Option<Cgroup> = None;
    loop {
        let dir = if path == "/" || path.is_empty() { "/sys/fs/cgroup".to_string() } else { format!("/sys/fs/cgroup{path}") };
        if let Some(max_text) = fs.read(&format!("{dir}/memory.max")) {
            let max_text = max_text.trim();
            if max_text != "max" {
                if let Ok(max) = max_text.parse::<u64>() {
                    let current = fs.read(&format!("{dir}/memory.current")).and_then(|s| s.trim().parse().ok()).unwrap_or(0);
                    let c = Cgroup { path: if path.is_empty() { "/".into() } else { path.clone() }, max, current };
                    if best.as_ref().map(|b| c.headroom() < b.headroom()).unwrap_or(true) {
                        best = Some(c);
                    }
                }
            }
        }
        if path == "/" || path.is_empty() {
            break;
        }
        match path.rfind('/') {
            Some(0) => path = "/".to_string(),
            Some(i) => path.truncate(i),
            None => break,
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsx::MemFs;

    // MemTotal and MemAvailable are what a 1 GiB Lite guest reported 30 s after
    // boot (the acceptance report); the other lines are filler of the right
    // shape. The whole file from a real guest is in tests/fixtures.
    const LITE: &str = "MemTotal:        1014336 kB\nMemFree:          852288 kB\nMemAvailable:     883048 kB\nBuffers:            5268 kB\nCached:            63512 kB\nSwapTotal:        524284 kB\nSwapFree:         524284 kB\nShmem:              3072 kB\n";

    #[test]
    fn meminfo_is_in_bytes_and_available_is_not_free() {
        let m = parse_meminfo(LITE).unwrap();
        assert_eq!(m.total, 1014336 * 1024);
        assert_eq!(m.available, 883048 * 1024);
        assert_eq!(m.used(), (1014336 - 883048) * 1024);
        assert!(m.available > m.free, "available counts the cache the kernel would give back");
        assert!(!m.estimated_available);
    }

    #[test]
    fn a_kernel_without_memavailable_gets_an_estimate_and_says_so() {
        let m = parse_meminfo("MemTotal: 1000 kB\nMemFree: 100 kB\nBuffers: 50 kB\nCached: 150 kB\n").unwrap();
        assert!(m.estimated_available);
        assert_eq!(m.available, 300 * 1024);
        assert!(parse_meminfo("nothing here\n").is_none());
    }

    #[test]
    fn zram_reports_its_ratio_and_skips_an_unsized_device() {
        let fs = MemFs::new()
            .dir("/sys/block", &["vda", "zram0", "zram1", "zramfoo"])
            .file("/sys/block/zram0/disksize", "536870912\n")
            .file("/sys/block/zram0/mm_stat", "  41943040  10485760  12582912         0  13631488        10        0        0\n")
            .file("/sys/block/zram1/disksize", "0\n");
        let z = read_zram(&fs);
        assert_eq!(z.len(), 1);
        assert_eq!(z[0].device, "zram0");
        assert_eq!(z[0].ratio(), Some(4.0));
        assert_eq!(z[0].mem_used, 12582912);
    }

    #[test]
    fn the_cgroup_limit_that_binds_is_the_tightest_one_on_the_way_up() {
        let fs = MemFs::new()
            .file("/proc/self/cgroup", "0::/user.slice/user-1000.slice/session-1.scope\n")
            .file("/sys/fs/cgroup/user.slice/user-1000.slice/session-1.scope/memory.max", "max\n")
            .file("/sys/fs/cgroup/user.slice/user-1000.slice/memory.max", "419430400\n")
            .file("/sys/fs/cgroup/user.slice/user-1000.slice/memory.current", "209715200\n")
            .file("/sys/fs/cgroup/user.slice/memory.max", "max\n");
        let c = read_cgroup(&fs).unwrap();
        assert_eq!(c.path, "/user.slice/user-1000.slice");
        assert_eq!(c.max, 400 << 20);
        assert_eq!(c.headroom(), 200 << 20);
        // two finite limits on the way up: the one with less room left is the one that binds
        let fs = fs
            .file("/sys/fs/cgroup/user.slice/user-1000.slice/session-1.scope/memory.max", "104857600\n")
            .file("/sys/fs/cgroup/user.slice/user-1000.slice/session-1.scope/memory.current", "94371840\n");
        let c = read_cgroup(&fs).unwrap();
        assert_eq!(c.path, "/user.slice/user-1000.slice/session-1.scope", "10 MiB left beats 200 MiB left");
        assert_eq!(c.headroom(), 10 << 20);
        assert!(read_cgroup(&MemFs::new().file("/proc/self/cgroup", "12:memory:/x\n")).is_none(), "v1 is not guessed at");
    }
}
