# Atomic multi-position snatching

`snatch-chain --hops N` spends the live potato and `N - 1` ephemeral successor
potatoes in one Chia spend bundle. It is preview-only unless `--broadcast` is present.
Funding comes from one exact, one-sided offer signed by the local Sage RPC. This client
never requests or reads a seed phrase or wallet private key.

## Limits and validation

The conservative measured hop limit is **100**. A signed 100-hop simulator round starting
from a deliberately collapsed royalty history measures **3,598,628,509 CLVM cost**, about
32.72% of Chia's 11,000,000,000 block limit. Chia permits a single spend bundle to consume
at most half a block. Runtime validation uses a stricter two-fifths-block cap
(4,400,000,000), leaving margin for different Sage offer input counts and other variation.

A measured 150-hop one-input simulator bundle costs 5,388,774,228 (48.99% of a block),
which is too close to the single-bundle ceiling for safe real-world use. A 200-hop bundle
is rejected with `CostExceeded`. Raising the limit beyond 100 therefore requires a
different construction or new evidence that preserves adequate funding-input margin.

Every run requires a per-hop cap (`--max-hop-xch`) and a gross-offer-plus-fee cap
(`--max-total-xch`). `--fee-xch` must not exceed `--max-fee-xch`; both default to zero.

The ephemeral security coin asserts every potato coin announcement in order. Before the
single submission attempt, the client:

1. requires exactly one offered XCH settlement coin for the exact gross amount, no
   requested assets or non-XCH assets, and the exact fee; when Sage selects multiple
   inputs, their `ASSERT_CONCURRENT_SPEND` conditions must form one closed cycle containing
   every offer input and no external coin;
2. executes the signed bundle with Chia consensus in mempool mode and validates the
   aggregate signature;
3. inspects the starting potato, every successor, final owner, pot and royalty growth,
   royalty outputs, fee, additions, removals, announcements, timestamps, and CLVM cost;
4. rejects every unexpected output or condition, including relative-time, height, and
   birth conditions;
5. dry-runs the exact funding/security/potato addition-removal graph;
6. re-walks the round and checks the starting potato is still unspent;
7. submits the bundle exactly once.

A definite rejection allows the unused Sage offer to be deleted locally. A lost RPC
response or accepted-but-unconfirmed result is ambiguous: the client stops and does not
retry or delete the offer until the operator checks Sage and chain state.

## Exact economics

For pre-hop royalty bag amount `R_i`:

```text
gross hop i = 1 XCH + R_i
gross offer = sum(gross hop i)
```

The final pot is `starting pot + N × 1 XCH`. The final royalty bag is
`starting bag + N × 0.001 XCH`.

The displayed expected net economic cost is:

```text
gross offer + fee - royalty outputs payable to the final buyer address
```

This is a cash-flow definition. It deliberately assigns no liquid value to the final
time-locked potato position. A royalty rebate is counted only when the reconstructed
payout tree proves that the buyer puzzle hash is its recipient.

## Setup and test

Build and run the Rust suite:

```bash
cargo build --release
cargo test --all
```

The signed maximum-hop simulator test must pass before mainnet use:

```bash
cargo test signed_maximum_hop_round_passes_consensus_audit_and_simulator -- --nocapture
```

In Sage, open **Settings → Advanced** and enable the local RPC. Install Sage's official CLI
at the same version as the GUI:

```bash
cargo install --git https://github.com/xch-dev/sage --tag <sage-version> sage-cli
```

The Rust command invokes only `sage rpc get_sync_status`, `check_address`, `make_offer`,
and `delete_offer`. Sage itself retains all signing material and handles RPC
authentication; this client never reads or requests a seed phrase, wallet private key, or
TLS key. Use `--sage-bin PATH` if the CLI is not named `sage` on `PATH`.

## Preview

Preview does not call Sage RPC and does not create an offer:

```bash
./target/release/pot-potato snatch-chain \
  --buyer xch1... \
  --genesis <bootstrap-coin-id> \
  --hops 8 \
  --max-hop-xch 1.20 \
  --max-total-xch 10 \
  --fee-xch 0.0001 \
  --max-fee-xch 0.0001
```

The first lookup replays the round's confirmed history and can take a few minutes. A
verified transition cache is then stored under `.potato-cache/`; later previews and
pre-broadcast rechecks replay it locally and normally take only a few seconds. Every cache
hit recomputes all potato coin IDs from the immutable genesis and checks the resulting tip
against the canonical chain before it is used. Set `POT_POTATO_CACHE_DIR` to use a different
cache directory. Removing the cache is safe and merely causes a full replay.

## Mainnet

Review a fresh preview, verify the simulator test, then add explicit authorization:

```bash
./target/release/pot-potato snatch-chain \
  --genesis <bootstrap-coin-id> \
  --hops 8 \
  --max-hop-xch 1.20 \
  --max-total-xch 10 \
  --fee-xch 0.0001 \
  --max-fee-xch 0.0001 \
  --broadcast
```

Without `--buyer`, Sage RPC's current receive address becomes the owner. You may instead
pass `--buyer xch1...`; before creating an offer, the client calls Sage's `check_address`
RPC and requires Sage to confirm that the address belongs to the active wallet. It also
locally validates the address and network prefix. The Rust command then requests one
`make_offer` call with one XCH `offered_asset`, no requested assets, and the exact fee. The
offer text remains captured in memory and is never passed as a command-line argument.

## What is proven, and what is assumed

Directly proven by `potato.rue` and checked against its compiled module hash:

- every spend creates the exact successor pot (`old pot + 1 XCH`) and pre-hop royalty
  output;
- the successor royalty bag grows by 0.001 XCH for its owner;
- every spend creates `sha256(coin_id || new_owner)` as its coin announcement;
- all hops may use one timestamp: each covenant asserts the same lower bound and a
  120-second upper window. The first outer ClawbackV2 deadline remains an extra bound.

Chia consensus execution and the signed simulator prove that a successor can be removed
ephemerally in the same bundle and establish the measured cost.

These operational facts are not provable from the covenant and are fail-closed
assumptions:

- Sage's current RPC response and offer layout. Every returned offer is decoded and
  rejected if it differs. The request schema follows Sage's public `MakeOffer` API. Wallet
  change puzzle hashes cannot be derived from the covenant; they are accepted only as
  value-conserving additions already authorized by Sage's aggregate signature, and the
  completed bundle must preserve that original addition set exactly.
- A public full-node view can lag or omit a competing mempool spend. The final recheck
  reduces this race; consensus atomicity prevents a stale bundle from partially moving
  funds.
- A lost submission response cannot prove whether the node accepted the bundle. Such a
  result is always ambiguous and is never automatically retried.
- The covenant does not define a market value for the final potato, so “net economic
  cost” uses the explicit cash-flow definition above.

Sage RPC setup and request schemas are documented by the project at
<https://docs.xch.dev/rpc/setup/> and in <https://github.com/xch-dev/sage>.
