use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, bail};
use chia_consensus::flags::MEMPOOL_MODE;
use chia_consensus::owned_conditions::OwnedSpendBundleConditions;
use chia_consensus::spendbundle_validation::{
    get_flags_for_height_and_constants, validate_clvm_and_signature,
};
use chia_wallet_sdk::chia::consensus::consensus_constants::ConsensusConstants;
use chia_wallet_sdk::chia::puzzles::Memos;
use chia_wallet_sdk::chia::puzzles::offer::{NotarizedPayment, Payment};
use chia_wallet_sdk::clvmr::serde::node_from_bytes;
use chia_wallet_sdk::driver::{Offer, create_security_coin, decode_offer, spend_security_coin};
use chia_wallet_sdk::prelude::*;
use chia_wallet_sdk::types::tree_hash_notarized_payment;

use crate::potato::{PRICE, PotatoCoin, TIME_LOCK};

pub const MAX_CHAIN_HOPS: u32 = 100;
pub const TIME_LOCK_BUFFER: u64 = 120;

#[derive(Debug, Clone)]
pub struct HopQuote {
    pub number: u32,
    pub input: Coin,
    pub output: Coin,
    pub royalty_output: Coin,
    pub gross_cost: u64,
    pub royalty_rebate: u64,
    pub announcement_id: Bytes32,
}

#[derive(Debug, Clone)]
pub struct ChainQuote {
    pub hops: Vec<HopQuote>,
    pub start: PotatoCoin,
    pub final_state: PotatoCoin,
    pub buyer: Bytes32,
    pub timestamp: u64,
    pub gross_offer: u64,
    pub royalty_rebate: u64,
}

impl ChainQuote {
    pub fn expected_net_cost(&self, fee: u64) -> Result<u64> {
        self.gross_offer
            .checked_add(fee)
            .and_then(|value| value.checked_sub(self.royalty_rebate))
            .ok_or_else(|| anyhow::anyhow!("net economic cost overflowed"))
    }
}

pub fn quote_chain(
    start: PotatoCoin,
    buyer: Bytes32,
    timestamp: u64,
    hops: u32,
) -> Result<ChainQuote> {
    if hops == 0 {
        bail!("--hops must be at least 1");
    }
    if hops > MAX_CHAIN_HOPS {
        bail!("--hops {hops} exceeds the conservative measured limit {MAX_CHAIN_HOPS}");
    }
    let first_deadline = start
        .creation_timestamp()
        .checked_add(TIME_LOCK)
        .ok_or_else(|| anyhow::anyhow!("potato deadline overflowed"))?;
    let validation_deadline = timestamp
        .checked_add(TIME_LOCK_BUFFER)
        .ok_or_else(|| anyhow::anyhow!("validation timestamp overflowed"))?;
    if validation_deadline > first_deadline {
        bail!(
            "the live potato has less than {TIME_LOCK_BUFFER}s remaining; refusing to construct a chain"
        );
    }

    let mut current = start.clone();
    let mut quoted = Vec::with_capacity(hops as usize);
    let mut gross_offer = 0u64;
    let mut royalty_rebate = 0u64;

    for number in 1..=hops {
        let gross_cost = PRICE
            .checked_add(current.potato().royalties.amount)
            .ok_or_else(|| anyhow::anyhow!("hop {number} cost overflowed"))?;
        let next = current.update(buyer, timestamp)?;
        let royalty_output = next
            .royalty_coin()
            .ok_or_else(|| anyhow::anyhow!("hop {number} did not produce a royalty coin"))?;
        let rebate = next.royalty_amount_for(buyer);
        gross_offer = gross_offer
            .checked_add(gross_cost)
            .ok_or_else(|| anyhow::anyhow!("gross offer overflowed"))?;
        royalty_rebate = royalty_rebate
            .checked_add(rebate)
            .ok_or_else(|| anyhow::anyhow!("royalty rebate overflowed"))?;
        quoted.push(HopQuote {
            number,
            input: current.coin(),
            output: next.coin(),
            royalty_output,
            gross_cost,
            royalty_rebate: rebate,
            announcement_id: current.announcement_id(buyer),
        });
        current = next;
    }

    Ok(ChainQuote {
        hops: quoted,
        start,
        final_state: current,
        buyer,
        timestamp,
        gross_offer,
        royalty_rebate,
    })
}

