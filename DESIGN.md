# Pot Potato — Design

Pot Potato is one self-replicating coin on the Chia blockchain. The coin *is* the
game: it holds the pot, enforces the rules, and rebuilds itself on every purchase.
There is no server, no admin key, no contract owner. This CLI is just a client — it
reads chain state and assembles spend bundles. Anything it does, you could do by hand
against a public full node.

This document explains the mechanics and maps each one to the code. It is meant to be
read alongside these source files:

- [`potato.rue`](potato.rue) — the on-chain puzzle (the entire game)
- [`src/potato.rs`](src/potato.rs) — puzzle currying, spends, state reconstruction
- [`src/royalty_node.rs`](src/royalty_node.rs) — the royalty payout tree
- [`src/chain.rs`](src/chain.rs) — coinset client and the chain walker
- [`src/sage.rs`](src/sage.rs) — the minimal Sage RPC bridge
- [`src/snatch_chain.rs`](src/snatch_chain.rs) — atomic chain construction and validation
- [`src/main.rs`](src/main.rs) — CLI entry points

## Constants

These are compiled into `potato.rue`, not CLI options. Changing any of them produces a
different puzzle with a different `mod_hash`, i.e. a different game.

| Name               | Value                          | Meaning                                    |
| ------------------ | ------------------------------ | ------------------------------------------ |
| `PRICE`            | 1 XCH (`1_000_000_000_000`)    | Added to the pot on every purchase         |
| `ROYALTY`          | 0.001 XCH (`1_000_000_000`)    | Paid to each prior holder, per purchase    |
| `TIME_LOCK`        | 86 400 s (24 h)                | Hold this long unsnatched and you win      |
| `TIME_LOCK_BUFFER` | 120 s                          | A snatch timestamp must be within this of chain time |
| `MAX_BAG_SIZE`     | 10                             | Royalty entries before the bag collapses   |
| `mod_hash`         | `d9787a5d…72ec29`              | Shared Rue module hash of the inner covenant |

## 1. The coin is the game

Every Chia coin is locked by a puzzle. Most puzzles say *the owner's signature may spend
me*. The potato's puzzle says: **anyone may spend me, but the spend must recreate me** —
same rules, +1 XCH in the pot, a new owner, one more name on the royalty list. The puzzle
computes its successor's puzzle hash on-chain and requires that exact coin be created, so
the spender has no discretion.

This is a covenant, not a callable contract. There is no upgrade path and no pause button
because there is nothing to upgrade or pause — the rules *are* the coin's identity. Every
potato that has ever existed is the same program with different state curried in.

→ `potato.rue` `main` / `create_potato_coin`; `PotatoArgs` and `Potato` in `src/potato.rs`.

## 2. The pot is an incoming payment

The potato is not a token representing a separate prize. **The potato coin's amount is
the pot.** Holding it means being named as the receiver of a ClawbackV2 payment containing
the entire pot.

Before the 24-hour deadline, anyone may exercise the sender path. A valid snatch must
replace the current coin with a new ClawbackV2 payment that:

- names the snatcher as its receiver;
- carries the old pot plus another 1 XCH;
- pays the accumulated royalty bag to every previous holder;
- starts a new 24-hour deadline.

By snatching, the new holder accepts the same rule for their incoming payment:

> Anyone may claw this payment back and redirect the growing pot to themselves, provided
> they pay every previous holder and recreate the potato exactly as required.

```mermaid
flowchart LR
  current["Current potato<br/>ClawbackV2: pot → holder"]
  current -->|"before deadline"| snatch["Permissionless sender path<br/>requires PRICE + bag"]
  snatch --> next["Next potato<br/>pot + PRICE → snatcher"]
  snatch --> payouts["Royalty coin<br/>all previous holders"]
  current -->|"after deadline"| won["Ordinary XCH<br/>current holder"]
```

"Claw back" is the useful mental model, with one important difference from an ordinary
clawback: no sender key controls this path. It is permissionless but constrained by the
potato covenant. Nobody can simply take the pot; the spend succeeds only if it creates the
exact successor and royalty payment required by `potato.rue`.

→ `create_potato_coin` in `potato.rue`; `ClawbackV2` and `PotatoCoin::spend` in
`src/potato.rs`.

## 3. State lives on-chain; the client reconstructs it

There is no database. The current state — owner, pot, royalty list — is derived by walking
the chain from the round's genesis coin, following each spend to its child, and decoding
the puzzle reveal and solution of every hop. The client replays the same state transition
the puzzle performs (`bootstrap`, then `update` per hop), which also reproduces each coin
id exactly and fails loudly if the chain disagrees.

```mermaid
flowchart LR
  genesis["genesis (bootstrap coin, amount 0)"] --> p1["potato #1"]
  p1 --> p2["potato #2"]
  p2 --> dots["…"]
  dots --> tip["live tip (unspent)"]
```

→ `walk()` in `src/chain.rs`; `potato_from_parent_spend()` and
`PotatoCoin::{bootstrap, update}` in `src/potato.rs`.

## 4. A snatch is one atomic bundle

Buying the potato is a single spend bundle with three parts:

1. the buyer's **offer** coins (a one-sided XCH offer: pay `PRICE + royalty bag`, request
   nothing);
2. a **security coin** derived from that offer;
3. the **potato spend** itself (the ClawbackV2 sender path).

The security coin's spend asserts a coin announcement the potato only makes when it names
the buyer as the new owner. The announcement is `sha256(potato_coin_id ‖ new_owner)`.
Because the buyer's funds are gated on that assertion, the bundle is all-or-nothing:
**either the potato transfers and everyone gets paid, or nothing moves at all.** There is
no intermediate state where the money is gone and the potato is not yours.

