use crate::backend::{GroupStatus, QueueBackend, QueueSnapshot, Task, TaskResult, TaskState};
use crate::config::{Config, StatePaths};
use crate::game::{GameDetector, GameHoldState, LinuxGameDetector};
use crate::governor::{ModeOverride, StatusReport, active_override};
use crate::gpu::{GpuProvider, LinuxGpuProvider, VramInfo};
use crate::system::{LinuxSystem, SystemInterface, read_hostname, read_mem_total_gb};
use chrono::{DateTime, Local, Utc};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const RECENT_FAILURE_WINDOW_SECS: i64 = 24 * 3600;
const MAX_INLINE_QUEUED: usize = 15;
const MAX_INLINE_RECENT_FAILED: usize = 8;
const MAX_DRAWER_ITEMS: usize = 30;

#[derive(Debug, Clone)]
pub struct HtmlRenderInput {
    pub title: String,
    pub hostname: String,
    pub refresh_seconds: u64,
    pub now_secs: u64,
    pub governor: Option<StatusReport>,
    pub governor_stale_seconds: Option<u64>,
    pub override_active: Option<ModeOverride>,
    pub snapshot: Option<QueueSnapshot>,
    pub total_ram_gb: f64,
    pub vram: Option<VramInfo>,
    pub detected_game: Option<String>,
    pub game_hold_active: bool,
    pub progress_notes: HashMap<usize, String>,
    pub servers: Vec<crate::serve::ServerStatus>,
}

pub fn build_html_status<B: QueueBackend>(
    cfg: &Config,
    paths: &StatePaths,
    backend: &B,
    now_secs: u64,
) -> String {
    let governor: Option<StatusReport> = fs::read_to_string(paths.status())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    let governor_stale_seconds = governor
        .as_ref()
        .map(|g| now_secs.saturating_sub(g.updated))
        .filter(|&age| age > 60);
    let override_active = active_override(paths, now_secs);
    let snapshot = backend.snapshot().ok();
    let total_ram_gb = read_mem_total_gb(Path::new("/proc/meminfo"));
    let vram = LinuxGpuProvider::new(cfg.gpu.clone()).vram();
    let detected_game = LinuxGameDetector::new(&cfg.game)
        .ok()
        .and_then(|d| d.detect_game())
        .map(|raw| clean_game_name(&raw));
    let hold = GameHoldState::load(paths, &LinuxSystem.boot_id());

    let mut progress_notes = HashMap::new();
    if let Some(ref snap) = snapshot {
        for t in &snap.tasks {
            if matches!(t.state, TaskState::Running | TaskState::Paused)
                && let Some(note) = read_task_progress(paths, t.id)
            {
                progress_notes.insert(t.id, note);
            }
        }
    }

    let servers = crate::serve::list_servers(cfg, paths, true);

    let input = HtmlRenderInput {
        title: cfg
            .status_hook
            .html_title
            .clone()
            .unwrap_or_else(|| "JobShift".to_string()),
        hostname: read_hostname(),
        refresh_seconds: cfg.status_hook.html_refresh_seconds,
        now_secs,
        governor,
        governor_stale_seconds,
        override_active,
        snapshot,
        total_ram_gb,
        vram,
        detected_game,
        game_hold_active: hold.is_active(),
        progress_notes,
        servers,
    };

    render_status_html(cfg, &input)
}

fn read_task_progress(paths: &StatePaths, task_id: usize) -> Option<String> {
    let candidates = [
        paths.root.join("progress").join(task_id.to_string()),
        paths
            .root
            .parent()
            .map(|p| p.join("jobs").join(format!("pueue-{task_id}")))
            .unwrap_or_else(|| PathBuf::from(format!("/nonexistent/{task_id}"))),
    ];
    for path in candidates {
        if let Ok(raw) = fs::read_to_string(path) {
            let line = raw.lines().next().unwrap_or("").trim();
            if !line.is_empty() {
                return Some(truncate_chars(line, 48));
            }
        }
    }
    None
}

fn clean_game_name(raw: &str) -> String {
    let first = raw.split_whitespace().next().unwrap_or(raw);
    let normalized = first.replace('\\', "/");
    normalized.rsplit('/').next().unwrap_or(first).to_string()
}

