use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub interval_seconds: u64,
    pub active_within_seconds: u64,
    pub settle_seconds: u64,
    pub override_default: String,
    pub backend_timeout_seconds: u64,
    pub unresponsive_ticks: u32,
    pub groups: GroupsConfig,
    pub slices: SlicesConfig,
    pub slots: SlotsConfig,
    pub memory_high: MemoryHighConfig,
    pub prio_cpu_weight: PrioCpuWeightConfig,
    pub memory: MemoryScalingConfig,
    pub evict: EvictConfig,
    pub idle: IdleConfig,
    pub gpu: GpuConfig,
    pub game: GameConfig,
    pub thermal: ThermalConfig,
    pub power: PowerConfig,
    pub status_hook: StatusHookConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            interval_seconds: 5,
            active_within_seconds: 300,
            settle_seconds: 30,
            override_default: "4h".to_string(),
            backend_timeout_seconds: 10,
            unresponsive_ticks: 2,
            groups: GroupsConfig::default(),
            slices: SlicesConfig::default(),
            slots: SlotsConfig::default(),
            memory_high: MemoryHighConfig::default(),
            prio_cpu_weight: PrioCpuWeightConfig::default(),
            memory: MemoryScalingConfig::default(),
            evict: EvictConfig::default(),
            idle: IdleConfig::default(),
            gpu: GpuConfig::default(),
            game: GameConfig::default(),
            thermal: ThermalConfig::default(),
            power: PowerConfig::default(),
            status_hook: StatusHookConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GroupsConfig {
    pub background: String,
    pub gpu: String,
    pub default: String,
    pub priority: Vec<String>,
    pub priority_level: i32,
    pub default_slots: usize,
    pub priority_slots: usize,
    pub gpu_slots: usize,
}

impl Default for GroupsConfig {
    fn default() -> Self {
        Self {
            background: "cpu".to_string(),
            gpu: "gpu".to_string(),
            default: "default".to_string(),
            priority: vec!["prio".to_string()],
            priority_level: 10,
            default_slots: 2,
            priority_slots: 3,
            gpu_slots: 1,
        }
    }
}

impl GroupsConfig {
    pub fn primary_priority_group(&self) -> &str {
        self.priority.first().map(String::as_str).unwrap_or("prio")
    }

