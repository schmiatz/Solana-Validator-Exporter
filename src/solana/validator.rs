use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use log::debug;
use serde::Deserialize;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_rpc_client_api::client_error::{Error as ClientError, ErrorKind};
use solana_rpc_client_api::config::{
    RpcAccountInfoConfig, RpcBlockConfig, RpcBlockProductionConfig, RpcGetVoteAccountsConfig,
    RpcLeaderScheduleConfig, RpcProgramAccountsConfig,
};
use solana_rpc_client_api::custom_error::{
    JSON_RPC_SERVER_ERROR_LONG_TERM_STORAGE_SLOT_SKIPPED, JSON_RPC_SERVER_ERROR_SLOT_SKIPPED,
};
use solana_rpc_client_api::filter::{Memcmp, RpcFilterType};
use solana_rpc_client_api::request::RpcError;
use solana_sdk::account_utils::StateMut;
use solana_sdk::epoch_info::EpochInfo;
use solana_sdk::epoch_schedule::EpochSchedule;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::stake;
use solana_sdk::stake::state::StakeStateV2;
use solana_sdk::sysvar;
use solana_sdk::sysvar::clock::Clock;
use solana_sdk::sysvar::stake_history;
use solana_transaction_status::{RewardType, TransactionDetails};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, BoxError>;

/// Timeout for every single JSON-RPC request.
const RPC_TIMEOUT: Duration = Duration::from_secs(30);

const JITO_TIP_DISTRIBUTION_PROGRAM: &str = "4R3gSG8BpU4t19KYj8CfnbtRpnT8gtk4dvTHxVRwc2r7";

pub struct SolanaClient {
    client: RpcClient,
    vote_account: String,
    vote_pubkey: Pubkey,
    identity_account: String,
    identity_pubkey: Pubkey,
}

#[derive(Default)]
pub struct StakeState {
    pub activated_stake: u64,
    pub activating_stake: u64,
    pub deactivating_stake: u64,
    pub locked_stake: u64,
    pub activated_stake_accounts: u64,
    pub activating_stake_accounts: u64,
    pub deactivating_stake_accounts: u64,
}

/// Everything we derive from a single `getVoteAccounts` call.
pub struct VoteOverview {
    /// Credits earned by our vote account in the current epoch.
    pub credits_earned: u64,
    /// (our credits / our stake) / (cluster credits / cluster stake).
    /// Post-Alpenglow credits are stake-weighted, so 1.0 means "as good as the cluster average".
    pub performance: f64,
    /// Rank by credits-per-stake among all non-delinquent staked validators (1 = best, 0 = not found).
    pub performance_rank: u64,
    /// Last slot our vote account voted on.
    pub last_vote: u64,
    pub delinquent: bool,
    /// Number of non-delinquent vote accounts with stake.
    pub active_validators: u64,
}

pub struct VoteAccountInfo {
    pub lamports: u64,
    pub data_len: usize,
}

/// Outcome of fetching a single leader slot.
pub enum BlockRewardsResult {
    /// Block exists, contains this many lamports of fee rewards for our identity.
    Rewards(i64),
    /// Slot was skipped – no block, no rewards.
    Skipped,
}

impl SolanaClient {
    pub fn new(url: &str, identity_account: &str, vote_account: &str) -> Result<SolanaClient> {
        Ok(SolanaClient {
            client: RpcClient::new_with_timeout(url.to_string(), RPC_TIMEOUT),
            vote_account: vote_account.to_string(),
            vote_pubkey: Pubkey::from_str(vote_account)
                .map_err(|e| format!("invalid vote account {vote_account}: {e}"))?,
            identity_account: identity_account.to_string(),
            identity_pubkey: Pubkey::from_str(identity_account)
                .map_err(|e| format!("invalid identity account {identity_account}: {e}"))?,
        })
    }

    pub async fn get_slot(&self) -> Result<u64> {
        Ok(self.client.get_slot().await?)
    }

    pub async fn get_epoch_info(&self) -> Result<EpochInfo> {
        Ok(self.client.get_epoch_info().await?)
    }

    pub async fn get_epoch_schedule(&self) -> Result<EpochSchedule> {
        Ok(self.client.get_epoch_schedule().await?)
    }

