//! Worker threads that outlive the call.
//!
//! `Model::matvec` used to split its work with `thread::scope`, which spawns
//! and joins fresh OS threads every time. That costs about 48 µs a spawn, and
//! a token does roughly eighty-five matrix-vector products, so splitting them
//! all made the runtime *more than twice as slow* the more threads it was
//! given — the numbers are in `model.rs`, and they are monotonic, which is the
//! signature of a fixed cost per call rather than of contention.
//!
//! The threshold that avoided it (8192 rows) left only the output projection
//! being split: a quarter of the arithmetic, one split a token. Everything
//! else ran on one core no matter what `--threads` said.
//!
//! This is the fix that lets the threshold come down. The threads are created
//! once, when the model loads, and then wait. There is no thread creation on
//! the hot path at all, and in the common case no system call either: a
//! worker that has just finished one product is still spinning when the next
//! is posted, so the handoff is an atomic load. Parking is the fallback for
//! when the machine has gone quiet, not the mechanism.
//!
//! Two things had to be right before any of that paid, and neither was
//! obvious from the microbenchmark:
//!
//! * **The spin has to outlast the gap between products** (`SPINS`). With a
//!   short one the workers park between every product and the futex traffic
//!   eats the gain.
//! * **The counters have to be on separate cache lines** (`Line`). Sharing
//!   one made four busy cores slower than a single idle one.
//!
//! # Why this holds raw pointers
//!
//! A job borrows the weights, the activation and a mutable slice of the
//! output, none of which are `'static` — they are scratch buffers owned by the
//! `Model`. A pool that outlives any single call cannot be given those
//! lifetimes through the type system without either an arena crate or a
//! self-referential struct, so the job is described as addresses and lengths
//! and the safety argument is made here instead of by the compiler:
//!
//! * **The caller blocks until every worker has finished.** `run` does its own
//!   share and then waits on `done` until `left` reaches zero. So every
//!   pointer in a `Job` outlives every read of it, because the stack frame
//!   that owns the data cannot return while a worker still holds it.
//! * **The writes are disjoint.** Worker `i` writes output rows `i*per` up to
//!   `(i+1)*per` — of every activation in the batch, so a stride apart rather
//!   than one run, but never a row another worker was given. Two workers never
//!   touch the same `f32`, so the `&mut` each one materialises is unique.
//! * **Everything else is read-only.** The weights are an mmap, the
//!   activations are written before the job is posted and not touched again
//!   until after it is joined.
//!
//! A panic in a worker would break the first of those by never decrementing
//! `left`, so the decrement is done by a guard whose destructor runs on the
//! way out either way, and the panic is recorded rather than swallowed.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use crate::gguf::Kind;
use crate::quant::{self, Act};

/// One matrix-vector product, described without lifetimes. See the module
/// comment for why, and for what makes dereferencing these sound.
#[derive(Clone, Copy)]
struct Job {
    w: *const u8,
    w_len: usize,
    kind: Kind,
    row_len: usize,
    x: *const f32,
    x_len: usize,
    xq: *const Act,
    xq_len: usize,
    y: *mut f32,
    y_len: usize,
    out_dim: usize,
    /// How many activations are being pushed through at once. One for a
    /// generated token; a batch of them while a prompt is being read.
    batch: usize,
    /// Rows per worker. Worker `i` takes `[i*per, (i+1)*per)`, clipped.
    per: usize,
}

// SAFETY: the pointers are only ever dereferenced between `run` posting the
// job and `run` returning, and `run` cannot return until every worker has
// finished with them. The mutable one is split into disjoint runs by index.
unsafe impl Send for Job {}

