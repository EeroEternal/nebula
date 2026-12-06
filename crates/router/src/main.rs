use clap::Parser;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    router::server::run(router::args::Args::parse()).await
}
