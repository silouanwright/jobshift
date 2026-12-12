# JobShift — Open-Source Architecture & Research Handoff

**Created:** 2026-12-12 (handed off from Theodoret 1800 transcription session)
**Owner:** Silouan
**Related existing trackers:** It's a Plan `DEVFLOW-58` (queue), `OMARCHY-15` (background & priority)

---

## 1. Objective

Turn Silouan's existing Linux desktop job-orchestration stack (currently 10 scripts + `systemd` user slices/services layered around `pueue`) into a clean, generic, open-source Linux utility named **JobShift** (`jobshift`), then re-adopt it back into Silouan's Omarchy setup and AI-agent skills.

The core problem JobShift solves is **universal for Linux desktop power users and AI-agent operators**: letting you throw heavy background workloads (local LLMs, OCR, TTS, video encodes, builds, test suites) at a single desktop machine while automatically:

- keeping the desktop responsive while the user is active at the machine,
- giving priority interactive jobs immediate CPU/RAM/GPU slots and throttling/preempting background work,
- preventing OOM freezes and GPU VRAM crashes via Linux cgroups v2 (`systemd` slices), PSI memory-pressure eviction, and single-slot GPU gating,
- pausing/clearing background work automatically while gaming, and
- surviving reboots cleanly with resumable jobs.

---

## 2. Why This Came Up (Origin Incident)

During the Theodoret 1800 transcription run on 2026-12-12, an agent queued `seg-theodoret` using bare `pueue-submit cpu ...` (copied from `manuscript-transcription/SKILL.md`), which defaulted to `--class background` at `prio=0` behind 87 Patrologia Graeca backfill OCR jobs. Seeing a long `pueue` queue, the agent reasoned from stock `pueue` assumptions and bypassed Kraken instead of using `--class priority` (which routes straight to the dedicated 3-slot `prio` group and auto-throttles background PG jobs down to 2 slots).

Two structural causes were identified:
1. **Naming confusion:** Calling the whole custom stack "pueue" makes AI agents and humans assume stock `pueue` behavior (no dynamic throttling, no priority fast lane, no memory/game awareness), missing the custom orchestration layer around it.
2. **Documentation split & drift:** Capabilities are spread across 10 differently named scripts plus `AGENTS.md` and `omarchy-jobs/SKILL.md`, where examples categorize all OCR/Kraken as "background" and only builds/tests as "priority."

---

## 3. Required First Step: Prior Art Research

Before designing or writing code, run a focused research pass to see what already exists in the open-source Linux ecosystem (Reddit, Hacker News, GitHub, Arch/systemd tooling) and where the real gap is.

Check tools such as:
- **Queues:** `pueue`, `task-spooler` (`ts`/`tsp`), `nq`, single-node `slurm`, `dramatiq`/`celery`
- **Desktop resource/OOM/game daemons:** `systemd-oomd`, `earlyoom`, `nohang`, `ananicy-cpp`, Feral `gamemode`, `irqbalance`, `auto-cpufreq`
- **GPU/VRAM job gates:** `nvidia-mps`, `rocm` wrappers, local AI job runners

Specifically evaluate whether any existing open-source tool already combines:
1. Background vs. priority fast-lane queues on a single Linux workstation
2. Automatic slot & `MemoryHigh` scaling driven by user desktop activity (idle / active / gaming / priority-job active)
3. PSI memory-pressure eviction (`Stashed` → auto-requeue oldest-first when RAM recovers)
4. GPU VRAM reservation + single-slot GPU serialization + priority GPU preemption
5. Reboot recovery + AI-agent-friendly CLI (`--help` as primary spec + live status hints)

---

## 4. Inventory of Existing Omarchy Implementation

All current source files live in chezmoi (`~/.local/share/chezmoi/`) on Omarchy:

### Wrapper scripts (`~/.local/share/chezmoi/dot_local/bin/`)
- `executable_pueue-submit` — deduplicating job submission, `--class background|priority`, `--priority N`, `--after ID`, routes priority CPU/default jobs to `prio` group (`prio-run`) and priority GPU jobs to `gpu` at priority ≥10
- `executable_batch-governor` — 5-second control loop managing `cpu` parallel slot limits, `batch.slice` `MemoryHigh`, PSI/available-RAM eviction (`Stashed` + auto-requeue), and priority/active/idle modes
- `executable_batch-mode` — status inspector and temporary mode override (`low|full|auto [duration]`)
- `executable_batch-run` — `pueue` shell wrapper placing each task in its own systemd scope inside `batch.slice` (or `prio.slice` for priority)
- `executable_prio-run` — runs priority tasks in `prio.slice` with normal CPU weight (`100`, `20` during a game)
- `executable_gpu-run` — waits for free VRAM, sets `PYTORCH_ALLOC_CONF=per_process_memory_fraction`, optionally starts/stops a Docker container around the job
- `executable_game-guard` — detects running games, kills/requeues running `gpu` and `cpu` background tasks, restores ~30s after game exit
- `executable_pueue-priority` — adjusts pueue task priority without `$EDITOR`
- `executable_pueue-requeue-after-boot` — re-queues tasks killed by shutdown/reboot
- `executable_jobs-status` — writes `homepage/status/jobs.json` every minute for the Homepage Jobs tile

