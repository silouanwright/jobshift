use crate::backend::{QueueBackend, TaskState};
use crate::cli::{ListStateArg, SubmitArgs, build_status, filter_tasks, now_secs, plan_submission};
use crate::config::{Config, StatePaths, parse_duration_secs};
use crate::error::Result;
use crate::governor::{clear_mode_override, set_mode_override};
use serde_json::{Value, json};
use std::io::{BufRead, Write};

const PROTOCOL_VERSION: &str = "2024-11-05";

pub fn serve_stdio<B: QueueBackend>(
    cfg: &Config,
    paths: &StatePaths,
    backend: &B,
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
        if let Some(resp) = handle_request(cfg, paths, backend, &req) {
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
    req: &Value,
) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");

    // Notifications (no id) require no response.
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
            "result": { "tools": tool_definitions() }
        })),
        "tools/call" => {
            let params = req.get("params").cloned().unwrap_or(Value::Null);
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let (text, is_error) = match dispatch_tool(cfg, paths, backend, name, &args) {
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

fn tool_definitions() -> Value {
    json!([
        {
            "name": "jobshift_status",
            "description": "Show live JobShift governor mode, memory/PSI pressure, lane utilization, and contextual scheduling hints.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "jobshift_list",
            "description": "List tasks in JobShift (defaults to active + recent failed tasks).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "group": { "type": "string", "description": "Optional group filter: cpu, gpu, prio, default" },
                    "state": { "type": "string", "enum": ["active", "running", "queued", "paused", "stashed", "failed", "all"] },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
                }
            }
        },
        {
            "name": "jobshift_submit",
            "description": "Queue a deduplicated job through JobShift. Use priority=true for interactive work someone is waiting on (~<=1h); default is background.",
            "inputSchema": {
                "type": "object",
                "required": ["group", "label", "command"],
                "properties": {
                    "group": { "type": "string", "description": "Resource group: gpu, cpu, prio, or default" },
                    "label": { "type": "string", "description": "Stable deduplication label (deduplicates active tasks only; finished/failed labels can be reused)" },
                    "command": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "priority": { "type": "boolean", "description": "Route to dedicated priority fast lane" },
                    "order": { "type": "integer", "description": "Waiting-queue order within group" },
                    "vram": { "type": "string", "description": "VRAM budget e.g. 6G, 11G" },
                    "gpu": { "type": "string", "description": "GPU selector: auto or index (0, 1)" },
                    "container": { "type": "string", "description": "Managed Docker container name" },
                    "after": { "type": "array", "items": { "type": "integer" } }
                }
            }
        },
        {
            "name": "jobshift_log",
            "description": "Fetch stdout/stderr logs for a JobShift task ID.",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": {
                    "id": { "type": "integer" },
                    "lines": { "type": "integer", "minimum": 1 }
                }
            }
        },
        {
            "name": "jobshift_cancel",
            "description": "Kill one or more running or queued tasks by ID.",
            "inputSchema": {
                "type": "object",
                "required": ["ids"],
                "properties": {
                    "ids": { "type": "array", "items": { "type": "integer" }, "minItems": 1 }
                }
            }
        },
        {
            "name": "jobshift_retry",
            "description": "Restart one or more failed or killed tasks in place.",
            "inputSchema": {
                "type": "object",
                "required": ["ids"],
                "properties": {
                    "ids": { "type": "array", "items": { "type": "integer" }, "minItems": 1 }
                }
            }
        },
        {
            "name": "jobshift_mode",
            "description": "Set or clear a temporary governor mode override (low, full, or auto).",
            "inputSchema": {
                "type": "object",
                "required": ["mode"],
                "properties": {
                    "mode": { "type": "string", "enum": ["low", "full", "auto"] },
                    "duration": { "type": "string", "description": "Duration e.g. 30m, 4h, 1d" }
                }
            }
        }
    ])
}