pub fn build_potato_spends(ctx: &mut SpendContext, quote: &ChainQuote) -> Result<()> {
    let mut current = quote.start.clone();
    for hop in &quote.hops {
        if current.coin() != hop.input {
            bail!("internal chain discontinuity at hop {}", hop.number);
        }
        current.spend(ctx, quote.buyer, quote.timestamp)?;
        current = current.update(quote.buyer, quote.timestamp)?;
        if current.coin() != hop.output {
            bail!("computed successor mismatch at hop {}", hop.number);
        }
    }
    Ok(())
}

pub struct StrictOffer {
    pub offer: Offer,
    pub offered_coin: Coin,
    pub original_bundle: SpendBundle,
}

pub fn parse_strict_offer(encoded: &str, gross_offer: u64, fee: u64) -> Result<StrictOffer> {
    let original_bundle = decode_offer(encoded)?;
    let mut allocator = Allocator::new();
    let offer = Offer::from_spend_bundle(&mut allocator, &original_bundle)?;
    let offered = offer.offered_coins();
    if offered.xch.len() != 1
        || !offered.cats.is_empty()
        || !offered.nfts.is_empty()
        || !offered.options.is_empty()
    {
        bail!(
            "Sage offer must contain exactly one offered XCH settlement coin and no other assets"
        );
    }
    if offered.xch[0].amount != gross_offer {
        bail!(
            "Sage offer amount is {} mojos; expected exactly {gross_offer}",
            offered.xch[0].amount
        );
    }
    if offered.fee != fee {
        bail!(
            "Sage offer reserves a fee of {} mojos; expected exactly {fee}",
            offered.fee
        );
    }
    let requested = offer.requested_payments();
    if !requested.xch.is_empty()
        || !requested.cats.is_empty()
        || !requested.nfts.is_empty()
        || !requested.options.is_empty()
    {
        bail!("Sage offer must be one-sided and request no assets");
    }
    validate_offer_conditions(&original_bundle)?;
    Ok(StrictOffer {
        offered_coin: offered.xch[0],
        offer,
        original_bundle,
    })
}

fn execute_conditions(coin_spend: &CoinSpend) -> Result<Vec<Condition<NodePtr>>> {
    let mut allocator = Allocator::new();
    let puzzle = node_from_bytes(&mut allocator, coin_spend.puzzle_reveal.as_ref())?;
    let solution = node_from_bytes(&mut allocator, coin_spend.solution.as_ref())?;
    let output = run_puzzle(&mut allocator, puzzle, solution)?;
    Ok(Vec::<Condition<NodePtr>>::from_clvm(&allocator, output)?)
}

fn validate_offer_conditions(bundle: &SpendBundle) -> Result<()> {
    let removals: HashSet<Bytes32> = bundle
        .coin_spends
        .iter()
        .map(|spend| spend.coin.coin_id())
        .collect();
    if removals.len() != bundle.coin_spends.len() {
        bail!("one-sided Sage offer contains duplicate input coins");
    }
    let mut concurrent_edges = HashMap::new();

    for spend in &bundle.coin_spends {
        if spend.coin.parent_coin_info == Bytes32::default() {
            bail!("one-sided Sage offer contains a synthetic requested-payment spend");
        }
        let source = spend.coin.coin_id();
        for condition in execute_conditions(spend)? {
            match condition {
                Condition::AggSigParent(_)
                | Condition::AggSigPuzzle(_)
                | Condition::AggSigAmount(_)
                | Condition::AggSigPuzzleAmount(_)
                | Condition::AggSigParentAmount(_)
                | Condition::AggSigParentPuzzle(_)
                | Condition::AggSigMe(_)
                | Condition::CreateCoin(_)
                | Condition::ReserveFee(_) => {}
                Condition::AssertConcurrentSpend(assertion) => {
                    if assertion.coin_id == source || !removals.contains(&assertion.coin_id) {
                        bail!(
                            "Sage offer input {} asserts an invalid concurrent spend",
                            hex::encode(source)
                        );
                    }
                    if concurrent_edges.insert(source, assertion.coin_id).is_some() {
                        bail!(
                            "Sage offer input {} has more than one concurrent-spend assertion",
                            hex::encode(source)
                        );
                    }
                }
                _ => bail!(
                    "Sage offer input {} contains an unexpected condition",
                    hex::encode(source)
                ),
            }
        }
    }

    if bundle.coin_spends.len() == 1 {
        if !concurrent_edges.is_empty() {
            bail!("single-input Sage offer has an unexpected concurrent-spend assertion");
        }
        return Ok(());
    }
    if concurrent_edges.len() != bundle.coin_spends.len() {
        bail!("multi-input Sage offer is not bound by a complete concurrent-spend cycle");
    }
    let start = bundle.coin_spends[0].coin.coin_id();
    let mut cursor = start;
    let mut visited = HashSet::new();
    loop {
        if !visited.insert(cursor) {
            break;
        }
        cursor = concurrent_edges[&cursor];
    }
    if cursor != start || visited.len() != removals.len() {
        bail!("multi-input Sage offer concurrent-spend assertions do not form one closed cycle");
    }
    Ok(())
}

