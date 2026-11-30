//! Captures from real machines, replayed: what `starx-pool capture` wrote, read back through
//! the same code. These are the tests that are not modelled on documentation.

use starx_pool::devices::Kind;
use starx_pool::fsx::MemFs;
use starx_pool::{snapshot, Options, MIB};

fn load(name: &str) -> MemFs {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    MemFs::from_dump(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))).unwrap()
}

#[test]
fn a_real_lite_guest_has_a_pool_of_exactly_its_ram() {
    // Captured inside a Starx Lite 0.2 guest, 30 s after boot.
    let p = snapshot(&load("lite-0.2-guest.dump"), &Options::default()).unwrap();
    assert_eq!(p.ram.total, 1014336 * 1024);
    assert_eq!(p.ram.available, 883256 * 1024);
    assert_eq!(p.nominal(), p.ram.total, "no discrete card, so nothing is added to the RAM");
    assert_eq!(p.ram_reserve() / MIB, 79);
    assert_eq!(p.usable() / MIB, 783, "the number `starx-pool` printed in the guest");

    assert_eq!(p.devices.len(), 1, "card0-Unknown-1 is a connector and version is not a card");
    let d = &p.devices[0];
    assert_eq!((d.card.as_str(), d.driver.as_str(), d.kind), ("card0", "simple-framebuffer", Kind::Virtual));
    assert!(!d.adds_capacity());
    assert_eq!(d.vram_total, None, "simpledrm publishes no size, and none is invented");

    assert_eq!(p.zram.len(), 1);
    assert_eq!(p.zram[0].disksize, 512 * MIB);
    assert_eq!(p.zram[0].orig, 4096);
    assert!(p.cgroup.is_none(), "cgroup v2 is mounted but no limit is set at the root");
    assert!(p.notes.is_empty(), "{:?}", p.notes);
}

#[test]
fn the_guests_capture_gives_the_same_answer_with_the_adapters_left_out_or_in() {
    let fs = load("lite-0.2-guest.dump");
    let with = snapshot(&fs, &Options::default()).unwrap();
    let without = snapshot(&fs, &Options { gpu: false, ..Options::default() }).unwrap();
    assert_eq!(with.usable(), without.usable());
    assert_eq!(without.devices.len(), 0);
}

#[test]
fn a_real_wsl2_vm_has_no_card_node_and_says_so() {
    // WSL2 reaches the GPU through /dev/dxg, not DRM: /sys/class/drm holds only `version`.
    let p = snapshot(&load("wsl2.dump"), &Options::default()).unwrap();
    assert_eq!(p.ram.total, 24735960 * 1024);
    assert_eq!(p.ram.available, 24076144 * 1024);
    assert_eq!(p.devices.len(), 0);
    assert_eq!(p.nominal(), p.ram.total);
    // 8% of 24 GiB is 1.9 GiB: under the 2 GiB ceiling, so the ceiling does not bind here
    assert_eq!(p.ram_reserve() / MIB, 1932);
    assert!(p.cgroup.is_none(), "the init scope's memory.max is \"max\": no limit to report");
}