impl Job {
    /// Do worker `i`'s share.
    ///
    /// SAFETY: the caller must be inside the window described above, and `i`
    /// must be that worker's own index, so that no two calls overlap in `y`.
    unsafe fn run_share(&self, i: usize) {
        let first = i * self.per;
        if first >= self.out_dim {
            return; // more workers than there are chunks; nothing to do
        }
        let rows = self.per.min(self.out_dim - first);
        let w = std::slice::from_raw_parts(self.w, self.w_len);
        let x = std::slice::from_raw_parts(self.x, self.x_len);
        let xq = std::slice::from_raw_parts(self.xq, self.xq_len);
        // The whole output, not this worker's slice of it: with a batch the
        // rows a worker owns are a stride apart in every column rather than
        // one run, so the range is passed rather than carved out. Still
        // disjoint — no two workers are given the same row.
        let y = std::slice::from_raw_parts_mut(self.y, self.y_len);
        quant::matmat_range(
            w, self.kind, self.row_len, self.batch, x, xq, first, rows, self.out_dim, y,
        );
    }
}

struct State {
    job: Option<Job>,
    stop: bool,
}

/// How long a thread with nothing to do keeps looking before it parks.
///
/// **This is what makes the pool worth having.** A condvar handoff is a pair
/// of futex round trips, and the first version paid one on the way in and one
/// on the way out of every product: measured at about 115 µs a call, which is
/// worse than the 48 µs thread spawn it was supposed to replace, and it made
/// everything below 33039 rows *slower* to split.
///
/// These jobs arrive microseconds apart — a token is dozens of them back to
/// back, separated only by the caller's own share and a norm — so a thread
/// that waits a moment before parking is nearly always still awake when the
/// next one lands, and the handoff costs an atomic load instead.
///
/// Swept on the real model, 144 tokens at four threads:
///
/// | spins | wall | CPU |
/// |---|---|---|
/// | 20,000 | 0.78s | 353% |
/// | 100,000 | 0.43s | 378% |
/// | 400,000 | 0.44s | 377% |
///
/// So 100,000 is the knee: shorter and the workers park between products,
/// longer and it buys nothing. `the_spin_is_bounded` prints what that is in
/// milliseconds on the machine running it, because `pause` is 35 cycles on
/// some CPUs and 140 on others and a spin budget in iterations is not a spin
/// budget in time.
///
/// Bounded at all, because the alternative is a busy-wait that burns a core
/// between requests. Starx is a desktop: the compositor needs those cores, and
/// a machine sitting at a prompt should be idle. The cost of this bound is a
/// few milliseconds of one core after each answer, once.
const SPINS: u32 = 100_000;

/// One value, alone on its cache line.
///
/// **Without this the pool is slower than no pool at all.** `generation` and
/// `left` were adjacent fields, so they shared a 64-byte line: three workers
/// spinning on `generation` and a caller spinning on `left`, and every worker
/// finishing wrote `left` and invalidated that one line in all four caches.
/// Each spin iteration then became a coherence miss. Measured on the real
/// model, 144 tokens, four threads: 1.94s wall and 388% CPU — every core busy,
/// and slower than the 1.09s one thread took. Padded, the same run is 0.43s.
///
/// It is worth being clear about how that looked from outside, because it is
/// the kind of result that gets explained away: every core was busy, the
/// microbenchmark said the split was 2.4x, and the whole thing was slower than
/// not splitting at all. The tempting readings were memory bandwidth and
/// Amdahl's law, and both were wrong.
///
/// The rule is that a value one thread writes and others read in a loop needs
/// a line to itself, and it costs 128 bytes of a process that maps 85 MB of
/// weights.
#[repr(align(64))]
struct Line<T>(T);

impl<T> std::ops::Deref for Line<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

