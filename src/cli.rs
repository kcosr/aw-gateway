use clap::{Args, Parser, Subcommand};
use std::ffi::OsString;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "aw-gateway",
    version,
    about = "AW Gateway for containers and remote build sessions",
    disable_help_subcommand = true
)]
pub struct GatewayArgs {
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    #[arg(long, global = true)]
    pub context: Vec<String>,

    #[arg(long = "context-file", global = true)]
    pub context_files: Vec<PathBuf>,

    #[arg(long, env = "AW_GATEWAY_LOG_LEVEL", global = true)]
    pub log_level: Option<String>,

    #[command(subcommand)]
    pub command: Option<GatewayCommand>,
}

#[derive(Debug, Subcommand)]
pub enum GatewayCommand {
    #[command(subcommand)]
    Config(GatewayConfigCommand),
    Connect(ConnectArgs),
    /// Start or reuse a target. For a Modal session use --json to capture the ID.
    Up(UpArgs),
    /// Own one fresh container and serve its configured process profiles on a local socket.
    Owner(OwnerArgs),
    /// Run argv after --. A Modal target requires an existing --session-id.
    Run(RunArgs),
    /// Copy a file or tree between the host and TARGET:/absolute/path.
    Cp(CopyArgs),
    /// Open a shell on a container target.
    Shell(ShellArgs),
    #[command(subcommand)]
    Launch(LaunchCommand),
    Launches(LaunchesArgs),
    /// Stop a container or terminate a Modal session and discard its files.
    Stop(StopArgs),
    /// Remove a container or terminate a Modal session and discard its files.
    Remove(RemoveArgs),
    /// Recover interrupted container cleanup or Modal session operations.
    Reconcile(ReconcileArgs),
    /// Show lifecycle state and any recorded resource selection.
    Status(StatusArg),
    /// List configured targets, resource choices and defaults.
    Targets(TargetsArgs),
    Http,
    #[cfg(feature = "peer")]
    /// Read the retained output of a peer command.
    Logs {
        #[command(flatten)]
        operation: PeerOperation,
        /// Resume at a byte offset shown by a previous reader.
        #[arg(long, default_value_t = 0)]
        after: u64,
        /// Follow until the command exits.
        #[arg(long)]
        follow: bool,
    },
    #[cfg(feature = "peer")]
    /// Cancel an active peer operation and discard its entire guest and files.
    Cancel(PeerOperation),
    SetDefault(SetDefaultArgs),
    ShowDefault,
    ResetDefault,
    AddKey(AddKeyArgs),
    AddHostKey(AddHostKeyArgs),
    AddContainerKey(AddContainerKeyArgs),
    Help,
    ClientConfig(ClientConfigArgs),
    ClientBundle(ClientBundleArgs),
}

#[derive(Debug, Args)]
#[command(
    after_help = "Use a trailing / to put the source name inside an existing directory.\nEphemeral targets require --session-id. The guest needs Python 3.9+."
)]
pub struct CopyArgs {
    /// Select an existing Modal session or an explicit ephemeral container.
    #[arg(long)]
    pub session_id: Option<String>,

    /// Use fast gzip compression for the transfer.
    #[arg(long)]
    pub compress: bool,

    /// Exclude a pattern inside a directory source. Repeat for more rules.
    #[arg(long, value_name = "PATTERN")]
    pub exclude: Vec<String>,

    /// Read exclusions from a local UTF-8 file. Repeat for more files.
    #[arg(long, value_name = "FILE")]
    pub exclude_from: Vec<String>,

    /// On directory uploads, omit .git and apply in-tree .gitignore files.
    #[arg(long)]
    pub gitignore: bool,

    pub source: String,
    pub destination: String,
}

#[derive(Debug, Subcommand)]
pub enum GatewayConfigCommand {
    Validate,
    Paths(ConfigPathsArgs),
}

#[derive(Debug, Args)]
pub struct ConfigPathsArgs {
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Subcommand)]
pub enum AgentConfigCommand {
    Validate,
    Init(InitArgs),
}

#[derive(Debug, Args)]
pub struct InitArgs {
    pub path: Option<PathBuf>,

    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Args, Clone)]
pub struct TargetArg {
    pub target: Option<String>,
}

#[derive(Debug, Args, Clone)]
pub struct ConnectArgs {
    pub target: Option<String>,

    #[arg(long)]
    pub session_id: Option<String>,
}

#[derive(Debug, Args)]
#[command(group(clap::ArgGroup::new("scope").args(["target", "all"]).required(true)))]
pub struct ReconcileArgs {
    /// Inspect recorded instances for this target only.
    pub target: Option<String>,

    /// Inspect recorded instances across the selected configuration.
    #[arg(long)]
    pub all: bool,

    /// Report decisions without changing instances or records.
    #[arg(long)]
    pub dry_run: bool,

    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args, Clone)]
pub struct StatusArg {
    #[cfg(feature = "peer")]
    /// Read the saved result of one peer operation.
    #[arg(long)]
    pub operation_id: Option<String>,

    pub target: Option<String>,

    #[arg(long)]
    pub all: bool,

    #[arg(long)]
    pub json: bool,

    #[arg(long)]
    pub session_id: Option<String>,
}

#[derive(Debug, Args, Clone)]
#[command(after_help = "Use targets --json to see resource choices and defaults.
Repeat the same --var pairs on retries. Existing instances keep their resources.
Use a fresh --session-id for each ephemeral job. Omit it for fixed containers.
Container restarts preserve limits. Removal can discard files. After removal,
automatic container creation uses defaults or fails for a required choice.")]
pub struct UpArgs {
    /// Supply the exact configured target name with --var.
    pub target: Option<String>,