pub fn complete_bundle(
    strict: StrictOffer,
    quote: &ChainQuote,
    constants: &ConsensusConstants,
) -> Result<(SpendBundle, Coin)> {
    let mut ctx = SpendContext::new();
    let (security_key, security_coin) = create_security_coin(&mut ctx, strict.offered_coin)?;
    build_potato_spends(&mut ctx, quote)?;
    let assertions = quote
        .hops
        .iter()
        .fold(Conditions::new(), |conditions, hop| {
            conditions.assert_coin_announcement(hop.announcement_id)
        });
    let signature = spend_security_coin(
        &mut ctx,
        security_coin,
        assertions,
        &security_key,
        constants,
    )?;
    Ok((
        strict.offer.take(SpendBundle::new(ctx.take(), signature)),
        security_coin,
    ))
}

#[derive(Debug, Clone)]
pub struct BundleAudit {
    pub cost: u64,
    pub additions: usize,
    pub removals: usize,
    pub bundle_id: Bytes32,
}

#[allow(clippy::too_many_arguments)]
pub fn audit_completed_bundle(
    bundle: &SpendBundle,
    original_offer: &SpendBundle,
    quote: &ChainQuote,
    security_coin: Coin,
    fee: u64,
    peak_height: u32,
    peak_timestamp: u64,
    constants: &ConsensusConstants,
) -> Result<BundleAudit> {
    let max_cost = constants.max_block_cost_clvm;
    let flags = get_flags_for_height_and_constants(peak_height, constants) | MEMPOOL_MODE;
    let (conditions, _, _) = validate_clvm_and_signature(bundle, max_cost, constants, flags)
        .map_err(|err| {
            anyhow::anyhow!("consensus execution rejected completed bundle: {:?}", err.1)
        })?;

    // Chia limits one spend bundle to half a block. Keep another 10% of a full block
    // in reserve for Sage input selection and variation from the measured simulator.
    let cost_cap = max_cost / 5 * 2;
    if conditions.cost > cost_cap {
        bail!(
            "bundle CLVM cost {} exceeds conservative two-fifths-block cap {cost_cap}",
            conditions.cost
        );
    }
    // `validate_clvm_and_signature` returns only after the aggregate signature passes.
    // The conditions snapshot is built before that separate verification and therefore
    // does not set its legacy `validated_signature` marker.
    if peak_timestamp < conditions.seconds_absolute {
        bail!("bundle timestamp is not yet valid at the current peak");
    }
    if conditions
        .before_seconds_absolute
        .is_some_and(|before| peak_timestamp >= before)
    {
        bail!("bundle timestamp window has already closed");
    }
    let expected_before =
        (quote.timestamp + TIME_LOCK_BUFFER).min(quote.start.creation_timestamp() + TIME_LOCK);
    if conditions.seconds_absolute != quote.timestamp
        || conditions.before_seconds_absolute != Some(expected_before)
    {
        bail!("completed bundle has unexpected absolute timestamp conditions");
    }
    if conditions.height_absolute != 0
        || conditions.before_height_absolute.is_some()
        || conditions.spends.iter().any(|spend| {
            spend.height_relative.is_some()
                || spend.seconds_relative.is_some()
                || spend.before_height_relative.is_some()
                || spend.before_seconds_relative.is_some()
                || spend.birth_height.is_some()
                || spend.birth_seconds.is_some()
        })
    {
        bail!("completed bundle contains an unexpected height, relative-time, or birth condition");
    }

    inspect_potato_and_security_conditions(bundle, quote, security_coin)?;
    inspect_additions_and_removals(
        bundle,
        original_offer,
        quote,
        security_coin,
        &conditions,
        fee,
    )?;

    let additions = conditions
        .spends
        .iter()
        .map(|spend| spend.create_coin.len())
        .sum();
    Ok(BundleAudit {
        cost: conditions.cost,
        additions,
        removals: conditions.spends.len(),
        bundle_id: bundle.name(),
    })
}

