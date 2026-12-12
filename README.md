<p>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="assets/logo-light.svg" />
    <img alt="JobShift" src="assets/logo-dark.svg" height="56" />
  </picture>
</p>

Desktop-aware Linux job orchestration over `pueue` and `systemd` user slices.

Throw heavy background workloads (OCR, local AI, TTS, video encodes, builds, test suites) at a single Linux desktop without lagging interactive work, crashing the GPU, or freezing under swap pressure.

## What JobShift Does

- **Two-lane scheduling:** Long `background` work runs in `batch.slice` (`CPUWeight=idle`) and scales automatically; short interactive `--priority` work launches directly in `prio.slice` (`CPUWeight=100`, capped by its own `MemoryHigh`) while throttling background slots.
- **Desktop-state scaling:** Picks the most restrictive active mode (`game` > `priority` > `active` > `idle`), stepping down immediately and stepping up after a settle window (`30s`). Pluggable idle detection supports `hypridle`/`swayidle` signals, freedesktop/GNOME/KDE D-Bus, Hyprland polling, and headless mode.
- **Two-tier RAM protection:** Pauses excess background jobs with `SIGSTOP` and tightens `batch.slice` `MemoryHigh`. When `MemAvailable` or kernel PSI (`/proc/pressure/memory`) crosses eviction thresholds, lowers group limits first, kills paused then newest running jobs, stashes them, and re-enqueues oldest-first once memory recovers.
- **GPU VRAM gating & preemption:** Single-slot GPU serialization, AMD DRM `sysfs` and NVIDIA `nvidia-smi` VRAM polling (`need + desktop_reserve`), PyTorch `PYTORCH_ALLOC_CONF` budgeting, rootless Docker container lifecycle coordination, and priority/game GPU kill-and-requeue.
- **Automatic game preemption:** Combines optional Feral GameMode D-Bus detection with configurable process matching (filtering out shells/editors/launchers), persisting holds across reboots via `boot_id`.
- **AI-first CLI:** `jobshift --help` and `jobshift submit --help` carry the authoritative lane decision table; `jobshift status` reports live free priority slots and supports `--json`.

## Quick Start

```bash
# Generate default config at ~/.config/jobshift/config.toml
jobshift config init

# Inspect rendered systemd user slices and units
jobshift service render

# Submit background work (resumable from disk)
jobshift submit cpu ocr-vol1 -- kraken -i page.png out.xml

# Submit interactive priority work (starts immediately in prio.slice)
jobshift submit --priority cpu run-tests -- cargo test

# Submit VRAM-budgeted GPU work
jobshift submit gpu tts-book --vram 11G --container tts-bakeoff -- ./record.sh

# Inspect live mode, memory/PSI pressure, and lane availability
jobshift status
jobshift status --json

# Temporarily override mode (defaults to 4h)
jobshift mode low 2h
jobshift mode full 4h
jobshift mode auto
```

## Status

v0.1 core implementation. See `docs/ai-research/20261212-prior-art/findings.md` for prior-art analysis and documented Linux/systemd/GPU invariants.
