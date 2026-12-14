use anyhow::{Context, Result};
use aws_config::BehaviorVersion;
use email_address::EmailAddress;
use hndigest::storage::{LambdaStorage, Storage};
use hndigest::strategies::DigestStrategy;
use hndigest::types::Subscriber;
use std::env;
use std::str::FromStr;
use std::sync::Arc;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: cargo run --bin add-subscriber <email> [strategy]");
        eprintln!(
            "Example: DYNAMODB_TABLE=HNDigest-staging cargo run --bin add-subscriber test@example.com TOP_N#10"
        );
        std::process::exit(1);
    }

    let email = EmailAddress::from_str(&args[1]).context("Invalid email address")?;
    let strategy_str = if args.len() > 2 { &args[2] } else { "TOP_N#10" };
    let strategy = DigestStrategy::from_str(strategy_str).context("Invalid strategy")?;

    let dynamodb_table =
        env::var("DYNAMODB_TABLE").context("DYNAMODB_TABLE environment variable must be set")?;

    println!("Initializing DynamoDB client...");
    let config = aws_config::load_defaults(BehaviorVersion::latest()).await;
    let dynamodb_client = hndigest::outbound::dynamodb_client(&config);
    let storage_adapter = Arc::new(LambdaStorage::new(dynamodb_client, dynamodb_table));

    println!("Creating subscriber for {}", email);
    let subscriber = Subscriber::new(email, strategy);
    storage_adapter.upsert_subscriber(&subscriber).await?;

    println!("Successfully added subscriber:");
    println!("  Email: {}", subscriber.email);
    println!("  Strategy: {}", subscriber.strategy);
    println!("  Unsubscribe Token: {}", subscriber.unsubscribe_token);

    Ok(())
}
