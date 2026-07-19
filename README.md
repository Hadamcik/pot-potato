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
