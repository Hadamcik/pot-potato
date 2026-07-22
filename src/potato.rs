use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

use anyhow::{Result, anyhow, bail};
use chia_wallet_sdk::chia::clvm_utils::tree_hash;
use chia_wallet_sdk::chia::puzzles::Memos;
use chia_wallet_sdk::clvmr::serde::{node_from_bytes, node_to_bytes};
use chia_wallet_sdk::prelude::*;
use chia_wallet_sdk::types::puzzles::{
    AugmentedConditionArgs, AugmentedConditionSolution, P2OneOfManyArgs, P2OneOfManySolution,
};
use rue_compiler::compile_file;
use rue_diagnostic::{Source, SourceKind};
use rue_options::CompilerOptions;

use crate::royalty_node::RoyaltyNode;

pub const PRICE: u64 = 1_000_000_000_000;
pub const ROYALTY: u64 = 1_000_000_000;
pub const TIME_LOCK: u64 = 86_400;

#[derive(Debug, Clone, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(list)]
pub struct Bag<T> {
    pub conditions: Vec<CreateCoin<T>>,
    pub size: u64,
    pub amount: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(list)]
pub struct Potato<T> {
    pub owner: Bytes32,
    pub amount: u64,
    pub royalties: Bag<T>,
}

#[derive(Debug, Clone, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(curry)]
pub struct PotatoArgs<T> {
    pub mod_hash: Bytes32,
    pub potato: Potato<T>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ToClvm, FromClvm)]
#[clvm(list)]
pub struct PotatoSolution {
    pub new_owner: Bytes32,
    pub timestamp: u64,
}

fn potato_mod_bytes() -> &'static [u8] {
    static MOD_BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    MOD_BYTES.get_or_init(|| {
        let mut allocator = Allocator::new();
        let source = Source::new(
            Arc::from(include_str!("../potato.rue")),
            SourceKind::File("potato.rue".to_string()),
        );
        let compilation = compile_file(&mut allocator, source, CompilerOptions::default())
            .expect("compile potato.rue");
        let main_ptr = compilation.main.expect("potato.rue has no main");
        node_to_bytes(&allocator, main_ptr).expect("serialize potato.rue")
    })
}

impl<T> Mod for PotatoArgs<T> {
    fn mod_hash() -> TreeHash {
        let mut allocator = Allocator::new();
        let ptr = node_from_bytes(&mut allocator, potato_mod_bytes()).unwrap();
        tree_hash(&allocator, ptr)
    }

    fn mod_reveal() -> Cow<'static, [u8]> {
        Cow::Borrowed(potato_mod_bytes())
    }
}

impl Bag<NodePtr> {
    fn empty() -> Self {
        Self {
            conditions: vec![],
            size: 0,
            amount: 0,
        }
    }

    fn add_royalty(self, recipient: Bytes32, amount: u64) -> Result<Self> {
        let mut node = RoyaltyNode::from_bag(&self)?;
        node.add_recipient(recipient, amount)?;
        node.to_bag()
    }
}

impl Potato<NodePtr> {
    fn new(owner: Bytes32, amount: u64) -> Self {
        Self {
            owner,
            amount,
            royalties: Bag::empty(),
        }
    }

    /// Rebuild with Memos::None so NodePtrs from a temporary allocator are not retained.
    fn owned(p: &Self) -> Self {
        Self {
            owner: p.owner,
            amount: p.amount,
            royalties: Bag {
                conditions: p
                    .royalties
                    .conditions
                    .iter()
                    .map(|c| CreateCoin::new(c.puzzle_hash, c.amount, Memos::None))
                    .collect(),
                size: p.royalties.size,
                amount: p.royalties.amount,
            },
        }
    }

    fn curry(&self, ctx: &mut SpendContext, mod_hash: Bytes32) -> Result<NodePtr> {
        Ok(ctx.curry(&PotatoArgs {
            mod_hash,
            potato: self.clone(),
        })?)
    }

    pub fn puzzle_hash(&self, ctx: &mut SpendContext, mod_hash: Bytes32) -> Result<Bytes32> {
        let ptr = self.curry(ctx, mod_hash)?;
        Ok(ctx.tree_hash(ptr).into())
    }