    /// Choose a resource at creation or check an existing choice. Repeat as needed.
    #[arg(long = "var", value_name = "NAME=VALUE")]
    pub vars: Vec<String>,

    #[arg(long)]
    pub json: bool,

    #[arg(long)]
    pub session_id: Option<String>,
}

#[derive(Debug, Args, Clone)]
pub struct TargetsArgs {
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct OwnerArgs {
    pub target: String,
    #[arg(long)]
    pub session_id: String,
}

#[derive(Debug, Args)]
pub struct StopArgs {
    pub target: Option<String>,

    #[arg(long)]
    pub session_id: Option<String>,
}

#[derive(Debug, Args)]
pub struct RemoveArgs {
    pub target: Option<String>,

    #[arg(long)]
    pub session_id: Option<String>,
}

#[derive(Debug, Args)]
pub struct SetDefaultArgs {
    pub target_or_image: Option<String>,

    #[arg(long)]
    pub reset: bool,
}

#[derive(Debug, Args)]
pub struct AddKeyArgs {
    pub target: Option<String>,

    #[arg(long)]
    pub public_key: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct AddHostKeyArgs {
    #[arg(long)]
    pub public_key: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct AddContainerKeyArgs {
    pub target: Option<String>,

    #[arg(long)]
    pub public_key: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    #[cfg(feature = "peer")]
    /// Submit work under this unique peer operation ID.
    #[arg(long)]
    pub operation_id: Option<String>,

    #[cfg(feature = "peer")]
    /// Return after the peer accepts the operation.
    #[arg(long)]
    pub detach: bool,

    #[cfg(feature = "peer")]
    #[arg(long, requires = "detach")]
    pub json: bool,

    pub target: Option<String>,

    #[arg(long)]
    pub session_id: Option<String>,

    #[arg(long)]
    pub cwd: Option<String>,

    #[arg(last = true)]
    pub command: Vec<String>,
}

#[derive(Debug, Args)]
pub struct ShellArgs {
    pub target: Option<String>,

    #[arg(long)]
    pub session_id: Option<String>,

    #[arg(long)]
    pub cwd: Option<String>,

    #[arg(last = true)]
    pub args: Vec<String>,
}

#[derive(Debug, Args)]
pub struct LaunchesArgs {
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Subcommand)]
pub enum LaunchCommand {
    Show(LaunchShowArgs),
    #[command(external_subcommand)]
    Run(Vec<OsString>),
}

#[derive(Debug, Args)]
pub struct LaunchShowArgs {
    pub name: String,

    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct ClientConfigArgs {
    pub target: Option<String>,

    #[arg(long)]
    pub identity_file: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct ClientBundleArgs {
    pub target: Option<String>,

    #[arg(long)]
    pub identity_file: Option<PathBuf>,

    #[arg(long)]
    pub rotate_key: bool,
}

#[derive(Debug, Parser)]
#[command(
    name = "aw-container-agent",
    version,
    about = "In-container AW Gateway supervisor"
)]
pub struct AgentArgs {
    /// Keep the inherited hard core limit for these services. Must come first.
    #[arg(long, action = clap::ArgAction::Set, value_delimiter = ',', value_name = "NAME[,NAME...]")]
    pub preserve_core_for: Vec<String>,

    #[arg(long, env = "AW_CONTAINER_AGENT_CONFIG", global = true)]
    pub config: Option<PathBuf>,

    #[arg(long, env = "AW_CONTAINER_AGENT_LOG_LEVEL", global = true)]
    pub log_level: Option<String>,

    #[command(subcommand)]
    pub command: Option<AgentCommand>,
}

#[derive(Debug, Subcommand)]
pub enum AgentCommand {
    #[command(subcommand)]
    Config(AgentConfigCommand),
    /// Inspect and change saved service preferences; changes take effect on the next agent poll.
    Service(ServiceArgs),
    Run,
}

#[derive(Debug, Parser)]
#[command(
    name = "aw-container-bootstrap",
    version,
    about = "In-container AW Gateway bootstrap entrypoint"
)]
pub struct BootstrapArgs {
    /// Keep the inherited hard core limit for these services. Must come first.
    #[arg(long, action = clap::ArgAction::Set, value_delimiter = ',', value_name = "NAME[,NAME...]")]
    pub preserve_core_for: Vec<String>,

    #[arg(long, env = "AW_CONTAINER_AGENT_CONFIG", global = true)]
    pub config: Option<PathBuf>,

    #[arg(long, env = "AW_CONTAINER_BOOTSTRAP_CONFIG", global = true)]
    pub bootstrap_config: Option<PathBuf>,

    #[arg(long, env = "AW_CONTAINER_AGENT_LOG_LEVEL", global = true)]
    pub log_level: Option<String>,
}

#[derive(Debug, Args)]
pub struct ServiceArgs {
    /// Public catalog published by the running agent.
    #[arg(long, global = true, default_value = crate::service_enablement::DEFAULT_SERVICE_CATALOG)]
    pub catalog: PathBuf,

    #[command(subcommand)]
    pub command: ServiceCommand,
}

#[derive(Debug, Subcommand)]
pub enum ServiceCommand {
    /// List available services and their saved preferences, not process health.
    List,
    /// Inspect the saved preference, not whether the service is running.
    Status { name: String },
    /// Save an enabled preference; does not start a stopped container.
    Enable { name: String },
    /// Save a disabled preference; the agent stops the service on its next poll.
    Disable { name: String },
}

#[cfg(feature = "peer")]
#[derive(Debug, Args)]
pub struct PeerOperation {
    pub target: String,
    #[arg(long)]
    pub session_id: String,
    #[arg(long)]
    pub operation_id: String,
}
