//! Checking a password, through PAM.
//!
//! The lock screen needs to know whether what was typed is the user's password.
//! That question has exactly one correct answer on a Linux system and it is
//! PAM: it knows about yescrypt, about expired accounts, about whatever the
//! machine has been configured to require. Reimplementing any part of it means
//! being wrong in a way that matters.
//!
//! **Why `dlopen` rather than linking.** Linking `-lpam` needs `libpam0g-dev`
//! at build time, which this machine does not have and `setup.sh` would then
//! have to install. The image already carries `libpam.so.0`, so opening it at
//! runtime costs one `dlopen`, adds no build dependency, and fails in the right
//! direction: a machine without PAM cannot authenticate, which is reported as
//! "no", rather than a build that cannot be produced.
//!
//! **What this deliberately does not do.** It does not read `/etc/shadow`, it
//! does not invoke `unix_chkpwd`, and it does not compare hashes itself.
//! Driving `unix_chkpwd` directly was the first plan and it was abandoned on
//! evidence -- it returns 7 for a correct password on this image, silently,
//! even when run as root. It is `pam_unix`'s private helper, not an interface.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::ptr;

// The handful of libc and libpam entry points this needs, declared here rather
// than pulled in as a crate. `dlopen` and friends are in libc, which is already
// linked into every Rust binary.
extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn malloc(size: usize) -> *mut c_void;
    fn strdup(s: *const c_char) -> *mut c_char;
}

const RTLD_NOW: c_int = 2;
const PAM_SUCCESS: c_int = 0;
/// A prompt whose answer must not be echoed: this is the password one.
const PAM_PROMPT_ECHO_OFF: c_int = 1;
const PAM_CONV_ERR: c_int = 19;
/// Refuse an account with no password at all rather than letting an empty one
/// through. An unset password is a machine anybody can unlock by pressing
/// enter, which is worse than having no lock screen because it looks like one.
const PAM_DISALLOW_NULL_AUTHTOK: c_int = 0x0001;

#[repr(C)]
struct PamMessage {
    msg_style: c_int,
    msg: *const c_char,
}

#[repr(C)]
struct PamResponse {
    resp: *mut c_char,
    resp_retcode: c_int,
}

#[repr(C)]
struct PamConv {
    conv: Option<
        unsafe extern "C" fn(
            num_msg: c_int,
            msg: *mut *const PamMessage,
            resp: *mut *mut PamResponse,
            appdata_ptr: *mut c_void,
        ) -> c_int,
    >,
    appdata_ptr: *mut c_void,
}

type PamStart = unsafe extern "C" fn(
    service: *const c_char,
    user: *const c_char,
    conv: *const PamConv,
    handle: *mut *mut c_void,
) -> c_int;
type PamAuthenticate = unsafe extern "C" fn(handle: *mut c_void, flags: c_int) -> c_int;
type PamAcctMgmt = unsafe extern "C" fn(handle: *mut c_void, flags: c_int) -> c_int;
type PamEnd = unsafe extern "C" fn(handle: *mut c_void, status: c_int) -> c_int;

/// Hand PAM the password it is asking for.
///
/// PAM owns what comes back: it calls `free` on each `resp` and on the array
/// itself, so both have to come from `malloc`, not from Rust's allocator.
/// Getting that wrong is a crash inside libpam with no useful backtrace.
///
/// Only echo-off prompts are answered. PAM also sends informational text and
/// error messages through this callback, and replying to those with the
/// password would be handing it to whatever module asked.
unsafe extern "C" fn conversation(
    num_msg: c_int,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    appdata_ptr: *mut c_void,
) -> c_int {
    if num_msg <= 0 || appdata_ptr.is_null() {
        return PAM_CONV_ERR;
    }
    let n = num_msg as usize;
    let array = malloc(n * std::mem::size_of::<PamResponse>()) as *mut PamResponse;
    if array.is_null() {
        return PAM_CONV_ERR;
    }
    let password = appdata_ptr as *const c_char;
    for i in 0..n {
        let entry = *msg.add(i);
        let style = if entry.is_null() { -1 } else { (*entry).msg_style };
        let answer = if style == PAM_PROMPT_ECHO_OFF {
            strdup(password)
        } else {
            ptr::null_mut()
        };
        ptr::write(
            array.add(i),
            PamResponse { resp: answer, resp_retcode: 0 },
        );
    }
    *resp = array;
    PAM_SUCCESS
}

