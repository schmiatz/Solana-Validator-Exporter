//! Collection loops. Every loop runs under `supervise`, which restarts it after an error,
//! a failed initialisation or a panic, so a validator can never silently stop being scraped.

use crate::metrics::exporter::ValidatorMetrics;
use crate::solana::validator::{self, BlockRewardsResult, Result, SolanaClient};
use futures::{stream, StreamExt};
use solana_sdk::epoch_schedule::EpochSchedule;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::{interval, timeout, MissedTickBehavior};

const MAIN_INTERVAL: Duration = Duration::from_secs(30);
const MAIN_CYCLE_TIMEOUT: Duration = Duration::from_secs(120);
const STAKE_INTERVAL: Duration = Duration::from_secs(300);
const REWARDS_INTERVAL: Duration = Duration::from_secs(5);
const REWARDS_CYCLE_TIMEOUT: Duration = Duration::from_secs(90);
/// Time budget for the block fetches of one rewards cycle; unfinished slots stay pending.
const REWARDS_BATCH_BUDGET: Duration = Duration::from_secs(45);
const PRICE_INTERVAL: Duration = Duration::from_secs(30);
const RESTART_DELAY: Duration = Duration::from_secs(10);

/// Leader slots fetched per rewards cycle (newest first), and how many run concurrently.
const REWARDS_SLOTS_PER_CYCLE: usize = 40;
const REWARDS_CONCURRENCY: usize = 8;
/// After this many failed attempts a leader slot is given up on.
const REWARDS_MAX_ATTEMPTS: u32 = 20;

/// Runs `make()` forever: if the task returns, errors or panics it is restarted after a delay.
pub fn supervise<F, Fut>(name: String, make: F)
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            match tokio::spawn(make()).await {
                Ok(Ok(())) => log::error!("{name}: task ended unexpectedly, restarting"),
                Ok(Err(e)) => log::error!("{name}: task failed: {e}, restarting"),
                Err(e) => log::error!("{name}: task panicked: {e}, restarting"),
            }
            tokio::time::sleep(RESTART_DELAY).await;
        }
    });
}

fn ticker(period: Duration) -> tokio::time::Interval {
    let mut t = interval(period);
    t.set_missed_tick_behavior(MissedTickBehavior::Delay);
    t
}

// ---------------------------------------------------------------------------------------------
// Main loop: epoch, balances, stake, vote overview, block production, jito, next leader slot
// ---------------------------------------------------------------------------------------------

struct MainState {
    leader_slots: Option<(u64, Vec<u64>)>,
    last_stake: Option<Instant>,
    rent_min: Option<(usize, u64)>,
}

pub async fn run_main_loop(
    client: Arc<SolanaClient>,
    m: ValidatorMetrics,
    vat_fee_lamports: u64,
) -> Result<()> {
    let schedule = m
        .record("epoch_schedule", client.get_epoch_schedule().await)
        .ok_or("could not fetch epoch schedule")?;
    let mut state = MainState {
        leader_slots: None,
        last_stake: None,
        rent_min: None,
    };
    let mut tick = ticker(MAIN_INTERVAL);
    loop {
        tick.tick().await;
        let cycle = main_cycle(&client, &m, &schedule, &mut state, vat_fee_lamports);
        if timeout(MAIN_CYCLE_TIMEOUT, cycle).await.is_err() {
            m.mark_error("main_cycle", &"timed out");
        }
    }
}

