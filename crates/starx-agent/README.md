# starx-agent

The program inside Starx Lite that Orbit talks to. It owns the Orbit link (`/dev/hvc0`), runs what the host asks
for — commands and files as the `orbit` user, the desktop through the compositor's control socket, Firefox through
Marionette — and is the guest's only way onto the internet: an HTTP proxy on `127.0.0.1:3128` whose connections
travel over the link as channels, because the guest has no network card.

The op reference, with an example for every op, is `OrbitPC/docs/STARX_AGENT.md`; the protocol itself is section 3
of `OrbitPC/docs/ORBIT_PC_V1.md`.

## Building

A crate of its own (its own `[workspace]`, not part of the root workspace) with no outside crates: the JSON parser
and printer, base64, the Marionette client and the proxy are all here. One static binary:

```sh
wsl -d Ubuntu -- bash crates/starx-agent/tests/build.sh      # build (musl, static) + unit tests
```

Output: `~/.cache/starx/agent-target/x86_64-unknown-linux-musl/release/starx-agent` (~900 KB). Starx Lite's
image build picks it up from `OrbitPC/guest/lite/bin/starx-agent`.

## Layout

| file | |
|---|---|
| `main.rs` | arguments, start-up, logging |
| `link.rs` | the event loop: the link, requests to worker threads, the proxy's sockets and channels |
| `frame.rs` | link framing (incremental decoder that resyncs after garbage) |
| `proxy.rs` | what a browser sends a proxy: CONNECT and absolute-URI requests, head rewriting |
| `ops.rs` | exec, files, sysinfo, power, hello; output capping |
| `ui.rs` | desktops, windows, launching programs, the clipboard |
| `browser.rs`, `read.js` | Firefox over Marionette; `read.js` turns a page into compact text + numbered elements |
| `marionette.rs` | the Marionette wire protocol |
| `users.rs`, `sys.rs` | who requests run as; the few C calls std does not wrap |
| `json.rs`, `b64.rs` | JSON and base64 |
| `selftest.rs` | `starx-agent selftest`, and the PID-1 mode used for tests in orbitvm |

## Testing

```sh
wsl -d Ubuntu -- bash crates/starx-agent/tests/run-tests.sh [section ...]
```

`tests/harness.py` plays orbitvm's side of the link over the agent's `--tcp` test transport, with local web and
echo servers, a stand-in for the compositor's control socket, and a real headless Firefox. `run-tests.sh` runs it in
a network namespace with nothing but loopback, so no test can reach the internet. Sections: link, exec, files,
msgpart, sysinfo, ui, proxy, browser, robust, memory.

In orbitvm (PowerShell, everything hidden):

* `tests/vm/run-vm-test.ps1 -Mode selftest` — the agent as PID 1 on the Starx Lite kernel runs its root-only checks.
* `tests/vm/run-vm-test.ps1 -Mode link` — the agent on the real Orbit link, driven through `orbitvm ctl`.
* `tests/vm/run-lite-test.ps1` — the real Starx Lite image with the newest agent laid over it from a test data disk.

## Rules it keeps

Nothing a request does runs as root. Browser ops refuse until Firefox's Terms of Use have been accepted in the
profile; the agent never accepts, pre-answers or skips them. Page dialogs are left for the caller to answer.
