//! Command-line surface, mirroring uwsm's argparse tree except for the omitted
//! compositor selector. See `docs/commands.md`.

use clap::{Args, Parser, Subcommand, ValueEnum};

/// Top-level CLI.
#[derive(Parser, Debug)]
#[command(
    name = "wsmr",
    version,
    about = "Wayland Session Manager in Rust (a uwsm port)"
)]
pub struct Cli {
    /// Subcommand to run.
    #[command(subcommand)]
    pub command: Command,
}

/// Top-level subcommands.
#[derive(Subcommand, Debug)]
pub enum Command {
    /// Start a Wayland compositor session.
    Start(StartArgs),
    /// Stop the running compositor session.
    Stop(StopArgs),
    /// Export variables and signal readiness (run by the compositor).
    Finalize(FinalizeArgs),
    /// Launch an application as a scope/service unit.
    App(AppArgs),
    /// Session state checks.
    Check(CheckArgs),
    /// Internal helpers (invoked by the systemd user manager).
    Aux(AuxArgs),
}

/// Where unit files are written.
///
/// Canonical values are `run`/`home`, matching uwsm's `-U {run,home}`
/// exactly; `runtime` is kept as an alias for wsmr's own prior spelling.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rung {
    /// `$XDG_RUNTIME_DIR/systemd/user`.
    #[value(name = "run", alias = "runtime")]
    Runtime,
    /// `$XDG_CONFIG_HOME/systemd/user`.
    Home,
}

/// Type of unit launched apps run as.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppUnitType {
    /// Run in the caller's lifecycle as a `.scope`.
    Scope,
    /// Run as a managed `.service`.
    Service,
}

/// What to silence on launched apps.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Silence {
    /// Silence stdout.
    Out,
    /// Silence stderr.
    Err,
    /// Silence both.
    Both,
}

/// `start` arguments.
#[derive(Args, Debug)]
pub struct StartArgs {
    /// Only (re)generate unit files, then exit.
    #[arg(short = 'o', long = "only-generate")]
    pub only_generate: bool,
    /// Dry run: show what would happen without doing it.
    #[arg(short = 'n', long = "dry-run")]
    pub dry_run: bool,
    /// Compositor display name (metadata).
    #[arg(short = 'N', long = "name")]
    pub wm_name: Option<String>,
    /// Compositor description (metadata).
    #[arg(short = 'C', long = "comment")]
    pub wm_comment: Option<String>,
    /// Colon-separated desktop names (sets XDG_CURRENT_DESKTOP).
    #[arg(short = 'D', long = "desktop-names")]
    pub desktop_names: Option<String>,
    /// Append `-D` names to other sources (the default; opposite of `-e`).
    #[arg(
        short = 'a',
        long = "append",
        conflicts_with = "desktop_names_exclusive"
    )]
    pub desktop_names_append: bool,
    /// Use `-D` names exclusively, discarding other sources.
    #[arg(short = 'e', long = "exclusive")]
    pub desktop_names_exclusive: bool,
    /// Hardcode the resolved compositor path (with path) into the unit.
    #[arg(short = 'F', long = "hardcode")]
    pub hardcode: bool,
    /// Where to write generated unit files (default: `run`, or `$UWSM_UNIT_RUNG`).
    #[arg(short = 'U', long = "unit-rung")]
    pub unit_rung: Option<Rung>,
    /// Do not generate tweak drop-ins.
    #[arg(short = 't', long = "no-tweaks", conflicts_with = "tweaks")]
    pub no_tweaks: bool,
    /// Generate tweak drop-ins (default; explicit opposite of `-t`).
    #[arg(short = 'T', long = "tweaks")]
    pub tweaks: bool,
    /// Seconds to wait for system graphical.target and warn if timed out
    /// (negative disables).
    #[arg(
        short = 'g',
        value_name = "S",
        default_value_t = 60,
        allow_negative_numbers = true,
        conflicts_with = "gst_abort_seconds"
    )]
    pub gst_warn_seconds: i64,
    /// Seconds to wait for system graphical.target and abort if timed out
    /// (takes precedence over `-g`; negative disables).
    #[arg(short = 'G', value_name = "S", default_value_t = -1, allow_negative_numbers = true, conflicts_with = "gst_warn_seconds")]
    pub gst_abort_seconds: i64,
    /// Compositor command (or wayland-sessions entry) and its arguments.
    #[arg(
        required = true,
        trailing_var_arg = true,
        num_args = 1..,
        value_name = "COMPOSITOR [ARGS...]"
    )]
    pub wm_cmdline: Vec<String>,
}

