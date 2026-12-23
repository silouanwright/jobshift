use crate::error::{Error, Result};
use crate::system::LinuxSystem;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskState {
    Queued,
    Running,
    Paused,
    Stashed,
    Locked,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskResult {
    Success,
    Killed,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: usize,
    pub group: String,
    pub state: TaskState,
    pub start: Option<String>,
    pub end: Option<String>,
    pub priority: i32,
    pub deps: Vec<usize>,
    pub label: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub enqueue_at: Option<String>,
    pub result: Option<TaskResult>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GroupStatus {
    Running,
    Paused,
    Reset,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupInfo {
    pub status: GroupStatus,
    pub parallel_tasks: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueSnapshot {
    pub tasks: Vec<Task>,
    pub groups: BTreeMap<String, GroupInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddTaskRequest {
    pub group: String,
    pub label: String,
    pub priority: Option<i32>,
    pub after: Vec<usize>,
    pub command: String,
}

pub trait QueueBackend {
    fn snapshot(&self) -> Result<QueueSnapshot>;
    fn add_task(&self, req: &AddTaskRequest) -> Result<usize>;
    fn set_parallel(&self, group: &str, slots: usize) -> Result<()>;
    fn pause_tasks(&self, ids: &[usize]) -> Result<()>;
    fn start_tasks(&self, ids: &[usize]) -> Result<()>;
    fn kill_tasks_with_signal(&self, ids: &[usize], signal: Option<&str>) -> Result<()>;
    fn kill_tasks(&self, ids: &[usize]) -> Result<()> {
        self.kill_tasks_with_signal(ids, None)
    }
    fn restart_in_place(&self, ids: &[usize], stashed: bool) -> Result<()>;
    fn enqueue_tasks(&self, ids: &[usize]) -> Result<()>;
    fn pause_group(&self, group: &str, wait_only: bool) -> Result<()>;
    fn start_group(&self, group: &str) -> Result<()>;
    fn set_priority(&self, priority: i32, ids: &[usize]) -> Result<()>;
    fn task_log(&self, id: usize, lines: Option<usize>, full: bool) -> Result<String>;
    fn follow_log(&self, id: usize) -> Result<()>;
    fn wait_tasks(&self, ids: &[usize], quiet: bool, status: Option<&str>) -> Result<()>;
    fn clean(&self, successful_only: bool, group: Option<&str>) -> Result<()>;
}

#[derive(Debug, Clone)]
pub struct PueueCliBackend {
    pub binary: String,
    pub timeout: Duration,
}

impl PueueCliBackend {
    pub fn new(timeout_seconds: u64) -> Self {
        Self {
            binary: "pueue".to_string(),
            timeout: Duration::from_secs(timeout_seconds.max(1)),
        }
    }

    fn run_pueue(&self, args: &[&str]) -> Result<String> {
        use std::io::Read;

        let mut child = Command::new(&self.binary)
            .args(args)
            .envs(LinuxSystem::user_env())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error::BackendUnavailable(format!("cannot run '{}': {e}", self.binary)))?;

        // Drain stdout and stderr concurrently so large `pueue status --json` payloads (>64 KiB)
        // never deadlock on a full pipe buffer while polling for the timeout.
        let stdout_handle = child.stdout.take().map(|mut pipe| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.read_to_end(&mut buf);
                buf
            })
        });
        let stderr_handle = child.stderr.take().map(|mut pipe| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.read_to_end(&mut buf);
                buf
            })
        });

        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait()? {
                Some(status) => break status,
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Error::BackendUnavailable(format!(
                        "{} {} timed out after {}s",
                        self.binary,
                        args.join(" "),
                        self.timeout.as_secs()
                    )));
                }
                None => std::thread::sleep(Duration::from_millis(10)),
            }
        };

        let stdout = stdout_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let stderr = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        if !status.success() {
            return Err(Error::CommandFailed {
                cmd: format!("{} {}", self.binary, args.join(" ")),
                detail: String::from_utf8_lossy(&stderr).trim().to_string(),
            });
        }
        Ok(String::from_utf8_lossy(&stdout).into_owned())
    }
}

impl QueueBackend for PueueCliBackend {
    fn snapshot(&self) -> Result<QueueSnapshot> {
        let stdout = self.run_pueue(&["status", "--json"])?;
        parse_pueue_snapshot(&stdout)
    }

