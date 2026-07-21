use std::fs;
use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chia_wallet_sdk::chia::consensus::consensus_constants::ConsensusConstants;
use chia_wallet_sdk::coinset::{ChiaRpcClient, CoinsetClient};
use chia_wallet_sdk::prelude::*;

use crate::potato::{PotatoCoin, potato_from_parent_spend};

const WALK_CACHE_VERSION: u32 = 1;

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct WalkCache {
    version: u32,
    network: String,
    genesis: String,
    security_id: String,
    states: Vec<CachedPotato>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct CachedPotato {
    owner: String,
    creation_timestamp: u64,
    coin_id: String,
}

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

    pub fn cache_name(self) -> &'static str {
        match self {
            Self::Mainnet => "mainnet",
            Self::Testnet11 => "testnet11",
        }
    }
}

fn cache_path(network: Network, genesis: Bytes32) -> PathBuf {
    let directory = std::env::var_os("POT_POTATO_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".potato-cache"));
    directory.join(format!(
        "{}-{}.json",
        network.cache_name(),
        hex::encode(genesis)
    ))
}

fn load_walk_cache(network: Network, genesis: Bytes32) -> Result<Option<WalkCache>> {
    let path = cache_path(network, genesis);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let cache: WalkCache =
        serde_json::from_slice(&bytes).with_context(|| format!("decode {}", path.display()))?;
    Ok(Some(cache))
}

fn save_walk_cache(
    network: Network,
    genesis: Bytes32,
    security_id: Bytes32,
    potatoes: &[PotatoCoin],
) -> Result<()> {
    let path = cache_path(network, genesis);
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("state cache path has no parent"))?;
    fs::create_dir_all(parent)?;
    let cache = WalkCache {
        version: WALK_CACHE_VERSION,
        network: network.cache_name().to_owned(),
        genesis: hex::encode(genesis),
        security_id: hex::encode(security_id),
        states: potatoes
            .iter()
            .map(|potato| CachedPotato {
                owner: hex::encode(potato.potato().owner),
                creation_timestamp: potato.creation_timestamp(),
                coin_id: hex::encode(potato.coin().coin_id()),
            })
            .collect(),
    };
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&temporary, serde_json::to_vec(&cache)?)?;
    fs::rename(&temporary, &path)?;
    Ok(())
}

fn replay_walk_cache(
    cache: &WalkCache,
    network: Network,
    genesis: Bytes32,
    security_id: Bytes32,
) -> Result<Vec<PotatoCoin>> {
    if cache.version != WALK_CACHE_VERSION
        || cache.network != network.cache_name()
        || cache.genesis != hex::encode(genesis)
        || cache.security_id != hex::encode(security_id)
        || cache.states.is_empty()
    {
        bail!("state cache metadata does not match this round");
    }

    let mut potatoes: Vec<PotatoCoin> = Vec::with_capacity(cache.states.len());
    for (index, state) in cache.states.iter().enumerate() {
        let owner = parse_coin_id(&state.owner).context("cached owner is not a puzzle hash")?;
        let expected_coin =
            parse_coin_id(&state.coin_id).context("cached potato coin id is invalid")?;
        let potato = if let Some(previous) = potatoes.last() {
            previous.update(owner, state.creation_timestamp)?
        } else {
            let mut scratch = SpendContext::new();
            PotatoCoin::bootstrap(&mut scratch, security_id, owner, state.creation_timestamp)?.0
        };
        if potato.coin().coin_id() != expected_coin {
            bail!(
                "cached potato transition {} failed its coin-id check",
                index + 1
            );
        }
        potatoes.push(potato);
    }
    Ok(potatoes)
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
    Ok(chain_peak(client).await?.1)
}

/// Peak height and the previous transaction block timestamp used by mempool time locks.
pub async fn chain_peak(client: &CoinsetClient) -> Result<(u32, u64)> {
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
        return Ok((peak.height, ts));
    }
    let prev = with_retry(|| async {
        Ok(client
            .get_block_record_by_height(peak.prev_transaction_block_height)
            .await?)
    })
    .await?;
    let timestamp = prev
        .block_record
        .and_then(|r| r.timestamp)
        .ok_or_else(|| anyhow!("last transaction block has no timestamp"))?;
    Ok((peak.height, timestamp))
}

