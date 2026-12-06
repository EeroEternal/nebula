use clap::Parser;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    scheduler::run(scheduler::args::Args::parse()).await
}
