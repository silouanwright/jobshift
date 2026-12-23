use crate::backend::QueueBackend;
use crate::config::{Config, StatePaths, home_dir};
use crate::gpu::{GpuProvider, LinuxGpuProvider};
use crate::idle::{IdleProvider, LinuxIdleProvider};
use crate::service::config_root_dir;
use crate::system::{LinuxSystem, SystemInterface};
use serde::Serialize;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckItem {
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub checks: Vec<CheckItem>,
}

pub fn user_cgroup_has_dmem(controllers_text: &str) -> bool {
    controllers_text.split_whitespace().any(|c| c == "dmem")
}

pub fn dmem_subtree_ready(user_subtree: &str, slice_subtrees: &[&str]) -> bool {
    user_cgroup_has_dmem(user_subtree) && slice_subtrees.iter().all(|s| user_cgroup_has_dmem(s))
}

pub fn run_doctor<B: QueueBackend>(
    cfg: &Config,
    paths: &StatePaths,
    backend: &B,
    now_secs: u64,
) -> DoctorReport {
    let mut checks = Vec::new();
    let sys = LinuxSystem;

    // 1. pueue daemon reachability
    match backend.snapshot() {
        Ok(snap) => checks.push(CheckItem {
            name: "queue_backend".into(),
            status: CheckStatus::Pass,
            detail: format!(
                "pueued reachable ({} groups, {} tasks)",
                snap.groups.len(),
                snap.tasks.len()
            ),
            fix: None,
        }),
        Err(e) => checks.push(CheckItem {
            name: "queue_backend".into(),
            status: CheckStatus::Fail,
            detail: format!("pueued unreachable: {e}"),
            fix: Some("systemctl --user enable --now pueued.service".into()),
        }),
    }

    // 2. pueued outside batch.slice
    checks.push(check_pueued_slice(&cfg.slices.batch));

    // 3. pueue.yml shell_command wiring
    checks.push(check_pueue_shell_command());

    // 4. systemd user slices + cgroups v2
    checks.push(check_systemd_slices(cfg));

    // 5. Kernel PSI
    if Path::new("/proc/pressure/memory").exists() {
        let mem = sys.memory_metrics(&cfg.slices.batch);
        checks.push(CheckItem {
            name: "kernel_psi".into(),
            status: CheckStatus::Pass,
            detail: format!(
                "/proc/pressure/memory readable ({:.1} GB RAM available, {:.1}% machine stall)",
                mem.available_gb, mem.system_pressure_avg10
            ),
            fix: None,
        });
    } else {
        checks.push(CheckItem {
            name: "kernel_psi".into(),
            status: CheckStatus::Warn,
            detail: "/proc/pressure/memory not available (boot kernel with psi=1)".into(),
            fix: Some("Add psi=1 to kernel cmdline for PSI memory eviction".into()),
        });
    }

    // 6. GPU VRAM visibility + kernel dmem cgroup
    let gpu = LinuxGpuProvider::new(cfg.gpu.clone());
    match gpu.vram() {
        Some(v) => {
            let gb = 1024_f64 * 1024.0 * 1024.0;
            let has_root_dmem = Path::new("/sys/fs/cgroup/dmem.capacity").exists();
            let uid = LinuxSystem::uid();
            let user_cgroup =
                format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service");
            let user_controllers =
                fs::read_to_string(format!("{user_cgroup}/cgroup.controllers")).unwrap_or_default();
            let user_subtree = fs::read_to_string(format!("{user_cgroup}/cgroup.subtree_control"))
                .unwrap_or_default();
            let mut slice_subtrees = Vec::new();
            for slice in [&cfg.slices.batch, &cfg.slices.priority] {
                let slice_dir = Path::new(&user_cgroup).join(slice);
                if slice_dir.is_dir() {
                    slice_subtrees.push(
                        fs::read_to_string(slice_dir.join("cgroup.subtree_control"))
                            .unwrap_or_default(),
                    );
                }
            }
            let slice_refs: Vec<&str> = slice_subtrees.iter().map(String::as_str).collect();
            let dmem_delegated = has_root_dmem && user_cgroup_has_dmem(&user_controllers);
            let slices_ready = dmem_subtree_ready(&user_subtree, &slice_refs);
            let (status, dmem_note, fix) = if has_root_dmem && dmem_delegated && slices_ready {
                (CheckStatus::Pass, ", kernel dmem delegated", None)
            } else if has_root_dmem && dmem_delegated {
                (
                    CheckStatus::Warn,
                    ", kernel dmem delegated to user@.service but not enabled in slice subtree_control",
                    Some("Restart jobshiftd (systemctl --user restart jobshiftd.service) to propagate +dmem into batch.slice/prio.slice".into()),
                )
            } else if has_root_dmem {
                (
                    CheckStatus::Warn,
                    ", kernel dmem present but not delegated to user@.service",
                    Some("Install /etc/systemd/system/user@.service.d/40-jobshift-dmem.conf with ExecStartPre=-+/bin/sh -c \"echo +dmem | tee /sys/fs/cgroup/cgroup.subtree_control /sys/fs/cgroup/user.slice/cgroup.subtree_control /sys/fs/cgroup/user.slice/user-%i.slice/cgroup.subtree_control /sys/fs/cgroup/user.slice/user-%i.slice/user@%i.service/cgroup.subtree_control >/dev/null\" and run sudo systemctl daemon-reload (systemd 262 ignores Delegate=... dmem)".into()),
                )
            } else {
                (CheckStatus::Pass, "", None)
            };
            checks.push(CheckItem {
                name: "gpu_vram".into(),
                status,
                detail: format!(
                    "{}: {:.1} / {:.1} GB used{dmem_note}",
                    v.provider,
                    v.used_bytes as f64 / gb,
                    v.total_bytes as f64 / gb
                ),
                fix,
            });
        }
        None => checks.push(CheckItem {
            name: "gpu_vram".into(),
            status: CheckStatus::Warn,
            detail: "no supported AMD sysfs or NVIDIA GPU detected (CPU-only mode)".into(),
            fix: None,
        }),
    }

    // 7. Idle provider
    let mut idle = LinuxIdleProvider::new(cfg.idle.provider.clone(), paths.clone(), now_secs);
    let obs = idle.observe(cfg.active_within_seconds, now_secs);
    let idle_status = if obs.source.starts_with("none") {
        CheckStatus::Warn
    } else {
        CheckStatus::Pass
    };
    checks.push(CheckItem {
        name: "idle_provider".into(),
        status: idle_status,
        detail: format!("source: {} (active={})", obs.source, obs.active),
        fix: if idle_status == CheckStatus::Warn {
            Some("Configure hypridle/swayidle to call `jobshift signal idle|active`, or set [idle] provider = \"headless\"".into())
        } else {
            None
        },
    });

    // 8. jobshiftd service + fresh status.json
    let active = sys.is_user_service_active("jobshiftd.service");
    let status_age = fs::read_to_string(paths.status())
        .ok()
        .and_then(|s| serde_json::from_str::<crate::governor::StatusReport>(&s).ok())
        .map(|r| now_secs.saturating_sub(r.updated));
    match (active, status_age) {
        (true, Some(age)) if age <= 60 => checks.push(CheckItem {
            name: "jobshiftd".into(),
            status: CheckStatus::Pass,
            detail: format!("jobshiftd.service active (status updated {age}s ago)"),
            fix: None,
        }),
        (true, Some(age)) => checks.push(CheckItem {
            name: "jobshiftd".into(),
            status: CheckStatus::Warn,
            detail: format!("jobshiftd.service active but status is {age}s old"),
            fix: Some("journalctl --user -u jobshiftd -n 30".into()),
        }),
        (true, None) => checks.push(CheckItem {
            name: "jobshiftd".into(),
            status: CheckStatus::Warn,
            detail: "jobshiftd.service active, awaiting first status write".into(),
            fix: None,
        }),
        (false, _) => checks.push(CheckItem {
            name: "jobshiftd".into(),
            status: CheckStatus::Fail,
            detail: "jobshiftd.service is not running".into(),
            fix: Some("jobshift service install --enable".into()),
        }),
    }

    let ok = checks.iter().all(|c| c.status != CheckStatus::Fail);
    DoctorReport { ok, checks }
}

