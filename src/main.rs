mod chain;
mod potato;
mod royalty_node;
mod sage;
mod snatch_chain;

use std::io::Read;

use anyhow::{Context, Result, bail};
use chia_wallet_sdk::chia::puzzles::Memos;
use chia_wallet_sdk::driver::{Offer, create_security_coin, decode_offer, spend_security_coin};
use chia_wallet_sdk::prelude::*;
use clap::{Parser, Subcommand};
use serde_json::json;

use chain::{
    BroadcastOutcome, Network, chain_peak, is_unspent, parse_coin_id, previous_tx_block_timestamp,
    push, push_once, wait_for_coin, walk,
};
use potato::{PRICE, PotatoCoin, ROYALTY, TIME_LOCK};
use sage::SageRpc;
use snatch_chain::{
    MAX_CHAIN_HOPS, audit_completed_bundle, complete_bundle, parse_strict_offer, quote_chain,
    simulate_exact_bundle,
};

const POTPOTATO_XYZ_GENESIS: &str =
    "49ca6dcfd0d186895e1f35d5cbe7e1eea33b454daa990cf518f64a1e8cf79342";

#[derive(Parser)]
#[command(name = "pot-potato", about = "Standalone CLI for the Pot Potato game")]
struct Cli {
    /// Use testnet11 instead of mainnet.
    #[arg(long)]
    testnet: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Launch a new round from a one-sided 1 XCH offer.
    Launch {
        #[arg(long)]
        owner: String,
        #[arg(long)]
        offer: String,
    },
    /// Snatch the live potato with a one-sided offer for the current buy cost.
    Snatch {
        #[arg(long)]
        buyer: String,
        /// One-sided offer text. Prefer --offer-stdin to keep it out of the process list.
        #[arg(
            long,
            conflicts_with = "offer_stdin",
            required_unless_present = "offer_stdin"
        )]
        offer: Option<String>,
        /// Read the one-sided offer from standard input.
        #[arg(long)]
        offer_stdin: bool,
        #[arg(long)]
        genesis: String,
    },
    /// Atomically buy several sequential positions with ephemeral potato coins.
    SnatchChain {
        /// Owner address. Optional with Sage; if supplied, Sage must verify wallet ownership.
        #[arg(long)]
        buyer: Option<String>,
        /// Bootstrap coin id for the live round.
        #[arg(long, default_value = POTPOTATO_XYZ_GENESIS)]
        genesis: String,
        /// Number of sequential potato spends in the one bundle.
        #[arg(long)]
        hops: u32,
        /// Hard cap for every individual hop, in XCH.
        #[arg(long)]
        max_hop_xch: String,
        /// Hard cap for gross offer plus fee, in XCH.
        #[arg(long)]
        max_total_xch: String,
        /// Exact fee Sage must reserve, in XCH.
        #[arg(long, default_value = "0")]
        fee_xch: String,
        /// Hard fee cap, in XCH.
        #[arg(long, default_value = "0")]
        max_fee_xch: String,
        /// Read the exact one-sided Sage offer from standard input.
        #[arg(long)]
        offer_stdin: bool,
        /// Authorize one broadcast after all consensus and dry-run checks pass.
        #[arg(long)]
        broadcast: bool,
        /// Sage RPC CLI executable used to create and delete the signed offer.
        #[arg(long, default_value = "sage")]
        sage_bin: String,
    },
    /// Show the live potato state for a round.
    Status {
        #[arg(long)]
        genesis: String,
    },
    /// Count confirmed historical positions held by an address.
    Entries {
        /// Address whose confirmed positions should be counted.
        #[arg(long)]
        owner: String,
        /// Bootstrap coin id for the round.
        #[arg(long, default_value = POTPOTATO_XYZ_GENESIS)]
        genesis: String,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Monitor and fan out unspent royalty coins (keyless).
    Royalties {
        #[arg(long)]
        genesis: String,
        #[arg(long, default_value_t = 30)]
        interval: u64,
        #[arg(long)]
        once: bool,
    },
}

