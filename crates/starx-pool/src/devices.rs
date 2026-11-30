//! The graphics adapters on the machine, and which of them hold memory of their
//! own.
//!
//! That second part is the whole difficulty. "VRAM" is three different things:
//!
//! * a **discrete** card: separate chips behind PCIe. Its memory is extra
//!   capacity, and it is 10-30x slower for the CPU to reach than its own RAM
//!   is for the card.
//! * an **integrated** GPU: a slice of the same DRAM the CPU uses, set aside
//!   (the BIOS "UMA frame buffer"). The slice is already counted in RAM.
//!   Adding it to the pool again counts the same chips twice.
//! * a **virtual** adapter in a VM: video memory the hypervisor carved out of
//!   the guest's or the host's RAM.
//!
//! Only the first adds anything. The kernel does not print which one a device
//! is, so this module reads what it does print, and when that is not enough the
//! answer is `Unclassified`: listed, explained, counted as zero. A pool that
//! over-reports is worse than one that under-reports -- the first one loads a
//! model that then thrashes.
//!
//! Every file read here is a counter the kernel keeps anyway. Nothing opens a
//! device node, issues an ioctl or starts a graphics API, so reading the pool
//! loads nothing onto a GPU and starts no work on it. (A driver is free to wake
//! a runtime-suspended card to answer a sysfs read; none is known to, and this
//! has not been tried on real hardware.)

use crate::fsx::Fs;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Discrete,
    Integrated,
    Virtual,
    Unclassified,
    /// Set aside in /etc/starx/pool.conf.
    Ignored,
}

impl Kind {
    pub fn word(self) -> &'static str {
        match self {
            Kind::Discrete => "discrete",
            Kind::Integrated => "integrated",
            Kind::Virtual => "virtual",
            Kind::Unclassified => "unclassified",
            Kind::Ignored => "ignored",
        }
    }

    fn parse(s: &str) -> Option<Kind> {
        match s.trim().to_ascii_lowercase().as_str() {
            "discrete" => Some(Kind::Discrete),
            "integrated" | "igpu" | "uma" => Some(Kind::Integrated),
            "virtual" => Some(Kind::Virtual),
            "ignore" | "ignored" | "off" => Some(Kind::Ignored),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub card: String,
    /// PCI address, when the adapter is a PCI device.
    pub bdf: Option<String>,
    pub vendor: Option<u16>,
    pub id: Option<u16>,
    pub driver: String,
    pub kind: Kind,
    /// For an `Unclassified` adapter: what the numbers lean towards. Shown,
    /// never counted.
    pub likely: Option<Kind>,
    /// One sentence on why `kind` is what it is, naming the file it came from.
    pub why: String,
    pub vram_total: Option<u64>,
    pub vram_used: Option<u64>,
    /// The part of VRAM the CPU can reach through the PCI window.
    pub vis_vram_total: Option<u64>,
    pub gtt_total: Option<u64>,
    pub gtt_used: Option<u64>,
    /// The largest prefetchable window among the PCI resources. A lower bound
    /// on a discrete card's VRAM, not its size: without Resizable BAR it is
    /// 256 MiB on an 8 GiB card.
    pub aperture: Option<u64>,
    pub source: &'static str,
}

impl Device {
    pub fn vendor_name(&self) -> &'static str {
        vendor_name(self.vendor)
    }

    /// "AMD 73bf", "Intel 56a2": the PCI ids in words. There is no pci.ids
    /// database on a small image, so it does not pretend to a product name.
    pub fn name(&self) -> String {
        match (self.vendor, self.id) {
            (Some(_), Some(i)) => format!("{} {:04x}", self.vendor_name(), i),
            _ => self.driver.clone(),
        }
    }

    pub fn free(&self) -> Option<u64> {
        Some(self.vram_total?.saturating_sub(self.vram_used?))
    }

    /// Does this adapter add to the pool?
    pub fn adds_capacity(&self) -> bool {
        self.kind == Kind::Discrete && self.vram_total.unwrap_or(0) > 0
    }
}

