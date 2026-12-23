use crate::config::{Config, StatePaths};
use crate::error::{Error, Result};
use crate::system::{LinuxSystem, SystemInterface};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_TTL_SECS: u64 = 4 * 3600;

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManagedServerRecord {
    pub name: String,
    pub unit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub cwd: PathBuf,
    pub command: Vec<String>,
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ServerRegistry {
    #[serde(default)]
    servers: Vec<ManagedServerRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServerStatus {
    pub name: String,
    pub unit: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub cwd: PathBuf,
    pub command: Vec<String>,
    pub active: bool,
    pub main_pid: Option<u32>,
    pub started_at: u64,
    pub uptime_secs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_remaining_secs: Option<u64>,
    pub memory_mb: f64,
    pub swap_mb: f64,
    #[serde(default)]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_reason: Option<String>,
}

pub fn validate_server_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 48 {
        return Err(Error::Usage(
            "server name must be 1..=48 characters (letters, digits, '-' or '_')".into(),
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(Error::Usage(format!(
            "invalid server name '{name}': use only letters, digits, '-' or '_'"
        )));
    }
    Ok(())
}

pub fn unit_name_for(name: &str) -> String {
    format!("jobshift-serve-{name}.service")
}

pub fn build_serve_run_args(
    unit: &str,
    slice: &str,
    cwd: &Path,
    ttl_secs: Option<u64>,
    description: &str,
    command: &[String],
) -> Vec<String> {
    let mut args = vec![
        "--user".to_string(),
        format!("--unit={unit}"),
        format!("--slice={slice}"),
        "--collect".to_string(),
        "--description".to_string(),
        description.to_string(),
        format!("--working-directory={}", cwd.display()),
        "-p".to_string(),
        "KillMode=control-group".to_string(),
        "-p".to_string(),
        "TimeoutStopSec=5s".to_string(),
    ];
    if let Some(secs) = ttl_secs
        && secs > 0
    {
        args.push("-p".to_string());
        args.push(format!("RuntimeMaxSec={secs}s"));
    }
    args.push("--".to_string());
    args.extend(command.iter().cloned());
    args
}

fn load_registry(paths: &StatePaths) -> ServerRegistry {
    let path = paths.servers();
    fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_registry(paths: &StatePaths, reg: &ServerRegistry) -> Result<()> {
    fs::create_dir_all(&paths.root).map_err(|source| Error::WriteFile {
        path: paths.root.clone(),
        source,
    })?;
    let dest = paths.servers();
    let tmp = dest.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(reg)?;
    fs::write(&tmp, body).map_err(|source| Error::WriteFile {
        path: tmp.clone(),
        source,
    })?;
    fs::rename(&tmp, &dest).map_err(|source| Error::WriteFile { path: dest, source })?;
    Ok(())
}

fn query_unit_state(unit: &str) -> (bool, Option<u32>, Option<u64>) {
    let env = LinuxSystem::user_env();
    let out = Command::new("systemctl")
        .args([
            "--user",
            "show",
            unit,
            "--property=ActiveState,MainPID,MemoryCurrent",
            "--value",
        ])
        .envs(&env)
        .output();
    let Ok(out) = out else {
        return (false, None, None);
    };
    if !out.status.success() {
        return (false, None, None);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines();
    let state = lines.next().unwrap_or("").trim();
    let active = matches!(state, "active" | "activating" | "reloading");
    let pid = lines
        .next()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&p| p > 0);
    let mem = lines
        .next()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&b| b < u64::MAX / 2);
    (active, pid, mem)
}

fn read_unit_cgroup_mem_mb(slice: &str, unit: &str) -> (Option<f64>, Option<f64>) {
    let dir = LinuxSystem::slice_cgroup_dir(slice).join(unit);
    let rss = fs::read_to_string(dir.join("memory.current"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|b| b as f64 / (1024.0 * 1024.0));
    let swap = fs::read_to_string(dir.join("memory.swap.current"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|b| b as f64 / (1024.0 * 1024.0));
    (rss, swap)
}

pub fn start_server(
    cfg: &Config,
    paths: &StatePaths,
    name: &str,
    url: Option<String>,
    ttl_secs: Option<u64>,
    cwd: Option<PathBuf>,
    command: Vec<String>,
) -> Result<ManagedServerRecord> {
    validate_server_name(name)?;
    if command.is_empty() {
        return Err(Error::Usage(
            "serve start requires a command after `--`".into(),
        ));
    }
    let cwd = match cwd {
        Some(dir) => dir,
        None => std::env::current_dir()?,
    };
    let unit = unit_name_for(name);
    let env = LinuxSystem::user_env();

    // Stop any previous server with the same name so re-starting is clean and idempotent.
    let _ = Command::new("systemctl")
        .args(["--user", "stop", &unit])
        .envs(&env)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();

    let desc = match url.as_deref() {
        Some(u) => format!("JobShift managed server '{name}' ({u})"),
        None => format!("JobShift managed server '{name}'"),
    };
    let run_args = build_serve_run_args(&unit, &cfg.slices.serve, &cwd, ttl_secs, &desc, &command);
    let out = Command::new("systemd-run")
        .args(&run_args)
        .envs(&env)
        .output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(Error::CommandFailed {
            cmd: format!("systemd-run --unit={unit}"),
            detail: stderr,
        });
    }

    let record = ManagedServerRecord {
        name: name.to_string(),
        unit,
        url,
        cwd,
        command,
        started_at: now_epoch_secs(),
        ttl_secs: ttl_secs.filter(|&s| s > 0),
    };

    let mut reg = load_registry(paths);
    reg.servers.retain(|s| s.name != name);
    reg.servers.push(record.clone());
    save_registry(paths, &reg)?;
    Ok(record)
}

pub fn is_pid_stopped_stat(stat_content: &str) -> bool {
    stat_content
        .rsplit_once(')')
        .and_then(|(_, after)| after.split_whitespace().next())
        .is_some_and(|state| matches!(state, "T" | "t"))
}

fn is_pid_stopped(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|raw| is_pid_stopped_stat(&raw))
        .unwrap_or(false)
}

pub fn list_servers(cfg: &Config, paths: &StatePaths, prune_inactive: bool) -> Vec<ServerStatus> {
    let mut reg = load_registry(paths);
    let now = now_epoch_secs();
    let hold = crate::game::GameHoldState::load(paths, &LinuxSystem.boot_id());
    let mut out = Vec::new();
    let mut kept = Vec::new();

    for rec in reg.servers.drain(..) {
        let (active, main_pid, show_mem) = query_unit_state(&rec.unit);
        if !active && prune_inactive {
            continue;
        }
        let (cg_mem, cg_swap) = if active {
            read_unit_cgroup_mem_mb(&cfg.slices.serve, &rec.unit)
        } else {
            (None, None)
        };
        let (paused, paused_reason) = if active {
            if let Some(pid) = main_pid {
                let held_by_game = hold.pids.contains(&(pid as i32));
                if held_by_game {
                    (true, Some("game".to_string()))
                } else if is_pid_stopped(pid) {
                    (true, Some("stopped".to_string()))
                } else {
                    (false, None)
                }
            } else {
                (false, None)
            }
        } else {
            (false, None)
        };
        let memory_mb = cg_mem
            .or_else(|| show_mem.map(|b| b as f64 / (1024.0 * 1024.0)))
            .unwrap_or(0.0);
        let swap_mb = cg_swap.unwrap_or(0.0);
        let uptime_secs = now.saturating_sub(rec.started_at);
        let ttl_remaining_secs = rec.ttl_secs.map(|t| t.saturating_sub(uptime_secs));

        out.push(ServerStatus {
            name: rec.name.clone(),
            unit: rec.unit.clone(),
            url: rec.url.clone(),
            cwd: rec.cwd.clone(),
            command: rec.command.clone(),
            active,
            main_pid,
            started_at: rec.started_at,
            uptime_secs,
            ttl_secs: rec.ttl_secs,
            ttl_remaining_secs,
            memory_mb,
            swap_mb,
            paused,
            paused_reason,
        });
        kept.push(rec);
    }

    if prune_inactive {
        reg.servers = kept;
        let _ = save_registry(paths, &reg);
    }

    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

pub fn stop_server(paths: &StatePaths, name: &str) -> Result<bool> {
    validate_server_name(name)?;
    let unit = unit_name_for(name);
    let env = LinuxSystem::user_env();
    let _ = Command::new("systemctl")
        .args(["--user", "stop", &unit])
        .envs(&env)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();

    let mut reg = load_registry(paths);
    let before = reg.servers.len();
    reg.servers.retain(|s| s.name != name);
    save_registry(paths, &reg)?;
    Ok(reg.servers.len() != before)
}

pub fn stop_all_servers(paths: &StatePaths) -> Result<Vec<String>> {
    let reg = load_registry(paths);
    let env = LinuxSystem::user_env();
    let mut stopped = Vec::new();
    for rec in &reg.servers {
        let _ = Command::new("systemctl")
            .args(["--user", "stop", &rec.unit])
            .envs(&env)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        stopped.push(rec.name.clone());
    }
    save_registry(paths, &ServerRegistry::default())?;
    Ok(stopped)
}

pub fn server_logs_text(name: &str, lines: usize) -> Result<String> {
    validate_server_name(name)?;
    let unit = unit_name_for(name);
    let env = LinuxSystem::user_env();
    let out = Command::new("journalctl")
        .args([
            "--user",
            "-u",
            &unit,
            "-n",
            &lines.to_string(),
            "--no-pager",
        ])
        .envs(&env)
        .output()?;
    if !out.status.success() {
        return Err(Error::CommandFailed {
            cmd: format!("journalctl --user -u {unit}"),
            detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn server_logs(name: &str, lines: usize, follow: bool) -> Result<()> {
    validate_server_name(name)?;
    let unit = unit_name_for(name);
    let env = LinuxSystem::user_env();
    let mut cmd = Command::new("journalctl");
    cmd.args([
        "--user",
        "-u",
        &unit,
        "-n",
        &lines.to_string(),
        "--no-pager",
    ])
    .envs(&env);
    if follow {
        cmd.arg("-f");
    }
    let status = cmd.status()?;
    if !status.success() {
        return Err(Error::CommandFailed {
            cmd: format!("journalctl --user -u {unit}"),
            detail: format!("exited with {status}"),
        });
    }
    Ok(())
}

pub fn format_duration_short(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h{m:02}m")
        }
    }
}

pub fn format_server_table(servers: &[ServerStatus], mut w: impl Write) -> Result<()> {
    if servers.is_empty() {
        writeln!(w, "no managed servers running")?;
        return Ok(());
    }
    writeln!(
        w,
        "{:<18} {:<13} {:<8} {:<10} {:<16} URL",
        "NAME", "STATE", "UPTIME", "TTL LEFT", "MEM (RAM+SWAP)"
    )?;
    for s in servers {
        let state = if !s.active {
            "stopped"
        } else if s.paused {
            if s.paused_reason.as_deref() == Some("game") {
                "paused(game)"
            } else {
                "paused"
            }
        } else {
            "running"
        };
        let up = format_duration_short(s.uptime_secs);
        let ttl = match s.ttl_remaining_secs {
            Some(rem) => format_duration_short(rem),
            None => "persist".to_string(),
        };
        let mem = if s.swap_mb >= 1.0 {
            format!("{:.0}M+{:.0}M", s.memory_mb, s.swap_mb)
        } else {
            format!("{:.0}M", s.memory_mb)
        };
        let url = s.url.as_deref().unwrap_or("-");
        writeln!(
            w,
            "{:<18} {:<13} {:<8} {:<10} {:<16} {}",
            s.name, state, up, ttl, mem, url
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_server_names() {
        assert!(validate_server_name("kirill-preview").is_ok());
        assert!(validate_server_name("dev_4391").is_ok());
        assert!(validate_server_name("").is_err());
        assert!(validate_server_name("bad name").is_err());
        assert!(validate_server_name("../escape").is_err());
    }

    #[test]
    fn builds_serve_run_args_with_and_without_ttl() {
        let args = build_serve_run_args(
            "jobshift-serve-demo.service",
            "serve.slice",
            Path::new("/tmp"),
            Some(3600),
            "demo",
            &["python3".into(), "-m".into(), "http.server".into()],
        );
        assert!(args.contains(&"--slice=serve.slice".to_string()));
        assert!(args.contains(&"KillMode=control-group".to_string()));
        assert!(args.contains(&"RuntimeMaxSec=3600s".to_string()));

        let persist = build_serve_run_args(
            "jobshift-serve-demo.service",
            "serve.slice",
            Path::new("/tmp"),
            None,
            "demo",
            &["sleep".into(), "1".into()],
        );
        assert!(!persist.iter().any(|a| a.starts_with("RuntimeMaxSec=")));
    }

    #[test]
    fn formats_server_table_cleanly() -> Result<()> {
        let row = ServerStatus {
            name: "astro-dev".into(),
            unit: "jobshift-serve-astro-dev.service".into(),
            url: Some("http://127.0.0.1:4391".into()),
            cwd: PathBuf::from("/tmp"),
            command: vec!["pnpm".into(), "dev".into()],
            active: true,
            main_pid: Some(1234),
            started_at: now_epoch_secs(),
            uptime_secs: 605,
            ttl_secs: Some(14400),
            ttl_remaining_secs: Some(13795),
            memory_mb: 128.4,
            swap_mb: 42.1,
            paused: false,
            paused_reason: None,
        };
        let mut buf = Vec::new();
        format_server_table(&[row], &mut buf)?;
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("astro-dev"));
        assert!(out.contains("http://127.0.0.1:4391"));
        assert!(out.contains("128M+42M"));
        Ok(())
    }

    #[test]
    fn detects_stopped_proc_stat_states_and_formats_paused_server() -> Result<()> {
        assert!(is_pid_stopped_stat("1234 (my server) T 1 2 3"));
        assert!(is_pid_stopped_stat("1234 (a (b)) t 1 2 3"));
        assert!(!is_pid_stopped_stat("1234 (matchline) S 1 2 3"));
        assert!(!is_pid_stopped_stat("1234 (matchline) R 1 2 3"));
        assert!(!is_pid_stopped_stat(""));

        let paused_game = ServerStatus {
            name: "mt-e2e".into(),
            unit: "jobshift-serve-mt-e2e.service".into(),
            url: Some("http://127.0.0.1:47391".into()),
            cwd: PathBuf::from("/tmp"),
            command: vec!["matchline".into()],
            active: true,
            main_pid: Some(1234),
            started_at: now_epoch_secs(),
            uptime_secs: 120,
            ttl_secs: Some(3600),
            ttl_remaining_secs: Some(3480),
            memory_mb: 64.0,
            swap_mb: 0.0,
            paused: true,
            paused_reason: Some("game".into()),
        };
        let mut buf = Vec::new();
        format_server_table(&[paused_game], &mut buf)?;
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("paused(game)"));
        Ok(())
    }

    #[test]
    fn live_start_list_and_stop_managed_server_when_systemd_available() -> Result<()> {
        let env = LinuxSystem::user_env();
        let probe = Command::new("systemd-run")
            .args(["--user", "--scope", "--quiet", "--collect", "--", "true"])
            .envs(&env)
            .output();
        let Ok(out) = probe else { return Ok(()) };
        if !out.status.success() {
            return Ok(());
        }

        let dir = tempfile::tempdir()?;
        let paths = StatePaths::new(dir.path().to_path_buf());
        let cfg = Config::default();
        let name = format!("selftest-{}", std::process::id());

        let rec = start_server(
            &cfg,
            &paths,
            &name,
            Some("http://127.0.0.1:19999".into()),
            Some(60),
            Some(dir.path().to_path_buf()),
            vec!["sleep".into(), "30".into()],
        )?;
        assert_eq!(rec.name, name);

        let listed = list_servers(&cfg, &paths, false);
        assert_eq!(listed.len(), 1);
        assert!(listed[0].active);
        assert_eq!(listed[0].url.as_deref(), Some("http://127.0.0.1:19999"));

        assert!(stop_server(&paths, &name)?);
        let after = list_servers(&cfg, &paths, true);
        assert!(after.is_empty());
        Ok(())
    }
}