fn parse_offer(offer: &str, minimum_mojos: u64) -> Result<(Offer, Coin)> {
    let offer_bundle = decode_offer(offer)?;
    let mut allocator = Allocator::new();
    let offer = Offer::from_spend_bundle(&mut allocator, &offer_bundle)?;
    let offered_coin = *offer
        .offered_coins()
        .xch
        .first()
        .ok_or_else(|| anyhow::anyhow!("offer has no XCH"))?;
    if offered_coin.amount < minimum_mojos {
        bail!(
            "offer needs at least {minimum_mojos} mojos, got {}",
            offered_coin.amount
        );
    }
    Ok((offer, offered_coin))
}

fn read_offer_argument(offer: Option<String>, offer_stdin: bool) -> Result<String> {
    if offer_stdin {
        let mut value = String::new();
        std::io::stdin().read_to_string(&mut value)?;
        let value = value.trim().to_owned();
        if !value.starts_with("offer1") {
            bail!("standard input did not contain an offer1 string");
        }
        return Ok(value);
    }
    offer.ok_or_else(|| anyhow::anyhow!("provide --offer or --offer-stdin"))
}

fn release_unused_sage_offer(managed: &Option<(SageRpc, String)>) -> Result<()> {
    let Some((sage, offer_id)) = managed else {
        return Ok(());
    };
    println!("no broadcast occurred; deleting unused Sage offer {offer_id}...");
    sage.delete_offer(offer_id)
        .context("could not delete unused Sage offer; release it manually in Sage")?;
    println!("unused Sage offer deleted");
    Ok(())
}

fn parse_xch_mojos(value: &str) -> Result<u64> {
    let value = value.trim();
    if value.is_empty() || value.starts_with('-') || value.starts_with('+') {
        bail!("XCH amount must be a non-negative decimal");
    }
    let mut parts = value.split('.');
    let whole = parts.next().unwrap_or_default();
    let fraction = parts.next().unwrap_or_default();
    if parts.next().is_some()
        || whole.is_empty()
        || !whole.bytes().all(|byte| byte.is_ascii_digit())
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
        || fraction.len() > 12
    {
        bail!("invalid XCH amount {value:?}; use at most 12 decimal places");
    }
    let whole: u64 = whole.parse()?;
    let fraction = if fraction.is_empty() {
        0
    } else {
        format!("{fraction:0<12}").parse::<u64>()?
    };
    whole
        .checked_mul(1_000_000_000_000)
        .and_then(|amount| amount.checked_add(fraction))
        .ok_or_else(|| anyhow::anyhow!("XCH amount is too large"))
}

