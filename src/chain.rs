use std::future::Future;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use chia_wallet_sdk::chia::consensus::consensus_constants::ConsensusConstants;
use chia_wallet_sdk::coinset::{ChiaRpcClient, CoinsetClient};
use chia_wallet_sdk::prelude::*;

use crate::potato::{PotatoCoin, potato_from_parent_spend};

#[derive(Clone, Copy, Debug)]
pub enum Network {
    Mainnet,
    Testnet11,
}

impl Network {
    pub fn client(self) -> CoinsetClient {
        match self {
            Self::Mainnet => CoinsetClient::mainnet(),
            Self::Testnet11 => CoinsetClient::testnet11(),
        }
    }

    pub fn constants(self) -> &'static ConsensusConstants {
        match self {
            Self::Mainnet => &MAINNET_CONSTANTS,
            Self::Testnet11 => &TESTNET11_CONSTANTS,
        }
    }

    pub fn address_prefix(self) -> &'static str {
        match self {
            Self::Mainnet => "xch",
            Self::Testnet11 => "txch",
        }
    }
}

/// Retry coinset calls a few times (covers 429s and flaky transport).
pub async fn with_retry<T, F, Fut>(mut f: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut last = None;
    for attempt in 0..5u32 {
        match f().await {
            Ok(value) => return Ok(value),
            Err(err) => {
                last = Some(err);
                tokio::time::sleep(Duration::from_millis(500 * u64::from(attempt + 1))).await;
            }
        }
    }
    Err(last.expect("retry loop"))
}

pub async fn previous_tx_block_timestamp(client: &CoinsetClient) -> Result<u64> {
    let state = with_retry(|| async { Ok(client.get_blockchain_state().await?) }).await?;
    if !state.success {
        bail!(
            "get_blockchain_state failed: {}",
            state.error.unwrap_or_else(|| "unknown".into())
        );
    }
    let peak = state
        .blockchain_state
        .ok_or_else(|| anyhow!("missing blockchain_state"))?
        .peak;
    if let Some(ts) = peak.timestamp {
        return Ok(ts);
    }
    let prev = with_retry(|| async {
        Ok(client
            .get_block_record_by_height(peak.prev_transaction_block_height)
            .await?)
    })
    .await?;
    prev.block_record
        .and_then(|r| r.timestamp)
        .ok_or_else(|| anyhow!("last transaction block has no timestamp"))
}

pub async fn is_unspent(client: &CoinsetClient, coin_id: Bytes32) -> Result<bool> {
    let response =
        with_retry(|| async { Ok(client.get_coin_record_by_name(coin_id).await?) }).await?;
    Ok(response.coin_record.map(|r| !r.spent).unwrap_or(false))
}

pub async fn push(client: &CoinsetClient, spend_bundle: SpendBundle) -> Result<()> {
    let response = with_retry(|| async { Ok(client.push_tx(spend_bundle.clone()).await?) }).await?;
    if !response.success {
        bail!(
            "push_tx rejected: {}",
            response.error.unwrap_or_else(|| response.status)
        );
    }
    Ok(())
}

pub async fn wait_for_coin(client: &CoinsetClient, coin_id: Bytes32) -> Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5 * 60);
    loop {
        let response =
            with_retry(|| async { Ok(client.get_coin_record_by_name(coin_id).await?) }).await?;
        if response.success && response.coin_record.is_some() {
            return Ok(());
        }
        if tokio::time::Instant::now() > deadline {
            bail!(
                "timed out waiting for coin {} to confirm",
                hex::encode(coin_id)
            );
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// Walk from the amount-0 bootstrap genesis coin to the live tip.
/// Also replays PotatoCoin state (with royalty trees) so royalties doesn't need a second pass.
pub async fn walk(
    client: &CoinsetClient,
    genesis: Bytes32,
) -> Result<(Vec<PotatoCoin>, PotatoCoin)> {
    let genesis_record =
        with_retry(|| async { Ok(client.get_coin_record_by_name(genesis).await?) }).await?;
    let genesis_coin = genesis_record
        .coin_record
        .ok_or_else(|| anyhow!("genesis coin not found: {}", hex::encode(genesis)))?
        .coin;
    let security_id = genesis_coin.parent_coin_info;

    let mut potatoes = Vec::new();
    let mut current = genesis;
    let mut replay: Option<PotatoCoin> = None;

    loop {
        let children = with_retry(|| async {
            Ok(client
                .get_coin_records_by_parent_ids(vec![current], None, None, Some(true))
                .await?)
        })
        .await?;
        if !children.success {
            bail!(
                "get_coin_records_by_parent_ids failed: {}",
                children.error.unwrap_or_else(|| "unknown".into())
            );
        }
        let children = children.coin_records.unwrap_or_default();
        if children.is_empty() {
            break;
        }

        let spent_height = children[0].confirmed_block_index;
        let parent_spend = with_retry(|| async {
            Ok(client
                .get_puzzle_and_solution(current, Some(spent_height))
                .await?)
        })
        .await?;
        let coin_solution = parent_spend
            .coin_solution
            .ok_or_else(|| anyhow!("missing puzzle/solution for {}", hex::encode(current)))?;

        let mut allocator = Allocator::new();
        let parsed = potato_from_parent_spend(
            &mut allocator,
            coin_solution.puzzle_reveal.as_ref(),
            coin_solution.solution.as_ref(),
        );
        let Ok((_parent_potato, new_owner, timestamp)) = parsed else {
            bail!("round has ended (potato was claimed or pushed through)");
        };

        let potato = if let Some(prev) = replay {
            prev.update(new_owner, timestamp)?
        } else {
            let mut scratch = SpendContext::new();
            let (first, _) =
                PotatoCoin::bootstrap(&mut scratch, security_id, new_owner, timestamp)?;
            first
        };

        let next_coin_id = potato.coin().coin_id();
        if !children.iter().any(|r| r.coin.coin_id() == next_coin_id) {
            bail!(
                "walker integrity error: computed potato {} not a child of {}",
                hex::encode(next_coin_id),
                hex::encode(current)
            );
        }

        potatoes.push(potato.clone());
        replay = Some(potato);
        current = next_coin_id;
    }

    let tip = replay
        .ok_or_else(|| anyhow!("no live potato found from genesis {}", hex::encode(genesis)))?;

    let record =
        with_retry(|| async { Ok(client.get_coin_record_by_name(tip.coin().coin_id()).await?) })
            .await?;
    let coin_record = record
        .coin_record
        .ok_or_else(|| anyhow!("tip potato coin not found on chain"))?;
    if coin_record.spent {
        bail!("tip potato coin is spent but walker found no children");
    }

    Ok((potatoes, tip))
}

pub fn parse_coin_id(value: &str) -> Result<Bytes32> {
    Ok(Bytes32::try_from(parse_hex(value)?)?)
}
