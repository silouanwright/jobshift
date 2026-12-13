<div align="center">
  <br />
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="assets/logo-light.svg" />
    <img alt="JobShift" src="assets/logo-dark.svg" height="64" />
  </picture>
  <br /><br />
  <p>
    <strong>Desktop-aware Linux job orchestration over <code>pueue</code> and <code>systemd</code> user slices.</strong>
  </p>
  <p>
    Run heavy batch workloads on the same Linux machine you code, browse, and game on — without desktop lag, swap freezes, or GPU crashes.
  </p>
  <p>
    <a href="#why-jobshift">Why JobShift</a> ·
    <a href="#how-it-works">How It Works</a> ·
    <a href="#quick-start">Quick Start</a> ·
    <a href="#everyday-usage">Usage</a> ·
    <a href="#homepage-dashboard-integration">Homepage</a> ·
    <a href="#configuration">Configuration</a> ·
    <a href="#comparison">Comparison</a>
  </p>
  <p>
    <img alt="Rust" src="https://img.shields.io/badge/Rust-2024-101115?style=flat-square&logo=rust&logoColor=f0f3f8" />
    <img alt="Platform: Linux + systemd" src="https://img.shields.io/badge/Linux-systemd%20%2B%20cgroups%20v2-101115?style=flat-square&logo=linux&logoColor=f0f3f8" />
    <img alt="CLI: usage-rs" src="https://img.shields.io/badge/CLI-usage--rs%20(KDL)-101115?style=flat-square&color=d09f4b&labelColor=101115" />
    <img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-101115?style=flat-square&labelColor=101115" />
  </p>
</div>

---

## Why JobShift

A single Linux workstation with a fast CPU and a 16–24 GB GPU can chew through hours of OCR, local LLM/TTS runs, video encodes, and builds. Running those workloads on your daily desktop breaks down in five predictable ways:

1. **Interactive lag:** Background batch jobs crowd out your editor, browser, and short test suites you are actively waiting on.
2. **Swap death spirals:** Pausing jobs with `SIGSTOP` stops CPU usage, but **stopped processes keep all of their RAM**. Once memory runs tight, the desktop stalls or locks up.
3. **GPU VRAM crashes:** Running two GPU jobs at once — or leaving a GPU container up while launching a game — exhausts VRAM and can wedge the driver instead of failing cleanly.
4. **Games fighting batch jobs:** Manual pause scripts are easy to forget, while naive process regexes false-trigger on persistent launchers like Battle.net or Steam.
5. **Queue confusion for AI agents:** When coding agents see a long stock `pueue` queue, they either queue interactive work behind 80 backfill jobs or bypass the queue altogether.

