//! Desktop notifications — the `org.freedesktop.Notifications` D-Bus service.
//!
//! Every toolkit on Linux posts notifications the same way: it calls `Notify`
//! on this well-known bus name and expects somebody to be listening. Nothing
//! was, so a finished download, a low battery and an application asking for
//! attention all ended in the same place — nowhere.
//!
//! The service runs on zbus's own I/O thread and drops arriving notifications
//! into a queue. The shell collects them with [`Notifications::drain`] once per
//! frame. That split is the whole design: D-Bus never calls into the renderer,
//! no lock is ever held across a paint, and a client that floods us costs a
//! bounded amount of memory and nothing else.
//!
//! ```ignore
//! let notify = notify::Notifications::start();          // once, at startup
//! for toast in notify.iter().flat_map(|n| n.drain()) {  // once per frame
//!     // draw it until toast.expires
//! }
//! ```

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use zbus::fdo::RequestNameFlags;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::OwnedValue;

/// Clients hardcode both of these; they are not ours to choose.
const BUS_NAME: &str = "org.freedesktop.Notifications";
const OBJECT_PATH: &str = "/org/freedesktop/Notifications";

/// How long a notification stays up when the client expresses no preference.
const DEFAULT_TTL: Duration = Duration::from_secs(5);

/// The longest any notification may live.
///
/// A timeout of 0 means "until the user dismisses it", and urgency 2 is
/// specified never to expire on its own — but the bar has nowhere to click a
/// toast away yet. Until it does, a ceiling beats a notification that has no
/// way of ever leaving the screen.
const MAX_TTL: Duration = Duration::from_secs(60);

/// Text limits, applied here rather than in the renderer.
///
/// Nothing stops an application sending a megabyte of body text, and drawing
/// measures every glyph it is handed with fontdue. The door is the cheap place
/// to say no, and it keeps the drawing code from having to care at all.
const MAX_SUMMARY: usize = 80;
const MAX_BODY: usize = 240;

/// How many undrained notifications to hold before dropping the oldest.
///
/// The shell drains every frame, so this only fills if drawing has stopped —
/// exactly the case where an unbounded `Vec` would turn a wedged shell into a
/// machine that has run out of memory.
const MAX_QUEUED: usize = 32;

/// Reason code for `NotificationClosed`: the client called `CloseNotification`.
const REASON_CLOSED_BY_CALL: u32 = 3;

/// One notification, in the terms the shell draws in.
#[derive(Clone, Debug)]
pub struct Toast {
    /// Single-line headline. Never empty in practice, but clients may send "".
    pub summary: String,
    /// Optional detail. Plain text — we do not claim the `body-markup`
    /// capability, so no client should be sending us any.
    pub body: String,
    /// The posting application's own name for itself.
    pub app: String,
    /// Server-assigned id, unique among live notifications and never 0.
    pub id: u32,
    /// When this should come off screen. Already resolved from the client's
    /// timeout and urgency, so the caller only ever compares against `now`.
    pub expires: Instant,
    /// When it arrived, for the centre to say how long ago that was.
    ///
    /// A wall clock rather than an `Instant`, unlike `expires`: "four minutes
    /// ago" is a thing to show a person, and an `Instant` cannot be turned into
    /// one without a second reading to subtract it from.
    pub at: std::time::SystemTime,
}

/// How long the shell's own messages stay up. Longer than [`DEFAULT_TTL`]
/// because these are answers to something the person just did -- a menu entry
/// that did nothing -- and five seconds is easy to miss when you are still
/// looking at the menu you clicked in.
const LOCAL_TTL: Duration = Duration::from_secs(8);

/// The shell's own notification, for something it needs to say without a
/// client to say it.
///
/// Ids count **down** from the top while client ids count up from 1, so the
/// two ranges cannot meet: closing one of these by clicking it works exactly
/// as it does for a real notification, and no client can withdraw it by
/// guessing an id.
pub fn local(summary: &str, body: &str) -> Toast {
    use std::sync::atomic::Ordering;
    Toast {
        summary: summary.to_string(),
        body: body.to_string(),
        app: "Starx".into(),
        id: NEXT_LOCAL.fetch_sub(1, Ordering::Relaxed),
        expires: Instant::now() + LOCAL_TTL,
        at: std::time::SystemTime::now(),
    }
}

