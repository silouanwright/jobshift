# JobShift — Source Ledger

**Lane:** JobShift prior-art research & Omarchy stack audit
**Date:** 2026-12-12
**Scope Fence:**
- Allowed roots: `/home/silouan/.agents/research/jobshift/`, `/home/silouan/.local/share/chezmoi/`, `/home/silouan/.agents/skills/omarchy-jobs/`, It's a Plan (`DEVFLOW-58`, `OMARCHY-15`, `OMARCHY-5`), public web/GitHub prior art
- Forbidden roots: unrelated research corpora under `/home/silouan/.agents/research/`

| # | Title | Location / URL | Tier | Relevance |
|---|---|---|---|---|
| 1 | Pueue (`Nukesor/pueue`) & `pueue_lib` | https://github.com/Nukesor/pueue | Tier 1 | Mature Rust CLI job queue daemon (v4.0.4 locally); current Omarchy backend; lacks desktop/idle/PSI/GPU/game awareness |
| 2 | gflow / `runqd` (`AndPuQing/gflow`) | https://github.com/AndPuQing/gflow, https://runqd.com | Tier 1 | Closest modern Rust single-node GPU scheduler (Slurm-like, tmux, VRAM limits, MCP server); lab-server/NVIDIA focused, no desktop idle/gaming/cgroup-PSI eviction |
| 3 | Task Spooler GPU fork (`justanhduc/task-spooler`) | https://github.com/justanhduc/task-spooler | Tier 1 | POSIX spooler with NVML VRAM threshold; NVIDIA-only, no desktop/idle/cgroup/priority-lane orchestration |
| 4 | `ceruleane/gpusched` & `ExpectationMax/simple_gpu_scheduler` | https://github.com/ceruleane/gpusched | Tier 2 | Lightweight single-node NVIDIA VRAM-aware / stdin GPU schedulers; no desktop or memory-eviction layer |
| 5 | `leahneukirchen/nq` | https://github.com/leahneukirchen/nq | Tier 1 | Minimal flock-based queue; no concurrency limits, priorities, or resource management |
| 6 | `perk11/runwhenidle` | https://github.com/perk11/runwhenidle | Tier 2 | Single-command SIGSTOP/SIGCONT on desktop idle; no queue, no memory/VRAM eviction (SIGSTOP retains RAM/VRAM) |
| 7 | Feral GameMode (`FeralInteractive/gamemode`) | https://github.com/FeralInteractive/gamemode | Tier 1 | Opt-in per-game performance daemon (`gamemoderun`) + hooks; no built-in queue/container state machine across reboots |
| 8 | `pop-os/system76-scheduler`, `ananicy-cpp`, `uresourced` | https://github.com/pop-os/system76-scheduler | Tier 1 | Dynamic CPU/nice/slice priority for foreground desktop apps; no batch queue, VRAM gate, or PSI job eviction |
| 9 | `systemd-oomd`, `earlyoom`, `nohang` | https://www.freedesktop.org/software/systemd/man/latest/systemd-oomd.service.html | Tier 1 | Proactive/reactive OOM killers (PSI / RAM%); kill permanently, cannot stash/requeue batch tasks |
| 10 | Linux kernel `dmem` cgroup controller (6.14+) & `dmemcg-booster` | Linux kernel / Phoronix / GitHub | Tier 1–2 | Kernel-level VRAM limits (`dmem.max`, `dmem.current`) for Intel Xe & AMD `amdgpu`; optional future hard VRAM cap |
| 11 | Name availability check (`jobshift`) | GitHub, crates.io, PyPI, AUR search | Tier 2 | No collision in CLI/Rust/Python/Arch packages; only HR/labor sites (`jobshift.fyi`, `tryjobshift.com`) |
| 12 | Omarchy live scripts & configs (10 scripts + 7 systemd units + 3 configs) | `/home/silouan/.local/share/chezmoi/dot_local/bin/` & `dot_config/` | Tier 1 | Production source of truth documenting 14 hard-won invariants from Nov–Dec 2026 |
| 13 | It's a Plan `DEVFLOW-58`, `OMARCHY-15`, `OMARCHY-5` | It's a Plan MCP | Tier 1 | Historical design decisions, incident timelines (Nov 22, Nov 30, Dec 5–7), and verification evidence |
| 14 | `omarchy-jobs` skill | `/home/silouan/.agents/skills/omarchy-jobs/SKILL.md` | Tier 1 | Current agent operational rules, sizing tables, and doc drift evidence |
