use crate::backend::{QueueBackend, TaskState};
use crate::cli::{
    CancelArgs, CleanArgs, DoctorArgs, GameStatusArgs, ListArgs, ListStateArg, LogArgs, ModeArgs,
    OverrideModeArg, PriorityArgs, RetryArgs, ServeListArgs, ServeLogsArgs, ServeStartArgs,
    ServeStopArgs, ShowArgs, StatusArgs, SubmitArgs, WaitArgs, build_status, filter_tasks,
    find_command_meta, find_task, handle_wait, now_secs, plan_submission,
};
use crate::config::{Config, StatePaths, parse_duration_secs};
use crate::doctor::run_doctor;
use crate::error::Result;
use crate::game::{GameDetector, GameHoldState, LinuxGameDetector};
use crate::governor::{clear_mode_override, set_mode_override};
use crate::serve;
use crate::system::{LinuxSystem, SystemInterface};
use schemars::{JsonSchema, schema_for};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use usage_rs::spec::Effect;

const PROTOCOL_VERSION: &str = "2024-11-05";

#[derive(Clone, Copy)]
struct ToolSpec {
    name: &'static str,
    cli_path: &'static [&'static str],
    schema: fn() -> Value,
}

fn schema_value<T: JsonSchema>() -> Value {
    serde_json::to_value(schema_for!(T)).unwrap_or_else(|_| json!({ "type": "object" }))
}

const TOOLS: &[ToolSpec] = &[
    ToolSpec {
        name: "jobshift_status",
        cli_path: &["status"],
        schema: schema_value::<StatusArgs>,
    },
    ToolSpec {
        name: "jobshift_list",
        cli_path: &["list"],
        schema: schema_value::<ListArgs>,
    },
    ToolSpec {
        name: "jobshift_show",
        cli_path: &["show"],
        schema: schema_value::<ShowArgs>,
    },
    ToolSpec {
        name: "jobshift_wait",
        cli_path: &["wait"],
        schema: schema_value::<WaitArgs>,
    },
    ToolSpec {
        name: "jobshift_log",
        cli_path: &["log"],
        schema: schema_value::<LogArgs>,
    },
    ToolSpec {
        name: "jobshift_game_status",
        cli_path: &["game-status"],
        schema: schema_value::<GameStatusArgs>,
    },
    ToolSpec {
        name: "jobshift_doctor",
        cli_path: &["doctor"],
        schema: schema_value::<DoctorArgs>,
    },
    ToolSpec {
        name: "jobshift_serve_list",
        cli_path: &["serve", "list"],
        schema: schema_value::<ServeListArgs>,
    },
    ToolSpec {
        name: "jobshift_serve_logs",
        cli_path: &["serve", "logs"],
        schema: schema_value::<ServeLogsArgs>,
    },
    ToolSpec {
        name: "jobshift_submit",
        cli_path: &["submit"],
        schema: schema_value::<SubmitArgs>,
    },
    ToolSpec {
        name: "jobshift_retry",
        cli_path: &["retry"],
        schema: schema_value::<RetryArgs>,
    },
    ToolSpec {
        name: "jobshift_priority",
        cli_path: &["priority"],
        schema: schema_value::<PriorityArgs>,
    },
    ToolSpec {
        name: "jobshift_mode",
        cli_path: &["mode"],
        schema: schema_value::<ModeArgs>,
    },
    ToolSpec {
        name: "jobshift_serve_start",
        cli_path: &["serve", "start"],
        schema: schema_value::<ServeStartArgs>,
    },
    ToolSpec {
        name: "jobshift_serve_stop",
        cli_path: &["serve", "stop"],
        schema: schema_value::<ServeStopArgs>,
    },
    ToolSpec {
        name: "jobshift_cancel",
        cli_path: &["cancel"],
        schema: schema_value::<CancelArgs>,
    },
    ToolSpec {
        name: "jobshift_clean",
        cli_path: &["clean"],
        schema: schema_value::<CleanArgs>,
    },
];

fn tool_effect(spec: &ToolSpec) -> Option<Effect> {
    find_command_meta(spec.cli_path).and_then(|meta| meta.effect())
}

