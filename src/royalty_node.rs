use std::collections::VecDeque;

use anyhow::{Result, anyhow};
use chia_wallet_sdk::chia::puzzles::Memos;
use chia_wallet_sdk::prelude::*;

use crate::potato::Bag;

/// Royalty payment tree (direct payments + nested collapsed children).
#[derive(Debug, Clone)]
pub struct RoyaltyNode {
    pub coin: Option<Coin>,
    /// Newest-first, matching bag.conditions prepend behavior.
    pub direct_payments: Vec<(Bytes32, u64)>,
    pub children: Vec<RoyaltyNode>,
    puzzle_hash: Option<Bytes32>,
    conditions: Option<Vec<Condition<NodePtr>>>,
    spend: Option<CoinSpend>,
}

impl RoyaltyNode {
    pub fn empty() -> Self {
        Self {
            coin: None,
            direct_payments: Vec::new(),
            children: Vec::new(),
            puzzle_hash: None,
            conditions: None,
            spend: None,
        }
    }

    pub fn add_recipient(&mut self, recipient: Bytes32, amount: u64) -> Result<()> {
        const MAX_BAG_SIZE: usize = 10;

        if let Some((_, existing)) = self
            .direct_payments
            .iter_mut()
            .find(|(r, _)| *r == recipient)
        {
            *existing += amount;
            self.update()?;
            return Ok(());
        }

        self.direct_payments.insert(0, (recipient, amount));
        let current_size = self.direct_payments.len() + self.children.len();
        if current_size <= MAX_BAG_SIZE {
            self.update()?;
            return Ok(());
        }

        let to_keep = self.direct_payments[0..1].to_vec();
        let to_collapse = self.direct_payments[1..].to_vec();
        let mut child = RoyaltyNode::empty();
        child.direct_payments = to_collapse;
        if !self.children.is_empty() {
            child.children = self.children.clone();
        }
        child.update()?;
        self.direct_payments = to_keep;
        self.children = vec![child];
        self.update()?;
        Ok(())
    }

    fn update(&mut self) -> Result<()> {
        let mut ctx = SpendContext::new();
        let mut conditions: Vec<Condition<NodePtr>> = Vec::new();
        conditions.push(Condition::CreateCoinAnnouncement(
            CreateCoinAnnouncement::new(Bytes::new(vec![])),
        ));
        for (recipient, amount) in &self.direct_payments {
            conditions.push(Condition::CreateCoin(CreateCoin::new(
                *recipient,
                *amount,
                Memos::None,
            )));
        }
        for child in &self.children {
            let child_ph = child
                .puzzle_hash
                .ok_or_else(|| anyhow!("Child puzzle hash not computed"))?;
            conditions.push(Condition::CreateCoin(CreateCoin::new(
                child_ph,
                child.total_amount(),
                Memos::None,
            )));
        }
        let conditions_ptr = ctx.alloc(&conditions)?;
        let puzzle = ctx.alloc(&(1, conditions_ptr))?;
        self.puzzle_hash = Some(ctx.tree_hash(puzzle).into());
        self.conditions = Some(conditions);
        Ok(())
    }

    pub fn compute_puzzle_hash(&self) -> Result<Bytes32> {
        self.puzzle_hash
            .ok_or_else(|| anyhow!("Puzzle hash not computed"))
    }

    pub fn total_amount(&self) -> u64 {
        self.direct_payments.iter().map(|(_, a)| a).sum::<u64>()
            + self.children.iter().map(|c| c.total_amount()).sum::<u64>()
    }

    pub fn amount_for(&self, recipient: Bytes32) -> u64 {
        self.direct_payments
            .iter()
            .filter(|(puzzle_hash, _)| *puzzle_hash == recipient)
            .map(|(_, amount)| *amount)
            .sum::<u64>()
            + self
                .children
                .iter()
                .map(|child| child.amount_for(recipient))
                .sum::<u64>()
    }

    pub fn set_coin_and_compute_children(&mut self, coin: Coin) -> Result<()> {
        self.coin = Some(coin);
        let mut ctx = SpendContext::new();
        let conditions = self
            .conditions
            .clone()
            .ok_or_else(|| anyhow!("Conditions not computed"))?;
        let conditions_ptr = ctx.alloc(&conditions)?;
        let puzzle = ctx.alloc(&(1, conditions_ptr))?;
        ctx.spend(coin, Spend::new(puzzle, ctx.nil()))?;
        let mut spends = ctx.take();
        assert_eq!(spends.len(), 1);
        self.spend = Some(spends.pop().unwrap());

        for child in &mut self.children {
            let child_ph = child
                .puzzle_hash
                .ok_or_else(|| anyhow!("Child puzzle hash not computed"))?;
            let child_coin = Coin::new(coin.coin_id(), child_ph, child.total_amount());
            child.set_coin_and_compute_children(child_coin)?;
        }
        Ok(())
    }

    pub fn all_spends(&self) -> Result<Vec<CoinSpend>> {
        let mut spends = Vec::new();
        let mut queue: VecDeque<&RoyaltyNode> = VecDeque::new();
        queue.push_back(self);
        while let Some(node) = queue.pop_front() {
            spends.push(
                node.spend
                    .clone()
                    .ok_or_else(|| anyhow!("Spend not computed"))?,
            );
            for child in &node.children {
                queue.push_back(child);
            }
        }
        Ok(spends)
    }

    pub fn from_bag(bag: &Bag<NodePtr>) -> Result<Self> {
        let mut node = Self::empty();
        for condition in &bag.conditions {
            node.direct_payments
                .push((condition.puzzle_hash, condition.amount));
        }
        if !node.direct_payments.is_empty() {
            node.update()?;
        }
        Ok(node)
    }

    pub fn to_bag(&self) -> Result<Bag<NodePtr>> {
        let cached = self
            .conditions
            .as_ref()
            .ok_or_else(|| anyhow!("Conditions not computed"))?;
        let conditions: Vec<CreateCoin<NodePtr>> = cached
            .iter()
            .skip(1)
            .filter_map(|c| {
                if let Condition::CreateCoin(cc) = c {
                    Some(*cc)
                } else {
                    None
                }
            })
            .collect();
        Ok(Bag {
            size: conditions.len() as u64,
            amount: self.total_amount(),
            conditions,
        })
    }
}