/// The four symbols, resolved once.
struct Pam {
    start: PamStart,
    authenticate: PamAuthenticate,
    acct_mgmt: PamAcctMgmt,
    end: PamEnd,
}

fn load() -> Option<&'static Pam> {
    static PAM: std::sync::OnceLock<Option<Pam>> = std::sync::OnceLock::new();
    PAM.get_or_init(|| unsafe {
        // By soname, not by the `.so` development symlink: that one is part of
        // libpam0g-dev and is not on the image.
        let name = CString::new("libpam.so.0").ok()?;
        let handle = dlopen(name.as_ptr(), RTLD_NOW);
        if handle.is_null() {
            eprintln!("[starx] no libpam; the screen cannot be unlocked");
            return None;
        }
        let sym = |s: &str| -> *mut c_void {
            match CString::new(s) {
                Ok(c) => dlsym(handle, c.as_ptr()),
                Err(_) => ptr::null_mut(),
            }
        };
        let (a, b, c, d) = (
            sym("pam_start"),
            sym("pam_authenticate"),
            sym("pam_acct_mgmt"),
            sym("pam_end"),
        );
        if a.is_null() || b.is_null() || c.is_null() || d.is_null() {
            eprintln!("[starx] libpam is missing symbols; the screen cannot be unlocked");
            return None;
        }
        Some(Pam {
            start: std::mem::transmute::<*mut c_void, PamStart>(a),
            authenticate: std::mem::transmute::<*mut c_void, PamAuthenticate>(b),
            acct_mgmt: std::mem::transmute::<*mut c_void, PamAcctMgmt>(c),
            end: std::mem::transmute::<*mut c_void, PamEnd>(d),
        })
    })
    .as_ref()
}