pub fn vendor_name(v: Option<u16>) -> &'static str {
    match v {
        Some(0x8086) => "Intel",
        Some(0x1002) => "AMD",
        Some(0x10de) => "NVIDIA",
        Some(0x15ad) => "VMware",
        Some(0x80ee) => "VirtualBox",
        Some(0x1af4) => "virtio",
        Some(0x1234) => "QEMU",
        Some(0x1b36) => "QEMU",
        Some(0x1414) => "Microsoft",
        Some(0x1013) => "Cirrus",
        Some(_) => "PCI",
        None => "platform",
    }
}

/// Overrides from /etc/starx/pool.conf: `gpu.<card or pci address> = <kind>`.
/// The one place a person says what the machine is when the kernel will not.
#[derive(Clone, Debug, Default)]
pub struct Overrides {
    map: Vec<(String, Kind)>,
}

impl Overrides {
    pub fn parse(conf: &str) -> Overrides {
        let mut map = Vec::new();
        for line in conf.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let Some((k, v)) = line.split_once('=') else { continue };
            let Some(who) = k.trim().strip_prefix("gpu.") else { continue };
            if let Some(kind) = Kind::parse(v) {
                map.push((who.trim().to_string(), kind));
            }
        }
        Overrides { map }
    }

    fn find(&self, card: &str, bdf: Option<&str>) -> Option<Kind> {
        self.map.iter().find(|(w, _)| w == card || Some(w.as_str()) == bdf).map(|(_, k)| *k)
    }
}

// ------------------------------------------------------------------------ parsing

fn hex16(s: &str) -> Option<u16> {
    u16::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
}

fn dec(fs: &dyn Fs, path: &str) -> Option<u64> {
    fs.read(path)?.trim().parse().ok()
}

fn looks_like_bdf(s: &str) -> bool {
    // 0000:03:00.0
    let b = s.as_bytes();
    b.len() == 12 && b[4] == b':' && b[7] == b':' && b[10] == b'.'
}

/// `start end flags` per line, as in /sys/bus/pci/devices/<bdf>/resource.
/// Returns the size of the largest prefetchable memory window.
pub fn aperture_from_resource(text: &str) -> Option<u64> {
    const MEM: u64 = 0x200;
    const PREFETCH: u64 = 0x2000;
    let mut best = None;
    for line in text.lines() {
        let mut it = line.split_whitespace().map(|x| u64::from_str_radix(x.trim_start_matches("0x"), 16).ok());
        let (Some(Some(start)), Some(Some(end)), Some(Some(flags))) = (it.next(), it.next(), it.next()) else { continue };
        if flags & MEM != 0 && flags & PREFETCH != 0 && end >= start {
            let size = end - start + 1;
            if best.map(|b| size > b).unwrap_or(true) {
                best = Some(size);
            }
        }
    }
    best
}

fn is_card(name: &str) -> bool {
    name.strip_prefix("card").map(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).unwrap_or(false)
}

fn driver_of(fs: &dyn Fs, dev: &str) -> String {
    if let Some(d) = fs.link_name(&format!("{dev}/driver")) {
        return d;
    }
    // A device whose driver symlink is hidden still says in uevent.
    if let Some(u) = fs.read(&format!("{dev}/uevent")) {
        if let Some(d) = u.lines().find_map(|l| l.strip_prefix("DRIVER=")) {
            return d.trim().to_string();
        }
    }
    "unknown".to_string()
}

/// Drivers that emulate an adapter. Their "video memory" is RAM somebody else
/// set aside; the hypervisor decides how much and the guest cannot grow it.
const VIRTUAL_DRIVERS: &[&str] = &[
    "vmwgfx",
    "vboxvideo",
    "vboxvga",
    "virtio_gpu",
    "virtio-gpu",
    "virtio-pci",
    "bochs",
    "bochs-drm",
    "cirrus",
    "cirrus-qemu",
    "qxl",
    "simpledrm",
    "simple-framebuffer",
    "simplefb",
    "efi-framebuffer",
    "vesafb",
    "efifb",
    "hyperv_drm",
    "hyperv_fb",
    "vkms",
    // USB display adapters (DisplayLink): a frame buffer over USB, no memory
    // worth the name.
    "udl",
    "evdi",
];

const VIRTUAL_VENDORS: &[u16] = &[0x15ad, 0x80ee, 0x1af4, 0x1234, 0x1b36, 0x1013, 0x1414];

const GIB: u64 = 1 << 30;

