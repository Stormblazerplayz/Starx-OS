# CLAUDE.md — working on Starx with Claude

This file is for Claude (Claude Code and any other Claude session) working in this repository. Read it first.

## What Starx is

Starx is an operating system built on the Linux kernel, with the userland written in this repo: a Wayland
compositor, a shell (bar, menu, settings, assistant, notifications), an installer, an ISO, a browser setup, and
`starx-agent`, a guest agent that lets a host control a running Starx machine. See `README.md` for the product,
`DESIGN.md` for the design decisions, and `STARX_PLAN.md` for the plan.

## Build, check and test

| task | command | notes |
|---|---|---|
| all checks that need no boot | `bash scripts/check.sh` | runs `cargo test --workspace` and parses every shell script; seconds to minutes |
| build the ISO | `bash iso/build-rootfs.sh` then `bash iso/build-iso.sh` | no root needed; about 10 minutes |
| boot the image | `qemu-system-x86_64 -m 4G -smp 4 -device virtio-gpu-pci -cdrom ~/.cache/starx/iso/starx.iso` | `virtio-gpu-pci` is required for the desktop |
| build the guest agent | `bash crates/starx-agent/tests/build.sh` | static musl build, no outside crates |
| agent tests (offline) | `bash crates/starx-agent/tests/run-tests.sh [section ...]` | runs in a network namespace with loopback only |
| VM tests | `scripts/vm-test.py` | a real boot per run, so it is slow |

The root `README.md` describes the Windows/WSL2 flow (`scripts/setup.sh`, `build.sh`, `run.sh`). Claude sessions
on Linux can use the commands above directly.

## Driving a running Starx machine (for agents)

A running Starx desktop is controlled through its compositor control socket. `scripts/starxctl.py` sends
messages to it, one per argument (so quote a verb with its values), and prints the answer. Examples:

```sh
python3 scripts/starxctl.py list                  # every window: id, position, size, state, app, title
python3 scripts/starxctl.py "screenshot /tmp/s.png" # write the next frame, as a PNG
python3 scripts/starxctl.py "type hello"          # type text
python3 scripts/starxctl.py "key 50+38"           # press keycodes as a chord
python3 scripts/starxctl.py display               # screen mode and size
```

The full verb list is in the header of `scripts/starxctl.py`. The control socket can spawn programs, type keys and
take screenshots, so treat it as a privileged interface.

Inside a machine, `starx-agent` takes requests from the host over the Orbit link: exec and files as the `orbit`
user, the desktop through the control socket, and Firefox through Marionette (`browser.open`, `browser.read`,
`browser.click`, `browser.type`, `browser.screenshot`, `browser.scroll`, and friends). Its rules are in
`crates/starx-agent/README.md`. Nothing a request does runs as root, and the agent never accepts or skips a
browser's Terms of Use.

## Each AI agent gets its own Starx

`scripts/starx-agents.py` gives each agent a whole Starx computer: a QEMU machine with its own kernel, disk, swap,
desktop and home folder. Read "A computer for each agent" in `README.md` for the commands, the memory settings and
what was measured. The parts:

| part | file |
|---|---|
| host tool: create, start, run, ctl, screenshot, put, get, list, set, stop, delete | `scripts/starx-agents.py` |
| guest side, which does nothing unless the kernel line has `starx.machine=1` | `iso/starx-machine-generator`, `iso/starx-machine-agent.service`, `iso/starx-machine-proxy` |
| tests, no boot needed, also run by `scripts/check.sh` | `scripts/test-starx-agents.py`, `iso/test-starx-machine.sh` |

If you are the agent and a machine is yours, use `run`, `ctl`, `screenshot`, `put` and `get` with its name. Give the
machine `--memory balanced` or more before you open a browser or install tools in it.

Keep these true when you change it:

- Machines share only the read-only image. They never share a control socket, an agent link, a home folder or a
  browser profile.
- The host can start, reach and stop each machine without touching the others.
- A machine has no network card. Its traffic goes through the host tool, which looks a name up once, refuses private
  addresses, and connects to the address it checked.
- Nothing is accepted or skipped on an agent's behalf: consent screens, Terms of Use, sign-ins and password prompts
  stay with a person.

## Rules for changes here

- Keep changes small and tested. Run `bash scripts/check.sh` before you say a change works, and say plainly
  which checks you could not run.
- Don't add outside crates to `crates/starx-agent`: it is deliberately dependency-free.
- Don't write a password, token or key into the repo.
- Shell scripts must use LF line endings. `scripts/check.sh` fails on CRLF.
- Open pull requests as drafts. Don't merge.

## Known gaps

- `crates/starx-agent/README.md` points to `OrbitPC/docs/STARX_AGENT.md` and `OrbitPC/docs/ORBIT_PC_V1.md`. Those
  files are not in this repo, so the op reference and the protocol spec are not available here.
- The root `README.md` is over 90 KB and has no table of contents. Find sections with `grep -n '^## ' README.md`
  and read only those.
- `starx-agents.py` has only been run without `/dev/kvm`, so real speeds, WSL2 and `--window` are untested.
- `README.md` describes `/etc/pam.d/starx` and `/etc/polkit-1/rules.d/49-starx-units.rules`, but `iso/build-iso.sh`
  does not install them.