/// Overwrite a buffer that held a password.
///
/// `write_volatile` rather than a plain loop or `fill`: the compiler is
/// otherwise entitled to notice that nobody reads these bytes afterwards and
/// delete the writes, which is exactly the optimisation that leaves passwords
/// lying in freed memory.
pub fn scrub(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        unsafe { ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// The PAM service to authenticate against, shipped by `iso/build-iso.sh`.
///
/// A constant, not configurable. Reading this from the environment would let
/// anyone who can set a variable on the compositor point it at a service that
/// says yes to everything.
const SERVICE: &str = "starx";

/// What PAM said, in its own terms.
///
/// Kept apart from the yes/no answer so the codes can go in the journal while
/// the person at the locked screen is told only "no". The distinction matters:
/// "wrong password" (`PAM_AUTH_ERR`, 7) and "PAM could not run at all"
/// (`PAM_SYSTEM_ERR`, `PAM_ABORT`, a missing service file) look identical from
/// the outside and need completely different fixes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    /// `pam_start`, or `PAM_SUCCESS` if it got that far.
    pub start: c_int,
    /// `pam_authenticate`.
    pub auth: c_int,
    /// `pam_acct_mgmt`, only run when `auth` succeeded.
    pub acct: c_int,
}

impl Outcome {
    /// Both stages passed. The first says the password is right; the second
    /// says the account is allowed to be used at all, which is what keeps an
    /// expired or disabled account locked out.
    pub fn ok(&self) -> bool {
        self.start == PAM_SUCCESS && self.auth == PAM_SUCCESS && self.acct == PAM_SUCCESS
    }

    /// True when PAM never got as far as judging the password.
    ///
    /// Worth saying out loud in the log, because it means the lock screen
    /// cannot be opened by anyone, correct password or not.
    pub fn broken(&self) -> bool {
        const PAM_AUTH_ERR: c_int = 7;
        const PAM_USER_UNKNOWN: c_int = 10;
        const PAM_MAXTRIES: c_int = 11;
        const PAM_PERM_DENIED: c_int = 6;
        !self.ok()
            && !matches!(
                self.auth,
                PAM_AUTH_ERR | PAM_USER_UNKNOWN | PAM_MAXTRIES | PAM_PERM_DENIED
            )
    }
}

/// Can this account be unlocked at all?
///
/// **This exists because the live image cannot be.** Its `starx` line in
/// /etc/shadow is `starx::` -- an empty password field -- which is deliberate:
/// there is nothing on a disc worth protecting. But a lock screen on that
/// machine is one nobody can open, because `verify` passes
/// `PAM_DISALLOW_NULL_AUTHTOK` and an empty password is exactly what it
/// disallows. Ten minutes idle would have bricked the live disc until reboot.
///
/// Asked of PAM rather than of /etc/shadow, which this process cannot read.
/// The stack has `pam_unix.so nullok`, so authenticating with an empty
/// password and no flags succeeds precisely when the stored password is empty.
/// That is the question, asked directly.
///
/// Blocks, and for longer than it looks: an account that *does* have a
/// password takes pam_unix's failure delay to say so, a couple of seconds. Run
/// it off the event loop -- see `lockable` in main.rs, which does it once at
/// startup.
pub fn has_password(user: &str) -> bool {
    let outcome = check_flags(user, "", 0);
    // PAM could not run: no password will ever verify, so locking the screen
    // would strand whoever is at it just as surely as an empty one. Said out
    // loud, because an image where this happens is broken and the symptom --
    // a lock screen that never appears -- points nowhere near the cause.
    if outcome.broken() {
        eprintln!(
            "[starx] PAM will not run here (start={} auth={}), so the screen \
             will not lock",
            outcome.start, outcome.auth
        );
        return false;
    }
    // It succeeded with nothing typed, so there is nothing to type.
    if outcome.ok() {
        return false;
    }
    // Refused -- which is what a real password does to an empty try, and also
    // what a *locked* account does. A locked one has `!` or `*` where the hash
    // would be (Starx Lite's `orbit` is exactly this: "nobody logs in; the
    // session is started by init"), and no password anyone could type will ever
    // match it. Counting that as "has a password" put a lock screen up after
    // ten idle minutes that nothing could open -- seen on 2026-10-06, on a Lite
    // machine left alone. So ask the one tool that can tell the two apart.
    !account_locked(user)
}

/// Does `passwd -S` call this account locked?
///
/// `passwd` is setuid, so it can read the shadow file this process cannot, and
/// `-S` prints a status line and nothing secret: `orbit L 10/05/2026 0 99999 7
/// -1`. The second field is `P` for a usable password, `NP` for none and `L` for
/// locked. If the tool is missing or says anything unexpected the answer is "not
/// locked", which is the old behaviour -- the screen locks -- because a lock
/// that fails closed is the safer mistake than one that never appears.
fn account_locked(user: &str) -> bool {
    for bin in ["/usr/bin/passwd", "/bin/passwd"] {
        if let Ok(out) = std::process::Command::new(bin).args(["-S", user]).output() {
            if out.status.success() {
                return status_says_locked(&String::from_utf8_lossy(&out.stdout));
            }
        }
    }
    false
}

/// The second field of a `passwd -S` line, read as "locked".
fn status_says_locked(line: &str) -> bool {
    matches!(line.split_whitespace().nth(1), Some("L") | Some("LK"))
}

/// What the lock screen does on a machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockPolicy {
    /// The account has a password: the screen locks and asks for it.
    Password,
    /// The account has none, and the screen locks anyway: a lock screen with
    /// the clock and a button, opened by Enter or a click. It keeps nobody out
    /// and does not pretend to -- that is what the screen says -- it is a place
    /// the desktop rests when nobody is at it (Storm, 2026-10-06: "make a lock
    /// screen that has no password").
    Open,
    /// The account has none, and the screen only blanks. What a machine had
    /// before `Open` existed, and still what the bots' machine does: a lock
    /// screen standing in front of a bot's work stops the bot working.
    Never,
}