struct Shared {
    /// Bumped once per job, under `state`'s lock so a worker that is on its
    /// way to parking cannot miss it, and read without the lock by a worker
    /// that is still spinning. That combination is the whole point: the fast
    /// path is an atomic load, and the slow path is still a proper condvar.
    generation: Line<AtomicU64>,
    /// Workers still to finish the current job. Written by every worker,
    /// spun on by the caller, so it gets its own line — see `Line`.
    left: Line<AtomicUsize>,
    /// Set if a worker panicked. The next call re-raises it on the caller's
    /// thread rather than letting a half-computed `y` look like an answer.
    /// An atomic rather than a field in `State`, so the check on the way out
    /// of every product is a load and not a lock.
    panicked: AtomicBool,
    state: Mutex<State>,
    /// Workers wait here for a job.
    work: Condvar,
    /// The caller waits here for the last worker.
    done: Condvar,
}

impl Shared {
    /// Spin until `f` is true or the patience runs out. `false` means park.
    fn spin_until(&self, mut f: impl FnMut() -> bool) -> bool {
        for _ in 0..SPINS {
            if f() {
                return true;
            }
            std::hint::spin_loop();
        }
        f()
    }

    /// One worker has finished. Wakes the caller if it was the last.
    fn finished(&self) {
        if self.left.fetch_sub(1, Ordering::AcqRel) == 1 {
            // Through the mutex, not around it. The caller checks `left` and
            // then waits, and if this notify could land between those two the
            // wakeup would be lost and the caller would hang; taking the lock
            // the caller holds across that pair is what rules it out.
            let _g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            self.done.notify_all();
        }
    }
}

/// Report completion on the way out, panic or not. Without this a panicking
/// worker would leave the caller waiting on a condvar that nothing will ever
/// signal — a hang instead of a crash.
struct Finish<'a> {
    shared: &'a Shared,
}

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.shared.panicked.store(true, Ordering::Release);
        }
        self.shared.finished();
    }
}

/// Wait for the workers, however this call is leaving.
///
/// Usually they finished while the caller was doing its own share and this is
/// a single atomic load. On a panic it is what keeps the pointers in the job
/// valid until nobody is using them any more.
struct AwaitWorkers<'a> {
    pool: &'a Pool,
}

impl Drop for AwaitWorkers<'_> {
    fn drop(&mut self) {
        let shared = &self.pool.shared;
        if !shared.spin_until(|| shared.left.load(Ordering::Acquire) == 0) {
            let mut s = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            while shared.left.load(Ordering::Acquire) > 0 {
                s = shared.done.wait(s).unwrap_or_else(|e| e.into_inner());
            }
        }
        // Released here rather than at the end of `matvec`, so a panic does
        // not leave the pool permanently marked busy and every later product
        // quietly single-threaded.
        self.pool.idle.store(true, Ordering::Release);
    }
}

pub struct Pool {
    shared: Arc<Shared>,
    handles: Vec<std::thread::JoinHandle<()>>,
    /// How many ways a job is split, counting the calling thread.
    ways: usize,
    /// False while a job is in flight. Not a lock — the caller is the only
    /// thread that posts, so this exists to catch re-entry: a worker that
    /// somehow called back in would otherwise wait for itself.
    idle: AtomicBool,
}

impl Pool {
    /// `threads` counts the caller, so `Pool::new(2)` spawns one worker.
    pub fn new(threads: usize) -> Pool {
        let ways = threads.max(1);
        let shared = Arc::new(Shared {
            generation: Line(AtomicU64::new(0)),
            left: Line(AtomicUsize::new(0)),
            panicked: AtomicBool::new(false),
            state: Mutex::new(State { job: None, stop: false }),
            work: Condvar::new(),
            done: Condvar::new(),
        });
        let mut handles = Vec::new();
        for i in 1..ways {
            let shared = Arc::clone(&shared);
            handles.push(
                std::thread::Builder::new()
                    .name(format!("starx-infer-{i}"))
                    .spawn(move || worker(shared, i))
                    .expect("cannot spawn an inference worker"),
            );
        }
        Pool {
            shared,
            handles,
            ways,
            idle: AtomicBool::new(true),
        }
    }

    pub fn ways(&self) -> usize {
        self.ways
    }

