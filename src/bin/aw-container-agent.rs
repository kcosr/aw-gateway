use aw_gateway::agent;
use aw_gateway::cli::{AgentArgs, AgentCommand, AgentConfigCommand};
use aw_gateway::logging;
use aw_gateway::paths;
use clap::Parser;

fn main() -> anyhow::Result<()> {
    let limits = aw_gateway::process_security::suppress_process_dumps()?;
    let args = AgentArgs::parse();
    let hard_limit = limits.validate(&args.preserve_core_for)?;
    anyhow::ensure!(
        args.preserve_core_for.is_empty() || matches!(args.command, None | Some(AgentCommand::Run)),
        "--preserve-core-for is only valid when running the agent"
    );
    if let Some(AgentCommand::Service(service)) = args.command {
        return aw_gateway::service_enablement::run_service_command(service);
    }
    let config_path = (!matches!(
        &args.command,
        Some(AgentCommand::Config(AgentConfigCommand::Init(_)))
    ))
    .then(|| paths::agent_config_path(args.config.clone()));
    let _logging = logging::init_agent(config_path.as_deref(), args.log_level.as_deref())?;
    agent::run(args, hard_limit)
}