fn tool_is_read_only(spec: &ToolSpec) -> bool {
    matches!(tool_effect(spec), Some(Effect::Read))
}

fn tool_definitions(read_only: bool) -> Vec<Value> {
    TOOLS
        .iter()
        .filter(|spec| !read_only || tool_is_read_only(spec))
        .map(|spec| {
            let meta = find_command_meta(spec.cli_path);
            let description = meta.and_then(|m| m.about).unwrap_or("JobShift CLI tool");
            let effect = meta.and_then(|m| m.effect());
            let read_only_hint = matches!(effect, Some(Effect::Read));
            let destructive_hint = matches!(effect, Some(Effect::Destructive));
            json!({
                "name": spec.name,
                "description": description,
                "inputSchema": (spec.schema)(),
                "annotations": {
                    "readOnlyHint": read_only_hint,
                    "destructiveHint": destructive_hint,
                }
            })
        })
        .collect()
}

fn parse_tool_args<T: DeserializeOwned>(args: &Value) -> std::result::Result<T, String> {
    serde_json::from_value(args.clone()).map_err(|e| format!("invalid arguments: {e}"))
}

pub fn serve_stdio<B: QueueBackend>(
    cfg: &Config,
    paths: &StatePaths,
    backend: &B,
    read_only: bool,
    reader: impl BufRead,
    mut writer: impl Write,
) -> Result<()> {
    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {"code": -32700, "message": format!("parse error: {e}")}
                });
                writeln!(writer, "{err}")?;
                writer.flush()?;
                continue;
            }
        };
        if let Some(resp) = handle_request(cfg, paths, backend, read_only, &req) {
            writeln!(writer, "{resp}")?;
            writer.flush()?;
        }
    }
    Ok(())
}

pub fn handle_request<B: QueueBackend>(
    cfg: &Config,
    paths: &StatePaths,
    backend: &B,
    read_only: bool,
    req: &Value,
) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");

    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let id = id.unwrap_or(Value::Null);

    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "jobshift",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        })),
        "ping" => Some(json!({"jsonrpc": "2.0", "id": id, "result": {}})),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "tools": tool_definitions(read_only) }
        })),
        "tools/call" => {
            let params = req.get("params").cloned().unwrap_or(Value::Null);
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let (text, is_error) = match dispatch_tool(cfg, paths, backend, read_only, name, &args)
            {
                Ok(val) => (
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string()),
                    false,
                ),
                Err(msg) => (msg, true),
            };
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [{ "type": "text", "text": text }],
                    "isError": is_error
                }
            }))
        }
        other => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("method not found: {other}") }
        })),
    }
}

