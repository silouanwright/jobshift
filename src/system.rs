use crate::error::{Error, Result};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static SCOPE_COUNTER: AtomicU64 = AtomicU64::new(0);
static ACTIVE_SCOPE_CHILD: AtomicI32 = AtomicI32::new(0);

extern "C" fn forward_signal_to_scope_child(sig: libc::c_int) {
    let pid = ACTIVE_SCOPE_CHILD.load(Ordering::Relaxed);
    if pid > 0 {
        unsafe {
            libc::kill(pid, sig);
        }
    }
}

fn scope_run_args(unit: &str, slice: &str, program: &str, args: &[String]) -> Vec<String> {
    let mut out = vec![
        "--user".to_string(),
        "--scope".to_string(),
        "--quiet".to_string(),
        "--collect".to_string(),
        format!("--unit={unit}"),
        format!("--slice={slice}"),
        "-p".to_string(),
        "TimeoutStopSec=5s".to_string(),
        "--".to_string(),
        program.to_string(),
    ];
    out.extend(args.iter().cloned());
    out
}

fn exit_code_from_status(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    if let Some(code) = status.code() {
        code
    } else if let Some(sig) = status.signal() {
        128 + sig
    } else {
        1
    }
}

fn stop_scope(unit: &str, env: &BTreeMap<String, String>) {
    let scope_unit = if unit.ends_with(".scope") {
        unit.to_string()
    } else {
        format!("{unit}.scope")
    };
    let _ = Command::new("systemctl")
        .args(["--user", "stop", &scope_unit])
        .envs(env)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

struct ScopeGuard<'a> {
    unit: &'a str,
    env: &'a BTreeMap<String, String>,
}

