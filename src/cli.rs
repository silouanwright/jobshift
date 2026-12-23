use crate::backend::{
    AddTaskRequest, GroupStatus, PueueCliBackend, QueueBackend, QueueSnapshot, Task, TaskResult,
    TaskState, shell_join,
};
use crate::config::{
    Config, StatePaths, StatusExportFormat, default_config_path, parse_duration_secs,
    parse_size_bytes,
};
use crate::doctor::{format_doctor_report, run_doctor};
use crate::error::{Error, Result};
use crate::game::{self, LinuxGameDetector};
use crate::governor::{
    Governor, StatusReport, active_override, clear_mode_override, recover_after_boot,
    set_mode_override,
};
use crate::gpu::{self, GpuProvider, LinuxGpuProvider};
use crate::idle::{LinuxIdleProvider, record_input_signal};
use crate::service::{
    install_services, render_pueue_shell_snippet, render_systemd_units, uninstall_services,
};
use crate::system::{LinuxSystem, SystemInterface};
use chrono::{DateTime, Local, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use usage_rs::{Args, Cli as UsageCli, Subcommands, ValueEnum};

const SUBMIT_AFTER_HELP: &str = "\
LANE DECISION TABLE (choose before submitting):
  Bulk backfill nobody is waiting on (OCR batches, training, long narration)
    -> default background class (runs in batch.slice at idle CPU weight, scales 2..12)
  Interactive work a user or agent is waiting on (~<= 1 hour: builds, tests, single-book OCR)
    -> --priority (dedicated prio lane with its own slots; immediately throttles background)
  Multi-hour higher-importance background work
    -> background class with --order N (orders waiting queue without starving background slots)

RULES:
  - Never bypass jobshift just because the background queue is long: use --priority when waiting.
  - Pick GROUP by scarcest resource: anything touching the GPU goes in 'gpu', even if mostly CPU.
  - Labels deduplicate only active (queued/running/paused/stashed) tasks; after a task finishes or fails, reuse the same label.
  - Background and GPU jobs must resume cleanly from disk (games, memory pressure, or priority GPU jobs may kill and requeue them).

EXAMPLES:
  jobshift submit cpu ocr-PG002 -- env OMP_NUM_THREADS=3 ./gap_ocr.sh PG002
  jobshift submit --priority cpu run-tests -- cargo test
  jobshift submit gpu tts-book --vram 11G --container tts-bakeoff -- ./record.sh";

/// Desktop-aware Linux job orchestrator over pueue and systemd user slices.
///
/// Runs heavy background jobs at idle priority while protecting interactive desktop
/// responsiveness, priority fast-lane jobs, RAM/PSI headroom, GPU VRAM, and gaming sessions.
#[derive(Debug, UsageCli)]
#[usage(
    bin = "jobshift",
    version = env!("CARGO_PKG_VERSION"),
    arg_required_else_help
)]
pub struct Cli {
    /// Path to config.toml (defaults to ~/.config/jobshift/config.toml or $JOBSHIFT_CONFIG)
    #[usage(long, global, env = "JOBSHIFT_CONFIG")]
    pub config: Option<PathBuf>,

    #[usage(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Debug, Subcommands)]
pub enum Commands {
    /// Queue a job with deduplication, lane routing, and optional GPU VRAM budgeting
    Submit(SubmitArgs),

    /// List tasks cleanly (defaults to active + recent failed tasks, omitting historical Done noise)
    List(ListArgs),

    /// Show detailed metadata for a single task
    Show(ShowArgs),

    /// Wait until one or more tasks finish and propagate their exit status
    Wait(WaitArgs),

    /// Show or stream logs for a task
    #[usage(alias = "logs")]
    Log(LogArgs),

    /// Kill one or more running or queued tasks
    Cancel(CancelArgs),

    /// Restart failed or killed tasks in place
    Retry(RetryArgs),

    /// Remove finished tasks from queue history
    Clean(CleanArgs),

    /// Live-refreshing terminal view of governor mode, lanes, and active jobs
    Watch(WatchArgs),

    /// Show live governor mode, memory/PSI pressure, lane capacity, and hints
    Status(StatusArgs),

    /// Verify system prerequisites (pueued slice, cgroups v2, PSI, GPU, idle, jobshiftd)
    Doctor(DoctorArgs),

    /// Generate shell completions for bash, zsh, or fish
    Completions(CompletionsArgs),

    /// Temporarily override governor mode (low | full | auto)
    Mode(ModeArgs),

    /// Receive desktop idle/active signal from hypridle, swayidle, or a session hook
    Signal(SignalArgs),

    /// Set waiting-queue priority order for queued or stashed tasks
    Priority(PriorityArgs),

    /// Execute a command directly inside the target systemd slice and optional GPU/container gate
    Exec(ExecArgs),

    /// Start, inspect, or stop managed dev/preview servers in serve.slice with TTL auto-expiry
    Serve(ServeArgs),

    /// Check and start a managed container only if no game is running or holding it
    #[usage(name = "may-start")]
    MayStart(MayStartArgs),

    /// Inspect live game detection state and held groups/containers/services
    #[usage(name = "game-status")]
    GameStatus(GameStatusArgs),

    /// Run the unified governor + game-guard daemon loop (jobshiftd.service)
    #[usage(effect = "write")]
    Daemon,

    /// Release paused/evicted tasks and restore idle limits (called on daemon stop)
    #[usage(effect = "destructive")]
    Release,

    /// Requeue tasks killed by shutdown/reboot and resume auto-paused groups
    Recover(RecoverArgs),

    /// Manage systemd user units and pueue integration snippets
    Service(ServiceArgs),

    /// Manage JobShift configuration
    Config(ConfigArgs),

    /// Run a local stdio MCP server for AI agents (Claude Code, Codex, Antigravity)
    Mcp(McpArgs),