async fn main_cycle(
    client: &SolanaClient,
    m: &ValidatorMetrics,
    schedule: &EpochSchedule,
    state: &mut MainState,
    vat_fee_lamports: u64,
) {
    if let Some(balance) = m.record("identity_balance", client.get_identity_balance().await) {
        m.set_identity_balance(balance);
    }

    if let Some(info) = m.record("vote_account", client.get_vote_account_info().await) {
        m.set_vote_account_balance(info.lamports);
        if vat_fee_lamports > 0 {
            let rent_min = match state.rent_min {
                Some((len, v)) if len == info.data_len => Some(v),
                _ => m
                    .record("rent_exempt_minimum", client.get_rent_exempt_minimum(info.data_len).await)
                    .inspect(|&v| state.rent_min = Some((info.data_len, v))),
            };
            if let Some(rent_min) = rent_min {
                let spendable = info.lamports.saturating_sub(rent_min);
                m.set_vat_epochs_covered(spendable as f64 / vat_fee_lamports as f64);
            }
        }
    }

    if state.last_stake.map_or(true, |t| t.elapsed() >= STAKE_INTERVAL) {
        if let Some(stake) = m.record("stake", client.get_stake_details().await) {
            m.set_stake(stake);
            state.last_stake = Some(Instant::now());
        }
    }

    let Some(epoch_info) = m.record("epoch_info", client.get_epoch_info().await) else {
        return;
    };
    let epoch = epoch_info.epoch;
    let current_slot = epoch_info.absolute_slot;
    let progress = (epoch_info.slot_index as f64 / epoch_info.slots_in_epoch as f64 * 10000.0) as i64;
    m.set_epoch(epoch, progress);

    if let Some(tips) = m.record("jito_tips", client.get_jito_tips(epoch).await) {
        m.set_jito_tips(tips);
    }

    if let Some(overview) = m.record("vote_accounts", client.get_vote_overview(epoch).await) {
        m.set_vote_overview(&overview, current_slot);
    }

    if state.leader_slots.as_ref().map(|(e, _)| *e) != Some(epoch) {
        if let Some(slots) = m.record("leader_schedule", client.get_my_leader_slots(epoch, schedule).await) {
            log::info!(
                "[{}] epoch {}: {} leader slots",
                m.vote_account(),
                epoch,
                slots.len()
            );
            state.leader_slots = Some((epoch, slots));
        }
    }
    let Some((_, leader_slots)) = state.leader_slots.as_ref().filter(|(e, _)| *e == epoch) else {
        return;
    };

    if let Some((slots_so_far, produced)) = m.record("block_production", client.get_block_production().await) {
        let total = leader_slots.len() as u64;
        m.set_block_production(
            total,
            produced,
            slots_so_far.saturating_sub(produced),
            total.saturating_sub(slots_so_far),
        );
    }

    if let Some(avg_ms) = m.record("performance_samples", client.get_avg_slot_time_ms().await) {
        m.set_ms_to_next_slot(validator::ms_to_next_leader_slot(current_slot, leader_slots, avg_ms));
    }
}

// ---------------------------------------------------------------------------------------------
// Rewards loop: slot + block fee rewards of our leader slots
// ---------------------------------------------------------------------------------------------

struct RewardsState {
    epoch: u64,
    leader_slots: Vec<u64>,
    /// Index into `leader_slots` of the first slot not yet queued.
    next_idx: usize,
    /// Leader slots that have been reached but whose rewards aren't known yet.
    pending: BTreeSet<u64>,
    attempts: HashMap<u64, u32>,
    /// Rewards per resolved leader slot (0 for skipped slots).
    rewards: BTreeMap<u64, i64>,
}

impl RewardsState {
    fn new(epoch: u64, leader_slots: Vec<u64>) -> Self {
        RewardsState {
            epoch,
            leader_slots,
            next_idx: 0,
            pending: BTreeSet::new(),
            attempts: HashMap::new(),
            rewards: BTreeMap::new(),
        }
    }

    fn total(&self) -> i64 {
        self.rewards.values().sum()
    }

    /// Average of the 4 most recent non-zero block rewards.
    fn last_avg(&self) -> i64 {
        let last: Vec<i64> = self.rewards.values().rev().filter(|&&v| v > 0).take(4).copied().collect();
        if last.is_empty() {
            0
        } else {
            last.iter().sum::<i64>() / last.len() as i64
        }
    }
}

pub async fn run_rewards_loop(client: Arc<SolanaClient>, m: ValidatorMetrics) -> Result<()> {
    let schedule = m
        .record("epoch_schedule", client.get_epoch_schedule().await)
        .ok_or("could not fetch epoch schedule")?;
    let mut state: Option<RewardsState> = None;
    let mut tick = ticker(REWARDS_INTERVAL);
    loop {
        tick.tick().await;
        let cycle = rewards_cycle(&client, &m, &schedule, &mut state);
        if timeout(REWARDS_CYCLE_TIMEOUT, cycle).await.is_err() {
            m.mark_error("rewards_cycle", &"timed out");
        }
    }
}

