use crate::error::{Error, Result};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static SCOPE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MemoryMetrics {
    pub available_gb: f64,
    pub batch_current_gb: f64,
    pub batch_pressure_avg60: f64,
    pub system_pressure_avg10: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootWindow {
    pub prev_last_us: i64,
    pub this_first_us: i64,
}

pub trait SystemInterface {
    fn memory_metrics(&self, batch_slice: &str) -> MemoryMetrics;
    fn set_unit_property(&self, unit: &str, property: &str, value: &str) -> Result<()>;
    fn is_system_stopping(&self) -> bool;
    fn is_user_service_active(&self, unit: &str) -> bool;
    fn stop_user_service(&self, unit: &str) -> Result<()>;
    fn start_user_service(&self, unit: &str) -> Result<()>;
    fn boot_id(&self) -> String;
    fn recent_boot_window(&self) -> Result<Option<BootWindow>>;
    fn notify(&self, summary: &str, body: &str);
}

#[derive(Debug, Default, Clone)]
pub struct LinuxSystem;

impl LinuxSystem {
    pub fn uid() -> u32 {
        unsafe { libc::geteuid() }
    }

    pub fn runtime_dir() -> PathBuf {
        std::env::var("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(format!("/run/user/{}", Self::uid())))
    }

    pub fn dbus_address() -> String {
        std::env::var("DBUS_SESSION_BUS_ADDRESS")
            .unwrap_or_else(|_| format!("unix:path={}/bus", Self::runtime_dir().display()))
    }

    pub fn user_env() -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        let runtime = Self::runtime_dir();
        env.insert(
            "XDG_RUNTIME_DIR".to_string(),
            runtime.to_string_lossy().into_owned(),
        );
        env.insert("DBUS_SESSION_BUS_ADDRESS".to_string(), Self::dbus_address());
        env
    }

    pub fn slice_cgroup_dir(slice_name: &str) -> PathBuf {
        let uid = Self::uid();
        PathBuf::from(format!(
            "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/{slice_name}"
        ))
    }

    pub fn in_slice(slice_name: &str) -> bool {
        let Ok(content) = fs::read_to_string("/proc/self/cgroup") else {
            return false;
        };
        content.contains(&format!("/{slice_name}/"))
    }

    pub fn unique_scope_unit(prefix: &str) -> String {
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = SCOPE_COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{pid}-{nanos}-{seq}")
    }

    /// Probes whether `systemd-run --user --scope` works for `slice`, then replaces the current
    /// process via `exec` inside a uniquely named scope (preventing "Unit already loaded" when
    /// nested inside an existing scope). Falls back to running directly with a stderr warning.
    pub fn exec_in_slice(slice: &str, program: &str, args: &[String]) -> Result<()> {
        use std::os::unix::process::CommandExt;

        let env = Self::user_env();
        let probe = Command::new("systemd-run")
            .args([
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                &format!("--slice={slice}"),
                "--",
                "true",
            ])
            .envs(&env)
            .output();

        if let Ok(out) = probe
            && out.status.success()
        {
            let unit = Self::unique_scope_unit("jobshift");
            let err = Command::new("systemd-run")
                .args([
                    "--user",
                    "--scope",
                    "--quiet",
                    "--collect",
                    &format!("--unit={unit}"),
                    &format!("--slice={slice}"),
                    "--",
                    program,
                ])
                .args(args)
                .envs(&env)
                .exec();
            return Err(Error::Io(err));
        }

        eprintln!("jobshift: cannot start systemd scope in {slice}; running without one");
        let err = Command::new(program).args(args).exec();
        Err(Error::Io(err))
    }
}

impl SystemInterface for LinuxSystem {
    fn memory_metrics(&self, batch_slice: &str) -> MemoryMetrics {
        let cgroup = Self::slice_cgroup_dir(batch_slice);
        MemoryMetrics {
            available_gb: read_mem_available_gb(Path::new("/proc/meminfo")),
            batch_current_gb: read_cgroup_memory_gb(&cgroup.join("memory.current")),
            batch_pressure_avg60: read_psi_full(&cgroup.join("memory.pressure"), "avg60"),
            system_pressure_avg10: read_psi_full(Path::new("/proc/pressure/memory"), "avg10"),
        }
    }

    fn set_unit_property(&self, unit: &str, property: &str, value: &str) -> Result<()> {
        let out = Command::new("systemctl")
            .args([
                "--user",
                "set-property",
                "--runtime",
                unit,
                &format!("{property}={value}"),
            ])
            .envs(Self::user_env())
            .output()?;
        if !out.status.success() {
            return Err(Error::CommandFailed {
                cmd: format!("systemctl --user set-property --runtime {unit} {property}={value}"),
                detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(())
    }

    fn is_system_stopping(&self) -> bool {
        Command::new("systemctl")
            .arg("is-system-running")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "stopping")
            .unwrap_or(false)
    }

    fn is_user_service_active(&self, unit: &str) -> bool {
        Command::new("systemctl")
            .args(["--user", "is-active", unit])
            .envs(Self::user_env())
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "active")
            .unwrap_or(false)
    }

    fn stop_user_service(&self, unit: &str) -> Result<()> {
        let out = Command::new("systemctl")
            .args(["--user", "stop", unit])
            .envs(Self::user_env())
            .output()?;
        if !out.status.success() {
            return Err(Error::CommandFailed {
                cmd: format!("systemctl --user stop {unit}"),
                detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(())
    }

    fn start_user_service(&self, unit: &str) -> Result<()> {
        let out = Command::new("systemctl")
            .args(["--user", "start", unit])
            .envs(Self::user_env())
            .output()?;
        if !out.status.success() {
            return Err(Error::CommandFailed {
                cmd: format!("systemctl --user start {unit}"),
                detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(())
    }

    fn boot_id(&self) -> String {
        fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }

    fn recent_boot_window(&self) -> Result<Option<BootWindow>> {
        let out = Command::new("journalctl")
            .args(["--list-boots", "-o", "json"])
            .output()?;
        if !out.status.success() {
            return Err(Error::CommandFailed {
                cmd: "journalctl --list-boots -o json".to_string(),
                detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        parse_journal_boots(&String::from_utf8_lossy(&out.stdout))
    }

    fn notify(&self, summary: &str, body: &str) {
        let _ = Command::new("notify-send")
            .args(["-a", "jobshift", summary, body])
            .envs(Self::user_env())
            .output();
    }
}

pub fn read_mem_available_gb(path: &Path) -> f64 {
    let Ok(text) = fs::read_to_string(path) else {
        return 0.0;
    };
    parse_mem_available_gb(&text)
}

pub fn parse_mem_available_gb(meminfo: &str) -> f64 {
    meminfo
        .lines()
        .find_map(|line| {
            let rest = line.strip_prefix("MemAvailable:")?;
            let kb: f64 = rest.split_whitespace().next()?.parse().ok()?;
            Some(kb / 1_048_576.0)
        })
        .unwrap_or(0.0)
}

pub fn read_cgroup_memory_gb(path: &Path) -> f64 {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .map(|bytes| bytes / (1024_f64 * 1024.0 * 1024.0))
        .unwrap_or(0.0)
}

pub fn read_psi_full(path: &Path, metric: &str) -> f64 {
    let Ok(text) = fs::read_to_string(path) else {
        return 0.0;
    };
    parse_psi_full(&text, metric)
}

pub fn parse_psi_full(psi: &str, metric: &str) -> f64 {
    let prefix = format!("{metric}=");
    psi.lines()
        .find(|line| line.starts_with("full "))
        .and_then(|line| {
            line.split_whitespace()
                .find_map(|tok| tok.strip_prefix(&prefix)?.parse::<f64>().ok())
        })
        .unwrap_or(0.0)
}

#[derive(serde::Deserialize)]
struct JournalBootEntry {
    index: i64,
    first_entry: i64,
    last_entry: i64,
}

pub fn parse_journal_boots(json_str: &str) -> Result<Option<BootWindow>> {
    let mut entries: Vec<JournalBootEntry> = serde_json::from_str(json_str)?;
    entries.sort_by_key(|e| e.index);
    if entries.len() < 2 {
        return Ok(None);
    }
    let prev = &entries[entries.len() - 2];
    let curr = &entries[entries.len() - 1];
    Ok(Some(BootWindow {
        prev_last_us: prev.last_entry,
        this_first_us: curr.first_entry,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_meminfo_and_psi() {
        let mem = "MemTotal:       32000000 kB\nMemAvailable:   10485760 kB\n";
        assert!((parse_mem_available_gb(mem) - 10.0).abs() < 1e-6);

        let psi = "some avg10=12.50 avg60=8.00 avg300=4.00 total=100\nfull avg10=28.75 avg60=42.10 avg300=15.00 total=50\n";
        assert!((parse_psi_full(psi, "avg10") - 28.75).abs() < 1e-6);
        assert!((parse_psi_full(psi, "avg60") - 42.10).abs() < 1e-6);
    }

    #[test]
    fn parses_journal_boot_window() -> Result<()> {
        let raw = r#"[
            {"index": -1, "first_entry": 1000, "last_entry": 2000},
            {"index": 0, "first_entry": 3000, "last_entry": 4000}
        ]"#;
        let window = parse_journal_boots(raw)?.unwrap();
        assert_eq!(window.prev_last_us, 2000);
        assert_eq!(window.this_first_us, 3000);
        Ok(())
    }

    #[test]
    fn generates_distinct_scope_names() {
        let a = LinuxSystem::unique_scope_unit("jobshift");
        let b = LinuxSystem::unique_scope_unit("jobshift");
        assert_ne!(a, b);
    }
}