/// Choose the policy.
///
/// `cmdline` is the kernel command line and `setting` the contents of
/// `~/.config/starx/lock`, if there is one. Only an account with no password
/// gets a choice -- a password is always asked for. For the rest: `starx.lock=`
/// on the command line wins, because it is the machine's own configuration
/// (the host that starts it knows what it is for), then the user's file, then
/// the default, which is `Open` everywhere except Starx Lite (`starx.lite=1`),
/// the bots' image, where it is `Never`.
///
/// Values: `open`, or `off` (also `never`, `none`) for the old blank-only
/// behaviour. Anything else is ignored, so a typo falls back to the default
/// rather than to a surprise.
pub fn lock_policy(has_password: bool, cmdline: &str, setting: Option<&str>) -> LockPolicy {
    if has_password {
        return LockPolicy::Password;
    }
    let word = |w: &str| match w.trim() {
        "open" => Some(LockPolicy::Open),
        "off" | "never" | "none" => Some(LockPolicy::Never),
        _ => None,
    };
    let from_cmdline = cmdline
        .split_whitespace()
        .find_map(|w| w.strip_prefix("starx.lock="))
        .and_then(word);
    if let Some(p) = from_cmdline.or_else(|| setting.and_then(word)) {
        return p;
    }
    if cmdline.split_whitespace().any(|w| w == "starx.lite=1") {
        LockPolicy::Never
    } else {
        LockPolicy::Open
    }
}

/// `~/.config/starx/lock`, if it can be read. One word in it: `open` or `off`.
pub fn lock_setting() -> Option<String> {
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .filter(|h| !h.is_empty())
                .map(|h| format!("{h}/.config"))
        })?;
    std::fs::read_to_string(format!("{base}/starx/lock")).ok()
}

#[cfg(test)]
mod tests {
    use super::{lock_policy, status_says_locked, LockPolicy};

    #[test]
    fn a_password_is_always_asked_for() {
        // Nothing on the command line or in the file can switch a real password off.
        for (cmd, set) in [
            ("", None),
            ("starx.lock=open", None),
            ("starx.lock=off", Some("off")),
            ("starx.lite=1 starx.lock=open", Some("open")),
        ] {
            assert_eq!(lock_policy(true, cmd, set), LockPolicy::Password, "{cmd:?} {set:?}");
        }
    }

    #[test]
    fn no_password_opens_by_default_but_not_on_the_bots_machine() {
        assert_eq!(lock_policy(false, "quiet splash", None), LockPolicy::Open);
        // Starx Lite is the bots' image: it never locks unless it is told to.
        assert_eq!(lock_policy(false, "console=ttyS0 starx.lite=1 starx.data=/dev/vdb", None), LockPolicy::Never);
    }

    #[test]
    fn the_command_line_beats_the_file_and_the_file_beats_the_default() {
        // Storm's machine: Lite's image, told on its command line to open.
        assert_eq!(lock_policy(false, "starx.lite=1 starx.lock=open", None), LockPolicy::Open);
        assert_eq!(lock_policy(false, "starx.lite=1", Some("open\n")), LockPolicy::Open);
        assert_eq!(lock_policy(false, "starx.lock=off", Some("open")), LockPolicy::Never);
        assert_eq!(lock_policy(false, "", Some("off")), LockPolicy::Never);
        assert_eq!(lock_policy(false, "", Some(" never \n")), LockPolicy::Never);
    }

    #[test]
    fn a_typo_falls_back_to_the_default() {
        assert_eq!(lock_policy(false, "starx.lock=opne", None), LockPolicy::Open);
        assert_eq!(lock_policy(false, "starx.lite=1 starx.lock=opne", Some("sure")), LockPolicy::Never);
        // The word has to be the whole value, not a prefix of it.
        assert_eq!(lock_policy(false, "starx.lite=1 starx.lock=open2", None), LockPolicy::Never);
    }

    #[test]
    fn a_locked_account_is_read_as_locked() {
        assert!(status_says_locked("orbit L 10/05/2026 0 99999 7 -1"));
        assert!(status_says_locked("orbit LK 2026-10-05 0 99999 7 -1 (Password locked.)"));
    }

    #[test]
    fn an_account_with_a_password_or_none_is_not_locked() {
        assert!(!status_says_locked("starx P 10/05/2026 0 99999 7 -1"));
        assert!(!status_says_locked("starx PS 2026-10-05 0 99999 7 -1 (Password set, SHA512 crypt.)"));
        assert!(!status_says_locked("starx NP 10/05/2026 0 99999 7 -1"));
    }

    #[test]
    fn nonsense_is_not_locked() {
        assert!(!status_says_locked(""));
        assert!(!status_says_locked("passwd: Permission denied"));
        assert!(!status_says_locked("orbit"));
    }
}

