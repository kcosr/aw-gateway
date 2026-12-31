use aw_gateway::{cli::GatewayArgs, gateway};
use clap::Parser;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    gateway::run(GatewayArgs::parse()).await
}