    fn solution(
        &self,
        ctx: &mut SpendContext,
        new_owner: Bytes32,
        timestamp: u64,
    ) -> Result<NodePtr> {
        Ok(ctx.alloc(&PotatoSolution {
            new_owner,
            timestamp,
        })?)
    }

    pub fn next_potato(&self, new_owner: Bytes32) -> Result<Self> {
        Ok(Self {
            owner: new_owner,
            amount: self.amount + PRICE,
            royalties: self.royalties.clone().add_royalty(new_owner, ROYALTY)?,
        })
    }

    fn clawback_puzzle_hash(&self, mod_hash: Bytes32, creation_timestamp: u64) -> Result<Bytes32> {
        let mut ctx = SpendContext::new();
        let ptr = self.curry(&mut ctx, mod_hash)?;
        let sender_ph: Bytes32 = ctx.tree_hash(ptr).into();
        Ok(ClawbackV2::new(
            sender_ph,
            self.owner,
            creation_timestamp + TIME_LOCK,
            self.amount,
            false,
        )
        .tree_hash()
        .into())
    }
}

/// Reconstruct parent potato state + solution from a parent spend (bootstrap or clawback sender).
pub fn potato_from_parent_spend(
    allocator: &mut Allocator,
    puzzle_reveal: &[u8],
    solution: &[u8],
) -> Result<(Potato<NodePtr>, Bytes32, u64)> {
    let puzzle_ptr = node_from_bytes(allocator, puzzle_reveal)?;
    let solution_ptr = node_from_bytes(allocator, solution)?;
    let puzzle = Puzzle::parse(allocator, puzzle_ptr);
    let potato_mod = PotatoArgs::<NodePtr>::mod_hash();

    let (parent, sol) = if puzzle.mod_hash() == potato_mod {
        let curried = puzzle
            .as_curried()
            .ok_or_else(|| anyhow!("bootstrap potato puzzle is not curried"))?;
        let args = PotatoArgs::<NodePtr>::from_clvm(allocator, curried.args)?;
        let sol = PotatoSolution::from_clvm(allocator, solution_ptr)?;
        (args.potato, sol)
    } else if puzzle.mod_hash() == P2OneOfManyArgs::mod_hash() {
        let p2_sol = P2OneOfManySolution::<NodePtr, NodePtr>::from_clvm(allocator, solution_ptr)?;
        let revealed = Puzzle::parse(allocator, p2_sol.puzzle);
        if revealed.mod_hash() != AugmentedConditionArgs::<NodePtr, NodePtr>::mod_hash() {
            bail!("p2_1_of_n spend is not a clawback sender path");
        }
        let curried = revealed
            .as_curried()
            .ok_or_else(|| anyhow!("augmented_condition puzzle is not curried"))?;
        let aug_args =
            AugmentedConditionArgs::<NodePtr, Puzzle>::from_clvm(allocator, curried.args)?;
        let inner = aug_args
            .inner_puzzle
            .as_curried()
            .ok_or_else(|| anyhow!("inner potato puzzle is not curried"))?;
        if inner.mod_hash != potato_mod {
            bail!("augmented_condition does not wrap the potato puzzle");
        }
        let potato_args = PotatoArgs::<NodePtr>::from_clvm(allocator, inner.args)?;
        let aug_sol = AugmentedConditionSolution::<NodePtr>::from_clvm(allocator, p2_sol.solution)?;
        let sol = PotatoSolution::from_clvm(allocator, aug_sol.inner_solution)?;
        (potato_args.potato, sol)
    } else {
        bail!("unrecognized parent puzzle (not a potato purchase)");
    };

    Ok((Potato::owned(&parent), sol.new_owner, sol.timestamp))
}

/// On-chain potato coin tracker.
#[derive(Debug, Clone)]
pub struct PotatoCoin {
    coin: Coin,
    potato: Potato<NodePtr>,
    creation_timestamp: u64,
    royalty_tree: RoyaltyNode,
}

impl PotatoCoin {
    pub fn coin(&self) -> Coin {
        self.coin
    }

    pub fn potato(&self) -> &Potato<NodePtr> {
        &self.potato
    }

    pub fn creation_timestamp(&self) -> u64 {
        self.creation_timestamp
    }

    pub fn royalty_coin(&self) -> Option<Coin> {
        self.royalty_tree.coin
    }

    pub fn royalty_amount_for(&self, recipient: Bytes32) -> u64 {
        self.royalty_tree.amount_for(recipient)
    }

