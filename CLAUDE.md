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
messages to it, one per argument, and prints the answer. Examples:

```sh
python3 scripts/starxctl.py list                  # every window: id, position, size, state, app, title
python3 scripts/starxctl.py screenshot /tmp/s.ppm # write the next frame
python3 scripts/starxctl.py type "hello"          # type text
python3 scripts/starxctl.py key 50+38             # press keycodes as a chord
python3 scripts/starxctl.py display               # screen mode and size
```

The full verb list is in the header of `scripts/starxctl.py`. The control socket can spawn programs, type keys and
take screenshots, so treat it as a privileged interface.

Inside a machine, `starx-agent` takes requests from the host over the Orbit link: exec and files as the `orbit`
user, the desktop through the control socket, and Firefox through Marionette (`browser.open`, `browser.read`,
`browser.click`, `browser.type`, `browser.screenshot`, `browser.scroll`, and friends). Its rules are in
`crates/starx-agent/README.md`. Nothing a request does runs as root, and the agent never accepts or skips a
browser's Terms of Use.

## Goal: an AI agent gets its own Starx

The current product goal (Storm, 2026-12-30) is to make Starx ready for AI agents, specifically Claude. The
design intent is that each agent gets its own virtual desktop, which in practice means its own whole operating
system running as a separate Starx machine, not a window on a shared desktop.

Status: this is a goal, not a built feature. Nothing in the repo creates per-agent machines yet. Work toward it
should be small, reviewable steps. Each step should state what it changes and how it was tested. Keep these
facts true when you edit this section:

- A new agent machine must not share a control socket, an agent link, a home folder or a browser profile with
  another machine.
- The host must be able to start, reach and stop each agent machine without touching the others.
- Nothing is accepted or skipped on an agent's behalf: consent screens, Terms of Use and password prompts stay
  with a person.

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