    /// `y = W · X` for a batch of activations, split across the pool by
    /// output row, blocking until it is whole.
    ///
    /// `x` and `xq` hold `batch` activations end to end; `y` is `batch *
    /// out_dim`, one activation's answers after another.
    ///
    /// Falls back to doing the lot on this thread when there is only one way
    /// to split it, or when this is somehow re-entered — a worker calling back
    /// into the pool would deadlock waiting for itself.
    #[allow(clippy::too_many_arguments)]
    pub fn matmat(
        &self,
        w: &[u8],
        kind: Kind,
        row_len: usize,
        batch: usize,
        x: &[f32],
        xq: &[Act],
        out_dim: usize,
        y: &mut [f32],
    ) {
        debug_assert_eq!(y.len(), batch * out_dim);
        if self.ways <= 1 || !self.idle.swap(false, Ordering::Acquire) {
            quant::matmat_range(w, kind, row_len, batch, x, xq, 0, out_dim, out_dim, y);
            return;
        }
        let job = Job {
            w: w.as_ptr(),
            w_len: w.len(),
            kind,
            row_len,
            x: x.as_ptr(),
            x_len: x.len(),
            xq: xq.as_ptr(),
            xq_len: xq.len(),
            y: y.as_mut_ptr(),
            y_len: y.len(),
            out_dim,
            batch,
            per: out_dim.div_ceil(self.ways),
        };

        {
            let mut s = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if self.shared.panicked.load(Ordering::Acquire) {
                self.idle.store(true, Ordering::Release);
                panic!("an inference worker panicked");
            }
            s.job = Some(job);
            self.shared.left.store(self.ways - 1, Ordering::Release);
            // Under the lock, so a worker between "nothing to do" and "wait"
            // is holding it and cannot miss this; read outside the lock by a
            // worker that is still spinning, which is the common case.
            self.shared.generation.fetch_add(1, Ordering::AcqRel);
            self.shared.work.notify_all();
        }

        {
            // The wait is a destructor, and that is the whole point of it.
            //
            // The safety argument at the top of this file says the caller
            // cannot return while a worker still holds a pointer into its
            // buffers — and a panic in *this* thread's own share is a return.
            // Written as a straight line, `run_share` unwinding would carry
            // the caller out of `Model::forward` while three workers were
            // still writing into a scratch vector that no longer belonged to
            // anybody. Written as a guard, the unwind waits for them first.
            let _wait = AwaitWorkers { pool: self };
            // SAFETY: index 0 is ours and nobody else's, and everything the
            // job points at outlives `_wait`.
            unsafe { job.run_share(0) };
        }

        if self.shared.panicked.load(Ordering::Acquire) {
            panic!("an inference worker panicked");
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        {
            let mut s = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            s.stop = true;
            self.shared.work.notify_all();
        }
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

fn worker(shared: Arc<Shared>, index: usize) {
    let mut seen = 0u64;
    loop {
        // Look for a while without touching the lock. Inside a token the next
        // job is microseconds away and this returns almost immediately; at a
        // prompt it runs out and the thread parks properly.
        shared.spin_until(|| shared.generation.load(Ordering::Acquire) != seen);

        let job = {
            let mut s = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            // Re-read the generation under the lock. The publisher bumps it
            // while holding this same lock, so a job posted between the spin
            // giving up and this line is seen here rather than slept through —
            // which is the lost-wakeup this pattern is usually accused of.
            while !s.stop && shared.generation.load(Ordering::Acquire) == seen {
                s = shared.work.wait(s).unwrap_or_else(|e| e.into_inner());
            }
            if s.stop {
                return;
            }
            seen = shared.generation.load(Ordering::Acquire);
            match s.job {
                Some(j) => j,
                None => continue,
            }
        };
        let _finish = Finish { shared: &shared };
        // SAFETY: `run` is blocked until `_finish` drops, so everything the
        // job points at is still alive; `index` is unique to this thread, so
        // the rows written here are written by nobody else.
        unsafe { job.run_share(index) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A matrix of `rows` rows of `row_len` F32 weights, filled with something
    /// that varies in both directions so a mis-indexed chunk cannot look right
    /// by accident.
    fn weights(rows: usize, row_len: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(rows * row_len * 4);
        for r in 0..rows {
            for c in 0..row_len {
                let f = (r as f32) * 0.25 - (c as f32) * 0.5 + 1.0;
                v.extend_from_slice(&f.to_le_bytes());
            }
        }
        v
    }

    /// The pool has to be *arithmetically invisible*: the same weights and the
    /// same activation give the same bits however many ways the rows were
    /// split. Each row is an independent sum, so this is exact equality and
    /// not a tolerance — a wrong split shows up as a shifted or duplicated
    /// row, which no tolerance would forgive anyway.
    #[test]
    fn splitting_does_not_change_the_answer() {
        for &rows in &[1usize, 2, 3, 7, 64, 130] {
            let row_len = 64;
            let w = weights(rows, row_len);
            let x: Vec<f32> = (0..row_len).map(|i| (i as f32).sin()).collect();
            let mut xq = Vec::new();
            quant::quantize(&x, &mut xq);

            let mut want = vec![0.0f32; rows];
            quant::matmat_range(&w, Kind::F32, row_len, 1, &x, &xq, 0, rows, rows, &mut want);

            for ways in 1..=5 {
                let pool = Pool::new(ways);
                let mut got = vec![0.0f32; rows];
                pool.matmat(&w, Kind::F32, row_len, 1, &x, &xq, rows, &mut got);
                for (i, (a, b)) in want.iter().zip(got.iter()).enumerate() {
                    assert_eq!(
                        a.to_bits(),
                        b.to_bits(),
                        "row {i} of {rows} differs at {ways} ways"
                    );
                }
            }
        }
    }

    /// Used twice in a row, which is the only way it is ever used: a token is
    /// dozens of these back to back, so a worker that consumed its generation
    /// wrongly would show up on the second call and not the first.
    #[test]
    fn the_workers_come_back_for_the_next_job() {
        let (rows, row_len) = (96, 64);
        let w = weights(rows, row_len);
        let x: Vec<f32> = (0..row_len).map(|i| (i as f32) * 0.01).collect();
        let mut xq = Vec::new();
        quant::quantize(&x, &mut xq);
        let mut want = vec![0.0f32; rows];
        quant::matmat_range(&w, Kind::F32, row_len, 1, &x, &xq, 0, rows, rows, &mut want);

        let pool = Pool::new(4);
        for round in 0..8 {
            let mut got = vec![0.0f32; rows];
            pool.matmat(&w, Kind::F32, row_len, 1, &x, &xq, rows, &mut got);
            assert_eq!(want, got, "round {round}");
        }
    }

    /// Where splitting a product starts to pay, measured rather than guessed.
    ///
    /// This is what `WORTH_SPLITTING` in `model.rs` is set from. Both sides
    /// run in this process, alternating, so the comparison survives a busy
    /// machine — separate runs of the same code have swung by 60% here, and a
    /// number taken from one run of each would have said whatever the load
    /// happened to say.
    ///
    /// Q8_0 weights in the shapes the model actually has — `dim` is 640, the
    /// feed-forward width is 1728, and the output projection is 33039 rows —
    /// listed by weight count rather than row count, because that is what
    /// `WORTH_SPLITTING` is expressed in and a row of the down-projection is
    /// nearly three times the work of a row of the query projection.
    #[test]
    fn where_splitting_starts_to_pay() {
        use std::hint::black_box;
        let ways = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).min(4);
        let pool = Pool::new(ways);
        println!("       shape        weights  1 thread  {ways} threads  ratio");
        // (rows, row_len), in ascending work: the key projection, the query
        // and output projections, the gate and up, the down, and the output.
        for &(rows, row_len) in &[
            (128usize, 640usize),
            (640, 640),
            (1728, 640),
            (640, 1728),
            (33039, 640),
        ] {
            let x: Vec<f32> = (0..row_len).map(|i| ((i % 17) as f32) * 0.05 - 0.4).collect();
            let mut xq = Vec::new();
            quant::quantize(&x, &mut xq);
            let stride = Kind::Q8_0.row_bytes(row_len);
            let w: Vec<u8> = (0..rows * stride).map(|i| (i % 251) as u8).collect();
            let mut y = vec![0.0f32; rows];
            // Enough rounds that a single scheduler hiccup cannot decide it,
            // and few enough that the whole test stays under a second.
            let weights = rows * row_len;
            let rounds = if cfg!(debug_assertions) { 3 } else { 2_000_000 / rows.max(1) };
            let (mut one, mut many) = (0u128, 0u128);
            for _ in 0..rounds {
                let t = std::time::Instant::now();
                quant::matmat_range(black_box(&w), Kind::Q8_0, row_len, 1,
                                    black_box(&x), black_box(&xq), 0, rows, rows,
                                    black_box(&mut y));
                one += t.elapsed().as_nanos();
                let t = std::time::Instant::now();
                pool.matmat(black_box(&w), Kind::Q8_0, row_len, 1,
                            black_box(&x), black_box(&xq), rows, black_box(&mut y));
                many += t.elapsed().as_nanos();
            }
            let (a, b) = (one as f64 / rounds as f64 / 1e3, many as f64 / rounds as f64 / 1e3);
            println!("{rows:6} x {row_len:<5} {weights:9}  {a:7.1}µs {b:8.1}µs  {:.2}x",
                     a / b);
        }
    }

    /// A job that panics everywhere it runs.
    ///
    /// The weights are too short for the shape they are described with, so
    /// `matmat_range` indexes past the end — in the caller's share and in
    /// every worker's. That exercises both halves of the unwinding story at
    /// once: the workers report through `Finish`, and the caller's own panic
    /// has to wait for them anyway rather than unwinding out of a call that
    /// three other threads still hold pointers into.
    ///
    /// What this can catch is a hang, which is what the guard exists to
    /// prevent and what its absence would cause here. What it cannot catch is
    /// the use-after-free — that needs the caller to actually free something,
    /// and no test can reliably observe it. The guard is the argument; this
    /// keeps the argument exercised.
    #[test]
    fn a_panic_does_not_strand_the_caller() {
        let row_len = 64;
        let x = vec![0.5f32; row_len];
        let mut xq = Vec::new();
        quant::quantize(&x, &mut xq);
        let pool = Pool::new(4);

        let quiet = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let w = vec![0u8; 16]; // far too short for 64 rows of 64
            let mut y = vec![0.0f32; 64];
            pool.matmat(&w, Kind::F32, row_len, 1, &x, &xq, 64, &mut y);
        }));
        std::panic::set_hook(quiet);

        assert!(out.is_err(), "a job that reads off the end should panic");
        // And the pool now refuses rather than handing back half an answer.
        let quiet = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let again = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let w = vec![0u8; 64 * 64 * 4];
            let mut y = vec![0.0f32; 64];
            pool.matmat(&w, Kind::F32, row_len, 1, &x, &xq, 64, &mut y);
        }));
        std::panic::set_hook(quiet);
        assert!(again.is_err(), "a pool with a dead worker should say so");
    }

    /// How much CPU this thread burns, in milliseconds, spinning `SPINS` times.
    ///
    /// `CLOCK_THREAD_CPUTIME_ID` rather than a wall clock, and that is the
    /// whole point of the function. The wall clock keeps running while the
    /// thread is not: on a machine with something else on it, the scheduler
    /// takes the core away mid-spin and hands it back later, and the elapsed
    /// time is then mostly a measurement of the other program. This clock
    /// stops when the thread does, so what comes back is the spin and nothing
    /// else.
    fn thread_cpu_ms() -> f64 {
        // SAFETY: a clock id the kernel defines and a `timespec` we own.
        unsafe {
            let mut ts: libc::timespec = std::mem::zeroed();
            if libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) != 0 {
                return f64::NAN;
            }
            ts.tv_sec as f64 * 1e3 + ts.tv_nsec as f64 / 1e6
        }
    }

    /// What `SPINS` is in milliseconds here.
    ///
    /// The constant is a count of `pause` instructions and that is not a
    /// duration: `pause` is about 35 cycles on older cores and about 140 on
    /// newer ones, so the same number can mean 1 ms or 5 ms. This prints it
    /// rather than asserting a value, because the right budget is a property
    /// of the workload — long enough to cover the gap between two products in
    /// a token — and the assertion is only that it has not become absurd.
    ///
    /// The number it asserts on is the *best* of several runs, and the bound is
    /// loose, because this test used to fail for the wrong reason. It timed one
    /// run with a wall clock and required it under 100 ms. `SPINS` is a count:
    /// being descheduled halfway through does not make the count larger, but it
    /// makes that measurement larger, so what the assertion actually detected
    /// was other programs. On this machine, eight cores, with spinners running
    /// beside it:
    ///
    ///     idle      0.83 ms
    ///     loaded    135, 204, 215, 272 ms   — same spins, and it failed
    ///
    /// A thread CPU clock was the first fix and it was not enough: it stops
    /// while the thread is descheduled, but it keeps counting while the core is
    /// stalled behind another thread, and the loaded numbers above are that
    /// clock. Interference of that kind only ever *adds*, so the minimum of a
    /// few runs is the estimator that survives it — one of them usually finds a
    /// quiet moment.
    ///
    /// Every number here is also a reminder to distrust a single reading of it.
    /// The first "idle" figure taken was 6.5 ms, on a machine that had a VM
    /// running on it; 0.83 ms is what an actually quiet one says.
    ///
    /// What is left is a check that fires on an absurd constant and not on a
    /// busy machine. Under sixteen spinners — heavier load than the one that
    /// broke the old test — six runs of the minimum-of-five gave at worst
    /// 192 ms against the limit of 500, and `SPINS` would have to grow some six
    /// hundred times over its idle cost before it tripped honestly.
    #[test]
    fn the_spin_is_bounded() {
        let pool = Pool::new(2);
        let mut best = f64::INFINITY;
        let mut elapsed = 0.0;
        for _ in 0..5 {
            let wall = std::time::Instant::now();
            let cpu = thread_cpu_ms();
            pool.shared.spin_until(|| false);
            let ms = thread_cpu_ms() - cpu;
            if ms < best {
                best = ms;
                elapsed = wall.elapsed().as_secs_f64() * 1e3;
            }
        }
        println!("  {SPINS} spins is {best:.2} ms of CPU here ({elapsed:.2} ms elapsed)");
        assert!(best < 500.0, "a worker would burn {best:.0} ms of CPU before parking");
    }

    /// More workers than there are rows to give them. The clipping in
    /// `run_share` is what stops that being an out-of-bounds write, and an
    /// off-by-one there would be a silent memory bug rather than a wrong
    /// number, so it gets its own case.
    #[test]
    fn more_workers_than_rows() {
        let (rows, row_len) = (2, 32);
        let w = weights(rows, row_len);
        let x = vec![1.0f32; row_len];
        let mut xq = Vec::new();
        quant::quantize(&x, &mut xq);
        let mut want = vec![0.0f32; rows];
        quant::matmat_range(&w, Kind::F32, row_len, 1, &x, &xq, 0, rows, rows, &mut want);

        let pool = Pool::new(8);
        let mut got = vec![0.0f32; rows];
        pool.matmat(&w, Kind::F32, row_len, 1, &x, &xq, rows, &mut got);
        assert_eq!(want, got);
    }
}
