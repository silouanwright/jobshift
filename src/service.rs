use crate::config::{Config, home_dir};
use crate::error::{Error, Result};
use crate::system::LinuxSystem;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedUnit {
    pub relative_path: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallReport {
    pub written_units: Vec<PathBuf>,
    pub pueue_updated: bool,
    pub daemon_reloaded: bool,
    pub service_enabled: bool,
}

pub fn render_systemd_units(cfg: &Config, binary_path: &str) -> Vec<RenderedUnit> {
    let prio_group = cfg.groups.primary_priority_group();
    let batch_slice = format!(
        "[Unit]\nDescription=JobShift background batch jobs: capped memory, idle CPU weight\n\n[Slice]\nCPUWeight=idle\nMemoryHigh={}\nMemoryMax={}\nMemorySwapMax={}\n",
        cfg.memory_high.idle, cfg.slices.batch_memory_max, cfg.slices.batch_memory_swap_max
    );

    let prio_slice = format!(
        "[Unit]\nDescription=JobShift priority jobs: normal CPU weight, protected memory ceiling\n\n[Slice]\nCPUWeight={}\nMemoryHigh={}\n",
        cfg.prio_cpu_weight.normal, cfg.slices.priority_memory_high
    );

    let serve_slice = format!(
        "[Unit]\nDescription=JobShift managed dev/preview servers: isolated from batch.slice with TTL auto-expiry\n\n[Slice]\nCPUWeight={}\nMemoryHigh={}\n",
        cfg.prio_cpu_weight.normal, cfg.slices.serve_memory_high
    );

    let pueued_dropin = format!(
        "# Keep pueued outside {} so task memory ceilings cannot throttle the queue daemon.\n[Service]\nMemoryMin=64M\nExecStartPost=-/bin/sh -c 'sleep 1; pueue group add {} -p {}; pueue group add {} -p {}; pueue group add {} -p {}; pueue parallel {} -g {}; pueue parallel {} -g {}; pueue parallel {} -g {}; pueue parallel {} -g {}'\nExecStart=\nExecStart=/usr/bin/pueued\n",
        cfg.slices.batch,
        cfg.groups.gpu,
        cfg.groups.gpu_slots,
        cfg.groups.background,
        cfg.slots.idle,
        prio_group,
        cfg.groups.priority_slots,
        cfg.groups.gpu_slots,
        cfg.groups.gpu,
        cfg.groups.priority_slots,
        prio_group,
        cfg.slots.idle,
        cfg.groups.background,
        cfg.groups.default_slots,
        cfg.groups.default,
    );

    let daemon_service = format!(
        "[Unit]\nDescription=JobShift desktop-aware job governor, game preemption, and boot recovery\nAfter=pueued.service graphical-session.target\n\n[Service]\nExecStartPre=-{binary_path} recover\nExecStart={binary_path} daemon\nExecStopPost={binary_path} release\nRestart=always\nRestartSec=5\nEnvironment=PATH=%h/.local/bin:/usr/local/bin:/usr/bin:/bin\n\n[Install]\nWantedBy=default.target\n"
    );

    vec![
        RenderedUnit {
            relative_path: format!("systemd/user/{}", cfg.slices.batch),
            content: batch_slice,
        },
        RenderedUnit {
            relative_path: format!("systemd/user/{}", cfg.slices.priority),
            content: prio_slice,
        },
        RenderedUnit {
            relative_path: format!("systemd/user/{}", cfg.slices.serve),
            content: serve_slice,
        },
        RenderedUnit {
            relative_path: "systemd/user/pueued.service.d/jobshift.conf".to_string(),
            content: pueued_dropin,
        },
        RenderedUnit {
            relative_path: "systemd/user/jobshiftd.service".to_string(),
            content: daemon_service,
        },
    ]
}

pub fn render_pueue_shell_snippet(binary_path: &str) -> String {
    format!(
        "daemon:\n  shell_command:\n    - {binary_path}\n    - exec\n    - --dispatch\n    - \"{{{{ pueue_command_string }}}}\"\n"
    )
}

pub fn config_root_dir() -> PathBuf {
    std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home_dir().join(".config"))
}

pub fn install_units_to_dir(
    cfg: &Config,
    binary_path: &str,
    config_root: &Path,
) -> Result<Vec<PathBuf>> {
    let mut written = Vec::new();
    for unit in render_systemd_units(cfg, binary_path) {
        let dest = config_root.join(&unit.relative_path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|source| Error::WriteFile {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        fs::write(&dest, &unit.content).map_err(|source| Error::WriteFile {
            path: dest.clone(),
            source,
        })?;
        written.push(dest);
    }
    Ok(written)
}

pub fn uninstall_units_from_dir(cfg: &Config, config_root: &Path) -> Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    for unit in render_systemd_units(cfg, "") {
        let dest = config_root.join(&unit.relative_path);
        if dest.exists() {
            fs::remove_file(&dest)?;
            removed.push(dest);
        }
    }
    Ok(removed)
}

pub fn install_services(
    cfg: &Config,
    binary_path: &str,
    enable: bool,
    reload: bool,
) -> Result<InstallReport> {
    let root = config_root_dir();
    let written_units = install_units_to_dir(cfg, binary_path, &root)?;
    let mut daemon_reloaded = false;
    let mut service_enabled = false;

    if reload {
        run_systemctl(&["--user", "daemon-reload"])?;
        daemon_reloaded = true;
    }
    if enable {
        run_systemctl(&["--user", "enable", "--now", "jobshiftd.service"])?;
        service_enabled = true;
    }

    Ok(InstallReport {
        written_units,
        pueue_updated: false,
        daemon_reloaded,
        service_enabled,
    })
}

pub fn uninstall_services(cfg: &Config, reload: bool) -> Result<Vec<PathBuf>> {
    if reload {
        let _ = run_systemctl(&["--user", "disable", "--now", "jobshiftd.service"]);
    }
    let removed = uninstall_units_from_dir(cfg, &config_root_dir())?;
    if reload {
        run_systemctl(&["--user", "daemon-reload"])?;
    }
    Ok(removed)
}

fn run_systemctl(args: &[&str]) -> Result<()> {
    let out = Command::new("systemctl")
        .args(args)
        .envs(LinuxSystem::user_env())
        .output()?;
    if !out.status.success() {
        return Err(Error::CommandFailed {
            cmd: format!("systemctl {}", args.join(" ")),
            detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_all_expected_systemd_units() {
        let units = render_systemd_units(&Config::default(), "/usr/local/bin/jobshift");
        assert_eq!(units.len(), 5);
        assert!(units[0].content.contains("CPUWeight=idle"));
        assert!(units[1].content.contains("MemoryHigh=16G"));
        assert_eq!(units[2].relative_path, "systemd/user/serve.slice");
        assert!(units[2].content.contains("MemoryHigh=8G"));
        assert!(units[3].content.contains("MemoryMin=64M"));
        assert!(
            units[4]
                .content
                .contains("ExecStart=/usr/local/bin/jobshift daemon")
        );
    }

    #[test]
    fn installs_and_uninstalls_units_into_target_dir() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::default();
        let written = install_units_to_dir(&cfg, "/usr/local/bin/jobshift", dir.path())?;
        assert_eq!(written.len(), 5);
        for p in &written {
            assert!(p.exists());
        }
        let removed = uninstall_units_from_dir(&cfg, dir.path())?;
        assert_eq!(removed.len(), 5);
        for p in &written {
            assert!(!p.exists());
        }
        Ok(())
    }
}
