# JobShift — Research Findings & Edge-Case Catalog

**Date:** 2026-12-12
**Status:** Prior-art research and Omarchy audit complete; awaiting Silouan's architecture pick.

---

## 1. Prior-Art Matrix: Confirmed Ecosystem Gap

No existing open-source Linux tool combines desktop responsiveness, priority fast-lane throttling, PSI eviction-with-requeue, GPU VRAM gating/preemption, gaming awareness, and AI-agent ergonomics for a single workstation:

| Tool | Queue & Deps | Priority Fast Lane | Desktop Idle Scaling | PSI Evict & Requeue | GPU VRAM Gate (AMD + NV) | Auto Game Preempt | Reboot Recovery | AI-First CLI / MCP |
|---|---|---|---|---|---|---|---|---|
| **Pueue** (`Nukesor/pueue`) | Yes | Manual groups | No | No | No | No | No (pauses groups) | No |
| **gflow / runqd** (`AndPuQing/gflow`) | Yes | Priority ordering | No | No | NVIDIA-centric | No | Partial (tmux) | Yes (MCP) |
| **task-spooler-gpu** (`justanhduc`) | Basic | No | No | No | NVIDIA only (NVML) | No | No | No |
| **runwhenidle** (`perk11`) | No (1 cmd) | No | SIGSTOP only | No | No | No | No | No |
| **GameMode** (`FeralInteractive`) | No | No | No | No | No | Opt-in wrapper | No | No |
| **systemd-oomd / earlyoom / nohang** | No | No | No | Kills (no requeue) | No | No | No | No |
| **system76-scheduler / ananicy-cpp** | No | Nice/CFS only | Foreground window | No | No | Partial | N/A | No |
| **HTCondor / Slurm** | Cluster | Cluster | HTCondor (heavy) | Cluster | Cluster | No | Cluster | No |
| **JobShift (target)** | **Yes** | **Yes** | **Yes (pluggable)** | **Yes** | **Yes (ROCm + NV)** | **Yes (pluggable)** | **Yes** | **Yes** |

### Positioning, Fork Evaluation (`gflow`), & Naming Notes
- **`gflow` (`AndPuQing/gflow` / PyPI `runqd`, v0.4.21, MIT, active as of Dec 11, 2026)** was audited directly in source (`Cargo.toml`, `src/core/job/state.rs`, `src/core/gpu.rs`, `src/multicall/gflowd/executor.rs`, `src/multicall/gflowd/scheduler_runtime/{gpu,monitors,off_hours}.rs`). It is well-engineered (opt-in tmux-free `ProcessExecutor`, off-hours windows, quotas, reservations, webhooks, web UI, systemd unit installer, and `rmcp` MCP server with `queue_pressure`/`triage`), **but forking it is a poor fit for JobShift**:
  1. **No `Paused` (`SIGSTOP`/`SIGCONT`) state** in `JobState` (`Queued | Hold | Running | Finished | Failed | Cancelled | Timeout`) — dynamic slot throttling and PSI evict-to-stashed-and-requeue would require rewriting its core state machine and scheduler.
  2. **No cgroups v2 / `systemd` slice placement or PSI memory loop** (`ProcessExecutor` uses `setsid()`, not `batch.slice`/`prio.slice`, and has no `MemoryHigh` or `/proc/pressure/memory` eviction).
  3. **NVML-hardwired GPU layer** (`self.nvml` in `scheduler_runtime/gpu.rs`): no AMD ROCm/sysfs VRAM support, no `PYTORCH_ALLOC_CONF` cap, no container lifecycle handoff, and no priority/game GPU preemption.
  4. **Heavy lab-server surface to carry:** 9 Slurm-style binaries (`gbatch`, `gqueue`, `gctl`, `ginfo`, `gjob`, `gcancel`, `gstats`, `gflow`, `gflowd`), `axum` HTTP/TLS server, web UI, email notifications, reservations, parameter sweeps, and `tmux` dependency.
  - **Takeaway:** Do **not** fork `gflow`. Keep `pueue` as the queue backend (it already has `Paused`/`Stashed`/groups/logs without lab-server bloat) and borrow `gflow`'s best UX ideas (`jobshift service install`, MCP `queue_pressure` tool design, PyPI/Cargo distribution).
