# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/), and this
project does not yet follow a numbered release cadence.

## [Unreleased]

### Added

- Opt-in transient transaction visibility: a second, loopback-only Bitcoin JSON-RPC
  endpoint on the control plane (`ENABLE_TRANSIENT_TX_VISIBILITY`, default off) that
  simulates a load-balanced third-party RPC provider. A transaction submitted through
  the endpoint is accepted normally, then temporarily reported absent through configured
  lookups (`getrawtransaction`, `getmempoolentry`, `getrawmempool`), then visible again
  without resubmission. Node1's real mempool, consensus, and mining are never touched;
  only transactions submitted through the endpoint are ever affected. Recognizes both
  Bitcoin Core's positional-array and named-object JSON-RPC parameter forms for
  `sendrawtransaction`, `getrawtransaction`, and `getmempoolentry`. Lifecycle persistence is
  best-effort by design: a disk-write failure is logged and never fails the triggering RPC
  call. See
  [docs/SETTINGS.md](./docs/SETTINGS.md#transient-transaction-visibility-opt-in-fault-injection)
  and [docs/CONTROL_PLANE.md](./docs/CONTROL_PLANE.md#transient-rpc-opt-in-fault-injection).
