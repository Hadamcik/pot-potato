mod chain;
mod potato;
mod royalty_node;

use anyhow::{Result, bail};
use chia_wallet_sdk::chia::puzzles::Memos;
use chia_wallet_sdk::driver::{Offer, create_security_coin, decode_offer, spend_security_coin};
use chia_wallet_sdk::prelude::*;
use clap::{Parser, Subcommand};

use chain::{
    Network, is_unspent, parse_coin_id, previous_tx_block_timestamp, push, wait_for_coin, walk,
};
use potato::{PRICE, PotatoCoin, TIME_LOCK};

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
        #[arg(long)]
        offer: String,
        #[arg(long)]
        genesis: String,
    },
    /// Show the live potato state for a round.
    Status {
        #[arg(long)]
        genesis: String,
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
            genesis,
        } => {
            let buyer_ph = Address::decode(&buyer)?.expect_prefix(prefix)?;
            let genesis = parse_coin_id(&genesis)?;
            let (_potatoes, tip) = walk(&client, genesis).await?;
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

        Command::Status { genesis } => {
            let genesis = parse_coin_id(&genesis)?;
            let (potatoes, tip) = walk(&client, genesis).await?;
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

        Command::Royalties {
            genesis,
            interval,
            once,
        } => {
            let genesis = parse_coin_id(&genesis)?;
            loop {
                match run_royalties_once(&client, genesis).await {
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
    genesis: Bytes32,
) -> Result<usize> {
    let (potatoes, _) = walk(client, genesis).await?;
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