    pub fn is_priority_group(&self, group: &str) -> bool {
        self.priority.iter().any(|g| g == group)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SlicesConfig {
    pub batch: String,
    pub priority: String,
    pub serve: String,
    pub batch_memory_max: String,
    pub batch_memory_swap_max: String,
    pub priority_memory_high: String,
    pub serve_memory_high: String,
}

impl Default for SlicesConfig {
    fn default() -> Self {
        Self {
            batch: "batch.slice".to_string(),
            priority: "prio.slice".to_string(),
            serve: "serve.slice".to_string(),
            batch_memory_max: "20G".to_string(),
            batch_memory_swap_max: "14G".to_string(),
            priority_memory_high: "16G".to_string(),
            serve_memory_high: "8G".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SlotsConfig {
    pub priority: usize,
    pub active: usize,
    pub idle: usize,
    pub idle_max: usize,
}

impl Default for SlotsConfig {
    fn default() -> Self {
        Self {
            priority: 2,
            active: 4,
            idle: 8,
            idle_max: 12,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct MemoryHighConfig {
    pub priority: String,
    pub active: String,
    pub idle: String,
}

impl Default for MemoryHighConfig {
    fn default() -> Self {
        Self {
            priority: "8G".to_string(),
            active: "10G".to_string(),
            idle: "18G".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PrioCpuWeightConfig {
    pub game: u32,
    pub normal: u32,
}

impl Default for PrioCpuWeightConfig {
    fn default() -> Self {
        Self {
            game: 20,
            normal: 100,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemoryScalingConfig {
    pub shrink_below_available_gb: f64,
    pub grow_above_available_gb: f64,
    pub shrink_above_pressure: f64,
    pub adjust_every_seconds: u64,
}

impl Default for MemoryScalingConfig {
    fn default() -> Self {
        Self {
            shrink_below_available_gb: 3.0,
            grow_above_available_gb: 8.0,
            shrink_above_pressure: 40.0,
            adjust_every_seconds: 60,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct EvictConfig {
    pub below_available_gb: f64,
    pub priority_below_available_gb: f64,
    pub above_pressure: f64,
    pub every_seconds: u64,
}

impl Default for EvictConfig {
    fn default() -> Self {
        Self {
            below_available_gb: 2.0,
            priority_below_available_gb: 6.0,
            above_pressure: 25.0,
            every_seconds: 20,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum IdleProviderKind {
    Auto,
    Signal,
    Dbus,
    Hyprland,
    Headless,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct IdleConfig {
    pub provider: IdleProviderKind,
}

impl Default for IdleConfig {
    fn default() -> Self {
        Self {
            provider: IdleProviderKind::Auto,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GpuProviderKind {
    Auto,
    Amd,
    Nvidia,
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GpuConfig {
    pub provider: GpuProviderKind,
    pub desktop_reserve: String,
    pub sysfs_device: Option<PathBuf>,
    pub use_dmem_cgroup: bool,
}

impl Default for GpuConfig {
    fn default() -> Self {
        Self {
            provider: GpuProviderKind::Auto,
            desktop_reserve: "1536M".to_string(),
            sysfs_device: None,
            use_dmem_cgroup: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ThermalConfig {
    pub enabled: bool,
    pub throttle_above_c: f64,
    pub resume_below_c: f64,
}

impl Default for ThermalConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            throttle_above_c: 88.0,
            resume_below_c: 80.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PowerConfig {
    pub throttle_on_battery: bool,
    pub battery_slots: usize,
}

impl Default for PowerConfig {
    fn default() -> Self {
        Self {
            throttle_on_battery: true,
            battery_slots: 1,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GameGroupAction {
    Requeue,
    Stop,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GamePreset {
    Gamemode,
    Steam,
    Gamescope,
    Umu,
    Emulators,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GameConfig {
    pub enabled: bool,
    pub use_gamemode_dbus: bool,
    pub presets: Vec<GamePreset>,
    pub resume_after_seconds: u64,
    pub notify: bool,
    pub games: Vec<String>,
    pub ignore_games: Vec<String>,
    pub jobs: Vec<String>,
    pub containers: Vec<String>,
    pub stop_containers: Vec<String>,
    pub stop_services: Vec<String>,
    pub pueue_groups: BTreeMap<String, GameGroupAction>,
}

impl Default for GameConfig {
    fn default() -> Self {
        let mut pueue_groups = BTreeMap::new();
        pueue_groups.insert("gpu".to_string(), GameGroupAction::Requeue);
        pueue_groups.insert("cpu".to_string(), GameGroupAction::Requeue);
        Self {
            enabled: true,
            use_gamemode_dbus: true,
            presets: vec![
                GamePreset::Gamemode,
                GamePreset::Steam,
                GamePreset::Gamescope,
                GamePreset::Umu,
            ],
            resume_after_seconds: 30,
            notify: true,
            games: Vec::new(),
            ignore_games: vec![
                r"Battle\.net".to_string(),
                r"EpicGamesLauncher\.exe".to_string(),
                r"EADesktop\.exe".to_string(),
                r"UbisoftConnect\.exe".to_string(),
            ],
            jobs: Vec::new(),
            containers: Vec::new(),
            stop_containers: Vec::new(),
            stop_services: Vec::new(),
            pueue_groups,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum StatusExportFormat {
    #[default]
    Standard,
    Homepage,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct StatusHookConfig {
    pub interval_seconds: u64,
    pub format: StatusExportFormat,
    pub export_json_path: Option<PathBuf>,
    pub export_html_path: Option<PathBuf>,
    pub html_refresh_seconds: u64,
    pub html_title: Option<String>,
    pub command: Option<String>,
}

impl Default for StatusHookConfig {
    fn default() -> Self {
        Self {
            interval_seconds: 60,
            format: StatusExportFormat::Standard,
            export_json_path: None,
            export_html_path: None,
            html_refresh_seconds: 30,
            html_title: None,
            command: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StatePaths {
    pub root: PathBuf,
}

impl StatePaths {
    pub fn from_env() -> Self {
        if let Ok(dir) = std::env::var("JOBSHIFT_STATE_DIR") {
            return Self {
                root: PathBuf::from(dir),
            };
        }
        let base = std::env::var("XDG_STATE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home_dir().join(".local/state"));
        Self {
            root: base.join("jobshift"),
        }
    }

    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn governor_state(&self) -> PathBuf {
        self.root.join("governor.json")
    }

    pub fn status(&self) -> PathBuf {
        self.root.join("status.json")
    }

    pub fn override_file(&self) -> PathBuf {
        self.root.join("override.json")
    }

    pub fn input_signal(&self) -> PathBuf {
        self.root.join("input.json")
    }

    pub fn game_hold(&self) -> PathBuf {
        self.root.join("game-hold.json")
    }

    pub fn game_lock(&self) -> PathBuf {
        self.root.join("game-hold.lock")
    }

    pub fn servers(&self) -> PathBuf {
        self.root.join("servers.json")
    }

    pub fn boot_state(&self) -> PathBuf {
        self.root.join("boot.json")
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/"))
}

pub fn default_config_path() -> PathBuf {
    if let Ok(path) = std::env::var("JOBSHIFT_CONFIG") {
        return PathBuf::from(path);
    }
    let base = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home_dir().join(".config"));
    base.join("jobshift/config.toml")
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path).map_err(|source| Error::ReadFile {
            path: path.to_path_buf(),
            source,
        })?;
        toml::from_str(&raw).map_err(|source| Error::ParseConfig {
            path: path.to_path_buf(),
            source,
        })
    }

    pub fn render_default_toml() -> &'static str {
        include_str!("../examples/config.toml")
    }
}

pub fn write_text_atomic(path: &Path, body: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| Error::WriteFile {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, body).map_err(|source| Error::WriteFile {
        path: tmp.clone(),
        source,
    })?;
    fs::rename(&tmp, path).map_err(|source| Error::WriteFile {
        path: path.to_path_buf(),
        source,
    })
}

pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let body = serde_json::to_string_pretty(value)?;
    write_text_atomic(path, &body)
}

pub fn read_json_or_default<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn parse_duration_secs(input: &str) -> Result<u64> {
    let trimmed = input.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err(Error::InvalidDuration {
            input: input.to_string(),
        });
    }
    let (num_part, mult) = match trimmed.as_bytes().last().copied() {
        Some(b's') => (&trimmed[..trimmed.len() - 1], 1_u64),
        Some(b'm') => (&trimmed[..trimmed.len() - 1], 60_u64),
        Some(b'h') => (&trimmed[..trimmed.len() - 1], 3600_u64),
        Some(b'd') => (&trimmed[..trimmed.len() - 1], 86400_u64),
        Some(c) if c.is_ascii_digit() => (trimmed.as_str(), 60_u64),
        _ => {
            return Err(Error::InvalidDuration {
                input: input.to_string(),
            });
        }
    };
    let n: u64 = num_part.parse().map_err(|_| Error::InvalidDuration {
        input: input.to_string(),
    })?;
    n.checked_mul(mult).ok_or_else(|| Error::InvalidDuration {
        input: input.to_string(),
    })
}

pub fn parse_size_bytes(input: &str) -> Result<u64> {
    let trimmed = input.trim().to_ascii_uppercase();
    if trimmed.is_empty() {
        return Err(Error::InvalidSize {
            input: input.to_string(),
        });
    }
    let trimmed = trimmed.strip_suffix('B').unwrap_or(&trimmed);
    let trimmed = trimmed.strip_suffix('I').unwrap_or(trimmed);
    let (num_part, mult) = match trimmed.as_bytes().last().copied() {
        Some(b'K') => (&trimmed[..trimmed.len() - 1], 1024_f64),
        Some(b'M') => (&trimmed[..trimmed.len() - 1], 1024_f64 * 1024.0),
        Some(b'G') => (&trimmed[..trimmed.len() - 1], 1024_f64 * 1024.0 * 1024.0),
        Some(b'T') => (
            &trimmed[..trimmed.len() - 1],
            1024_f64 * 1024.0 * 1024.0 * 1024.0,
        ),
        Some(c) if c.is_ascii_digit() => (trimmed, 1.0_f64),
        _ => {
            return Err(Error::InvalidSize {
                input: input.to_string(),
            });
        }
    };
    let n: f64 = num_part.trim().parse().map_err(|_| Error::InvalidSize {
        input: input.to_string(),
    })?;
    if !n.is_finite() || n < 0.0 {
        return Err(Error::InvalidSize {
            input: input.to_string(),
        });
    }
    Ok((n * mult).round() as u64)
}

pub fn size_to_gb(input: &str) -> f64 {
    parse_size_bytes(input)
        .map(|b| b as f64 / (1024_f64 * 1024.0 * 1024.0))
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_durations() -> Result<()> {
        assert_eq!(parse_duration_secs("30s")?, 30);
        assert_eq!(parse_duration_secs("30m")?, 1800);
        assert_eq!(parse_duration_secs("4h")?, 14400);
        assert_eq!(parse_duration_secs("1d")?, 86400);
        assert_eq!(parse_duration_secs("15")?, 900);
        assert!(parse_duration_secs("abc").is_err());
        Ok(())
    }

    #[test]
    fn parses_byte_sizes() -> Result<()> {
        assert_eq!(parse_size_bytes("6G")?, 6 * 1024 * 1024 * 1024);
        assert_eq!(parse_size_bytes("1536M")?, 1536 * 1024 * 1024);
        assert_eq!(parse_size_bytes("1.5GiB")?, 1536 * 1024 * 1024);
        assert!((size_to_gb("18G") - 18.0).abs() < 1e-6);
        assert!(parse_size_bytes("bogus").is_err());
        Ok(())
    }

    #[test]
    fn parses_example_config_cleanly() -> Result<()> {
        let parsed: Config = toml::from_str(Config::render_default_toml()).unwrap();
        assert_eq!(parsed.slots.priority, 2);
        assert_eq!(parsed.slots.idle_max, 12);
        assert_eq!(parsed.groups.primary_priority_group(), "prio");
        Ok(())
    }
}
