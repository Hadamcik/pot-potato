# Atomic Sage fork

This fork extends the original Pot Potato CLI with:

- `snatch-chain --hops N`, which buys several sequential positions atomically using
  ephemeral potato coins;
- one exact, one-sided offer created and signed by Sage through its local RPC;
- preview-only operation by default and an explicit `--broadcast` requirement;
- strict per-hop, total-XCH, fee, hop-count, output, condition, timestamp, announcement,
  signature, and CLVM-cost validation;
- independent Chia consensus execution and exact bundle simulation before submission;
- a verified local lineage cache for faster subsequent runs; and
- a one-shot `entries` command for counting an address's confirmed positions.

The client never requests or reads a seed phrase, wallet private key, or Sage TLS key. It
contains no WalletConnect or Node.js integration. Sage keeps the signing material and
returns only the signed offer.

## Quick start

### 1. Build the CLI

```bash
cargo build --release
```

### 2. Enable and install Sage RPC

In Sage, open **Settings → Advanced** and enable the local RPC. Install Sage's official
Rust CLI at the same version as the Sage application. For example, for Sage 0.12.11:

```bash
cargo install --git https://github.com/xch-dev/sage --tag v0.12.11 sage-cli
```

Check that Sage is available and fully synced:

```bash
~/.cargo/bin/sage rpc get_sync_status '{}'
```

This status call is read-only. If `sage` is already on `PATH`, the explicit path is not
needed in later commands.

### 3. Dip a toe in with a one-hop preview

Replace `xch1...` with the address that should own the final potato:

```bash
./target/release/pot-potato snatch-chain \
  --buyer xch1... \
  --hops 1 \
  --max-hop-xch 2 \
  --max-total-xch 2
```

Preview mode does not call Sage, create an offer, or broadcast anything. It prints the
starting potato, exact gross offer, expected royalty rebate, expected net economic cost,
final pot, final owner, and predicted final potato coin ID.

The production Pot Potato genesis coin is the default. Use `--genesis <coin-id>` for a
different round. The first lookup may take a few minutes while the confirmed lineage is
replayed. Later runs use `.potato-cache/`, whose contents are reconstructed from genesis
and checked against the canonical chain before use.

### 4. Run the consensus tests

Before considering a real transaction, run:

```bash
cargo test --all
```

This includes the signed maximum-hop simulator test. It does not create a Sage offer or
broadcast a transaction.

If a compatible testnet round is available, repeat the preview there before mainnet:

```bash
./target/release/pot-potato --testnet snatch-chain \
  --buyer txch1... \
  --genesis <testnet-genesis-coin-id> \
  --hops 1 \
  --max-hop-xch 2 \
  --max-total-xch 2
```

### 5. Make one real one-hop purchase

Only after reviewing a fresh preview, add `--broadcast`:

```bash
./target/release/pot-potato snatch-chain \
  --hops 1 \
  --max-hop-xch 2 \
  --max-total-xch 2 \
  --fee-xch 0 \
  --max-fee-xch 0 \
  --sage-bin ~/.cargo/bin/sage \
  --broadcast
```

**This command creates a signed Sage offer and attempts a real mainnet broadcast.** The
limits are hard stops, not estimates. Without `--buyer`, Sage's receive address becomes
the final owner. If `--buyer xch1...` is supplied, Sage's `check_address` RPC must confirm
that the address belongs to the active wallet before an offer is created.

The completed bundle is executed under Chia consensus rules, inspected, simulated,
rechecked against current potato state, and submitted once. Definite pre-broadcast or
submission failures release an unused Sage offer. Ambiguous submission results stop
without retrying or deleting the offer.

### Buying more than one position atomically

Increase `--hops` and set caps that cover every hop and the complete offer plus fee:

```bash
./target/release/pot-potato snatch-chain \
  --hops 8 \
  --max-hop-xch 2 \
  --max-total-xch 16 \
  --fee-xch 0 \
  --max-fee-xch 0 \
  --sage-bin ~/.cargo/bin/sage \
  --broadcast
```

The conservative measured maximum is 100 hops. Always preview the same hop count and caps
immediately before broadcasting. See [CHAIN.md](CHAIN.md) for the complete validation,
cost, economics, recovery, and covenant-assumption details.

### Count confirmed entries once

```bash
./target/release/pot-potato entries --owner xch1...
```

Pass `--json` for machine-readable output or `--genesis <coin-id>` for another round. The
command reads the current confirmed lineage once and exits.

---

# Original project README

# Pot Potato

Pot Potato is a fully decentralized hot-potato game on Chia. The potato coin is the pot:
holding it means you have an incoming ClawbackV2 payment containing the entire prize.
Before the 24-hour deadline, anyone can snatch that payment and redirect the growing pot
to themselves—but only by adding 1 XCH and paying every previous holder a royalty.

This CLI runs the game without a game server. It reconstructs state from the blockchain,
assembles atomic snatch transactions from one-sided wallet offers, and can process the
signature-free royalty payments. There is no backend, admin key, or central operator.

See [DESIGN.md](DESIGN.md) for how the game works — the on-chain covenant, ClawbackV2, and the "secure the bag" royalties — mapped to the source.

## Build

```bash
cargo build --release
./target/release/pot-potato --help
```

Requires a recent Rust stable (edition 2024).

The on-chain puzzle source ships with the crate as [`potato.rue`](potato.rue) (compiled into the binary via `include_str!`).

## Networks

Default network is **mainnet**. Pass `--testnet` for testnet11.

| Network   | Coinset API                            | Address prefix |
|-----------|----------------------------------------|----------------|
| mainnet   | `https://api.coinset.org`              | `xch`          |
| testnet11 | `https://testnet11.api.coinset.org`    | `txch`         |

Coinset is the default publicly hosted full-node RPC. It holds no game state or authority;
the protocol itself does not depend on Coinset.

## Commands

### status

```bash
pot-potato --testnet status \
  --genesis <genesis-coin-id>
```

Prints holder, pot size, royalty bag, next snatch cost, and time remaining.

### launch

Create a **one-sided** offer in your wallet for **1 XCH** (request nothing), then:

```bash
pot-potato --testnet launch \
  --owner txch1... \
  --offer offer1...
```

`--owner` is the puzzle-hash address that will hold the first potato. On success the CLI prints the **GENESIS** bootstrap coin id — share that as the round id.

### snatch

Check `status` for the current **next snatch cost** (1 XCH + royalty bag). Create a one-sided offer for that amount, then:

```bash
pot-potato --testnet snatch \
  --buyer txch1... \
  --genesis <genesis-coin-id> \
  --offer offer1...
```

`--buyer` is the address that will own the potato after the snatch (and receive the pot if you hold for 24h).

### royalties

Keyless royalty fan-out monitor. Anyone can run it; royalty coins need no signature.

```bash
# one pass
pot-potato --testnet royalties \
  --genesis <genesis-coin-id> \
  --once

# loop every 30s
pot-potato --testnet royalties \
  --genesis <genesis-coin-id> \
  --interval 30
```

Safe to run multiple copies; a double-push just fails and is skipped next cycle.

## Offers

Always **one-sided**: pay XCH, request nothing.

| Action | Minimum amount |
|--------|----------------|
| launch | 1 XCH |
| snatch | `1 XCH + current bag` (see `status`) |

Paste the `offer1...` string as `--offer`. An offer below the minimum fails immediately.
Any XCH above the required amount becomes transaction fee, so offering the exact amount is
recommended.