pub fn probe(fs: &dyn Fs, ov: &Overrides) -> Vec<Device> {
    let mut out = Vec::new();
    for card in fs.list("/sys/class/drm") {
        if !is_card(&card) {
            continue; // card0-HDMI-A-1 and renderD128 are not adapters
        }
        let dev = format!("/sys/class/drm/{card}/device");
        let vendor = fs.read(&format!("{dev}/vendor")).and_then(|s| hex16(&s));
        let id = fs.read(&format!("{dev}/device")).and_then(|s| hex16(&s));
        let driver = driver_of(fs, &dev);
        let bdf = fs.link_name(&dev).filter(|n| looks_like_bdf(n));
        let aperture = bdf.as_ref().and_then(|b| fs.read(&format!("/sys/bus/pci/devices/{b}/resource"))).and_then(|t| aperture_from_resource(&t));

        // amdgpu publishes its three pools; i915 publishes local memory on
        // cards that have it. Both are counters the kernel keeps.
        let vram_total = dec(fs, &format!("{dev}/mem_info_vram_total"));
        let vram_used = dec(fs, &format!("{dev}/mem_info_vram_used"));
        let vis_vram_total = dec(fs, &format!("{dev}/mem_info_vis_vram_total"));
        let gtt_total = dec(fs, &format!("{dev}/mem_info_gtt_total"));
        let gtt_used = dec(fs, &format!("{dev}/mem_info_gtt_used"));
        let lmem = |name: &str| dec(fs, &format!("/sys/class/drm/{card}/{name}")).or_else(|| dec(fs, &format!("{dev}/{name}")));
        let lmem_total = lmem("lmem_total_bytes");
        let lmem_avail = lmem("lmem_avail_bytes");

        let mut d = Device {
            card: card.clone(),
            bdf: bdf.clone(),
            vendor,
            id,
            driver: driver.clone(),
            kind: Kind::Unclassified,
            likely: None,
            why: String::new(),
            vram_total,
            vram_used,
            vis_vram_total,
            gtt_total,
            gtt_used,
            aperture,
            source: if vram_total.is_some() {
                "amdgpu mem_info_*"
            } else {
                "none"
            },
        };
        if let (Some(t), None) = (lmem_total, vram_total) {
            d.vram_total = Some(t);
            d.vram_used = lmem_avail.map(|a| t.saturating_sub(a));
            d.source = "i915 lmem_*_bytes";
        }

        let (kind, why) = classify(&d, lmem_total.is_some(), ov.find(&card, bdf.as_deref()));
        d.kind = kind;
        d.why = why;
        if kind == Kind::Unclassified {
            d.likely = lean(&d);
        }
        out.push(d);
    }
    out
}

fn classify(d: &Device, has_lmem: bool, forced: Option<Kind>) -> (Kind, String) {
    if let Some(k) = forced {
        return (k, "set in /etc/starx/pool.conf".to_string());
    }
    if VIRTUAL_DRIVERS.contains(&d.driver.as_str()) || d.vendor.map(|v| VIRTUAL_VENDORS.contains(&v)).unwrap_or(false) {
        return (
            Kind::Virtual,
            format!("an emulated adapter ({}): its video memory is RAM the hypervisor set aside, not extra capacity", d.driver),
        );
    }
    if has_lmem {
        return (Kind::Discrete, "i915 reports local memory (lmem_total_bytes): the card has memory of its own".to_string());
    }
    if let (Some(total), Some(vis)) = (d.vram_total, d.vis_vram_total) {
        if vis < total {
            return (
                Kind::Discrete,
                format!(
                    "amdgpu: the CPU reaches only {} MiB of its {} MiB through the PCI window, so the rest is behind PCIe",
                    vis >> 20,
                    total >> 20
                ),
            );
        }
    }
    let ask = match &d.bdf {
        Some(b) => format!("gpu.{b} = discrete"),
        None => format!("gpu.{} = discrete", d.card),
    };
    let why = match d.driver.as_str() {
        "amdgpu" | "radeon" => format!(
            "amdgpu does not say whether its VRAM is chips of their own or a slice of system RAM; if this is a card, add `{ask}` to /etc/starx/pool.conf"
        ),
        "i915" | "xe" => format!(
            "no lmem_total_bytes: an integrated GPU, or a discrete card on a kernel that does not publish it (xe publishes sizes only through an ioctl, which the pool does not issue); add `{ask}` to /etc/starx/pool.conf if it is a card"
        ),
        "nvidia" | "nouveau" => "the NVIDIA drivers do not publish memory through sysfs".to_string(),
        other => format!("driver {other} does not publish its memory"),
    };
    (Kind::Unclassified, why)
}

