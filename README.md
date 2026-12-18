# Solana Validator Exporter

A Prometheus exporter for Solana validators. Supports monitoring multiple validators across mainnet, testnet, and devnet.

![Dashboard](grafana/dashboard.png)

## Quick Start

```bash
# Build
cargo build --release

# Configure (see config.example.yaml for all options)
cp config.example.yaml config.yaml
nano config.yaml

# Run
./target/release/solana-validator-exporter --config-file config.yaml
```

Metrics available at `http://localhost:9090/metrics`

## Metrics

All metrics include labels: `network` (mainnet/testnet/devnet) and `vote_account`.

Updated for **Alpenglow** (mainnet since epoch 1064): votes are no longer on-chain transactions, so tower-based vote latency
is gone, and epoch credits are now stake-weighted, so they are compared per unit of stake.

### Slot & Epoch

| Metric | Description | Source |
|--------|-------------|--------|
| `solana_slot` | Finalized slot | `getSlot`, every 5s |
| `solana_epoch` | Current epoch number | `getEpochInfo` |
| `solana_epoch_progress` | Epoch progress (0-10000 = 0-100%) | `slotIndex / slotsInEpoch × 10000` |

### Block Production

| Metric | Description | Source |
|--------|-------------|--------|
| `solana_blocks{block_type="total"}` | Total leader slots for entire epoch | `getLeaderSchedule` (identity-filtered, cached per epoch) |
| `solana_blocks{block_type="produced"}` | Blocks successfully produced | `getBlockProduction` (identity-filtered) |
| `solana_blocks{block_type="skipped"}` | Leader slots where no block was produced | `leader_slots_so_far - blocks_produced` |
| `solana_blocks{block_type="remaining"}` | Future leader slots not yet reached | `total - leader_slots_so_far` |

### Voting & Performance (Alpenglow)

| Metric | Description | Source |
|--------|-------------|--------|
| `solana_vote_credits_earned` | Credits earned in current epoch (stake-weighted) | `getVoteAccounts` → `epochCredits` |
| `solana_vote_credits_performance` | (own credits / own stake) ÷ (cluster credits / cluster stake). `1.0` = cluster average | `getVoteAccounts` |
| `solana_vote_credits_performance_rank` | Rank by credits per stake among non-delinquent staked validators (1 = best) | `getVoteAccounts` |
| `solana_vote_lag_slots` | Finalized slot − last voted slot | `getVoteAccounts` → `lastVote` |
| `solana_delinquent` | `1` if the vote account is delinquent | `getVoteAccounts` |
| `solana_active_validators` | Non-delinquent vote accounts with stake | `getVoteAccounts` |

All of these come from a single `getVoteAccounts` call per cycle. Performance values are noisy in the first
minutes of an epoch.

### Stake

| Metric | Description | Source |
|--------|-------------|--------|
| `solana_stake{stake_type="activated"}` | Active stake (lamports) | `getProgramAccounts` on stake program, every 5 min |
| `solana_stake{stake_type="activating"}` | Stake becoming active | Filtered by vote account |
| `solana_stake{stake_type="deactivating"}` | Stake being withdrawn | |
| `solana_stake{stake_type="locked"}` | Stake with lockup | |
| `solana_stake{stake_type="*_accounts"}` | Count of stake accounts | |

### Balances

| Metric | Description | Source |
|--------|-------------|--------|
| `solana_identity_balance` | Identity account balance (lamports) | `getBalance` |
| `solana_vote_account_balance` | Vote account balance (lamports) | `getAccountInfo` |
| `solana_vote_account_vat_epochs_covered` | Epochs of Validator Admission Ticket fees the vote account can still pay: `(balance − rent-exempt min) / vat_fee_sol`. Alert well before it reaches 1; without the fee the validator neither votes nor produces blocks. Ignores accrued delegator rewards. | `getAccountInfo`, `getMinimumBalanceForRentExemption` |

### Rewards

| Metric | Description | Source |
|--------|-------------|--------|
| `solana_epoch_block_rewards` | Sum of block fee rewards this epoch (lamports) | `getBlock` (rewards only) per leader slot, every 5s |
| `solana_last_block_rewards` | Average of last 4 non-zero block rewards | Rolling average |
| `solana_jito_tips` | Jito MEV tips this epoch (lamports) | Balance of Jito tip distribution PDA |

Leader slots that can't be fetched are retried rather than dropped. After a mid-epoch start, earlier leader slots are
backfilled newest-first, so `solana_epoch_block_rewards` climbs to its true value over the first minutes.

### Other

| Metric | Description | Source |
|--------|-------------|--------|
| `solana_ms_to_next_slot` | Milliseconds until next leader slot (`-1` = none left this epoch) | `(next_slot - current_slot) × avg_slot_time` |
| `solana_usd_price` | SOL/USD price × 100000 | Kraken API (fetched once for all validators) |

### Exporter Health

| Metric | Description |
|--------|-------------|
| `solana_exporter_last_success_timestamp{method}` | Unix time of the last successful fetch per data source |
| `solana_exporter_rpc_errors_total{method}` | Failed fetches per data source |

Example staleness alert: `time() - solana_exporter_last_success_timestamp{method="slot"} > 120`.

Every collection loop is supervised: if it fails to start, errors or panics, it is restarted after 10s. Every RPC
request has a 30s timeout, and the Kraken request has a 10s timeout.

### Removed (pre-Alpenglow)

`solana_vote_latency_slots`, `solana_vote_latency_slots_max` (no vote transactions on-chain anymore),
`solana_vote_credits_max`, `solana_vote_credits_efficiency` (based on the old 16-credits-per-slot cap),
`solana_vote_credit_rank` (raw credits are stake-weighted, so this was just a stake ranking; see
`solana_vote_credits_performance_rank`).

## Update Intervals

| Interval | Metrics |
|----------|---------|
| 5s | `slot`, `epoch_block_rewards`, `last_block_rewards` |
| 5 min | `stake` |
| 30s | All other metrics |

## Configuration

See `config.example.yaml`. Optional global setting:

```yaml
vat_fee_sol: 0.8   # VAT fee per epoch in SOL (default 0.8); 0 disables solana_vote_account_vat_epochs_covered
```

## Grafana Dashboard

A pre-built dashboard is included in `grafana/solana.json`.

**To import:**

1. Open Grafana → **Dashboards** → **Import**
2. Upload `grafana/solana.json` or paste its contents
3. Click **Import**

The dashboard automatically uses your default Prometheus datasource. A `Datasource` dropdown lets you switch to
another one, and a `$vote_account` dropdown auto-populates from your metrics.
