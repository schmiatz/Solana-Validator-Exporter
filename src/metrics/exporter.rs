use crate::solana::validator::{StakeState, VoteOverview};
use axum::body::Body;
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use prometheus_client::encoding::text::encode;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

type FloatGauge = Gauge<f64, AtomicU64>;

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct MethodLabels {
    pub network: String,
    pub vote_account: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct StakeLabels {
    pub network: String,
    pub stake_type: String,
    pub vote_account: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct BlockLabels {
    pub network: String,
    pub block_type: String,
    pub vote_account: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct SourceLabels {
    pub network: String,
    pub vote_account: String,
    pub method: String,
}

/// All metric families. Created and registered exactly once, shared by every validator
/// (registering the same name once per validator produces duplicate families that
/// Prometheus refuses to parse).
#[derive(Default)]
pub struct Metrics {
    slot: Family<MethodLabels, Gauge>,
    epoch: Family<MethodLabels, Gauge>,
    epoch_progress: Family<MethodLabels, Gauge>,
    stake: Family<StakeLabels, Gauge>,
    identity_balance: Family<MethodLabels, Gauge>,
    vote_account_balance: Family<MethodLabels, Gauge>,
    vat_epochs_covered: Family<MethodLabels, FloatGauge>,
    blocks: Family<BlockLabels, Gauge>,
    jito_tips: Family<MethodLabels, Gauge>,
    usd_price: Family<MethodLabels, Gauge>,
    epoch_block_rewards: Family<MethodLabels, Gauge>,
    last_block_rewards: Family<MethodLabels, Gauge>,
    ms_to_next_slot: Family<MethodLabels, Gauge>,
    vote_credits_earned: Family<MethodLabels, Gauge>,
    vote_credits_performance: Family<MethodLabels, FloatGauge>,
    vote_credits_performance_rank: Family<MethodLabels, Gauge>,
    vote_lag_slots: Family<MethodLabels, Gauge>,
    delinquent: Family<MethodLabels, Gauge>,
    active_validators: Family<MethodLabels, Gauge>,
    last_success: Family<SourceLabels, FloatGauge>,
    rpc_errors: Family<SourceLabels, Counter>,
}

impl Metrics {
    pub fn register(&self, r: &mut Registry) {
        r.register("solana_slot", "Finalized slot of the cluster", self.slot.clone());
        r.register("solana_epoch", "Current epoch", self.epoch.clone());
        r.register("solana_epoch_progress", "Epoch progress (x10000)", self.epoch_progress.clone());
        r.register("solana_stake", "Stake delegated to the vote account (lamports / account counts)", self.stake.clone());
        r.register("solana_identity_balance", "Identity balance (lamports)", self.identity_balance.clone());
        r.register("solana_vote_account_balance", "Vote account balance (lamports)", self.vote_account_balance.clone());
        r.register(
            "solana_vote_account_vat_epochs_covered",
            "Epochs of Validator Admission Ticket fees covered by the vote account balance above rent-exempt minimum",
            self.vat_epochs_covered.clone(),
        );
        r.register("solana_blocks", "Block production for the current epoch", self.blocks.clone());
        r.register("solana_jito_tips", "Jito tip distribution account balance for the current epoch (lamports)", self.jito_tips.clone());
        r.register("solana_usd_price", "SOL/USD price (x1e5)", self.usd_price.clone());
        r.register("solana_epoch_block_rewards", "Sum of block fee rewards this epoch (lamports)", self.epoch_block_rewards.clone());
        r.register("solana_last_block_rewards", "Average of the last 4 non-zero block fee rewards (lamports)", self.last_block_rewards.clone());
        r.register("solana_ms_to_next_slot", "Milliseconds until the next leader slot (-1 if none left this epoch)", self.ms_to_next_slot.clone());
        r.register("solana_vote_credits_earned", "Vote credits earned in the current epoch (stake-weighted since Alpenglow)", self.vote_credits_earned.clone());
        r.register(
            "solana_vote_credits_performance",
            "Credits per stake relative to the cluster average for the current epoch (1.0 = cluster average)",
            self.vote_credits_performance.clone(),
        );
        r.register(
            "solana_vote_credits_performance_rank",
            "Rank by credits per stake among non-delinquent staked validators (1 = best, 0 = unknown)",
            self.vote_credits_performance_rank.clone(),
        );
        r.register("solana_vote_lag_slots", "Finalized slot minus last voted slot", self.vote_lag_slots.clone());
        r.register("solana_delinquent", "1 if the vote account is delinquent", self.delinquent.clone());
        r.register("solana_active_validators", "Non-delinquent vote accounts with stake", self.active_validators.clone());
        r.register(
            "solana_exporter_last_success_timestamp",
            "Unix time of the last successful fetch per data source",
            self.last_success.clone(),
        );
        r.register("solana_exporter_rpc_errors", "Failed fetches per data source", self.rpc_errors.clone());
    }
}

/// Handle for writing one validator's metrics.
#[derive(Clone)]
pub struct ValidatorMetrics {
    m: Arc<Metrics>,
    labels: MethodLabels,
}

impl ValidatorMetrics {
    pub fn new(m: Arc<Metrics>, network: &str, vote_account: &str) -> Self {
        ValidatorMetrics {
            m,
            labels: MethodLabels {
                network: network.to_string(),
                vote_account: vote_account.to_string(),
            },
        }
    }

    pub fn vote_account(&self) -> &str {
        &self.labels.vote_account
    }

    fn source(&self, method: &str) -> SourceLabels {
        SourceLabels {
            network: self.labels.network.clone(),
            vote_account: self.labels.vote_account.clone(),
            method: method.to_string(),
        }
    }

    /// Unwraps a fetch result, keeping the health metrics up to date.
    pub fn record<T, E: std::fmt::Display>(&self, method: &str, r: Result<T, E>) -> Option<T> {
        match r {
            Ok(v) => {
                self.mark_success(method);
                Some(v)
            }
            Err(e) => {
                self.mark_error(method, &e);
                None
            }
        }
    }

    pub fn mark_success(&self, method: &str) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        self.m.last_success.get_or_create(&self.source(method)).set(now);
    }

    pub fn mark_error(&self, method: &str, e: &dyn std::fmt::Display) {
        log::warn!("[{} {}] {} failed: {}", self.labels.network, self.labels.vote_account, method, e);
        self.m.rpc_errors.get_or_create(&self.source(method)).inc();
    }

    pub fn set_slot(&self, v: u64) {
        self.m.slot.get_or_create(&self.labels).set(v as i64);
    }

    pub fn set_epoch(&self, epoch: u64, progress: i64) {
        self.m.epoch.get_or_create(&self.labels).set(epoch as i64);
        self.m.epoch_progress.get_or_create(&self.labels).set(progress);
    }

    pub fn set_stake(&self, s: StakeState) {
        for (t, v) in [
            ("activated", s.activated_stake),
            ("activating", s.activating_stake),
            ("deactivating", s.deactivating_stake),
            ("locked", s.locked_stake),
            ("activated_accounts", s.activated_stake_accounts),
            ("activating_accounts", s.activating_stake_accounts),
            ("deactivating_accounts", s.deactivating_stake_accounts),
        ] {
            let labels = StakeLabels {
                network: self.labels.network.clone(),
                stake_type: t.to_string(),
                vote_account: self.labels.vote_account.clone(),
            };
            self.m.stake.get_or_create(&labels).set(v as i64);
        }
    }

    pub fn set_identity_balance(&self, v: u64) {
        self.m.identity_balance.get_or_create(&self.labels).set(v as i64);
    }

    pub fn set_vote_account_balance(&self, v: u64) {
        self.m.vote_account_balance.get_or_create(&self.labels).set(v as i64);
    }

    pub fn set_vat_epochs_covered(&self, v: f64) {
        self.m.vat_epochs_covered.get_or_create(&self.labels).set(v);
    }

    pub fn set_block_production(&self, total: u64, produced: u64, skipped: u64, remaining: u64) {
        for (t, v) in [
            ("total", total),
            ("produced", produced),
            ("skipped", skipped),
            ("remaining", remaining),
        ] {
            let labels = BlockLabels {
                network: self.labels.network.clone(),
                block_type: t.to_string(),
                vote_account: self.labels.vote_account.clone(),
            };
            self.m.blocks.get_or_create(&labels).set(v as i64);
        }
    }

    pub fn set_jito_tips(&self, v: u64) {
        self.m.jito_tips.get_or_create(&self.labels).set(v as i64);
    }

    pub fn set_usd_price(&self, v: i64) {
        self.m.usd_price.get_or_create(&self.labels).set(v);
    }

    pub fn set_block_rewards(&self, epoch_total: i64, last_avg: i64) {
        self.m.epoch_block_rewards.get_or_create(&self.labels).set(epoch_total);
        self.m.last_block_rewards.get_or_create(&self.labels).set(last_avg);
    }

    pub fn set_ms_to_next_slot(&self, v: i64) {
        self.m.ms_to_next_slot.get_or_create(&self.labels).set(v);
    }

    pub fn set_vote_overview(&self, o: &VoteOverview, current_slot: u64) {
        self.m.vote_credits_earned.get_or_create(&self.labels).set(o.credits_earned as i64);
        self.m.vote_credits_performance.get_or_create(&self.labels).set(o.performance);
        self.m
            .vote_credits_performance_rank
            .get_or_create(&self.labels)
            .set(o.performance_rank as i64);
        self.m
            .vote_lag_slots
            .get_or_create(&self.labels)
            .set(current_slot.saturating_sub(o.last_vote) as i64);
        self.m.delinquent.get_or_create(&self.labels).set(o.delinquent as i64);
        self.m.active_validators.get_or_create(&self.labels).set(o.active_validators as i64);
    }
}

pub async fn metrics_handler(State(registry): State<Arc<Registry>>) -> impl IntoResponse {
    let mut body = String::new();
    if let Err(e) = encode(&mut body, &registry) {
        return Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from(format!("Error encoding metrics: {}", e)))
            .unwrap();
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/openmetrics-text; version=1.0.0; charset=utf-8")
        .body(Body::from(body))
        .unwrap()
}
