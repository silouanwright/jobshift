use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::tempdir;

#[test]
fn submit_help_contains_lane_decision_table() -> Result<(), Box<dyn std::error::Error>> {
    let mut cmd = Command::cargo_bin("jobshift")?;
    cmd.args(["submit", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("LANE DECISION TABLE"))
        .stdout(predicate::str::contains("--priority"))
        .stdout(predicate::str::contains("Never bypass jobshift"))
        .stdout(predicate::str::contains("deduplicate only active"));
    Ok(())
}

#[test]
fn config_init_writes_valid_toml_and_guards_overwrite() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let cfg_path = dir.path().join("config.toml");

    Command::cargo_bin("jobshift")?
        .args(["--config", cfg_path.to_str().unwrap(), "config", "init"])
        .assert()
        .success();

    assert!(cfg_path.exists());

    Command::cargo_bin("jobshift")?
        .args(["--config", cfg_path.to_str().unwrap(), "config", "init"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("already exists"));

    Command::cargo_bin("jobshift")?
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "config",
            "init",
            "--force",
        ])
        .assert()
        .success();
    Ok(())
}

#[test]
fn service_render_outputs_slices_and_pueue_snippet() -> Result<(), Box<dyn std::error::Error>> {
    Command::cargo_bin("jobshift")?
        .args(["service", "render"])
        .assert()
        .success()
        .stdout(predicate::str::contains("systemd/user/batch.slice"))
        .stdout(predicate::str::contains("systemd/user/prio.slice"))
        .stdout(predicate::str::contains("systemd/user/serve.slice"))
        .stdout(predicate::str::contains("MemoryMin=64M"))
        .stdout(predicate::str::contains("jobshiftd.service"))
        .stdout(predicate::str::contains("shell_command:"));
    Ok(())
}

#[test]
fn status_json_succeeds_without_running_daemon() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, "backend_timeout_seconds = 1\n")?;
    let output = Command::cargo_bin("jobshift")?
        .env("JOBSHIFT_STATE_DIR", dir.path())
        .args(["--config", cfg_path.to_str().unwrap(), "status", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let parsed: serde_json::Value = serde_json::from_slice(&output)?;
    assert!(parsed.get("hints").is_some());
    Ok(())
}

#[test]
fn service_install_and_uninstall_respects_xdg_config_home() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempdir()?;
    Command::cargo_bin("jobshift")?
        .env("XDG_CONFIG_HOME", dir.path())
        .args([
            "service",
            "install",
            "--binary",
            "/usr/local/bin/jobshift",
            "--no-reload",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("jobshiftd.service"));

    assert!(dir.path().join("systemd/user/jobshiftd.service").exists());
    assert!(dir.path().join("systemd/user/batch.slice").exists());

    Command::cargo_bin("jobshift")?
        .env("XDG_CONFIG_HOME", dir.path())
        .args(["service", "uninstall", "--no-reload"])
        .assert()
        .success();

    assert!(!dir.path().join("systemd/user/jobshiftd.service").exists());
    Ok(())
}

#[test]
fn game_status_json_outputs_structured_state() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let output = Command::cargo_bin("jobshift")?
        .env("JOBSHIFT_STATE_DIR", dir.path())
        .args(["game-status", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let parsed: serde_json::Value = serde_json::from_slice(&output)?;
    assert!(parsed.get("paused").is_some());
    assert!(parsed.get("matching_jobs").is_some());
    Ok(())
}

#[test]
fn spec_command_outputs_valid_usage_kdl() -> Result<(), Box<dyn std::error::Error>> {
    Command::cargo_bin("jobshift")?
        .args(["spec"])
        .assert()
        .success()
        .stdout(predicate::str::contains("bin jobshift"))
        .stdout(predicate::str::contains("cmd submit"))
        .stdout(predicate::str::contains("cmd status"))
        .stdout(predicate::str::contains("effect=read"))
        .stdout(predicate::str::contains("effect=write"))
        .stdout(predicate::str::contains("effect=destructive"));
    Ok(())
}

#[test]
fn status_homepage_format_outputs_flat_widget_fields() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, "backend_timeout_seconds = 1\n")?;
    let output = Command::cargo_bin("jobshift")?
        .env("JOBSHIFT_STATE_DIR", dir.path())
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "status",
            "--format",
            "homepage",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let parsed: serde_json::Value = serde_json::from_slice(&output)?;
    for key in [
        "mode",
        "background",
        "priority",
        "gpu",
        "vram",
        "ram_available_gb",
        "game",
        "updated",
    ] {
        assert!(parsed.get(key).is_some(), "missing key {key}");
    }
    Ok(())
}

