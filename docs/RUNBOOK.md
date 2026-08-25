# Runbook

Handy `bitcoin-cli` one-liners against the simnet. This how all this started... trying a bunch of docker commands

> The credentials in the commands below (`-rpcuser=foo -rpcpassword=rpcpassword`)
> are the defaults; replace them with your `BTC_RPC_USER` / `BTC_RPC_PASS` from
> `.env`.

## Node1 RPC boundary

Node1's strict default policy allows ordinary observation but rejects regtest block
generation with Bitcoin Core's native HTTP 403 response:

```bash
curl -sS --user foo:rpcpassword \
  --data-binary '{"jsonrpc":"2.0","id":1,"method":"getblockcount","params":[]}' \
  http://127.0.0.1:18443/

curl -i --user foo:rpcpassword \
  --data-binary '{"jsonrpc":"2.0","id":2,"method":"generatetoaddress","params":[1,"bcrt1qexample"]}' \
  http://127.0.0.1:18443/
# HTTP/1.1 403 Forbidden
```

The same credentials remain unrestricted on the owned miner node2. This example mines
one block to a valid address created by node2:

```bash
address="$(docker exec btc-simnet-node2 bitcoin-cli -regtest \
  -rpcuser=foo -rpcpassword=rpcpassword -rpcwallet=node2 getnewaddress)"
docker exec btc-simnet-node2 bitcoin-cli -regtest \
  -rpcuser=foo -rpcpassword=rpcpassword generatetoaddress 1 "$address"
```

Set `FILTER_NODE1_RPC=false` and recreate node1 plus its namespace-sharing network
agent to restore unrestricted RPC:

```bash
docker compose up -d --force-recreate \
  btc-simnet-node1 btc-simnet-network-agent-node1
```

