use std::io::{self, Write};

use chrono::Utc;
use clap::Parser;
use dotenvy::dotenv;
use tavily_hikari::rebase_current_month_business_quota;

#[derive(Debug, Parser)]
#[command(
    author,
    version,
    about = "Rebase current UTC month quota counters from charged credits"
)]
struct Cli {
    /// PostgreSQL connection string of the database to rewrite.
    #[arg(long, env = "PROXY_DATABASE_URL", hide_env_values = true)]
    database_url: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    dotenv().ok();
    let cli = Cli::parse();
    let report = rebase_current_month_business_quota(&cli.database_url, Utc::now()).await?;

    serde_json::to_writer_pretty(io::stdout(), &report)?;
    io::stdout().write_all(b"\n")?;

    Ok(())
}