fn check_pueued_slice(batch_slice: &str) -> CheckItem {
    let out = Command::new("pgrep").args(["-x", "pueued"]).output();
    let Ok(out) = out else {
        return CheckItem {
            name: "pueued_slice".into(),
            status: CheckStatus::Warn,
            detail: "could not inspect pueued process".into(),
            fix: None,
        };
    };
    let pid = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if pid.is_empty() {
        return CheckItem {
            name: "pueued_slice".into(),
            status: CheckStatus::Warn,
            detail: "pueued process not found".into(),
            fix: Some("systemctl --user start pueued.service".into()),
        };
    }
    let cgroup = fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
    if cgroup.contains(&format!("/{batch_slice}/")) {
        CheckItem {
            name: "pueued_slice".into(),
            status: CheckStatus::Fail,
            detail: format!(
                "pueued (pid {pid}) is running inside {batch_slice}; memory ceilings can stall the daemon"
            ),
            fix: Some(
                "Run `jobshift service install` and restart pueued.service outside batch.slice"
                    .into(),
            ),
        }
    } else {
        CheckItem {
            name: "pueued_slice".into(),
            status: CheckStatus::Pass,
            detail: format!("pueued (pid {pid}) runs outside {batch_slice}"),
            fix: None,
        }
    }
}