/// `stop` arguments.
#[derive(Args, Debug)]
pub struct StopArgs {
    /// Dry run.
    #[arg(short = 'n', long = "dry-run")]
    pub dry_run: bool,
    /// Also remove unit files: all, or only matching mark(s) — compositor
    /// ID, `tweaks`, `generic` — as a comma-separated list.
    #[arg(short = 'r', long = "remove", num_args = 0..=1, default_missing_value = "")]
    pub remove: Option<String>,
    /// Which rung to remove units from (default: `run`, or `$UWSM_UNIT_RUNG`).
    #[arg(short = 'U', long = "unit-rung")]
    pub unit_rung: Option<Rung>,
}

/// `finalize` arguments.
#[derive(Args, Debug)]
pub struct FinalizeArgs {
    /// Additional variable names to export.
    #[arg(value_name = "VAR")]
    pub env_names: Vec<String>,
}

/// `app` arguments.
#[derive(Args, Debug)]
pub struct AppArgs {
    /// Target slice: `none`, `a` (app), `b` (background), `s` (session) or `custom.slice`.
    #[arg(
        short = 's',
        long = "slice",
        default_value = "a",
        value_name = "{none,a,b,s,custom.slice}"
    )]
    pub slice_name: String,
    /// Unit type (overridable by `$UWSM_APP_UNIT_TYPE`).
    #[arg(
        short = 't',
        long = "type",
        env = "UWSM_APP_UNIT_TYPE",
        default_value = "scope"
    )]
    pub app_unit_type: AppUnitType,
    /// Do not insert desktop name substring into generated unit name.
    #[arg(short = 'x', long = "no-desktop", conflicts_with = "with_desktop")]
    pub no_desktop: bool,
    /// Insert desktop name substring into generated unit name (default).
    #[arg(short = 'X', long = "with-desktop")]
    pub with_desktop: bool,
    /// Launch in a terminal.
    #[arg(short = 'T', long = "terminal")]
    pub terminal: bool,
    /// Application name (unit name fragment).
    #[arg(short = 'a', long = "app-name")]
    pub app_name: Option<String>,
    /// Explicit unit name.
    #[arg(short = 'u', long = "unit-name")]
    pub unit_name: Option<String>,
    /// Unit description.
    #[arg(short = 'd', long = "description")]
    pub unit_description: Option<String>,
    /// Pass a unit property assignment (repeatable).
    #[arg(
        short = 'p',
        long = "property",
        alias = "unit-property",
        value_name = "Property=value"
    )]
    pub unit_properties: Vec<String>,
    /// Silence stdout, stderr, or both.
    #[arg(short = 'S', long = "silent")]
    pub silent: Option<Silence>,
    /// Command (or desktop entry `id[:action]`) and its arguments.
    #[arg(trailing_var_arg = true, num_args = 0.., value_name = "CMD [ARGS...]")]
    pub cmdline: Vec<String>,
}

/// `check` arguments.
#[derive(Args, Debug)]
pub struct CheckArgs {
    /// Which check to run.
    #[command(subcommand)]
    pub what: CheckCmd,
}

/// `check` subcommands.
#[derive(Subcommand, Debug)]
pub enum CheckCmd {
    /// Whether a compositor / graphical session is active.
    IsActive(IsActiveArgs),
    /// Whether a compositor may be started in this context.
    MayStart(MayStartArgs),
}

/// `check is-active` arguments.
#[derive(Args, Debug)]
pub struct IsActiveArgs {
    /// Verbose output.
    #[arg(short = 'v', long = "verbose")]
    pub verbose: bool,
    /// Optional specific compositor id to check.
    #[arg(value_name = "WM")]
    pub wm: Option<String>,
}