static NEXT_LOCAL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);

/// After a list of earlier notifications has been read back, count down from
/// below the lowest of the shell's own ids on it, so a new one cannot take the
/// number of one already listed.
pub fn seed_local(lowest_listed: Option<u32>) {
    if let Some(low) = lowest_listed {
        NEXT_LOCAL.fetch_min(low.saturating_sub(1), std::sync::atomic::Ordering::Relaxed);
    }
}

/// Everything the D-Bus thread and the draw loop share, and the only thing
/// either of them locks.
#[derive(Default)]
struct Queue {
    /// Posted, not yet handed to the shell.
    pending: Vec<Toast>,
    /// Withdrawn by the client after the shell had already taken them.
    closed: Vec<u32>,
    last_id: u32,
}

impl Queue {
    /// Ids are unique per session and never 0 — 0 is the "no such notification"
    /// value in the protocol, and `replaces_id: 0` means "this replaces
    /// nothing", so handing one out would make a client replace at random.
    fn next_id(&mut self) -> u32 {
        self.last_id = self.last_id.wrapping_add(1).max(1);
        self.last_id
    }
}

/// The exported object. Held by zbus, not by the shell.
struct Service {
    queue: Arc<Mutex<Queue>>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Service {
    /// Post a notification. Returns the id the client can later close.
    ///
    /// The argument list is fixed by the specification, down to the order, so
    /// the unused ones are named rather than removed: `app_icon` and `actions`
    /// have to be accepted and consumed even though the bar draws neither.
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        _app_icon: String,
        summary: String,
        body: String,
        _actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        // Urgency 2 is "critical": a battery about to die outlives a chat
        // message, whatever timeout the client happened to pass.
        let critical = hints
            .get("urgency")
            .and_then(|v| u8::try_from(v).ok())
            .is_some_and(|u| u >= 2);

        let ttl = match expire_timeout {
            _ if critical => MAX_TTL,
            // Positive milliseconds, honoured but capped. i32::MAX ms is 24
            // days, which is not a toast, it is a permanent fixture.
            ms if ms > 0 => Duration::from_millis(ms as u64).min(MAX_TTL),
            // 0 is "never expire"; anything negative (canonically -1) is
            // "server decides". Neither can be taken literally here.
            0 => MAX_TTL,
            _ => DEFAULT_TTL,
        };

        let mut q = lock(&self.queue);
        let id = if replaces_id != 0 {
            // Clients pick this value, so it can sit above anything we have
            // handed out. Move the counter past it or a later notification
            // gets the same id, and closing one would close both.
            q.last_id = q.last_id.max(replaces_id);
            replaces_id
        } else {
            q.next_id()
        };
        // A replacement supersedes the original even if the shell has not
        // drawn it yet — two copies on screen is exactly what the client was
        // trying to avoid by passing replaces_id at all.
        q.pending.retain(|t| t.id != id);
        q.pending.push(Toast {
            summary: clip(summary, MAX_SUMMARY),
            body: clip(body, MAX_BODY),
            app: clip(app_name, MAX_SUMMARY),
            id,
            expires: Instant::now() + ttl,
            at: std::time::SystemTime::now(),
        });
        while q.pending.len() > MAX_QUEUED {
            q.pending.remove(0);
        }
        id
    }