fn inspect_potato_and_security_conditions(
    bundle: &SpendBundle,
    quote: &ChainQuote,
    security_coin: Coin,
) -> Result<()> {
    let spends: HashMap<Bytes32, &CoinSpend> = bundle
        .coin_spends
        .iter()
        .map(|spend| (spend.coin.coin_id(), spend))
        .collect();
    if spends.len() != bundle.coin_spends.len() {
        bail!("completed bundle contains duplicate removals");
    }

    let security_spend = spends
        .get(&security_coin.coin_id())
        .context("completed bundle omitted the security coin spend")?;
    let mut asserted = Vec::new();
    let mut security_agg_sigs = 0usize;
    for condition in execute_conditions(security_spend)? {
        match condition {
            Condition::AggSigMe(_) => security_agg_sigs += 1,
            Condition::AssertCoinAnnouncement(assertion) => {
                asserted.push(assertion.announcement_id)
            }
            _ => bail!("security coin contains an unexpected condition"),
        }
    }
    let expected_announcements: Vec<Bytes32> =
        quote.hops.iter().map(|hop| hop.announcement_id).collect();
    if security_agg_sigs != 1 || asserted != expected_announcements {
        bail!("security coin is not bound to every potato hop in order");
    }

    let settlement_spend = spends
        .get(&security_coin.parent_coin_info)
        .context("completed bundle omitted the offered settlement coin spend")?;
    let mut settlement_announcements = Vec::new();
    let mut settlement_created = Vec::new();
    for condition in execute_conditions(settlement_spend)? {
        match condition {
            Condition::CreatePuzzleAnnouncement(value) => {
                settlement_announcements.push(value.message)
            }
            Condition::CreateCoin(value) => {
                settlement_created.push((value.puzzle_hash, value.amount))
            }
            _ => bail!("offered settlement coin contains an unexpected condition"),
        }
    }
    let scratch = SpendContext::new();
    let notarized = NotarizedPayment {
        nonce: security_coin.parent_coin_info,
        payments: vec![Payment::new(
            security_coin.puzzle_hash,
            security_coin.amount,
            Memos::None,
        )],
    };
    let expected_message: Bytes32 = tree_hash_notarized_payment(&scratch, &notarized).into();
    if settlement_announcements != vec![Bytes::new(expected_message.to_vec())]
        || settlement_created != vec![(security_coin.puzzle_hash, security_coin.amount)]
    {
        bail!("offered settlement coin announcement or security output is unexpected");
    }

    for hop in &quote.hops {
        let spend = spends
            .get(&hop.input.coin_id())
            .with_context(|| format!("completed bundle omitted potato hop {}", hop.number))?;
        let mut amount = None;
        let mut seconds = None;
        let mut before = Vec::new();
        let mut announcements = Vec::new();
        let mut created = Vec::new();
        for condition in execute_conditions(spend)? {
            match condition {
                Condition::AssertMyAmount(value) => amount = Some(value.amount),
                Condition::AssertSecondsAbsolute(value) => seconds = Some(value.seconds),
                Condition::AssertBeforeSecondsAbsolute(value) => before.push(value.seconds),
                Condition::CreateCoinAnnouncement(value) => announcements.push(value.message),
                Condition::CreateCoin(value) => created.push((value.puzzle_hash, value.amount)),
                _ => bail!("potato hop {} contains an unexpected condition", hop.number),
            }
        }
        before.sort_unstable();
        let mut expected_before = vec![quote.timestamp + TIME_LOCK_BUFFER];
        let sender_deadline = if hop.number == 1 {
            quote.start.creation_timestamp() + TIME_LOCK
        } else {
            quote.timestamp + TIME_LOCK
        };
        expected_before.push(sender_deadline);
        expected_before.sort_unstable();
        let expected_created = vec![
            (hop.output.puzzle_hash, hop.output.amount),
            (hop.royalty_output.puzzle_hash, hop.royalty_output.amount),
        ];
        if amount != Some(hop.input.amount)
            || seconds != Some(quote.timestamp)
            || before != expected_before
            || announcements != vec![Bytes::new(quote.buyer.to_vec())]
            || created != expected_created
        {
            bail!(
                "potato hop {} did not exactly match the quoted transition",
                hop.number
            );
        }
    }
    Ok(())
}

