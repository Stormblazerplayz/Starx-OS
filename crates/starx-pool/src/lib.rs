//! Starx's memory pool: RAM and device memory counted as one number, honestly.
//!
//! A computer with a discrete graphics card has two memories. Calling them one
//! pool is true in the sense that a model can be spread across both, and false
//! in every sense that matters for speed or for risk: the card's memory is
//! behind PCIe, the CPU reaches it far slower than it reaches RAM, and the
//! bytes a card does not hold have to be read from RAM on every token. A pool
//! that adds the two and stops there is how a 30 GB model gets loaded on a
//! machine with 14 GB to spare.
//!
//! So this crate does three things and refuses to do a fourth:
//!
//! * **counts** -- `pool` reads /proc and /sys and reports the nominal sum,
//!   the usable remainder after a reserve, and for each graphics adapter
//!   whether its memory is extra (discrete), the same chips as RAM
//!   (integrated), or nothing (an emulated adapter in a VM). When the kernel
//!   will not say which, the answer is "unclassified" and it counts as zero.
//! * **places** -- `fit` takes a model's file header and the pool and says
//!   what goes where, with the arithmetic validated against what llama.cpp
//!   actually logged on this PC's Arc A580.
//! * **checks** -- `devices::clients` reads what a process really holds on a
//!   card, because "the model loaded" has been true while nothing reached the
//!   GPU.
//!
//! It does not touch a device. Every read is a counter the kernel keeps; no
//! device node is opened, no ioctl is issued, no graphics API is started.

pub mod devices;
pub mod fit;
pub mod fsx;
pub mod gguf;
pub mod json;
pub mod meminfo;
pub mod pool;
pub mod report;
pub mod selftest;
pub mod specs;

pub use devices::{Device, Kind};
pub use pool::{fmt_bytes, snapshot, Options, Pool, Reserve, GIB, MIB};

/// The pool of the machine this runs on, as a JSON document.
pub fn snapshot_json(gpu: bool) -> Result<String, String> {
    let fs = fsx::RealFs::new();
    let opt = Options { gpu, ..Options::default() };
    Ok(report::pool_json(&snapshot(&fs, &opt)?).render())
}