fn dispatch_tool<B: QueueBackend>(
    cfg: &Config,
    paths: &StatePaths,
    backend: &B,
    read_only: bool,
    name: &str,
    args: &Value,
) -> std::result::Result<Value, String> {
    let Some(spec) = TOOLS.iter().find(|t| t.name == name) else {
        return Err(format!("unknown tool: {name}"));
    };
    if read_only && !tool_is_read_only(spec) {
        return Err(format!("tool '{name}' disabled in --read-only mode"));
    }

    match name {
        "jobshift_status" => {
            let _: StatusArgs = parse_tool_args(args)?;
            let status = build_status(cfg, paths, backend, now_secs());
            serde_json::to_value(status).map_err(|e| e.to_string())
        }
        "jobshift_list" => {
            let a: ListArgs = parse_tool_args(args)?;
            let snap = backend.snapshot().map_err(|e| e.to_string())?;
            let state = if a.all {
                ListStateArg::All
            } else {
                a.state.unwrap_or(ListStateArg::Active)
            };
            let limit = a.limit.unwrap_or(50);
            let rows = filter_tasks(&snap, a.group.as_deref(), state, limit);
            serde_json::to_value(rows).map_err(|e| e.to_string())
        }
        "jobshift_show" => {
            let a: ShowArgs = parse_tool_args(args)?;
            let task = find_task(backend, a.id).map_err(|e| e.to_string())?;
            serde_json::to_value(task).map_err(|e| e.to_string())
        }
        "jobshift_wait" => {
            let a: WaitArgs = parse_tool_args(args)?;
            if a.ids.is_empty() {
                return Err("ids must contain at least one task id".into());
            }
            let outcome = handle_wait(backend, &a).map_err(|e| e.to_string())?;
            serde_json::to_value(outcome).map_err(|e| e.to_string())
        }
        "jobshift_log" => {
            let a: LogArgs = parse_tool_args(args)?;
            let text = backend
                .task_log(a.id, a.lines, a.full)
                .map_err(|e| e.to_string())?;
            Ok(json!({ "id": a.id, "log": text }))
        }
        "jobshift_game_status" => {
            let _: GameStatusArgs = parse_tool_args(args)?;
            let detector = LinuxGameDetector::new(&cfg.game).map_err(|e| e.to_string())?;
            let hold = GameHoldState::load(paths, &LinuxSystem.boot_id());
            Ok(json!({
                "game": detector.detect_game(),
                "matching_jobs": detector.matching_unmanaged_job_pids(),
                "paused": hold,
            }))
        }
        "jobshift_doctor" => {
            let _: DoctorArgs = parse_tool_args(args)?;
            let report = run_doctor(cfg, paths, backend, now_secs());
            serde_json::to_value(report).map_err(|e| e.to_string())
        }
        "jobshift_serve_list" => {
            let a: ServeListArgs = parse_tool_args(args)?;
            let list = serve::list_servers(cfg, paths, !a.all);
            serde_json::to_value(list).map_err(|e| e.to_string())
        }
        "jobshift_serve_logs" => {
            let a: ServeLogsArgs = parse_tool_args(args)?;
            let log = serve::server_logs_text(&a.name, a.lines).map_err(|e| e.to_string())?;
            Ok(json!({ "name": a.name, "log": log }))
        }
        "jobshift_submit" => {
            let a: SubmitArgs = parse_tool_args(args)?;
            if a.command.is_empty() {
                return Err("command array must not be empty".into());
            }
            let req = plan_submission(cfg, &a).map_err(|e| e.to_string())?;
            let snap = backend.snapshot().map_err(|e| e.to_string())?;
            let (id, deduplicated) = if let Some(existing) = snap.tasks.iter().find(|t| {
                t.label == req.label
                    && matches!(
                        t.state,
                        TaskState::Queued
                            | TaskState::Running
                            | TaskState::Paused
                            | TaskState::Stashed
                            | TaskState::Locked
                    )
            }) {
                (existing.id, true)
            } else {
                (backend.add_task(&req).map_err(|e| e.to_string())?, false)
            };

            if a.wait {
                let wait_args = WaitArgs {
                    ids: vec![id],
                    follow: false,
                    tail: a.tail,
                    quiet: true,
                    json: true,
                };
                let outcome = handle_wait(backend, &wait_args).map_err(|e| e.to_string())?;
                return Ok(json!({
                    "id": id,
                    "group": req.group,
                    "label": req.label,
                    "deduplicated": deduplicated,
                    "outcome": outcome,
                }));
            }

            Ok(json!({
                "id": id,
                "group": req.group,
                "label": req.label,
                "deduplicated": deduplicated,
            }))
        }
        "jobshift_cancel" => {
            let a: CancelArgs = parse_tool_args(args)?;
            if a.ids.is_empty() {
                return Err("ids must contain at least one task id".into());
            }
            backend
                .kill_tasks_with_signal(&a.ids, a.signal.as_deref())
                .map_err(|e| e.to_string())?;
            Ok(json!({ "cancelled": a.ids, "signal": a.signal }))
        }
        "jobshift_retry" => {
            let a: RetryArgs = parse_tool_args(args)?;
            if a.ids.is_empty() {
                return Err("ids must contain at least one task id".into());
            }
            backend
                .restart_in_place(&a.ids, false)
                .map_err(|e| e.to_string())?;
            Ok(json!({ "restarted": a.ids }))
        }
        "jobshift_priority" => {
            let a: PriorityArgs = parse_tool_args(args)?;
            if a.ids.is_empty() {
                return Err("ids must contain at least one task id".into());
            }
            backend
                .set_priority(a.level, &a.ids)
                .map_err(|e| e.to_string())?;
            Ok(json!({ "level": a.level, "ids": a.ids }))
        }
        "jobshift_clean" => {
            let a: CleanArgs = parse_tool_args(args)?;
            backend
                .clean(a.successful_only, a.group.as_deref())
                .map_err(|e| e.to_string())?;
            Ok(json!({
                "cleaned": true,
                "successful_only": a.successful_only,
                "group": a.group,
            }))
        }
        "jobshift_mode" => {
            let a: ModeArgs = parse_tool_args(args)?;
            match a.mode {
                OverrideModeArg::Auto => clear_mode_override(paths).map_err(|e| e.to_string())?,
                OverrideModeArg::Low | OverrideModeArg::Full => {
                    let dur_s = a.duration.as_deref().unwrap_or(&cfg.override_default);
                    let secs = parse_duration_secs(dur_s).map_err(|e| e.to_string())?;
                    let mode_s = match a.mode {
                        OverrideModeArg::Low => "low",
                        OverrideModeArg::Full => "full",
                        OverrideModeArg::Auto => unreachable!(),
                    };
                    set_mode_override(paths, mode_s, now_secs() + secs)
                        .map_err(|e| e.to_string())?;
                }
            }
            let status = build_status(cfg, paths, backend, now_secs());
            serde_json::to_value(status).map_err(|e| e.to_string())
        }
        "jobshift_serve_start" => {
            let a: ServeStartArgs = parse_tool_args(args)?;
            let ttl_secs = match a.ttl.as_deref() {
                Some("0") | Some("none") | Some("persist") => None,
                Some(raw) => Some(parse_duration_secs(raw).map_err(|e| e.to_string())?),
                None => Some(serve::DEFAULT_TTL_SECS),
            };
            let rec = serve::start_server(cfg, paths, &a.name, a.url, ttl_secs, a.cwd, a.command)
                .map_err(|e| e.to_string())?;
            serde_json::to_value(rec).map_err(|e| e.to_string())
        }
        "jobshift_serve_stop" => {
            let a: ServeStopArgs = parse_tool_args(args)?;
            if a.all {
                let stopped = serve::stop_all_servers(paths).map_err(|e| e.to_string())?;
                Ok(json!({ "stopped": stopped }))
            } else if let Some(name) = a.name {
                let removed = serve::stop_server(paths, &name).map_err(|e| e.to_string())?;
                Ok(json!({ "stopped": name, "was_registered": removed }))
            } else {
                Err("serve stop requires a server name or all=true".into())
            }
        }
        other => Err(format!("unknown tool: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{AddTaskRequest, QueueSnapshot, Task, TaskResult};
    use std::cell::RefCell;
    use std::io::Cursor;

    #[derive(Default)]
    struct DummyBackend {
        snap: QueueSnapshot,
        ops: RefCell<Vec<String>>,
    }

    impl DummyBackend {
        fn with_tasks(tasks: Vec<Task>) -> Self {
            Self {
                snap: QueueSnapshot {
                    tasks,
                    groups: Default::default(),
                },
                ops: RefCell::new(Vec::new()),
            }
        }
    }

    impl QueueBackend for DummyBackend {
        fn snapshot(&self) -> Result<QueueSnapshot> {
            Ok(self.snap.clone())
        }
        fn add_task(&self, _req: &AddTaskRequest) -> Result<usize> {
            Ok(99)
        }
        fn set_parallel(&self, _group: &str, _slots: usize) -> Result<()> {
            Ok(())
        }
        fn pause_tasks(&self, _ids: &[usize]) -> Result<()> {
            Ok(())
        }
        fn start_tasks(&self, _ids: &[usize]) -> Result<()> {
            Ok(())
        }
        fn kill_tasks_with_signal(&self, ids: &[usize], signal: Option<&str>) -> Result<()> {
            self.ops
                .borrow_mut()
                .push(format!("kill:{ids:?}:{signal:?}"));
            Ok(())
        }
        fn restart_in_place(&self, _ids: &[usize], _stashed: bool) -> Result<()> {
            Ok(())
        }
        fn enqueue_tasks(&self, _ids: &[usize]) -> Result<()> {
            Ok(())
        }
        fn pause_group(&self, _group: &str, _wait_only: bool) -> Result<()> {
            Ok(())
        }
        fn start_group(&self, _group: &str) -> Result<()> {
            Ok(())
        }
        fn set_priority(&self, _priority: i32, _ids: &[usize]) -> Result<()> {
            Ok(())
        }
        fn task_log(&self, id: usize, _lines: Option<usize>, full: bool) -> Result<String> {
            Ok(format!("hello from {id} full={full}"))
        }
        fn follow_log(&self, _id: usize) -> Result<()> {
            Ok(())
        }
        fn wait_tasks(&self, _ids: &[usize], _quiet: bool, _status: Option<&str>) -> Result<()> {
            Ok(())
        }
        fn clean(&self, successful_only: bool, group: Option<&str>) -> Result<()> {
            self.ops
                .borrow_mut()
                .push(format!("clean:{successful_only}:{group:?}"));
            Ok(())
        }
    }

    #[test]
    fn every_mcp_tool_resolves_in_cli_spec_and_matches_effect() {
        for spec in TOOLS {
            let meta = find_command_meta(spec.cli_path)
                .unwrap_or_else(|| panic!("missing CLI spec for {:?}", spec.cli_path));
            assert!(
                meta.about.is_some_and(|s| !s.is_empty()),
                "tool {} has empty description in CLI spec",
                spec.name
            );
            assert!(
                meta.effect().is_some(),
                "tool {} missing usage effect annotation",
                spec.name
            );
            let schema = (spec.schema)();
            assert_eq!(
                schema["type"], "object",
                "tool {} schema not object",
                spec.name
            );
        }

        let full = tool_definitions(false);
        assert_eq!(full.len(), 17);
        let ro = tool_definitions(true);
        assert_eq!(ro.len(), 9);
        assert!(ro.iter().all(|t| t["annotations"]["readOnlyHint"] == true));
    }

    #[test]
    fn mcp_handles_initialize_tools_list_and_submit() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(dir.path().to_path_buf());
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"jobshift_submit\",\"arguments\":{\"group\":\"cpu\",\"label\":\"demo\",\"command\":[\"echo\",\"hi\"],\"priority\":true}}}\n"
        );
        let mut out = Vec::new();
        serve_stdio(
            &Config::default(),
            &paths,
            &DummyBackend::default(),
            false,
            Cursor::new(input),
            &mut out,
        )?;
        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], "jobshift");
        assert_eq!(lines[1]["result"]["tools"].as_array().unwrap().len(), 17);
        assert_eq!(lines[2]["result"]["isError"], false);
        assert!(
            lines[2]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("\"id\": 99")
        );
        Ok(())
    }

    #[test]
    fn mcp_read_only_blocks_write_and_destructive_and_forwards_new_tools() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(dir.path().to_path_buf());
        let backend = DummyBackend::with_tasks(vec![Task {
            id: 42,
            group: "prio".into(),
            state: TaskState::Done,
            start: None,
            end: None,
            priority: 0,
            deps: vec![],
            label: "demo-42".into(),
            command: "echo ok".into(),
            enqueue_at: None,
            result: Some(TaskResult::Success),
        }]);

        let blocked = handle_request(
            &Config::default(),
            &paths,
            &backend,
            true,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "jobshift_clean", "arguments": {} }
            }),
        )
        .unwrap();
        assert_eq!(blocked["result"]["isError"], true);

        let show = handle_request(
            &Config::default(),
            &paths,
            &backend,
            true,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "jobshift_show", "arguments": { "id": 42 } }
            }),
        )
        .unwrap();
        assert_eq!(show["result"]["isError"], false);
        assert!(
            show["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("demo-42")
        );

        let cancel = handle_request(
            &Config::default(),
            &paths,
            &backend,
            false,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "jobshift_cancel", "arguments": { "ids": [42], "signal": "sigterm" } }
            }),
        )
        .unwrap();
        assert_eq!(cancel["result"]["isError"], false);
        assert!(
            backend
                .ops
                .borrow()
                .contains(&"kill:[42]:Some(\"sigterm\")".to_string())
        );
    }
}