fn check_pueue_shell_command() -> CheckItem {
    let pueue_cfg = config_root_dir().join("pueue/pueue.yml");
    let Ok(text) = fs::read_to_string(&pueue_cfg) else {
        return CheckItem {
            name: "pueue_shell_command".into(),
            status: CheckStatus::Warn,
            detail: format!("{} not found", pueue_cfg.display()),
            fix: Some("Configure daemon.shell_command to call `jobshift exec --dispatch`".into()),
        };
    };
    if text.contains("jobshift") && text.contains("--dispatch") {
        CheckItem {
            name: "pueue_shell_command".into(),
            status: CheckStatus::Pass,
            detail: "pueue.yml routes tasks through `jobshift exec --dispatch`".into(),
            fix: None,
        }
    } else if text.contains("batch-run") {
        CheckItem {
            name: "pueue_shell_command".into(),
            status: CheckStatus::Pass,
            detail: "pueue.yml routes tasks through legacy `batch-run` shim".into(),
            fix: None,
        }
    } else {
        CheckItem {
            name: "pueue_shell_command".into(),
            status: CheckStatus::Warn,
            detail: "pueue.yml shell_command does not reference jobshift".into(),
            fix: Some("Run `jobshift service render` and update daemon.shell_command in ~/.config/pueue/pueue.yml".into()),
        }
    }
}

fn check_systemd_slices(cfg: &Config) -> CheckItem {
    let user_dir = home_dir().join(".config/systemd/user");
    let batch_unit = user_dir.join(&cfg.slices.batch);
    let prio_unit = user_dir.join(&cfg.slices.priority);
    let cgroup_v2 = Path::new("/sys/fs/cgroup/cgroup.controllers").exists();
    if cgroup_v2 && batch_unit.exists() && prio_unit.exists() {
        CheckItem {
            name: "systemd_slices".into(),
            status: CheckStatus::Pass,
            detail: format!(
                "cgroups v2 active; {} and {} installed",
                cfg.slices.batch, cfg.slices.priority
            ),
            fix: None,
        }
    } else if !cgroup_v2 {
        CheckItem {
            name: "systemd_slices".into(),
            status: CheckStatus::Fail,
            detail: "cgroups v2 unified hierarchy not detected".into(),
            fix: None,
        }
    } else {
        CheckItem {
            name: "systemd_slices".into(),
            status: CheckStatus::Warn,
            detail: format!(
                "missing slice unit(s): {} or {}",
                batch_unit.display(),
                prio_unit.display()
            ),
            fix: Some("jobshift service install".into()),
        }
    }
}

pub fn format_doctor_report(report: &DoctorReport, mut w: impl Write) -> crate::error::Result<()> {
    for item in &report.checks {
        let tag = match item.status {
            CheckStatus::Pass => "PASS",
            CheckStatus::Warn => "WARN",
            CheckStatus::Fail => "FAIL",
        };
        writeln!(w, "[{tag}] {}: {}", item.name, item.detail)?;
        if let Some(ref fix) = item.fix {
            writeln!(w, "       fix: {fix}")?;
        }
    }
    writeln!(
        w,
        "summary: {}",
        if report.ok {
            "all required checks passed"
        } else {
            "one or more required checks failed"
        }
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_doctor_report_cleanly() -> crate::error::Result<()> {
        let report = DoctorReport {
            ok: false,
            checks: vec![
                CheckItem {
                    name: "kernel_psi".into(),
                    status: CheckStatus::Pass,
                    detail: "ok".into(),
                    fix: None,
                },
                CheckItem {
                    name: "jobshiftd".into(),
                    status: CheckStatus::Fail,
                    detail: "stopped".into(),
                    fix: Some("jobshift service install --enable".into()),
                },
            ],
        };
        let mut buf = Vec::new();
        format_doctor_report(&report, &mut buf)?;
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("[PASS] kernel_psi: ok"));
        assert!(out.contains("[FAIL] jobshiftd: stopped"));
        assert!(out.contains("fix: jobshift service install --enable"));
        Ok(())
    }

    #[test]
    fn detects_dmem_controller_delegation() {
        assert!(user_cgroup_has_dmem("cpu memory pids dmem\n"));
        assert!(!user_cgroup_has_dmem("cpu memory pids\n"));
        assert!(!user_cgroup_has_dmem("cpu dmem_other\n"));
        assert!(dmem_subtree_ready(
            "cpu memory pids dmem\n",
            &["memory pids dmem\n", "dmem\n"]
        ));
        assert!(!dmem_subtree_ready(
            "cpu memory pids\n",
            &["memory pids dmem\n"]
        ));
        assert!(!dmem_subtree_ready(
            "cpu memory pids dmem\n",
            &["memory pids\n"]
        ));
    }
}