#[derive(Debug)]
pub enum BroadcastOutcome {
    Accepted,
    Rejected(String),
    Ambiguous(String),
}

/// Submit exactly once. A transport failure is deliberately not retried because the
/// node may have accepted the bundle before the response was lost.
pub async fn push_once(client: &CoinsetClient, spend_bundle: SpendBundle) -> BroadcastOutcome {
    match client.push_tx(spend_bundle).await {
        Ok(response) if response.success => BroadcastOutcome::Accepted,
        Ok(response) => BroadcastOutcome::Rejected(response.error.unwrap_or(response.status)),
        Err(err) => BroadcastOutcome::Ambiguous(err.to_string()),
    }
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
            response.error.unwrap_or(response.status)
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
    network: Network,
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

    match load_walk_cache(network, genesis) {
        Ok(Some(cache)) => match replay_walk_cache(&cache, network, genesis, security_id) {
            Ok(cached) => {
                let cached_tip = cached
                    .last()
                    .expect("validated walk cache is not empty")
                    .clone();
                let response = with_retry(|| async {
                    Ok(client
                        .get_coin_record_by_name(cached_tip.coin().coin_id())
                        .await?)
                })
                .await?;
                if let Some(record) = response.coin_record {
                    eprintln!(
                        "state cache verified: {} purchases replayed locally",
                        cached.len()
                    );
                    current = cached_tip.coin().coin_id();
                    replay = Some(cached_tip);
                    potatoes = cached;
                    if !record.spent {
                        return Ok((potatoes, replay.expect("cached tip exists")));
                    }
                } else {
                    eprintln!("state cache tip is absent from the canonical chain; rebuilding");
                }
            }
            Err(error) => eprintln!("state cache failed verification; rebuilding: {error:#}"),
        },
        Ok(None) => eprintln!("state cache is empty; replaying confirmed potato history"),
        Err(error) => eprintln!("state cache could not be read; rebuilding: {error:#}"),
    }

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
        if potatoes.len().is_multiple_of(25) {
            eprintln!("replayed {} confirmed purchases...", potatoes.len());
        }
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

    if let Err(error) = save_walk_cache(network, genesis, security_id, &potatoes) {
        eprintln!("state cache could not be updated: {error:#}");
    }

    Ok((potatoes, tip))
}

pub fn parse_coin_id(value: &str) -> Result<Bytes32> {
    Ok(Bytes32::try_from(parse_hex(value)?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache_for(states: &[PotatoCoin], genesis: Bytes32, security_id: Bytes32) -> WalkCache {
        WalkCache {
            version: WALK_CACHE_VERSION,
            network: "mainnet".to_owned(),
            genesis: hex::encode(genesis),
            security_id: hex::encode(security_id),
            states: states
                .iter()
                .map(|potato| CachedPotato {
                    owner: hex::encode(potato.potato().owner),
                    creation_timestamp: potato.creation_timestamp(),
                    coin_id: hex::encode(potato.coin().coin_id()),
                })
                .collect(),
        }
    }

    #[test]
    fn cached_history_is_cryptographically_replayed_and_tampering_fails() -> Result<()> {
        let genesis = Bytes32::new([1; 32]);
        let security_id = Bytes32::new([2; 32]);
        let mut scratch = SpendContext::new();
        let first =
            PotatoCoin::bootstrap(&mut scratch, security_id, Bytes32::new([3; 32]), 1_000)?.0;
        let second = first.update(Bytes32::new([4; 32]), 1_010)?;
        let third = second.update(Bytes32::new([5; 32]), 1_020)?;
        let states = vec![first, second, third];
        let mut cache = cache_for(&states, genesis, security_id);

        let replayed = replay_walk_cache(&cache, Network::Mainnet, genesis, security_id)?;
        assert_eq!(
            replayed.last().unwrap().coin(),
            states.last().unwrap().coin()
        );

        cache.states[1].coin_id = "00".repeat(32);
        assert!(replay_walk_cache(&cache, Network::Mainnet, genesis, security_id).is_err());
        Ok(())
    }
}