#[test]
fn completions_generate_for_bash_zsh_and_fish() -> Result<(), Box<dyn std::error::Error>> {
    for (shell, expected) in [
        ("bash", "jobshift"),
        ("zsh", "jobshift"),
        ("fish", "jobshift"),
    ] {
        Command::cargo_bin("jobshift")?
            .args(["completions", shell])
            .assert()
            .success()
            .stdout(predicate::str::contains(expected));
    }
    Ok(())
}

#[test]
fn doctor_json_emits_structured_checks() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, "backend_timeout_seconds = 1\n")?;
    let output = Command::cargo_bin("jobshift")?
        .env("JOBSHIFT_STATE_DIR", dir.path())
        .args(["--config", cfg_path.to_str().unwrap(), "doctor", "--json"])
        .output()?;
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert!(parsed.get("checks").and_then(|v| v.as_array()).is_some());
    Ok(())
}

#[test]
fn mcp_serve_responds_to_initialize_and_tools_list() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, "backend_timeout_seconds = 1\n")?;
    let input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n"
    );
    let output = Command::cargo_bin("jobshift")?
        .env("JOBSHIFT_STATE_DIR", dir.path())
        .args(["--config", cfg_path.to_str().unwrap(), "mcp", "serve"])
        .write_stdin(input)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8(output)?;
    assert!(stdout.contains("\"name\":\"jobshift\"") || stdout.contains("\"name\": \"jobshift\""));
    assert!(stdout.contains("jobshift_submit"));
    assert!(stdout.contains("jobshift_status"));
    assert!(stdout.contains("jobshift_wait"));
    assert!(stdout.contains("jobshift_clean"));

    let ro_output = Command::cargo_bin("jobshift")?
        .env("JOBSHIFT_STATE_DIR", dir.path())
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "mcp",
            "serve",
            "--read-only",
        ])
        .write_stdin("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let ro_stdout = String::from_utf8(ro_output)?;
    assert!(ro_stdout.contains("jobshift_show"));
    assert!(!ro_stdout.contains("jobshift_submit"));
    assert!(!ro_stdout.contains("jobshift_cancel"));
    Ok(())
}

#[test]
fn status_html_format_outputs_self_contained_page() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, "backend_timeout_seconds = 1\n")?;
    let output = Command::cargo_bin("jobshift")?
        .env("JOBSHIFT_STATE_DIR", dir.path())
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "status",
            "--format",
            "html",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let html = String::from_utf8(output)?;
    assert!(html.contains("<!DOCTYPE html>"));
    assert!(html.contains("color-scheme"));
    assert!(html.contains("Lane capacity"));
    assert!(html.contains("Running Now"));
    assert!(!html.contains("<script"));
    Ok(())
}

#[test]
fn serve_help_and_list_json_work_without_running_servers() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempdir()?;
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, "backend_timeout_seconds = 1\n")?;

    Command::cargo_bin("jobshift")?
        .args(["serve", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("start"))
        .stdout(predicate::str::contains("list"))
        .stdout(predicate::str::contains("stop"))
        .stdout(predicate::str::contains("logs"));

    let output = Command::cargo_bin("jobshift")?
        .env("JOBSHIFT_STATE_DIR", dir.path())
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "serve",
            "list",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let parsed: serde_json::Value = serde_json::from_slice(&output)?;
    assert!(parsed.is_array());
    Ok(())
}

#[test]
fn broken_pipe_exits_cleanly_without_panic_or_error() -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Read;
    use std::process::{Command as StdCommand, Stdio};

    let bin = assert_cmd::cargo::cargo_bin("jobshift");
    for args in [&["service", "render"][..], &["spec"][..]] {
        let mut child = StdCommand::new(&bin)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        if let Some(mut stdout) = child.stdout.take() {
            let mut one = [0u8; 1];
            let _ = stdout.read(&mut one);
            drop(stdout);
        }

        let output = child.wait_with_output()?;
        assert!(
            output.status.success(),
            "args {:?} exited with {:?}; stderr={}",
            args,
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stderr.is_empty(),
            "args {:?} printed unexpected stderr: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

#[test]
fn new_cli_commands_flags_and_logs_alias_are_available() -> Result<(), Box<dyn std::error::Error>> {
    for (args, needle) in [
        (&["wait", "--help"][..], "--tail"),
        (&["show", "--help"][..], "--json"),
        (&["clean", "--help"][..], "--successful-only"),
        (&["log", "--help"][..], "--full"),
        (&["logs", "--help"][..], "--full"),
        (&["cancel", "--help"][..], "--signal"),
        (&["list", "--help"][..], "--all"),
        (&["submit", "--help"][..], "--wait"),
    ] {
        Command::cargo_bin("jobshift")?
            .args(args)
            .assert()
            .success()
            .stdout(predicate::str::contains(needle));
    }
    Ok(())
}
