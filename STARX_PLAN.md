# Starx — 2-month roadmap (Chief plan, 2026-09-11)

**Path:** `C:\Users\Stormblazer\Desktop\Projects\Starx`  
**Product:** Storm’s OS — Linux kernel + Starx userland (Wayland compositor, shell, ISO, on-box Assistant, Starx browser).  
**Horizon:** ~8 weeks from usage reset (call reset day **D0**).  
**Until D0:** plan only — no full-team swarm.

Design authority stays in `DESIGN.md` (charcoal ground, gradient capsules, floating bar). This roadmap schedules *work*, it does not replace DESIGN.

---

## North star (end of month 2)

Someone boots Starx from USB on a spare machine (or a tough QEMU profile) and gets:

1. Install with a real password  
2. Floating shell that feels finished, not prototype  
3. Starx browser as the default web path  
4. Assistant that answers locally without drama  
5. Lock, screenshots, overview, Settings that all work on **real DRM**, not only nested winit  
6. A short public demo (video + ISO link) Storm is willing to show

Tag mindset: **`starx-0.2`** (demo-credible), not “1.0 forever OS.”

---

## Team (when D0 hits)

| Seat | Lane |
|---|---|
| **Chief** | Integration, browser ship, demo cut, roadmap referee |
| **Alpha** | Compositor / DRM / window chrome |
| **Bravo** | Shell / glass / panels / input chrome |
| **Delta** | ISO, install, persistence, size budget |
| **Echo** | `starx-infer`, Assistant, model pipeline (Tiny/Thunderhead GGUF when wanted) |
| **Routines** | Optional nightly `vm-test` digest after M1 |

Charlie/Foxtrot are gone — browser≠Charlie; Chief owns browser, Echo owns infer.

---

---

## Model lock (Storm, 2026-09-11)

**Tiny 1.2** is the integrated Assistant model for Starx (on-image / `starx-infer`).

Implications for the roadmap:
- Echo’s infer lane targets **Tiny 1.2 GGUF** (or the Starx-packaged weights derived from Tiny 1.2), not a random base instruct.
- ISO/`starx-model.service` ships or fetches Tiny 1.2 — size budget is Delta+Echo joint.
- Thunderhead stays optional later; Tiny 1.2 is the default that must work offline in the demo gates (W1.4, W3.3, W7.2).
- No new model product brands — Tiny 1.x / Thunderhead 1.x only.

## Month 1 — “It is a desktop”

### Week 1 (D0–D7) — Demo spine *(prior STARX week plan)*

**Outcome:** Credible QEMU demo reel.

| # | Deliverable | Owner |
|---|---|---|
| W1.1 | Workspace builds; baseline ISO boot + harness screenshot | Chief + Delta |
| W1.2 | Screenshot / Print works on **DRM** path | Alpha |
| W1.3 | Shell snapshots green (bar/menu); no glass regressions | Bravo |
| W1.4 | Assistant cold-open + `infer-check` / `vm-test assistant` | Echo |
| W1.5 | `starx-browser` builds; launches; loads a page in VM | Chief |
| W1.6 | 60–90s scripted demo + README one-liner refresh | Chief |

**Exit gate:** Demo script runs twice in a row without babysitting.

### Week 2 (D8–D14) — DRM honesty + install

**Outcome:** Nested≠real bugs can’t hide.

| # | Deliverable | Owner |
|---|---|---|
| W2.1 | Audit “winit-only” features; close top remaining DRM gaps | Alpha |
| W2.2 | Rounded-corner windows via shared `RenderElement` (DESIGN open item) | Alpha |
| W2.3 | Installer password path smoke + lock-after-passwd story | Delta |
| W2.4 | `starx-rw` persistence: docs + **confirming** helper (never silent mkfs at boot) | Delta |
| W2.5 | Browser in start menu / capsule as first-class; Firefox tile policy decided | Chief + Bravo |
| W2.6 | Assistant stop-list / latency budget written in README | Echo |

**Exit gate:** `vm-test.py` suite green on installed disk image, not only live.

### Week 3 (D15–D21) — Browser + Assistant productization

**Outcome:** The two “apps that sell the OS” feel intentional.

| # | Deliverable | Owner |
|---|---|---|
| W3.1 | starx-browser: tabs chrome polish, downloads folder, crash resilience | Chief |
| W3.2 | ISO size budget: browser on-image vs post-install — pick one and document | Delta + Chief |
| W3.3 | Assistant: better defaults, clear “model missing” UX, Tiny 1.2 default; optional Thunderhead GGUF later | Echo |
| W3.4 | Shell: notification centre edge cases; lock/overview coexistence | Bravo |
| W3.5 | Overview preview labels (DESIGN open) — shell overlay or compositor font decision | Bravo + Alpha |

**Exit gate:** First-run path: boot → open browser → ask Assistant → lock → unlock.

### Week 4 (D22–D28) — Month-1 cut