/// What an unclassified adapter probably is, from the numbers alone.
fn lean(d: &Device) -> Option<Kind> {
    match (d.driver.as_str(), d.vram_total, d.vis_vram_total) {
        ("amdgpu", Some(t), Some(v)) if t < 2 * GIB && v >= t => Some(Kind::Integrated),
        ("i915", _, _) | ("xe", _, _) => match d.aperture {
            Some(a) if a <= 512 << 20 => Some(Kind::Integrated),
            Some(a) if a >= GIB => Some(Kind::Discrete),
            _ => None,
        },
        _ => None,
    }
}

// ---------------------------------------------------------------- per-process use

/// What one process holds on a GPU, from /proc/<pid>/fdinfo (the kernel's
/// "DRM client usage stats"). This is the ground truth for "did the weights
/// really go to the card?": a process whose `resident` VRAM did not move after
/// a load did not put anything there, whatever its log said.
#[derive(Clone, Debug, PartialEq)]
pub struct Client {
    pub pid: u32,
    pub driver: String,
    pub client_id: u64,
    /// (region, total bytes asked for, bytes resident). Regions are what the
    /// driver calls them: `vram0`, `system`, `gtt`, ...
    pub regions: Vec<(String, u64, u64)>,
}

fn fdinfo_bytes(v: &str) -> u64 {
    let mut it = v.split_whitespace();
    let n: u64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    match it.next() {
        Some("KiB") => n << 10,
        Some("MiB") => n << 20,
        _ => n,
    }
}

fn region_slot(regions: &mut Vec<(String, u64, u64)>, name: &str) -> usize {
    match regions.iter().position(|r| r.0 == name) {
        Some(i) => i,
        None => {
            regions.push((name.to_string(), 0, 0));
            regions.len() - 1
        }
    }
}

pub fn parse_fdinfo(text: &str) -> Option<(String, u64, Vec<(String, u64, u64)>)> {
    let mut driver = None;
    let mut cid = 0u64;
    let mut regions: Vec<(String, u64, u64)> = Vec::new();
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else { continue };
        let v = v.trim();
        match k {
            "drm-driver" => driver = Some(v.to_string()),
            "drm-client-id" => cid = v.parse().unwrap_or(0),
            _ => {
                // `drm-total-cycles-<engine>` is a GPU-time counter that shares
                // the prefix; it is not a memory region.
                if let Some(r) = k.strip_prefix("drm-total-").filter(|r| !r.starts_with("cycles-")) {
                    let i = region_slot(&mut regions, r);
                    regions[i].1 = fdinfo_bytes(v);
                } else if let Some(r) = k.strip_prefix("drm-resident-").or_else(|| k.strip_prefix("drm-memory-")) {
                    // amdgpu's older spelling of resident is drm-memory-<region>
                    let i = region_slot(&mut regions, r);
                    regions[i].2 = fdinfo_bytes(v);
                }
            }
        }
    }
    Some((driver?, cid, regions))
}

