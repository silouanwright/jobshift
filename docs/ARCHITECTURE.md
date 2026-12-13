# JobShift Architecture & Design Invariants

JobShift is built as a single Rust binary (`jobshift` + `jobshiftd`) layered on top of [`pueue`](https://github.com/Nukesor/pueue) and Linux `systemd` user slices (`cgroups v2`).

## Why Build Over `pueue` Instead of Forking a Lab Scheduler

During design, we audited `Nukesor/pueue`, `AndPuQing/gflow` (`runqd`), `justanhduc/task-spooler`, `nq`, `perk11/runwhenidle`, `systemd-oomd`/`earlyoom`/`nohang`, `system76-scheduler`/`ananicy-cpp`, and Feral `gamemode`:

- **`pueue`** already solves durable task persistence, logs, dependencies, groups, `Paused` (`SIGSTOP`), and `Stashed` states, and is packaged across major Linux distributions.
- **`gflow`** is a solid single-node lab scheduler, but targets headless NVIDIA servers (`nvml`), lacks a `Paused` state in its job state machine, and has no cgroups v2 slice placement, PSI eviction loop, or desktop/game awareness.
- **OOM daemons (`systemd-oomd`, `earlyoom`, `nohang`)** permanently kill offending processes; they cannot lower queue limits, stash tasks, and re-enqueue oldest-first once RAM recovers.

JobShift isolates `pueue` behind a `QueueBackend` trait (`PueueCliBackend` with concurrent stdout/stderr pipe draining for large JSON snapshots) so the governor, game preemption, GPU gate, and hardware providers remain cleanly testable without locking into internal `pueue_lib` protocol versions.

## Hard-Won Linux Desktop Invariants

Every invariant below addresses a real failure mode encountered running continuous CPU/GPU batch workloads on a daily-driver Linux desktop:

1. **Keep the queue daemon outside `batch.slice` (`MemoryMin=64M`):** Running `pueued` inside `batch.slice` allows background jobs' `MemoryHigh` ceiling to throttle the daemon itself until CLI calls hang. If the backend stops answering for `unresponsive_ticks`, `jobshiftd` automatically lifts `batch.slice` `MemoryHigh` to the idle ceiling.
2. **Spawn priority tasks directly into `prio.slice`:** Starting a priority task in `batch.slice` and moving it via `systemd-run` deadlocks under swap pressure. `jobshift exec --dispatch` selects the target slice before spawning.
3. **Unique transient systemd scope names:** Default PID-derived scope names collide ("Unit already loaded") when invoked from inside an existing scope; JobShift generates unique `--unit=jobshift-<pid>-<nanos>-<seq>` names.
4. **Protect the desktop from oversized priority jobs:** `prio.slice` carries its own `MemoryHigh` (`16G` default) so one heavy interactive job throttles and reclaims instead of pushing editors and compositors into swap.
5. **Two-tier RAM protection (`SIGSTOP` → PSI eviction):** `SIGSTOP` pauses CPU usage but keeps all resident memory allocated. Under low `MemAvailable` or high `/proc/pressure/memory` (`full avg10`), JobShift lowers group parallelism **before** killing tasks (paused first, then newest running down to floor 1), restarts evicted tasks as `Stashed`, and re-enqueues oldest-first once RAM recovers.
6. **Kill + requeue for GPU VRAM:** Neither `SIGSTOP` nor `docker pause` releases VRAM. Both game preemption and priority GPU jobs kill running background GPU jobs (and `docker stop` managed containers) and requeue them afterwards.
7. **Single-slot GPU gating + VRAM budgeting:** Overlapping GPU workloads can hang drivers instead of failing cleanly. JobShift serializes GPU tasks, checks `free >= need + desktop_reserve` (skipping the check if a managed container is already up), sets `PYTORCH_ALLOC_CONF`, and opportunistically applies Linux 6.14+ kernel `dmem.max` caps when delegated.
8. **False-positive-proof game detection:** Built-in presets (`steam`, `umu`, `gamescope`, `gamemode`, optional `emulators`) combine with an `ignore_games` launcher list and shell/editor wrapper filtering so persistent launchers (`Battle.net`, Steam client) and terminal commands never trigger game mode.
9. **Reboot & shutdown safety:** Held containers and queue groups persist across reboots with `/proc/sys/kernel/random/boot_id` (clearing stale PIDs). On stop, `jobshift release` checks `systemctl is-system-running == stopping` so shutdown never falsely resumes held jobs, and `jobshift recover` requeues shutdown-killed tasks and resumes auto-paused groups at boot without overriding active game holds.
10. **Container race guard (`flock`):** Jobs using `--container` acquire a shared file lock (`jobshift may-start`) so a job never starts a container while a game is running or holding it.