    /// Our leader slots (absolute slot numbers, sorted) for the given epoch.
    /// Uses the `identity` filter so the RPC only returns our own schedule instead of the
    /// whole cluster's (several MB).
    pub async fn get_my_leader_slots(&self, epoch: u64, schedule: &EpochSchedule) -> Result<Vec<u64>> {
        let first_slot = schedule.get_first_slot_in_epoch(epoch);
        let leader_schedule = self
            .client
            .get_leader_schedule_with_config(
                Some(first_slot),
                RpcLeaderScheduleConfig {
                    identity: Some(self.identity_account.clone()),
                    commitment: None,
                },
            )
            .await?
            .ok_or_else(|| format!("no leader schedule available for epoch {epoch}"))?;

        let mut slots: Vec<u64> = leader_schedule
            .get(&self.identity_account)
            .map(|s| s.iter().map(|&i| i as u64 + first_slot).collect())
            .unwrap_or_default();
        slots.sort_unstable();
        Ok(slots)
    }

    pub async fn get_stake_details(&self) -> Result<StakeState> {
        let program_accounts_config = RpcProgramAccountsConfig {
            account_config: RpcAccountInfoConfig {
                encoding: Some(solana_account_decoder::UiAccountEncoding::Base64),
                ..RpcAccountInfoConfig::default()
            },
            filters: Some(vec![
                // Filter by `StakeStateV2::Stake(_, _)`
                RpcFilterType::Memcmp(Memcmp::new_base58_encoded(0, &[2, 0, 0, 0])),
                // Filter by `Delegation::voter_pubkey`, which begins at byte offset 124
                RpcFilterType::Memcmp(Memcmp::new_base58_encoded(124, &self.vote_pubkey.to_bytes())),
            ]),
            ..RpcProgramAccountsConfig::default()
        };
        let stake_accounts = self
            .client
            .get_program_accounts_with_config(&stake::program::id(), program_accounts_config)
            .await?;
        let clock_account = self.client.get_account(&sysvar::clock::id()).await?;
        let stake_history_account = self.client.get_account(&stake_history::id()).await?;
        let clock: Clock =
            solana_sdk::account::from_account(&clock_account).ok_or("Error parsing clock account")?;
        let stake_history: solana_sdk::stake_history::StakeHistory =
            solana_sdk::account::from_account(&stake_history_account)
                .ok_or("Error parsing stake_history_account")?;
        let unix_timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        let mut details = StakeState::default();
        for (_, stake_account) in stake_accounts {
            let stake_state: StakeStateV2 = stake_account.state()?;
            if let StakeStateV2::Stake(meta, stake, _) = stake_state {
                let status = stake.delegation.stake_activating_and_deactivating(
                    clock.epoch,
                    &stake_history,
                    // new_rate_activation_epoch (reduce_stake_warmup_cooldown); only matters for
                    // stake that was still (de)activating when that feature went live.
                    Some(520),
                );
                if meta.lockup.custodian != Pubkey::default()
                    && meta.lockup.unix_timestamp > unix_timestamp
                    && status.effective > 0
                {
                    details.locked_stake += status.effective;
                }
                details.activated_stake += status.effective;
                details.activating_stake += status.activating;
                details.deactivating_stake += status.deactivating;

                if status.effective > 0 {
                    details.activated_stake_accounts += 1;
                } else if status.activating > 0 {
                    details.activating_stake_accounts += 1;
                }
                if status.deactivating > 0 {
                    details.deactivating_stake_accounts += 1;
                }
            }
        }
        Ok(details)
    }

    pub async fn get_identity_balance(&self) -> Result<u64> {
        Ok(self.client.get_balance(&self.identity_pubkey).await?)
    }

    /// Vote account lamports plus data length (needed for the rent-exempt minimum).
    pub async fn get_vote_account_info(&self) -> Result<VoteAccountInfo> {
        let account = self.client.get_account(&self.vote_pubkey).await?;
        Ok(VoteAccountInfo {
            lamports: account.lamports,
            data_len: account.data.len(),
        })
    }