### Config & systemd units (`~/.local/share/chezmoi/dot_config/`)
- `batch-governor/config.toml` — slot counts (`priority=2`, `active=4`, `idle=8..12`), `memory_high` (`8G`/`10G`/`18G`), eviction thresholds (`2G` / `6G` in priority / `25%` PSI stall), `settle_seconds=30`
- `game-guard/config.toml` — game detection config
- `pueue/pueue.yml` — pueue daemon config
- `systemd/user/`: `batch.slice`, `prio.slice`, `batch-governor.service`, `pueued.service.d/slice.conf`, `jobs-status.*`, `pueue-requeue-after-boot.service`

### Existing docs & skill references to migrate later
- Design notes on Mac: `~/.agents/research/omarchy-gpu/README.md`
- `~/.local/share/chezmoi/dot_agents/AGENTS.md` (section "Batch jobs on Omarchy (pueue)")
- `~/.local/share/chezmoi/dot_agents/skills/omarchy-jobs/SKILL.md`
- `~/.local/share/chezmoi/dot_agents/skills/book-to-epub/SKILL.md`
- `~/.local/share/chezmoi/dot_agents/skills/manuscript-transcription/SKILL.md`

---

## 5. Architecture & Design Questions to Resolve in the New Chat

1. **Packaging & backend:**
   - Option A: Build `jobshift` as a unified CLI + daemon suite (Rust or Python) that uses `pueue` + `systemd` user slices under the hood (fastest path, reuses battle-tested `pueue` persistence/logs).
   - Option B: Standalone single binary (e.g., Rust) implementing queue + governor + game-guard + GPU gate with zero external queue dependency.
2. **Portability for open-source users:**
   - **Desktop idle/active signals:** Currently Hyprland / `hypridle`. Make pluggable (Hyprland, Sway, GNOME/KDE DBus `ScreenSaver`/`IdleMonitor`, X11, or headless/SSH-only).
   - **Game detection:** Make `game-guard` pluggable (Steam/Proton, Lutris, Wayland fullscreen/process list, custom rules).
   - **GPU support:** Currently AMD ROCm (`sysfs` VRAM + PyTorch `PYTORCH_ALLOC_CONF`). Add clean abstraction for NVIDIA (`nvidia-smi`/NVML), AMD ROCm, and CPU-only machines.
   - **Dashboard / status hook:** Keep Silouan's Homepage tile export as an optional JSON status hook rather than hardcoded Omarchy paths.
3. **AI-first CLI & documentation design:**
   - Make `jobshift --help` and `jobshift <subcmd> --help` the authoritative spec (never drifts from code, zero context bloat).
   - Include a crisp decision table in `jobshift submit --help`:
     - Bulk backfill (e.g., PG OCR) → `background` (`prio=0`)
     - Interactive work the user is waiting on (~≤1 hr, including single-book OCR/builds/tests) → `--priority` (dedicated fast lane, auto-throttles background)
     - Multi-hour higher-importance work → `--prio N` in background queue
     - Explicit guardrail: never bypass `jobshift` just because the background queue is long
   - Emit live contextual hints in `jobshift status` (e.g., showing free `prio` slots when `cpu` is saturated).
   - Keep `AGENTS.md` and the `jobshift` skill ultra-thin pointers referencing only `jobshift`, never raw `pueue`.
4. **Migration & re-adoption plan on Omarchy:**
   - Build and test `jobshift` in its own public-ready Git repo first.
   - Keep backwards-compatible shims (`pueue-submit`, `batch-mode`, `gpu-run`) during migration so existing PG OCR scripts and systemd units never break.
   - Cut over chezmoi dotfiles, `AGENTS.md`, and skills once verified live on Omarchy.

---

## 6. Suggested First Actions for the New Chat

1. Run prior-art research (web + GitHub + Reddit/HN) to confirm what exists and sharpen JobShift's positioning and scope.
2. Read the existing Omarchy scripts (`batch-governor`, `pueue-submit`, `game-guard`, `gpu-run`, `batch-run`, `prio-run`) and `~/.agents/research/omarchy-gpu/README.md` (on Mac) to catalog every hard-won edge case (e.g., keeping `pueued` outside `batch.slice` so memory throttling cannot hang the daemon; GPU OOM driver hangs on overlapping VRAM jobs; `Paused` vs `Stashed` memory behavior).
3. Propose 2–3 concrete architecture options (thin wrapper over `pueue` vs. standalone Rust/Python tool) with trade-offs and wait for Silouan's pick before scaffolding the repo.
4. Create/link an It's a Plan issue (under `DEVFLOW` or a new `JobShift` project once scoped) before implementation begins.