/// Run the conversation and report what every stage returned.
///
/// Blocks: PAM deliberately takes its time over a wrong answer. Never call this
/// from the thread that draws -- a compositor that stops painting for the
/// length of a failed login looks crashed every time somebody mistypes.
///
/// The copy made here is scrubbed before returning. The caller still owns the
/// original and has to scrub that one itself.
pub fn check(user: &str, password: &str) -> Outcome {
    check_flags(user, password, PAM_DISALLOW_NULL_AUTHTOK)
}

/// The conversation, with the flags spelled out.
///
/// Only two callers, and they differ in exactly one bit:
/// `PAM_DISALLOW_NULL_AUTHTOK`. `check` sets it, because an account anybody can
/// unlock by pressing enter is worse than no lock screen -- it looks like one.
/// `has_password` clears it, because "does an empty password work" is the
/// question it is asking.
fn check_flags(user: &str, password: &str, flags: c_int) -> Outcome {
    const PAM_SYSTEM_ERR: c_int = 4;
    let fail = Outcome { start: PAM_SYSTEM_ERR, auth: PAM_SYSTEM_ERR, acct: PAM_SYSTEM_ERR };

    let Some(pam) = load() else { return fail };
    let Ok(service) = CString::new(SERVICE) else { return fail };
    let Ok(user_c) = CString::new(user) else { return fail };
    // A password containing a NUL cannot be handed to a C API at all. Reject
    // it rather than silently truncating at the NUL, which would let a short
    // prefix stand in for the whole thing.
    let Ok(password_c) = CString::new(password) else { return fail };

    let outcome = unsafe {
        let conv = PamConv {
            conv: Some(conversation),
            appdata_ptr: password_c.as_ptr() as *mut c_void,
        };
        let mut handle: *mut c_void = ptr::null_mut();
        let start = (pam.start)(service.as_ptr(), user_c.as_ptr(), &conv, &mut handle);
        if start != PAM_SUCCESS {
            Outcome { start, auth: PAM_SYSTEM_ERR, acct: PAM_SYSTEM_ERR }
        } else {
            let auth = (pam.authenticate)(handle, flags);
            let acct = if auth == PAM_SUCCESS {
                (pam.acct_mgmt)(handle, flags)
            } else {
                auth
            };
            (pam.end)(handle, auth);
            Outcome { start, auth, acct }
        }
    };

    let mut bytes = password_c.into_bytes_with_nul();
    scrub(&mut bytes);
    outcome
}

/// Is this the password for `user`?
///
/// The codes go to stderr -- the journal -- and only the yes or no comes back.
/// Nothing about *why* an attempt failed may reach the screen: "no such user"
/// and "wrong password" told apart is a way to enumerate accounts through a
/// lock screen.
pub fn verify(user: &str, password: &str) -> bool {
    let outcome = check(user, password);
    // Every attempt, not only the broken ones. Logging authentication is
    // ordinary practice, and it is what makes the difference between a lock
    // screen that refuses a correct password and one whose answer never
    // arrives -- two faults that look identical from in front of the machine.
    // The password is not here and never will be; the codes are PAM's.
    eprintln!(
        "[starx] unlock attempt: start={} auth={} acct={} verdict={}",
        outcome.start,
        outcome.auth,
        outcome.acct,
        if outcome.ok() { "ok" } else { "no" }
    );
    if outcome.broken() {
        eprintln!("[starx] PAM cannot authenticate -- the screen cannot be unlocked by anyone");
    }
    outcome.ok()
}

/// Who to authenticate as: whoever the compositor is running as.
///
/// Read from the environment with a getpwuid fallback, because a session
/// started by systemd has USER set and one started by hand may not.
pub fn current_user() -> String {
    if let Ok(name) = std::env::var("USER") {
        if !name.is_empty() {
            return name;
        }
    }
    if let Ok(name) = std::env::var("LOGNAME") {
        if !name.is_empty() {
            return name;
        }
    }
    // Last resort: ask the passwd database for whoever this uid is.
    unsafe {
        extern "C" {
            fn getuid() -> u32;
            fn getpwuid(uid: u32) -> *const Passwd;
        }
        #[repr(C)]
        struct Passwd {
            pw_name: *const c_char,
        }
        let pw = getpwuid(getuid());
        if !pw.is_null() && !(*pw).pw_name.is_null() {
            if let Ok(s) = CStr::from_ptr((*pw).pw_name).to_str() {
                return s.to_string();
            }
        }
    }
    "starx".into()
}