/// Every DRM client the process has open, once each (a dup'd or inherited fd
/// repeats the same client id).
pub fn clients(fs: &dyn Fs, pid: u32) -> Vec<Client> {
    let mut seen: Vec<u64> = Vec::new();
    let mut out = Vec::new();
    for fd in fs.list(&format!("/proc/{pid}/fdinfo")) {
        let Some(text) = fs.read(&format!("/proc/{pid}/fdinfo/{fd}")) else { continue };
        if !text.contains("drm-driver:") {
            continue;
        }
        if let Some((driver, client_id, regions)) = parse_fdinfo(&text) {
            if seen.contains(&client_id) {
                continue;
            }
            seen.push(client_id);
            out.push(Client { pid, driver, client_id, regions });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsx::MemFs;

    /// A card the way sysfs shows it: ids, the driver link, and `extra` files.
    fn card(n: u32, vendor: &str, device: &str, driver: &str, bdf: &str, extra: &[(&str, &str)]) -> MemFs {
        let base = format!("/sys/class/drm/card{n}");
        let mut m = MemFs::new()
            .file(&format!("{base}/device/vendor"), &format!("{vendor}\n"))
            .file(&format!("{base}/device/device"), &format!("{device}\n"))
            .link(&format!("{base}/device/driver"), driver)
            .link(&format!("{base}/device"), bdf);
        for (f, c) in extra {
            m = m.file(&format!("{base}/device/{f}"), c);
        }
        m
    }

    const GIB: u64 = 1 << 30;

    #[test]
    fn a_discrete_amd_card_with_a_small_window_is_discrete_and_counted() {
        // modelled on the amdgpu documentation, not captured from hardware
        let fs = card(
            0,
            "0x1002",
            "0x73ff",
            "amdgpu",
            "0000:03:00.0",
            &[
                ("mem_info_vram_total", "8573157376\n"),
                ("mem_info_vram_used", "1073741824\n"),
                ("mem_info_vis_vram_total", "268435456\n"),
                ("mem_info_gtt_total", "16777216000\n"),
                ("mem_info_gtt_used", "100000000\n"),
            ],
        );
        let d = probe(&fs, &Overrides::default());
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].kind, Kind::Discrete, "{}", d[0].why);
        assert!(d[0].adds_capacity());
        assert_eq!(d[0].free(), Some(8573157376 - 1073741824));
        assert_eq!(d[0].name(), "AMD 73ff");
    }

    #[test]
    fn an_amd_apu_is_not_counted_as_extra_memory() {
        // a Raphael-style iGPU: 512 MiB carved out, all of it CPU-visible
        let fs = card(
            0,
            "0x1002",
            "0x164e",
            "amdgpu",
            "0000:0f:00.0",
            &[
                ("mem_info_vram_total", "536870912\n"),
                ("mem_info_vram_used", "100000000\n"),
                ("mem_info_vis_vram_total", "536870912\n"),
                ("mem_info_gtt_total", "16700000000\n"),
            ],
        );
        let d = probe(&fs, &Overrides::default());
        assert_eq!(d[0].kind, Kind::Unclassified);
        assert!(!d[0].adds_capacity(), "unknown means zero");
        assert_eq!(d[0].likely, Some(Kind::Integrated));
        assert!(d[0].why.contains("pool.conf"), "{}", d[0].why);
        assert!(d[0].why.contains("gpu.0000:0f:00.0 = discrete"), "{}", d[0].why);
    }

    #[test]
    fn a_huge_carve_out_that_is_all_visible_is_not_taken_for_a_card() {
        // Strix-Halo-style: 96 GiB of "VRAM" that is system RAM
        let fs = card(
            0,
            "0x1002",
            "0x1586",
            "amdgpu",
            "0000:c5:00.0",
            &[("mem_info_vram_total", "103079215104\n"), ("mem_info_vram_used", "0\n"), ("mem_info_vis_vram_total", "103079215104\n")],
        );
        let d = probe(&fs, &Overrides::default());
        assert_eq!(d[0].kind, Kind::Unclassified);
        assert!(!d[0].adds_capacity());
    }

    #[test]
    fn an_override_in_pool_conf_decides_when_the_kernel_will_not() {
        let fs = card(
            0,
            "0x1002",
            "0x73ff",
            "amdgpu",
            "0000:03:00.0",
            &[("mem_info_vram_total", "8573157376\n"), ("mem_info_vram_used", "0\n"), ("mem_info_vis_vram_total", "8573157376\n")],
        );
        assert_eq!(probe(&fs, &Overrides::default())[0].kind, Kind::Unclassified, "ReBAR makes the window as big as VRAM");
        let ov = Overrides::parse("# a card with Resizable BAR\ngpu.0000:03:00.0 = discrete   # yes\ngpu.card7 = ignore\nbogus line\n");
        let d = probe(&fs, &ov);
        assert_eq!(d[0].kind, Kind::Discrete);
        assert_eq!(d[0].why, "set in /etc/starx/pool.conf");
        assert!(d[0].adds_capacity());
        // and a card that WAS counted can be set aside by its cardN as well as by its address
        let counted = card(
            0,
            "0x1002",
            "0x73ff",
            "amdgpu",
            "0000:03:00.0",
            &[("mem_info_vram_total", "8573157376\n"), ("mem_info_vram_used", "0\n"), ("mem_info_vis_vram_total", "268435456\n")],
        );
        assert!(probe(&counted, &Overrides::default())[0].adds_capacity());
        let d = probe(&counted, &Overrides::parse("gpu.card0 = ignore\n"));
        assert_eq!((d[0].kind, d[0].adds_capacity()), (Kind::Ignored, false));
        let d = probe(&counted, &Overrides::parse("gpu.0000:03:00.0 = ignore\n"));
        assert_eq!((d[0].kind, d[0].adds_capacity()), (Kind::Ignored, false));
        let d = probe(&counted, &Overrides::parse("gpu.card1 = ignore\n"));
        assert!(d[0].adds_capacity(), "another card's name does not set this one aside");
    }

    #[test]
    fn intel_local_memory_marks_a_card_discrete_and_avail_gives_used() {
        // modelled on the i915 lmem sysfs patch, not captured from hardware
        let mut fs = card(0, "0x8086", "0x56a2", "i915", "0000:03:00.0", &[]);
        fs = fs.file("/sys/class/drm/card0/lmem_total_bytes", "8589934592\n").file("/sys/class/drm/card0/lmem_avail_bytes", "7516192768\n");
        let d = probe(&fs, &Overrides::default());
        assert_eq!(d[0].kind, Kind::Discrete, "{}", d[0].why);
        assert_eq!(d[0].vram_total, Some(8 * GIB));
        assert_eq!(d[0].vram_used, Some(GIB));
        assert_eq!(d[0].source, "i915 lmem_*_bytes");
    }

    #[test]
    fn an_intel_igpu_has_no_local_memory_and_is_left_unclassified_with_a_lean() {
        let fs = card(0, "0x8086", "0x4680", "i915", "0000:00:02.0", &[]).file(
            "/sys/bus/pci/devices/0000:00:02.0/resource",
            "0x00000000ee000000 0x00000000eeffffff 0x0000000000140204\n0x00000000d0000000 0x00000000dfffffff 0x000000000014220c\n",
        );
        let d = probe(&fs, &Overrides::default());
        assert_eq!(d[0].kind, Kind::Unclassified);
        assert_eq!(d[0].aperture, Some(256 << 20));
        assert_eq!(d[0].likely, Some(Kind::Integrated));
        assert!(!d[0].adds_capacity());
    }

    #[test]
    fn emulated_adapters_are_virtual_whatever_they_report() {
        for (vendor, device, driver, bdf) in [
            ("0x15ad", "0x0405", "vmwgfx", "0000:00:0f.0"),
            ("0x1af4", "0x1050", "virtio_gpu", "virtio0"),
            ("0x80ee", "0xbeef", "vboxvideo", "0000:00:02.0"),
            ("0x1234", "0x1111", "bochs-drm", "0000:00:02.0"),
            ("0x0000", "0x0000", "simple-framebuffer", "simple-framebuffer.0"),
        ] {
            let fs = card(0, vendor, device, driver, bdf, &[]);
            let d = probe(&fs, &Overrides::default());
            assert_eq!(d[0].kind, Kind::Virtual, "{driver}: {}", d[0].why);
            assert!(!d[0].adds_capacity());
        }
        // and a virtual adapter that happens to publish a size is still not capacity
        let fs = card(0, "0x15ad", "0x0405", "vmwgfx", "0000:00:0f.0", &[("mem_info_vram_total", "134217728\n")]);
        assert!(!probe(&fs, &Overrides::default())[0].adds_capacity());
    }

    #[test]
    fn displaylink_is_a_display_not_a_gpu() {
        let fs = card(1, "0x17e9", "0x4300", "udl", "usb1", &[]);
        let d = probe(&fs, &Overrides::default());
        assert_eq!(d[0].kind, Kind::Virtual, "{}", d[0].why);
    }

    #[test]
    fn connectors_and_render_nodes_are_not_adapters() {
        let fs = card(0, "0x15ad", "0x0405", "vmwgfx", "0000:00:0f.0", &[]).dir("/sys/class/drm", &["card0", "card0-Virtual-1", "renderD128", "version"]);
        assert_eq!(probe(&fs, &Overrides::default()).len(), 1);
    }

    #[test]
    fn two_adapters_on_one_machine_are_counted_separately() {
        // the shape of Storm's PC seen from Linux: a Raphael iGPU and an Arc
        let igpu = card(
            0,
            "0x1002",
            "0x164e",
            "amdgpu",
            "0000:0f:00.0",
            &[("mem_info_vram_total", "536870912\n"), ("mem_info_vram_used", "0\n"), ("mem_info_vis_vram_total", "536870912\n")],
        );
        let arc = card(1, "0x8086", "0x56a2", "i915", "0000:03:00.0", &[])
            .file("/sys/class/drm/card1/lmem_total_bytes", "8589934592\n")
            .file("/sys/class/drm/card1/lmem_avail_bytes", "7516192768\n");
        let fs = igpu.merge(arc);
        let d = probe(&fs, &Overrides::default());
        assert_eq!(d.len(), 2);
        assert_eq!(d.iter().filter(|x| x.adds_capacity()).count(), 1);
        assert_eq!(d.iter().find(|x| x.adds_capacity()).unwrap().driver, "i915");
    }

    #[test]
    fn the_prefetchable_window_is_found_among_the_resources() {
        let r = "0x00000000d0000000 0x00000000dfffffff 0x000000000014220c\n0x0000000000000000 0x0000000000000000 0x0000000000000000\n0x00000000e0000000 0x00000000e07fffff 0x0000000000140204\n";
        assert_eq!(aperture_from_resource(r), Some(256 << 20));
        // a bigger window that is not prefetchable (registers) is not the VRAM window
        let r = format!("{r}0x0000000100000000 0x000000011fffffff 0x0000000000140204\n");
        assert_eq!(aperture_from_resource(&r), Some(256 << 20), "a 512 MiB window without the prefetch bit is registers, not VRAM");
        assert_eq!(aperture_from_resource("0x0 0x0 0x0\n"), None);
        // an I/O range with the prefetch bit is not a memory window
        assert_eq!(aperture_from_resource("0x0 0xffff 0x2100\n"), None);
    }

    #[test]
    fn fdinfo_is_read_by_region_in_either_spelling_and_a_client_counts_once() {
        let amd = "pos:\t0\ndrm-driver:\tamdgpu\ndrm-client-id:\t7\ndrm-memory-vram:\t5120 KiB\ndrm-memory-gtt:\t2 MiB\ndrm-total-vram:\t6 MiB\n";
        let (drv, id, r) = parse_fdinfo(amd).unwrap();
        assert_eq!((drv.as_str(), id), ("amdgpu", 7));
        assert!(r.contains(&("vram".to_string(), 6 << 20, 5 << 20)), "{r:?}");
        assert!(r.contains(&("gtt".to_string(), 0, 2 << 20)), "{r:?}");
        let intel = "drm-driver:\txe\ndrm-client-id:\t9\ndrm-total-vram0:\t1048576\ndrm-resident-vram0:\t524288\n";
        let (_, _, r) = parse_fdinfo(intel).unwrap();
        assert_eq!(r, vec![("vram0".to_string(), 1 << 20, 512 << 10)]);
        assert!(parse_fdinfo("pos:\t0\nflags:\t02\n").is_none(), "an fd that is not a DRM client");
        // GPU-time counters share the prefix and are not memory regions
        let busy = "drm-driver:\txe\ndrm-client-id:\t3\ndrm-total-cycles-rcs:\t123456\ndrm-engine-rcs:\t99 ns\ndrm-total-vram0:\t2 MiB\ndrm-resident-vram0:\t1 MiB\n";
        let (_, _, r) = parse_fdinfo(busy).unwrap();
        assert_eq!(r, vec![("vram0".to_string(), 2 << 20, 1 << 20)]);

        let fs = MemFs::new()
            .file("/proc/42/fdinfo/5", intel)
            .file("/proc/42/fdinfo/9", intel) // a dup of the same client
            .file("/proc/42/fdinfo/3", "pos:\t0\nflags:\t02\n");
        let c = clients(&fs, 42);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].regions[0].2, 512 << 10);
    }
}