See [SETTINGS.md](SETTINGS.md#node1-rpc-method-policy) for exact membership and
intentional peer/debug/snapshot exceptions.

With the basic stack running under the strict default, exercise the real HTTP
authorization boundary end to end -- positive calls, every denied method, every
intentional exception, batch atomicity, and a real block mined by unrestricted
node2 -- with:

```bash
./scripts/check-node1-rpc-policy-live.sh
```

The companion `./scripts/check-node1-rpc-policy.sh` asserts the rendered allowlist
statically and needs no running stack.

## Transient transaction visibility

Enable the opt-in fault endpoint, recreate the control plane, then broadcast through it
instead of node1 directly:

```bash
echo "ENABLE_TRANSIENT_TX_VISIBILITY=true" >>.env
echo "TRANSIENT_TX_DELAY_SECS=1" >>.env
echo "TRANSIENT_TX_DURATION_MIN_SECS=5" >>.env
echo "TRANSIENT_TX_DURATION_MAX_SECS=5" >>.env
docker compose up -d --force-recreate btc-simnet-control-plane

raw_hex="<signed raw transaction hex>"
txid="$(curl -sS --user foo:rpcpassword \
  --data-binary "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"sendrawtransaction\",\"params\":[\"$raw_hex\"]}" \
  http://127.0.0.1:18445/ | jq -r .result)"

# Visible immediately after the configured delay elapses, hidden during the
# configured duration, then visible again -- with no resubmission.
curl -sS --user foo:rpcpassword \
  --data-binary "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"getrawtransaction\",\"params\":[\"$txid\"]}" \
  http://127.0.0.1:18445/
```

See [CONTROL_PLANE.md](CONTROL_PLANE.md#transient-rpc-opt-in-fault-injection) and
[SETTINGS.md](SETTINGS.md#transient-transaction-visibility-opt-in-fault-injection).

## Declarative scenarios

Start the simnet plus its single control plane, then upload a scenario. The server waits
for bootstrap height 204 before executing any declared steps:

```bash
docker compose --profile minimal-api up -d --build
cargo run -p simchainctl -- scenario run scenarios/pause-then-burst.yml
```

Other shipped histories:

```bash
cargo run -p simchainctl -- scenario run scenarios/reorg-during-sync.yml
cargo run -p simchainctl -- scenario run scenarios/partition-node3.yml
```

Write a machine-readable CI artifact and propagate the job's stable exit code with:

```bash
cargo run -p simchainctl -- scenario run scenarios/reorg-during-sync.yml \
  --result results/reorg.json
```

For an external-test barrier, start `scenarios/ci-checkpoint.yml`, wait for
`mempool_loaded`, run the downstream assertions, then release it. See
[SCENARIOS.md](SCENARIOS.md) for the complete copy-paste workflow.

For a one-shot burst outside a YAML run:

```bash
./scripts/spam-burst.sh btc-simnet-node2 --txs 100 --outputs-per-tx 25
```

See [SCENARIOS.md](SCENARIOS.md) for the schema and failure cleanup policy.

## Peer management

Add a peer:

```bash
docker exec btc-simnet-node1 bitcoin-cli -regtest -rpcuser=foo -rpcpassword=rpcpassword addnode node2-p2p:18444 add
```

Inspect connected peers:

```bash
docker exec btc-simnet-node1 bitcoin-cli -regtest -rpcuser=foo -rpcpassword=rpcpassword getpeerinfo
```

## Network partitions

Partition runs are post-bootstrap only (node1 must be at height 204 or higher). This
job leases mining, spam, and node3's private network agent; mines three blocks on the
connected side and five on node3; heals; and witnesses the expected winner:

```bash
cargo run -p simchainctl -- partition start \
  --node node3 --main-blocks 3 --isolated-blocks 5 \
  --heal-delay-secs 15 --wait
```

Note who wins with those defaults: the **isolated** miner. Its 5-block branch is longer,
so on heal the connected side's three blocks are orphaned and every node reorgs onto
node3's chain — "main" means "still connected to node1", not "the side that wins".

The block counts must differ, otherwise the winning branch would be nondeterministic.
The allowed isolated miners are `node2` and `node3`. A failed or aborted job heals its
owned impairment and waits for convergence before releasing spam and mining. The old
manual detach/heal commands were removed because they had no TTL owner.

For a live demonstration, `--heal-delay-secs 15` leaves the two completed branches
visible to one-second RPC watchers before reconnection. The losing side reports the
reorg when the hold ends; the winning side simply keeps its existing tip.

Partitions cut the Docker P2P network path only. Host-side P2P connections through the
published ports (e.g. `localhost:18444` into node1) bypass the partition, so keep
external nodes disconnected during partition experiments.

## P2P latency and packet loss

Degrade a node's P2P link for a bounded number of seconds:

```bash
cargo run -p simchainctl -- degrade start \
  --node node2 --delay-ms 5000 --loss-pct 0 --seconds 30 --wait
```

While that job reports `observing_degraded_network`, mine from the same node in a second
pane:

```bash
cargo run -p simchainctl -- mine --node node2 --blocks 1 --wait
```

Netem shapes node2 egress only. The RPC mine returns immediately, while node1/node3 see
the block roughly five seconds later. Mine is the only exclusive job allowed to overlap
a degradation; independent degradations may also run on different nodes.

The convenience wrappers submit the same durable jobs:

```bash
./scripts/partition.sh start btc-simnet-node3 --main-blocks 3 --isolated-blocks 5 --heal-delay-secs 15
./scripts/degrade.sh start btc-simnet-node3 500 1 60s
```

The three resident agents each share one node namespace and receive only `NET_ADMIN`.
They have no host ports or Docker socket. Every impairment has an expiring lease; TTL
expiry clears nft/tc state if the control plane dies. Unbounded raw netem was removed.

Netem shapes egress only: it delays/drops packets the node sends, not packets it
receives. `--delay-ms 500` adds 500ms one way (RTT +500ms, not +1000ms); apply it to
both endpoints for symmetric latency. It also affects only the Docker P2P interface —
host-side P2P traffic through the published ports bypasses it.

## Bounded manual mining

Mine through the same leased job path as the dashboard, API, and MCP:

```bash
cargo run -p simchainctl -- mine --node node3 --blocks 1 --wait
```

## True shorter-chain rewind

Pause mining first when you want time to inspect the lower tip, then rewind all three
nodes by the same depth:

```bash
cargo run -p simchainctl -- mining pause
cargo run -p simchainctl -- rewind --blocks 3 --wait
```

The target must remain at or above bootstrap height 204 and the depth is limited to
100. Rewind is an administrative test action, not a proof-of-work reorg: node2, node3,
and node1 each receive `invalidateblock` because invalid-chain state does not propagate
over P2P. No replacement blocks are mined. Disconnected transactions may be reaccepted
into each node's mempool independently.

The job acquires spam and mining pause leases, persists the original tip, target tip,
and invalidation boundary before changing a node, then invalidates node2, node3, and
node1 in that order. A failure or abort after mutation calls `reconsiderblock` on all
three and verifies the original branch before cleanup. After success, continuous mining
returns to its previous desired state; keep it paused if you need the shorter height to
remain stable.

Resume and prove ordinary mining builds on the rewound ancestor:

```bash
cargo run -p simchainctl -- mining resume
cargo run -p simchainctl -- mine --node node2 --blocks 1 --wait
```

### Explorer/indexer recovery after a rewind

The bundled `mempool/electrs:v3.3.0` handles ordinary replacement-chain reorgs, but not
a rollback-only move to an ancestor it already indexed. It can therefore exit after a
true rewind that mines no replacement block. This does not affect Bitcoin Core,
mempools, or rewind safety. The dashboard and `simchainctl status` compare electrs's
exact indexed height and hash with node1 and report the explorer as degraded rather
than treating a reachable frontend as healthy.

If the selected Compose profile does not include electrs, there is no explorer side
effect and recovery is a no-op. If the `mempool` or `electrs` profile is running, use:

```bash
./scripts/recover-explorer.sh
```

The helper refuses to start an electrs service that was not already part of the stack;
it also treats a cleanly stopped electrs with no active mempool frontend as an unselected
profile. Otherwise it force-recreates only electrs, waits for both its height and hash
to equal node1, and reports the synchronized tip. Recreating is required; merely
restarting the same container retains its stale container-local `/tmp/electrs-db`. The
control plane deliberately has no Docker lifecycle access, so the dashboard displays
this command but cannot execute it.

## Bounded spam burst

Prepare the dedicated manual-burst capacity for the exact transaction count and shape.
Preparation may mine confirmation blocks, but it preserves the mining controller's
desired state:

```bash
cargo run -p simchainctl -- spam prepare \
  --node node3 --txs 10 --data-bytes 20000 \
  --fee-rate-sat-vb 25 --wait
```

Then submit the transactions through a separate server-side action job. The burst
itself never mines or starts branch funding, so mining can remain paused while the
transactions are inspected in the mempool:

```bash
cargo run -p simchainctl -- spam burst \
  --node node3 --txs 10 --data-bytes 20000 \
  --fee-rate-sat-vb 25 --wait
```

The dashboard exposes the same two-step flow. **Prepare capacity** and **Create tx
burst** both read the current Node, Transactions, Shape, shape-specific field, and
optional fee override. Leave **Override fee rate** disabled—or omit
`--fee-rate-sat-vb` in the CLI—to preserve the existing behavior: OUTPUT bursts use
the current live `SPAM_FEE`, while DATA bursts use its normal 1 sat/vB bulk premium.
When enabled, the selected sat/vB value is the exact fee rate for either shape. Prepare
capacity with the same override that will be used for submission. If capacity is
insufficient, the burst fails without partially preparing it and reports how many
usable branches exist versus how many are required.

## Miner-prioritized zero-fee faucet

Fund one or more externally controlled regtest addresses through the control plane:

```bash
cargo run -p simchainctl -- faucet \
  --to bcrt1q...=1btc \
  --to bcrt1p...=25000000sat \
  --source auto --wait
```

Amounts require an exact `btc` or `sat` suffix. The command prints its generated
idempotency UUID before submission; reuse it with `--idempotency-key` if the client
loses the response. `--wait` stops when the durable job has armed the same signed tx on
both miners. It does not wait indefinitely for mining.

Inspect treasury availability and follow delivery separately:

```bash
cargo run -p simchainctl -- faucet status
cargo run -p simchainctl -- faucet transfer TXID --watch --timeout 900
```

The transaction spends real regtest miner funds and pays exactly 0 sat in actual fees.
The displayed 100 BTC delta is virtual miner-local priority only; it is not paid or
transferred. While delivery is armed, another faucet, reorg, scenario, partition, or
degradation is rejected. Spam remains live, read operations remain available, and a
bounded manual mine is allowed.

If mining was manually paused before the request, the faucet restores that paused
state after arming. Mine the first block through the coordinated action, then watch the
transfer become confirmed:

```bash
cargo run -p simchainctl -- mine --node node3 --blocks 1 --wait
cargo run -p simchainctl -- faucet transfer TXID --watch
```

For `insufficient_faucet_funds`, inspect `faucet status`. Reduce the request, choose the
other source treasury, or lower `FAUCET_WALLET_RESERVE_BTC` and restart the control
plane only if the test's reserve policy permits it. Do not refill by weakening relay or
mempool policy. On a long-running simnet past regtest height 4950, this can also mean the
block subsidy has permanently reached 0 sat and the treasuries are no longer regaining
funds from mining — see [Coinbase subsidy and halving](SETTINGS.md#coinbase-subsidy-and-halving).

For `faucet_delivery_pending`, inspect the pending txid and both miner mempools, then
mine a block or let normal mining continue. The control-plane delivery guard repairs a
missing miner copy from its private durable transaction before manual mining. On a
control-plane restart it resumes the same prepared txid; it never constructs a second
payment. The private recovery record is in the `btc-simnet-control-state` named volume
and must not be copied into logs or public API output.

An abort before submission unlocks inputs and clears any priority entries. An abort
after either miner accepted the tx cannot retract it: the job reports the txid as
`aborted_after_submission`, clears owned virtual priority where possible, and the tx
may still confirm. Always inspect that transfer before issuing a replacement payment.

## UTXOs & balance

Get UTXOs:

```bash
docker exec btc-simnet-node3 bitcoin-cli -regtest -rpcuser=foo -rpcpassword=rpcpassword scantxoutset start '["addr(bcrt1q6rz28mcfaxtmd6v789l9rrlrusdprr9pz3cppk)"]'
```

Get total balance:

```bash
docker exec btc-simnet-node3 bitcoin-cli -regtest -rpcuser=foo -rpcpassword=rpcpassword scantxoutset start '["addr(bcrt1q6rz28mcfaxtmd6v789l9rrlrusdprr9pz3cppk)"]' | jq '[.unspents[].amount] | add'
```

## Snapshots

Archive the running chain (blocks, wallets, mempool) and bring it back later,
skipping bootstrap and funding (recipes: [SNAPSHOTS.md](SNAPSHOTS.md)):

```bash
./scripts/snapshot.sh save mysnap
./scripts/snapshot.sh restore mysnap
./scripts/snapshot.sh list
```

## Reorgs

Run a durable three-block reorg and wait for convergence and cleanup:

```bash
cargo run -p simchainctl -- reorg start --depth 3 --wait
```

Chaos reorg: replace them with empty blocks so orphaned transactions stay unconfirmed:

```bash
cargo run -p simchainctl -- reorg start --depth 3 --empty --wait
```

The standalone direct-RPC profile remains available for continuous low-level testing:

```bash
REORG_MODE=auto docker compose --profile reorg up btc-simnet-reorg
```
