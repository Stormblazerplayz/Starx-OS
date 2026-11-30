//! `starx-agent selftest`: run the exec and file ops for real and check the
//! things that matter most -- above all, that a request never runs as root.
//! Meaningful as root (that is when the agent drops to the `orbit` user);
//! as anyone else it still checks timeouts, caps, files and replies.
//!
//! Also the PID-1 mode used to test the agent inside orbitvm with a tiny
//! initramfs: mount the basics, run the selftest (or the agent on the
//! Orbit link), and power off through orbitvm's debug exit port.

use std::os::unix::fs::MetadataExt;
use std::time::Instant;

use crate::json::Json;
use crate::{ops, sys, users, Ctx};

/// One op on its own thread, the way the agent runs them (file ops change
/// the calling thread's file identity).
fn call(ctx: &Ctx, op: &str, args: &str) -> Result<Json, String> {
    let a = Json::parse(args).expect("selftest args are valid JSON");
    std::thread::scope(|s| s.spawn(|| ops::handle(ctx, op, &a)).join().unwrap_or_else(|_| Err("panicked".into())))
}

fn s(v: &Result<Json, String>, k: &str) -> String {
    match v {
        Ok(j) => j.str_arg(k).unwrap_or("").to_string(),
        Err(e) => format!("(error: {e})"),
    }
}

