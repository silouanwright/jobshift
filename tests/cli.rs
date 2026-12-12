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
        .stdout(predicate::str::contains("Never bypass jobshift"));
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
