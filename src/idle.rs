use crate::config::{IdleProviderKind, StatePaths, read_json_or_default, write_json_atomic};
use crate::error::Result;
use crate::system::LinuxSystem;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdleObservation {
    pub active: bool,
    pub source: String,
    pub idle_seconds: u64,
}

pub trait IdleProvider {
    fn observe(&mut self, active_within_seconds: u64, now_secs: u64) -> IdleObservation;
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InputSignalFile {
    pub state: String,
    pub at: u64,
}

pub fn record_input_signal(paths: &StatePaths, state: &str, now_secs: u64) -> Result<()> {
    write_json_atomic(
        &paths.input_signal(),
        &InputSignalFile {
            state: state.to_string(),
            at: now_secs,
        },
    )
}

#[derive(Debug)]
pub struct LinuxIdleProvider {
    kind: IdleProviderKind,
    paths: StatePaths,
    last_seen: u64,
    hypr_fingerprint: Option<(String, Option<String>)>,
}

impl LinuxIdleProvider {
    pub fn new(kind: IdleProviderKind, paths: StatePaths, now_secs: u64) -> Self {
        Self {
            kind,
            paths,
            // Assume active after startup until proven idle.
            last_seen: now_secs,
            hypr_fingerprint: None,
        }
    }

    fn try_signal_daemon(&mut self, now_secs: u64) -> Option<IdleObservation> {
        let daemon_running = ["hypridle", "swayidle"].iter().any(|name| {
            Command::new("pgrep")
                .args(["-x", name])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        });
        if !daemon_running {
            return None;
        }
        let sig: InputSignalFile = read_json_or_default(&self.paths.input_signal());
        match sig.state.as_str() {
            "active" => {
                self.last_seen = now_secs;
                Some(IdleObservation {
                    active: true,
                    source: "idle daemon".to_string(),
                    idle_seconds: 0,
                })
            }
            "idle" => {
                let idle_secs = now_secs.saturating_sub(sig.at);
                Some(IdleObservation {
                    active: false,
                    source: "idle daemon".to_string(),
                    idle_seconds: idle_secs,
                })
            }
            _ => None,
        }
    }