    fn add_task(&self, req: &AddTaskRequest) -> Result<usize> {
        let mut owned: Vec<String> = vec![
            "add".into(),
            "--print-task-id".into(),
            "-g".into(),
            req.group.clone(),
            "-l".into(),
            req.label.clone(),
        ];
        if let Some(p) = req.priority {
            owned.push("--priority".into());
            owned.push(p.to_string());
        }
        if !req.after.is_empty() {
            owned.push("--after".into());
            for id in &req.after {
                owned.push(id.to_string());
            }
        }
        owned.push("--".into());
        owned.push(req.command.clone());
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let stdout = self.run_pueue(&refs)?;
        stdout
            .trim()
            .parse::<usize>()
            .map_err(|_| Error::CommandFailed {
                cmd: "pueue add".into(),
                detail: format!("unexpected task id output: '{}'", stdout.trim()),
            })
    }

    fn set_parallel(&self, group: &str, slots: usize) -> Result<()> {
        let slots_str = slots.to_string();
        self.run_pueue(&["parallel", &slots_str, "-g", group])?;
        Ok(())
    }

    fn pause_tasks(&self, ids: &[usize]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut args = vec!["pause".to_string()];
        args.extend(ids.iter().map(usize::to_string));
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.run_pueue(&refs)?;
        Ok(())
    }

    fn start_tasks(&self, ids: &[usize]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut args = vec!["start".to_string()];
        args.extend(ids.iter().map(usize::to_string));
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.run_pueue(&refs)?;
        Ok(())
    }