fn format_xch(mojos: u64) -> String {
    let whole = mojos / 1_000_000_000_000;
    let fraction = mojos % 1_000_000_000_000;
    if fraction == 0 {
        return whole.to_string();
    }
    format!("{whole}.{fraction:012}")
        .trim_end_matches('0')
        .to_string()
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let network = if cli.testnet {
        Network::Testnet11
    } else {
        Network::Mainnet
    };
    let client = network.client();
    let constants = network.constants();
    let prefix = network.address_prefix();

    match cli.command {
        Command::Launch { owner, offer } => {
            let owner_ph = Address::decode(&owner)?.expect_prefix(prefix)?;
            let (offer, offered_coin) = parse_offer(&offer, PRICE)?;

            let mut ctx = SpendContext::new();
            let (sk, security) = create_security_coin(&mut ctx, offered_coin)?;
            let security_id = security.coin_id();
            let ts = previous_tx_block_timestamp(&client).await?;
            let (potato, bootstrap_ph) =
                PotatoCoin::bootstrap(&mut ctx, security_id, owner_ph, ts)?;
            let sig = spend_security_coin(
                &mut ctx,
                security,
                Conditions::new().create_coin(bootstrap_ph, 0, Memos::None),
                &sk,
                constants,
            )?;
            let genesis = Coin::new(security_id, bootstrap_ph, 0).coin_id();
            let first_potato = potato.coin().coin_id();

            let bundle = offer.take(SpendBundle::new(ctx.take(), sig));
            println!("pushing launch bundle...");
            push(&client, bundle).await?;
            println!("waiting for confirmation...");
            wait_for_coin(&client, first_potato).await?;
            println!("GENESIS (bootstrap coin id): {}", hex::encode(genesis));
            println!("First potato coin id:        {}", hex::encode(first_potato));
        }

        Command::Snatch {
            buyer,
            offer,
            offer_stdin,
            genesis,
        } => {
            let offer = read_offer_argument(offer, offer_stdin)?;
            let buyer_ph = Address::decode(&buyer)?.expect_prefix(prefix)?;
            let genesis = parse_coin_id(&genesis)?;
            let (_potatoes, tip) = walk(&client, network, genesis).await?;
            let cost = PRICE + tip.potato().royalties.amount;
            let (offer, offered_coin) = parse_offer(&offer, cost)?;

            let mut ctx = SpendContext::new();
            let (sk, security) = create_security_coin(&mut ctx, offered_coin)?;
            let ts = previous_tx_block_timestamp(&client).await?;
            tip.spend(&mut ctx, buyer_ph, ts)?;
            let sig = spend_security_coin(
                &mut ctx,
                security,
                Conditions::new().assert_coin_announcement(tip.announcement_id(buyer_ph)),
                &sk,
                constants,
            )?;

            let new_coin_id = tip.update(buyer_ph, ts)?.coin().coin_id();
            let bundle = offer.take(SpendBundle::new(ctx.take(), sig));
            println!("pushing snatch bundle...");
            push(&client, bundle).await?;
            println!("waiting for confirmation...");
            wait_for_coin(&client, new_coin_id).await?;
            println!("New potato coin id: {}", hex::encode(new_coin_id));
        }

        Command::SnatchChain {
            buyer,
            genesis,
            hops,
            max_hop_xch,
            max_total_xch,
            fee_xch,
            max_fee_xch,
            offer_stdin,
            broadcast,
            sage_bin,
        } => {
            if hops == 0 || hops > MAX_CHAIN_HOPS {
                bail!(
                    "--hops must be between 1 and the conservative measured limit {MAX_CHAIN_HOPS}"
                );
            }
            let genesis = parse_coin_id(&genesis)?;
            let max_hop = parse_xch_mojos(&max_hop_xch)?;
            let max_total = parse_xch_mojos(&max_total_xch)?;
            let fee = parse_xch_mojos(&fee_xch)?;
            let max_fee = parse_xch_mojos(&max_fee_xch)?;
            if fee > max_fee {
                bail!(
                    "fee {} XCH exceeds --max-fee-xch {}",
                    format_xch(fee),
                    format_xch(max_fee)
                );
            }

            let sage = if broadcast && !offer_stdin {
                let sage = SageRpc::new(sage_bin);
                let status = sage.status()?;
                let selected_buyer = buyer
                    .clone()
                    .unwrap_or_else(|| status.receive_address.clone());
                Address::decode(&selected_buyer)?.expect_prefix(prefix)?;
                if !sage.check_address(&selected_buyer)? {
                    bail!(
                        "Sage could not verify that buyer address {selected_buyer} belongs to the active wallet"
                    );
                }
                println!(
                    "Sage RPC ready:             {}/{} coins synced",
                    status.synced_coins, status.total_coins
                );
                println!("Sage-verified buyer:        {selected_buyer}");
                Some((sage, selected_buyer))
            } else {
                None
            };
            let buyer = match &sage {
                Some((_, receive_address)) => receive_address.clone(),
                None => buyer.ok_or_else(|| {
                    anyhow::anyhow!(
                        "preview mode requires --buyer; broadcast can obtain it from Sage RPC"
                    )
                })?,
            };
            let buyer_ph = Address::decode(&buyer)?.expect_prefix(prefix)?;

            let (_history, tip) = walk(&client, network, genesis).await?;
            let (peak_height, timestamp) = chain_peak(&client).await?;
            let quote = quote_chain(tip, buyer_ph, timestamp, hops)?;
            for hop in &quote.hops {
                if hop.gross_cost > max_hop {
                    bail!(
                        "hop {} costs {} XCH, above --max-hop-xch {}",
                        hop.number,
                        format_xch(hop.gross_cost),
                        format_xch(max_hop)
                    );
                }
            }
            let authorized_total = quote
                .gross_offer
                .checked_add(fee)
                .ok_or_else(|| anyhow::anyhow!("gross offer plus fee overflowed"))?;
            if authorized_total > max_total {
                bail!(
                    "gross offer plus fee is {} XCH, above --max-total-xch {}",
                    format_xch(authorized_total),
                    format_xch(max_total)
                );
            }

            println!(
                "mode:                       {}",
                if broadcast {
                    "broadcast"
                } else {
                    "preview only"
                }
            );
            println!("hops:                       {hops}");
            println!(
                "starting potato:            {}",
                hex::encode(quote.start.coin().coin_id())
            );
            println!(
                "starting owner:             {}",
                Address::new(quote.start.potato().owner, prefix.to_string()).encode()?
            );
            for hop in &quote.hops {
                println!(
                    "hop {:>2}:                    {} mojos ({} XCH), royalty rebate {} mojos",
                    hop.number,
                    hop.gross_cost,
                    format_xch(hop.gross_cost),
                    hop.royalty_rebate
                );
            }
            println!(
                "gross offer:                {} mojos ({} XCH)",
                quote.gross_offer,
                format_xch(quote.gross_offer)
            );
            println!(
                "fee:                        {} mojos ({} XCH)",
                fee,
                format_xch(fee)
            );
            println!(
                "royalty rebate to buyer:    {} mojos ({} XCH)",
                quote.royalty_rebate,
                format_xch(quote.royalty_rebate)
            );
            println!(
                "expected net economic cost: {} mojos ({} XCH)",
                quote.expected_net_cost(fee)?,
                format_xch(quote.expected_net_cost(fee)?)
            );
            println!(
                "starting pot:               {} mojos",
                quote.start.potato().amount
            );
            println!(
                "final pot:                  {} mojos",
                quote.final_state.potato().amount
            );
            println!(
                "starting royalties:         {} mojos",
                quote.start.potato().royalties.amount
            );
            println!(
                "final royalties:            {} mojos",
                quote.final_state.potato().royalties.amount
            );
            println!("final owner:                {buyer}");
            println!(
                "final potato:               {}",
                hex::encode(quote.final_state.coin().coin_id())
            );
            println!("shared timestamp:           {timestamp}");

            if !broadcast {
                if offer_stdin {
                    bail!("--offer-stdin is only accepted together with --broadcast");
                }
                println!("PREVIEW_ONLY: no offer was requested, read, or broadcast");
                return Ok(());
            }

            let mut managed_offer: Option<(SageRpc, String)> = None;
            let encoded_offer = if offer_stdin {
                read_offer_argument(None, true)?
            } else {
                let (sage, _) = sage
                    .as_ref()
                    .expect("broadcast without offer stdin prepared Sage RPC");
                println!(
                    "requesting one signed Sage offer for {} XCH plus {} XCH fee...",
                    format_xch(quote.gross_offer),
                    format_xch(fee)
                );
                let created = sage.make_offer(quote.gross_offer, fee)?;
                managed_offer = Some((sage.clone(), created.offer_id));
                created.offer
            };

            let prepared = (|| -> Result<_> {
                let strict = parse_strict_offer(&encoded_offer, quote.gross_offer, fee)?;
                let original_offer = strict.original_bundle.clone();
                let (bundle, security_coin) = complete_bundle(strict, &quote, constants)?;
                let audit = audit_completed_bundle(
                    &bundle,
                    &original_offer,
                    &quote,
                    security_coin,
                    fee,
                    peak_height,
                    timestamp,
                    constants,
                )?;
                simulate_exact_bundle(&bundle, &audit, &quote, security_coin)?;
                Ok((bundle, security_coin, audit))
            })();
            let (bundle, _security_coin, audit) = match prepared {
                Ok(prepared) => prepared,
                Err(error) => {
                    release_unused_sage_offer(&managed_offer)?;
                    return Err(error.context("completed bundle failed before broadcast"));
                }
            };
            println!("consensus validation:       passed");
            println!("exact dry-run simulation:   passed");
            println!("CLVM cost:                  {}", audit.cost);
            println!(
                "bundle additions/removals:  {}/{}",
                audit.additions, audit.removals
            );
            println!(
                "bundle id:                  {}",
                hex::encode(audit.bundle_id)
            );

            let stale = async {
                let (_latest_history, latest_tip) = walk(&client, network, genesis).await?;
                Ok::<bool, anyhow::Error>(
                    latest_tip.coin().coin_id() != quote.start.coin().coin_id()
                        || !is_unspent(&client, quote.start.coin().coin_id()).await?,
                )
            }
            .await;
            let stale = match stale {
                Ok(stale) => stale,
                Err(error) => {
                    release_unused_sage_offer(&managed_offer)?;
                    return Err(error.context("stale-state check failed before broadcast"));
                }
            };
            if stale {
                println!("BROADCAST_NOT_ATTEMPTED: stale potato state");
                release_unused_sage_offer(&managed_offer)?;
                bail!(
                    "the starting potato changed after validation; completed bundle was not broadcast"
                );
            }

            println!("broadcasting one atomic {hops}-hop bundle...");
            match push_once(&client, bundle).await {
                BroadcastOutcome::Accepted => {
                    println!("BROADCAST_ACCEPTED");
                }
                BroadcastOutcome::Rejected(error) => {
                    println!("BROADCAST_REJECTED: {error}");
                    release_unused_sage_offer(&managed_offer)?;
                    bail!("full node definitively rejected the completed bundle");
                }
                BroadcastOutcome::Ambiguous(error) => {
                    println!("BROADCAST_AMBIGUOUS: {error}");
                    if let Some((_, offer_id)) = &managed_offer {
                        eprintln!(
                            "Sage offer {offer_id} remains locked; do not delete it until chain state is checked"
                        );
                    }
                    bail!(
                        "broadcast response was ambiguous; do not retry or cancel the Sage offer until chain and wallet state are checked"
                    );
                }
            }
            if let Err(error) = wait_for_coin(&client, quote.final_state.coin().coin_id()).await {
                println!("BROADCAST_AMBIGUOUS: accepted but final potato is not yet confirmed");
                return Err(error.context("do not retry until Sage and chain state are checked"));
            }
            println!(
                "confirmed final potato: {}",
                hex::encode(quote.final_state.coin().coin_id())
            );
        }

        Command::Status { genesis } => {
            let genesis = parse_coin_id(&genesis)?;
            let (potatoes, tip) = walk(&client, network, genesis).await?;
            let now = previous_tx_block_timestamp(&client).await?;
            let owner = Address::new(tip.potato().owner, prefix.to_string()).encode()?;
            let deadline = tip.creation_timestamp() + TIME_LOCK;
            let remaining = deadline.saturating_sub(now);
            let cost = PRICE + tip.potato().royalties.amount;

            println!("network:           {:?}", network);
            println!("genesis:           {}", hex::encode(genesis));
            println!("potato coin:       {}", hex::encode(tip.coin().coin_id()));
            println!("holder:            {owner}");
            println!(
                "pot:               {} mojos ({:.4} XCH)",
                tip.potato().amount,
                tip.potato().amount as f64 / 1e12
            );
            println!(
                "bag:               {} holders, {} mojos",
                tip.potato().royalties.size,
                tip.potato().royalties.amount
            );
            println!(
                "next snatch cost:  {} mojos ({:.4} XCH)",
                cost,
                cost as f64 / 1e12
            );
            println!("created at:        {} (unix)", tip.creation_timestamp());
            println!("deadline:          {deadline} (unix, +{TIME_LOCK}s)");
            println!(
                "time remaining:    {}s ({:.1} hours)",
                remaining,
                remaining as f64 / 3600.0
            );
            println!("purchases:         {}", potatoes.len());
        }

        Command::Entries {
            owner,
            genesis,
            json,
        } => {
            let owner_ph = Address::decode(&owner)?.expect_prefix(prefix)?;
            let genesis = parse_coin_id(&genesis)?;
            let (potatoes, tip) = walk(&client, network, genesis).await?;
            let entries = potatoes
                .iter()
                .filter(|potato| potato.potato().owner == owner_ph)
                .count();
            let royalty_mojos = u64::try_from(entries)?
                .checked_mul(ROYALTY)
                .ok_or_else(|| anyhow::anyhow!("royalty entitlement overflowed"))?;
            let is_current_holder = tip.potato().owner == owner_ph;
            let checked_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs();
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&json!({
                        "checked_at": checked_at,
                        "network": network.cache_name(),
                        "genesis": hex::encode(genesis),
                        "owner": owner,
                        "entries": entries,
                        "total_purchases": potatoes.len(),
                        "royalty_mojos": royalty_mojos.to_string(),
                        "is_current_holder": is_current_holder,
                        "current_potato": hex::encode(tip.coin().coin_id()),
                    }))?
                );
            } else {
                println!("owner:             {owner}");
                println!("entries:           {entries}");
                println!("total purchases:   {}", potatoes.len());
                println!(
                    "royalty amount:    {royalty_mojos} mojos ({} XCH)",
                    format_xch(royalty_mojos)
                );
                println!("current holder:    {is_current_holder}");
                println!("current potato:    {}", hex::encode(tip.coin().coin_id()));
            }
        }

        Command::Royalties {
            genesis,
            interval,
            once,
        } => {
            let genesis = parse_coin_id(&genesis)?;
            loop {
                match run_royalties_once(&client, network, genesis).await {
                    Ok(n) => println!("fanned out {n} royalty coin(s)"),
                    Err(err) => eprintln!("royalties pass failed: {err:#}"),
                }
                if once {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_secs(interval)).await;
            }
        }
    }

    Ok(())
}