**JobShift** sits cleanly on top of [`pueue`](https://github.com/Nukesor/pueue) and Linux `systemd` user slices (`cgroups v2`). It replaces ad-hoc shell wrappers and separate daemons with **one Rust binary (`jobshift`)**, **one background daemon (`jobshiftd`)**, and **one `config.toml`**.

---

## How It Works

Every 5 seconds, `jobshiftd` checks the state of your machine and applies the most restrictive mode that matches. Scaling **down** is immediate; scaling **up** waits for a settle window (`30s` by default) so back-to-back tasks do not thrash.

| Mode | Trigger | Background `cpu` slots | `batch.slice` `MemoryHigh` | Behavior |
|---|---|---:|---:|---|
| **`game`** | Active game detected | `0` | unchanged | Kills & requeues `gpu`/`cpu` tasks, stops GPU containers, lowers `prio.slice` CPU weight to `20`. Resumes `30s` after the game exits. |
| **`priority`** | Any `--priority` job queued or running | `2` | `8G` | Priority jobs launch straight into `prio.slice` (`CPUWeight=100`, `MemoryHigh=16G`). Priority GPU jobs preempt background GPU jobs. |
| **`active`** | Recent desktop input (or `mode low`) | `4` | `10G` | Keeps the desktop responsive while still making steady background progress. |
| **`idle`** | No input for `5m` (or `mode full`) | `8` → `12` | `18G` | Grows slots automatically while RAM stays available and `batch.slice` is not stalling. |

```mermaid
flowchart LR
    Submit["jobshift submit"] --> Pueued["pueued (outside batch.slice)"]
    Pueued --> Dispatch["jobshift exec --dispatch"]
    Dispatch -- "default / background" --> Batch["batch.slice (CPUWeight=idle)"]
    Dispatch -- "--priority" --> Prio["prio.slice (CPUWeight=100, MemoryHigh=16G)"]

    subgraph Daemon["jobshiftd (5s control loop)"]
        Signals["Idle (Hyprland / D-Bus / hypridle)<br/>Games (Steam / umu / Gamescope / GameMode)<br/>Memory (MemAvailable + PSI)"]
        Gov["Governor & Game Preemption"]
        Signals --> Gov
    end

    Gov -- "pause / evict / requeue / parallel" --> Pueued
    Gov -- "MemoryHigh & CPUWeight" --> Batch
    Gov -- "CPUWeight" --> Prio
```

---

## Key Capabilities

### Two-Tier Memory Defense (Pause, Then Evict)
Excess background tasks are paused with `SIGSTOP` (newest first) and resumed (oldest first) so no work is lost. Because `SIGSTOP` does not release RAM, `jobshiftd` also watches `MemAvailable` and kernel PSI (`/proc/pressure/memory` `full avg10`). When memory runs short (`< 2 GB` free, `< 6 GB` during a priority job, or `> 25%` machine memory stall), it lowers group limits **before** killing tasks (paused first, then newest running every `20s` down to a floor of 1), restarts them in place as `Stashed`, and re-enqueues them oldest-first once memory recovers.

### GPU VRAM Gating, Multi-GPU & Kernel `dmem` (AMD ROCm + NVIDIA)
GPU jobs serialize in a single-slot `gpu` group. Passing `--vram 6G` checks live free VRAM (via AMD DRM `sysfs` auto-detecting the largest discrete card, or NVIDIA `nvidia-smi`) against `need + desktop_reserve` (`1536M` default) and sets `PYTORCH_ALLOC_CONF=per_process_memory_fraction:...,expandable_segments:True` so an oversized job raises a clean OOM error instead of hanging the GPU driver. On Linux 6.14+ kernels with the `dmem` cgroup delegated, JobShift also writes `dmem.max` for the active scope to hard-cap non-PyTorch GPU tools (`llama.cpp`, `ffmpeg`, Blender). Pass `--gpu auto|0|1` on multi-GPU boxes to target the card with the most free VRAM (`ROCR_VISIBLE_DEVICES`/`HIP_VISIBLE_DEVICES` or `CUDA_VISIBLE_DEVICES`), and `--container NAME` to coordinate Docker container start/stop through a `flock` guard.

### Thermal & Battery Guardrails
JobShift reads `/sys/class/hwmon` (CPU and GPU temperatures) and `/sys/class/power_supply` (AC vs. battery). Background slots throttle down automatically if CPU/GPU temperatures exceed `thermal.throttle_above_c` (`88°C` default, with hysteresis below `80°C`) or when a laptop switches to battery power (`battery_slots = 1`).

### Automatic Multi-Game Preemption
Built-in presets detect real games without triggering on launchers:
- **`steam`**: matches `reaper SteamLaunch AppId=<id>` (catches native and Proton Steam games; ignores the Steam client).
- **`umu`**: catches Heroic and Lutris games launched through `umu-run`.
- **`gamescope`**: detects active Gamescope sessions.
- **`gamemode`**: listens to Feral GameMode D-Bus (`ClientCount > 0`).
- **`emulators`** *(opt-in)*: matches common emulators (`dolphin-emu`, `rpcs3`, `pcsx2`, `ryujinx`, `retroarch`, and others).

An `ignore_games` list (defaulting to `Battle.net`, `EpicGamesLauncher.exe`, `EADesktop.exe`, and `UbisoftConnect.exe`) always overrides presets, and custom patterns can be added in `config.toml` or via `JOBSHIFT_EXTRA_GAMES`.

### Built for Humans and AI Agents
- **Authoritative CLI help:** `jobshift submit --help` embeds the background-vs-`--priority` lane decision table directly in the binary so agent instructions stay thin and never drift.
- **Complete daily CLI:** `list`, `log [-f]`, `cancel`, `retry`, `watch`, `doctor`, and `completions` cover the entire workflow without dropping down to raw `pueue` commands.
- **Contextual live hints:** `jobshift status` (and `jobshift status --json`) reports current mode, memory/PSI pressure, temperature/power state, lane utilization, and live hints when priority slots are free.
- **Built-in MCP server:** `jobshift mcp serve` exposes `jobshift_status`, `jobshift_list`, `jobshift_submit`, `jobshift_log`, `jobshift_cancel`, `jobshift_retry`, and `jobshift_mode` over stdio JSON-RPC 2.0 for Claude Code, Codex, and Antigravity.
- **Native KDL CLI specification:** Powered by [`usage-rs`](https://usage.jdx.dev/), `jobshift spec` prints the full `.usage.kdl` spec with `effect=read|write|destructive` annotations for every command.

### Hard-Won Operational Safeguards
JobShift was distilled from months of running continuous OCR, TTS, and build queues on a daily-driver Linux workstation:
- **`pueued` stays outside `batch.slice`** (with `MemoryMin=64M`) so background memory ceilings can never throttle the queue daemon itself; if the backend ever stops answering, `jobshiftd` automatically lifts `batch.slice` `MemoryHigh` to the idle ceiling.
- **Priority tasks spawn directly into `prio.slice`** from outside `batch.slice` (with unique systemd scope unit names), avoiding kernel memory-throttle deadlocks under heavy swap.
- **Reboot-safe recovery:** `jobshiftd` tracks `/proc/sys/kernel/random/boot_id` so held containers and queue groups persist across reboots while stale PIDs clear, checks `systemctl is-system-running == stopping` so shutdown never falsely resumes held jobs, and runs `jobshift recover` at startup to requeue shutdown-killed tasks and resume auto-paused groups.

---

## Comparison

| Tool | Job Queue | Priority Lane | Idle Scaling | Memory Evict & Requeue | GPU VRAM Gate (AMD + NV) | Auto Game Pause | Reboot Recovery |
|---|---|---|---|---|---|---|---|
| **JobShift** | Yes (via `pueue`) | **Yes (`prio.slice`)** | **Yes (pluggable)** | **Yes (PSI + RAM)** | **Yes (ROCm + NV)** | **Yes (presets + D-Bus)** | **Yes** |
| **Pueue** | Yes | Manual groups | No | No | No | No | No (pauses groups) |
| **gflow / runqd** | Yes | Queue ordering | No | No | NVIDIA-centric | No | Partial (`tmux`) |
| **task-spooler-gpu** | Basic | No | No | No | NVIDIA only | No | No |
| **systemd-oomd / earlyoom** | No | No | No | Kills permanently | No | No | N/A |
| **Feral GameMode** | No | No | No | No | No | Opt-in wrapper | No |

---

## Quick Start

### Prerequisites
- Linux with a `systemd` user manager (`cgroups v2` + PSI enabled)
- [`pueue`](https://github.com/Nukesor/pueue) v4 (`pueued` user service running)
- Rust toolchain (`cargo`) to build from source

### Install & Enable

```bash
# 1. Build and install the binary
cargo build --release
install -m 0755 target/release/jobshift ~/.local/bin/jobshift

# 2. Generate default config at ~/.config/jobshift/config.toml
jobshift config init

# 3. Install systemd slices (batch.slice, prio.slice), pueued drop-in, and enable jobshiftd
jobshift service install --binary "$HOME/.local/bin/jobshift" --enable
```

Add the printed `shell_command` block to `~/.config/pueue/pueue.yml` under `daemon:` so `pueued` spawns every task through JobShift's slice dispatcher, then restart `pueued` when no critical jobs are running:

```yaml
daemon:
  shell_command:
    - /home/<user>/.local/bin/jobshift
    - exec
    - --dispatch
    - "{{ pueue_command_string }}"
```

> **Note on resumable jobs:** Background and GPU jobs should skip completed outputs and write atomically to disk, since games, PSI memory eviction, or priority GPU preemption may kill and requeue them cleanly.

---

## Everyday Usage

```bash
# Background batch work (deduplicated by stable label)
jobshift submit cpu ocr-vol01 -- env OMP_NUM_THREADS=3 ./ocr.sh vol01

# Interactive priority work (~<= 1 hour: builds, test suites, single-book runs)
jobshift submit --priority cpu run-tests -- cargo test

# GPU work with VRAM reservation, multi-GPU selection, and managed Docker container
jobshift submit gpu tts-book --vram 11G --gpu auto --container tts-bakeoff -- ./record.sh

# Inspect live mode, active tasks, logs, or stream a live dashboard in your terminal
jobshift status
jobshift list
jobshift log 42 --follow
jobshift watch

# Retry, cancel, or reorder tasks
jobshift retry 42
jobshift cancel 43
jobshift priority 5 44 45

# Diagnostics, shell completions, KDL spec, and local MCP server
jobshift doctor
jobshift completions zsh
jobshift spec
jobshift mcp serve

# Temporarily override mode (defaults to 4h; games and priority jobs still win over `full`)
jobshift mode low 2h
jobshift mode full 4h
jobshift mode auto
```

Example `jobshift status` output on an active workstation:

```text
mode: active (input seen (hyprland))
background: 4 running of 4 slots, 1 paused, 12 queued
memory: batch 5.7 GB (ceiling 10G), 6.4 GB available, batch stalled 0.0%, machine stalled 1.2%
lanes: cpu 4/4 (12 queued) | prio 0/3 | gpu 0/1 (0 queued)
override: none (auto)
hint: priority lane has 3/3 slots free — use `jobshift submit --priority ...` for interactive work (<=1h) instead of waiting behind 12 queued background jobs
hint: 1 background tasks are Paused by the governor and resume automatically; do not manually start them
```

---

## Dashboard & Built-In HTML Status Page

JobShift ships both a **self-contained, zero-JS HTML status page** (light/dark, auto-refreshing, showing live governor mode, slot-pip capacity bars, priority preemption, SIGSTOP-paused vs. memory-evicted tasks, and 24h vs. historical failures) and flat JSON for the [`customapi` widget](https://gethomepage.dev/widgets/services/customapi/) in [Homepage (`gethomepage.dev`)](https://gethomepage.dev/):

1. Enable periodic HTML and/or JSON export in `~/.config/jobshift/config.toml` (pointed at a static path your web server or Homepage serves):

```toml
[status_hook]
interval_seconds = 30
format = "homepage"
export_json_path = "/srv/homepage/status/jobshift.json"
export_html_path = "/srv/homepage/status/jobs.html"
html_refresh_seconds = 30
```

2. Add a tile to Homepage's `services.yaml`:

```yaml
- JobShift:
    icon: mdi-layers-triple
    description: Desktop batch & GPU orchestrator
    widget:
      type: customapi
      url: http://localhost/status/jobshift.json
      refreshInterval: 30000
      mappings:
        - field: mode
          label: Mode
        - field: background
          label: CPU Jobs
        - field: vram
          label: VRAM
        - field: game
          label: Game
```

You can also render either output on demand with `jobshift status --format html` or `jobshift status --format homepage`.

---

## Configuration

Everything lives in `~/.config/jobshift/config.toml` (see [`examples/config.toml`](examples/config.toml) for the complete annotated file):

- **`[idle]`**: `provider = "auto"` (tries `hypridle`/`swayidle` via `jobshift signal idle|active`, Hyprland compositor polling, freedesktop/GNOME/KDE D-Bus idle time, or `headless`).
- **`[gpu]`**: `provider = "auto"` (`amd`, `nvidia`, or `none`), `desktop_reserve = "1536M"`, `use_dmem_cgroup = true`, optional `sysfs_device`.
- **`[thermal]` & `[power]`**: `throttle_above_c = 88.0`, `resume_below_c = 80.0`, `throttle_on_battery = true`, `battery_slots = 1`.
- **`[game]`**: `presets = ["gamemode", "steam", "gamescope", "umu"]`, custom `games = [...]`, launcher `ignore_games = [...]`, `stop_containers`, `stop_services`, and per-group `requeue` or `stop` actions.
- **`[slots]`, `[memory_high]`, `[memory]`, `[evict]`**: tune slot limits, `batch.slice` ceilings, and PSI/RAM eviction thresholds for your RAM and core count.
- **`[status_hook]`**: periodic self-contained HTML status page (`export_html_path`), JSON export (`format = "standard" | "homepage"`), or shell command for dashboards.

Legacy wrapper shims (`pueue-submit`, `batch-mode`, `gpu-run`, `pueue-priority`, `prio-run`, `batch-run`, `game-guard`) are included in [`shims/`](shims/) for drop-in migration of existing scripts. An Arch Linux AUR packaging template lives in [`packaging/PKGBUILD`](packaging/PKGBUILD).

---

## Architecture & Design Notes

- **Design invariants & prior-art rationale:** [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)

## Contributing

Issues and pull requests are welcome — especially testing, bug reports, and provider improvements for NVIDIA GPUs, GNOME/KDE/Sway/X11, laptops, and multi-GPU workstations. See [`CONTRIBUTING.md`](CONTRIBUTING.md) for local test commands and guidelines.

## License

Dual-licensed under either of:

- [MIT License](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)

at your option. Any contribution intentionally submitted for inclusion in JobShift shall be dual-licensed as above, without any additional terms or conditions.