    fn kill_tasks_with_signal(&self, ids: &[usize], signal: Option<&str>) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut args = vec!["kill".to_string()];
        if let Some(sig) = signal {
            args.push("-s".to_string());
            args.push(sig.to_string());
        }
        args.extend(ids.iter().map(usize::to_string));
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.run_pueue(&refs)?;
        Ok(())
    }

    fn restart_in_place(&self, ids: &[usize], stashed: bool) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut args = vec!["restart".to_string(), "--in-place".to_string()];
        if stashed {
            args.push("--stashed".to_string());
        }
        args.extend(ids.iter().map(usize::to_string));
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.run_pueue(&refs)?;
        Ok(())
    }

    fn enqueue_tasks(&self, ids: &[usize]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut args = vec!["enqueue".to_string()];
        args.extend(ids.iter().map(usize::to_string));
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.run_pueue(&refs)?;
        Ok(())
    }

    fn pause_group(&self, group: &str, wait_only: bool) -> Result<()> {
        if wait_only {
            self.run_pueue(&["pause", "-g", group, "--wait"])?;
        } else {
            self.run_pueue(&["pause", "-g", group])?;
        }
        Ok(())
    }

    fn start_group(&self, group: &str) -> Result<()> {
        self.run_pueue(&["start", "-g", group])?;
        Ok(())
    }

    fn set_priority(&self, priority: i32, ids: &[usize]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        // Stock pueue only edits queued task priority through $EDITOR.
        let script_path =
            std::env::temp_dir().join(format!("jobshift-prio-{}.sh", std::process::id()));
        let script = format!(
            "#!/bin/sh\nexec sed -i -E \"s/^priority = .*/priority = {priority}/\" \"$@\"\n"
        );
        fs::write(&script_path, script).map_err(|source| Error::WriteFile {
            path: script_path.clone(),
            source,
        })?;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o700))?;

        let mut args = vec!["edit".to_string()];
        args.extend(ids.iter().map(usize::to_string));
        let out = Command::new(&self.binary)
            .args(&args)
            .envs(LinuxSystem::user_env())
            .env("EDITOR", &script_path)
            .env("VISUAL", &script_path)
            .output();
        let _ = fs::remove_file(&script_path);
        let out = out?;
        if !out.status.success() {
            return Err(Error::CommandFailed {
                cmd: format!("pueue edit (priority {priority})"),
                detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(())
    }

    fn task_log(&self, id: usize, lines: Option<usize>, full: bool) -> Result<String> {
        let id_s = id.to_string();
        if full {
            self.run_pueue(&["log", "--full", &id_s])
        } else if let Some(n) = lines {
            let n_s = n.to_string();
            self.run_pueue(&["log", "--lines", &n_s, &id_s])
        } else {
            self.run_pueue(&["log", &id_s])
        }
    }

    fn follow_log(&self, id: usize) -> Result<()> {
        let status = Command::new(&self.binary)
            .args(["follow", &id.to_string()])
            .envs(LinuxSystem::user_env())
            .status()?;
        if !status.success() {
            return Err(Error::CommandFailed {
                cmd: format!("{} follow {id}", self.binary),
                detail: format!("exit status {status}"),
            });
        }
        Ok(())
    }

    fn wait_tasks(&self, ids: &[usize], quiet: bool, status: Option<&str>) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut args = vec!["wait".to_string()];
        if quiet {
            args.push("--quiet".to_string());
        }
        if let Some(st) = status {
            args.push("--status".to_string());
            args.push(st.to_string());
        }
        args.extend(ids.iter().map(usize::to_string));
        let mut cmd = Command::new(&self.binary);
        cmd.args(&args).envs(LinuxSystem::user_env());
        if quiet {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
        // `pueue wait` exits non-zero when a waited task fails; callers inspect `snapshot()` for
        // the real task outcome and exit code.
        let _ = cmd.status()?;
        Ok(())
    }

    fn clean(&self, successful_only: bool, group: Option<&str>) -> Result<()> {
        let mut args = vec!["clean".to_string()];
        if successful_only {
            args.push("-s".to_string());
        }
        if let Some(g) = group {
            args.push("-g".to_string());
            args.push(g.to_string());
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.run_pueue(&refs)?;
        Ok(())
    }
}

#[derive(Deserialize)]
struct RawSnapshot {
    #[serde(default)]
    tasks: BTreeMap<String, RawTask>,
    #[serde(default)]
    groups: BTreeMap<String, RawGroup>,
}

#[derive(Deserialize)]
struct RawGroup {
    #[serde(default)]
    status: String,
    #[serde(default = "default_parallel_tasks")]
    parallel_tasks: usize,
}

fn default_parallel_tasks() -> usize {
    1
}

#[derive(Deserialize)]
struct RawTask {
    #[serde(default)]
    id: usize,
    #[serde(default = "default_group_name")]
    group: String,
    #[serde(default)]
    priority: i32,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    original_command: Option<String>,
    #[serde(default)]
    dependencies: Vec<usize>,
    #[serde(default)]
    status: Option<RawTaskStatus>,
}

fn default_group_name() -> String {
    "default".to_string()
}

#[derive(Deserialize)]
struct RawStatusInner {
    #[serde(default)]
    start: Option<String>,
    #[serde(default)]
    end: Option<String>,
    #[serde(default)]
    enqueue_at: Option<String>,
    #[serde(default)]
    result: Option<RawTaskResult>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawTaskStatus {
    Unit(String),
    Map(BTreeMap<String, RawStatusInner>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawTaskResult {
    Unit(String),
    Map(BTreeMap<String, Value>),
}

pub fn parse_pueue_snapshot(raw: &str) -> Result<QueueSnapshot> {
    let root: RawSnapshot = serde_json::from_str(raw)?;
    let mut tasks = Vec::with_capacity(root.tasks.len());
    for v in root.tasks.into_values() {
        let (state, start, end, enqueue_at, result) = parse_raw_task_status(v.status);
        tasks.push(Task {
            id: v.id,
            group: v.group,
            state,
            start,
            end,
            priority: v.priority,
            deps: v.dependencies,
            label: v.label.unwrap_or_default(),
            command: v.command.or(v.original_command).unwrap_or_default(),
            enqueue_at,
            result,
        });
    }
    tasks.sort_by_key(|t| t.id);

    let mut groups = BTreeMap::new();
    for (name, v) in root.groups {
        let status = match v.status.as_str() {
            "Paused" => GroupStatus::Paused,
            "Reset" => GroupStatus::Reset,
            _ => GroupStatus::Running,
        };
        groups.insert(
            name,
            GroupInfo {
                status,
                parallel_tasks: v.parallel_tasks,
            },
        );
    }

    Ok(QueueSnapshot { tasks, groups })
}

fn parse_raw_task_status(
    status: Option<RawTaskStatus>,
) -> (
    TaskState,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<TaskResult>,
) {
    match status {
        None => (TaskState::Queued, None, None, None, None),
        Some(RawTaskStatus::Unit(s)) => (str_to_state(&s), None, None, None, None),
        Some(RawTaskStatus::Map(map)) => {
            let Some((key, inner)) = map.into_iter().next() else {
                return (TaskState::Queued, None, None, None, None);
            };
            let state = str_to_state(&key);
            let result = if state == TaskState::Done {
                inner.result.map(parse_raw_task_result)
            } else {
                None
            };
            (state, inner.start, inner.end, inner.enqueue_at, result)
        }
    }
}

fn str_to_state(name: &str) -> TaskState {
    match name {
        "Running" => TaskState::Running,
        "Paused" => TaskState::Paused,
        "Stashed" => TaskState::Stashed,
        "Locked" => TaskState::Locked,
        "Done" => TaskState::Done,
        _ => TaskState::Queued,
    }
}

fn parse_raw_task_result(v: RawTaskResult) -> TaskResult {
    match v {
        RawTaskResult::Unit(s) => match s.as_str() {
            "Success" => TaskResult::Success,
            "Killed" => TaskResult::Killed,
            _ => TaskResult::Failed(s),
        },
        RawTaskResult::Map(map) => {
            if let Some((k, val)) = map.into_iter().next() {
                TaskResult::Failed(format!("{k}:{val}"))
            } else {
                TaskResult::Failed("unknown".to_string())
            }
        }
    }
}

pub fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@%+=:,./-_".contains(&b))
    {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

pub fn shell_join(args: &[String]) -> String {
    args.iter()
        .map(|a| shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pueue_v4_status_json() -> Result<()> {
        let sample = r#"{
          "groups": {
            "cpu": {"status": "Running", "parallel_tasks": 4},
            "gpu": {"status": "Paused", "parallel_tasks": 1}
          },
          "tasks": {
            "1": {
              "id": 1,
              "group": "cpu",
              "priority": 0,
              "label": "ocr-PG001",
              "dependencies": [],
              "status": {"Running": {"enqueued_at": "2026-12-12T10:00:00Z", "start": "2026-12-12T10:00:01Z"}}
            },
            "2": {
              "id": 2,
              "group": "gpu",
              "priority": 10,
              "label": "tts-book",
              "dependencies": [1],
              "status": {"Done": {"start": "2026-12-12T09:00:00Z", "end": "2026-12-12T09:30:00Z", "result": "Killed"}}
            }
          }
        }"#;
        let snap = parse_pueue_snapshot(sample)?;
        assert_eq!(snap.groups["cpu"].parallel_tasks, 4);
        assert_eq!(snap.groups["gpu"].status, GroupStatus::Paused);
        assert_eq!(snap.tasks.len(), 2);
        assert_eq!(snap.tasks[0].state, TaskState::Running);
        assert_eq!(snap.tasks[1].result, Some(TaskResult::Killed));
        assert_eq!(snap.tasks[1].deps, vec![1]);
        Ok(())
    }

    #[test]
    fn quotes_shell_arguments_safely() {
        assert_eq!(shell_quote("simple/path-1.txt"), "simple/path-1.txt");
        assert_eq!(shell_quote("hello world"), "'hello world'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn parses_typed_snapshot_skipping_envs_and_handling_all_variants() -> Result<()> {
        let sample = r#"{
          "groups": {
            "cpu": {"status": "Running", "parallel_tasks": 4}
          },
          "tasks": {
            "1": {
              "id": 1,
              "group": "cpu",
              "priority": 0,
              "label": "ok",
              "command": "echo hi",
              "envs": {"HUGE_VAR": "x", "PATH": "/bin"},
              "dependencies": [],
              "status": {"Done": {"start": "2026-12-12T09:00:00Z", "end": "2026-12-12T09:01:00Z", "result": {"Failed": 101}}}
            },
            "2": {
              "id": 2,
              "group": "cpu",
              "priority": 0,
              "label": "spawn-err",
              "envs": {"FOO": "bar"},
              "dependencies": [],
              "status": {"Done": {"result": {"FailedToSpawn": "No such file"}}}
            },
            "3": {
              "id": 3,
              "group": "cpu",
              "priority": 0,
              "label": "stashed",
              "dependencies": [],
              "status": {"Stashed": {"enqueue_at": "2026-12-24T00:00:00Z"}}
            },
            "4": {
              "id": 4,
              "group": "cpu",
              "priority": 0,
              "label": "queued-unit",
              "dependencies": [],
              "status": "Queued"
            }
          }
        }"#;
        let snap = parse_pueue_snapshot(sample)?;
        assert_eq!(snap.tasks.len(), 4);
        assert_eq!(
            snap.tasks[0].result,
            Some(TaskResult::Failed("Failed:101".into()))
        );
        assert_eq!(
            snap.tasks[1].result,
            Some(TaskResult::Failed("FailedToSpawn:\"No such file\"".into()))
        );
        assert_eq!(snap.tasks[2].state, TaskState::Stashed);
        assert_eq!(
            snap.tasks[2].enqueue_at.as_deref(),
            Some("2026-12-24T00:00:00Z")
        );
        assert_eq!(snap.tasks[3].state, TaskState::Queued);
        Ok(())
    }
}
