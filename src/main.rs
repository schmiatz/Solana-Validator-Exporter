mod metrics;
mod solana;

use axum::routing::get;
use axum::Router;
use clap::Parser;
use env_logger::Env;
use log::info;
use metrics::collector;
use metrics::exporter::{metrics_handler, Metrics, ValidatorMetrics};
use prometheus_client::registry::Registry;
use serde::Deserialize;
use std::fs::File;
use std::io::BufReader;
use std::sync::Arc;

/// Default Validator Admission Ticket fee per epoch (SOL), per solana.com/upgrades/bls-pubkey-vat.
const DEFAULT_VAT_FEE_SOL: f64 = 0.8;

/// Prometheus exporter for solana validators
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
struct CliArgs {
    /// Path to config file
    #[arg(long)]
    config_file: String,
}

#[derive(Debug, Deserialize)]
struct Config {
    port: u16,
    /// VAT fee per epoch in SOL, used for `solana_vote_account_vat_epochs_covered`.
    /// Set to 0 to disable that metric.
    vat_fee_sol: Option<f64>,
    rpc_url_mainnet: Option<String>,
    rpc_url_testnet: Option<String>,
    rpc_url_devnet: Option<String>,
    mainnet_validators: Option<Vec<ValidatorAccount>>,
    mainnet_vote_account: Option<String>,
    mainnet_identity_account: Option<String>,
    testnet_validators: Option<Vec<ValidatorAccount>>,
    testnet_vote_account: Option<String>,
    testnet_identity_account: Option<String>,
    devnet_validators: Option<Vec<ValidatorAccount>>,
    devnet_vote_account: Option<String>,
    devnet_identity_account: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ValidatorAccount {
    vote_account: String,
    identity_account: String,
}

struct ValidatorConfig {
    network: &'static str,
    rpc_url: String,
    account: ValidatorAccount,
}

/// Validators for one network: the `<network>_validators` list, or else the legacy single
/// `<network>_vote_account` / `<network>_identity_account` pair.
fn network_validators(
    network: &'static str,
    rpc_url: &Option<String>,
    list: &Option<Vec<ValidatorAccount>>,
    vote: &Option<String>,
    identity: &Option<String>,
) -> Vec<ValidatorConfig> {
    let Some(rpc_url) = rpc_url else { return Vec::new() };
    let accounts = match (list, vote, identity) {
        (Some(list), _, _) => list.clone(),
        (None, Some(v), Some(i)) => vec![ValidatorAccount {
            vote_account: v.clone(),
            identity_account: i.clone(),
        }],
        _ => Vec::new(),
    };
    accounts
        .into_iter()
        .map(|account| ValidatorConfig {
            network,
            rpc_url: rpc_url.clone(),
            account,
        })
        .collect()
}

#[tokio::main]
async fn main() {
    env_logger::Builder::from_env(Env::default().default_filter_or("info")).init();
    let args = CliArgs::parse();
    let file = File::open(&args.config_file)
        .unwrap_or_else(|e| panic!("cannot open config file {}: {e}", args.config_file));
    let config: Config = serde_yaml::from_reader(BufReader::new(file)).expect("Error parsing yaml file");

    let c = &config;
    let validators: Vec<ValidatorConfig> = [
        network_validators("mainnet", &c.rpc_url_mainnet, &c.mainnet_validators, &c.mainnet_vote_account, &c.mainnet_identity_account),
        network_validators("testnet", &c.rpc_url_testnet, &c.testnet_validators, &c.testnet_vote_account, &c.testnet_identity_account),
        network_validators("devnet", &c.rpc_url_devnet, &c.devnet_validators, &c.devnet_vote_account, &c.devnet_identity_account),
    ]
    .into_iter()
    .flatten()
    .collect();

    if validators.is_empty() {
        panic!("At least one complete validator configuration (RPC URL, vote account, and identity account) must be provided");
    }

    let vat_fee_lamports = (config.vat_fee_sol.unwrap_or(DEFAULT_VAT_FEE_SOL) * 1e9).max(0.0) as u64;
    info!("Starting exporter with {} validator(s)", validators.len());

    let metrics = Arc::new(Metrics::default());
    let mut registry = Registry::default();
    metrics.register(&mut registry);

    let mut all_handles = Vec::new();
    for v in validators {
        info!("Collecting metrics for {} validator {}", v.network, v.account.vote_account);
        let client = Arc::new(
            solana::validator::SolanaClient::new(&v.rpc_url, &v.account.identity_account, &v.account.vote_account)
                .unwrap_or_else(|e| panic!("invalid validator config: {e}")),
        );
        let m = ValidatorMetrics::new(metrics.clone(), v.network, &v.account.vote_account);
        all_handles.push(m.clone());

        let (c, mm) = (client.clone(), m.clone());
        collector::supervise(format!("main[{}]", v.account.vote_account), move || {
            collector::run_main_loop(c.clone(), mm.clone(), vat_fee_lamports)
        });
        let (c, mm) = (client, m);
        collector::supervise(format!("rewards[{}]", v.account.vote_account), move || {
            collector::run_rewards_loop(c.clone(), mm.clone())
        });
    }
    collector::supervise("price".to_string(), move || collector::run_price_loop(all_handles.clone()));

    let router = Router::new()
        .route("/metrics", get(metrics_handler))
        .with_state(Arc::new(registry));

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", config.port))
        .await
        .unwrap_or_else(|e| panic!("cannot bind port {}: {e}", config.port));
    axum::serve(listener, router).await.unwrap();
}