    pub async fn get_rent_exempt_minimum(&self, data_len: usize) -> Result<u64> {
        Ok(self.client.get_minimum_balance_for_rent_exemption(data_len).await?)
    }

    /// (leader slots so far this epoch, blocks produced) for our identity.
    pub async fn get_block_production(&self) -> Result<(u64, u64)> {
        let production = self
            .client
            .get_block_production_with_config(RpcBlockProductionConfig {
                identity: Some(self.identity_account.clone()),
                range: None,
                commitment: None,
            })
            .await?;
        Ok(production
            .value
            .by_identity
            .get(&self.identity_account)
            .map(|&(slots, produced)| (slots as u64, produced as u64))
            .unwrap_or((0, 0)))
    }

    /// Fee rewards paid to our identity for a leader slot.
    /// Only rewards are requested (`transactionDetails: none`): the block body is never
    /// downloaded, and blocks containing v1 transactions don't trigger -32015.
    pub async fn get_block_rewards(&self, slot: u64) -> Result<BlockRewardsResult> {
        let result = self
            .client
            .get_block_with_config(
                slot,
                RpcBlockConfig {
                    encoding: None,
                    transaction_details: Some(TransactionDetails::None),
                    rewards: Some(true),
                    commitment: None,
                    max_supported_transaction_version: Some(0),
                },
            )
            .await;
        match result {
            Ok(block) => {
                let lamports = block
                    .rewards
                    .unwrap_or_default()
                    .iter()
                    .filter(|r| r.pubkey == self.identity_account && r.reward_type == Some(RewardType::Fee))
                    .map(|r| r.lamports)
                    .sum();
                Ok(BlockRewardsResult::Rewards(lamports))
            }
            Err(e) if is_slot_skipped(&e) => Ok(BlockRewardsResult::Skipped),
            Err(e) => Err(Box::new(e)),
        }
    }

    pub async fn get_jito_tips(&self, epoch: u64) -> Result<u64> {
        let (addr, _) = Pubkey::find_program_address(
            &[
                b"TIP_DISTRIBUTION_ACCOUNT",
                self.vote_pubkey.as_ref(),
                epoch.to_le_bytes().as_ref(),
            ],
            &Pubkey::from_str(JITO_TIP_DISTRIBUTION_PROGRAM)?,
        );
        Ok(self.client.get_balance(&addr).await?)
    }

    /// One `getVoteAccounts` call → credits, performance vs cluster, rank, last vote, delinquency.
    ///
    /// Since Alpenglow, epoch credits are stake-weighted (they're no longer capped at 16 per
    /// slot), so raw credit ranking just reproduces stake ranking. Normalizing by stake gives a
    /// comparable participation measure.
    pub async fn get_vote_overview(&self, epoch: u64) -> Result<VoteOverview> {
        let accounts = self
            .client
            .get_vote_accounts_with_config(RpcGetVoteAccountsConfig {
                keep_unstaked_delinquents: Some(false),
                ..RpcGetVoteAccountsConfig::default()
            })
            .await?;

        let credits_in_epoch = |credits: &[(u64, u64, u64)]| -> u64 {
            credits
                .iter()
                .rev()
                .find(|(e, _, _)| *e == epoch)
                .map(|(_, c, prev)| c.saturating_sub(*prev))
                .unwrap_or(0)
        };

        let mut cluster_credits: u128 = 0;
        let mut cluster_stake: u128 = 0;
        // (credits per lamport of stake, vote pubkey) for ranking
        let mut ranking: Vec<(f64, &str)> = Vec::with_capacity(accounts.current.len());
        for a in accounts.current.iter().filter(|a| a.activated_stake > 0) {
            let credits = credits_in_epoch(&a.epoch_credits);
            cluster_credits += credits as u128;
            cluster_stake += a.activated_stake as u128;
            ranking.push((credits as f64 / a.activated_stake as f64, a.vote_pubkey.as_str()));
        }
        for a in accounts.delinquent.iter().filter(|a| a.activated_stake > 0) {
            cluster_credits += credits_in_epoch(&a.epoch_credits) as u128;
            cluster_stake += a.activated_stake as u128;
        }
        ranking.sort_by(|a, b| b.0.total_cmp(&a.0));

        let (ours, delinquent) = match accounts
            .current
            .iter()
            .find(|a| a.vote_pubkey == self.vote_account)
        {
            Some(a) => (a, false),
            None => (
                accounts
                    .delinquent
                    .iter()
                    .find(|a| a.vote_pubkey == self.vote_account)
                    .ok_or("vote account not found in getVoteAccounts (unstaked?)")?,
                true,
            ),
        };

        let credits_earned = credits_in_epoch(&ours.epoch_credits);
        let cluster_ratio = if cluster_stake > 0 {
            cluster_credits as f64 / cluster_stake as f64
        } else {
            0.0
        };
        let performance = if ours.activated_stake > 0 && cluster_ratio > 0.0 {
            (credits_earned as f64 / ours.activated_stake as f64) / cluster_ratio
        } else {
            0.0
        };
        let performance_rank = ranking
            .iter()
            .position(|(_, pk)| *pk == self.vote_account)
            .map(|p| p as u64 + 1)
            .unwrap_or(0);

        Ok(VoteOverview {
            credits_earned,
            performance,
            performance_rank,
            last_vote: ours.last_vote,
            delinquent,
            active_validators: ranking.len() as u64,
        })
    }

