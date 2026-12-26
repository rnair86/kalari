use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "kalari",
    version,
    about = "Lightweight local runtime for coding agent MCP tools and skills"
)]
struct Cli {}

fn main() {
    let _cli = Cli::parse();
}
