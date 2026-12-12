# JobShift — Open Gaps & Decisions Needed

**Date:** 2026-12-12

## Decisions Needed from Silouan Before Scaffolding
1. **Architecture choice:** Option A (Rust CLI+unified daemon over `pueue` via `QueueBackend` trait — recommended), Option B (standalone Rust with native queue engine), or Option C (Python stdlib consolidation over `pueue`).
2. **Tracker location:** Create a new It's a Plan project (`JOBSHIFT`, matching "one project per codebase or product") or track initial scoping/build under `DEVFLOW`?
3. **Scope of v0.1 open-source release:**
   - Must-have portability in v0.1: pluggable idle detection (Hyprland + Sway + freedesktop DBus `ScreenSaver`/GNOME/KDE + headless), GPU providers (AMD ROCm sysfs + NVIDIA `nvidia-smi`/NVML + CPU-only), game detection (process regex + optional GameMode D-Bus listener), and optional JSON status hook (for Homepage tile).
   - Nice-to-have / v0.2: `jobshift mcp serve` (like `gflow`) vs CLI-first `--help` + `--json`? Kernel `dmem` cgroup hard VRAM caps (`dmem.max`)?

## Remaining Verification Gaps (for implementation phase)
- `~/.agents/research/omarchy-gpu/README.md` lives only on the Mac (not synced to Omarchy); `DEVFLOW-58` summarizes its conclusions, so check it only if we need the raw `amdgpu` crash logs or early `dmem` notes.
- Verify `pueue` v4 exact JSON schema stability across 4.0.x minor releases if Option A is chosen (or test against local `pueue 4.0.4`).
- Verify GNOME/KDE DBus idle interfaces (`org.freedesktop.ScreenSaver.GetSessionIdleTime` vs `org.gnome.Mutter.IdleMonitor`) when building pluggable idle providers.
- Verify how `game-guard`'s legacy `jobs` (non-queued SIGSTOP) and `stop_containers`/`stop_services` should be modeled as optional config sections in JobShift so Omarchy migration is seamless without cluttering default open-source configs.