fn dispatch_tool<B: QueueBackend>(
    cfg: &Config,
    paths: &StatePaths,
    backend: &B,
    name: &str,
    args: &Value,
) -> std::result::Result<Value, String> {
    match name {
        "jobshift_status" => {
            let status = build_status(cfg, paths, backend, now_secs());
            serde_json::to_value(status).map_err(|e| e.to_string())
        }
        "jobshift_list" => {
            let snap = backend.snapshot().map_err(|e| e.to_string())?;
            let group = args.get("group").and_then(Value::as_str);
            let state = match args.get("state").and_then(Value::as_str) {
                Some("running") => ListStateArg::Running,
                Some("queued") => ListStateArg::Queued,
                Some("paused") => ListStateArg::Paused,
                Some("stashed") => ListStateArg::Stashed,
                Some("failed") => ListStateArg::Failed,
                Some("all") => ListStateArg::All,
                _ => ListStateArg::Active,
            };
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(50);
            let rows = filter_tasks(&snap, group, state, limit);
            serde_json::to_value(rows).map_err(|e| e.to_string())
        }
        "jobshift_submit" => {
            let group = args
                .get("group")
                .and_then(Value::as_str)
                .ok_or("missing required argument: group")?
                .to_string();
            let label = args
                .get("label")
                .and_then(Value::as_str)
                .ok_or("missing required argument: label")?
                .to_string();
            let command: Vec<String> = args
                .get("command")
                .and_then(Value::as_array)
                .ok_or("missing required array argument: command")?
                .iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect();
            if command.is_empty() {
                return Err("command array must not be empty".into());
            }
            let submit = SubmitArgs {
                priority: args
                    .get("priority")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                class: None,
                order: args.get("order").and_then(Value::as_i64).map(|n| n as i32),
                after: args
                    .get("after")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_u64().map(|n| n as usize))
                            .collect()
                    })
                    .unwrap_or_default(),
                vram: args
                    .get("vram")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                gpu: args
                    .get("gpu")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                container: args
                    .get("container")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                wait: false,
                follow: false,
                tail: None,
                group,
                label: label.clone(),
                command,
            };
            let req = plan_submission(cfg, &submit).map_err(|e| e.to_string())?;
            let snap = backend.snapshot().map_err(|e| e.to_string())?;
            if let Some(existing) = snap.tasks.iter().find(|t| {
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
                return Ok(json!({
                    "id": existing.id,
                    "label": req.label,
                    "deduplicated": true
                }));
            }
            let id = backend.add_task(&req).map_err(|e| e.to_string())?;
            Ok(json!({
                "id": id,
                "group": req.group,
                "label": req.label,
                "deduplicated": false
            }))
        }
        "jobshift_log" => {
            let id = args
                .get("id")
                .and_then(Value::as_u64)
                .ok_or("missing required argument: id")? as usize;
            let lines = args
                .get("lines")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let text = backend.task_log(id, lines, false).map_err(|e| e.to_string())?;
            Ok(json!({ "id": id, "log": text }))
        }
        "jobshift_cancel" => {
            let ids = parse_id_array(args)?;
            backend.kill_tasks(&ids).map_err(|e| e.to_string())?;
            Ok(json!({ "cancelled": ids }))
        }
        "jobshift_retry" => {
            let ids = parse_id_array(args)?;
            backend
                .restart_in_place(&ids, false)
                .map_err(|e| e.to_string())?;
            Ok(json!({ "restarted": ids }))
        }
        "jobshift_mode" => {
            let mode = args
                .get("mode")
                .and_then(Value::as_str)
                .ok_or("missing required argument: mode")?;
            match mode {
                "auto" => clear_mode_override(paths).map_err(|e| e.to_string())?,
                "low" | "full" => {
                    let dur_s = args
                        .get("duration")
                        .and_then(Value::as_str)
                        .unwrap_or(&cfg.override_default);
                    let secs = parse_duration_secs(dur_s).map_err(|e| e.to_string())?;
                    set_mode_override(paths, mode, now_secs() + secs).map_err(|e| e.to_string())?;
                }
                other => return Err(format!("invalid mode '{other}' (expected low, full, auto)")),
            }
            let status = build_status(cfg, paths, backend, now_secs());
            serde_json::to_value(status).map_err(|e| e.to_string())
        }
        other => Err(format!("unknown tool: {other}")),
    }
}

fn parse_id_array(args: &Value) -> std::result::Result<Vec<usize>, String> {
    let ids: Vec<usize> = args
        .get("ids")
        .and_then(Value::as_array)
        .ok_or("missing required array argument: ids")?
        .iter()
        .filter_map(|v| v.as_u64().map(|n| n as usize))
        .collect();
    if ids.is_empty() {
        return Err("ids must contain at least one task id".into());
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{AddTaskRequest, QueueSnapshot};
    use std::io::Cursor;

    struct DummyBackend;
    impl QueueBackend for DummyBackend {
        fn snapshot(&self) -> Result<QueueSnapshot> {
            Ok(QueueSnapshot::default())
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
        fn kill_tasks_with_signal(&self, _ids: &[usize], _signal: Option<&str>) -> Result<()> {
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
        fn task_log(&self, id: usize, _lines: Option<usize>, _full: bool) -> Result<String> {
            Ok(format!("hello from {id}"))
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
            &DummyBackend,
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
        assert_eq!(lines[1]["result"]["tools"].as_array().unwrap().len(), 7);
        assert_eq!(lines[2]["result"]["isError"], false);
        assert!(
            lines[2]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("\"id\": 99")
        );
        Ok(())
    }
}
