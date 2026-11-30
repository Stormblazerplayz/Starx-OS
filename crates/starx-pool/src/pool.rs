//! The pool: RAM, plus the device memory that is really extra, as one number --
//! and the number that matters, which is smaller.
//!
//! `nominal` is the sum of the chips: RAM plus the VRAM of every *discrete*
//! card. It is what the spec sheets add up to and it is not capacity. What a
//! model can actually use is `usable`:
//!
//! ```text
//!   usable = (RAM available - reserve)  +  sum over cards of (VRAM free - reserve)
//! ```
//!
//! "Available" is the kernel's MemAvailable: free memory plus the cache it
//! would hand back. The reserve is what the machine needs to stay itself --
//! the desktop growing, a browser opening, the card's own display buffers --
//! and it scales with the machine, because two gigabytes is a sensible reserve
//! on a 32 GiB desktop and more than a whole 640 MB guest.

use crate::devices::{self, Device, Overrides};
use crate::fsx::Fs;
use crate::meminfo::{self, Cgroup, MemInfo, Zram};

pub const MIB: u64 = 1 << 20;
pub const GIB: u64 = 1 << 30;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reserve {
    pub ram_frac: f64,
    pub ram_min: u64,
    pub ram_max: u64,
    pub dev_frac: f64,
    pub dev_min: u64,
    pub dev_max: u64,
}

impl Reserve {
    /// Starx's default: 8% of RAM kept back (48 MiB .. 2 GiB), 12.5% of each
    /// card's memory (128 MiB .. 1 GiB). On the 31 GiB desktop that is 2 GiB
    /// and 1 GiB, the numbers the Windows gauge uses; on a 1 GiB guest it is
    /// 79 MiB.
    pub fn starx() -> Reserve {
        Reserve { ram_frac: 0.08, ram_min: 48 * MIB, ram_max: 2 * GIB, dev_frac: 0.125, dev_min: 128 * MIB, dev_max: GIB }
    }

    /// The same margin whatever the size: what the Windows gauge does.
    pub fn fixed(ram: u64, dev: u64) -> Reserve {
        Reserve { ram_frac: 0.0, ram_min: ram, ram_max: ram, dev_frac: 0.0, dev_min: dev, dev_max: dev }
    }

    pub fn ram(&self, total: u64) -> u64 {
        ((total as f64 * self.ram_frac) as u64).clamp(self.ram_min, self.ram_max)
    }

    pub fn dev(&self, total: u64) -> u64 {
        ((total as f64 * self.dev_frac) as u64).clamp(self.dev_min, self.dev_max)
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    /// Look at the graphics adapters. Off for a caller that wants RAM only.
    pub gpu: bool,
    pub reserve: Reserve,
}

impl Default for Options {
    fn default() -> Options {
        Options { gpu: true, reserve: Reserve::starx() }
    }
}

#[derive(Clone, Debug)]
pub struct Pool {
    pub ram: MemInfo,
    pub zram: Vec<Zram>,
    pub cgroup: Option<Cgroup>,
    pub devices: Vec<Device>,
    pub reserve: Reserve,
    pub notes: Vec<String>,
}

impl Pool {
    pub fn ram_reserve(&self) -> u64 {
        self.reserve.ram(self.ram.total)
    }

    pub fn ram_usable(&self) -> u64 {
        self.ram.available.saturating_sub(self.ram_reserve())
    }

    /// The adapters that add memory.
    pub fn cards(&self) -> impl Iterator<Item = &Device> {
        self.devices.iter().filter(|d| d.adds_capacity())
    }

    pub fn dev_total(&self) -> u64 {
        self.cards().map(|d| d.vram_total.unwrap_or(0)).sum()
    }

    /// Free memory on the cards whose use is known. A card whose usage the
    /// kernel does not report contributes nothing here -- see `usable`.
    pub fn dev_free(&self) -> u64 {
        self.cards().filter_map(|d| d.free()).sum()
    }

    pub fn dev_reserve(&self) -> u64 {
        self.cards().map(|d| self.reserve.dev(d.vram_total.unwrap_or(0))).sum()
    }

    pub fn dev_usable(&self) -> u64 {
        self.cards()
            .map(|d| match d.free() {
                Some(f) => f.saturating_sub(self.reserve.dev(d.vram_total.unwrap_or(0))),
                // total known, used not: it cannot be planned against
                None => 0,
            })
            .sum()
    }

    /// What the spec sheets add up to.
    pub fn nominal(&self) -> u64 {
        self.ram.total + self.dev_total()
    }

    /// What a load can plan on right now.
    pub fn usable(&self) -> u64 {
        self.ram_usable() + self.dev_usable()
    }