async fn run_royalties_once(
    client: &chia_wallet_sdk::coinset::CoinsetClient,
    network: Network,
    genesis: Bytes32,
) -> Result<usize> {
    let (potatoes, _) = walk(client, network, genesis).await?;
    let mut pushed = 0usize;
    for potato in &potatoes {
        let Some(royalty_coin) = potato.royalty_coin() else {
            continue;
        };
        if !is_unspent(client, royalty_coin.coin_id()).await? {
            continue;
        }
        let mut ctx = SpendContext::new();
        potato.spend_all_royalty_coins(&mut ctx)?;
        let bundle = SpendBundle::new(ctx.take(), Signature::default());
        match push(client, bundle).await {
            Ok(()) => {
                println!(
                    "pushed royalty fan-out for {}",
                    hex::encode(royalty_coin.coin_id())
                );
                pushed += 1;
            }
            Err(err) => {
                eprintln!("skip {}: {err:#}", hex::encode(royalty_coin.coin_id()));
            }
        }
    }
    Ok(pushed)
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    #[test]
    fn parses_xch_without_floating_point() {
        assert_eq!(parse_xch_mojos("0").unwrap(), 0);
        assert_eq!(parse_xch_mojos("1").unwrap(), 1_000_000_000_000);
        assert_eq!(parse_xch_mojos("1.061").unwrap(), 1_061_000_000_000);
        assert_eq!(parse_xch_mojos("0.000000000001").unwrap(), 1);
        assert!(parse_xch_mojos("1.0000000000001").is_err());
        assert!(parse_xch_mojos("-1").is_err());
    }

    #[test]
    fn formats_xch_compactly() {
        assert_eq!(format_xch(1_000_000_000_000), "1");
        assert_eq!(format_xch(1_061_000_000_000), "1.061");
        assert_eq!(format_xch(1), "0.000000000001");
    }

    #[test]
    fn entries_defaults_to_production_round_and_one_shot() {
        let cli = Cli::try_parse_from([
            "pot-potato",
            "entries",
            "--owner",
            "xch1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqm8m8md",
        ])
        .unwrap();
        let Command::Entries { genesis, json, .. } = cli.command else {
            panic!("expected entries command");
        };
        assert_eq!(genesis, POTPOTATO_XYZ_GENESIS);
        assert!(!json);
    }
}