    fn try_dbus_idle(&mut self, active_within: u64, now_secs: u64) -> Option<IdleObservation> {
        // Query standard freedesktop ScreenSaver (KDE/XFCE/etc.) then GNOME Mutter IdleMonitor.
        let candidates = [
            (
                "org.freedesktop.ScreenSaver",
                "/org/freedesktop/ScreenSaver",
                "org.freedesktop.ScreenSaver",
                "GetSessionIdleTime",
                true,
            ),
            (
                "org.gnome.Mutter.IdleMonitor",
                "/org/gnome/Mutter/IdleMonitor/Core",
                "org.gnome.Mutter.IdleMonitor",
                "GetIdletime",
                true,
            ),
        ];
        for (dest, path, iface, method, is_millis) in candidates {
            let out = Command::new("busctl")
                .args(["--user", "call", dest, path, iface, method])
                .envs(LinuxSystem::user_env())
                .output()
                .ok()?;
            if !out.status.success() {
                continue;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            if let Some(raw) = parse_busctl_u64(&stdout) {
                let idle_secs = if is_millis { raw / 1000 } else { raw };
                let active = idle_secs < active_within;
                if active {
                    self.last_seen = now_secs.saturating_sub(idle_secs);
                }
                return Some(IdleObservation {
                    active,
                    source: "dbus".to_string(),
                    idle_seconds: idle_secs,
                });
            }
        }
        None
    }

    fn try_hyprland(&mut self, active_within: u64, now_secs: u64) -> Option<IdleObservation> {
        let cursor = hyprctl(&["cursorpos"])?;
        let window_raw = hyprctl(&["-j", "activewindow"]).unwrap_or_default();
        let focus = serde_json::from_str::<Value>(&window_raw).ok().map(|v| {
            let addr = v.get("address").and_then(Value::as_str).unwrap_or("");
            let ws = v
                .get("workspace")
                .and_then(|w| w.get("id"))
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            format!("{addr}:{ws}")
        });
        let fp = (cursor, focus);
        if self
            .hypr_fingerprint
            .as_ref()
            .is_some_and(|prev| prev != &fp)
        {
            self.last_seen = now_secs;
        }
        self.hypr_fingerprint = Some(fp);
        let idle_seconds = now_secs.saturating_sub(self.last_seen);
        Some(IdleObservation {
            active: idle_seconds < active_within,
            source: "hyprland".to_string(),
            idle_seconds,
        })
    }
}

impl IdleProvider for LinuxIdleProvider {
    fn observe(&mut self, active_within_seconds: u64, now_secs: u64) -> IdleObservation {
        match self.kind {
            IdleProviderKind::Headless => IdleObservation {
                active: false,
                source: "headless".to_string(),
                idle_seconds: now_secs.saturating_sub(self.last_seen),
            },
            IdleProviderKind::Signal => {
                self.try_signal_daemon(now_secs).unwrap_or(IdleObservation {
                    active: false,
                    source: "signal (no daemon)".to_string(),
                    idle_seconds: now_secs.saturating_sub(self.last_seen),
                })
            }
            IdleProviderKind::Dbus => self
                .try_dbus_idle(active_within_seconds, now_secs)
                .unwrap_or(IdleObservation {
                    active: false,
                    source: "dbus (unavailable)".to_string(),
                    idle_seconds: now_secs.saturating_sub(self.last_seen),
                }),
            IdleProviderKind::Hyprland => self
                .try_hyprland(active_within_seconds, now_secs)
                .unwrap_or(IdleObservation {
                    active: false,
                    source: "none (no compositor)".to_string(),
                    idle_seconds: now_secs.saturating_sub(self.last_seen),
                }),
            IdleProviderKind::Auto => self
                .try_signal_daemon(now_secs)
                .or_else(|| self.try_hyprland(active_within_seconds, now_secs))
                .or_else(|| self.try_dbus_idle(active_within_seconds, now_secs))
                .unwrap_or(IdleObservation {
                    active: false,
                    source: "none (no compositor)".to_string(),
                    idle_seconds: now_secs.saturating_sub(self.last_seen),
                }),
        }
    }
}

fn hyprctl(args: &[&str]) -> Option<String> {
    let mut env = LinuxSystem::user_env();
    if std::env::var("HYPRLAND_INSTANCE_SIGNATURE").is_err() {
        let hypr_dir = LinuxSystem::runtime_dir().join("hypr");
        let mut entries: Vec<(PathBuf, std::time::SystemTime)> = fs::read_dir(hypr_dir)
            .ok()?
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let mtime = e.metadata().ok()?.modified().ok()?;
                Some((e.path(), mtime))
            })
            .collect();
        entries.sort_by_key(|(_, mtime)| *mtime);
        let latest = entries
            .last()?
            .0
            .file_name()?
            .to_string_lossy()
            .into_owned();
        env.insert("HYPRLAND_INSTANCE_SIGNATURE".to_string(), latest);
    }
    let out = Command::new("hyprctl")
        .args(args)
        .envs(&env)
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

pub fn parse_busctl_u64(output: &str) -> Option<u64> {
    output.split_whitespace().last()?.parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_busctl_numeric_reply() {
        assert_eq!(parse_busctl_u64("u 12500\n"), Some(12500));
        assert_eq!(parse_busctl_u64("t 450000\n"), Some(450000));
        assert_eq!(parse_busctl_u64("invalid"), None);
    }

    #[test]
    fn headless_provider_always_reports_idle() {
        let dir = tempfile::tempdir().unwrap();
        let mut prov = LinuxIdleProvider::new(
            IdleProviderKind::Headless,
            StatePaths::new(dir.path().to_path_buf()),
            100,
        );
        let obs = prov.observe(300, 110);
        assert!(!obs.active);
        assert_eq!(obs.source, "headless");
    }
}