impl Drop for ScopeGuard<'_> {
    fn drop(&mut self) {
        ACTIVE_SCOPE_CHILD.store(0, Ordering::Relaxed);
        stop_scope(self.unit, self.env);
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MemoryMetrics {
    pub available_gb: f64,
    pub batch_current_gb: f64,
    pub batch_pressure_avg60: f64,
    pub system_pressure_avg10: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct HardwareState {
    pub cpu_temp_c: Option<f64>,
    pub gpu_temp_c: Option<f64>,
    pub on_battery: bool,
}

impl HardwareState {
    pub fn max_temp_c(&self) -> Option<f64> {
        match (self.cpu_temp_c, self.gpu_temp_c) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootWindow {
    pub prev_last_us: i64,
    pub this_first_us: i64,
}

pub trait SystemInterface {
    fn memory_metrics(&self, batch_slice: &str) -> MemoryMetrics;
    fn hardware_state(&self) -> HardwareState;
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

    /// Runs `program` inside a uniquely named systemd user scope and stops that scope on exit so
    /// detached grandchildren cannot leak inside `batch.slice` or `prio.slice`. Falls back to
    /// running directly with a stderr warning when no user bus or `systemd-run` is available.
    pub fn exec_in_slice(slice: &str, program: &str, args: &[String]) -> Result<()> {
        use std::os::unix::process::CommandExt;

        let env = Self::user_env();
        let has_user_bus = std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
            || Self::runtime_dir().join("bus").exists();

        if has_user_bus {
            let unit = Self::unique_scope_unit("jobshift");
            let run_args = scope_run_args(&unit, slice, program, args);
            let mut cmd = Command::new("systemd-run");
            cmd.args(&run_args).envs(&env);
            unsafe {
                cmd.pre_exec(|| {
                    libc::signal(libc::SIGTERM, libc::SIG_DFL);
                    libc::signal(libc::SIGINT, libc::SIG_DFL);
                    Ok(())
                });
            }

            unsafe {
                libc::signal(
                    libc::SIGTERM,
                    forward_signal_to_scope_child as *const () as libc::sighandler_t,
                );
                libc::signal(
                    libc::SIGINT,
                    forward_signal_to_scope_child as *const () as libc::sighandler_t,
                );
            }

            match cmd.spawn() {
                Ok(mut child) => {
                    ACTIVE_SCOPE_CHILD.store(child.id() as i32, Ordering::Relaxed);
                    let _guard = ScopeGuard {
                        unit: &unit,
                        env: &env,
                    };

                    let status = child.wait()?;
                    drop(_guard);
                    std::process::exit(exit_code_from_status(status));
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(Error::Io(err)),
            }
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

    fn hardware_state(&self) -> HardwareState {
        let (cpu_temp_c, gpu_temp_c) = read_hwmon_temps(Path::new("/sys/class/hwmon"));
        let on_battery = read_on_battery(Path::new("/sys/class/power_supply"));
        HardwareState {
            cpu_temp_c,
            gpu_temp_c,
            on_battery,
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
    parse_meminfo_field_gb(meminfo, "MemAvailable:")
}

pub fn read_mem_total_gb(path: &Path) -> f64 {
    let Ok(text) = fs::read_to_string(path) else {
        return 0.0;
    };
    parse_meminfo_field_gb(&text, "MemTotal:")
}

fn parse_meminfo_field_gb(meminfo: &str, prefix: &str) -> f64 {
    meminfo
        .lines()
        .find_map(|line| {
            let rest = line.strip_prefix(prefix)?;
            let kb: f64 = rest.split_whitespace().next()?.parse().ok()?;
            Some(kb / 1_048_576.0)
        })
        .unwrap_or(0.0)
}

pub fn read_hostname() -> String {
    for path in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
        if let Ok(raw) = fs::read_to_string(path) {
            let name = raw.trim();
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    std::env::var("HOSTNAME").unwrap_or_else(|_| "localhost".to_string())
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

pub fn read_hwmon_temps(hwmon_root: &Path) -> (Option<f64>, Option<f64>) {
    let Ok(entries) = fs::read_dir(hwmon_root) else {
        return (None, None);
    };
    let mut cpu_max: Option<f64> = None;
    let mut gpu_max: Option<f64> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = fs::read_to_string(path.join("name"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let is_cpu = matches!(
            name.as_str(),
            "k10temp" | "coretemp" | "zenpower" | "cpu_thermal" | "acpitz"
        );
        let is_gpu = matches!(name.as_str(), "amdgpu" | "nouveau" | "radeon" | "xe");
        if !is_cpu && !is_gpu {
            continue;
        }
        let Ok(files) = fs::read_dir(&path) else {
            continue;
        };
        for f in files.flatten() {
            let fname = f.file_name();
            let fname = fname.to_string_lossy();
            if !(fname.starts_with("temp") && fname.ends_with("_input")) {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(f.path())
                && let Ok(millic) = raw.trim().parse::<f64>()
            {
                let deg_c = millic / 1000.0;
                if (0.0..=140.0).contains(&deg_c) {
                    if is_cpu {
                        cpu_max = Some(cpu_max.map_or(deg_c, |prev| prev.max(deg_c)));
                    }
                    if is_gpu {
                        gpu_max = Some(gpu_max.map_or(deg_c, |prev| prev.max(deg_c)));
                    }
                }
            }
        }
    }
    (cpu_max, gpu_max)
}

pub fn read_on_battery(power_root: &Path) -> bool {
    let Ok(entries) = fs::read_dir(power_root) else {
        return false;
    };
    let mut saw_battery = false;
    let mut discharging = false;
    let mut ac_online = false;
    for entry in entries.flatten() {
        let path = entry.path();
        let kind = fs::read_to_string(path.join("type"))
            .unwrap_or_default()
            .trim()
            .to_string();
        if kind == "Mains" {
            if fs::read_to_string(path.join("online"))
                .unwrap_or_default()
                .trim()
                == "1"
            {
                ac_online = true;
            }
        } else if kind == "Battery" {
            saw_battery = true;
            if fs::read_to_string(path.join("status"))
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("Discharging")
            {
                discharging = true;
            }
        }
    }
    saw_battery && discharging && !ac_online
}

fn ensure_cgroup_dmem_enabled(dir: &Path) -> bool {
    let Ok(controllers) = fs::read_to_string(dir.join("cgroup.controllers")) else {
        return false;
    };
    if !controllers.split_whitespace().any(|c| c == "dmem") {
        return false;
    }
    let subtree_path = dir.join("cgroup.subtree_control");
    if let Ok(subtree) = fs::read_to_string(&subtree_path)
        && subtree.split_whitespace().any(|c| c == "dmem")
    {
        return true;
    }
    fs::write(&subtree_path, "+dmem\n").is_ok()
}

pub fn ensure_user_dmem_propagated(slices: &[&str]) -> bool {
    let uid = LinuxSystem::uid();
    let user_dir = PathBuf::from(format!(
        "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"
    ));
    if !ensure_cgroup_dmem_enabled(&user_dir) {
        return false;
    }
    for slice in slices {
        let slice_dir = user_dir.join(slice);
        if slice_dir.is_dir() {
            let _ = ensure_cgroup_dmem_enabled(&slice_dir);
        }
    }
    true
}

/// Opportunistically write a kernel `dmem.max` VRAM cap into the current process's cgroup v2 scope
/// when the `dmem` controller is delegated to the user slice (Linux 6.14+).
pub fn apply_current_scope_dmem_max(region: &str, bytes: u64) -> bool {
    let Ok(cg) = fs::read_to_string("/proc/self/cgroup") else {
        return false;
    };
    let Some(rel) = cg.lines().find_map(|l| l.strip_prefix("0::")) else {
        return false;
    };
    let scope_dir = PathBuf::from("/sys/fs/cgroup").join(rel.trim_start_matches('/'));
    let dmem_max = scope_dir.join("dmem.max");
    if !dmem_max.exists()
        && let Some(slice_dir) = scope_dir.parent()
    {
        if let Some(user_dir) = slice_dir.parent() {
            let _ = ensure_cgroup_dmem_enabled(user_dir);
        }
        let _ = ensure_cgroup_dmem_enabled(slice_dir);
    }
    if !dmem_max.exists() {
        return false;
    }
    fs::write(&dmem_max, format!("{region} {bytes}\n")).is_ok()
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

    #[test]
    fn builds_scope_run_args_with_timeout_and_collect() {
        let args = scope_run_args(
            "jobshift-test-1",
            "batch.slice",
            "sh",
            &["-c".to_string(), "echo hi".to_string()],
        );
        assert_eq!(
            args,
            vec![
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--unit=jobshift-test-1",
                "--slice=batch.slice",
                "-p",
                "TimeoutStopSec=5s",
                "--",
                "sh",
                "-c",
                "echo hi",
            ]
        );
    }

    #[test]
    fn stop_scope_reaps_detached_grandchild_when_systemd_available() -> Result<()> {
        let env = LinuxSystem::user_env();
        let probe = Command::new("systemd-run")
            .args(["--user", "--scope", "--quiet", "--collect", "--", "true"])
            .envs(&env)
            .output();
        let Ok(out) = probe else { return Ok(()) };
        if !out.status.success() {
            return Ok(());
        }

        let unit = LinuxSystem::unique_scope_unit("jobshift-reaptest");
        let pid_file = tempfile::NamedTempFile::new()?;
        let pid_path = pid_file.path().to_string_lossy().into_owned();
        let script =
            format!("sleep 30 </dev/null >/dev/null 2>&1 & echo $! > '{pid_path}'; exit 0");
        let run_args = scope_run_args(&unit, "prio.slice", "sh", &["-c".to_string(), script]);
        let status = Command::new("systemd-run")
            .args(&run_args)
            .envs(&env)
            .status()?;
        assert_eq!(exit_code_from_status(status), 0);

        let leaked_pid: i32 = fs::read_to_string(pid_file.path())?
            .trim()
            .parse()
            .expect("grandchild pid written");
        // Grandchild is still alive immediately after main command exited
        assert_eq!(unsafe { libc::kill(leaked_pid, 0) }, 0);

        // stop_scope tears down the whole cgroup and reaps the leaked grandchild
        stop_scope(&unit, &env);
        assert_ne!(unsafe { libc::kill(leaked_pid, 0) }, 0);
        Ok(())
    }

    #[test]
    fn parses_hwmon_and_battery_sysfs_trees() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let hw = dir.path().join("hwmon");
        fs::create_dir_all(hw.join("hwmon0"))?;
        fs::write(hw.join("hwmon0/name"), "k10temp\n")?;
        fs::write(hw.join("hwmon0/temp1_input"), "82500\n")?;
        fs::create_dir_all(hw.join("hwmon1"))?;
        fs::write(hw.join("hwmon1/name"), "amdgpu\n")?;
        fs::write(hw.join("hwmon1/temp1_input"), "64000\n")?;
        let (cpu, gpu) = read_hwmon_temps(&hw);
        assert_eq!(cpu, Some(82.5));
        assert_eq!(gpu, Some(64.0));

        let ps = dir.path().join("power");
        fs::create_dir_all(ps.join("BAT0"))?;
        fs::write(ps.join("BAT0/type"), "Battery\n")?;
        fs::write(ps.join("BAT0/status"), "Discharging\n")?;
        fs::create_dir_all(ps.join("AC"))?;
        fs::write(ps.join("AC/type"), "Mains\n")?;
        fs::write(ps.join("AC/online"), "0\n")?;
        assert!(read_on_battery(&ps));

        fs::write(ps.join("AC/online"), "1\n")?;
        assert!(!read_on_battery(&ps));
        Ok(())
    }

    #[test]
    fn ensures_cgroup_dmem_enabled_when_available() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();

        fs::write(path.join("cgroup.controllers"), "cpu memory pids\n")?;
        fs::write(path.join("cgroup.subtree_control"), "cpu memory\n")?;
        assert!(!ensure_cgroup_dmem_enabled(path));
        assert_eq!(
            fs::read_to_string(path.join("cgroup.subtree_control"))?,
            "cpu memory\n"
        );

        fs::write(path.join("cgroup.controllers"), "cpu memory pids dmem\n")?;
        fs::write(path.join("cgroup.subtree_control"), "cpu memory dmem\n")?;
        assert!(ensure_cgroup_dmem_enabled(path));
        assert_eq!(
            fs::read_to_string(path.join("cgroup.subtree_control"))?,
            "cpu memory dmem\n"
        );

        fs::write(path.join("cgroup.subtree_control"), "cpu memory\n")?;
        assert!(ensure_cgroup_dmem_enabled(path));
        assert_eq!(
            fs::read_to_string(path.join("cgroup.subtree_control"))?,
            "+dmem\n"
        );
        Ok(())
    }
}