    /// Withdraw a notification the client posted earlier.
    ///
    /// The specification says to fail for an id that no longer exists, which
    /// this cannot honestly do: once the shell has drained a notification, only
    /// the shell knows whether it is still on screen. Accepting the id and
    /// passing it on is wrong far less often than refusing one that is still up.
    async fn close_notification(
        &self,
        id: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        // Scoped: the guard cannot be alive across the await below, because
        // zbus requires these futures to be Send and a std MutexGuard is not.
        {
            let mut q = lock(&self.queue);
            q.pending.retain(|t| t.id != id);
            if !q.closed.contains(&id) {
                q.closed.push(id);
            }
            while q.closed.len() > MAX_QUEUED {
                q.closed.remove(0);
            }
        }
        // Best effort. A client that has already exited is the normal way for
        // this to fail, and it is not a reason to fail the call.
        let _ = emitter.notification_closed(id, REASON_CLOSED_BY_CALL).await;
        Ok(())
    }

    /// What this server can actually do.
    ///
    /// Deliberately short. Claiming `actions` would make clients draw buttons
    /// the bar has no way to press, and claiming `body-markup` would make them
    /// send Pango markup that would be rendered as literal angle brackets.
    fn get_capabilities(&self) -> Vec<String> {
        vec!["body".to_string()]
    }

    /// Identify the server.
    ///
    /// The one call that must never be missing: a client that asks and gets no
    /// answer concludes notifications are unavailable on this desktop and stops
    /// trying, whatever else is implemented.
    #[zbus(out_args("name", "vendor", "version", "spec_version"))]
    fn get_server_information(&self) -> (String, String, String, String) {
        (
            "starx-shell".to_string(),
            "Starx".to_string(),
            env!("CARGO_PKG_VERSION").to_string(),
            "1.2".to_string(),
        )
    }

    /// Emitted when a notification goes away, with a reason code from the
    /// specification. Only `CloseNotification` raises it today; expiry is
    /// decided by whoever is drawing, and the drawing code does not know
    /// this module exists.
    #[zbus(signal)]
    async fn notification_closed(
        emitter: &SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;
}

/// The shell's handle on the notification service.
pub struct Notifications {
    queue: Arc<Mutex<Queue>>,
    /// The live bus connection. Nothing calls into it, but dropping it
    /// releases the bus name and unexports the object — so it is held for the
    /// life of the session precisely so that does not happen.
    _conn: zbus::blocking::Connection,
}

impl Notifications {
    /// Claim the bus name and start serving. `None` if that is not possible.
    ///
    /// A session bus is not guaranteed: the desktop may have been started
    /// without one, or another notification daemon may already own the name.
    /// Both are ordinary situations, and neither is worth failing to boot a
    /// desktop over — the shell simply runs without notifications.
    ///
    /// The connection is built on the calling thread rather than handed to a
    /// worker, because that is the only way the failure can be reported as
    /// `None` at all. It is a local socket: it either answers or refuses at
    /// once. Everything after this point happens on zbus's own thread.
    pub fn start() -> Option<Self> {
        Self::start_with(true, 0)
    }

    /// As [`start`](Self::start), but a shell that is only taking over from
    /// another passes `claim_now: false`: it exports the object and leaves the
    /// name to the shell that has it until [`Claimer::claim`] is called.
    /// `first_id` is the highest id already on the list the shell was given, so
    /// that the numbers handed out from here on are new ones.
    pub fn start_with(claim_now: bool, first_id: u32) -> Option<Self> {
        let queue: Arc<Mutex<Queue>> = Arc::default();
        lock(&queue).last_id = first_id;
        let service = Service { queue: Arc::clone(&queue) };

        // The object is exported before the name is claimed, so there is no
        // window in which a client can reach us and find nothing there.
        let conn = zbus::blocking::connection::Builder::session()
            .and_then(|b| b.serve_at(OBJECT_PATH, service))
            .and_then(|b| b.build());
        let conn = match conn {
            Ok(conn) => conn,
            Err(e) => {
                eprintln!("[shell] no session bus, notifications disabled: {e}");
                return None;
            }
        };

        let n = Notifications { queue, _conn: conn };
        if claim_now {
            if !n.claimer().claim() {
                return None;
            }
            println!("[shell] notifications: serving {BUS_NAME}");
        } else {
            println!("[shell] notifications: ready to take over {BUS_NAME}");
        }
        Some(n)
    }

    /// A handle that can claim the bus name from any thread.
    pub fn claimer(&self) -> Claimer {
        Claimer { conn: self._conn.clone() }
    }