fn inspect_additions_and_removals(
    bundle: &SpendBundle,
    original_offer: &SpendBundle,
    quote: &ChainQuote,
    security_coin: Coin,
    conditions: &OwnedSpendBundleConditions,
    fee: u64,
) -> Result<()> {
    let mut expected_removals: HashSet<Bytes32> = original_offer
        .coin_spends
        .iter()
        .map(|spend| spend.coin.coin_id())
        .collect();
    expected_removals.insert(security_coin.parent_coin_info);
    expected_removals.insert(security_coin.coin_id());
    expected_removals.extend(quote.hops.iter().map(|hop| hop.input.coin_id()));
    let actual_removals: HashSet<Bytes32> = bundle
        .coin_spends
        .iter()
        .map(|spend| spend.coin.coin_id())
        .collect();
    if actual_removals != expected_removals {
        bail!("completed bundle removals differ from the offer plus quoted chain");
    }

    let mut expected_additions: Vec<Coin> = original_offer.additions()?;
    expected_additions.push(security_coin);
    for hop in &quote.hops {
        expected_additions.push(hop.output);
        expected_additions.push(hop.royalty_output);
    }
    let mut actual_additions = Vec::new();
    for spend in &conditions.spends {
        actual_additions.extend(
            spend
                .create_coin
                .iter()
                .map(|(puzzle_hash, amount, _)| Coin::new(spend.coin_id, *puzzle_hash, *amount)),
        );
    }
    expected_additions.sort_by_key(Coin::coin_id);
    actual_additions.sort_by_key(Coin::coin_id);
    if actual_additions != expected_additions {
        bail!("completed bundle additions differ from the exact expected set");
    }
    let computed_fee = conditions
        .removal_amount
        .checked_sub(conditions.addition_amount)
        .ok_or_else(|| anyhow::anyhow!("bundle creates more value than it removes"))?;
    if computed_fee != u128::from(fee) || conditions.reserve_fee != fee {
        bail!(
            "completed bundle fee is {computed_fee} mojos with reserve {}, expected exactly {fee}",
            conditions.reserve_fee
        );
    }
    Ok(())
}