/// `check may-start` arguments (accepts both upstream `uwsm` positional VT /
/// `-i`/`-r`/`-g` syntax and `wsmr`'s `--vtnr`/`-l`/`--allow-remote`/`--gst-seconds`).
#[derive(Args, Debug)]
pub struct MayStartArgs {
    /// Verbose output (report all failed checks).
    #[arg(short = 'v', long = "verbose", conflicts_with = "quiet")]
    pub verbose: bool,
    /// Suppress non-fatal output.
    #[arg(short = 'q', long = "quiet")]
    pub quiet: bool,
    /// Skip the "in a login shell" check.
    #[arg(short = 'i', visible_short_alias = 'l', long = "no-login")]
    pub no_login: bool,
    /// Allowed VT number(s) (default 1); use `0` to disable VT checks.
    #[arg(value_name = "N", conflicts_with = "vtnr_flag")]
    pub vtnr: Vec<u32>,
    /// Allowed VT number(s), comma-separated (alias for positional `N`).
    #[arg(long = "vtnr", value_delimiter = ',', num_args = 1..)]
    pub vtnr_flag: Vec<u32>,
    /// Allow starting in a remote session.
    #[arg(short = 'r', long = "allow-remote")]
    pub allow_remote: bool,
    /// Seconds to wait for the system graphical.target (0 or negative = skip).
    #[arg(
        short = 'g',
        long = "gst-seconds",
        value_name = "S",
        default_value_t = 60,
        allow_negative_numbers = true
    )]
    pub gst_seconds: i64,
}

/// `aux` arguments.
#[derive(Args, Debug)]
pub struct AuxArgs {
    /// Which internal action to run.
    #[command(subcommand)]
    pub action: AuxAction,
}

/// `aux` internal actions (only run by the systemd user manager).
#[derive(Subcommand, Debug)]
pub enum AuxAction {
    /// Prepare the activation environment (env-preloader service).
    PrepareEnv(AuxIdArgs),
    /// Clean up the activation environment (ExecStopPost).
    CleanupEnv,
    /// Exec the compositor with the autoready watcher.
    Exec(AuxIdArgs),
    /// Internal: readiness watcher spawned by `aux exec`.
    #[command(hide = true)]
    Readiness(AuxIdArgs),
    /// Wait for a PID to exit.
    Waitpid(WaitpidArgs),
    /// Wait for variables to appear in the activation environment.
    Waitenv(WaitenvArgs),
    /// Fast application argument generator daemon.
    AppDaemon,
}

/// Arguments for `aux prepare-env` / `aux exec`.
#[derive(Args, Debug)]
pub struct AuxIdArgs {
    /// Colon-separated desktop names (used by prepare-env).
    #[arg(short = 'D', long = "desktop-names")]
    pub desktop_names: Option<String>,
    /// Treat `-D` names as exclusive.
    #[arg(short = 'e', long = "exclusive")]
    pub desktop_names_exclusive: bool,
    /// Compositor display name.
    #[arg(short = 'N', long = "name")]
    pub wm_name: Option<String>,
    /// Compositor description.
    #[arg(short = 'C', long = "comment")]
    pub wm_comment: Option<String>,
    /// Compositor id.
    #[arg(value_name = "WM_ID")]
    pub wm_id: String,
    /// Optional raw command line.
    #[arg(trailing_var_arg = true, num_args = 0..)]
    pub wm_cmdline: Vec<String>,
}

/// Arguments for `aux waitpid`.
#[derive(Args, Debug)]
pub struct WaitpidArgs {
    /// PID to wait on.
    #[arg(value_name = "PID")]
    pub pid: i32,
}

/// Arguments for `aux waitenv`.
#[derive(Args, Debug)]
pub struct WaitenvArgs {
    /// Variable names to wait for (in addition to WAYLAND_DISPLAY).
    #[arg(value_name = "VAR")]
    pub env_names: Vec<String>,
}