    /// Bootstrap amount-0 potato and spend it, producing the first ClawbackV2 potato.
    /// Returns (tracker for the first potato, bootstrap puzzle hash).
    pub fn bootstrap(
        ctx: &mut SpendContext,
        parent_coin_id: Bytes32,
        owner: Bytes32,
        creation_timestamp: u64,
    ) -> Result<(Self, Bytes32)> {
        let mod_hash = PotatoArgs::<NodePtr>::mod_hash().into();
        let bootstrap_potato = Potato::new(owner, 0);
        let bootstrap_ph = bootstrap_potato.puzzle_hash(ctx, mod_hash)?;
        let bootstrap_coin = Coin::new(parent_coin_id, bootstrap_ph, 0);

        let ptr = bootstrap_potato.curry(ctx, mod_hash)?;
        let solution = bootstrap_potato.solution(ctx, owner, creation_timestamp)?;
        ctx.spend(bootstrap_coin, Spend::new(ptr, solution))?;

        let first_potato = bootstrap_potato.next_potato(owner)?;
        let clawback_ph = first_potato.clawback_puzzle_hash(mod_hash, creation_timestamp)?;
        let clawback_coin = Coin::new(bootstrap_coin.coin_id(), clawback_ph, PRICE);

        Ok((
            Self {
                coin: clawback_coin,
                potato: first_potato,
                creation_timestamp,
                royalty_tree: RoyaltyNode::empty(),
            },
            bootstrap_ph,
        ))
    }

    pub fn spend(
        &self,
        ctx: &mut SpendContext,
        new_owner: Bytes32,
        spend_timestamp: u64,
    ) -> Result<()> {
        let mod_hash = PotatoArgs::<NodePtr>::mod_hash().into();
        let ptr = self.potato.curry(ctx, mod_hash)?;
        let solution = self.potato.solution(ctx, new_owner, spend_timestamp)?;
        let sender_ph: Bytes32 = ctx.tree_hash(ptr).into();
        let clawback = ClawbackV2::new(
            sender_ph,
            self.potato.owner,
            self.creation_timestamp + TIME_LOCK,
            self.coin.amount,
            false,
        );
        let potato_spend = clawback.sender_spend(ctx, Spend::new(ptr, solution))?;
        Ok(ctx.spend(self.coin, potato_spend)?)
    }

    pub fn update(&self, new_owner: Bytes32, new_creation_timestamp: u64) -> Result<Self> {
        let mod_hash = PotatoArgs::<NodePtr>::mod_hash().into();
        let next_potato = self.potato.next_potato(new_owner)?;
        let next_coin = Coin::new(
            self.coin.coin_id(),
            next_potato.clawback_puzzle_hash(mod_hash, new_creation_timestamp)?,
            next_potato.amount,
        );

        let mut new_tree = self.royalty_tree.clone();
        new_tree.add_recipient(self.potato.owner, ROYALTY)?;
        if self.potato.royalties.amount > 0 {
            let royalty_coin = Coin::new(
                self.coin.coin_id(),
                new_tree.compute_puzzle_hash()?,
                self.potato.royalties.amount,
            );
            new_tree.set_coin_and_compute_children(royalty_coin)?;
        }

        Ok(Self {
            coin: next_coin,
            potato: next_potato,
            creation_timestamp: new_creation_timestamp,
            royalty_tree: new_tree,
        })
    }

    pub fn announcement_id(&self, new_owner: Bytes32) -> Bytes32 {
        let mut hasher = chia_wallet_sdk::chia::sha2::Sha256::new();
        hasher.update(self.coin.coin_id());
        hasher.update(new_owner);
        hasher.finalize().into()
    }

    pub fn spend_all_royalty_coins(&self, ctx: &mut SpendContext) -> Result<()> {
        if self.royalty_tree.coin.is_none() {
            bail!("No royalty coin to spend");
        }
        for coin_spend in self.royalty_tree.all_spends()? {
            ctx.insert(coin_spend);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mod_hash_matches_artifact() {
        let hash: Bytes32 = PotatoArgs::<NodePtr>::mod_hash().into();
        assert_eq!(
            hex::encode(hash),
            "d9787a5d06351bd3942821c0265a73b94f5485b2a5f0bc324e76c4176c72ec29"
        );
    }
}