    /// Average slot time over the recent performance samples, in ms (400 if unknown).
    pub async fn get_avg_slot_time_ms(&self) -> Result<u64> {
        let samples = self.client.get_recent_performance_samples(Some(60)).await?;
        let (slots, secs) = samples.iter().fold((0u64, 0u64), |(slots, secs), s| {
            (slots.saturating_add(s.num_slots), secs.saturating_add(s.sample_period_secs as u64))
        });
        Ok(secs.saturating_mul(1000).checked_div(slots).unwrap_or(400))
    }
}

fn is_slot_skipped(e: &ClientError) -> bool {
    matches!(
        e.kind(),
        ErrorKind::RpcError(RpcError::RpcResponseError { code, .. })
            if *code == JSON_RPC_SERVER_ERROR_SLOT_SKIPPED
                || *code == JSON_RPC_SERVER_ERROR_LONG_TERM_STORAGE_SLOT_SKIPPED
    )
}

/// Milliseconds until our next leader slot, or -1 if there is none left this epoch.
pub fn ms_to_next_leader_slot(current_slot: u64, sorted_leader_slots: &[u64], avg_slot_ms: u64) -> i64 {
    let idx = sorted_leader_slots.partition_point(|&s| s <= current_slot);
    match sorted_leader_slots.get(idx) {
        Some(&next) => (next.saturating_sub(current_slot).saturating_mul(avg_slot_ms)) as i64,
        None => -1,
    }
}

#[derive(Debug, Deserialize)]
struct KrakenResponse {
    result: KrakenResult,
}

#[derive(Debug, Deserialize)]
#[allow(non_snake_case)]
struct KrakenResult {
    SOLUSD: KrakenTicker,
}

#[derive(Debug, Deserialize)]
struct KrakenTicker {
    c: [String; 2], // last trade closed [price, lot volume]
}

/// SOL/USD price × 1e5. Uses a client with hard timeouts so a stalled connection can never
/// block a metrics loop.
pub async fn get_sol_usd_price(http: &reqwest::Client) -> Result<i64> {
    debug!("Fetching SOL price from Kraken");
    let data: KrakenResponse = http
        .get("https://api.kraken.com/0/public/Ticker?pair=SOLUSD")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let price: f64 = data.result.SOLUSD.c[0].parse()?;
    Ok((price * 1e5) as i64)
}

pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
        .build()
        .expect("failed to build HTTP client")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_leader_slot() {
        let slots = [10, 11, 12, 13, 50];
        assert_eq!(ms_to_next_leader_slot(5, &slots, 400), 2000);
        assert_eq!(ms_to_next_leader_slot(10, &slots, 400), 400);
        assert_eq!(ms_to_next_leader_slot(13, &slots, 400), 37 * 400);
        assert_eq!(ms_to_next_leader_slot(50, &slots, 400), -1);
        assert_eq!(ms_to_next_leader_slot(5, &[], 400), -1);
    }
}