pub fn run(ctx: &Ctx) -> i32 {
    let mut fails = 0;
    let mut check = |name: &str, ok: bool, detail: &str| {
        println!("{} {name}: {detail}", if ok { "PASS" } else { "FAIL" });
        if !ok {
            fails += 1;
        }
    };
    let root = sys::is_root();
    let uid = ctx.ident.uid();
    check(
        "identity",
        ctx.ident.usable().is_ok() && (!root || uid.map(|u| u != 0).unwrap_or(false)),
        &format!("agent is {}; requests run as {}", if root { "root" } else { "not root" }, ctx.ident.name()),
    );

    let r = call(ctx, "exec", r#"{"cmd":"id -u; id -g; pwd; echo $HOME; echo $http_proxy"}"#);
    let out = s(&r, "stdout");
    let lines: Vec<&str> = out.lines().collect();
    let ok = match (root, uid) {
        (true, Some(u)) => lines.first() == Some(&u.to_string().as_str()) && lines.first() != Some(&"0"),
        _ => r.is_ok(),
    };
    check("exec runs as the user", ok, &out.replace('\n', " | "));
    check(
        "exec starts in home",
        lines.get(2).map(|p| *p == ctx.ident.home()).unwrap_or(false),
        &format!("pwd={:?} home={:?}", lines.get(2), ctx.ident.home()),
    );

    let r = call(ctx, "exec", r#"{"cmd":"cat; echo err >&2; exit 3","stdin":"hello"}"#);
    let ok = matches!(&r, Ok(j) if j.str_arg("stdout") == Some("hello") && j.str_arg("stderr") == Some("err\n") && j.num_arg("code") == Some(3.0));
    check("exec stdin/stdout/stderr/code", ok, &format!("{:?}", r.as_ref().map(|j| j.to_string())));

    let t = Instant::now();
    let r = call(ctx, "exec", r#"{"cmd":"sleep 20","timeout_s":1}"#);
    let ok = matches!(&r, Ok(j) if j.get("timed_out") == Some(&Json::Bool(true))) && t.elapsed().as_secs_f64() < 5.0;
    check("exec timeout kills", ok, &format!("{:.1}s {:?}", t.elapsed().as_secs_f64(), r.as_ref().map(|j| j.to_string())));

    let t = Instant::now();
    let r = call(ctx, "exec", r#"{"cmd":"sleep 30 >/dev/null 2>&1 & echo started"}"#);
    let ok = s(&r, "stdout").trim() == "started" && t.elapsed().as_secs_f64() < 3.0;
    check("exec does not wait for background jobs", ok, &format!("{:.1}s", t.elapsed().as_secs_f64()));
    let _ = call(ctx, "exec", r#"{"cmd":"pkill -f 'sleep 30' || true"}"#);

    let r = call(ctx, "exec", r#"{"cmd":"i=0; while [ $i -lt 30000 ]; do echo line$i; i=$((i+1)); done"}"#);
    let ok = matches!(&r, Ok(j) if j.get("truncated") == Some(&Json::Bool(true))
        && j.str_arg("stdout").map(|o| o.starts_with("line0\n") && o.trim_end().ends_with("line29999")).unwrap_or(false)
        && j.to_string().len() <= ctx.budget());
    check("exec big output is cut, head and tail kept", ok, &format!("{} bytes", r.as_ref().map(|j| j.to_string().len()).unwrap_or(0)));

    let data = crate::b64::encode("h\u{e9}llo\nline 2\n".as_bytes());
    let w = call(ctx, "write_file", &format!(r#"{{"path":"~/starx-selftest.txt","data_b64":"{data}"}}"#));
    let a = call(ctx, "write_file", &format!(r#"{{"path":"starx-selftest.txt","data_b64":"{}","append":true}}"#, crate::b64::encode(b"more\n")));
    let r = call(ctx, "read_file", r#"{"path":"~/starx-selftest.txt"}"#);
    let back = r.as_ref().ok().and_then(|j| j.str_arg("data_b64")).and_then(|d| crate::b64::decode(d).ok()).unwrap_or_default();
    check(
        "write_file / append / read_file",
        w.is_ok() && a.is_ok() && back == "h\u{e9}llo\nline 2\nmore\n".as_bytes(),
        &format!("{:?}", String::from_utf8_lossy(&back)),
    );
    let r = call(ctx, "read_file", r#"{"path":"~/starx-selftest.txt","offset":7,"max_bytes":6}"#);
    check("read_file offset", s(&r, "data_b64") == crate::b64::encode(b"line 2"), &format!("{:?}", r.as_ref().map(|j| j.to_string())));
    if let (true, Some(u)) = (root, uid) {
        let p = ctx.ident.path("starx-selftest.txt");
        let owner = std::fs::metadata(&p).map(|m| m.uid()).unwrap_or(0);
        check("files are created as the user", owner == u, &format!("{p} owned by uid {owner}"));
    }
    let r = call(ctx, "list_dir", r#"{"path":"~"}"#);
    let ok = matches!(&r, Ok(j) if j.get("entries").and_then(|e| e.as_arr()).map(|e| e.iter().any(|x| x.str_arg("name") == Some("starx-selftest.txt") && x.str_arg("type") == Some("file"))).unwrap_or(false));
    check("list_dir", ok, "home lists starx-selftest.txt as a file");
    let _ = call(ctx, "exec", r#"{"cmd":"rm -f ~/starx-selftest.txt"}"#);

    if root {
        let r = call(ctx, "write_file", r#"{"path":"/etc/starx-agent-selftest","data_b64":"eA=="}"#);
        check("write_file cannot write system files", r.is_err(), &format!("{r:?}"));
        if std::path::Path::new("/etc/shadow").exists() {
            let r = call(ctx, "read_file", r#"{"path":"/etc/shadow"}"#);
            check("read_file cannot read /etc/shadow", r.is_err(), &format!("{:?}", r.as_ref().err()));
            let r = call(ctx, "exec", r#"{"cmd":"cat /etc/shadow >/dev/null 2>&1 && echo READ || echo DENIED"}"#);
            check("exec cannot read /etc/shadow", s(&r, "stdout").trim() == "DENIED", &s(&r, "stdout"));
        }
        let r = call(ctx, "exec", r#"{"cmd":"cat /proc/self/status | grep -E '^(Uid|Gid|Groups|CapEff)'"}"#);
        let st = s(&r, "stdout");
        let cap_zero = st.lines().any(|l| l.starts_with("CapEff:") && l.split_whitespace().nth(1).map(|v| v.trim_start_matches('0').is_empty()).unwrap_or(false));
        check("exec has no capabilities", cap_zero, &st.replace('\n', " | "));
    }

    let r = call(ctx, "sysinfo", "{}");
    let ok = matches!(&r, Ok(j) if ["uptime_s","mem_total_kb","mem_avail_kb","load1","disk_total_kb","disk_used_kb","firefox"].iter().all(|k| j.get(k).is_some()));
    check("sysinfo fields", ok, &format!("{:?}", r.as_ref().map(|j| j.to_string())));

    let r = call(ctx, "nonsense.op", "{}");
    check("unknown ops are refused", r.is_err(), &format!("{:?}", r.err()));

    println!("SELFTEST {} ({} failed)", if fails == 0 { "PASSED" } else { "FAILED" }, fails);
    if fails == 0 {
        0
    } else {
        1
    }
}

/// PID 1 inside a test initramfs.
pub fn init_main() -> ! {
    for (src, dir, fs) in [("proc", "/proc", "proc"), ("sysfs", "/sys", "sysfs"), ("devtmpfs", "/dev", "devtmpfs"), ("tmpfs", "/tmp", "tmpfs"), ("tmpfs", "/run", "tmpfs")] {
        let _ = std::fs::create_dir_all(dir);
        if let Err(e) = sys::mount_fs(src, dir, fs, 0, "") {
            crate::log(&format!("mount {dir}: {e}"));
        }
    }
    std::env::set_var("PATH", "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin");
    match sys::loopback_up() {
        Ok(true) => println!("starx-agent test init: loopback up"),
        Ok(false) => {}
        Err(e) => println!("starx-agent test init: loopback: {e}"),
    }
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let what = cmdline
        .split_whitespace()
        .find_map(|w| w.strip_prefix("starx.agent.test="))
        .unwrap_or("selftest")
        .to_string();
    println!("starx-agent test init: {what}");
    let ident = users::Identity::resolve("orbit");
    let ctx = std::sync::Arc::new(Ctx {
        ident,
        cfg: crate::Config {
            proxy_port: 3128,
            marionette_port: 2828,
            firefox: None,
            offline: crate::offline_from_cmdline(),
            proxy_only: crate::proxy_only_from_cmdline(),
        },
        msgpart: std::sync::atomic::AtomicBool::new(false),
        browser: crate::browser::new_shared(),
    });
    if what == "link" {
        // The real agent on the Orbit link, for an end-to-end run.
        match crate::link::Reactor::new(ctx.clone(), crate::link::LinkMode::Device("/dev/hvc0".into()), 3128) {
            Ok(r) => r.run(),
            Err(e) => crate::log(&e),
        }
    }
    let code = run(&ctx);
    sys::sync_disks();
    // orbitvm exits with this byte: 'P' passed, 'F' failed.
    let _ = sys::debug_exit(if code == 0 { b'P' } else { b'F' });
    let _ = sys::hard_power_off();
    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}
