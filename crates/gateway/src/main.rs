use clap::Parser;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    gateway::run(gateway::args::Args::parse()).await
}