    /// RAM a process in the caller's cgroup can still get before the cgroup's
    /// own limit stops it, if that limit is tighter than the machine's.
    pub fn ram_usable_here(&self) -> u64 {
        match &self.cgroup {
            Some(c) => self.ram_usable().min(c.headroom()),
            None => self.ram_usable(),
        }
    }
}

/// Read the machine. `Err` only if /proc/meminfo cannot be read, i.e. this is
/// not Linux or /proc is not mounted.
pub fn snapshot(fs: &dyn Fs, opt: &Options) -> Result<Pool, String> {
    let ram = meminfo::read_meminfo(fs).ok_or_else(|| "/proc/meminfo is unreadable -- is /proc mounted?".to_string())?;
    let zram = meminfo::read_zram(fs);
    let cgroup = meminfo::read_cgroup(fs);
    let mut notes = Vec::new();
    let devices = if opt.gpu {
        let ov = Overrides::parse(&fs.read("/etc/starx/pool.conf").unwrap_or_default());
        devices::probe(fs, &ov)
    } else {
        Vec::new()
    };
    if ram.estimated_available {
        notes.push("this kernel has no MemAvailable; available memory is estimated from free + cache and runs a little high".to_string());
    }
    for d in &devices {
        if d.adds_capacity() && d.vram_used.is_none() {
            notes.push(format!("{} ({}): the kernel gives its size but not its use, so none of it is counted as usable", d.card, d.name()));
        }
    }
    let p = Pool { ram, zram, cgroup, devices, reserve: opt.reserve, notes };
    let mut p = p;
    if let Some(c) = &p.cgroup {
        if c.headroom() < p.ram_usable() {
            let msg = format!(
                "the cgroup {} is limited to {} with {} in use, tighter than the machine's {} usable",
                c.path,
                fmt_bytes(c.max),
                fmt_bytes(c.current),
                fmt_bytes(p.ram_usable())
            );
            p.notes.push(msg);
        }
    }
    Ok(p)
}

/// "7.91 GiB", "512 MiB", "3.4 MiB", "0 B".
pub fn fmt_bytes(b: u64) -> String {
    if b >= GIB {
        format!("{:.2} GiB", b as f64 / GIB as f64)
    } else if b >= 10 * MIB {
        format!("{} MiB", (b + MIB / 2) / MIB)
    } else if b >= MIB / 10 {
        format!("{:.1} MiB", b as f64 / MIB as f64)
    } else {
        format!("{b} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::Kind;
    use crate::fsx::MemFs;

    /// RAM in MiB, available in MiB.
    fn host(total: u64, avail: u64) -> MemFs {
        MemFs::new().file("/proc/meminfo", &format!("MemTotal: {} kB\nMemFree: 1 kB\nMemAvailable: {} kB\n", total * 1024, avail * 1024))
    }

    fn arc(total: u64, used: u64) -> MemFs {
        MemFs::new()
            .file("/sys/class/drm/card0/device/vendor", "0x8086\n")
            .file("/sys/class/drm/card0/device/device", "0x56a2\n")
            .link("/sys/class/drm/card0/device/driver", "i915")
            .link("/sys/class/drm/card0/device", "0000:03:00.0")
            .file("/sys/class/drm/card0/lmem_total_bytes", &format!("{}\n", total * MIB))
            .file("/sys/class/drm/card0/lmem_avail_bytes", &format!("{}\n", (total - used) * MIB))
    }

    #[test]
    fn the_windows_gauge_numbers_come_out_the_same() {
        // Chip's pinned vector (crew-notes/chip-pool-gauge.md): this PC read
        // RAM 31,849 MiB with 10,527 MiB available, the Arc 8,098 MiB with
        // 7,163 free; the gauge says usable 14,618 MiB and nominal 39.0 GiB.
        let fs = host(31849, 10527).merge(arc(8098, 8098 - 7163));
        let opt = Options { gpu: true, reserve: Reserve::fixed(2048 * MIB, 1024 * MIB) };
        let p = snapshot(&fs, &opt).unwrap();
        assert_eq!(p.usable() / MIB, 14618);
        assert_eq!(p.ram_usable() / MIB, 10527 - 2048);
        assert_eq!(p.dev_usable() / MIB, 7163 - 1024);
        assert_eq!(p.nominal() / MIB, 31849 + 8098);
        assert_eq!(fmt_bytes(p.nominal()), "39.01 GiB");
    }

    #[test]
    fn the_default_reserve_scales_with_the_machine() {
        let r = Reserve::starx();
        assert_eq!(r.ram(31849 * MIB), 2 * GIB, "a big desktop keeps two gigabytes");
        assert_eq!(r.ram(1014336 * 1024) / MIB, 79, "a 1 GiB guest keeps 79 MiB");
        assert_eq!(r.ram(200 * MIB), 48 * MIB, "and never less than 48 MiB");
        assert_eq!(r.dev(8098 * MIB) / MIB, 1012);
        assert_eq!(r.dev(64 * MIB), 128 * MIB);
        assert_eq!(r.dev(64 * GIB), GIB);
    }

    #[test]
    fn a_guest_with_only_an_emulated_adapter_has_a_pool_of_exactly_its_ram() {
        let fs = host(990, 862)
            .file("/sys/class/drm/card0/device/vendor", "0x15ad\n")
            .file("/sys/class/drm/card0/device/device", "0x0405\n")
            .link("/sys/class/drm/card0/device/driver", "vmwgfx")
            .file("/sys/class/drm/card0/device/mem_info_vram_total", "134217728\n");
        let p = snapshot(&fs, &Options::default()).unwrap();
        assert_eq!(p.nominal(), 990 * MIB, "the 128 MiB the hypervisor carved out is not extra");
        assert_eq!(p.dev_total(), 0);
        assert_eq!(p.devices.len(), 1);
        assert_eq!(p.devices[0].kind, Kind::Virtual);
        assert_eq!(p.usable(), p.ram_usable());
    }

    #[test]
    fn an_unclassified_card_is_listed_but_adds_nothing() {
        let fs = host(8000, 6000)
            .file("/sys/class/drm/card0/device/vendor", "0x1002\n")
            .file("/sys/class/drm/card0/device/device", "0x164e\n")
            .link("/sys/class/drm/card0/device/driver", "amdgpu")
            .file("/sys/class/drm/card0/device/mem_info_vram_total", &format!("{}\n", 512 * MIB))
            .file("/sys/class/drm/card0/device/mem_info_vram_used", "0\n")
            .file("/sys/class/drm/card0/device/mem_info_vis_vram_total", &format!("{}\n", 512 * MIB));
        let p = snapshot(&fs, &Options::default()).unwrap();
        assert_eq!(p.nominal(), 8000 * MIB);
        assert_eq!(p.dev_usable(), 0);
    }

    #[test]
    fn a_card_with_a_size_but_no_usage_counts_toward_nominal_not_usable() {
        let fs = host(16000, 12000).file("/sys/class/drm/card0/device/vendor", "0x8086\n").link("/sys/class/drm/card0/device/driver", "i915").file(
            "/sys/class/drm/card0/lmem_total_bytes",
            &format!("{}\n", 8192 * MIB),
        );
        let p = snapshot(&fs, &Options::default()).unwrap();
        assert_eq!(p.nominal() / MIB, 16000 + 8192);
        assert_eq!(p.dev_usable(), 0);
        assert!(p.notes.iter().any(|n| n.contains("not its use")), "{:?}", p.notes);
    }

    #[test]
    fn a_full_card_has_nothing_usable_and_the_subtraction_does_not_wrap() {
        let fs = host(16000, 12000).merge(arc(8192, 8000)); // 192 MiB free, below the 1 GiB margin
        let p = snapshot(&fs, &Options::default()).unwrap();
        assert_eq!(p.dev_free() / MIB, 192);
        assert_eq!(p.dev_usable(), 0);
    }

    #[test]
    fn a_tighter_cgroup_limit_is_what_a_process_there_can_plan_on() {
        let fs = host(1000, 800)
            .file("/proc/self/cgroup", "0::/system.slice/starx-model.service\n")
            .file("/sys/fs/cgroup/system.slice/starx-model.service/memory.max", &format!("{}\n", 300 * MIB))
            .file("/sys/fs/cgroup/system.slice/starx-model.service/memory.current", &format!("{}\n", 100 * MIB));
        let p = snapshot(&fs, &Options::default()).unwrap();
        assert!(p.ram_usable() > 200 * MIB);
        assert_eq!(p.ram_usable_here(), 200 * MIB);
        assert!(p.notes.iter().any(|n| n.contains("cgroup")), "{:?}", p.notes);
    }

    #[test]
    fn no_proc_is_an_error_not_a_zero_pool() {
        assert!(snapshot(&MemFs::new(), &Options::default()).is_err());
    }

    #[test]
    fn bytes_read_as_people_say_them() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(3 * MIB + MIB / 2), "3.5 MiB");
        assert_eq!(fmt_bytes(512 * MIB), "512 MiB");
        assert_eq!(fmt_bytes(8098 * MIB), "7.91 GiB");
    }
}