async fn rewards_cycle(
    client: &SolanaClient,
    m: &ValidatorMetrics,
    schedule: &EpochSchedule,
    state: &mut Option<RewardsState>,
) {
    let Some(slot) = m.record("slot", client.get_slot().await) else {
        return;
    };
    m.set_slot(slot);

    let epoch = schedule.get_epoch(slot);
    if state.as_ref().map(|s| s.epoch) != Some(epoch) {
        let Some(slots) = m.record("leader_schedule", client.get_my_leader_slots(epoch, schedule).await) else {
            return;
        };
        *state = Some(RewardsState::new(epoch, slots));
        m.set_block_rewards(0, 0);
    }
    let Some(st) = state.as_mut() else { return };

    // Queue every leader slot we've reached since the last cycle.
    while st.next_idx < st.leader_slots.len() && st.leader_slots[st.next_idx] <= slot {
        st.pending.insert(st.leader_slots[st.next_idx]);
        st.next_idx += 1;
    }

    if !st.pending.is_empty() {
        // Newest first so `last_block_rewards` is meaningful quickly after a mid-epoch start;
        // the backlog is still worked through on later cycles.
        let batch: Vec<u64> = st.pending.iter().rev().take(REWARDS_SLOTS_PER_CYCLE).copied().collect();
        let mut results = stream::iter(batch)
            .map(|s| async move { (s, client.get_block_rewards(s).await) })
            .buffer_unordered(REWARDS_CONCURRENCY);

        // Apply results as they arrive; if the RPC is slow, keep what finished within the
        // budget instead of losing the whole batch.
        let deadline = tokio::time::Instant::now() + REWARDS_BATCH_BUDGET;
        let mut first_error = None;
        loop {
            let (s, r) = match tokio::time::timeout_at(deadline, results.next()).await {
                Ok(Some(item)) => item,
                Ok(None) => break,
                Err(_) => {
                    first_error.get_or_insert("batch time budget exceeded".to_string());
                    break;
                }
            };
            match r {
                Ok(BlockRewardsResult::Rewards(lamports)) => {
                    st.rewards.insert(s, lamports);
                }
                Ok(BlockRewardsResult::Skipped) => {
                    st.rewards.insert(s, 0);
                }
                Err(e) => {
                    let attempts = st.attempts.entry(s).or_insert(0);
                    *attempts += 1;
                    if *attempts < REWARDS_MAX_ATTEMPTS {
                        first_error.get_or_insert(format!("slot {s}: {e}"));
                        continue; // stays pending, retried next cycle
                    }
                    log::error!("[{}] giving up on block rewards for slot {s}: {e}", m.vote_account());
                }
            }
            st.pending.remove(&s);
            st.attempts.remove(&s);
        }
        match first_error {
            Some(e) => m.mark_error("block_rewards", &e),
            None => m.mark_success("block_rewards"),
        }
        if st.pending.len() > REWARDS_SLOTS_PER_CYCLE {
            log::info!("[{}] {} leader slots left to backfill", m.vote_account(), st.pending.len());
        }
    } else {
        m.mark_success("block_rewards");
    }

    m.set_block_rewards(st.total(), st.last_avg());
}

// ---------------------------------------------------------------------------------------------
// Price loop: fetched once for all validators
// ---------------------------------------------------------------------------------------------

pub async fn run_price_loop(validators: Vec<ValidatorMetrics>) -> Result<()> {
    let http = validator::http_client();
    let mut tick = ticker(PRICE_INTERVAL);
    loop {
        tick.tick().await;
        match validator::get_sol_usd_price(&http).await {
            Ok(price) => {
                for m in &validators {
                    m.set_usd_price(price);
                    m.mark_success("usd_price");
                }
            }
            Err(e) => {
                for m in &validators {
                    m.mark_error("usd_price", &e);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_avg_uses_four_most_recent_non_zero() {
        let mut s = RewardsState::new(0, vec![]);
        assert_eq!(s.last_avg(), 0);
        s.rewards.insert(1, 100);
        assert_eq!(s.last_avg(), 100);
        for (slot, v) in [(2, 0), (3, 10), (4, 20), (5, 0), (6, 30), (7, 40)] {
            s.rewards.insert(slot, v);
        }
        assert_eq!(s.last_avg(), 25);
        assert_eq!(s.total(), 200);
    }
}