```mermaid
flowchart TD
  subgraph bundle [one spend bundle]
    offer["offer coins (PRICE + bag)"]
    security["security coin<br/>asserts announcement"]
    potato["potato spend<br/>announces new owner"]
  end
  potato -->|"sha256(coin_id ‖ buyer)"| security
```

The offer comes from the buyer's own wallet; the wallet's private keys never leave it.
The CLI generates only an ephemeral key for the security coin. It checks that the first
offered XCH coin covers the required amount, then assembles and pushes the bundle. Any
excess XCH becomes transaction fee.

→ `Command::Snatch` in `src/main.rs`; `create_security_coin` / `spend_security_coin`
(chia-wallet-sdk); `PotatoCoin::{spend, announcement_id}` in `src/potato.rs`;
`parse_offer` in `src/main.rs`.

The `snatch-chain` variant asserts every sequential potato announcement from one security
coin and immediately spends each successor except the final one as an ephemeral coin. It
independently executes and inspects the completed signed bundle under Chia consensus rules
before its optional one-shot broadcast.

→ `Command::SnatchChain` in `src/main.rs`; `src/snatch_chain.rs`; [CHAIN.md](CHAIN.md).

## 5. Two constructions, performed inside the coin

Spending the potato produces exactly two outputs, and the puzzle computes both. The
unusual part is that two patterns which normally live in wallet driver code —
clawback wrapping and "secure the bag" payout trees — happen *inside the coin*, so no
spender can cheat on either.

### The successor is born inside a ClawbackV2

The next potato coin is a `p2_1_of_n` merkle tree of three spend paths — three futures for
a payment in flight:

- **sender path** (before the deadline): runs these same potato rules again — the next snatch;
- **receiver path** (after the deadline): makes the coin the holder's ordinary XCH;
- **push-through path** (after the deadline): lets anyone deliver that payment, for wallets
  that don't understand clawbacks.

No server checks the timer. It is three time-conditioned branches of a puzzle, and chain
time decides which ones exist.

→ `create_potato_coin` in `potato.rue`; `ClawbackV2` usage in `PotatoCoin::{spend, update}`
and `Potato::clawback_puzzle_hash` in `src/potato.rs`.

### Royalties are a "secure the bag"

The potato carries a bag: one payment per prior holder. Each spend pays the whole bag out
as a single royalty coin whose puzzle *is* the list of payments — a quoted program that
takes no signature and can do nothing but pay everyone. When the bag exceeds
`MAX_BAG_SIZE` entries, the older payments fold into a nested child coin, recursively, so
the potato's own spend stays constant-cost whether three people have held it or three
hundred.

```mermaid
flowchart TD
  root["royalty coin (bag)"] --> n["newest holder"]
  root --> child["collapsed child coin"]
  child --> older["older holders…"]
  child --> grandchild["nested child (if > 10 again)"]
```

→ `add_to_bag` / `create_royalty_coin` in `potato.rue`; `RoyaltyNode` in
`src/royalty_node.rs`.

## 6. Winning is a deadline passing

When the timer expires there is no transaction, no payout, no event. The coin the holder
was already named on simply stops being snatchable, and the ClawbackV2 receiver path makes
it ordinary XCH in their wallet — nothing to claim. The push-through path exists only for
wallets that can't recognize an expired clawback as spendable balance; modern wallets never
need it.

## 7. The chores are keyless

After each purchase the royalty coin must be spent so every holder receives payment. Those
spends require no signature and can only do the one correct thing. Anyone can run them.

The `royalties` command walks the round, finds unspent royalty coins, and pushes their
fan-out spends. It is idempotent (a coin already spent is skipped), safe to run as many
copies as you like (a double-push just fails and is retried next pass), and it needs no
keys and no authority. If every operator vanished, the payments would still sit on-chain,
spendable by anyone, forever.

→ `run_royalties_once` in `src/main.rs`; `PotatoCoin::spend_all_royalty_coins` and
`RoyaltyNode::all_spends` in `src/potato.rs` / `src/royalty_node.rs`.

## 8. Trust boundary

- Offers come from your own wallet. The CLI never holds or sees your wallet's private keys;
  it generates only an ephemeral key for the security coin.
- The only money-touching step is the atomic bundle in §4, which pays everyone or moves nothing.
- The CLI has no backend, no config server, no telemetry. It uses public
  [coinset.org](https://coinset.org) full-node endpoints to read chain state and broadcast
  spend bundles. Coinset is only a hosted full-node RPC: it holds no game state or
  authority, and the protocol does not depend on it.
- Nothing in that list can steal a potato, block a snatch, or touch the pot.

Verify any claim here yourself: run `pot-potato status --genesis <id>` and cross-check the
coin on any Chia explorer or full node.

## 9. Read the source

The whole game is [`potato.rue`](potato.rue), written in
[Rue](https://github.com/xch-dev/rue). Compile it and the hash of the result is the
`mod_hash` above — the shared module hash of every potato's inner sender covenant. Each
outer ClawbackV2 puzzle hash varies with the potato's state. The CLI embeds the file via
`include_str!` and compiles it at startup, and a unit test
(`mod_hash_matches_artifact` in [`src/potato.rs`](src/potato.rs)) asserts the compiled hash
still matches, so the shipped puzzle provably corresponds to the live coins. You don't have
to trust this document's description of the rules; you can read them.
