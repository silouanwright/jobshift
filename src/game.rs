use crate::backend::{QueueBackend, TaskState};
use crate::config::{
    GameConfig, GameGroupAction, GamePreset, StatePaths, read_json_or_default, write_json_atomic,
};
use crate::error::{Error, Result};
use crate::gpu::{container_state, docker_cmd};
use crate::system::{LinuxSystem, SystemInterface};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::process::Command;

const WRAPPERS: &[&str] = &[
    "bash",
    "sh",
    "zsh",
    "fish",
    "dash",
    "ssh",
    "sshd",
    "tailscaled",
    "sudo",
    "su",
    "timeout",
    "nohup",
    "taskset",
    "nice",
    "env",
    "grep",
    "pgrep",
    "pkill",
    "rg",
    "less",
    "vim",
    "nvim",
    "watch",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcEntry {
    pub pid: i32,
    pub ppid: i32,
    pub identity: Option<String>,
    pub cmdline: String,
    pub cmd0: String,
    pub cgroup: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldGroup {
    pub group: String,
    pub mode: GameGroupAction,
    pub ids: Vec<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameHoldState {
    #[serde(default)]
    pub boot_id: String,
    #[serde(default)]
    pub pids: Vec<i32>,
    #[serde(default)]
    pub containers: Vec<String>,
    #[serde(default)]
    pub stopped_containers: Vec<String>,
    #[serde(default)]
    pub stopped_services: Vec<String>,
    #[serde(default)]
    pub groups: Vec<HeldGroup>,
}

impl GameHoldState {
    pub fn is_active(&self) -> bool {
        !self.pids.is_empty()
            || !self.containers.is_empty()
            || !self.stopped_containers.is_empty()
            || !self.stopped_services.is_empty()
            || !self.groups.is_empty()
    }

    pub fn holds_queue(&self) -> bool {
        !self.groups.is_empty()
    }

    pub fn held_task_ids(&self) -> HashSet<usize> {
        self.groups
            .iter()
            .flat_map(|g| g.ids.iter().copied())
            .collect()
    }

    pub fn held_group_names(&self) -> HashSet<String> {
        self.groups.iter().map(|g| g.group.clone()).collect()
    }

    pub fn load(paths: &StatePaths, current_boot_id: &str) -> Self {
        let mut state: Self = read_json_or_default(&paths.game_hold());
        if state.boot_id != current_boot_id {
            // PIDs from an earlier boot are meaningless; held containers, services, and groups persist.
            state.pids.clear();
        }
        state
    }

    pub fn save(&self, paths: &StatePaths, current_boot_id: &str) -> Result<()> {
        let mut copy = self.clone();
        copy.boot_id = current_boot_id.to_string();
        write_json_atomic(&paths.game_hold(), &copy)
    }
}

pub struct FileLock {
    file: File,
}

impl FileLock {
    pub fn acquire(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path)?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(Error::Io(std::io::Error::last_os_error()));
        }
        Ok(Self { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

pub trait GameDetector {
    fn detect_game(&self) -> Option<String>;
    fn matching_unmanaged_job_pids(&self) -> Vec<i32>;
}

#[derive(Debug)]
pub struct LinuxGameDetector {
    use_gamemode_dbus: bool,
    game_patterns: Vec<Regex>,
    preset_cmdline_patterns: Vec<Regex>,
    ignore_patterns: Vec<Regex>,
    job_patterns: Vec<Regex>,
}

impl LinuxGameDetector {
    pub fn new(cfg: &GameConfig) -> Result<Self> {
        let mut raw_games = cfg.games.clone();
        if let Ok(extra) = std::env::var("JOBSHIFT_EXTRA_GAMES") {
            for pat in extra.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                raw_games.push(pat.to_string());
            }
        }
        Self::from_parts(cfg, &raw_games)
    }

    pub fn from_parts(cfg: &GameConfig, raw_games: &[String]) -> Result<Self> {
        let game_patterns = compile_ci_regexes(raw_games)?;
        let ignore_patterns = compile_ci_regexes(&cfg.ignore_games)?;

        let mut raw_presets: Vec<String> = Vec::new();
        for preset in &cfg.presets {
            match preset {
                GamePreset::Gamemode => {}
                GamePreset::Steam => {
                    raw_presets.push(r"reaper\s+SteamLaunch\s+AppId=\d+".to_string());
                }
                GamePreset::Gamescope => {
                    raw_presets.push(r"(^|/)gamescope(\s|$)".to_string());
                }
                GamePreset::Umu => {
                    raw_presets.push(r"(^|/)umu-run(\s|$)".to_string());
                }
                GamePreset::Emulators => {
                    raw_presets.push(
                        r"(^|/)(dolphin-emu|rpcs3|pcsx2|ryujinx|yuzu|sudachi|eden|cemu|retroarch|azahar|duckstation|ppsspp)([^/]*(\s|$))"
                            .to_string(),
                    );
                }
            }
        }
        let preset_cmdline_patterns = compile_ci_regexes(&raw_presets)?;

        let job_patterns = cfg
            .jobs
            .iter()
            .map(|p| {
                Regex::new(p).map_err(|source| Error::InvalidRegex {
                    pattern: p.clone(),
                    source,
                })
            })
            .collect::<Result<Vec<_>>>()?;

        let use_gamemode_dbus =
            cfg.use_gamemode_dbus || cfg.presets.contains(&GamePreset::Gamemode);

        Ok(Self {
            use_gamemode_dbus,
            game_patterns,
            preset_cmdline_patterns,
            ignore_patterns,
            job_patterns,
        })
    }

    fn gamemode_active(&self) -> bool {
        if !self.use_gamemode_dbus {
            return false;
        }
        let out = Command::new("busctl")
            .args([
                "--user",
                "get-property",
                "com.feralinteractive.GameMode",
                "/com/feralinteractive/GameMode",
                "com.feralinteractive.GameMode",
                "ClientCount",
            ])
            .envs(LinuxSystem::user_env())
            .output();
        let Ok(out) = out else {
            return false;
        };
        if !out.status.success() {
            return false;
        }
        parse_gamemode_client_count(&String::from_utf8_lossy(&out.stdout)) > 0
    }
}

fn compile_ci_regexes(patterns: &[String]) -> Result<Vec<Regex>> {
    patterns
        .iter()
        .map(|p| {
            RegexBuilder::new(p)
                .case_insensitive(true)
                .build()
                .map_err(|source| Error::InvalidRegex {
                    pattern: p.clone(),
                    source,
                })
        })
        .collect()
}

impl GameDetector for LinuxGameDetector {
    fn detect_game(&self) -> Option<String> {
        if self.gamemode_active() {
            return Some("Feral GameMode active".to_string());
        }
        if self.game_patterns.is_empty() && self.preset_cmdline_patterns.is_empty() {
            return None;
        }
        let procs = scan_user_processes();
        find_matching_game(
            &self.game_patterns,
            &self.preset_cmdline_patterns,
            &self.ignore_patterns,
            &procs,
        )
    }

    fn matching_unmanaged_job_pids(&self) -> Vec<i32> {
        if self.job_patterns.is_empty() {
            return Vec::new();
        }
        let procs = scan_user_processes();
        find_unmanaged_job_pids(&self.job_patterns, &procs)
    }
}

pub fn parse_gamemode_client_count(stdout: &str) -> u32 {
    stdout
        .split_whitespace()
        .last()
        .and_then(|tok| tok.parse::<u32>().ok())
        .unwrap_or(0)
}

pub fn process_identity(argv: &[String]) -> Option<String> {
    let first = argv.first()?;
    if first.is_empty() {
        return None;
    }
    let normalized = first.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or(first);
    if WRAPPERS.contains(&base) {
        return None;
    }
    let target = argv
        .iter()
        .skip(1)
        .find(|a| !a.is_empty() && !a.starts_with('-'))
        .map(String::as_str)
        .unwrap_or("");
    let ident = format!("{first} {target}").trim().to_string();
    if ident.is_empty() { None } else { Some(ident) }
}

pub fn find_matching_game(
    patterns: &[Regex],
    preset_cmdline_patterns: &[Regex],
    ignore_patterns: &[Regex],
    procs: &[ProcEntry],
) -> Option<String> {
    procs.iter().find_map(|p| {
        let ident = p.identity.as_deref()?;
        if ignore_patterns
            .iter()
            .any(|re| re.is_match(ident) || re.is_match(&p.cmdline))
        {
            return None;
        }
        if patterns.iter().any(|re| re.is_match(ident)) {
            return Some(ident.to_string());
        }
        if preset_cmdline_patterns
            .iter()
            .any(|re| re.is_match(&p.cmdline))
        {
            return Some(ident.to_string());
        }
        None
    })
}

pub fn find_unmanaged_job_pids(patterns: &[Regex], procs: &[ProcEntry]) -> Vec<i32> {
    let pueued_roots: Vec<i32> = procs
        .iter()
        .filter(|p| p.cmd0.rsplit('/').next() == Some("pueued"))
        .map(|p| p.pid)
        .collect();
    let pueue_tree = descendants(procs, &pueued_roots);
    let managed_by_slice: HashSet<i32> = procs
        .iter()
        .filter(|p| {
            p.cgroup.contains("/batch.slice/")
                || p.cgroup.contains("/prio.slice/")
                || p.cgroup.contains("/serve.slice/")
        })
        .map(|p| p.pid)
        .collect();

    let roots: Vec<i32> = procs
        .iter()
        .filter(|p| {
            p.identity
                .as_deref()
                .is_some_and(|ident| patterns.iter().any(|re| re.is_match(ident)))
        })
        .map(|p| p.pid)
        .collect();
    let mut pids: Vec<i32> = descendants(procs, &roots)
        .into_iter()
        .filter(|pid| !pueue_tree.contains(pid) && !managed_by_slice.contains(pid))
        .collect();
    pids.sort_unstable();
    pids
}

fn descendants(procs: &[ProcEntry], roots: &[i32]) -> HashSet<i32> {
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for p in procs {
        children.entry(p.ppid).or_default().push(p.pid);
    }
    let mut found = HashSet::new();
    let mut stack = roots.to_vec();
    while let Some(pid) = stack.pop() {
        if found.insert(pid)
            && let Some(kids) = children.get(&pid)
        {
            stack.extend(kids.iter().copied());
        }
    }
    found
}

fn ancestor_pids() -> HashSet<i32> {
    let mut pids = HashSet::new();
    let mut pid = std::process::id() as i32;
    while pid > 1 {
        pids.insert(pid);
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            break;
        };
        let Some(after) = stat.rsplit_once(')').map(|(_, r)| r) else {
            break;
        };
        let Some(ppid) = after
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<i32>().ok())
        else {
            break;
        };
        if ppid == pid {
            break;
        }
        pid = ppid;
    }
    pids
}

fn scan_user_processes() -> Vec<ProcEntry> {
    let skip = ancestor_pids();
    let uid = LinuxSystem::uid();
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut procs = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Ok(pid) = name.to_string_lossy().parse::<i32>() else {
            continue;
        };
        if skip.contains(&pid) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.uid() != uid {
            continue;
        }
        let Ok(cmdline) = fs::read(path.join("cmdline")) else {
            continue;
        };
        let argv: Vec<String> = cmdline
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        let cmd0 = argv.first().cloned().unwrap_or_default();
        let cmdline_joined = argv.join(" ");
        let identity = process_identity(&argv);
        let cgroup = fs::read_to_string(path.join("cgroup")).unwrap_or_default();
        let Ok(stat) = fs::read_to_string(path.join("stat")) else {
            continue;
        };
        let Some(ppid) = stat
            .rsplit_once(')')
            .and_then(|(_, r)| r.split_whitespace().nth(1))
            .and_then(|s| s.parse::<i32>().ok())
        else {
            continue;
        };
        procs.push(ProcEntry {
            pid,
            ppid,
            identity,
            cmdline: cmdline_joined,
            cmd0,
            cgroup,
        });
    }
    procs
}

pub fn hold_for_game<B: QueueBackend, S: SystemInterface, D: GameDetector>(
    cfg: &GameConfig,
    paths: &StatePaths,
    backend: &B,
    sys: &S,
    detector: &D,
) -> Result<Vec<String>> {
    let _lock = FileLock::acquire(&paths.game_lock())?;
    let boot = sys.boot_id();
    let mut state = GameHoldState::load(paths, &boot);
    let mut newly_held = Vec::new();

    let already_held_groups = state.held_group_names();
    for (group, &mode) in &cfg.pueue_groups {
        if already_held_groups.contains(group) {
            continue;
        }
        let ok = match mode {
            GameGroupAction::Stop => backend.pause_group(group, false).map(|()| Vec::new()),
            GameGroupAction::Requeue => {
                backend.pause_group(group, true)?;
                let snap = backend.snapshot()?;
                let ids: Vec<usize> = snap
                    .tasks
                    .iter()
                    .filter(|t| {
                        t.group == *group
                            && matches!(t.state, TaskState::Running | TaskState::Paused)
                    })
                    .map(|t| t.id)
                    .collect();
                if !ids.is_empty() {
                    backend.kill_tasks(&ids)?;
                }
                Ok(ids)
            }
        };
        if let Ok(ids) = ok {
            state.groups.push(HeldGroup {
                group: group.clone(),
                mode,
                ids,
            });
            newly_held.push(format!("group {group}"));
        }
    }

    let held_pids: HashSet<i32> = state.pids.iter().copied().collect();
    for pid in detector.matching_unmanaged_job_pids() {
        if !held_pids.contains(&pid) {
            let rc = unsafe { libc::kill(pid, libc::SIGSTOP) };
            if rc == 0 {
                state.pids.push(pid);
                newly_held.push(format!("pid {pid}"));
            }
        }
    }

    for name in &cfg.containers {
        if !state.containers.contains(name)
            && container_state(name).as_deref() == Some("running")
            && docker_cmd(&["pause", name]).is_ok()
        {
            state.containers.push(name.clone());
            newly_held.push(format!("container {name}"));
        }
    }

    for unit in &cfg.stop_services {
        if !state.stopped_services.contains(unit)
            && sys.is_user_service_active(unit)
            && sys.stop_user_service(unit).is_ok()
        {
            state.stopped_services.push(unit.clone());
            newly_held.push(format!("service {unit}"));
        }
    }

    for name in &cfg.stop_containers {
        if !state.stopped_containers.contains(name)
            && container_state(name).as_deref() == Some("running")
            && docker_cmd(&["stop", name]).is_ok()
        {
            state.stopped_containers.push(name.clone());
            newly_held.push(format!("container {name}"));
        }
    }

    if !newly_held.is_empty() || state.is_active() {
        state.save(paths, &boot)?;
    }
    Ok(newly_held)
}

pub fn resume_after_game<B: QueueBackend, S: SystemInterface>(
    paths: &StatePaths,
    backend: &B,
    sys: &S,
) -> Result<Vec<String>> {
    let _lock = FileLock::acquire(&paths.game_lock())?;
    let boot = sys.boot_id();
    let state = GameHoldState::load(paths, &boot);
    if !state.is_active() {
        return Ok(Vec::new());
    }

    for &pid in state.pids.iter().rev() {
        unsafe {
            libc::kill(pid, libc::SIGCONT);
        }
    }

    let mut kept = GameHoldState::default();
    let mut resumed = Vec::new();
    if !state.pids.is_empty() {
        resumed.push(format!("{} processes", state.pids.len()));
    }

    for name in &state.containers {
        if container_state(name).as_deref() == Some("paused")
            && docker_cmd(&["unpause", name]).is_err()
        {
            kept.containers.push(name.clone());
        } else {
            resumed.push(format!("container {name}"));
        }
    }

    for name in &state.stopped_containers {
        let st = container_state(name);
        if matches!(st.as_deref(), Some("exited") | Some("created"))
            && docker_cmd(&["start", name]).is_err()
        {
            kept.stopped_containers.push(name.clone());
        } else {
            resumed.push(format!("container {name}"));
        }
    }

    for unit in &state.stopped_services {
        if sys.start_user_service(unit).is_err() {
            kept.stopped_services.push(unit.clone());
        } else {
            resumed.push(format!("service {unit}"));
        }
    }

    for held in &state.groups {
        if !held.ids.is_empty() {
            let mut restarted = false;
            for _ in 0..10 {
                if backend.restart_in_place(&held.ids, false).is_ok() {
                    restarted = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
            if !restarted {
                eprintln!(
                    "jobshift: failed to requeue held tasks {:?} for group {}",
                    held.ids, held.group
                );
            }
        }
        if backend.start_group(&held.group).is_err() {
            kept.groups.push(held.clone());
        } else {
            resumed.push(format!("group {}", held.group));
        }
    }

    kept.save(paths, &boot)?;
    Ok(resumed)
}

pub fn may_start_container<S: SystemInterface, D: GameDetector>(
    paths: &StatePaths,
    sys: &S,
    detector: &D,
    name: &str,
) -> Result<bool> {
    let _lock = FileLock::acquire(&paths.game_lock())?;
    let state = GameHoldState::load(paths, &sys.boot_id());
    if let Some(game) = detector.detect_game() {
        eprintln!("wait: game running ({})", &game[..game.len().min(60)]);
        return Ok(false);
    }
    if state.stopped_containers.iter().any(|c| c == name)
        || state.containers.iter().any(|c| c == name)
    {
        eprintln!("wait: container {name} is held by game-guard");
        return Ok(false);
    }
    if container_state(name).as_deref() != Some("running") && docker_cmd(&["start", name]).is_err()
    {
        eprintln!("wait: cannot start container {name}");
        return Ok(false);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_shell_and_editor_wrappers() {
        assert_eq!(
            process_identity(&["bash".into(), "-c".into(), "Overwatch.exe".into()]),
            None
        );
        assert_eq!(
            process_identity(&["rg".into(), "Overwatch.exe".into()]),
            None
        );
        assert_eq!(
            process_identity(&[
                "Z:\\Games\\Overwatch\\Overwatch.exe".into(),
                "--fullscreen".into()
            ]),
            Some("Z:\\Games\\Overwatch\\Overwatch.exe".into())
        );
    }

    #[test]
    fn excludes_pueue_descendants_through_shells_and_slices_from_unmanaged_jobs() {
        let procs = vec![
            ProcEntry {
                pid: 100,
                ppid: 1,
                identity: Some("/usr/bin/pueued".into()),
                cmdline: "/usr/bin/pueued".into(),
                cmd0: "/usr/bin/pueued".into(),
                cgroup: "0::/user.slice/pueued.service".into(),
            },
            ProcEntry {
                pid: 101,
                ppid: 100,
                identity: None,
                cmdline: "/bin/sh -c kraken".into(),
                cmd0: "/bin/sh".into(),
                cgroup: "0::/user.slice/batch.slice/scope-1".into(),
            },
            ProcEntry {
                pid: 102,
                ppid: 101,
                identity: Some("/home/u/venvs/kraken/bin/kraken ocr".into()),
                cmdline: "/home/u/venvs/kraken/bin/kraken ocr".into(),
                cmd0: "/home/u/venvs/kraken/bin/kraken".into(),
                cgroup: "0::/user.slice/batch.slice/scope-1".into(),
            },
            ProcEntry {
                pid: 200,
                ppid: 1,
                identity: Some("/home/u/venvs/kraken/bin/kraken manual".into()),
                cmdline: "/home/u/venvs/kraken/bin/kraken manual".into(),
                cmd0: "/home/u/venvs/kraken/bin/kraken".into(),
                cgroup: "0::/user.slice/app.slice/terminal".into(),
            },
        ];
        let pats = vec![Regex::new("venvs/kraken/bin/kraken").unwrap()];
        assert_eq!(find_unmanaged_job_pids(&pats, &procs), vec![200]);
    }

    #[test]
    fn presets_detect_steam_umu_gamescope_and_respect_ignore_games() -> Result<()> {
        let cfg = GameConfig {
            games: vec![r"Overwatch\.exe".into()],
            ..Default::default()
        };
        let det = LinuxGameDetector::from_parts(&cfg, &cfg.games)?;

        let steam_client = ProcEntry {
            pid: 10,
            ppid: 1,
            identity: Some("/usr/lib/steam/steam".into()),
            cmdline: "/usr/lib/steam/steam -silent".into(),
            cmd0: "/usr/lib/steam/steam".into(),
            cgroup: String::new(),
        };
        let battlenet_under_umu = ProcEntry {
            pid: 11,
            ppid: 1,
            identity: Some("/usr/bin/umu-run Battle.net.exe".into()),
            cmdline: "/usr/bin/umu-run /games/Battle.net/Battle.net.exe".into(),
            cmd0: "/usr/bin/umu-run".into(),
            cgroup: String::new(),
        };
        // Neither Steam client nor Battle.net launcher should trigger game mode.
        assert_eq!(
            find_matching_game(
                &det.game_patterns,
                &det.preset_cmdline_patterns,
                &det.ignore_patterns,
                &[steam_client.clone(), battlenet_under_umu.clone()]
            ),
            None
        );

        let steam_game = ProcEntry {
            pid: 12,
            ppid: 10,
            identity: Some("/home/u/.local/share/Steam/ubuntu12_32/reaper SteamLaunch".into()),
            cmdline: "/home/u/.local/share/Steam/ubuntu12_32/reaper SteamLaunch AppId=1091500 -- /bin/game".into(),
            cmd0: "/home/u/.local/share/Steam/ubuntu12_32/reaper".into(),
            cgroup: String::new(),
        };
        assert!(
            find_matching_game(
                &det.game_patterns,
                &det.preset_cmdline_patterns,
                &det.ignore_patterns,
                &[steam_client, battlenet_under_umu, steam_game]
            )
            .is_some()
        );

        let heroic_game = ProcEntry {
            pid: 13,
            ppid: 1,
            identity: Some("/usr/bin/umu-run /games/Hades2/Hades2.exe".into()),
            cmdline: "/usr/bin/umu-run /games/Hades2/Hades2.exe".into(),
            cmd0: "/usr/bin/umu-run".into(),
            cgroup: String::new(),
        };
        assert!(
            find_matching_game(
                &det.game_patterns,
                &det.preset_cmdline_patterns,
                &det.ignore_patterns,
                &[heroic_game]
            )
            .is_some()
        );
        Ok(())
    }

    #[test]
    fn clears_stale_pids_on_boot_id_change_but_keeps_groups() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(dir.path().to_path_buf());
        let saved = GameHoldState {
            boot_id: "boot-1".into(),
            pids: vec![1234],
            stopped_containers: vec!["tts-bakeoff".into()],
            groups: vec![HeldGroup {
                group: "gpu".into(),
                mode: GameGroupAction::Requeue,
                ids: vec![7],
            }],
            ..Default::default()
        };
        saved.save(&paths, "boot-1")?;

        let loaded = GameHoldState::load(&paths, "boot-2");
        assert!(loaded.pids.is_empty());
        assert_eq!(loaded.stopped_containers, vec!["tts-bakeoff"]);
        assert_eq!(loaded.groups.len(), 1);
        Ok(())
    }

    #[test]
    fn excludes_serve_slice_processes_from_unmanaged_jobs() {
        let procs = vec![
            ProcEntry {
                pid: 300,
                ppid: 1,
                identity: Some("/home/u/Work/worktrees/fframes-parakeet/target/debug/matchline serve".into()),
                cmdline: "/home/u/Work/worktrees/fframes-parakeet/target/debug/matchline serve".into(),
                cmd0: "/home/u/Work/worktrees/fframes-parakeet/target/debug/matchline".into(),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/serve.slice/jobshift-serve-mt-e2e.service".into(),
            },
            ProcEntry {
                pid: 301,
                ppid: 1,
                identity: Some("/home/u/venvs/whisper/bin/python parakeet_run.py".into()),
                cmdline: "/home/u/venvs/whisper/bin/python parakeet_run.py".into(),
                cmd0: "/home/u/venvs/whisper/bin/python".into(),
                cgroup: "0::/user.slice/user-1000.slice/user@1000.service/app.slice/terminal.scope".into(),
            },
        ];
        let pats = vec![Regex::new("parakeet").unwrap()];
        assert_eq!(find_unmanaged_job_pids(&pats, &procs), vec![301]);
    }

    #[test]
    fn parses_gamemode_client_count() {
        assert_eq!(parse_gamemode_client_count("i 0\n"), 0);
        assert_eq!(parse_gamemode_client_count("i 2\n"), 2);
    }
}
