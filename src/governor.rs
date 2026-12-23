use crate::backend::{GroupStatus, QueueBackend, QueueSnapshot, Task, TaskResult, TaskState};
use crate::config::{Config, StatePaths, read_json_or_default, size_to_gb, write_json_atomic};
use crate::error::Result;
use crate::game::{self, GameDetector, GameHoldState};
use crate::idle::IdleProvider;
use crate::system::{HardwareState, MemoryMetrics, SystemInterface};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Game = 0,
    Priority = 1,
    Active = 2,
    Idle = 3,
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Mode::Game => write!(f, "game"),
            Mode::Priority => write!(f, "priority"),
            Mode::Active => write!(f, "active"),
            Mode::Idle => write!(f, "idle"),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BootState {
    #[serde(default)]
    pub boot_id: String,
    #[serde(default)]
    pub last_alive_us: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GovernorState {
    #[serde(default)]
    pub paused: Vec<usize>,
    #[serde(default)]
    pub gpu_requeue: Vec<usize>,
    #[serde(default)]
    pub evicted: Vec<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModeOverride {
    pub mode: String,
    pub until: u64,
}

pub fn active_override(paths: &StatePaths, now_secs: u64) -> Option<ModeOverride> {
    let raw = std::fs::read_to_string(paths.override_file()).ok()?;
    let ov: ModeOverride = serde_json::from_str(&raw).ok()?;
    if matches!(ov.mode.as_str(), "low" | "full") && ov.until > now_secs {
        Some(ov)
    } else {
        None
    }
}

pub fn set_mode_override(paths: &StatePaths, mode: &str, until_secs: u64) -> Result<()> {
    write_json_atomic(
        &paths.override_file(),
        &ModeOverride {
            mode: mode.to_string(),
            until: until_secs,
        },
    )
}

pub fn clear_mode_override(paths: &StatePaths) -> Result<()> {
    match std::fs::remove_file(paths.override_file()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StatusReport {
    pub mode: String,
    pub reason: String,
    pub wanted: Option<String>,
    pub updated: u64,
    pub available_gb: f64,
    pub batch_gb: f64,
    pub batch_stalled: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_stalled: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slots: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued: Option<usize>,
    #[serde(default)]
    pub paused: Vec<usize>,
    #[serde(default)]
    pub evicted: Vec<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_high: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend_unresponsive: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_temp_c: Option<f64>,
    #[serde(default)]
    pub on_battery: bool,
}

pub struct Governor<B, S, I, D> {
    cfg: Config,
    paths: StatePaths,
    backend: B,
    sys: S,
    idle: I,
    game: D,
    mode: Option<Mode>,
    pending: Option<(Mode, u64)>,
    idle_extra: usize,
    shrink: usize,
    last_adjust: u64,
    last_evict: u64,
    last_game_seen: u64,
    last_boot_write: u64,
    unanswered: u32,
    applied: BTreeMap<(String, String), String>,
    state: GovernorState,
}

impl<B, S, I, D> Governor<B, S, I, D>
where
    B: QueueBackend,
    S: SystemInterface,
    I: IdleProvider,
    D: GameDetector,
{
    pub fn new(
        cfg: Config,
        paths: StatePaths,
        backend: B,
        sys: S,
        idle: I,
        game: D,
        now_secs: u64,
    ) -> Self {
        let state: GovernorState = read_json_or_default(&paths.governor_state());
        Self {
            cfg,
            paths,
            backend,
            sys,
            idle,
            game,
            mode: None,
            pending: None,
            idle_extra: 0,
            shrink: 0,
            last_adjust: 0,
            last_evict: 0,
            // Wait resume_after_seconds after startup/reboot before releasing persisted holds.
            last_game_seen: now_secs,
            last_boot_write: 0,
            unanswered: 0,
            applied: BTreeMap::new(),
            state,
        }
    }

    pub fn current_mode(&self) -> Option<Mode> {
        self.mode
    }

    pub fn state(&self) -> &GovernorState {
        &self.state
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    fn save_state(&self) {
        let _ = write_json_atomic(&self.paths.governor_state(), &self.state);
    }

    fn set_property(&mut self, unit: &str, prop: &str, value: &str) {
        let key = (unit.to_string(), prop.to_string());
        if self.applied.get(&key).map(String::as_str) == Some(value) {
            return;
        }
        match self.sys.set_unit_property(unit, prop, value) {
            Ok(()) => {
                self.applied.insert(key, value.to_string());
                eprintln!("jobshiftd: {unit} {prop}={value}");
            }
            Err(e) => {
                eprintln!("jobshiftd: cannot set {unit} {prop}={value}: {e}");
            }
        }
    }

    fn tick_game_guard(&mut self, now_secs: u64) -> Option<String> {
        if !self.cfg.game.enabled {
            return None;
        }
        let detected = self.game.detect_game();
        if let Some(ref game_name) = detected {
            if let Ok(newly_held) = game::hold_for_game(
                &self.cfg.game,
                &self.paths,
                &self.backend,
                &self.sys,
                &self.game,
            ) && !newly_held.is_empty()
            {
                let summary = newly_held.join(", ");
                eprintln!("jobshiftd: game detected ({game_name}); holding {summary}");
                if self.cfg.game.notify {
                    self.sys
                        .notify("JobShift Game Mode", &format!("Holding {summary}"));
                }
            }
            self.last_game_seen = now_secs;
            return detected;
        }

        let hold = GameHoldState::load(&self.paths, &self.sys.boot_id());
        if hold.is_active()
            && now_secs.saturating_sub(self.last_game_seen) >= self.cfg.game.resume_after_seconds
            && let Ok(resumed) = game::resume_after_game(&self.paths, &self.backend, &self.sys)
            && !resumed.is_empty()
        {
            eprintln!(
                "jobshiftd: no game for {}s; resumed {}",
                self.cfg.game.resume_after_seconds,
                resumed.join(", ")
            );
            if self.cfg.game.notify {
                self.sys
                    .notify("JobShift Game Mode", "Background jobs resumed");
            }
        }
        None
    }

    fn wanted_mode(&mut self, snap: &QueueSnapshot, now_secs: u64) -> (Mode, String) {
        let hold = GameHoldState::load(&self.paths, &self.sys.boot_id());
        if hold.holds_queue() {
            return (
                Mode::Game,
                "game preemption is holding the queue".to_string(),
            );
        }

        let prio_task = snap.tasks.iter().find(|t| {
            matches!(
                t.state,
                TaskState::Queued | TaskState::Running | TaskState::Paused
            ) && (self.cfg.groups.is_priority_group(&t.group)
                || ((t.group == self.cfg.groups.background || t.group == self.cfg.groups.gpu)
                    && t.priority >= self.cfg.groups.priority_level))
        });
        if let Some(t) = prio_task {
            let name = if t.label.is_empty() {
                t.id.to_string()
            } else {
                t.label.clone()
            };
            return (Mode::Priority, format!("priority job {name}"));
        }

        if let Some(ov) = active_override(&self.paths, now_secs) {
            let mode = if ov.mode == "low" {
                Mode::Active
            } else {
                Mode::Idle
            };
            let until = DateTime::<Utc>::from_timestamp(ov.until as i64, 0)
                .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
                .unwrap_or_else(|| ov.until.to_string());
            return (mode, format!("manual override: {} until {until}", ov.mode));
        }

        let obs = self.idle.observe(self.cfg.active_within_seconds, now_secs);
        if obs.active {
            (Mode::Active, format!("input seen ({})", obs.source))
        } else {
            (
                Mode::Idle,
                format!("no input for {}s ({})", obs.idle_seconds, obs.source),
            )
        }
    }

    fn settle(&mut self, wanted: Mode, now_secs: u64) -> Mode {
        match self.mode {
            None | Some(Mode::Game) => {
                self.pending = None;
                wanted
            }
            Some(curr) if wanted <= curr => {
                self.pending = None;
                wanted
            }
            Some(curr) => {
                let since = match self.pending {
                    Some((m, t)) if m == wanted => t,
                    _ => {
                        self.pending = Some((wanted, now_secs));
                        now_secs
                    }
                };
                if now_secs.saturating_sub(since) >= self.cfg.settle_seconds {
                    self.pending = None;
                    wanted
                } else {
                    curr
                }
            }
        }
    }

    fn base_slots(&self, mode: Mode) -> usize {
        match mode {
            Mode::Priority => self.cfg.slots.priority,
            Mode::Active => self.cfg.slots.active,
            Mode::Idle => self.cfg.slots.idle + self.idle_extra,
            Mode::Game => 0,
        }
    }

    fn adjust(
        &mut self,
        mode: Mode,
        running: usize,
        queued: usize,
        mem: MemoryMetrics,
        hw: HardwareState,
        now: u64,
    ) {
        if now.saturating_sub(self.last_adjust) < self.cfg.memory.adjust_every_seconds {
            return;
        }
        let before = (self.shrink, self.idle_extra);
        let stalled = mem.batch_pressure_avg60 > self.cfg.memory.shrink_above_pressure;
        let max_temp = hw.max_temp_c();
        let thermal_hot = self.cfg.thermal.enabled
            && (running > 0 || queued > 0)
            && max_temp.is_some_and(|t| t >= self.cfg.thermal.throttle_above_c);
        let thermal_cool = !self.cfg.thermal.enabled
            || max_temp.is_none_or(|t| t <= self.cfg.thermal.resume_below_c);
        let base_for_mode = match mode {
            Mode::Priority => self.cfg.slots.priority,
            Mode::Active => self.cfg.slots.active,
            Mode::Idle | Mode::Game => self.cfg.slots.idle,
        };

        if mem.available_gb < self.cfg.memory.shrink_below_available_gb || stalled || thermal_hot {
            if self.idle_extra > 0 {
                self.idle_extra -= 1;
            } else if base_for_mode.saturating_sub(self.shrink) > 1 {
                self.shrink += 1;
            }
        } else if thermal_cool
            && mem.available_gb > self.cfg.memory.grow_above_available_gb
            && mem.batch_pressure_avg60 < self.cfg.memory.shrink_above_pressure / 4.0
        {
            if self.shrink > 0 {
                self.shrink -= 1;
            } else if mode == Mode::Idle
                && queued > 0
                && running >= self.cfg.slots.idle + self.idle_extra
            {
                let per_job = mem.batch_current_gb / (running.max(1) as f64);
                let room = size_to_gb(&self.cfg.memory_high.idle) - mem.batch_current_gb;
                if self.cfg.slots.idle + self.idle_extra < self.cfg.slots.idle_max
                    && room > per_job + 1.0
                {
                    self.idle_extra += 1;
                }
            }
        }

        if (self.shrink, self.idle_extra) != before {
            self.last_adjust = now;
            eprintln!(
                "jobshiftd: memory available {:.1} GB, batch stalled {:.0}%, temp {:?}: shrink {}, idle_extra {}",
                mem.available_gb, mem.batch_pressure_avg60, max_temp, self.shrink, self.idle_extra
            );
        }
    }

    fn short_of_memory(&self, mode: Mode, mem: MemoryMetrics) -> Option<String> {
        let floor = if mode == Mode::Priority {
            self.cfg.evict.priority_below_available_gb
        } else {
            self.cfg.evict.below_available_gb
        };
        if mem.available_gb < floor || mem.system_pressure_avg10 > self.cfg.evict.above_pressure {
            Some(format!(
                "memory available {:.1} GB, machine stalled {:.0}%",
                mem.available_gb, mem.system_pressure_avg10
            ))
        } else {
            None
        }
    }

    fn evict(
        &mut self,
        snap: &QueueSnapshot,
        mode: Mode,
        base: usize,
        mem: MemoryMetrics,
        now: u64,
    ) -> bool {
        let group = &self.cfg.groups.background;
        let Some(info) = snap.groups.get(group) else {
            return false;
        };
        if info.status != GroupStatus::Running {
            return false;
        }
        let Some(why) = self.short_of_memory(mode, mem) else {
            return false;
        };

        let level = self.cfg.groups.priority_level;
        let mine: Vec<&Task> = snap
            .tasks
            .iter()
            .filter(|t| t.group == *group && t.priority < level)
            .collect();
        let paused: Vec<usize> = mine
            .iter()
            .filter(|t| t.state == TaskState::Paused)
            .map(|t| t.id)
            .collect();
        let mut running: Vec<&Task> = mine
            .iter()
            .copied()
            .filter(|t| t.state == TaskState::Running)
            .collect();
        running.sort_by(|a, b| b.start.cmp(&a.start));

        let ids: Vec<usize> = if !paused.is_empty() {
            paused
        } else if running.len() > 1
            && now.saturating_sub(self.last_evict) >= self.cfg.evict.every_seconds
        {
            vec![running[0].id]
        } else {
            Vec::new()
        };

        if ids.is_empty() {
            return false;
        }

        let left = running.iter().filter(|t| !ids.contains(&t.id)).count();
        self.shrink = self.shrink.max(base.saturating_sub(left.max(1)));

        // Lower parallel limit BEFORE killing so the queue does not immediately start replacements.
        let live = snap
            .tasks
            .iter()
            .filter(|t| {
                t.group == *group && matches!(t.state, TaskState::Running | TaskState::Paused)
            })
            .count();
        let new_limit = live.saturating_sub(ids.len()).max(1);
        let _ = self.backend.set_parallel(group, new_limit);

        if self.backend.kill_tasks(&ids).is_err() {
            return false;
        }
        self.last_evict = now;
        self.state.paused.retain(|id| !ids.contains(id));
        for &id in &ids {
            if !self.state.evicted.contains(&id) {
                self.state.evicted.push(id);
            }
        }
        self.save_state();
        eprintln!(
            "jobshiftd: {why}: evicted {ids:?}, stashed until memory recovers (shrink {})",
            self.shrink
        );
        true
    }

    fn requeue_evicted(&mut self, snap: &QueueSnapshot, room: usize) {
        let tasks: BTreeMap<usize, &Task> = snap.tasks.iter().map(|t| (t.id, t)).collect();
        let mut keep = Vec::new();
        let mut stashed = Vec::new();

        for &id in &self.state.evicted {
            let Some(t) = tasks.get(&id) else {
                continue;
            };
            match t.state {
                TaskState::Running | TaskState::Paused => keep.push(id),
                TaskState::Done if t.result == Some(TaskResult::Killed) => {
                    let _ = self.backend.restart_in_place(&[id], true);
                    keep.push(id);
                }
                TaskState::Stashed => stashed.push(id),
                _ => {}
            }
        }

        stashed.sort_unstable();
        let to_enqueue: Vec<usize> = stashed.iter().copied().take(room).collect();
        if !to_enqueue.is_empty() && self.backend.enqueue_tasks(&to_enqueue).is_ok() {
            eprintln!("jobshiftd: re-enqueued evicted tasks {to_enqueue:?}");
            stashed.retain(|id| !to_enqueue.contains(id));
        }
        keep.extend(stashed);
        if keep != self.state.evicted {
            self.state.evicted = keep;
            self.save_state();
        }
    }

    fn scale_group(&mut self, snap: &QueueSnapshot, target: usize) {
        let group = self.cfg.groups.background.clone();
        let Some(info) = snap.groups.get(&group) else {
            return;
        };
        if info.status != GroupStatus::Running {
            return;
        }
        let level = self.cfg.groups.priority_level;
        let mine: Vec<&Task> = snap
            .tasks
            .iter()
            .filter(|t| {
                t.group == group && t.priority < level && !self.state.evicted.contains(&t.id)
            })
            .collect();
        let prio: Vec<&Task> = snap
            .tasks
            .iter()
            .filter(|t| t.group == group && t.priority >= level)
            .collect();
        let prio_live = prio
            .iter()
            .filter(|t| matches!(t.state, TaskState::Running | TaskState::Paused))
            .count();
        let prio_queued = prio.iter().filter(|t| t.state == TaskState::Queued).count();

        let mut running: Vec<&Task> = mine
            .iter()
            .copied()
            .filter(|t| t.state == TaskState::Running)
            .collect();
        running.sort_by(|a, b| a.start.cmp(&b.start));

        let paused_ids: HashSet<usize> = mine
            .iter()
            .filter(|t| t.state == TaskState::Paused)
            .map(|t| t.id)
            .collect();
        let held: Vec<usize> = self
            .state
            .paused
            .iter()
            .copied()
            .filter(|id| paused_ids.contains(id))
            .collect();
        if held != self.state.paused {
            self.state.paused = held.clone();
            self.save_state();
        }

        if running.len() > target {
            let ids: Vec<usize> = running[target..].iter().map(|t| t.id).collect();
            if self.backend.pause_tasks(&ids).is_ok() {
                self.state.paused.extend(&ids);
                self.save_state();
                eprintln!(
                    "jobshiftd: paused {ids:?} ({} running, {target} slots)",
                    running.len()
                );
            }
        } else if running.len() < target && !held.is_empty() {
            let ids: Vec<usize> = held.iter().copied().take(target - running.len()).collect();
            if self.backend.start_tasks(&ids).is_ok() {
                self.state.paused.retain(|id| !ids.contains(id));
                self.save_state();
                eprintln!("jobshiftd: resumed {ids:?} ({target} slots)");
            }
        }

        // pueue counts paused tasks against parallel_tasks; keep room for priority tasks inside this group.
        let limit = target
            + prio_live
            + prio_queued
            + if prio_queued > 0 {
                self.state.paused.len()
            } else {
                0
            };
        if info.parallel_tasks != limit {
            let _ = self.backend.set_parallel(&group, limit);
        }
    }

    fn gpu_preempt(&mut self, snap: &QueueSnapshot) {
        let gpu_group = &self.cfg.groups.gpu;
        let gpu_tasks: Vec<&Task> = snap
            .tasks
            .iter()
            .filter(|t| t.group == *gpu_group)
            .collect();
        let done: HashSet<usize> = gpu_tasks
            .iter()
            .filter(|t| t.state == TaskState::Done)
            .map(|t| t.id)
            .collect();

        let ready_to_requeue: Vec<usize> = self
            .state
            .gpu_requeue
            .iter()
            .copied()
            .filter(|id| done.contains(id))
            .collect();
        for id in ready_to_requeue {
            if self.backend.restart_in_place(&[id], false).is_ok() {
                self.state.gpu_requeue.retain(|x| *x != id);
                self.save_state();
                eprintln!("jobshiftd: re-queued preempted GPU task {id}");
            }
        }

        let known: HashSet<usize> = gpu_tasks.iter().map(|t| t.id).collect();
        if self.state.gpu_requeue.iter().any(|id| !known.contains(id)) {
            self.state.gpu_requeue.retain(|id| known.contains(id));
            self.save_state();
        }

        if snap
            .groups
            .get(gpu_group)
            .is_none_or(|g| g.status != GroupStatus::Running)
        {
            return;
        }

        let active: HashSet<usize> = snap
            .tasks
            .iter()
            .filter(|t| t.state != TaskState::Done)
            .map(|t| t.id)
            .collect();
        let level = self.cfg.groups.priority_level;
        let waiting_prio = gpu_tasks.iter().find(|t| {
            t.state == TaskState::Queued
                && t.priority >= level
                && !t.deps.iter().any(|d| active.contains(d))
        });
        let running: Vec<&Task> = gpu_tasks
            .iter()
            .copied()
            .filter(|t| matches!(t.state, TaskState::Running | TaskState::Paused))
            .collect();

        if let Some(prio) = waiting_prio
            && !running.is_empty()
            && running.iter().all(|t| t.priority < level)
        {
            let ids: Vec<usize> = running.iter().map(|t| t.id).collect();
            if self.backend.kill_tasks(&ids).is_ok() {
                self.state.gpu_requeue.extend(&ids);
                self.save_state();
                eprintln!(
                    "jobshiftd: killed background GPU tasks {ids:?} for priority task {}; will requeue",
                    prio.id
                );
            }
        }
    }

    fn handle_unresponsive(&mut self, now_secs: u64) -> StatusReport {
        self.unanswered += 1;
        let mem = self.sys.memory_metrics(&self.cfg.slices.batch);
        let mut reason = format!("queue backend not answering ({} tries)", self.unanswered);
        if self.unanswered >= self.cfg.unresponsive_ticks {
            let ceiling = self.cfg.memory_high.idle.clone();
            let batch_slice = self.cfg.slices.batch.clone();
            self.set_property(&batch_slice, "MemoryHigh", &ceiling);
            reason.push_str(&format!("; batch ceiling raised to {ceiling}"));
        }
        let report = StatusReport {
            mode: self
                .mode
                .map(|m| m.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            reason,
            wanted: None,
            updated: now_secs,
            available_gb: round1(mem.available_gb),
            batch_gb: round1(mem.batch_current_gb),
            batch_stalled: round1(mem.batch_pressure_avg60),
            machine_stalled: None,
            slots: None,
            running: None,
            queued: None,
            paused: Vec::new(),
            evicted: Vec::new(),
            memory_high: None,
            backend_unresponsive: Some(self.unanswered),
            max_temp_c: None,
            on_battery: false,
        };
        let _ = write_json_atomic(&self.paths.status(), &report);
        report
    }

    pub fn tick(&mut self, now_secs: u64) -> StatusReport {
        if self.last_boot_write == 0 || now_secs.saturating_sub(self.last_boot_write) >= 30 {
            let boot_state = BootState {
                boot_id: self.sys.boot_id(),
                last_alive_us: (now_secs as i64) * 1_000_000,
            };
            let _ = write_json_atomic(&self.paths.boot_state(), &boot_state);
            self.last_boot_write = now_secs;
        }
        let _ = self.tick_game_guard(now_secs);

        let Ok(mut snap) = self.backend.snapshot() else {
            return self.handle_unresponsive(now_secs);
        };
        if self.unanswered > 0 {
            eprintln!(
                "jobshiftd: queue backend answered again after {} tries",
                self.unanswered
            );
            self.unanswered = 0;
        }

        let (wanted, reason) = self.wanted_mode(&snap, now_secs);
        let mode = self.settle(wanted, now_secs);
        if Some(mode) != self.mode {
            eprintln!("jobshiftd: mode {:?} -> {mode}: {reason}", self.mode);
            self.mode = Some(mode);
            if mode != Mode::Idle {
                self.idle_extra = 0;
            }
        }

        let prio_slice = self.cfg.slices.priority.clone();
        let weight = if mode == Mode::Game {
            self.cfg.prio_cpu_weight.game
        } else {
            self.cfg.prio_cpu_weight.normal
        };
        self.set_property(&prio_slice, "CPUWeight", &weight.to_string());

        let mem = self.sys.memory_metrics(&self.cfg.slices.batch);
        let hw = self.sys.hardware_state();
        let mut report = StatusReport {
            mode: mode.to_string(),
            reason,
            wanted: Some(wanted.to_string()),
            updated: now_secs,
            available_gb: round1(mem.available_gb),
            batch_gb: round1(mem.batch_current_gb),
            batch_stalled: round1(mem.batch_pressure_avg60),
            machine_stalled: None,
            slots: None,
            running: None,
            queued: None,
            paused: Vec::new(),
            evicted: Vec::new(),
            memory_high: None,
            backend_unresponsive: None,
            max_temp_c: hw.max_temp_c().map(round1),
            on_battery: hw.on_battery,
        };

        if mode != Mode::Game {
            let (mut running, mut queued) = count_bg(&snap, &self.cfg);
            self.adjust(mode, running, queued, mem, hw, now_secs);
            let base = self.base_slots(mode);

            if self.evict(&snap, mode, base, mem, now_secs) {
                if let Ok(fresh) = self.backend.snapshot() {
                    snap = fresh;
                    (running, queued) = count_bg(&snap, &self.cfg);
                } else {
                    return report;
                }
            }

            let mut target = base.saturating_sub(self.shrink).max(1);
            if self.cfg.power.throttle_on_battery && hw.on_battery {
                target = target.min(self.cfg.power.battery_slots.max(1));
            }
            let room = if self.short_of_memory(mode, mem).is_some() {
                0
            } else {
                target.saturating_sub(running + self.state.paused.len())
            };
            self.requeue_evicted(&snap, room);

            // If a priority task sits directly inside the background group, lift batch.slice ceiling.
            let prio_inside_bg = snap.tasks.iter().any(|t| {
                t.group == self.cfg.groups.background
                    && t.priority >= self.cfg.groups.priority_level
                    && matches!(
                        t.state,
                        TaskState::Queued | TaskState::Running | TaskState::Paused
                    )
            });
            let memory_high = if prio_inside_bg {
                self.cfg.memory_high.idle.clone()
            } else {
                match mode {
                    Mode::Priority => self.cfg.memory_high.priority.clone(),
                    Mode::Active => self.cfg.memory_high.active.clone(),
                    Mode::Idle | Mode::Game => self.cfg.memory_high.idle.clone(),
                }
            };
            let batch_slice = self.cfg.slices.batch.clone();
            self.set_property(&batch_slice, "MemoryHigh", &memory_high);
            self.scale_group(&snap, target);
            self.gpu_preempt(&snap);

            report.slots = Some(target);
            report.running = Some(running.min(target));
            report.queued = Some(queued);
            report.paused = self.state.paused.clone();
            report.evicted = self.state.evicted.clone();
            report.memory_high = Some(memory_high);
            report.machine_stalled = Some(round1(mem.system_pressure_avg10));
        }

        let _ = write_json_atomic(&self.paths.status(), &report);
        report
    }

    pub fn release(&mut self) {
        if !self.state.paused.is_empty() {
            let _ = self.backend.start_tasks(&self.state.paused);
            self.state.paused.clear();
        }
        if let Ok(snap) = self.backend.snapshot() {
            self.requeue_evicted(&snap, 0);
            if !self.state.evicted.is_empty() {
                let _ = self.backend.enqueue_tasks(&self.state.evicted);
                self.state.evicted.clear();
            }
        }
        self.save_state();

        let hold = GameHoldState::load(&self.paths, &self.sys.boot_id());
        if !hold.holds_queue() {
            let _ = self
                .backend
                .set_parallel(&self.cfg.groups.background, self.cfg.slots.idle);
        }
        let _ = self.sys.set_unit_property(
            &self.cfg.slices.batch,
            "MemoryHigh",
            &self.cfg.memory_high.idle,
        );
        let _ = self.sys.set_unit_property(
            &self.cfg.slices.priority,
            "CPUWeight",
            &self.cfg.prio_cpu_weight.normal.to_string(),
        );

        // Preserve game holds across shutdown/reboot; only release on intentional service stop.
        if !self.sys.is_system_stopping() {
            let _ = game::resume_after_game(&self.paths, &self.backend, &self.sys);
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryOutcome {
    pub requeued_tasks: Vec<usize>,
    pub skipped_game_tasks: Vec<usize>,
    pub resumed_groups: Vec<String>,
    pub skipped_game_groups: Vec<String>,
}

pub fn recover_after_boot<B: QueueBackend, S: SystemInterface, D: GameDetector>(
    paths: &StatePaths,
    backend: &B,
    sys: &S,
    detector: &D,
    dry_run: bool,
) -> Result<RecoveryOutcome> {
    let snap = backend.snapshot()?;
    let hold = GameHoldState::load(paths, &sys.boot_id());
    let held_tasks = hold.held_task_ids();
    let held_groups = hold.held_group_names();
    let mut out = RecoveryOutcome::default();

    let current_boot_id = sys.boot_id();
    let saved_boot: BootState = read_json_or_default(&paths.boot_state());
    let now_us = Utc::now().timestamp_micros();
    let window = if !saved_boot.boot_id.is_empty()
        && saved_boot.boot_id != current_boot_id
        && saved_boot.last_alive_us > 0
    {
        let upper = sys
            .recent_boot_window()
            .ok()
            .flatten()
            .map(|w| w.this_first_us)
            .unwrap_or(now_us);
        Some(crate::system::BootWindow {
            prev_last_us: saved_boot.last_alive_us,
            this_first_us: upper,
        })
    } else if !saved_boot.boot_id.is_empty() && saved_boot.boot_id == current_boot_id {
        None
    } else {
        sys.recent_boot_window()?
    };

    if let Some(window) = window {
        let lo_us = window.prev_last_us - 5 * 60 * 1_000_000;
        let hi_us = window.this_first_us + 10 * 60 * 1_000_000;
        for t in &snap.tasks {
            if t.state != TaskState::Done || t.result != Some(TaskResult::Killed) {
                continue;
            }
            let Some(ref end_iso) = t.end else {
                continue;
            };
            let Ok(end_dt) = DateTime::parse_from_rfc3339(end_iso) else {
                continue;
            };
            let end_us = end_dt.timestamp_micros();
            if !(lo_us..=hi_us).contains(&end_us) {
                continue;
            }
            if held_tasks.contains(&t.id) {
                out.skipped_game_tasks.push(t.id);
            } else {
                out.requeued_tasks.push(t.id);
            }
        }
        if !dry_run && !out.requeued_tasks.is_empty() {
            backend.restart_in_place(&out.requeued_tasks, false)?;
        }
    }

    if !dry_run {
        let _ = write_json_atomic(
            &paths.boot_state(),
            &BootState {
                boot_id: current_boot_id,
                last_alive_us: now_us,
            },
        );
    }

    let paused_groups: Vec<String> = snap
        .groups
        .iter()
        .filter(|(_, info)| info.status == GroupStatus::Paused)
        .map(|(name, _)| name.clone())
        .collect();

    if !paused_groups.is_empty() && detector.detect_game().is_some() {
        out.skipped_game_groups = paused_groups;
        return Ok(out);
    }

    for g in paused_groups {
        if held_groups.contains(&g) {
            out.skipped_game_groups.push(g);
        } else {
            if !dry_run {
                backend.start_group(&g)?;
            }
            out.resumed_groups.push(g);
        }
    }
    Ok(out)
}

fn count_bg(snap: &QueueSnapshot, cfg: &Config) -> (usize, usize) {
    let mut running = 0;
    let mut queued = 0;
    for t in &snap.tasks {
        if t.group == cfg.groups.background && t.priority < cfg.groups.priority_level {
            match t.state {
                TaskState::Running => running += 1,
                TaskState::Queued => queued += 1,
                _ => {}
            }
        }
    }
    (running, queued)
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{AddTaskRequest, GroupInfo};
    use crate::error::Error;
    use crate::idle::IdleObservation;
    use crate::system::BootWindow;
    use std::cell::RefCell;

    #[derive(Default)]
    struct MockBackend {
        snap: RefCell<Option<QueueSnapshot>>,
        ops: RefCell<Vec<String>>,
    }

    impl MockBackend {
        fn with_snapshot(snap: QueueSnapshot) -> Self {
            Self {
                snap: RefCell::new(Some(snap)),
                ops: RefCell::new(Vec::new()),
            }
        }
        fn ops(&self) -> Vec<String> {
            self.ops.borrow().clone()
        }
    }

    impl QueueBackend for MockBackend {
        fn snapshot(&self) -> Result<QueueSnapshot> {
            self.snap
                .borrow()
                .clone()
                .ok_or_else(|| Error::BackendUnavailable("timeout".into()))
        }
        fn add_task(&self, _req: &AddTaskRequest) -> Result<usize> {
            Ok(1)
        }
        fn set_parallel(&self, group: &str, slots: usize) -> Result<()> {
            self.ops
                .borrow_mut()
                .push(format!("parallel:{group}:{slots}"));
            if let Some(ref mut s) = *self.snap.borrow_mut()
                && let Some(g) = s.groups.get_mut(group)
            {
                g.parallel_tasks = slots;
            }
            Ok(())
        }
        fn pause_tasks(&self, ids: &[usize]) -> Result<()> {
            self.ops.borrow_mut().push(format!("pause:{ids:?}"));
            if let Some(ref mut s) = *self.snap.borrow_mut() {
                for t in &mut s.tasks {
                    if ids.contains(&t.id) {
                        t.state = TaskState::Paused;
                    }
                }
            }
            Ok(())
        }
        fn start_tasks(&self, ids: &[usize]) -> Result<()> {
            self.ops.borrow_mut().push(format!("start:{ids:?}"));
            if let Some(ref mut s) = *self.snap.borrow_mut() {
                for t in &mut s.tasks {
                    if ids.contains(&t.id) {
                        t.state = TaskState::Running;
                    }
                }
            }
            Ok(())
        }
        fn kill_tasks_with_signal(&self, ids: &[usize], signal: Option<&str>) -> Result<()> {
            let suffix = signal.map(|s| format!(":signal={s}")).unwrap_or_default();
            self.ops.borrow_mut().push(format!("kill:{ids:?}{suffix}"));
            if let Some(ref mut s) = *self.snap.borrow_mut() {
                for t in &mut s.tasks {
                    if ids.contains(&t.id) {
                        t.state = TaskState::Done;
                        t.result = Some(TaskResult::Killed);
                    }
                }
            }
            Ok(())
        }
        fn restart_in_place(&self, ids: &[usize], stashed: bool) -> Result<()> {
            self.ops
                .borrow_mut()
                .push(format!("restart:{ids:?}:stashed={stashed}"));
            if let Some(ref mut s) = *self.snap.borrow_mut() {
                for t in &mut s.tasks {
                    if ids.contains(&t.id) {
                        t.state = if stashed {
                            TaskState::Stashed
                        } else {
                            TaskState::Queued
                        };
                        t.result = None;
                    }
                }
            }
            Ok(())
        }
        fn enqueue_tasks(&self, ids: &[usize]) -> Result<()> {
            self.ops.borrow_mut().push(format!("enqueue:{ids:?}"));
            if let Some(ref mut s) = *self.snap.borrow_mut() {
                for t in &mut s.tasks {
                    if ids.contains(&t.id) {
                        t.state = TaskState::Queued;
                    }
                }
            }
            Ok(())
        }
        fn pause_group(&self, group: &str, wait_only: bool) -> Result<()> {
            self.ops
                .borrow_mut()
                .push(format!("pause_group:{group}:wait={wait_only}"));
            if let Some(ref mut s) = *self.snap.borrow_mut()
                && let Some(g) = s.groups.get_mut(group)
            {
                g.status = GroupStatus::Paused;
            }
            Ok(())
        }
        fn start_group(&self, group: &str) -> Result<()> {
            self.ops.borrow_mut().push(format!("start_group:{group}"));
            if let Some(ref mut s) = *self.snap.borrow_mut()
                && let Some(g) = s.groups.get_mut(group)
            {
                g.status = GroupStatus::Running;
            }
            Ok(())
        }
        fn set_priority(&self, _priority: i32, _ids: &[usize]) -> Result<()> {
            Ok(())
        }
        fn task_log(&self, id: usize, _lines: Option<usize>, _full: bool) -> Result<String> {
            Ok(format!("log for task {id}\n"))
        }
        fn follow_log(&self, _id: usize) -> Result<()> {
            Ok(())
        }
        fn wait_tasks(&self, _ids: &[usize], _quiet: bool, _status: Option<&str>) -> Result<()> {
            Ok(())
        }
        fn clean(&self, _successful_only: bool, _group: Option<&str>) -> Result<()> {
            Ok(())
        }
    }

    struct MockSystem {
        mem: RefCell<MemoryMetrics>,
        hw: RefCell<HardwareState>,
        props: RefCell<Vec<String>>,
        stopping: bool,
        boot_window: Option<BootWindow>,
    }

    impl Default for MockSystem {
        fn default() -> Self {
            Self {
                mem: RefCell::new(MemoryMetrics {
                    available_gb: 14.0,
                    batch_current_gb: 4.0,
                    batch_pressure_avg60: 0.0,
                    system_pressure_avg10: 0.0,
                }),
                hw: RefCell::new(HardwareState::default()),
                props: RefCell::new(Vec::new()),
                stopping: false,
                boot_window: None,
            }
        }
    }

    impl SystemInterface for MockSystem {
        fn memory_metrics(&self, _batch_slice: &str) -> MemoryMetrics {
            *self.mem.borrow()
        }
        fn hardware_state(&self) -> HardwareState {
            *self.hw.borrow()
        }
        fn set_unit_property(&self, unit: &str, property: &str, value: &str) -> Result<()> {
            self.props
                .borrow_mut()
                .push(format!("{unit}:{property}={value}"));
            Ok(())
        }
        fn is_system_stopping(&self) -> bool {
            self.stopping
        }
        fn is_user_service_active(&self, _unit: &str) -> bool {
            false
        }
        fn stop_user_service(&self, _unit: &str) -> Result<()> {
            Ok(())
        }
        fn start_user_service(&self, _unit: &str) -> Result<()> {
            Ok(())
        }
        fn boot_id(&self) -> String {
            "test-boot".to_string()
        }
        fn recent_boot_window(&self) -> Result<Option<BootWindow>> {
            Ok(self.boot_window.clone())
        }
        fn notify(&self, _summary: &str, _body: &str) {}
    }

    struct MockIdle(bool);
    impl IdleProvider for MockIdle {
        fn observe(&mut self, _within: u64, _now: u64) -> IdleObservation {
            IdleObservation {
                active: self.0,
                source: "mock".into(),
                idle_seconds: if self.0 { 0 } else { 600 },
            }
        }
    }

    struct MockGame(Option<String>);
    impl GameDetector for MockGame {
        fn detect_game(&self) -> Option<String> {
            self.0.clone()
        }
        fn matching_unmanaged_job_pids(&self) -> Vec<i32> {
            Vec::new()
        }
    }

    fn base_groups() -> BTreeMap<String, GroupInfo> {
        let mut g = BTreeMap::new();
        g.insert(
            "cpu".into(),
            GroupInfo {
                status: GroupStatus::Running,
                parallel_tasks: 8,
            },
        );
        g.insert(
            "gpu".into(),
            GroupInfo {
                status: GroupStatus::Running,
                parallel_tasks: 1,
            },
        );
        g.insert(
            "prio".into(),
            GroupInfo {
                status: GroupStatus::Running,
                parallel_tasks: 3,
            },
        );
        g
    }

    fn task(id: usize, group: &str, state: TaskState, prio: i32, start: &str) -> Task {
        Task {
            id,
            group: group.into(),
            state,
            start: Some(start.into()),
            end: None,
            priority: prio,
            deps: Vec::new(),
            label: format!("job-{id}"),
            command: String::new(),
            enqueue_at: None,
            result: None,
        }
    }

    #[test]
    fn priority_job_immediately_throttles_background_and_settles_on_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(dir.path().to_path_buf());
        let snap = QueueSnapshot {
            groups: base_groups(),
            tasks: vec![
                task(1, "cpu", TaskState::Running, 0, "2026-12-12T10:00:01Z"),
                task(2, "cpu", TaskState::Running, 0, "2026-12-12T10:00:02Z"),
                task(3, "cpu", TaskState::Running, 0, "2026-12-12T10:00:03Z"),
                task(4, "cpu", TaskState::Running, 0, "2026-12-12T10:00:04Z"),
                task(5, "prio", TaskState::Running, 0, "2026-12-12T10:00:05Z"),
            ],
        };
        let mut gov = Governor::new(
            Config::default(),
            paths,
            MockBackend::with_snapshot(snap),
            MockSystem::default(),
            MockIdle(false),
            MockGame(None),
            100,
        );

        let r = gov.tick(100);
        assert_eq!(r.mode, "priority");
        assert_eq!(r.slots, Some(2));
        // Newest two background tasks (3, 4) paused immediately.
        assert_eq!(gov.state().paused, vec![3, 4]);

        // Finish priority job -> stays in priority until settle_seconds (30s) elapse.
        gov.backend.snap.borrow_mut().as_mut().unwrap().tasks[4].state = TaskState::Done;
        let r2 = gov.tick(110);
        assert_eq!(r2.mode, "priority");
        let r3 = gov.tick(140);
        assert_eq!(r3.mode, "idle");
        assert!(gov.state().paused.is_empty());
    }

    #[test]
    fn evicts_paused_tasks_lowers_limit_before_kill_and_stashes() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(dir.path().to_path_buf());
        let snap = QueueSnapshot {
            groups: base_groups(),
            tasks: vec![
                task(1, "cpu", TaskState::Running, 0, "2026-12-12T10:00:01Z"),
                task(2, "cpu", TaskState::Running, 0, "2026-12-12T10:00:02Z"),
                task(3, "cpu", TaskState::Paused, 0, "2026-12-12T10:00:03Z"),
                task(4, "cpu", TaskState::Paused, 0, "2026-12-12T10:00:04Z"),
            ],
        };
        let sys = MockSystem::default();
        sys.mem.borrow_mut().available_gb = 1.5;
        sys.mem.borrow_mut().system_pressure_avg10 = 35.0;

        let mut gov = Governor::new(
            Config::default(),
            paths,
            MockBackend::with_snapshot(snap),
            sys,
            MockIdle(false),
            MockGame(None),
            100,
        );

        gov.tick(100);
        let ops = gov.backend().ops();
        let parallel_idx = ops.iter().position(|o| o == "parallel:cpu:2").unwrap();
        let kill_idx = ops.iter().position(|o| o == "kill:[3, 4]").unwrap();
        assert!(parallel_idx < kill_idx);
        assert!(ops.contains(&"restart:[3]:stashed=true".to_string()));
        assert!(ops.contains(&"restart:[4]:stashed=true".to_string()));
        assert_eq!(gov.state().evicted, vec![3, 4]);
    }

    #[test]
    fn priority_gpu_job_preempts_running_background_gpu_job() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(dir.path().to_path_buf());
        let snap = QueueSnapshot {
            groups: base_groups(),
            tasks: vec![
                task(10, "gpu", TaskState::Running, 0, "2026-12-12T10:00:01Z"),
                task(11, "gpu", TaskState::Queued, 10, ""),
            ],
        };
        let mut gov = Governor::new(
            Config::default(),
            paths,
            MockBackend::with_snapshot(snap),
            MockSystem::default(),
            MockIdle(false),
            MockGame(None),
            100,
        );

        gov.tick(100);
        assert!(gov.backend().ops().contains(&"kill:[10]".to_string()));
        assert_eq!(gov.state().gpu_requeue, vec![10]);

        // Next tick sees task 10 as Done and restarts it in place.
        gov.tick(105);
        assert!(
            gov.backend()
                .ops()
                .contains(&"restart:[10]:stashed=false".to_string())
        );
        assert!(gov.state().gpu_requeue.is_empty());
    }

    #[test]
    fn unresponsive_backend_lifts_batch_memory_ceiling() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(dir.path().to_path_buf());
        let sys = MockSystem::default();
        let mut gov = Governor::new(
            Config::default(),
            paths,
            MockBackend::default(),
            sys,
            MockIdle(false),
            MockGame(None),
            100,
        );

        gov.tick(100);
        assert!(gov.sys.props.borrow().is_empty());
        gov.tick(105);
        assert!(
            gov.sys
                .props
                .borrow()
                .contains(&"batch.slice:MemoryHigh=18G".to_string())
        );
    }

    #[test]
    fn boot_recovery_requeues_shutdown_killed_and_skips_game_held() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(dir.path().to_path_buf());
        GameHoldState {
            boot_id: "test-boot".into(),
            groups: vec![game::HeldGroup {
                group: "gpu".into(),
                mode: crate::config::GameGroupAction::Requeue,
                ids: vec![2],
            }],
            ..Default::default()
        }
        .save(&paths, "test-boot")?;

        let mut groups = base_groups();
        groups.get_mut("cpu").unwrap().status = GroupStatus::Paused;
        groups.get_mut("gpu").unwrap().status = GroupStatus::Paused;
        let t1_end = DateTime::from_timestamp_micros(1_700_000_000_000_000)
            .unwrap()
            .to_rfc3339();
        let snap = QueueSnapshot {
            groups,
            tasks: vec![
                Task {
                    id: 1,
                    group: "cpu".into(),
                    state: TaskState::Done,
                    start: None,
                    end: Some(t1_end.clone()),
                    priority: 0,
                    deps: Vec::new(),
                    label: "ocr-1".into(),
                    command: String::new(),
                    enqueue_at: None,
                    result: Some(TaskResult::Killed),
                },
                Task {
                    id: 2,
                    group: "gpu".into(),
                    state: TaskState::Done,
                    start: None,
                    end: Some(t1_end),
                    priority: 0,
                    deps: Vec::new(),
                    label: "tts-1".into(),
                    command: String::new(),
                    enqueue_at: None,
                    result: Some(TaskResult::Killed),
                },
            ],
        };
        let backend = MockBackend::with_snapshot(snap);
        let sys = MockSystem {
            boot_window: Some(BootWindow {
                prev_last_us: 1_700_000_000_000_000,
                this_first_us: 1_700_000_030_000_000,
            }),
            ..Default::default()
        };
        let res = recover_after_boot(&paths, &backend, &sys, &MockGame(None), false)?;
        assert_eq!(res.requeued_tasks, vec![1]);
        assert_eq!(res.skipped_game_tasks, vec![2]);
        assert_eq!(res.resumed_groups, vec!["cpu"]);
        assert_eq!(res.skipped_game_groups, vec!["gpu"]);
        Ok(())
    }

    #[test]
    fn battery_and_high_temperature_throttle_background_slots() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(dir.path().to_path_buf());
        let snap = QueueSnapshot {
            groups: base_groups(),
            tasks: vec![
                task(1, "cpu", TaskState::Running, 0, "2026-12-12T10:00:01Z"),
                task(2, "cpu", TaskState::Running, 0, "2026-12-12T10:00:02Z"),
                task(3, "cpu", TaskState::Running, 0, "2026-12-12T10:00:03Z"),
            ],
        };
        let sys = MockSystem::default();
        sys.hw.borrow_mut().on_battery = true;
        sys.hw.borrow_mut().cpu_temp_c = Some(92.0);
        let mut gov = Governor::new(
            Config::default(),
            paths,
            MockBackend::with_snapshot(snap),
            sys,
            MockIdle(false),
            MockGame(None),
            100,
        );
        let r = gov.tick(100);
        assert_eq!(r.slots, Some(1));
        assert!(r.on_battery);
        assert_eq!(r.max_temp_c, Some(92.0));
        assert_eq!(gov.state().paused, vec![2, 3]);
    }

    #[test]
    fn boot_recovery_uses_persisted_boot_state_when_journal_rotated() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(dir.path().to_path_buf());
        let prev_us = 1_700_000_000_000_000_i64;
        write_json_atomic(
            &paths.boot_state(),
            &BootState {
                boot_id: "old-boot".into(),
                last_alive_us: prev_us,
            },
        )?;
        let killed_end = DateTime::from_timestamp_micros(prev_us)
            .unwrap()
            .to_rfc3339();
        let snap = QueueSnapshot {
            groups: base_groups(),
            tasks: vec![Task {
                id: 7,
                group: "cpu".into(),
                state: TaskState::Done,
                start: None,
                end: Some(killed_end),
                priority: 0,
                deps: Vec::new(),
                label: "ocr-7".into(),
                command: String::new(),
                enqueue_at: None,
                result: Some(TaskResult::Killed),
            }],
        };
        let backend = MockBackend::with_snapshot(snap);
        let sys = MockSystem {
            boot_window: None,
            ..Default::default()
        };
        let first = recover_after_boot(&paths, &backend, &sys, &MockGame(None), false)?;
        assert_eq!(first.requeued_tasks, vec![7]);

        // Second run in the same boot is idempotent.
        let second = recover_after_boot(&paths, &backend, &sys, &MockGame(None), false)?;
        assert!(second.requeued_tasks.is_empty());
        Ok(())
    }

    #[test]
    fn thermal_spike_does_not_shrink_when_background_idle() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(dir.path().to_path_buf());
        let snap = QueueSnapshot {
            groups: base_groups(),
            tasks: Vec::new(),
        };
        let sys = MockSystem::default();
        sys.hw.borrow_mut().cpu_temp_c = Some(92.0);
        let mut gov = Governor::new(
            Config::default(),
            paths,
            MockBackend::with_snapshot(snap),
            sys,
            MockIdle(false),
            MockGame(None),
            100,
        );
        let r = gov.tick(100);
        assert_eq!(r.slots, Some(Config::default().slots.idle));
        assert_eq!(gov.shrink, 0);
    }
}