pub fn render_status_html(cfg: &Config, input: &HtmlRenderInput) -> String {
    let bg_group = &cfg.groups.background;
    let prio_group = cfg.groups.primary_priority_group();
    let gpu_group = &cfg.groups.gpu;
    let prio_level = cfg.groups.priority_level;

    let tasks: &[Task] = input
        .snapshot
        .as_ref()
        .map(|s| s.tasks.as_slice())
        .unwrap_or(&[]);

    let evicted_ids: HashSet<usize> = input
        .governor
        .as_ref()
        .map(|g| g.evicted.iter().copied().collect())
        .unwrap_or_default();
    let gov_paused_ids: HashSet<usize> = input
        .governor
        .as_ref()
        .map(|g| g.paused.iter().copied().collect())
        .unwrap_or_default();

    let is_priority_task = |t: &Task| -> bool {
        cfg.groups.is_priority_group(&t.group)
            || ((t.group == *bg_group || t.group == *gpu_group) && t.priority >= prio_level)
    };

    let priority_active_tasks: Vec<&Task> = tasks
        .iter()
        .filter(|t| {
            is_priority_task(t)
                && matches!(
                    t.state,
                    TaskState::Running | TaskState::Queued | TaskState::Paused
                )
        })
        .collect();
    let priority_running_count = priority_active_tasks
        .iter()
        .filter(|t| t.state == TaskState::Running)
        .count();

    let running_bg_tasks: Vec<&Task> = tasks
        .iter()
        .filter(|t| t.state == TaskState::Running && !is_priority_task(t))
        .collect();

    let paused_tasks: Vec<&Task> = tasks
        .iter()
        .filter(|t| t.state == TaskState::Paused && !is_priority_task(t))
        .collect();

    let mut evicted_tasks: Vec<&Task> = Vec::new();
    let mut scheduled_tasks: Vec<&Task> = Vec::new();
    let mut other_stashed_tasks: Vec<&Task> = Vec::new();
    for t in tasks.iter().filter(|t| t.state == TaskState::Stashed) {
        if t.enqueue_at.is_some() {
            scheduled_tasks.push(t);
        } else if evicted_ids.contains(&t.id) {
            evicted_tasks.push(t);
        } else {
            other_stashed_tasks.push(t);
        }
    }

    let queued_tasks: Vec<&Task> = tasks
        .iter()
        .filter(|t| t.state == TaskState::Queued && !is_priority_task(t))
        .collect();

    let mut recent_failed: Vec<&Task> = Vec::new();
    let mut older_failed: Vec<&Task> = Vec::new();
    for t in tasks
        .iter()
        .filter(|t| t.state == TaskState::Done && matches!(t.result, Some(TaskResult::Failed(_))))
    {
        if is_within_window(
            t.end.as_deref(),
            input.now_secs as i64,
            RECENT_FAILURE_WINDOW_SECS,
        ) {
            recent_failed.push(t);
        } else {
            older_failed.push(t);
        }
    }
    recent_failed.sort_by_key(|b| std::cmp::Reverse(b.id));
    older_failed.sort_by_key(|b| std::cmp::Reverse(b.id));

    let active_task_ids: HashSet<usize> = tasks
        .iter()
        .filter(|t| t.state != TaskState::Done)
        .map(|t| t.id)
        .collect();

    let gov = input.governor.as_ref();
    let mode_raw = gov.map(|g| g.mode.as_str()).unwrap_or("stopped");
    let bg_running = tasks
        .iter()
        .filter(|t| t.group == *bg_group && t.state == TaskState::Running && !is_priority_task(t))
        .count();
    let bg_paused = tasks
        .iter()
        .filter(|t| t.group == *bg_group && t.state == TaskState::Paused && !is_priority_task(t))
        .count();
    let bg_queued = tasks
        .iter()
        .filter(|t| t.group == *bg_group && t.state == TaskState::Queued && !is_priority_task(t))
        .count();
    let bg_group_paused = input
        .snapshot
        .as_ref()
        .and_then(|s| s.groups.get(bg_group))
        .is_some_and(|g| g.status == GroupStatus::Paused);
    let bg_slots = if mode_raw == "game" || bg_group_paused {
        0
    } else {
        gov.and_then(|g| g.slots)
            .or_else(|| {
                input
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.groups.get(bg_group))
                    .map(|g| g.parallel_tasks)
            })
            .unwrap_or(cfg.slots.idle)
    };
    let bg_max_slots = cfg.slots.idle.max(bg_slots);

    let prio_slots = input
        .snapshot
        .as_ref()
        .and_then(|s| s.groups.get(prio_group))
        .map(|g| g.parallel_tasks)
        .unwrap_or(cfg.groups.priority_slots);

    let gpu_group_paused = input
        .snapshot
        .as_ref()
        .and_then(|s| s.groups.get(gpu_group))
        .is_some_and(|g| g.status == GroupStatus::Paused);
    let gpu_slots = if mode_raw == "game" || gpu_group_paused {
        0
    } else {
        input
            .snapshot
            .as_ref()
            .and_then(|s| s.groups.get(gpu_group))
            .map(|g| g.parallel_tasks)
            .unwrap_or(cfg.groups.gpu_slots)
    };
    let gpu_max_slots = cfg.groups.gpu_slots.max(gpu_slots);
    let gpu_running = tasks
        .iter()
        .filter(|t| t.group == *gpu_group && t.state == TaskState::Running)
        .count();
    let gpu_paused = tasks
        .iter()
        .filter(|t| t.group == *gpu_group && t.state == TaskState::Paused)
        .count();
    let gpu_queued = tasks
        .iter()
        .filter(|t| t.group == *gpu_group && t.state == TaskState::Queued)
        .count();

    let (mode_badge, mode_tone, headline, why) = describe_governor_state(
        cfg,
        input,
        &priority_active_tasks,
        bg_slots,
        bg_paused,
        evicted_tasks.len(),
    );

    let total_running = priority_running_count + running_bg_tasks.len();
    let total_stepped_aside = paused_tasks.len() + evicted_tasks.len();
    let updated_clock = format_local_clock(input.now_secs);

    let mut out = String::with_capacity(16 * 1024);
    let _ = write!(
        out,
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <meta name="color-scheme" content="light dark" />
"#
    );
    if input.refresh_seconds > 0 {
        let _ = writeln!(
            out,
            r#"  <meta http-equiv="refresh" content="{}" />"#,
            input.refresh_seconds
        );
    }
    let _ = write!(
        out,
        r#"  <title>{} · {}</title>
  <style>{}</style>
</head>
<body>
  <div class="shell">
    <header class="page-head">
      <div class="brand">
        <div class="brand-icon" aria-hidden="true">
          <svg viewBox="226 340 572 344" width="44" height="28" role="img" aria-label="JobShift">
            <g transform="translate(256 372)">
              <rect x="73" y="0" width="366" height="76" rx="38" fill="currentColor" />
              <path d="M 469 5 L 502 38 L 469 71" fill="none" stroke="var(--amber)" stroke-width="26" stroke-linecap="butt" stroke-linejoin="miter" />
              <rect x="0" y="102" width="366" height="76" rx="38" fill="currentColor" opacity="0.38" />
              <rect x="0" y="204" width="366" height="76" rx="38" fill="currentColor" opacity="0.38" />
            </g>
          </svg>
        </div>
        <div class="brand-text">
          <div class="brand-row">
            <h1>{}</h1>
            <span class="host mono">{}</span>
          </div>
          <p class="sub tabular">Updated {}{}</p>
        </div>
      </div>
      <div class="head-pills">
        <span class="pill {} tabular"><span class="dot"></span>{} running</span>"#,
        escape_html(&input.title),
        escape_html(&input.hostname),
        PAGE_CSS,
        escape_html(&input.title),
        escape_html(&input.hostname),
        escape_html(&updated_clock),
        if input.refresh_seconds > 0 {
            format!(" · auto-refreshes every {}s", input.refresh_seconds)
        } else {
            String::new()
        },
        if total_running > 0 {
            "pill-success"
        } else {
            "pill-muted"
        },
        total_running
    );

    if total_stepped_aside > 0 {
        let _ = write!(
            out,
            r#"
        <span class="pill pill-warning tabular"><span class="dot"></span>{total_stepped_aside} stepped aside</span>"#
        );
    }
    if !recent_failed.is_empty() {
        let _ = write!(
            out,
            r#"
        <span class="pill pill-error tabular"><span class="dot"></span>{} failed (24h)</span>"#,
            recent_failed.len()
        );
    }
    out.push_str("\n      </div>\n    </header>\n");

    // Governor Cause Banner + 3 Lane Cards with Slot Pips + Hardware Telemetry Strip
    let _ = write!(
        out,
        r#"
    <section class="card gov-card" aria-labelledby="gov-heading">
      <div class="gov-head">
        <span class="pill {mode_tone}"><span class="dot"></span>{}</span>
        <h2 id="gov-heading" class="gov-title">{}</h2>
      </div>
      <p class="gov-why">{}</p>
"#,
        escape_html(&mode_badge),
        escape_html(&headline),
        escape_html(&why),
    );

    if let Some(ref ov) = input.override_active {
        let until = format_local_clock(ov.until);
        let _ = writeln!(
            out,
            r#"      <p class="override-note">Manual override active: <span class="mono">{}</span> until <span class="tabular">{}</span> · clear with <span class="mono">jobshift mode auto</span></p>"#,
            escape_html(&ov.mode),
            escape_html(&until),
        );
    }

    // Lane cards with visual slot-pip bars (Prototype B embedded inside Prototype A)
    let prio_pips = build_slot_pips(
        priority_running_count,
        0,
        prio_slots,
        prio_slots,
        "slot-prio",
    );
    let prio_note = if priority_running_count > 0 {
        format!("{} active · preempting background", priority_running_count)
    } else if !priority_active_tasks.is_empty() {
        format!("{} queued in fast lane", priority_active_tasks.len())
    } else {
        "Open for instant interactive work".to_string()
    };

    let bg_pips = build_slot_pips(bg_running, bg_paused, bg_slots, bg_max_slots, "slot-run");
    let bg_note = if mode_raw == "game" || bg_group_paused {
        format!("All {} slots held by Game Guard", bg_max_slots)
    } else if mode_raw == "priority" {
        let yielded = bg_max_slots.saturating_sub(bg_slots);
        if yielded > 0 {
            format!("Yielded {yielded} of {bg_max_slots} slots to priority")
        } else {
            format!("Capped at {bg_slots} slots for priority")
        }
    } else if bg_slots < cfg.slots.idle && mode_raw == "idle" {
        let yielded = cfg.slots.idle.saturating_sub(bg_slots);
        format!("Shrunk {yielded} slots by RAM/thermal guard")
    } else if mode_raw == "active" {
        format!("Desktop cap ({bg_slots} of {} idle slots)", cfg.slots.idle)
    } else if bg_queued > 0 {
        format!("{bg_queued} waiting · full idle speed")
    } else {
        "Idle capacity ready".to_string()
    };

    let gpu_pips = build_slot_pips(
        gpu_running,
        gpu_paused,
        gpu_slots,
        gpu_max_slots,
        "slot-gpu",
    );
    let gpu_note = if mode_raw == "game" || gpu_group_paused {
        "Cleared for game VRAM".to_string()
    } else if gpu_running > 0 {
        if gpu_queued > 0 {
            format!("{gpu_running} active · {gpu_queued} queued")
        } else {
            "Active within VRAM gate".to_string()
        }
    } else if let Some(ref v) = input.vram {
        let free_gb = v.free_bytes() as f64 / (1024_f64 * 1024.0 * 1024.0);
        if gpu_queued > 0 {
            format!("{gpu_queued} queued · {free_gb:.1} GB VRAM free")
        } else {
            format!("Idle · {free_gb:.1} GB VRAM free")
        }
    } else if gpu_queued > 0 {
        format!("{gpu_queued} queued")
    } else {
        "No GPU workload active".to_string()
    };

    out.push_str(r#"      <div class="lanes" aria-label="Lane capacity">"#);
    write_lane_card(
        &mut out,
        "Priority",
        &cfg.slices.priority,
        &format!("{}/{}", priority_running_count, prio_slots),
        None,
        if priority_running_count > 0 {
            "tone-amber"
        } else {
            "tone-muted"
        },
        &prio_pips,
        &prio_note,
    );
    write_lane_card(
        &mut out,
        "Background CPU",
        &cfg.slices.batch,
        &format!("{bg_running}/{bg_slots}"),
        (bg_slots < bg_max_slots).then_some(bg_max_slots),
        if mode_raw == "game" || bg_group_paused {
            "tone-info"
        } else if bg_paused > 0 || bg_slots < bg_max_slots {
            "tone-warning"
        } else if bg_running > 0 {
            "tone-success"
        } else {
            "tone-muted"
        },
        &bg_pips,
        &bg_note,
    );
    write_lane_card(
        &mut out,
        "GPU Queue",
        "VRAM-gated",
        &format!("{gpu_running}/{gpu_slots}"),
        (gpu_slots < gpu_max_slots).then_some(gpu_max_slots),
        if mode_raw == "game" || gpu_group_paused || gpu_running > 0 {
            "tone-info"
        } else {
            "tone-muted"
        },
        &gpu_pips,
        &gpu_note,
    );
    out.push_str("\n      </div>\n");

    out.push_str(
        r#"      <div class="pip-legend" aria-hidden="true">
        <span><i class="swatch slot-run"></i>Running</span>
        <span><i class="swatch slot-prio"></i>Priority</span>
        <span><i class="swatch slot-paused"></i>Paused (SIGSTOP)</span>
        <span><i class="swatch slot-open"></i>Open</span>
        <span><i class="swatch slot-yielded"></i>Yielded / capped</span>
      </div>
"#,
    );

    // Hardware telemetry strip
    out.push_str(r#"      <div class="telemetry" aria-label="Hardware telemetry">"#);
    write_telemetry_cells(&mut out, cfg, input);
    out.push_str("\n      </div>\n    </section>\n");

    // Main Operational Feed
    out.push_str("\n    <main class=\"feed\">\n");

    // 1. Priority Bumping Background
    if !priority_active_tasks.is_empty() {
        let _ = write!(
            out,
            r#"      <section class="card card-amber" aria-labelledby="prio-title">
        <div class="sec-head sec-head-amber">
          <div class="sec-title-wrap">
            <span class="dot tone-amber"></span>
            <h2 id="prio-title" class="sec-title">Priority · Bumping Background</h2>
          </div>
          <span class="sec-count tone-amber tabular">{} active</span>
        </div>
        <div class="rows">
"#,
            priority_active_tasks.len()
        );
        let bump_note = if bg_max_slots > bg_slots {
            format!("Bumping {} {bg_max_slots} → {bg_slots} slots", bg_group)
        } else {
            format!("Protected in {}", cfg.slices.priority)
        };
        for t in &priority_active_tasks {
            let name = task_display_name(t);
            let elapsed = format_elapsed(t.start.as_deref(), input.now_secs as i64);
            let state_pill = match t.state {
                TaskState::Running => elapsed.unwrap_or_else(|| "running".to_string()),
                TaskState::Queued => "queued".to_string(),
                TaskState::Paused => "paused".to_string(),
                _ => format!("{:?}", t.state),
            };
            let _ = write!(
                out,
                r#"          <div class="row">
            <div class="row-main">
              <div class="row-top">
                <span class="pill pill-amber"><span class="dot"></span>{}</span>
                <span class="tid mono">#{}</span>
                <span class="tname">{}</span>
              </div>"#,
                escape_html(&t.group),
                t.id,
                escape_html(&name)
            );
            if !t.command.is_empty() && t.command != name {
                let _ = write!(
                    out,
                    r#"
              <div class="tcmd mono">{}</div>"#,
                    escape_html(&truncate_chars(&t.command, 96))
                );
            }
            let _ = write!(
                out,
                r#"
            </div>
            <div class="row-right">
              <span class="pill pill-amber">{}</span>
              <span class="pill pill-muted tabular">{}</span>
            </div>
          </div>
"#,
                escape_html(&bump_note),
                escape_html(&state_pill)
            );
        }
        out.push_str("        </div>\n      </section>\n");
    }

    // Managed Dev/Preview Servers (serve.slice)
    if !input.servers.is_empty() {
        let _ = write!(
            out,
            r#"      <section class="card" aria-labelledby="servers-title">
        <div class="sec-head">
          <div class="sec-title-wrap">
            <span class="dot tone-info"></span>
            <h2 id="servers-title" class="sec-title">Managed Servers ({})</h2>
          </div>
          <span class="sec-count tabular">{} active</span>
        </div>
        <div class="rows">
"#,
            escape_html(&cfg.slices.serve),
            input.servers.len()
        );
        for s in &input.servers {
            let mem = if s.swap_mb >= 1.0 {
                format!("{:.0} MB RAM + {:.0} MB swap", s.memory_mb, s.swap_mb)
            } else {
                format!("{:.0} MB RAM", s.memory_mb)
            };
            let up = crate::serve::format_duration_short(s.uptime_secs);
            let ttl = match s.ttl_remaining_secs {
                Some(rem) => format!("{} left", crate::serve::format_duration_short(rem)),
                None => "persistent".to_string(),
            };
            let url_html = match s.url.as_deref() {
                Some(u) if u.starts_with("http://") || u.starts_with("https://") => format!(
                    r#"<a class="tcmd mono" href="{0}" target="_blank" rel="noopener noreferrer">{0}</a>"#,
                    escape_html(u)
                ),
                Some(u) => format!(r#"<span class="tcmd mono">{}</span>"#, escape_html(u)),
                None => format!(
                    r#"<span class="tcmd mono">{}</span>"#,
                    escape_html(&s.cwd.display().to_string())
                ),
            };
            let (badge_class, badge_text) = if s.paused {
                if s.paused_reason.as_deref() == Some("game") {
                    ("pill-warn", "paused: game")
                } else {
                    ("pill-warn", "paused")
                }
            } else {
                ("pill-info", "serve")
            };
            let _ = write!(
                out,
                r#"          <div class="row">
            <div class="row-main">
              <div class="row-top">
                <span class="pill {badge_class}">{badge_text}</span>
                <span class="tname">{}</span>
              </div>
              {}
            </div>
            <div class="row-meta">
              <span class="pill pill-muted tabular">{}</span>
              <span class="pill pill-muted tabular">up {} · {}</span>
            </div>
          </div>
"#,
                escape_html(&s.name),
                url_html,
                escape_html(&mem),
                escape_html(&up),
                escape_html(&ttl),
            );
        }
        out.push_str("        </div>\n      </section>\n");
    }

    // 2. Running Now (ONLY genuinely running non-priority tasks)
    let _ = write!(
        out,
        r#"      <section class="card" aria-labelledby="running-title">
        <div class="sec-head">
          <div class="sec-title-wrap">
            <span class="dot tone-success"></span>
            <h2 id="running-title" class="sec-title">Running Now</h2>
          </div>
          <span class="sec-count tabular">{} active</span>
        </div>
"#,
        running_bg_tasks.len()
    );
    if running_bg_tasks.is_empty() {
        out.push_str(
            r#"        <div class="empty-row">No background tasks actively burning CPU or GPU right now.</div>
      </section>
"#,
        );
    } else {
        out.push_str("        <div class=\"rows\">\n");
        for t in &running_bg_tasks {
            let name = task_display_name(t);
            let elapsed = format_elapsed(t.start.as_deref(), input.now_secs as i64)
                .unwrap_or_else(|| "running".to_string());
            let progress = input.progress_notes.get(&t.id);
            let _ = write!(
                out,
                r#"          <div class="row">
            <div class="row-main">
              <div class="row-top">
                {}
                <span class="tid mono">#{}</span>
                <span class="tname">{}</span>
              </div>"#,
                lane_pill_html(cfg, &t.group),
                t.id,
                escape_html(&name)
            );
            if !t.command.is_empty() && t.command != name {
                let _ = write!(
                    out,
                    r#"
              <div class="tcmd mono">{}</div>"#,
                    escape_html(&truncate_chars(&t.command, 96))
                );
            }
            out.push_str("\n            </div>\n            <div class=\"row-right\">\n");
            if let Some(note) = progress {
                let _ = writeln!(
                    out,
                    r#"              <span class="progress-note tabular">{}</span>"#,
                    escape_html(note)
                );
            }
            let _ = write!(
                out,
                r#"              <span class="pill pill-success tabular">{}</span>
            </div>
          </div>
"#,
                escape_html(&elapsed)
            );
        }
        out.push_str("        </div>\n      </section>\n");
    }

    // 3. Stepped Aside (Paused by Governor + Collapsed Evicted for RAM)
    if !paused_tasks.is_empty() || !evicted_tasks.is_empty() || !other_stashed_tasks.is_empty() {
        out.push_str("      <div class=\"stack-sm\">\n");
        if !paused_tasks.is_empty() {
            let _ = write!(
                out,
                r#"        <section class="card" aria-labelledby="paused-title">
          <div class="sec-head">
            <div class="sec-title-wrap">
              <span class="dot tone-warning"></span>
              <h2 id="paused-title" class="sec-title">Stepped Aside · Paused by Governor</h2>
            </div>
            <span class="sec-count tone-warning tabular">{} paused</span>
          </div>
          <div class="rows">
"#,
                paused_tasks.len()
            );
            let pause_reason = describe_pause_reason(
                input,
                &priority_active_tasks,
                bg_group_paused,
                gpu_group_paused,
            );
            for t in &paused_tasks {
                let name = task_display_name(t);
                let tag = if mode_raw == "game"
                    || (t.group == *bg_group && bg_group_paused)
                    || (t.group == *gpu_group && gpu_group_paused)
                {
                    "Game hold"
                } else if gov_paused_ids.contains(&t.id) {
                    "SIGSTOP"
                } else {
                    "Paused"
                };
                let _ = write!(
                    out,
                    r#"            <div class="row">
              <div class="row-main">
                <div class="row-top">
                  {}
                  <span class="tid mono">#{}</span>
                  <span class="tname">{}</span>
                </div>
                <div class="tmeta">{}</div>
              </div>
              <div class="row-right">
                <span class="pill pill-warning">{}</span>
              </div>
            </div>
"#,
                    lane_pill_html(cfg, &t.group),
                    t.id,
                    escape_html(&name),
                    escape_html(&pause_reason),
                    escape_html(tag),
                );
            }
            out.push_str("          </div>\n        </section>\n");
        }

        if !evicted_tasks.is_empty() {
            let _ = write!(
                out,
                r#"        <details class="drawer">
          <summary>
            <span class="summary-lead">
              {CHEVRON_SVG}
              <span>Evicted for RAM headroom (auto-requeues oldest-first)</span>
            </span>
            <span class="pill pill-warning tabular">{} stashed</span>
          </summary>
          <div class="drawer-body rows">
"#,
                evicted_tasks.len()
            );
            for t in evicted_tasks.iter().take(MAX_DRAWER_ITEMS) {
                let name = task_display_name(t);
                let _ = write!(
                    out,
                    r#"            <div class="row row-compact">
              <div class="row-top">
                <span class="tid mono">#{}</span>
                <span class="tname-sm">{}</span>
              </div>
              <span class="tmeta">stashed · {}</span>
            </div>
"#,
                    t.id,
                    escape_html(&name),
                    escape_html(&t.group)
                );
            }
            if evicted_tasks.len() > MAX_DRAWER_ITEMS {
                let _ = writeln!(
                    out,
                    r#"            <div class="drawer-foot">+ {} more stashed tasks · inspect all with <span class="mono">jobshift list --state stashed</span></div>"#,
                    evicted_tasks.len() - MAX_DRAWER_ITEMS
                );
            }
            out.push_str("          </div>\n        </details>\n");
        }

        if !other_stashed_tasks.is_empty() {
            let _ = write!(
                out,
                r#"        <details class="drawer">
          <summary>
            <span class="summary-lead">
              {CHEVRON_SVG}
              <span class="muted">Manually stashed tasks</span>
            </span>
            <span class="pill pill-muted tabular">{} stashed</span>
          </summary>
          <div class="drawer-body rows">
"#,
                other_stashed_tasks.len()
            );
            for t in other_stashed_tasks.iter().take(MAX_DRAWER_ITEMS) {
                let _ = write!(
                    out,
                    r#"            <div class="row row-compact">
              <div class="row-top">
                <span class="tid mono">#{}</span>
                <span class="tname-sm">{}</span>
              </div>
              <span class="tmeta">{}</span>
            </div>
"#,
                    t.id,
                    escape_html(&task_display_name(t)),
                    escape_html(&t.group)
                );
            }
            out.push_str("          </div>\n        </details>\n");
        }

        out.push_str("      </div>\n");
    }

    // 4. Scheduled Tasks (stashed with enqueue_at)
    if !scheduled_tasks.is_empty() {
        let _ = write!(
            out,
            r#"      <section class="card" aria-labelledby="sched-title">
        <div class="sec-head">
          <h2 id="sched-title" class="sec-title">Scheduled</h2>
          <span class="sec-count tabular">{} scheduled</span>
        </div>
        <div class="rows">
"#,
            scheduled_tasks.len()
        );
        for t in &scheduled_tasks {
            let when = t
                .enqueue_at
                .as_deref()
                .map(format_rfc3339_short)
                .unwrap_or_else(|| "scheduled".to_string());
            let _ = write!(
                out,
                r#"          <div class="row">
            <div class="row-top">
              {}
              <span class="tid mono">#{}</span>
              <span class="tname">{}</span>
            </div>
            <span class="pill pill-info tabular">{}</span>
          </div>
"#,
                lane_pill_html(cfg, &t.group),
                t.id,
                escape_html(&task_display_name(t)),
                escape_html(&when)
            );
        }
        out.push_str("        </div>\n      </section>\n");
    }

    // 5. Queued Next
    if !queued_tasks.is_empty() {
        let _ = write!(
            out,
            r#"      <section class="card" aria-labelledby="queued-title">
        <div class="sec-head">
          <h2 id="queued-title" class="sec-title">Queued Next</h2>
          <span class="sec-count tabular">{} waiting</span>
        </div>
        <div class="rows">
"#,
            queued_tasks.len()
        );
        for t in queued_tasks.iter().take(MAX_INLINE_QUEUED) {
            let waiting_deps: Vec<usize> = t
                .deps
                .iter()
                .copied()
                .filter(|d| active_task_ids.contains(d))
                .collect();
            let note = if let Some(first_dep) = waiting_deps.first() {
                format!("Waiting on #{first_dep}")
            } else if mode_raw == "game" {
                "Held until game exits".to_string()
            } else {
                format!("Waiting for {} slot", t.group)
            };
            let _ = write!(
                out,
                r#"          <div class="row">
            <div class="row-top">
              {}
              <span class="tid mono">#{}</span>
              <span class="tname">{}</span>
            </div>
            <span class="tmeta">{}</span>
          </div>
"#,
                lane_pill_html(cfg, &t.group),
                t.id,
                escape_html(&task_display_name(t)),
                escape_html(&note)
            );
        }
        if queued_tasks.len() > MAX_INLINE_QUEUED {
            let _ = writeln!(
                out,
                r#"          <div class="drawer-foot">+ {} more queued tasks · inspect all with <span class="mono">jobshift list --state queued</span></div>"#,
                queued_tasks.len() - MAX_INLINE_QUEUED
            );
        }
        out.push_str("        </div>\n      </section>\n");
    }

    // 6. Failed (Last 24h vs Collapsed Older History)
    if !recent_failed.is_empty() || !older_failed.is_empty() {
        out.push_str("      <div class=\"stack-sm\">\n");
        if !recent_failed.is_empty() {
            let _ = write!(
                out,
                r#"        <section class="card card-error" aria-labelledby="failed-title">
          <div class="sec-head">
            <div class="sec-title-wrap">
              <span class="dot tone-error"></span>
              <h2 id="failed-title" class="sec-title tone-error">Failed · Last 24 Hours</h2>
            </div>
            <span class="sec-count tone-error tabular">{}</span>
          </div>
          <div class="rows">
"#,
                recent_failed.len()
            );
            for t in recent_failed.iter().take(MAX_INLINE_RECENT_FAILED) {
                let ago = format_age_short(t.end.as_deref(), input.now_secs as i64);
                let detail = match &t.result {
                    Some(TaskResult::Failed(d)) if !d.is_empty() => format!("{} · {}", d, ago),
                    _ => format!("failed · {ago}"),
                };
                let _ = write!(
                    out,
                    r#"            <div class="row">
              <div class="row-main">
                <div class="row-top">
                  {}
                  <span class="tid mono">#{}</span>
                  <span class="tname">{}</span>
                </div>
                <div class="tmeta">{}</div>
              </div>
              <code class="cmd-chip mono">jobshift log {}</code>
            </div>
"#,
                    lane_pill_html(cfg, &t.group),
                    t.id,
                    escape_html(&task_display_name(t)),
                    escape_html(&detail),
                    t.id
                );
            }
            out.push_str("          </div>\n        </section>\n");
            if recent_failed.len() > MAX_INLINE_RECENT_FAILED {
                let overflow = &recent_failed[MAX_INLINE_RECENT_FAILED..];
                let _ = write!(
                    out,
                    r#"        <details class="drawer">
          <summary>
            <span class="summary-lead">
              {CHEVRON_SVG}
              <span class="muted">More failures from last 24h</span>
            </span>
            <span class="pill pill-error tabular">+{} more</span>
          </summary>
          <div class="drawer-body rows">
"#,
                    overflow.len()
                );
                for t in overflow.iter().take(MAX_DRAWER_ITEMS) {
                    let ago = format_age_short(t.end.as_deref(), input.now_secs as i64);
                    let _ = write!(
                        out,
                        r#"            <div class="row row-compact">
              <div class="row-top">
                <span class="tid mono">#{}</span>
                <span class="tname-sm">{}</span>
                <span class="tmeta">· {}</span>
              </div>
              <code class="cmd-chip mono">jobshift log {}</code>
            </div>
"#,
                        t.id,
                        escape_html(&task_display_name(t)),
                        escape_html(&ago),
                        t.id
                    );
                }
                if overflow.len() > MAX_DRAWER_ITEMS {
                    let _ = writeln!(
                        out,
                        r#"            <div class="drawer-foot">+ {} more · inspect all with <span class="mono">jobshift list --state failed</span></div>"#,
                        overflow.len() - MAX_DRAWER_ITEMS
                    );
                }
                out.push_str("          </div>\n        </details>\n");
            }
        }

        if !older_failed.is_empty() {
            let _ = write!(
                out,
                r#"        <details class="drawer">
          <summary>
            <span class="summary-lead">
              {CHEVRON_SVG}
              <span class="muted">Older failed history (&gt;24h)</span>
            </span>
            <span class="pill pill-muted tabular">{} historical</span>
          </summary>
          <div class="drawer-body rows">
"#,
                older_failed.len()
            );
            for t in older_failed.iter().take(MAX_DRAWER_ITEMS) {
                let ago = format_age_short(t.end.as_deref(), input.now_secs as i64);
                let _ = write!(
                    out,
                    r#"            <div class="row row-compact">
              <div class="row-top">
                <span class="tid mono">#{}</span>
                <span class="tname-sm">{}</span>
                <span class="tmeta">· {}</span>
              </div>
              <code class="cmd-chip mono">jobshift log {}</code>
            </div>
"#,
                    t.id,
                    escape_html(&task_display_name(t)),
                    escape_html(&ago),
                    t.id
                );
            }
            let extra = older_failed.len().saturating_sub(MAX_DRAWER_ITEMS);
            let _ = write!(
                out,
                r#"            <div class="drawer-foot">{}Prune finished/old entries anytime with <span class="mono">pueue clean</span></div>
          </div>
        </details>
"#,
                if extra > 0 {
                    format!("+ {extra} more historical failures · ")
                } else {
                    String::new()
                }
            );
        }
        out.push_str("      </div>\n");
    }

    out.push_str(
        r#"    </main>

    <footer class="page-foot">
      <span>Generated by <span class="mono">jobshift status --format html</span></span>
      <span>Zero-JS static snapshot · CLI: <span class="mono">jobshift watch</span></span>
    </footer>
  </div>
</body>
</html>
"#,
    );

    out
}

fn describe_governor_state(
    cfg: &Config,
    input: &HtmlRenderInput,
    priority_tasks: &[&Task],
    bg_slots: usize,
    bg_paused: usize,
    evicted_count: usize,
) -> (String, &'static str, String, String) {
    let Some(ref gov) = input.governor else {
        return (
            "DAEMON STOPPED".to_string(),
            "pill-error",
            "jobshiftd has not written a status report yet".to_string(),
            "Queue tasks are still shown below, but automatic scaling, memory eviction, and game preemption require `systemctl --user start jobshiftd`.".to_string(),
        );
    };

    if let Some(age) = input.governor_stale_seconds {
        return (
            "DAEMON STALE".to_string(),
            "pill-warning",
            format!("Last governor update was {}m ago", age / 60),
            format!(
                "Last recorded mode was `{}` ({}). Check `systemctl --user status jobshiftd`.",
                gov.mode, gov.reason
            ),
        );
    }

    match gov.mode.as_str() {
        "game" => {
            let game_desc = if let Some(ref g) = input.detected_game {
                format!("Game detected ({g}) — background queue stepped aside")
            } else if input.game_hold_active {
                "Game exited — waiting for settle before resuming queue".to_string()
            } else {
                "Game Guard is holding the background queue".to_string()
            };
            let why = format!(
                "Background CPU and GPU tasks are paused and GPU VRAM is cleared so gameplay gets full performance. Jobs resume automatically {}s after the game exits.",
                cfg.game.resume_after_seconds
            );
            ("GAME GUARD".to_string(), "pill-info", game_desc, why)
        }
        "priority" => {
            let lead_name = priority_tasks
                .first()
                .map(|t| format!("#{} ({})", t.id, task_display_name(t)))
                .unwrap_or_else(|| gov.reason.clone());
            let headline = format!("Priority job {lead_name} is bumping background work");
            let cap = gov
                .memory_high
                .as_deref()
                .unwrap_or(&cfg.memory_high.priority);
            let mut why = format!(
                "Running in `{}`. Background CPU is capped at {bg_slots}/{} slots and `{}` MemoryHigh is tightened to {cap}.",
                cfg.slices.priority, cfg.slots.idle, cfg.slices.batch
            );
            if bg_paused > 0 {
                let _ = write!(
                    why,
                    " {bg_paused} background {} SIGSTOP-paused until priority work finishes.",
                    if bg_paused == 1 {
                        "task is"
                    } else {
                        "tasks are"
                    }
                );
            }
            ("PRIORITY".to_string(), "pill-amber", headline, why)
        }
        "active" => {
            let headline = if gov.reason.starts_with("manual override") {
                format!(
                    "Manual low-speed mode active ({bg_slots}/{} CPU slots)",
                    cfg.slots.idle
                )
            } else {
                format!(
                    "Desktop active — background capped at {bg_slots}/{} CPU slots",
                    cfg.slots.idle
                )
            };
            let cap = gov
                .memory_high
                .as_deref()
                .unwrap_or(&cfg.memory_high.active);
            let why = format!(
                "Reason: {}. Batch RAM ceiling is {cap} so interactive desktop work stays responsive; full {}-slot speed engages after {}s idle.",
                gov.reason, cfg.slots.idle, cfg.active_within_seconds
            );
            ("ACTIVE DESKTOP".to_string(), "pill-success", headline, why)
        }
        "idle" => {
            let hot = cfg.thermal.enabled
                && gov
                    .max_temp_c
                    .is_some_and(|t| t >= cfg.thermal.throttle_above_c);
            let battery = cfg.power.throttle_on_battery && gov.on_battery;
            let shrunk = bg_slots < cfg.slots.idle;

            if battery {
                (
                    "IDLE · BATTERY".to_string(),
                    "pill-warning",
                    format!("On battery power — background CPU capped at {bg_slots} slot(s)"),
                    format!(
                        "Reason: {}. Power guard limits background concurrency while unplugged; full speed resumes on AC power.",
                        gov.reason
                    ),
                )
            } else if hot {
                (
                    "IDLE · THERMAL".to_string(),
                    "pill-warning",
                    format!(
                        "Thermal throttle ({:.1}°C) — background CPU reduced to {bg_slots}/{} slots",
                        gov.max_temp_c.unwrap_or(0.0),
                        cfg.slots.idle
                    ),
                    format!(
                        "Temperature crossed {:.0}°C; slots stay reduced until temps cool below {:.0}°C.",
                        cfg.thermal.throttle_above_c, cfg.thermal.resume_below_c
                    ),
                )
            } else if shrunk {
                let mut why = format!(
                    "Reason: {}. Idle normally allows {} CPU slots ({} batch cap), but host MemAvailable is {:.1} GB so the RAM guard holds {bg_slots} active slot(s)",
                    gov.reason,
                    cfg.slots.idle,
                    gov.memory_high.as_deref().unwrap_or(&cfg.memory_high.idle),
                    gov.available_gb
                );
                if bg_paused > 0 || evicted_count > 0 {
                    let _ = write!(
                        why,
                        " ({bg_paused} paused, {evicted_count} stashed to requeue automatically as memory frees)"
                    );
                }
                why.push('.');
                (
                    "IDLE · RAM SHRUNK".to_string(),
                    "pill-warning",
                    format!(
                        "Desktop idle — RAM headroom holding CPU at {bg_slots}/{} slots",
                        cfg.slots.idle
                    ),
                    why,
                )
            } else {
                (
                    "IDLE".to_string(),
                    "pill-success",
                    format!("Desktop idle — full speed ({bg_slots} CPU slots available)"),
                    format!(
                        "Reason: {}. Batch slice ceiling is {} with {:.1} GB host RAM available.",
                        gov.reason,
                        gov.memory_high.as_deref().unwrap_or(&cfg.memory_high.idle),
                        gov.available_gb
                    ),
                )
            }
        }
        other => (
            other.to_ascii_uppercase(),
            "pill-muted",
            format!("Governor mode: {other}"),
            gov.reason.clone(),
        ),
    }
}

fn describe_pause_reason(
    input: &HtmlRenderInput,
    priority_tasks: &[&Task],
    bg_group_paused: bool,
    gpu_group_paused: bool,
) -> String {
    let mode = input
        .governor
        .as_ref()
        .map(|g| g.mode.as_str())
        .unwrap_or("");
    if mode == "game" || bg_group_paused || gpu_group_paused {
        if let Some(ref g) = input.detected_game {
            return format!("Paused by Game Guard ({g}) · auto-resumes after exit");
        }
        return "Paused by Game Guard · auto-resumes after exit".to_string();
    }
    if mode == "priority" {
        if let Some(t) = priority_tasks.first() {
            return format!(
                "Paused (SIGSTOP) for priority #{} ({})",
                t.id,
                task_display_name(t)
            );
        }
        return "Paused (SIGSTOP) to make room for priority work".to_string();
    }
    if input.governor.as_ref().is_some_and(|g| g.on_battery) {
        return "Paused (SIGSTOP) while on battery power".to_string();
    }
    "Paused (SIGSTOP) by governor to preserve RAM / CPU headroom".to_string()
}

fn build_slot_pips(
    running: usize,
    paused: usize,
    current_limit: usize,
    max_slots: usize,
    run_class: &'static str,
) -> Vec<&'static str> {
    let total = max_slots.max(current_limit).max(running + paused).max(1);
    let cap = total.min(16);
    let mut pips = Vec::with_capacity(cap);
    pips.extend(std::iter::repeat_n(run_class, running.min(cap)));
    let paused_n = paused.min(cap.saturating_sub(pips.len()));
    pips.extend(std::iter::repeat_n("slot-paused", paused_n));
    let open_target = current_limit.min(cap).saturating_sub(pips.len());
    pips.extend(std::iter::repeat_n("slot-open", open_target));
    pips.resize(cap, "slot-yielded");
    pips
}

#[allow(clippy::too_many_arguments)]
fn write_lane_card(
    out: &mut String,
    title: &str,
    slice: &str,
    count_label: &str,
    max_if_throttled: Option<usize>,
    tone_class: &str,
    pips: &[&str],
    note: &str,
) {
    let _ = write!(
        out,
        r#"
        <div class="lane-card">
          <div class="lane-top">
            <div>
              <div class="lane-name">{}</div>
              <div class="lane-slice mono">{}</div>
            </div>
            <div class="lane-count tabular {tone_class}">{}{}</div>
          </div>
          <div class="pips" aria-hidden="true">"#,
        escape_html(title),
        escape_html(slice),
        escape_html(count_label),
        max_if_throttled
            .map(|m| format!(r#" <span class="lane-of">(of {m})</span>"#))
            .unwrap_or_default()
    );
    for pip in pips {
        let _ = write!(out, r#"<span class="pip {pip}"></span>"#);
    }
    let _ = write!(
        out,
        r#"</div>
          <div class="lane-note">{}</div>
        </div>"#,
        escape_html(note)
    );
}

fn write_telemetry_cells(out: &mut String, cfg: &Config, input: &HtmlRenderInput) {
    let gov = input.governor.as_ref();

    // 1. Host RAM + Batch Cap
    let avail = gov.map(|g| g.available_gb).unwrap_or(0.0);
    let batch_gb = gov.map(|g| g.batch_gb).unwrap_or(0.0);
    let cap = gov
        .and_then(|g| g.memory_high.as_deref())
        .unwrap_or(&cfg.memory_high.idle);
    let (ram_val, ram_pct, ram_tone, ram_sub) = if input.total_ram_gb > 0.1 {
        let used = (input.total_ram_gb - avail).max(0.0);
        let pct = ((used / input.total_ram_gb) * 100.0).clamp(0.0, 100.0);
        let tone = if avail < cfg.evict.below_available_gb {
            "bar-error"
        } else if avail < cfg.memory.shrink_below_available_gb * 2.5 {
            "bar-warning"
        } else {
            "bar-success"
        };
        (
            format!("{used:.1} / {:.1} GB", input.total_ram_gb),
            pct,
            tone,
            format!("{avail:.1} GB free · batch {batch_gb:.1} / {cap}"),
        )
    } else {
        (
            format!("{avail:.1} GB free"),
            30.0,
            "bar-success",
            format!("batch {batch_gb:.1} GB (cap {cap})"),
        )
    };
    write_meter_cell(out, "Host RAM", &ram_val, ram_pct, ram_tone, &ram_sub);

    // 2. GPU VRAM
    let (vram_val, vram_pct, vram_tone, vram_sub) = match input.vram {
        Some(ref v) if v.total_bytes > 0 => {
            let gb = 1024_f64 * 1024.0 * 1024.0;
            let used = v.used_bytes as f64 / gb;
            let total = v.total_bytes as f64 / gb;
            let pct = ((used / total) * 100.0).clamp(0.0, 100.0);
            let tone = if pct >= 85.0 {
                "bar-warning"
            } else if pct >= 40.0 {
                "bar-info"
            } else {
                "bar-success"
            };
            (
                format!("{used:.1} / {total:.1} GB"),
                pct,
                tone,
                format!("{} · {:.0}% used", v.provider, pct),
            )
        }
        _ => (
            "—".to_string(),
            0.0,
            "bar-muted",
            "No GPU VRAM sensor".to_string(),
        ),
    };
    write_meter_cell(out, "GPU VRAM", &vram_val, vram_pct, vram_tone, &vram_sub);

    // 3. PSI Stall
    let batch_psi = gov.map(|g| g.batch_stalled).unwrap_or(0.0);
    let host_psi = gov.and_then(|g| g.machine_stalled).unwrap_or(0.0);
    let worst_psi = batch_psi.max(host_psi);
    let psi_tone = if host_psi >= cfg.evict.above_pressure {
        "bar-error"
    } else if batch_psi >= cfg.memory.shrink_above_pressure / 2.0 {
        "bar-warning"
    } else {
        "bar-success"
    };
    let psi_sub = if worst_psi < 1.0 {
        "No memory thrashing".to_string()
    } else {
        "Batch / Host mem stall".to_string()
    };
    write_meter_cell(
        out,
        "PSI Stall",
        &format!("{batch_psi:.1}% / {host_psi:.1}%"),
        worst_psi.clamp(0.0, 100.0),
        psi_tone,
        &psi_sub,
    );

    // 4. Thermal & Power
    let temp = gov.and_then(|g| g.max_temp_c);
    let on_battery = gov.is_some_and(|g| g.on_battery);
    let (temp_val, temp_pct, temp_tone, temp_sub) = match temp {
        Some(t) => {
            let tone = if cfg.thermal.enabled && t >= cfg.thermal.throttle_above_c {
                "bar-error"
            } else if cfg.thermal.enabled && t >= cfg.thermal.resume_below_c {
                "bar-warning"
            } else {
                "bar-success"
            };
            let power = if on_battery {
                "Battery (throttled)"
            } else {
                "AC power · nominal"
            };
            (
                format!("{t:.1}°C"),
                t.clamp(0.0, 100.0),
                tone,
                power.to_string(),
            )
        }
        None => (
            if on_battery { "Battery" } else { "AC" }.to_string(),
            if on_battery { 50.0 } else { 15.0 },
            if on_battery {
                "bar-warning"
            } else {
                "bar-success"
            },
            "No hwmon thermal sensor".to_string(),
        ),
    };
    write_meter_cell(
        out,
        "Thermal & Power",
        &temp_val,
        temp_pct,
        temp_tone,
        &temp_sub,
    );
}

fn write_meter_cell(
    out: &mut String,
    label: &str,
    value: &str,
    pct: f64,
    bar_class: &str,
    sub: &str,
) {
    let width = if pct <= 0.0 {
        0.0
    } else {
        pct.clamp(3.0, 100.0)
    };
    let _ = write!(
        out,
        r#"
        <div class="meter-cell">
          <div class="meter-label">{}</div>
          <div class="meter-val tabular">{}</div>
          <div class="meter-track"><div class="meter-fill {bar_class}" style="width: {width:.0}%;"></div></div>
          <div class="meter-sub">{}</div>
        </div>"#,
        escape_html(label),
        escape_html(value),
        escape_html(sub)
    );
}

fn lane_pill_html(cfg: &Config, group: &str) -> String {
    let cls = if cfg.groups.is_priority_group(group) {
        "pill-amber"
    } else if group == cfg.groups.gpu {
        "pill-info"
    } else {
        "pill-muted"
    };
    format!(
        r#"<span class="pill {cls}"><span class="dot"></span>{}</span>"#,
        escape_html(group)
    )
}

fn task_display_name(task: &Task) -> String {
    if !task.label.trim().is_empty() {
        return task.label.trim().to_string();
    }
    if !task.command.trim().is_empty() {
        return truncate_chars(task.command.trim(), 60);
    }
    format!("task-{}", task.id)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

pub(crate) fn is_within_window(iso: Option<&str>, now_secs: i64, window_secs: i64) -> bool {
    let Some(raw) = iso else {
        return false;
    };
    let Ok(dt) = DateTime::parse_from_rfc3339(raw) else {
        return false;
    };
    now_secs.saturating_sub(dt.timestamp()) <= window_secs
}

pub(crate) fn format_elapsed(start_iso: Option<&str>, now_secs: i64) -> Option<String> {
    let dt = DateTime::parse_from_rfc3339(start_iso?).ok()?;
    let secs = (now_secs - dt.timestamp()).max(0);
    Some(format_duration_compact(secs))
}

fn format_age_short(iso: Option<&str>, now_secs: i64) -> String {
    let Some(raw) = iso else {
        return "unknown time".to_string();
    };
    let Ok(dt) = DateTime::parse_from_rfc3339(raw) else {
        return "unknown time".to_string();
    };
    let secs = (now_secs - dt.timestamp()).max(0);
    if secs < 60 {
        "just now".to_string()
    } else {
        format!("{} ago", format_duration_compact(secs))
    }
}

pub(crate) fn format_duration_compact(secs: i64) -> String {
    if secs >= 86_400 {
        format!("{}d {}h", secs / 86_400, (secs % 86_400) / 3600)
    } else if secs >= 3600 {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

fn format_local_clock(unix_secs: u64) -> String {
    DateTime::<Utc>::from_timestamp(unix_secs as i64, 0)
        .map(|dt| dt.with_timezone(&Local).format("%H:%M").to_string())
        .unwrap_or_else(|| unix_secs.to_string())
}

fn format_rfc3339_short(iso: &str) -> String {
    DateTime::parse_from_rfc3339(iso)
        .map(|dt| dt.with_timezone(&Local).format("%b %-d %H:%M").to_string())
        .unwrap_or_else(|_| iso.to_string())
}

pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

const CHEVRON_SVG: &str = r#"<svg class="chevron" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4 6l4 4 4-4"/></svg>"#;

const PAGE_CSS: &str = r#"
:root {
  color-scheme: light dark;
  --bg: #f6f7f9;
  --card: #ffffff;
  --soft: #f0f2f5;
  --border: #dfe3ea;
  --border-sub: #eaedf2;
  --fg: #12151b;
  --muted: #5c6472;
  --success: #168049;
  --warning: #b57714;
  --error: #c93b37;
  --info: #1d6fd6;
  --amber: #b88224;
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: #0b0c0e;
    --card: #141518;
    --soft: #1a1c21;
    --border: #26282e;
    --border-sub: #1f2127;
    --fg: #edeff2;
    --muted: #9096a2;
    --success: #3fb67a;
    --warning: #e5a93c;
    --error: #e5534b;
    --info: #53a2f4;
    --amber: #d09f4b;
  }
}
* { box-sizing: border-box; }
body {
  margin: 0;
  background: var(--bg);
  color: var(--fg);
  font: 14px/1.5 ui-sans-serif, system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
  -webkit-font-smoothing: antialiased;
}
.shell { max-width: 820px; margin: 0 auto; padding: 28px 16px 48px; }
@media (min-width: 640px) { .shell { padding: 36px 24px 56px; } }
.tabular { font-variant-numeric: tabular-nums; }
.mono { font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; }
.muted { color: var(--muted); }

.page-head { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 14px; margin-bottom: 20px; }
.brand { display: flex; align-items: center; gap: 14px; min-width: 0; }
.brand-icon {
  width: 58px; height: 58px; flex-shrink: 0;
  display: flex; align-items: center; justify-content: center;
  border-radius: 14px;
  background: var(--card);
  border: 1px solid var(--border);
  color: var(--fg);
}
.brand-row { display: flex; align-items: baseline; gap: 8px; flex-wrap: wrap; }
h1 { margin: 0; font-size: 20px; font-weight: 650; letter-spacing: -0.02em; line-height: 1.2; }
.host { font-size: 12px; color: var(--muted); }
.sub { margin: 3px 0 0; font-size: 12px; color: var(--muted); }
.head-pills { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; }

.card { background: var(--card); border: 1px solid var(--border); border-radius: 12px; overflow: hidden; }
.card-amber { border-color: color-mix(in oklch, var(--amber) 48%, var(--border)); }
.card-error { border-color: color-mix(in oklch, var(--error) 42%, var(--border)); }
.gov-card { padding: 18px 20px; margin-bottom: 18px; }
.gov-head { display: flex; flex-wrap: wrap; align-items: center; gap: 10px; }
.gov-title { margin: 0; font-size: 15px; font-weight: 600; letter-spacing: -0.01em; }
.gov-why { margin: 8px 0 0; font-size: 13px; color: var(--muted); line-height: 1.55; }
.override-note {
  margin: 10px 0 0; padding: 8px 12px; border-radius: 8px;
  background: var(--soft); border: 1px solid var(--border-sub);
  font-size: 12px; color: var(--muted);
}

.lanes { display: grid; grid-template-columns: 1fr; gap: 10px; margin-top: 16px; }
@media (min-width: 640px) { .lanes { grid-template-columns: repeat(3, minmax(0, 1fr)); } }
.lane-card { background: var(--soft); border: 1px solid var(--border-sub); border-radius: 10px; padding: 11px 13px; }
.lane-top { display: flex; align-items: flex-start; justify-content: space-between; gap: 8px; }
.lane-name { font-size: 12px; font-weight: 600; }
.lane-slice { font-size: 11px; color: var(--muted); }
.lane-count { font-size: 12px; font-weight: 650; white-space: nowrap; }
.lane-of { font-weight: 400; color: var(--muted); }
.pips { display: flex; align-items: center; gap: 4px; margin-top: 9px; }
.pip { height: 7px; flex: 1; min-width: 8px; border-radius: 3px; }
.slot-run { background: var(--success); }
.slot-prio { background: var(--amber); }
.slot-gpu { background: var(--info); }
.slot-paused {
  background: repeating-linear-gradient(
    -45deg,
    color-mix(in oklch, var(--warning) 85%, transparent),
    color-mix(in oklch, var(--warning) 85%, transparent) 3px,
    color-mix(in oklch, var(--warning) 24%, transparent) 3px,
    color-mix(in oklch, var(--warning) 24%, transparent) 6px
  );
}
.slot-open { background: color-mix(in oklch, var(--muted) 22%, transparent); border: 1px solid var(--border); }
.slot-yielded { background: transparent; border: 1px dashed color-mix(in oklch, var(--muted) 45%, transparent); }
.lane-note { margin-top: 7px; font-size: 12px; color: var(--muted); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }

.pip-legend { display: flex; flex-wrap: wrap; gap: 14px; margin-top: 10px; font-size: 12px; color: var(--muted); }
.pip-legend span { display: inline-flex; align-items: center; gap: 6px; }
.swatch { display: inline-block; width: 14px; height: 7px; border-radius: 2px; }

.telemetry {
  display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 14px;
  margin-top: 16px; padding-top: 16px; border-top: 1px solid var(--border-sub);
}
@media (min-width: 640px) { .telemetry { grid-template-columns: repeat(4, minmax(0, 1fr)); } }
.meter-label { font-size: 12px; color: var(--muted); }
.meter-val { margin-top: 2px; font-size: 14px; font-weight: 600; }
.meter-track { height: 5px; margin-top: 7px; border-radius: 999px; background: color-mix(in oklch, var(--muted) 20%, transparent); overflow: hidden; }
.meter-fill { height: 100%; border-radius: 999px; }
.bar-success { background: var(--success); }
.bar-warning { background: var(--warning); }
.bar-error { background: var(--error); }
.bar-info { background: var(--info); }
.bar-muted { background: var(--muted); }
.meter-sub { margin-top: 5px; font-size: 12px; color: var(--muted); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }

.feed { display: flex; flex-direction: column; gap: 16px; }
.stack-sm { display: flex; flex-direction: column; gap: 10px; }

.sec-head {
  display: flex; align-items: center; justify-content: space-between; gap: 10px;
  padding: 12px 18px; border-bottom: 1px solid var(--border-sub);
}
.sec-head-amber { background: color-mix(in oklch, var(--amber) 8%, transparent); }
.sec-title-wrap { display: inline-flex; align-items: center; gap: 8px; }
.sec-title { margin: 0; font-size: 12px; font-weight: 650; text-transform: uppercase; letter-spacing: 0.06em; color: var(--muted); }
.sec-count { font-size: 12px; color: var(--muted); }

.rows > * + * { border-top: 1px solid var(--border-sub); }
.row { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 10px; padding: 13px 18px; }
.row-compact { padding: 10px 18px; font-size: 12px; }
.row-main { min-width: 0; flex: 1 1 240px; }
.row-top { display: flex; align-items: center; gap: 8px; min-width: 0; }
.row-right { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
.tid { font-size: 12px; color: var(--muted); flex-shrink: 0; }
.tname { font-size: 14px; font-weight: 500; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.tname-sm { font-size: 13px; font-weight: 500; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.tcmd { margin-top: 4px; font-size: 12px; color: var(--muted); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.tmeta { margin-top: 3px; font-size: 12px; color: var(--muted); }
.progress-note { font-size: 12px; color: var(--muted); }
.empty-row { padding: 18px; font-size: 13px; color: var(--muted); }

.pill {
  display: inline-flex; align-items: center; gap: 6px;
  font-size: 12px; line-height: 1; font-weight: 550;
  padding: 5px 10px; border-radius: 999px;
  border: 1px solid var(--border); background: var(--soft); color: var(--fg);
  white-space: nowrap; flex-shrink: 0;
}
.pill-muted { color: var(--muted); }
.pill-success { border-color: color-mix(in oklch, var(--success) 40%, transparent); background: color-mix(in oklch, var(--success) 13%, transparent); color: var(--success); }
.pill-warning { border-color: color-mix(in oklch, var(--warning) 44%, transparent); background: color-mix(in oklch, var(--warning) 14%, transparent); color: var(--warning); }
.pill-error { border-color: color-mix(in oklch, var(--error) 42%, transparent); background: color-mix(in oklch, var(--error) 12%, transparent); color: var(--error); }
.pill-info { border-color: color-mix(in oklch, var(--info) 42%, transparent); background: color-mix(in oklch, var(--info) 13%, transparent); color: var(--info); }
.pill-amber { border-color: color-mix(in oklch, var(--amber) 48%, transparent); background: color-mix(in oklch, var(--amber) 14%, transparent); color: var(--amber); }

.dot { width: 6px; height: 6px; border-radius: 999px; background: currentColor; flex-shrink: 0; }
.tone-success { color: var(--success); }
.tone-warning { color: var(--warning); }
.tone-error { color: var(--error); }
.tone-info { color: var(--info); }
.tone-amber { color: var(--amber); }
.tone-muted { color: var(--muted); }

.cmd-chip {
  font-size: 12px; padding: 4px 9px; border-radius: 6px;
  border: 1px solid var(--border); background: var(--soft); color: var(--muted);
  white-space: nowrap;
}

details.drawer { background: var(--card); border: 1px solid var(--border); border-radius: 12px; overflow: hidden; }
details.drawer > summary {
  list-style: none; display: flex; align-items: center; justify-content: space-between; gap: 12px;
  padding: 13px 18px; cursor: pointer; font-size: 13px; font-weight: 500; user-select: none;
}
details.drawer > summary::-webkit-details-marker { display: none; }
details.drawer > summary:hover { background: var(--soft); }
.summary-lead { display: inline-flex; align-items: center; gap: 9px; min-width: 0; }
.chevron { width: 14px; height: 14px; flex-shrink: 0; color: var(--muted); transform: rotate(-90deg); }
details.drawer[open] > summary .chevron { transform: rotate(0deg); }
.drawer-body { border-top: 1px solid var(--border-sub); }
.drawer-foot { padding: 11px 18px; font-size: 12px; color: var(--muted); }

@media (prefers-reduced-motion: no-preference) {
  .chevron { transition: transform 180ms ease; }
  details.drawer::details-content {
    interpolate-size: allow-keywords;
    overflow: clip;
    contain: layout;
    transition: block-size 220ms ease, content-visibility 220ms allow-discrete;
  }
}
details.drawer:not([open])::details-content { block-size: 0; }

.page-foot {
  margin-top: 28px; padding-top: 16px; border-top: 1px solid var(--border-sub);
  display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 8px;
  font-size: 12px; color: var(--muted);
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::GroupInfo;
    use crate::gpu::GpuVendor;
    use std::collections::BTreeMap;

    fn sample_groups() -> BTreeMap<String, GroupInfo> {
        let mut g = BTreeMap::new();
        g.insert(
            "cpu".into(),
            GroupInfo {
                status: GroupStatus::Running,
                parallel_tasks: 2,
            },
        );
        g.insert(
            "prio".into(),
            GroupInfo {
                status: GroupStatus::Running,
                parallel_tasks: 3,
            },
        );
        g.insert(
            "gpu".into(),
            GroupInfo {
                status: GroupStatus::Running,
                parallel_tasks: 1,
            },
        );
        g
    }

    fn make_task(id: usize, group: &str, state: TaskState, label: &str) -> Task {
        Task {
            id,
            group: group.into(),
            state,
            start: Some("2026-12-12T20:00:00Z".into()),
            end: None,
            priority: 0,
            deps: Vec::new(),
            label: label.into(),
            command: format!("run {label}"),
            enqueue_at: None,
            result: None,
        }
    }

    #[test]
    fn renders_priority_bumping_slot_pips_and_separates_recent_vs_older_failures() {
        let cfg = Config::default();
        let now = DateTime::parse_from_rfc3339("2026-12-12T22:00:00Z")
            .unwrap()
            .timestamp() as u64;

        let mut recent_fail = make_task(50, "prio", TaskState::Done, "recent-test");
        recent_fail.end = Some("2026-12-12T21:30:00Z".into());
        recent_fail.result = Some(TaskResult::Failed("Failed:1".into()));

        let mut old_fail = make_task(13, "cpu", TaskState::Done, "old-ocr");
        old_fail.end = Some("2026-11-20T10:00:00Z".into());
        old_fail.result = Some(TaskResult::Failed("Failed:1".into()));

        let mut evicted = make_task(944, "cpu", TaskState::Stashed, "mdz-PG069");
        evicted.start = None;

        let input = HtmlRenderInput {
            title: "JobShift".into(),
            hostname: "omarchy".into(),
            refresh_seconds: 30,
            now_secs: now,
            governor: Some(StatusReport {
                mode: "priority".into(),
                reason: "priority job e2e".into(),
                wanted: Some("priority".into()),
                updated: now,
                available_gb: 8.2,
                batch_gb: 5.4,
                batch_stalled: 0.4,
                machine_stalled: Some(0.0),
                slots: Some(2),
                running: Some(1),
                queued: Some(0),
                paused: vec![941],
                evicted: vec![944],
                memory_high: Some("8G".into()),
                backend_unresponsive: None,
                max_temp_c: Some(61.5),
                on_battery: false,
            }),
            governor_stale_seconds: None,
            override_active: None,
            snapshot: Some(QueueSnapshot {
                groups: sample_groups(),
                tasks: vec![
                    make_task(2411, "prio", TaskState::Running, "biblingo-e2e"),
                    make_task(943, "cpu", TaskState::Running, "mdz-PG068"),
                    make_task(941, "cpu", TaskState::Paused, "mdz-PG066"),
                    evicted,
                    recent_fail,
                    old_fail,
                ],
            }),
            total_ram_gb: 30.5,
            vram: Some(VramInfo {
                index: 0,
                vendor: GpuVendor::Amd,
                provider: "amd-sysfs".into(),
                dmem_region: None,
                total_bytes: 16 * 1024 * 1024 * 1024,
                used_bytes: 2 * 1024 * 1024 * 1024,
            }),
            detected_game: None,
            game_hold_active: false,
            progress_notes: HashMap::from([(943, "312/488 pages".into())]),
            servers: Vec::new(),
        };

        let html = render_status_html(&cfg, &input);
        assert!(html.contains("Priority · Bumping Background"));
        assert!(html.contains("biblingo-e2e"));
        assert!(html.contains("Stepped Aside · Paused by Governor"));
        assert!(html.contains("mdz-PG066"));
        assert!(html.contains("Evicted for RAM headroom"));
        assert!(html.contains("Failed · Last 24 Hours"));
        assert!(html.contains("jobshift log 50"));
        assert!(html.contains("Older failed history (&gt;24h)"));
        assert!(html.contains("jobshift log 13"));
        assert!(html.contains("slot-prio"));
        assert!(html.contains("slot-paused"));
        assert!(html.contains("slot-yielded"));
        assert!(html.contains("312/488 pages"));
        assert!(!html.contains("<script"));
    }

    #[test]
    fn escapes_untrusted_task_labels_and_commands() {
        let cfg = Config::default();
        let mut xss = make_task(1, "cpu", TaskState::Running, "<script>alert(1)</script>");
        xss.command = "echo \"<img onerror=x>\"".into();
        let input = HtmlRenderInput {
            title: "Job<Shift>".into(),
            hostname: "host\"1".into(),
            refresh_seconds: 0,
            now_secs: 1_700_000_000,
            governor: None,
            governor_stale_seconds: None,
            override_active: None,
            snapshot: Some(QueueSnapshot {
                groups: sample_groups(),
                tasks: vec![xss],
            }),
            total_ram_gb: 16.0,
            vram: None,
            detected_game: None,
            game_hold_active: false,
            progress_notes: HashMap::new(),
            servers: Vec::new(),
        };

        let html = render_status_html(&cfg, &input);
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("Job&lt;Shift&gt;"));
        assert!(!html.contains("http-equiv=\"refresh\""));
    }
}