    /// Print the machine-readable KDL CLI specification (usage.kdl)
    #[usage(effect = "read")]
    Spec,
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum JobClass {
    Background,
    Priority,
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum OverrideModeArg {
    Low,
    Full,
    Auto,
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum SignalArg {
    Idle,
    Active,
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum StatusFormatArg {
    Text,
    Json,
    Homepage,
    Html,
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ListStateArg {
    Active,
    Running,
    Queued,
    Paused,
    Stashed,
    Failed,
    All,
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum ShellArg {
    Bash,
    Zsh,
    Fish,
}

/// List tasks cleanly (defaults to active + recent failed tasks)
#[derive(Debug, Args, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[usage(effect = "read")]
pub struct ListArgs {
    /// Filter by group (e.g. cpu, gpu, prio, default)
    #[usage(short = 'g', long)]
    pub group: Option<String>,

    /// Filter by task state (default: active = running/paused/queued/stashed + failed in last 24h)
    #[usage(short = 's', long, value_enum)]
    pub state: Option<ListStateArg>,

    /// Show all tasks including historical finished tasks (shortcut for --state all)
    #[usage(short = 'a', long)]
    pub all: bool,

    /// Maximum rows to display (default: 50)
    #[usage(short = 'n', long)]
    pub limit: Option<usize>,

    /// Output machine-readable JSON
    #[usage(long)]
    #[serde(default, skip_deserializing)]
    #[schemars(skip)]
    pub json: bool,
}

/// Show detailed metadata for a single task
#[derive(Debug, Args, Deserialize, JsonSchema)]
#[usage(effect = "read")]
pub struct ShowArgs {
    /// Task ID
    pub id: usize,

    /// Output machine-readable JSON
    #[usage(long)]
    #[serde(default, skip_deserializing)]
    #[schemars(skip)]
    pub json: bool,
}

/// Wait until one or more tasks finish and propagate their exit status
#[derive(Debug, Args, Deserialize, JsonSchema)]
#[usage(effect = "read")]
pub struct WaitArgs {
    /// Task IDs to wait for
    #[usage(var_min = 1)]
    pub ids: Vec<usize>,

    /// Stream live output while waiting (single task ID only)
    #[usage(short = 'f', long)]
    #[serde(default)]
    pub follow: bool,

    /// Print the last N lines of each task's log after completion
    #[usage(long)]
    #[serde(default)]
    pub tail: Option<usize>,

    /// Suppress progress output while waiting
    #[usage(short = 'q', long)]
    #[serde(default)]
    pub quiet: bool,

    /// Output machine-readable JSON result
    #[usage(long)]
    #[serde(default, skip_deserializing)]
    #[schemars(skip)]
    pub json: bool,
}

/// Show or stream logs for a task
#[derive(Debug, Args, Deserialize, JsonSchema)]
#[usage(effect = "read")]
pub struct LogArgs {
    /// Task ID
    pub id: usize,

    /// Stream live output as the task runs
    #[usage(short = 'f', long)]
    #[serde(default)]
    pub follow: bool,

    /// Show only the last N lines
    #[usage(short = 'n', long)]
    #[serde(default)]
    pub lines: Option<usize>,

    /// Show the full task log without truncation
    #[usage(long)]
    #[serde(default)]
    pub full: bool,
}

/// Kill one or more running or queued tasks
#[derive(Debug, Args, Deserialize, JsonSchema)]
#[usage(effect = "destructive")]
pub struct CancelArgs {
    /// Send a specific UNIX signal instead of the default kill (e.g. sigterm, sigint, 9)
    #[usage(short = 's', long)]
    #[serde(default)]
    pub signal: Option<String>,

    /// Task IDs to kill
    #[usage(var_min = 1)]
    pub ids: Vec<usize>,
}

/// Restart failed or killed tasks in place
#[derive(Debug, Args, Deserialize, JsonSchema)]
#[usage(effect = "write")]
pub struct RetryArgs {
    /// Task IDs to restart in place
    #[usage(var_min = 1)]
    pub ids: Vec<usize>,
}

/// Remove finished tasks from queue history
#[derive(Debug, Args, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[usage(effect = "destructive")]
pub struct CleanArgs {
    /// Only remove tasks that finished successfully
    #[usage(short = 's', long)]
    pub successful_only: bool,

    /// Only clean tasks in the given group
    #[usage(short = 'g', long)]
    pub group: Option<String>,
}

/// Live-refreshing terminal view of governor mode, lanes, and active jobs
#[derive(Debug, Args)]
#[usage(effect = "read")]
pub struct WatchArgs {
    /// Refresh interval in seconds (default: 3)
    #[usage(short = 'n', long)]
    pub interval: Option<u64>,
}

/// Verify system prerequisites (pueued slice, cgroups v2, PSI, GPU, idle, jobshiftd)
#[derive(Debug, Args, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[usage(effect = "read")]
pub struct DoctorArgs {
    /// Output machine-readable JSON
    #[usage(long)]
    #[serde(default, skip_deserializing)]
    #[schemars(skip)]
    pub json: bool,
}

/// Generate shell completions for bash, zsh, or fish
#[derive(Debug, Args)]
#[usage(effect = "read")]
pub struct CompletionsArgs {
    /// Target shell: bash, zsh, or fish
    #[usage(value_enum)]
    pub shell: ShellArg,
}

/// Queue a job with deduplication, lane routing, and optional GPU VRAM budgeting
#[derive(Debug, Args, Deserialize, JsonSchema)]
#[usage(effect = "write", after_help = SUBMIT_AFTER_HELP)]
pub struct SubmitArgs {
    /// Shortcut for --class priority (interactive work someone is waiting on, ~<=1h)
    #[usage(long)]
    #[serde(default)]
    pub priority: bool,

    /// Explicit job class (default: background)
    #[usage(long, value_enum)]
    #[serde(default)]
    pub class: Option<JobClass>,

    /// Waiting-queue order within the group (higher starts sooner)
    #[usage(long = "order", alias = "priority-level", allow_negative_numbers)]
    #[serde(default)]
    pub order: Option<i32>,

    /// Start only after the given task ID succeeds (repeatable)
    #[usage(long = "after", var)]
    #[serde(default)]
    pub after: Vec<usize>,

    /// Reserve VRAM and cap PyTorch allocator (e.g. 6G, 11G) for GPU jobs
    #[usage(long)]
    #[serde(default)]
    pub vram: Option<String>,

    /// Target GPU index or `auto` (picks card with most free VRAM; sets ROCR/HIP/CUDA_VISIBLE_DEVICES)
    #[usage(long)]
    #[serde(default)]
    pub gpu: Option<String>,

    /// Start this Docker container via game-safe lock before the job and stop it on exit
    #[usage(long)]
    #[serde(default)]
    pub container: Option<String>,

    /// Block until the submitted (or deduplicated) task finishes and propagate its exit code
    #[usage(long)]
    #[serde(default)]
    pub wait: bool,

    /// Stream live output after submitting (implies --wait)
    #[usage(short = 'f', long)]
    #[serde(default)]
    pub follow: bool,

    /// Print the last N lines of the task's log after completion (use with --wait)
    #[usage(long)]
    #[serde(default)]
    pub tail: Option<usize>,

    /// Resource group: gpu, cpu, prio, or default
    pub group: String,

    /// Stable deduplication label (deduplicates active tasks only; finished/failed labels can be reused)
    pub label: String,

    /// Command and arguments to execute
    #[usage(double_dash = "automatic", var_min = 1)]
    pub command: Vec<String>,
}

/// Show live governor mode, memory/PSI pressure, lane capacity, and hints
#[derive(Debug, Args, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[usage(effect = "read")]
pub struct StatusArgs {
    /// Output machine-readable JSON (shortcut for --format json)
    #[usage(long)]
    #[serde(default, skip_deserializing)]
    #[schemars(skip)]
    pub json: bool,

    /// Output format: text, json, homepage (flat JSON for gethomepage.dev), or html (self-contained status page)
    #[usage(long, value_enum)]
    #[serde(default, skip_deserializing)]
    #[schemars(skip)]
    pub format: Option<StatusFormatArg>,
}

/// Temporarily override governor mode (low | full | auto)
#[derive(Debug, Args, Deserialize, JsonSchema)]
#[usage(effect = "write")]
pub struct ModeArgs {
    /// Target mode: low, full, or auto
    #[usage(value_enum)]
    pub mode: OverrideModeArg,

    /// Duration such as 30m, 4h, 1d (defaults to config override_default)
    #[serde(default)]
    pub duration: Option<String>,
}

/// Receive desktop idle/active signal from hypridle, swayidle, or a session hook
#[derive(Debug, Args)]
#[usage(effect = "write")]
pub struct SignalArgs {
    /// Input state: idle or active
    #[usage(value_enum)]
    pub state: SignalArg,
}

/// Set waiting-queue priority order for queued or stashed tasks
#[derive(Debug, Args, Deserialize, JsonSchema)]
#[usage(effect = "write")]
pub struct PriorityArgs {
    /// Numeric priority (higher starts sooner; >= priority_level marks priority in cpu/gpu)
    #[usage(allow_negative_numbers)]
    pub level: i32,

    /// One or more task IDs
    #[usage(var_min = 1)]
    pub ids: Vec<usize>,
}

/// Execute a command directly inside the target systemd slice and optional GPU/container gate
#[derive(Debug, Args)]
#[usage(effect = "write")]
pub struct ExecArgs {
    /// Internal pueue shell_command dispatcher mode (takes one shell command string)
    #[usage(long)]
    pub dispatch: bool,

    /// Explicit target slice (defaults to batch.slice, or prio.slice with --priority)
    #[usage(long)]
    pub slice: Option<String>,

    /// Run in prio.slice (normal CPU weight, outside batch memory cap)
    #[usage(long)]
    pub priority: bool,

    /// Wait for free VRAM + desktop reserve and set PYTORCH_ALLOC_CONF
    #[usage(long)]
    pub vram: Option<String>,

    /// Target GPU index or `auto` (picks card with most free VRAM)
    #[usage(long)]
    pub gpu: Option<String>,

    /// Coordinate Docker container lifecycle through game-guard lock
    #[usage(long)]
    pub container: Option<String>,

    /// Command and arguments
    #[usage(double_dash = "automatic", var_min = 1)]
    pub command: Vec<String>,
}

/// Check and start a managed container only if no game is running or holding it
#[derive(Debug, Args)]
#[usage(effect = "write")]
pub struct MayStartArgs {
    /// Docker container name
    pub container: String,
}

/// Inspect live game detection state and held groups/containers/services
#[derive(Debug, Args, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[usage(effect = "read")]
pub struct GameStatusArgs {
    /// Output machine-readable JSON
    #[usage(long)]
    #[serde(default, skip_deserializing)]
    #[schemars(skip)]
    pub json: bool,
}

/// Requeue tasks killed by shutdown/reboot and resume auto-paused groups
#[derive(Debug, Args)]
#[usage(effect = "write")]
pub struct RecoverArgs {
    /// Preview recovery without modifying tasks or groups
    #[usage(long)]
    pub dry_run: bool,
}

/// Manage systemd user units and pueue integration snippets
#[derive(Debug, Args)]
#[usage(arg_required_else_help)]
pub struct ServiceArgs {
    #[usage(subcommand)]
    pub action: Option<ServiceAction>,
}

#[derive(Debug, Subcommands)]
pub enum ServiceAction {
    /// Print generated systemd slices, jobshiftd.service, pueued drop-in, and pueue.yml snippet
    Render(ServiceRenderArgs),
    /// Write systemd user slices and units under ~/.config/systemd/user/
    Install(ServiceInstallArgs),
    /// Disable jobshiftd.service and remove generated unit files
    Uninstall(ServiceUninstallArgs),
}

/// Print generated systemd slices, jobshiftd.service, pueued drop-in, and pueue.yml snippet
#[derive(Debug, Args)]
#[usage(effect = "read")]
pub struct ServiceRenderArgs {
    /// Binary path to embed in ExecStart (defaults to %h/.local/bin/jobshift)
    #[usage(long)]
    pub binary: Option<String>,
}

/// Write systemd user slices and units under ~/.config/systemd/user/
#[derive(Debug, Args)]
#[usage(effect = "write")]
pub struct ServiceInstallArgs {
    /// Binary path to embed in ExecStart (defaults to current executable or %h/.local/bin/jobshift)
    #[usage(long)]
    pub binary: Option<String>,
    /// Enable and start jobshiftd.service after writing units
    #[usage(long)]
    pub enable: bool,
    /// Skip systemctl --user daemon-reload
    #[usage(long)]
    pub no_reload: bool,
}

/// Disable jobshiftd.service and remove generated unit files
#[derive(Debug, Args)]
#[usage(effect = "destructive")]
pub struct ServiceUninstallArgs {
    /// Skip systemctl --user disable/daemon-reload
    #[usage(long)]
    pub no_reload: bool,
}

/// Manage JobShift configuration
#[derive(Debug, Args)]
#[usage(arg_required_else_help)]
pub struct ConfigArgs {
    #[usage(subcommand)]
    pub action: Option<ConfigAction>,
}

#[derive(Debug, Subcommands)]
pub enum ConfigAction {
    /// Write default config.toml (refuses to overwrite unless --force is passed)
    Init(ConfigInitArgs),
    /// Print effective configuration path
    #[usage(effect = "read")]
    Path,
}

/// Write default config.toml (refuses to overwrite unless --force is passed)
#[derive(Debug, Args)]
#[usage(effect = "write")]
pub struct ConfigInitArgs {
    /// Overwrite an existing config.toml
    #[usage(long)]
    pub force: bool,
}

/// Run a local stdio MCP server for AI agents
#[derive(Debug, Args)]
#[usage(arg_required_else_help)]
pub struct McpArgs {
    #[usage(subcommand)]
    pub action: Option<McpAction>,
}

#[derive(Debug, Subcommands)]
pub enum McpAction {
    /// Serve JobShift tools over stdio JSON-RPC 2.0 MCP
    Serve(McpServeArgs),
}

#[derive(Debug, Args)]
#[usage(effect = "write")]
pub struct McpServeArgs {
    /// Expose and allow only read-only tools (derived from usage-rs effect = "read")
    #[usage(long)]
    pub read_only: bool,
}

/// Start, list, inspect logs, or stop managed dev/preview servers in serve.slice
#[derive(Debug, Args)]
#[usage(arg_required_else_help)]
pub struct ServeArgs {
    #[usage(subcommand)]
    pub action: Option<ServeAction>,
}

#[derive(Debug, Subcommands)]
pub enum ServeAction {
    /// Start a managed server in serve.slice with automatic TTL expiry (default 4h)
    Start(ServeStartArgs),

    /// List managed servers with live uptime, TTL remaining, RAM/swap, and URL
    List(ServeListArgs),

    /// Stop one managed server or all of them
    Stop(ServeStopArgs),

    /// Show or follow journal logs for a managed server
    Logs(ServeLogsArgs),
}

#[derive(Debug, Args, Deserialize, JsonSchema)]
#[usage(effect = "write")]
pub struct ServeStartArgs {
    /// Unique server name (e.g. kirill-preview, gitpress-dev)
    pub name: String,

    /// URL where the server can be reached (displayed in status and HTML dashboard)
    #[usage(long)]
    #[serde(default)]
    pub url: Option<String>,

    /// Auto-stop TTL duration (e.g. 30m, 4h, or 0 for persistent; default 4h)
    #[usage(long)]
    #[serde(default)]
    pub ttl: Option<String>,

    /// Working directory for the server (defaults to current directory)
    #[usage(long)]
    #[serde(default)]
    pub cwd: Option<PathBuf>,

    /// Command to run after `--`
    #[usage(double_dash = "required", required = true)]
    pub command: Vec<String>,
}

#[derive(Debug, Args, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[usage(effect = "read")]
pub struct ServeListArgs {
    /// Output machine-readable JSON
    #[usage(long)]
    #[serde(default, skip_deserializing)]
    #[schemars(skip)]
    pub json: bool,

    /// Include recently stopped servers instead of pruning them
    #[usage(long)]
    pub all: bool,
}

#[derive(Debug, Args, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[usage(effect = "write")]
pub struct ServeStopArgs {
    /// Server name to stop (omit when passing --all)
    pub name: Option<String>,

    /// Stop every JobShift-managed server
    #[usage(long)]
    pub all: bool,
}

#[derive(Debug, Args, Deserialize, JsonSchema)]
#[usage(effect = "read")]
pub struct ServeLogsArgs {
    /// Server name
    pub name: String,

    /// Number of log lines to show
    #[usage(short = 'n', long, default = "50")]
    #[serde(default = "default_serve_log_lines")]
    pub lines: usize,

    /// Follow logs live
    #[usage(short = 'f', long)]
    #[serde(default)]
    pub follow: bool,
}

fn default_serve_log_lines() -> usize {
    50
}

#[derive(Debug, Serialize)]
pub struct CombinedStatus {
    pub governor: Option<StatusReport>,
    pub governor_stale_seconds: Option<u64>,
    pub override_active: Option<crate::governor::ModeOverride>,
    pub lanes: Option<LaneSummary>,
    pub servers: Vec<crate::serve::ServerStatus>,
    pub hints: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct LaneSummary {
    pub background_group: String,
    pub background_running: usize,
    pub background_paused: usize,
    pub background_queued: usize,
    pub background_slots: usize,
    pub priority_group: String,
    pub priority_active: usize,
    pub priority_slots: usize,
    pub gpu_group: String,
    pub gpu_active: usize,
    pub gpu_queued: usize,
    pub gpu_slots: usize,
}

#[derive(Debug, Serialize)]
pub struct HomepageStatus {
    pub mode: String,
    pub background: String,
    pub running: usize,
    pub slots: usize,
    pub paused: usize,
    pub queued: usize,
    pub evicted: usize,
    pub priority: String,
    pub gpu: String,
    pub vram: String,
    pub vram_used_gb: Option<f64>,
    pub vram_total_gb: Option<f64>,
    pub ram_available_gb: f64,
    pub batch_mem_gb: f64,
    pub memory_high: String,
    pub machine_stalled_pct: f64,
    pub game: String,
    pub updated: String,
}

pub fn find_command_meta(path: &[&str]) -> Option<&'static usage_rs::spec::CommandMeta<'static>> {
    let mut current = Cli::spec().root;
    for segment in path {
        current = current
            .subcommands
            .iter()
            .copied()
            .find(|sub| sub.cmd.name == *segment)?;
    }
    Some(current)
}

pub fn run(cli: Cli) -> Result<()> {
    let config_path = cli.config.unwrap_or_else(default_config_path);
    let cfg = Config::load(&config_path)?;
    let paths = StatePaths::from_env();
    let backend = PueueCliBackend::new(cfg.backend_timeout_seconds);
    let sys = LinuxSystem;

    let Some(command) = cli.command else {
        return Err(Error::Usage(
            "missing subcommand (run `jobshift --help`)".into(),
        ));
    };

    match command {
        Commands::Spec => {
            let mut stdout = std::io::stdout().lock();
            write!(stdout, "{}", Cli::to_kdl())?;
            stdout.flush()?;
            Ok(())
        }
        Commands::Mcp(McpArgs { action }) => match action {
            Some(McpAction::Serve(args)) => {
                let stdin = std::io::stdin().lock();
                let stdout = std::io::stdout().lock();
                crate::mcp::serve_stdio(&cfg, &paths, &backend, args.read_only, stdin, stdout)
            }
            None => Err(Error::Usage(
                "missing mcp subcommand (try `jobshift mcp serve`)".into(),
            )),
        },
        Commands::Config(ConfigArgs { action }) => match action {
            Some(ConfigAction::Path) => {
                let mut stdout = std::io::stdout().lock();
                writeln!(stdout, "{}", config_path.display())?;
                Ok(())
            }
            Some(ConfigAction::Init(ConfigInitArgs { force })) => {
                if config_path.exists() && !force {
                    return Err(Error::Usage(format!(
                        "{} already exists (pass --force to overwrite)",
                        config_path.display()
                    )));
                }
                if let Some(parent) = config_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&config_path, Config::render_default_toml()).map_err(|source| {
                    Error::WriteFile {
                        path: config_path.clone(),
                        source,
                    }
                })?;
                let mut stdout = std::io::stdout().lock();
                writeln!(stdout, "wrote {}", config_path.display())?;
                Ok(())
            }
            None => Err(Error::Usage("missing config subcommand".into())),
        },
        Commands::Service(ServiceArgs { action }) => match action {
            Some(ServiceAction::Render(ServiceRenderArgs { binary })) => {
                let bin = binary.unwrap_or_else(|| "%h/.local/bin/jobshift".to_string());
                let mut stdout = std::io::stdout().lock();
                for unit in render_systemd_units(&cfg, &bin) {
                    writeln!(stdout, "### ~/.config/{}", unit.relative_path)?;
                    write!(stdout, "{}", unit.content)?;
                    writeln!(stdout)?;
                }
                writeln!(stdout, "### ~/.config/pueue/pueue.yml (daemon section)")?;
                write!(stdout, "{}", render_pueue_shell_snippet(&bin))?;
                stdout.flush()?;
                Ok(())
            }
            Some(ServiceAction::Install(ServiceInstallArgs {
                binary,
                enable,
                no_reload,
            })) => {
                let bin = binary.unwrap_or_else(|| {
                    std::env::current_exe()
                        .ok()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "%h/.local/bin/jobshift".to_string())
                });
                let report = install_services(&cfg, &bin, enable, !no_reload)?;
                let mut stdout = std::io::stdout().lock();
                for p in &report.written_units {
                    writeln!(stdout, "installed {}", p.display())?;
                }
                if report.daemon_reloaded {
                    writeln!(stdout, "reloaded systemd user daemon")?;
                }
                if report.service_enabled {
                    writeln!(stdout, "enabled and started jobshiftd.service")?;
                }
                writeln!(
                    stdout,
                    "\nAdd this to ~/.config/pueue/pueue.yml under `daemon:` (if not already set):"
                )?;
                write!(stdout, "{}", render_pueue_shell_snippet(&bin))?;
                stdout.flush()?;
                Ok(())
            }
            Some(ServiceAction::Uninstall(ServiceUninstallArgs { no_reload })) => {
                let removed = uninstall_services(&cfg, !no_reload)?;
                let mut stdout = std::io::stdout().lock();
                for p in &removed {
                    writeln!(stdout, "removed {}", p.display())?;
                }
                Ok(())
            }
            None => Err(Error::Usage("missing service subcommand".into())),
        },
        Commands::Signal(SignalArgs { state }) => {
            let label = match state {
                SignalArg::Idle => "idle",
                SignalArg::Active => "active",
            };
            record_input_signal(&paths, label, now_secs())?;
            Ok(())
        }
        Commands::Mode(ModeArgs { mode, duration }) => {
            match mode {
                OverrideModeArg::Auto => clear_mode_override(&paths)?,
                OverrideModeArg::Low | OverrideModeArg::Full => {
                    let dur_str = duration.as_deref().unwrap_or(&cfg.override_default);
                    let secs = parse_duration_secs(dur_str)?;
                    let mode_str = match mode {
                        OverrideModeArg::Low => "low",
                        OverrideModeArg::Full => "full",
                        OverrideModeArg::Auto => unreachable!(),
                    };
                    set_mode_override(&paths, mode_str, now_secs() + secs)?;
                }
            }
            let status = build_status(&cfg, &paths, &backend, now_secs());
            let mut stdout = std::io::stdout().lock();
            format_status(&status, &mut stdout)?;
            Ok(())
        }
        Commands::Status(StatusArgs { json, format }) => {
            let now = now_secs();
            let effective = match (json, format) {
                (_, Some(f)) => f,
                (true, None) => StatusFormatArg::Json,
                (false, None) => StatusFormatArg::Text,
            };
            let mut stdout = std::io::stdout().lock();
            match effective {
                StatusFormatArg::Text => {
                    let status = build_status(&cfg, &paths, &backend, now);
                    format_status(&status, &mut stdout)?;
                }
                StatusFormatArg::Json => {
                    let status = build_status(&cfg, &paths, &backend, now);
                    writeln!(stdout, "{}", serde_json::to_string_pretty(&status)?)?;
                }
                StatusFormatArg::Homepage => {
                    let hp = build_homepage_status(&cfg, &paths, &backend, now);
                    writeln!(stdout, "{}", serde_json::to_string_pretty(&hp)?)?;
                }
                StatusFormatArg::Html => {
                    let page = crate::html::build_html_status(&cfg, &paths, &backend, now);
                    stdout.write_all(page.as_bytes())?;
                }
            }
            Ok(())
        }
        Commands::Priority(PriorityArgs { level, ids }) => backend.set_priority(level, &ids),
        Commands::Submit(args) => handle_submit(&cfg, &backend, args),
        Commands::List(args) => handle_list(&backend, args),
        Commands::Show(args) => {
            let task = find_task(&backend, args.id)?;
            let mut stdout = std::io::stdout().lock();
            if args.json {
                writeln!(stdout, "{}", serde_json::to_string_pretty(&task)?)?;
            } else {
                format_task_detail(&task, now_secs(), &mut stdout)?;
            }
            Ok(())
        }
        Commands::Wait(args) => {
            let outcome = handle_wait(&backend, &args)?;
            let mut stdout = std::io::stdout().lock();
            if args.json {
                writeln!(stdout, "{}", serde_json::to_string_pretty(&outcome)?)?;
            } else if let Some(lines) = args.tail {
                for t in &outcome.tasks {
                    if outcome.tasks.len() > 1 {
                        writeln!(stdout, "== task {} ({}) ==", t.id, t.label)?;
                    }
                    let log = backend.task_log(t.id, Some(lines), false)?;
                    stdout.write_all(log.as_bytes())?;
                }
            } else if !args.quiet && !args.follow {
                for t in &outcome.tasks {
                    let state = task_state_label(t);
                    let time = format_task_time(t, now_secs() as i64);
                    writeln!(stdout, "{} {} {} {}", t.id, state, time, t.label)?;
                }
            }
            stdout.flush()?;
            if outcome.exit_code != 0 {
                std::process::exit(outcome.exit_code);
            }
            Ok(())
        }
        Commands::Log(args) => {
            if args.follow {
                backend.follow_log(args.id)
            } else {
                let text = backend.task_log(args.id, args.lines, args.full)?;
                let mut stdout = std::io::stdout().lock();
                stdout.write_all(text.as_bytes())?;
                stdout.flush()?;
                Ok(())
            }
        }
        Commands::Cancel(args) => {
            backend.kill_tasks_with_signal(&args.ids, args.signal.as_deref())?;
            let mut stdout = std::io::stdout().lock();
            match args.signal.as_deref() {
                Some(sig) => writeln!(stdout, "signalled {:?} ({sig})", args.ids)?,
                None => writeln!(stdout, "cancelled {:?}", args.ids)?,
            }
            Ok(())
        }
        Commands::Retry(args) => {
            backend.restart_in_place(&args.ids, false)?;
            let mut stdout = std::io::stdout().lock();
            writeln!(stdout, "restarted {:?}", args.ids)?;
            Ok(())
        }
        Commands::Clean(args) => {
            backend.clean(args.successful_only, args.group.as_deref())?;
            let mut stdout = std::io::stdout().lock();
            match args.group.as_deref() {
                Some(g) => writeln!(stdout, "cleaned finished tasks in group '{g}'")?,
                None => writeln!(stdout, "cleaned finished tasks")?,
            }
            Ok(())
        }
        Commands::Watch(args) => {
            let secs = args.interval.unwrap_or(3).max(1);
            loop {
                let now = now_secs();
                let status = build_status(&cfg, &paths, &backend, now);
                let mut stdout = std::io::stdout().lock();
                write!(stdout, "\x1b[2J\x1b[H")?;
                format_status(&status, &mut stdout)?;
                writeln!(stdout)?;
                if let Ok(snap) = backend.snapshot() {
                    let (rows, total) = filter_tasks_at(&snap, None, ListStateArg::Active, 25, now);
                    format_task_table_at(&rows, now, &mut stdout)?;
                    if total > rows.len() {
                        writeln!(
                            stdout,
                            "\nshowing {} of {} matching tasks",
                            rows.len(),
                            total
                        )?;
                    }
                }
                stdout.flush()?;
                drop(stdout);
                std::thread::sleep(Duration::from_secs(secs));
            }
        }
        Commands::Doctor(DoctorArgs { json }) => {
            let report = run_doctor(&cfg, &paths, &backend, now_secs());
            let mut stdout = std::io::stdout().lock();
            if json {
                writeln!(stdout, "{}", serde_json::to_string_pretty(&report)?)?;
            } else {
                format_doctor_report(&report, &mut stdout)?;
            }
            if !report.ok {
                std::process::exit(1);
            }
            Ok(())
        }
        Commands::Completions(CompletionsArgs { shell }) => {
            let mut stdout = std::io::stdout().lock();
            write!(stdout, "{}", generate_completions(shell))?;
            stdout.flush()?;
            Ok(())
        }
        Commands::Exec(args) => handle_exec(&cfg, &paths, &sys, args),
        Commands::Serve(ServeArgs { action }) => match action {
            Some(ServeAction::Start(a)) => {
                let ttl_secs = match a.ttl.as_deref() {
                    Some("0") | Some("none") | Some("persist") => None,
                    Some(raw) => Some(parse_duration_secs(raw)?),
                    None => Some(crate::serve::DEFAULT_TTL_SECS),
                };
                let rec = crate::serve::start_server(
                    &cfg, &paths, &a.name, a.url, ttl_secs, a.cwd, a.command,
                )?;
                let ttl_txt = rec
                    .ttl_secs
                    .map(crate::serve::format_duration_short)
                    .unwrap_or_else(|| "persist".to_string());
                let mut stdout = std::io::stdout().lock();
                writeln!(
                    stdout,
                    "started {} ({}, ttl {}{})",
                    rec.name,
                    rec.unit,
                    ttl_txt,
                    rec.url
                        .as_deref()
                        .map(|u| format!(", {u}"))
                        .unwrap_or_default()
                )?;
                Ok(())
            }
            Some(ServeAction::List(a)) => {
                let list = crate::serve::list_servers(&cfg, &paths, !a.all);
                let mut stdout = std::io::stdout().lock();
                if a.json {
                    writeln!(stdout, "{}", serde_json::to_string_pretty(&list)?)?;
                } else {
                    crate::serve::format_server_table(&list, &mut stdout)?;
                }
                Ok(())
            }
            Some(ServeAction::Stop(a)) => {
                let mut stdout = std::io::stdout().lock();
                if a.all {
                    let stopped = crate::serve::stop_all_servers(&paths)?;
                    if stopped.is_empty() {
                        writeln!(stdout, "no managed servers to stop")?;
                    } else {
                        writeln!(stdout, "stopped {}", stopped.join(", "))?;
                    }
                    Ok(())
                } else if let Some(name) = a.name {
                    crate::serve::stop_server(&paths, &name)?;
                    writeln!(stdout, "stopped {name}")?;
                    Ok(())
                } else {
                    Err(Error::Usage(
                        "serve stop requires a server name or --all".into(),
                    ))
                }
            }
            Some(ServeAction::Logs(a)) => crate::serve::server_logs(&a.name, a.lines, a.follow),
            None => Err(Error::Usage(
                "missing serve subcommand (try `jobshift serve --help`)".into(),
            )),
        },
        Commands::MayStart(MayStartArgs { container }) => {
            let detector = LinuxGameDetector::new(&cfg.game)?;
            if game::may_start_container(&paths, &sys, &detector, &container)? {
                let mut stdout = std::io::stdout().lock();
                writeln!(stdout, "{container} running")?;
                Ok(())
            } else {
                std::process::exit(1);
            }
        }
        Commands::GameStatus(GameStatusArgs { json }) => {
            use crate::game::GameDetector;
            let detector = LinuxGameDetector::new(&cfg.game)?;
            let hold = game::GameHoldState::load(&paths, &sys.boot_id());
            let detected = detector.detect_game();
            let matching_jobs = detector.matching_unmanaged_job_pids();
            let mut stdout = std::io::stdout().lock();
            if json {
                let payload = serde_json::json!({
                    "game": detected,
                    "matching_jobs": matching_jobs,
                    "paused": hold,
                });
                writeln!(stdout, "{}", serde_json::to_string_pretty(&payload)?)?;
            } else {
                writeln!(stdout, "game: {}", detected.as_deref().unwrap_or("none"))?;
                writeln!(stdout, "held_active: {}", hold.is_active())?;
                if !hold.groups.is_empty() {
                    let names: Vec<&str> = hold.groups.iter().map(|g| g.group.as_str()).collect();
                    writeln!(stdout, "held_groups: {}", names.join(", "))?;
                }
                if !hold.stopped_containers.is_empty() {
                    writeln!(
                        stdout,
                        "stopped_containers: {}",
                        hold.stopped_containers.join(", ")
                    )?;
                }
                if !matching_jobs.is_empty() {
                    writeln!(stdout, "matching_unmanaged_jobs: {:?}", matching_jobs)?;
                }
            }
            Ok(())
        }
        Commands::Recover(RecoverArgs { dry_run }) => {
            let detector = LinuxGameDetector::new(&cfg.game)?;
            let res = recover_after_boot(&paths, &backend, &sys, &detector, dry_run)?;
            let mut stdout = std::io::stdout().lock();
            writeln!(
                stdout,
                "requeued={:?} skipped_game_tasks={:?} resumed_groups={:?} skipped_game_groups={:?}",
                res.requeued_tasks,
                res.skipped_game_tasks,
                res.resumed_groups,
                res.skipped_game_groups
            )?;
            Ok(())
        }
        Commands::Release => {
            let now = now_secs();
            let idle = LinuxIdleProvider::new(cfg.idle.provider.clone(), paths.clone(), now);
            let detector = LinuxGameDetector::new(&cfg.game)?;
            let mut gov = Governor::new(cfg, paths, backend, sys, idle, detector, now);
            gov.release();
            Ok(())
        }
        Commands::Daemon => {
            if cfg.gpu.use_dmem_cgroup {
                let _ = crate::system::ensure_user_dmem_propagated(&[
                    &cfg.slices.batch,
                    &cfg.slices.priority,
                ]);
            }
            let now = now_secs();
            let interval = cfg.interval_seconds.max(1);
            let hook_cfg = cfg.status_hook.clone();
            let hook_paths = paths.clone();
            let hook_cfg_full = cfg.clone();
            let hook_backend = backend.clone();
            let idle = LinuxIdleProvider::new(cfg.idle.provider.clone(), paths.clone(), now);
            let detector = LinuxGameDetector::new(&cfg.game)?;
            let mut gov = Governor::new(cfg, paths, backend, sys, idle, detector, now);
            let mut last_hook: u64 = 0;
            eprintln!("jobshiftd: started (interval {}s)", interval);
            loop {
                let tick_now = now_secs();
                gov.tick(tick_now);
                run_status_hook_if_due(
                    &hook_cfg,
                    &hook_cfg_full,
                    &hook_paths,
                    &hook_backend,
                    tick_now,
                    &mut last_hook,
                );
                std::thread::sleep(Duration::from_secs(interval));
            }
        }
    }
}

pub fn plan_submission(cfg: &Config, args: &SubmitArgs) -> Result<AddTaskRequest> {
    let prio_group = cfg.groups.primary_priority_group();
    let class = match (args.priority, args.class) {
        (true, Some(JobClass::Background)) => {
            return Err(Error::Usage(
                "cannot combine --priority with --class background".into(),
            ));
        }
        (true, _) => JobClass::Priority,
        (false, Some(c)) => c,
        (false, None) if cfg.groups.is_priority_group(&args.group) => JobClass::Priority,
        (false, None) => JobClass::Background,
    };

    let mut group = args.group.clone();
    let mut order = args.order;

    match class {
        JobClass::Background => {
            if cfg.groups.is_priority_group(&group) {
                return Err(Error::Usage(format!(
                    "group '{group}' is reserved for --priority / --class priority"
                )));
            }
            if group == cfg.groups.gpu && order.unwrap_or(0) >= cfg.groups.priority_level {
                return Err(Error::Usage(format!(
                    "gpu priority {} and above is reserved for --priority",
                    cfg.groups.priority_level
                )));
            }
        }
        JobClass::Priority => {
            if group == cfg.groups.gpu {
                if order.unwrap_or(0) < cfg.groups.priority_level {
                    order = Some(cfg.groups.priority_level);
                }
            } else {
                group = prio_group.to_string();
            }
        }
    }

    let mut cmd_parts: Vec<String> = Vec::new();
    let needs_exec_wrapper = class == JobClass::Priority
        || args.vram.is_some()
        || args.gpu.is_some()
        || args.container.is_some();
    if needs_exec_wrapper {
        cmd_parts.push("jobshift".to_string());
        cmd_parts.push("exec".to_string());
        if class == JobClass::Priority {
            cmd_parts.push("--priority".to_string());
        }
        if let Some(ref vram) = args.vram {
            parse_size_bytes(vram)?;
            cmd_parts.push("--vram".to_string());
            cmd_parts.push(vram.clone());
        }
        if let Some(ref gpu_sel) = args.gpu {
            cmd_parts.push("--gpu".to_string());
            cmd_parts.push(gpu_sel.clone());
        }
        if let Some(ref container) = args.container {
            cmd_parts.push("--container".to_string());
            cmd_parts.push(container.clone());
        }
        cmd_parts.push("--".to_string());
    }
    cmd_parts.extend(args.command.iter().cloned());

    Ok(AddTaskRequest {
        group,
        label: args.label.clone(),
        priority: order,
        after: args.after.clone(),
        command: shell_join(&cmd_parts),
    })
}

pub fn filter_tasks(
    snap: &QueueSnapshot,
    group: Option<&str>,
    state: ListStateArg,
    limit: usize,
) -> Vec<Task> {
    filter_tasks_at(snap, group, state, limit, now_secs()).0
}

pub fn filter_tasks_at(
    snap: &QueueSnapshot,
    group: Option<&str>,
    state: ListStateArg,
    limit: usize,
    now: u64,
) -> (Vec<Task>, usize) {
    let mut rows: Vec<Task> = snap
        .tasks
        .iter()
        .filter(|t| group.is_none_or(|g| t.group == g))
        .filter(|t| match state {
            ListStateArg::Active => {
                matches!(
                    t.state,
                    TaskState::Running | TaskState::Paused | TaskState::Queued | TaskState::Stashed
                ) || (t.state == TaskState::Done
                    && matches!(t.result, Some(TaskResult::Failed(_)))
                    && crate::html::is_within_window(
                        t.end.as_deref(),
                        now as i64,
                        crate::html::RECENT_FAILURE_WINDOW_SECS,
                    ))
            }
            ListStateArg::Running => t.state == TaskState::Running,
            ListStateArg::Queued => t.state == TaskState::Queued,
            ListStateArg::Paused => t.state == TaskState::Paused,
            ListStateArg::Stashed => t.state == TaskState::Stashed,
            ListStateArg::Failed => {
                t.state == TaskState::Done
                    && matches!(t.result, Some(TaskResult::Failed(_) | TaskResult::Killed))
            }
            ListStateArg::All => true,
        })
        .cloned()
        .collect();

    rows.sort_by_key(|t| {
        let rank = match t.state {
            TaskState::Running => 0,
            TaskState::Paused => 1,
            TaskState::Queued => 2,
            TaskState::Stashed => 3,
            TaskState::Locked => 4,
            TaskState::Done => 5,
        };
        let tie = if t.state == TaskState::Done {
            usize::MAX - t.id
        } else {
            t.id
        };
        (rank, tie)
    });
    let total_matching = rows.len();
    if rows.len() > limit {
        rows.truncate(limit);
    }
    (rows, total_matching)
}

fn format_task_time(task: &Task, now: i64) -> String {
    match task.state {
        TaskState::Running | TaskState::Paused => {
            crate::html::format_elapsed(task.start.as_deref(), now)
                .unwrap_or_else(|| "-".to_string())
        }
        TaskState::Done => {
            let (Some(start), Some(end)) = (task.start.as_deref(), task.end.as_deref()) else {
                return "-".to_string();
            };
            let (Ok(s), Ok(e)) = (
                DateTime::parse_from_rfc3339(start),
                DateTime::parse_from_rfc3339(end),
            ) else {
                return "-".to_string();
            };
            crate::html::format_duration_compact((e.timestamp() - s.timestamp()).max(0))
        }
        TaskState::Queued | TaskState::Stashed | TaskState::Locked => "-".to_string(),
    }
}

fn format_task_deps(deps: &[usize]) -> String {
    if deps.is_empty() {
        "-".to_string()
    } else {
        deps.iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }
}

pub fn format_task_table(tasks: &[Task], w: impl Write) -> Result<()> {
    format_task_table_at(tasks, now_secs(), w)
}

pub fn format_task_table_at(tasks: &[Task], now: u64, mut w: impl Write) -> Result<()> {
    if tasks.is_empty() {
        writeln!(w, "no matching tasks")?;
        return Ok(());
    }
    let deps_w = tasks
        .iter()
        .map(|t| format_task_deps(&t.deps).len())
        .max()
        .unwrap_or(4)
        .max(4);
    writeln!(
        w,
        "{:<6} {:<8} {:<10} {:<5} {:<8} {:<deps_w$} LABEL",
        "ID", "GROUP", "STATE", "PRIO", "TIME", "DEPS"
    )?;
    for t in tasks {
        let state = match (&t.state, &t.result) {
            (TaskState::Done, Some(TaskResult::Success)) => "Done".to_string(),
            (TaskState::Done, Some(TaskResult::Killed)) => "Killed".to_string(),
            (TaskState::Done, Some(TaskResult::Failed(_))) => "Failed".to_string(),
            (other, _) => format!("{other:?}"),
        };
        let time = format_task_time(t, now as i64);
        let deps = format_task_deps(&t.deps);
        writeln!(
            w,
            "{:<6} {:<8} {:<10} {:<5} {:<8} {:<deps_w$} {}",
            t.id, t.group, state, t.priority, time, deps, t.label
        )?;
    }
    Ok(())
}

pub fn format_list_footer(
    rows: &[Task],
    total_matching: usize,
    filtered: bool,
    mut w: impl Write,
) -> Result<()> {
    if total_matching > rows.len() {
        writeln!(
            w,
            "\nshowing {} of {} matching tasks — filter with -g GROUP, -s STATE, -n LIMIT, or --json",
            rows.len(),
            total_matching
        )?;
    } else if !filtered && rows.len() > 15 {
        let groups: std::collections::BTreeSet<&str> =
            rows.iter().map(|t| t.group.as_str()).collect();
        if groups.len() > 1 {
            let group_count = groups.len();
            let group_list = groups.into_iter().collect::<Vec<_>>().join(", ");
            writeln!(
                w,
                "\nhint: {} tasks across {group_count} groups ({group_list}) — filter with -g GROUP, -s STATE, or --json",
                rows.len()
            )?;
        }
    }
    Ok(())
}

fn handle_list<B: QueueBackend>(backend: &B, args: ListArgs) -> Result<()> {
    let snap = backend.snapshot()?;
    let now = now_secs();
    let state = if args.all {
        ListStateArg::All
    } else {
        args.state.unwrap_or(ListStateArg::Active)
    };
    let limit = args.limit.unwrap_or(50);
    let filtered = args.group.is_some() || args.state.is_some() || args.all;
    let (rows, total_matching) = filter_tasks_at(&snap, args.group.as_deref(), state, limit, now);
    let mut stdout = std::io::stdout().lock();
    if args.json {
        writeln!(stdout, "{}", serde_json::to_string_pretty(&rows)?)?;
    } else {
        format_task_table_at(&rows, now, &mut stdout)?;
        format_list_footer(&rows, total_matching, filtered, &mut stdout)?;
    }
    stdout.flush()?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WaitOutcome {
    pub tasks: Vec<Task>,
    pub all_succeeded: bool,
    pub exit_code: i32,
}

fn task_state_label(t: &Task) -> String {
    match (&t.state, &t.result) {
        (TaskState::Done, Some(TaskResult::Success)) => "Done".to_string(),
        (TaskState::Done, Some(TaskResult::Killed)) => "Killed".to_string(),
        (TaskState::Done, Some(TaskResult::Failed(detail))) => format!("Failed ({detail})"),
        (other, _) => format!("{other:?}"),
    }
}

pub fn find_task<B: QueueBackend>(backend: &B, id: usize) -> Result<Task> {
    let snap = backend.snapshot()?;
    snap.tasks
        .into_iter()
        .find(|t| t.id == id)
        .ok_or_else(|| Error::Usage(format!("task {id} not found")))
}

pub fn format_task_detail(task: &Task, now: u64, mut w: impl Write) -> Result<()> {
    writeln!(w, "id: {}", task.id)?;
    writeln!(w, "label: {}", task.label)?;
    writeln!(w, "group: {}", task.group)?;
    writeln!(w, "state: {}", task_state_label(task))?;
    writeln!(w, "priority: {}", task.priority)?;
    writeln!(w, "deps: {}", format_task_deps(&task.deps))?;
    writeln!(w, "time: {}", format_task_time(task, now as i64))?;
    if let Some(ref start) = task.start {
        writeln!(w, "start: {start}")?;
    }
    if let Some(ref end) = task.end {
        writeln!(w, "end: {end}")?;
    }
    if let Some(ref enqueue_at) = task.enqueue_at {
        writeln!(w, "enqueue_at: {enqueue_at}")?;
    }
    if !task.command.is_empty() {
        writeln!(w, "command: {}", task.command)?;
    }
    Ok(())
}

fn parse_failed_exit_code(detail: &str) -> i32 {
    if let Some(rest) = detail.strip_prefix("Failed:")
        && let Ok(code) = rest.trim().parse::<i32>()
    {
        return code;
    }
    detail.trim().parse::<i32>().unwrap_or(1)
}

pub fn compute_wait_outcome(snap: &QueueSnapshot, ids: &[usize]) -> Result<WaitOutcome> {
    let mut tasks = Vec::with_capacity(ids.len());
    for &id in ids {
        let task = snap
            .tasks
            .iter()
            .find(|t| t.id == id)
            .cloned()
            .ok_or_else(|| Error::Usage(format!("task {id} not found")))?;
        tasks.push(task);
    }

    let all_succeeded = tasks
        .iter()
        .all(|t| t.state == TaskState::Done && t.result == Some(TaskResult::Success));
    let exit_code = if all_succeeded {
        0
    } else if tasks.len() == 1 {
        match (&tasks[0].state, &tasks[0].result) {
            (TaskState::Done, Some(TaskResult::Success)) => 0,
            (TaskState::Done, Some(TaskResult::Killed)) => 137,
            (TaskState::Done, Some(TaskResult::Failed(detail))) => parse_failed_exit_code(detail),
            _ => 1,
        }
    } else {
        1
    };

    Ok(WaitOutcome {
        tasks,
        all_succeeded,
        exit_code,
    })
}

pub fn handle_wait<B: QueueBackend>(backend: &B, args: &WaitArgs) -> Result<WaitOutcome> {
    if args.follow && args.ids.len() > 1 {
        return Err(Error::Usage(
            "--follow supports only a single task ID".into(),
        ));
    }
    if args.follow {
        let id = args.ids[0];
        let initial = backend.snapshot()?;
        if let Some(task) = initial.tasks.iter().find(|t| t.id == id) {
            if matches!(task.state, TaskState::Queued | TaskState::Stashed) {
                backend.wait_tasks(&[id], true, Some("running"))?;
            }
            let after_start = backend.snapshot()?;
            if after_start
                .tasks
                .iter()
                .find(|t| t.id == id)
                .is_some_and(|t| t.state != TaskState::Done)
            {
                let _ = backend.follow_log(id);
            }
        }
        backend.wait_tasks(&[id], true, None)?;
    } else {
        backend.wait_tasks(&args.ids, args.quiet || args.json, None)?;
    }
    let snap = backend.snapshot()?;
    compute_wait_outcome(&snap, &args.ids)
}

pub fn generate_completions(shell: ShellArg) -> String {
    let shell_name = match shell {
        ShellArg::Bash => "bash",
        ShellArg::Zsh => "zsh",
        ShellArg::Fish => "fish",
    };
    // Prefer rich dynamic completions from `usage` CLI when installed.
    if let Ok(mut child) = Command::new("usage")
        .args(["generate", "completion", shell_name, "jobshift", "-f", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(Cli::to_kdl().as_bytes());
        }
        if let Ok(out) = child.wait_with_output()
            && out.status.success()
            && !out.stdout.is_empty()
        {
            return String::from_utf8_lossy(&out.stdout).into_owned();
        }
    }

    let cmds = "submit list show wait log cancel retry clean watch status doctor completions mode signal priority exec serve mcp may-start game-status daemon release recover service config spec";
    match shell {
        ShellArg::Bash => format!(
            "_jobshift_completions() {{\n  local cur=\"${{COMP_WORDS[COMP_CWORD]}}\"\n  if [[ $COMP_CWORD -eq 1 ]]; then\n    COMPREPLY=( $(compgen -W \"{cmds}\" -- \"$cur\") )\n  fi\n}}\ncomplete -F _jobshift_completions jobshift\n"
        ),
        ShellArg::Zsh => format!(
            "#compdef jobshift\n_jobshift() {{\n  local -a subcmds\n  subcmds=({})\n  _describe 'command' subcmds\n}}\ncompdef _jobshift jobshift\n",
            cmds.split_whitespace()
                .map(|c| format!("'{c}'"))
                .collect::<Vec<_>>()
                .join(" ")
        ),
        ShellArg::Fish => cmds
            .split_whitespace()
            .map(|c| format!("complete -c jobshift -f -n '__fish_use_subcommand' -a '{c}'\n"))
            .collect(),
    }
}

fn handle_submit<B: QueueBackend>(cfg: &Config, backend: &B, args: SubmitArgs) -> Result<()> {
    let req = plan_submission(cfg, &args)?;
    let snap = backend.snapshot()?;
    let id = if let Some(existing) = snap.tasks.iter().find(|t| {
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
        eprintln!("already queued as task {}: {}", existing.id, req.label);
        existing.id
    } else {
        backend.add_task(&req)?
    };

    if args.wait || args.follow {
        eprintln!("submitted task {id}");
        let wait_args = WaitArgs {
            ids: vec![id],
            follow: args.follow,
            tail: args.tail,
            quiet: false,
            json: false,
        };
        let outcome = handle_wait(backend, &wait_args)?;
        let mut stdout = std::io::stdout().lock();
        if let Some(lines) = args.tail {
            let log = backend.task_log(id, Some(lines), false)?;
            stdout.write_all(log.as_bytes())?;
        } else if !args.follow {
            let t = &outcome.tasks[0];
            writeln!(
                stdout,
                "{} {} {} {}",
                t.id,
                task_state_label(t),
                format_task_time(t, now_secs() as i64),
                t.label
            )?;
        }
        stdout.flush()?;
        if outcome.exit_code != 0 {
            std::process::exit(outcome.exit_code);
        }
        return Ok(());
    }

    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{id}")?;
    Ok(())
}

fn handle_exec(cfg: &Config, paths: &StatePaths, sys: &LinuxSystem, args: ExecArgs) -> Result<()> {
    if args.dispatch {
        let cmd_str = args
            .command
            .first()
            .ok_or_else(|| Error::Usage("exec --dispatch requires one command string".into()))?;
        // Spawn priority tasks directly into prio.slice from outside batch.slice (2026-12-06 fix).
        let is_priority = is_priority_dispatch_command(cmd_str);
        let slice = args.slice.as_deref().unwrap_or(if is_priority {
            &cfg.slices.priority
        } else {
            &cfg.slices.batch
        });
        return LinuxSystem::exec_in_slice(slice, "sh", &["-c".to_string(), cmd_str.clone()]);
    }

    let target_slice = args.slice.as_deref().unwrap_or(if args.priority {
        &cfg.slices.priority
    } else {
        &cfg.slices.batch
    });

    if args.vram.is_some() && cfg.gpu.use_dmem_cgroup {
        let _ = crate::system::ensure_user_dmem_propagated(&[target_slice]);
    }

    if !LinuxSystem::in_slice(target_slice)
        && args.vram.is_some()
        && std::env::var_os("JOBSHIFT_IN_EXEC").is_none()
    {
        let exe = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "jobshift".to_string());
        let mut reexec = vec![
            "JOBSHIFT_IN_EXEC=1".to_string(),
            exe,
            "exec".to_string(),
            "--slice".to_string(),
            target_slice.to_string(),
        ];
        if args.priority {
            reexec.push("--priority".to_string());
        }
        if let Some(ref vram) = args.vram {
            reexec.push("--vram".to_string());
            reexec.push(vram.clone());
        }
        if let Some(ref gpu_sel) = args.gpu {
            reexec.push("--gpu".to_string());
            reexec.push(gpu_sel.clone());
        }
        if let Some(ref container) = args.container {
            reexec.push("--container".to_string());
            reexec.push(container.clone());
        }
        reexec.push("--".to_string());
        reexec.extend(args.command.iter().cloned());
        return LinuxSystem::exec_in_slice(target_slice, "env", &reexec);
    }

    if !LinuxSystem::in_slice(target_slice)
        && args.vram.is_none()
        && args.gpu.is_none()
        && args.container.is_none()
    {
        let (prog, rest) = args
            .command
            .split_first()
            .ok_or_else(|| Error::Usage("exec requires a command".into()))?;
        return LinuxSystem::exec_in_slice(target_slice, prog, rest);
    }

    let mut env_overrides: Vec<(String, String)> = Vec::new();
    env_overrides.push(("DOCKER_HOST".to_string(), gpu::default_docker_host()));

    if args.vram.is_some() || args.gpu.is_some() {
        let provider = LinuxGpuProvider::new(cfg.gpu.clone());
        let info = provider.select_gpu(args.gpu.as_deref()).ok_or_else(|| {
            Error::BackendUnavailable("no matching AMD or NVIDIA GPU detected".into())
        })?;
        if args.gpu.is_some() {
            env_overrides.extend(info.visibility_env());
        }

        if let Some(ref vram_str) = args.vram {
            let need = parse_size_bytes(vram_str)?;
            let reserve = gpu::desktop_reserve_bytes(&cfg.gpu)?;
            let existing = std::env::var("PYTORCH_ALLOC_CONF").ok();
            let alloc_conf = gpu::pytorch_alloc_conf(need, info.total_bytes, existing.as_deref())?;
            env_overrides.push(("PYTORCH_ALLOC_CONF".to_string(), alloc_conf));

            if cfg.gpu.use_dmem_cgroup
                && let Some(ref region) = info.dmem_region
            {
                let _ = crate::system::apply_current_scope_dmem_max(region, need);
            }

            let container_already_up = args
                .container
                .as_deref()
                .and_then(gpu::container_state)
                .as_deref()
                == Some("running");
            if !container_already_up {
                const BACKOFF_SECS: &[u64] = &[2, 5, 10, 15, 30];
                let mut attempt = 0usize;
                loop {
                    let current = provider
                        .select_gpu(Some(&info.index.to_string()))
                        .unwrap_or_else(|| info.clone());
                    if current.free_bytes() >= need.saturating_add(reserve) {
                        break;
                    }
                    let wait_s = BACKOFF_SECS[attempt.min(BACKOFF_SECS.len() - 1)];
                    eprintln!(
                        "jobshift: waiting for GPU {} VRAM ({:.1} GiB free, need {vram_str} + {} desktop reserve; retrying in {wait_s}s)",
                        info.index,
                        current.free_bytes() as f64 / (1024_f64 * 1024.0 * 1024.0),
                        cfg.gpu.desktop_reserve
                    );
                    std::thread::sleep(Duration::from_secs(wait_s));
                    attempt += 1;
                }
            }
        }
    }

    if let Some(ref container) = args.container {
        let detector = LinuxGameDetector::new(&cfg.game)?;
        while !game::may_start_container(paths, sys, &detector, container)? {
            std::thread::sleep(Duration::from_secs(30));
        }
        let (prog, rest) = args
            .command
            .split_first()
            .ok_or_else(|| Error::Usage("exec requires a command".into()))?;
        let status = Command::new(prog)
            .args(rest)
            .envs(env_overrides.iter().map(|(k, v)| (k, v)))
            .status();
        let _ = gpu::docker_cmd(&["stop", container]);
        let code = status?.code().unwrap_or(1);
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }

    let (prog, rest) = args
        .command
        .split_first()
        .ok_or_else(|| Error::Usage("exec requires a command".into()))?;
    if !LinuxSystem::in_slice(target_slice) {
        let mut wrapped = vec!["env".to_string()];
        for (k, v) in env_overrides {
            wrapped.push(format!("{k}={v}"));
        }
        wrapped.push(prog.clone());
        wrapped.extend(rest.iter().cloned());
        let (p, r) = wrapped.split_first().expect("non-empty wrapped command");
        return LinuxSystem::exec_in_slice(target_slice, p, r);
    }

    use std::os::unix::process::CommandExt;
    let err = Command::new(prog).args(rest).envs(env_overrides).exec();
    Err(Error::Io(err))
}

pub fn build_status<B: QueueBackend>(
    cfg: &Config,
    paths: &StatePaths,
    backend: &B,
    now: u64,
) -> CombinedStatus {
    let governor: Option<StatusReport> = std::fs::read_to_string(paths.status())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    let governor_stale_seconds = governor
        .as_ref()
        .map(|g| now.saturating_sub(g.updated))
        .filter(|&age| age > 60);
    let override_active = active_override(paths, now);

    let snap = backend.snapshot().ok();
    let lanes = snap.as_ref().map(|s| summarize_lanes(cfg, s));
    let mut hints = Vec::new();
    if let Some(ref l) = lanes {
        let prio_free = l.priority_slots.saturating_sub(l.priority_active);
        if l.background_queued > 0 && prio_free > 0 {
            hints.push(format!(
                "priority lane has {prio_free}/{} slots free — use `jobshift submit --priority ...` for interactive work (<=1h) instead of waiting behind {} queued background jobs",
                l.priority_slots, l.background_queued
            ));
        }
        if l.background_paused > 0 {
            hints.push(format!(
                "{} background tasks are Paused by the governor and resume automatically; do not manually start them",
                l.background_paused
            ));
        }
    }
    if let Some(age) = governor_stale_seconds {
        hints.push(format!(
            "jobshiftd status is {} min old — check `systemctl --user status jobshiftd`",
            age / 60
        ));
    }

    let servers = crate::serve::list_servers(cfg, paths, true);

    CombinedStatus {
        governor,
        governor_stale_seconds,
        override_active,
        lanes,
        servers,
        hints,
    }
}

fn summarize_lanes(cfg: &Config, snap: &QueueSnapshot) -> LaneSummary {
    let bg_name = &cfg.groups.background;
    let prio_name = cfg.groups.primary_priority_group();
    let gpu_name = &cfg.groups.gpu;

    let bg_slots = snap
        .groups
        .get(bg_name)
        .filter(|g| g.status == GroupStatus::Running)
        .map(|g| g.parallel_tasks)
        .unwrap_or(0);
    let prio_slots = snap
        .groups
        .get(prio_name)
        .map(|g| g.parallel_tasks)
        .unwrap_or(cfg.groups.priority_slots);
    let gpu_slots = snap
        .groups
        .get(gpu_name)
        .map(|g| g.parallel_tasks)
        .unwrap_or(cfg.groups.gpu_slots);

    let background_running = snap
        .tasks
        .iter()
        .filter(|t| t.group == *bg_name && t.state == TaskState::Running)
        .count();
    let background_paused = snap
        .tasks
        .iter()
        .filter(|t| t.group == *bg_name && t.state == TaskState::Paused)
        .count();
    let background_queued = snap
        .tasks
        .iter()
        .filter(|t| t.group == *bg_name && t.state == TaskState::Queued)
        .count();
    let priority_active = snap
        .tasks
        .iter()
        .filter(|t| {
            t.group == prio_name
                && matches!(
                    t.state,
                    TaskState::Running | TaskState::Queued | TaskState::Paused
                )
        })
        .count();
    let gpu_active = snap
        .tasks
        .iter()
        .filter(|t| {
            t.group == *gpu_name && matches!(t.state, TaskState::Running | TaskState::Paused)
        })
        .count();
    let gpu_queued = snap
        .tasks
        .iter()
        .filter(|t| t.group == *gpu_name && t.state == TaskState::Queued)
        .count();

    LaneSummary {
        background_group: bg_name.clone(),
        background_running,
        background_paused,
        background_queued,
        background_slots: bg_slots,
        priority_group: prio_name.to_string(),
        priority_active,
        priority_slots: prio_slots,
        gpu_group: gpu_name.clone(),
        gpu_active,
        gpu_queued,
        gpu_slots,
    }
}

pub fn format_status(status: &CombinedStatus, mut w: impl Write) -> Result<()> {
    match (&status.governor, status.governor_stale_seconds) {
        (Some(g), None) => {
            writeln!(w, "mode: {} ({})", g.mode, g.reason)?;
            if let Some(slots) = g.slots {
                writeln!(
                    w,
                    "background: {} running of {} slots, {} paused, {} queued",
                    g.running.unwrap_or(0),
                    slots,
                    g.paused.len(),
                    g.queued.unwrap_or(0)
                )?;
                let bg_gpu_note = if g.batch_gb >= 0.5
                    && g.running.unwrap_or(0) == 0
                    && status.lanes.as_ref().is_some_and(|l| l.gpu_active > 0)
                {
                    "includes background gpu; "
                } else {
                    ""
                };
                writeln!(
                    w,
                    "memory: batch {:.1} GB ({bg_gpu_note}ceiling {}), {:.1} GB available, batch stalled {:.1}%, machine stalled {:.1}%",
                    g.batch_gb,
                    g.memory_high.as_deref().unwrap_or("-"),
                    g.available_gb,
                    g.batch_stalled,
                    g.machine_stalled.unwrap_or(0.0)
                )?;
                if !g.evicted.is_empty() {
                    writeln!(
                        w,
                        "evicted (stashed until memory recovers): {:?}",
                        g.evicted
                    )?;
                }
            }
            if g.max_temp_c.is_some() || g.on_battery {
                let temp = g
                    .max_temp_c
                    .map(|t| format!("{t:.1}°C"))
                    .unwrap_or_else(|| "-".to_string());
                let power = if g.on_battery {
                    "battery (throttled)"
                } else {
                    "AC"
                };
                writeln!(w, "hardware: max temp {temp}, power {power}")?;
            }
        }
        (Some(g), Some(age)) => {
            writeln!(
                w,
                "daemon: stale ({} min old); last mode {} ({})",
                age / 60,
                g.mode,
                g.reason
            )?;
        }
        (None, _) => {
            writeln!(w, "daemon: not running (no status file yet)")?;
        }
    }

    if let Some(ref l) = status.lanes {
        writeln!(
            w,
            "lanes: {} {}/{} ({} queued) | {} {}/{} | {} {}/{} ({} queued)",
            l.background_group,
            l.background_running,
            l.background_slots,
            l.background_queued,
            l.priority_group,
            l.priority_active,
            l.priority_slots,
            l.gpu_group,
            l.gpu_active,
            l.gpu_slots,
            l.gpu_queued
        )?;
    }

    if !status.servers.is_empty() {
        let parts: Vec<String> = status
            .servers
            .iter()
            .map(|s| {
                let mem = if s.swap_mb >= 1.0 {
                    format!("{:.0}M+{:.0}M", s.memory_mb, s.swap_mb)
                } else {
                    format!("{:.0}M", s.memory_mb)
                };
                let ttl = s
                    .ttl_remaining_secs
                    .map(|r| format!("{} left", crate::serve::format_duration_short(r)))
                    .unwrap_or_else(|| "persist".to_string());
                let paused_tag = if s.paused {
                    if s.paused_reason.as_deref() == Some("game") {
                        " [paused: game]"
                    } else {
                        " [paused]"
                    }
                } else {
                    ""
                };
                match s.url.as_deref() {
                    Some(u) => format!("{} ({u}, {mem}, {ttl}){paused_tag}", s.name),
                    None => format!("{} ({mem}, {ttl}){paused_tag}", s.name),
                }
            })
            .collect();
        writeln!(
            w,
            "servers: {} active — {}",
            status.servers.len(),
            parts.join(" | ")
        )?;
    }

    match &status.override_active {
        Some(ov) => {
            let until = DateTime::<Utc>::from_timestamp(ov.until as i64, 0)
                .map(|dt| {
                    dt.with_timezone(&Local)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_else(|| ov.until.to_string());
            writeln!(w, "override: {} until {until}", ov.mode)?;
        }
        None => writeln!(w, "override: none (auto)")?,
    }

    for hint in &status.hints {
        writeln!(w, "hint: {hint}")?;
    }
    Ok(())
}

pub fn is_priority_dispatch_command(cmd_str: &str) -> bool {
    let trimmed = cmd_str.trim_start();
    let mut parts = trimmed.split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    let bin = first.rsplit('/').next().unwrap_or(first);
    if bin == "prio-run" {
        return true;
    }
    if bin == "jobshift" && parts.next() == Some("exec") && parts.take(4).any(|a| a == "--priority")
    {
        return true;
    }
    false
}

pub fn build_homepage_status<B: QueueBackend>(
    cfg: &Config,
    paths: &StatePaths,
    backend: &B,
    now: u64,
) -> HomepageStatus {
    let combined = build_status(cfg, paths, backend, now);
    let gov = combined.governor.as_ref();
    let lanes = combined.lanes.as_ref();

    let mode = gov
        .map(|g| g.mode.clone())
        .unwrap_or_else(|| "stopped".to_string());
    let running = lanes
        .map(|l| l.background_running)
        .or_else(|| gov.and_then(|g| g.running))
        .unwrap_or(0);
    let slots = gov
        .and_then(|g| g.slots)
        .or_else(|| lanes.map(|l| l.background_slots))
        .unwrap_or(0);
    let paused = lanes
        .map(|l| l.background_paused)
        .or_else(|| gov.map(|g| g.paused.len()))
        .unwrap_or(0);
    let queued = lanes
        .map(|l| l.background_queued)
        .or_else(|| gov.and_then(|g| g.queued))
        .unwrap_or(0);
    let evicted = gov.map(|g| g.evicted.len()).unwrap_or(0);

    let background = if paused > 0 {
        format!("{running}/{slots} ({paused} paused)")
    } else {
        format!("{running}/{slots}")
    };
    let priority = lanes
        .map(|l| format!("{}/{}", l.priority_active, l.priority_slots))
        .unwrap_or_else(|| format!("0/{}", cfg.groups.priority_slots));
    let gpu = lanes
        .map(|l| format!("{}/{}", l.gpu_active, l.gpu_slots))
        .unwrap_or_else(|| format!("0/{}", cfg.groups.gpu_slots));

    let vram_info = LinuxGpuProvider::new(cfg.gpu.clone()).vram();
    let (vram, vram_used_gb, vram_total_gb) = match vram_info {
        Some(v) => {
            let gb = 1024_f64 * 1024.0 * 1024.0;
            let used = ((v.used_bytes as f64 / gb) * 10.0).round() / 10.0;
            let total = ((v.total_bytes as f64 / gb) * 10.0).round() / 10.0;
            (
                format!("{used:.1} / {total:.1} GB"),
                Some(used),
                Some(total),
            )
        }
        None => ("—".to_string(), None, None),
    };

    let game_label = LinuxGameDetector::new(&cfg.game)
        .ok()
        .and_then(|det| {
            use crate::game::GameDetector;
            det.detect_game()
        })
        .map(|raw| {
            let first = raw.split_whitespace().next().unwrap_or(&raw);
            let normalized = first.replace('\\', "/");
            let name = normalized.rsplit('/').next().unwrap_or(first);
            format!("{name} running")
        })
        .unwrap_or_else(|| {
            let hold = game::GameHoldState::load(paths, &LinuxSystem.boot_id());
            if hold.is_active() {
                "Resuming jobs".to_string()
            } else {
                "No game".to_string()
            }
        });

    let updated = DateTime::<Utc>::from_timestamp(now as i64, 0)
        .map(|dt| dt.with_timezone(&Local).format("%H:%M").to_string())
        .unwrap_or_else(|| now.to_string());

    HomepageStatus {
        mode,
        background,
        running,
        slots,
        paused,
        queued,
        evicted,
        priority,
        gpu,
        vram,
        vram_used_gb,
        vram_total_gb,
        ram_available_gb: gov.map(|g| g.available_gb).unwrap_or(0.0),
        batch_mem_gb: gov.map(|g| g.batch_gb).unwrap_or(0.0),
        memory_high: gov
            .and_then(|g| g.memory_high.clone())
            .unwrap_or_else(|| "-".to_string()),
        machine_stalled_pct: gov.and_then(|g| g.machine_stalled).unwrap_or(0.0),
        game: game_label,
        updated,
    }
}

fn run_status_hook_if_due<B: QueueBackend>(
    hook: &crate::config::StatusHookConfig,
    cfg: &Config,
    paths: &StatePaths,
    backend: &B,
    now: u64,
    last_run: &mut u64,
) {
    if hook.export_json_path.is_none() && hook.export_html_path.is_none() && hook.command.is_none()
    {
        return;
    }
    if now.saturating_sub(*last_run) < hook.interval_seconds.max(5) {
        return;
    }
    *last_run = now;
    if let Some(ref dest) = hook.export_json_path {
        let res = match hook.format {
            StatusExportFormat::Standard => {
                let status = build_status(cfg, paths, backend, now);
                crate::config::write_json_atomic(dest, &status)
            }
            StatusExportFormat::Homepage => {
                let status = build_homepage_status(cfg, paths, backend, now);
                crate::config::write_json_atomic(dest, &status)
            }
        };
        if let Err(e) = res {
            eprintln!("jobshiftd: status hook json export failed: {e}");
        }
    }
    if let Some(ref dest) = hook.export_html_path {
        let page = crate::html::build_html_status(cfg, paths, backend, now);
        if let Err(e) = crate::config::write_text_atomic(dest, &page) {
            eprintln!("jobshiftd: status hook html export failed: {e}");
        }
    }
    if let Some(ref cmd) = hook.command {
        let res = Command::new("sh")
            .args(["-c", cmd])
            .envs(LinuxSystem::user_env())
            .output();
        if let Err(e) = res {
            eprintln!("jobshiftd: status hook command failed: {e}");
        }
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_priority_cpu_to_prio_group_and_wraps_command() -> Result<()> {
        let cfg = Config::default();
        let args = SubmitArgs {
            priority: true,
            class: None,
            order: None,
            after: vec![],
            vram: None,
            gpu: None,
            container: None,
            wait: false,
            follow: false,
            tail: None,
            group: "cpu".into(),
            label: "run-tests".into(),
            command: vec!["cargo".into(), "test".into()],
        };
        let req = plan_submission(&cfg, &args)?;
        assert_eq!(req.group, "prio");
        assert_eq!(req.command, "jobshift exec --priority -- cargo test");
        Ok(())
    }

    #[test]
    fn routes_priority_gpu_with_floor_priority_and_vram_flag() -> Result<()> {
        let cfg = Config::default();
        let args = SubmitArgs {
            priority: true,
            class: None,
            order: None,
            after: vec![42],
            vram: Some("6G".into()),
            gpu: Some("auto".into()),
            container: Some("tts-bakeoff".into()),
            wait: false,
            follow: false,
            tail: None,
            group: "gpu".into(),
            label: "ocr-now".into(),
            command: vec!["kraken".into(), "ocr".into()],
        };
        let req = plan_submission(&cfg, &args)?;
        assert_eq!(req.group, "gpu");
        assert_eq!(req.priority, Some(10));
        assert_eq!(req.after, vec![42]);
        assert_eq!(
            req.command,
            "jobshift exec --priority --vram 6G --gpu auto --container tts-bakeoff -- kraken ocr"
        );
        Ok(())
    }

    #[test]
    fn rejects_background_submission_into_prio_group() {
        let cfg = Config::default();
        let args = SubmitArgs {
            priority: false,
            class: Some(JobClass::Background),
            order: None,
            after: vec![],
            vram: None,
            gpu: None,
            container: None,
            wait: false,
            follow: false,
            tail: None,
            group: "prio".into(),
            label: "bad".into(),
            command: vec!["echo".into()],
        };
        assert!(plan_submission(&cfg, &args).is_err());
    }

    #[test]
    fn detects_priority_dispatch_commands() {
        assert!(is_priority_dispatch_command(
            "jobshift exec --priority -- cargo test"
        ));
        assert!(is_priority_dispatch_command(
            "/home/u/.local/bin/jobshift exec --priority -- cargo test"
        ));
        assert!(is_priority_dispatch_command("prio-run -- cargo test"));
        assert!(!is_priority_dispatch_command(
            "jobshift exec --vram 6G -- kraken"
        ));
        assert!(!is_priority_dispatch_command("echo hello"));
    }

    #[test]
    fn parses_trailing_commands_with_hyphen_flags_and_negative_priority() {
        use std::ffi::OsStr;

        let argv = [
            "submit",
            "--priority",
            "cpu",
            "run-tests",
            "--",
            "env",
            "FOO=1",
            "cargo",
            "test",
            "--nocapture",
        ]
        .map(OsStr::new);
        let cli = Cli::parse_from(&argv).unwrap();
        match cli.command {
            Some(Commands::Submit(s)) => {
                assert!(s.priority);
                assert_eq!(s.group, "cpu");
                assert_eq!(s.label, "run-tests");
                assert_eq!(s.command, ["env", "FOO=1", "cargo", "test", "--nocapture"]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let prio_argv = ["priority", "-5", "101", "102"].map(OsStr::new);
        let cli = Cli::parse_from(&prio_argv).unwrap();
        match cli.command {
            Some(Commands::Priority(p)) => {
                assert_eq!(p.level, -5);
                assert_eq!(p.ids, [101, 102]);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    fn make_task(
        id: usize,
        group: &str,
        state: TaskState,
        start: Option<&str>,
        end: Option<&str>,
        deps: Vec<usize>,
        result: Option<TaskResult>,
    ) -> Task {
        Task {
            id,
            group: group.to_string(),
            state,
            start: start.map(ToOwned::to_owned),
            end: end.map(ToOwned::to_owned),
            priority: 0,
            deps,
            label: format!("job-{id}"),
            command: "echo hi".to_string(),
            enqueue_at: None,
            result,
        }
    }

    #[test]
    fn active_filter_keeps_only_recent_failures_within_24h() {
        let now = DateTime::parse_from_rfc3339("2026-12-18T12:00:00Z")
            .unwrap()
            .timestamp() as u64;
        let snap = QueueSnapshot {
            tasks: vec![
                make_task(
                    13,
                    "cpu",
                    TaskState::Done,
                    Some("2026-12-10T10:00:00Z"),
                    Some("2026-12-10T10:05:00Z"),
                    vec![],
                    Some(TaskResult::Failed("1".into())),
                ),
                make_task(
                    207,
                    "gpu",
                    TaskState::Done,
                    Some("2026-12-16T11:00:00Z"),
                    Some("2026-12-16T11:05:00Z"),
                    vec![],
                    Some(TaskResult::Failed("1".into())),
                ),
                make_task(
                    300,
                    "cpu",
                    TaskState::Done,
                    Some("2026-12-18T10:00:00Z"),
                    Some("2026-12-18T10:05:00Z"),
                    vec![],
                    Some(TaskResult::Failed("1".into())),
                ),
                make_task(
                    301,
                    "cpu",
                    TaskState::Done,
                    Some("2026-12-18T11:00:00Z"),
                    Some("2026-12-18T11:02:00Z"),
                    vec![],
                    Some(TaskResult::Success),
                ),
                make_task(
                    302,
                    "cpu",
                    TaskState::Running,
                    Some("2026-12-18T11:30:00Z"),
                    None,
                    vec![],
                    None,
                ),
                make_task(303, "cpu", TaskState::Queued, None, None, vec![302], None),
            ],
            groups: Default::default(),
        };

        let (active, total) = filter_tasks_at(&snap, None, ListStateArg::Active, 50, now);
        assert_eq!(total, 3);
        let ids: Vec<usize> = active.iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![302, 303, 300]);

        let (failed, _) = filter_tasks_at(&snap, None, ListStateArg::Failed, 50, now);
        let failed_ids: Vec<usize> = failed.iter().map(|t| t.id).collect();
        assert_eq!(failed_ids, vec![300, 207, 13]);
    }

    #[test]
    fn format_task_table_shows_elapsed_time_deps_and_footer() -> Result<()> {
        let now = DateTime::parse_from_rfc3339("2026-12-18T12:00:00Z")
            .unwrap()
            .timestamp() as u64;
        let tasks = vec![
            make_task(
                10,
                "cpu",
                TaskState::Running,
                Some("2026-12-18T11:45:00Z"),
                None,
                vec![],
                None,
            ),
            make_task(11, "cpu", TaskState::Queued, None, None, vec![10, 9], None),
            make_task(
                12,
                "cpu",
                TaskState::Done,
                Some("2026-12-18T11:00:00Z"),
                Some("2026-12-18T11:02:30Z"),
                vec![],
                Some(TaskResult::Failed("1".into())),
            ),
        ];

        let mut buf = Vec::new();
        format_task_table_at(&tasks, now, &mut buf)?;
        format_list_footer(&tasks, 42, false, &mut buf)?;
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("TIME"));
        assert!(out.contains("DEPS"));
        assert!(out.contains("15m 00s"));
        assert!(out.contains("10,9"));
        assert!(out.contains("2m 30s"));
        assert!(out.contains("showing 3 of 42 matching tasks"));
        assert!(out.contains("-g GROUP"));
        Ok(())
    }

    #[test]
    fn compute_wait_outcome_propagates_task_exit_codes() -> Result<()> {
        let snap = QueueSnapshot {
            tasks: vec![
                make_task(
                    1,
                    "prio",
                    TaskState::Done,
                    None,
                    None,
                    vec![],
                    Some(TaskResult::Success),
                ),
                make_task(
                    2,
                    "prio",
                    TaskState::Done,
                    None,
                    None,
                    vec![],
                    Some(TaskResult::Failed("Failed:101".into())),
                ),
                make_task(
                    3,
                    "prio",
                    TaskState::Done,
                    None,
                    None,
                    vec![],
                    Some(TaskResult::Killed),
                ),
            ],
            groups: Default::default(),
        };
        let ok = compute_wait_outcome(&snap, &[1])?;
        assert!(ok.all_succeeded);
        assert_eq!(ok.exit_code, 0);

        let failed = compute_wait_outcome(&snap, &[2])?;
        assert!(!failed.all_succeeded);
        assert_eq!(failed.exit_code, 101);

        let killed = compute_wait_outcome(&snap, &[3])?;
        assert_eq!(killed.exit_code, 137);

        let mixed = compute_wait_outcome(&snap, &[1, 2])?;
        assert!(!mixed.all_succeeded);
        assert_eq!(mixed.exit_code, 1);
        Ok(())
    }
}