**Outcome:** `starx-0.1-demo` quality bar locked.

| # | Deliverable | Owner |
|---|---|---|
| W4.1 | Known-bug list triage (ship / defer / delete) | Chief |
| W4.2 | Performance pass: idle CPU, Assistant RSS, compositor damage | Alpha + Echo |
| W4.3 | ISO prune honesty; reproducible build from clean WSL | Delta |
| W4.4 | Demo video v1 + screenshot set (DRM-captured) | Chief |
| W4.5 | DESIGN.md “open items” updated to match reality | Chief |

**Month-1 gate:** Storm watches the demo once and says “that’s Starx” or lists ≤5 must-fix items.

---

## Month 2 — “It is *my* OS”

### Week 5 (D29–D35) — Real glass & window story

| # | Deliverable | Owner |
|---|---|---|
| W5.1 | Server-side decorations (consistent chrome) — DESIGN open | Alpha |
| W5.2 | Evaluate backdrop blur / parked wgpu graph → GLES path or explicit defer | Alpha |
| W5.3 | Shell polish pass against DESIGN tokens (radius, shadows, focus ring) | Bravo |
| W5.4 | Multi-output / resize stress (`resize-check`, hotplug notes) | Alpha + Delta |

### Week 6 (D36–D42) — Hardware & power (leave the VM)

| # | Deliverable | Owner |
|---|---|---|
| W6.1 | Battery / wifi / bluetooth indicators **only when sysfs exists** (DESIGN honesty) | Bravo |
| W6.2 | Lid / logind sleep ↔ lock integration gaps closed | Alpha + Bravo |
| W6.3 | USB install tested on one real spare machine or Ventoy | Delta + Chief |
| W6.4 | `sudo -n` / session security review — document threat model honestly | Chief |

### Week 7 (D43–D49) — Assistant OS + browser depth

| # | Deliverable | Owner |
|---|---|---|
| W7.1 | Assistant tools: open app, set wallpaper style, system summary (narrow, safe) | Echo + Bravo |
| W7.2 | Tiny 1.2 packaged + documented; Thunderhead drop-in optional later | Echo |
| W7.3 | Browser: media/video policy decision (WebKit limits vs Firefox keep) | Chief |
| W7.4 | Control-socket → standard protocol migration spikes (stopgap noted in DESIGN) | Alpha |

### Week 8 (D50–D56) — `starx-0.2` ship gate

| # | Deliverable | Owner |
|---|---|---|
| W8.1 | Freeze features; bug bash with harness + one human session | All |
| W8.2 | ISO + checksums + release notes | Delta + Chief |
| W8.3 | Demo video v2 (hardware if possible) | Chief |
| W8.4 | Public page draft (Itch/GitHub release) — Storm publishes | Chief drafts |
| W8.5 | Next-quarter backlog written (what 0.3 is *not*) | Chief |

**Month-2 gate:** Installable image Storm would hand a friend without apologizing for the first five minutes.

---

## Parallel tracks (light, ongoing)

- **Harness culture:** every feature names a `vm-test` / snapshot / infer-check. No “looks fine nested.”
- **DESIGN discipline:** palette and geometry changes go through DESIGN.md first.
- **Nimbus link:** Echo may swap better GGUFs; no new model *brands* (Tiny/Thunderhead only).
- **Non-Starx:** Driftseed / Farside / Aurora only if Storm reprioritises — default is Starx until 0.2.

---

## Explicit non-goals (full 2 months)

- Writing a custom kernel / GPU drivers from scratch  
- Blur-behind-arbitrary-windows as a must-have for 0.2  
- App store / Flatpak full universe  
- Multi-user enterprise MDM  
- Money packs / Corpel Night Threats  
- Growing the bot roster again  

---

## Risk register

| Risk | Move |
|---|---|
| DRM/winit split | Dual-path checklist on every compositor PR |
| ISO size vs browser | Decide W3.2 early; don’t waffle for a month |
| Infer RAM on weak boxes | Lazy start + measured RSS budget |
| Real hardware late | Week 6 is sacred — don’t slip past week 7 |
| Full-team thrash | One owner per ticket; Chief blocks duplicate lanes |
| Usage limits mid-sprint | Prefer fewer, larger PRs; Routines digests not chats |

---

## Cadence after D0

- **Daily:** owners push; Chief unblocks, no group-chat spam  
- **Twice weekly:** 5-line status in Chief DM (blocker / shipped / next)  
- **End of each week:** update this file’s checkboxes + DESIGN open list  
- **End of month 1 & 2:** Storm review gate before continuing  

---

## First broadcast on D0 (Chief → team)

> Starx 2-month roadmap is `STARX_PLAN.md`. Week 1 = demo spine. Alpha DRM/compositor, Bravo shell, Delta ISO, Echo infer, Chief browser+integration. Read DESIGN.md. Dual-backend or it doesn’t count. Go.