/// Exact coin-state dry run. External removals are seeded as unspent and every other
/// removal must be an addition of this same bundle (an ephemeral coin).
pub fn simulate_exact_bundle(
    bundle: &SpendBundle,
    audit: &BundleAudit,
    quote: &ChainQuote,
    security_coin: Coin,
) -> Result<()> {
    let addition_coins = bundle.additions()?;
    let additions: HashSet<Bytes32> = addition_coins.iter().map(Coin::coin_id).collect();
    if additions.len() != addition_coins.len() || additions.len() != audit.additions {
        bail!("dry-run simulator found duplicate or missing additions");
    }
    let removals: HashSet<Bytes32> = bundle
        .coin_spends
        .iter()
        .map(|spend| spend.coin.coin_id())
        .collect();
    if removals.len() != audit.removals {
        bail!("dry-run simulator found duplicate removals");
    }
    if !additions.contains(&security_coin.parent_coin_info)
        || !removals.contains(&security_coin.parent_coin_info)
        || !additions.contains(&security_coin.coin_id())
        || !removals.contains(&security_coin.coin_id())
    {
        bail!("dry-run simulator did not observe the ephemeral funding/security chain");
    }
    for (index, hop) in quote.hops.iter().enumerate() {
        if !removals.contains(&hop.input.coin_id())
            || !additions.contains(&hop.output.coin_id())
            || !additions.contains(&hop.royalty_output.coin_id())
        {
            bail!("dry-run simulator is missing hop {} state", hop.number);
        }
        let output_is_removed = removals.contains(&hop.output.coin_id());
        if output_is_removed != (index + 1 < quote.hops.len()) {
            bail!("dry-run simulator found a broken or over-spent potato successor");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::potato::ROYALTY;
    use chia_wallet_sdk::chia::puzzles::Memos;
    use chia_wallet_sdk::driver::{StandardLayer, encode_offer};
    use chia_wallet_sdk::test::sign_transaction;
    use chia_wallet_sdk::types::puzzles::SettlementPayment;
    use proptest::prelude::*;

    fn potato() -> PotatoCoin {
        let mut ctx = SpendContext::new();
        PotatoCoin::bootstrap(
            &mut ctx,
            Bytes32::new([7; 32]),
            Bytes32::new([8; 32]),
            1_000,
        )
        .unwrap()
        .0
    }

    fn potato_with_collapsed_royalty_history() -> PotatoCoin {
        let mut current = potato();
        for index in 2u8..=12 {
            current = current
                .update(Bytes32::new([index; 32]), 1_000 + u64::from(index))
                .unwrap();
        }
        current
    }

    fn encoded_standard_offer(gross: u64, fee: u64, extra: Conditions) -> Result<String> {
        let mut simulator = Simulator::new();
        let funding = simulator.bls(gross + fee);
        let mut ctx = SpendContext::new();
        let settlement_puzzle = ctx.alloc_mod::<SettlementPayment>()?;
        let settlement_hash: Bytes32 = ctx.tree_hash(settlement_puzzle).into();
        let conditions = Conditions::new()
            .create_coin(settlement_hash, gross, Memos::None)
            .reserve_fee(fee)
            .extend(extra);
        StandardLayer::new(funding.pk).spend(&mut ctx, funding.coin, conditions)?;
        let spends = ctx.take();
        let signature = sign_transaction(&spends, &[funding.sk])?;
        encode_offer(&SpendBundle::new(spends, signature)).map_err(Into::into)
    }

    #[test]
    fn quote_builds_sequential_ephemeral_potatoes() {
        let buyer = Bytes32::new([9; 32]);
        let quote = quote_chain(potato(), buyer, 1_010, 4).unwrap();
        assert_eq!(quote.hops.len(), 4);
        assert_eq!(quote.final_state.potato().owner, buyer);
        assert_eq!(
            quote.final_state.potato().amount - quote.start.potato().amount,
            4 * PRICE
        );
        assert_eq!(
            quote.final_state.potato().royalties.amount - quote.start.potato().royalties.amount,
            4 * ROYALTY
        );
        for pair in quote.hops.windows(2) {
            assert_eq!(pair[0].output.coin_id(), pair[1].input.coin_id());
        }
    }

    #[test]
    fn one_timestamp_is_used_by_every_hop() {
        let quote = quote_chain(potato(), Bytes32::new([9; 32]), 1_010, 3).unwrap();
        let mut ctx = SpendContext::new();
        build_potato_spends(&mut ctx, &quote).unwrap();
        assert_eq!(ctx.take().len(), 3);
        assert!(
            quote
                .hops
                .iter()
                .all(|hop| hop.output == quote.final_state.coin()
                    || hop.output.parent_coin_info == hop.input.coin_id())
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn gross_and_rebate_are_exact_for_all_allowed_hops(hops in 1u32..=MAX_CHAIN_HOPS) {
            let buyer = Bytes32::new([9; 32]);
            let quote = quote_chain(potato(), buyer, 1_010, hops).unwrap();
            let expected_gross = u64::from(hops) * PRICE
                + u64::from(hops) * quote.start.potato().royalties.amount
                + ROYALTY * u64::from(hops) * u64::from(hops - 1) / 2;
            prop_assert_eq!(quote.gross_offer, expected_gross);
            prop_assert_eq!(quote.royalty_rebate, ROYALTY * u64::from(hops) * u64::from(hops - 1) / 2);
            prop_assert_eq!(quote.expected_net_cost(123).unwrap(), expected_gross + 123 - quote.royalty_rebate);
        }
    }

    #[test]
    fn strict_hop_and_deadline_limits_fail_closed() {
        assert!(quote_chain(potato(), Bytes32::new([9; 32]), 1_010, 0).is_err());
        assert!(quote_chain(potato(), Bytes32::new([9; 32]), 1_010, MAX_CHAIN_HOPS + 1).is_err());
        assert!(quote_chain(potato(), Bytes32::new([9; 32]), 1_000 + TIME_LOCK - 119, 1).is_err());
    }

    #[test]
    fn strict_offer_rejects_wrong_amount_fee_and_extra_condition() -> Result<()> {
        let encoded = encoded_standard_offer(10_000, 123, Conditions::new())?;
        assert!(parse_strict_offer(&encoded, 9_999, 123).is_err());
        assert!(parse_strict_offer(&encoded, 10_000, 122).is_err());

        let encoded =
            encoded_standard_offer(10_000, 123, Conditions::new().assert_seconds_absolute(42))?;
        assert!(parse_strict_offer(&encoded, 10_000, 123).is_err());
        Ok(())
    }

    #[test]
    fn strict_offer_accepts_only_a_closed_multi_input_sage_relation() -> Result<()> {
        let gross = 10_000;
        let change = 777;
        let mut simulator = Simulator::new();
        let first = simulator.bls(gross);
        let second = simulator.bls(change);
        let mut ctx = SpendContext::new();
        let settlement_puzzle = ctx.alloc_mod::<SettlementPayment>()?;
        let settlement_hash: Bytes32 = ctx.tree_hash(settlement_puzzle).into();
        StandardLayer::new(first.pk).spend(
            &mut ctx,
            first.coin,
            Conditions::new()
                .create_coin(settlement_hash, gross, Memos::None)
                .assert_concurrent_spend(second.coin.coin_id()),
        )?;
        StandardLayer::new(second.pk).spend(
            &mut ctx,
            second.coin,
            Conditions::new()
                .create_coin(second.coin.puzzle_hash, change, Memos::None)
                .assert_concurrent_spend(first.coin.coin_id()),
        )?;
        let spends = ctx.take();
        let signature = sign_transaction(&spends, &[first.sk, second.sk])?;
        let encoded = encode_offer(&SpendBundle::new(spends, signature))?;
        parse_strict_offer(&encoded, gross, 0)?;
        Ok(())
    }

    #[test]
    fn signed_maximum_hop_round_passes_consensus_audit_and_simulator() -> Result<()> {
        let mut simulator = Simulator::new();
        simulator.set_next_timestamp(1_020)?;
        let buyer = Bytes32::new([9; 32]);
        let quote = quote_chain(
            potato_with_collapsed_royalty_history(),
            buyer,
            1_020,
            MAX_CHAIN_HOPS,
        )?;
        simulator.insert_coin(quote.start.coin());

        let fee = 123u64;
        let funding = simulator.bls(quote.gross_offer + fee);
        let mut ctx = SpendContext::new();
        let settlement_puzzle = ctx.alloc_mod::<SettlementPayment>()?;
        let settlement_hash: Bytes32 = ctx.tree_hash(settlement_puzzle).into();
        let conditions = Conditions::new()
            .create_coin(settlement_hash, quote.gross_offer, Memos::None)
            .reserve_fee(fee);
        StandardLayer::new(funding.pk).spend(&mut ctx, funding.coin, conditions)?;
        let offer_spends = ctx.take();
        let offer_signature = sign_transaction(&offer_spends, &[funding.sk])?;
        let offer_bundle = SpendBundle::new(offer_spends, offer_signature);
        let encoded = encode_offer(&offer_bundle)?;
        let strict = parse_strict_offer(&encoded, quote.gross_offer, fee)?;
        let (bundle, security_coin) = complete_bundle(strict, &quote, &TESTNET11_CONSTANTS)?;
        let audit = audit_completed_bundle(
            &bundle,
            &offer_bundle,
            &quote,
            security_coin,
            fee,
            0,
            1_020,
            &TESTNET11_CONSTANTS,
        )?;
        simulate_exact_bundle(&bundle, &audit, &quote, security_coin)?;
        let states = simulator.new_transaction(bundle)?;
        assert!(states.contains_key(&quote.final_state.coin().coin_id()));
        assert!(audit.cost < TESTNET11_CONSTANTS.max_block_cost_clvm / 5 * 2);
        eprintln!(
            "measured signed {MAX_CHAIN_HOPS}-hop bundle cost: {}",
            audit.cost
        );
        Ok(())
    }
}