- **`jobshift`** has **zero collision** on crates.io, PyPI, AUR, and GitHub developer tools (only unrelated labor-market sites `jobshift.fyi` and `tryjobshift.com`).

---

## 2. Hard-Won Edge Cases Catalog (from Omarchy Nov–Dec 2026)

Every invariant below was discovered through a real outage or regression in Silouan's live setup and must be preserved in JobShift:

1. **Daemon outside `batch.slice` (+ `MemoryMin=64M`):** Placing `pueued` inside `batch.slice` let background jobs' `MemoryHigh` throttle the daemon until every CLI call hung for hours (2026-11-30). Safeguard: if the queue backend fails to answer for N consecutive ticks, automatically raise `batch.slice` `MemoryHigh` to the idle ceiling.
2. **Spawn priority tasks directly into `prio.slice`:** Starting priority tasks in `batch.slice` and moving them via `systemd-run` hung in the kernel's memory throttle under heavy swap pressure (2026-12-06). Slice selection must happen *before* launching the child.
3. **Unique systemd scope unit names when nested:** `systemd-run --user --scope` defaults to naming scopes from the caller PID (`run-p<pid>-...`), failing with "Unit already loaded" when called from inside an existing scope (2026-12-05).
4. **Priority slice still needs a `MemoryHigh` guard (`16G`):** One oversized priority task (`credit-trace`, 22 GB RAM+swap on 2026-12-07) pushed editors into swap and slowed rebuilds from 3–8s to 11–25s. `MemoryHigh` throttles and reclaims without OOM-killing.
5. **SIGSTOP keeps RAM — two-tier pause + PSI eviction:** Seven paused Kraken jobs kept `batch.slice` above 8 GB with 26 GB in swap (2026-12-06). When `MemAvailable` drops below threshold (`2G`, or `6G` in priority mode) or `/proc/pressure/memory` `full avg10` exceeds `25%`, evict all paused background tasks first, then newest running task every `20s` down to floor=1. **Critical order:** lower slot limit *before* killing so the queue doesn't immediately backfill freed slots; hold evicted jobs as `Stashed` and re-enqueue oldest-first once memory recovers.
6. **SIGSTOP keeps VRAM — GPU preemption & gaming must kill+requeue:** Neither `SIGSTOP` nor `docker pause` frees GPU memory. Priority GPU jobs and game detection must kill running background GPU jobs (and `docker stop` GPU containers) and requeue/restart them afterwards. (Implies JobShift's core contract: background jobs should be checkpointed/resumable from disk.)
7. **Single-slot GPU gate + VRAM budgeting prevents `amdgpu` driver hangs:** Overlapping GPU jobs on RX 9070 XT (16 GB) triggered `drm/amd#5759` MES firmware hangs (2026-11-22). Serialize GPU jobs (1 slot), poll free VRAM against `need + desktop_reserve` (1.5 GB), and set `PYTORCH_ALLOC_CONF=per_process_memory_fraction:<frac>,expandable_segments:True`. Skip the wait check if the target container is already running (avoid double-counting its own VRAM). Future v2 enhancement: optional kernel `dmem` cgroup (`dmem.max`) where available (Linux 6.14+).
8. **Game detection false-positive guards:** Match only real game binaries, never launchers (`Battle.net.exe` stayed open and held GPU jobs for days in Nov 2026). Filter out shell/search/editor wrappers (`bash`, `ssh`, `rg`, `vim`, `grep`, etc.) so a terminal command mentioning a game never triggers game mode. Exclude processes descending from the queue daemon from raw PID `SIGSTOP` rules.
9. **Reboot & shutdown coordination:**
   - Track `/proc/sys/kernel/random/boot_id` so raw PID pauses clear on reboot while held containers/services/queue-groups persist.
   - On `ExecStopPost`, check `systemctl is-system-running == stopping` so system shutdown does *not* falsely resume held jobs.
   - At boot, recover tasks killed inside the shutdown/boot journal window (`prev_last - 5m` to `this_first + 10m`) and unpause groups `pueued` auto-paused on load, *excluding* tasks/groups held by game-guard (or when a game is already running).
10. **Container start race (`--may-start` + `flock`):** Jobs managing a shared GPU container acquire a file lock to verify no game is running and the container isn't held before starting it; stop the container cleanly on exit via signal trap.
11. **Pueue-specific accounting quirks (important for backend decision):**
    - Pueue counts `Paused` tasks against group `parallel_tasks`, so allowing a priority job inside a background group requires adding `prio_live + prio_queued + paused` to the group limit and lifting `batch.slice` `MemoryHigh`.
    - Changing a queued task's priority in stock `pueue` requires an `$EDITOR` shim (`pueue edit`).
    - `pueued` auto-pauses all groups with queued tasks on daemon restart.
12. **Hysteresis, crash resilience, and clean release:** Step-down is immediate; step-up waits `settle_seconds` (30s) to avoid thrashing between back-to-back priority jobs. One failed tick never crashes the daemon. Stopping the daemon runs `release` (unpauses/re-enqueues managed tasks and restores idle limits).
13. **SSH / non-graphical session environment:** Remote SSH shells often lack `XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS`; default both to `/run/user/<uid>` and `unix:path=/run/user/<uid>/bus`, and pin socket paths consistently.
14. **AI-agent clarity (2026-12-12 Theodoret incident):** Calling the stack "pueue" caused an agent to assume stock `pueue` semantics and bypass the queue when background slots were full. `jobshift submit --help` must embed the priority-vs-background decision table, and `jobshift status` must show live hints (e.g., `prio: 0/3 used — use --priority for interactive work <=1h`).

---

## 3. Architecture Options Summary

### Option A (Recommended): Rust single binary (`jobshift` + `jobshiftd`) over `pueue` via a `QueueBackend` trait
- **Shape:** One Rust CLI + one unified daemon (`jobshiftd` replacing `batch-governor`, `game-guard`, `pueue-requeue-after-boot`) + one TOML config (`~/.config/jobshift/config.toml`). Talks to `pueue` v4 via a clean `QueueBackend` trait (`PueueCliBackend` initially so it works with any distro-packaged `pueue` without `pueue_lib` crate-version lock-in).
- **Why recommended:** Fastest path to a polished, distributable open-source Rust tool; reuses `pueue`'s proven persistence/logs/dependencies while unifying all 10 scripts + 3 daemons and eliminating cross-daemon state races; clean plugin traits for Idle (Hyprland/Sway/DBus/X11/headless), GPU (AMDGPU/NVML/none), Game (process/Steam/GameMode DBus), and Status hooks; leaves a clean seam to add a native queue backend in v2 if desired.

### Option B: Standalone Rust binary (`jobshift` + `jobshiftd`) with built-in native queue engine
- **Shape:** Zero external queue dependency. Native Unix socket IPC, SQLite/JSON persistence, log capture/streaming, DAG deps, direct `systemd-run`/D-Bus scope spawning, governor, game-guard, GPU gate.
- **Trade-off:** Eliminates every `pueue` quirk (paused-slot math, boot group auto-pause, `$EDITOR` priority hack, wrapper indirection, `pueued` slice hazard), and gives first-class fields (`class`, `vram`, `container`, `evicted`, `progress`). However, 3–4× more initial code and maintenance risk (rebuilding `pueue` before shipping the differentiating layer).

### Option C: Stdlib-only Python package (`jobshift`) wrapping `pueue` + `systemd`
- **Shape:** Consolidates the existing ~1,600 lines of Python + 6 bash scripts into one typed Python 3.11+ package (`uv tool install` / `pipx` / AUR) with one daemon and one config.
- **Trade-off:** Fastest possible rewrite (days, not weeks) since most logic is already Python. Lower open-source appeal in the Linux/Arch desktop community compared to a static Rust binary, slower CLI/wrapper startup, and less natural fit if we later grow into native D-Bus/NVML/IPC or a native backend.