    /// Take every notification posted since the last call.
    ///
    /// Returns them in the order they arrived and leaves the queue empty, so a
    /// caller that drops the result drops those notifications: whatever wants
    /// them on screen has to keep them itself, which is also the only place
    /// that knows how long they have been drawn for.
    pub fn drain(&self) -> Vec<Toast> {
        std::mem::take(&mut lock(&self.queue).pending)
    }

    /// Take the ids of notifications a client has withdrawn since the last
    /// call. Any that are still on screen should come off.
    ///
    /// Separate from [`drain`](Self::drain) because a notification can be
    /// closed after it has been handed over, at which point this module has no
    /// idea whether it is still being drawn.
    pub fn closed(&self) -> Vec<u32> {
        std::mem::take(&mut lock(&self.queue).closed)
    }
}

/// The right to ask for the bus name, held apart from the service so another
/// thread can use it when a keeper says this shell is now the shell.
#[derive(Clone)]
pub struct Claimer {
    conn: zbus::blocking::Connection,
}

impl Claimer {
    /// Ask for the name. True if this shell has it afterwards.
    ///
    /// Three flags, each for a reason. `DoNotQueue`: the builder's own `name()`
    /// asks without it, and a queued request *succeeds* -- so with dunst or
    /// GNOME already running we would report ourselves as the notification
    /// daemon, be sent nothing, and quietly take over the moment the real one
    /// exited. `AllowReplacement`: so that the next version of this shell, when
    /// it takes over, can have the name from this one in a single step, with no
    /// moment when nobody serves it. `ReplaceExisting`: the other half of that,
    /// for when this is the next version -- it only succeeds against a holder
    /// that allowed it, so it cannot unseat a foreign daemon.
    pub fn claim(&self) -> bool {
        let flags = RequestNameFlags::DoNotQueue | RequestNameFlags::AllowReplacement | RequestNameFlags::ReplaceExisting;
        match self.conn.request_name_with_flags(BUS_NAME, flags) {
            Ok(_) => true,
            Err(e) => {
                eprintln!("[shell] {BUS_NAME} is already served elsewhere: {e}");
                false
            }
        }
    }
}

/// Take the lock, poisoned or not.
///
/// A panic inside a D-Bus method would otherwise take the shell down on its
/// next frame, for no reason: the shared state is two `Vec`s and a counter, and
/// a push that did not finish leaves all three perfectly usable.
fn lock(queue: &Mutex<Queue>) -> MutexGuard<'_, Queue> {
    queue.lock().unwrap_or_else(|e| e.into_inner())
}

/// Cut a client-supplied string down to something a bar can draw, on a
/// character boundary — `String::truncate` panics in the middle of a multibyte
/// one, and a notification is exactly the place non-ASCII text turns up.
fn clip(mut s: String, max: usize) -> String {
    if let Some((i, _)) = s.char_indices().nth(max) {
        s.truncate(i);
        s.push('…');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole point of counting down: a client id and a shell id must never
    /// be the same number, or clicking one dismisses the other -- or a client
    /// withdraws a message the shell put up.
    #[test]
    fn shell_ids_cannot_collide_with_client_ids() {
        let mut q = Queue::default();
        let client = (0..8).map(|_| q.next_id()).collect::<Vec<_>>();
        let shell = (0..8).map(|_| local("x", "").id).collect::<Vec<_>>();
        assert!(client.iter().all(|&c| c < u32::MAX / 2));
        assert!(shell.iter().all(|&s| s > u32::MAX / 2));
    }

    /// Two messages raised together have to be two cards, not one drawn twice.
    #[test]
    fn each_local_message_is_its_own_notification() {
        let a = local("first", "");
        let b = local("second", "");
        assert_ne!(a.id, b.id);
    }

    /// Long enough to read after looking away from the menu you clicked in.
    #[test]
    fn a_local_message_outlasts_a_client_one() {
        assert!(LOCAL_TTL > DEFAULT_TTL);
    }
}
