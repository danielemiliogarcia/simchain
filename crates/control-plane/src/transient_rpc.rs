//! Opt-in Bitcoin JSON-RPC fault-injection endpoint.
//!
//! A second, loopback-only Axum listener that authenticates with the shared
//! Bitcoin RPC credentials and forwards to node1. On a successful
//! `sendrawtransaction` received through this endpoint, it makes one stable
//! seeded decision to select the transaction. A selected transaction follows
//! a visible -> hidden -> visible lifecycle: during the hidden interval,
//! configured lookups (`getrawtransaction`, `getmempoolentry`,
//! `getrawmempool`) report the transaction as absent, exactly like a
//! load-balanced provider whose backend nodes briefly disagree. Bitcoin
//! Core's real mempool, consensus, and mining are never touched: this masks
//! the RPC view only, so restoration needs no rebroadcast. Selection is
//! origin-based -- only transactions submitted through this endpoint are
//! ever tracked, so the internal spammer and direct node1 traffic are
//! unaffected unless deliberately routed here.

use crate::storage;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::header::{AUTHORIZATION, WWW_AUTHENTICATE};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use bitcoincore_rpc::jsonrpc::{self, Client as JsonRpcClient};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Bounded retention for completed (restored) records. Not user-configurable:
/// the design's supported settings list does not include a retention knob,
/// and the fault window itself is seconds-to-minutes, so a generous fixed
/// bound keeps state bounded without adding surface area.
const RETENTION_MS: i64 = 24 * 60 * 60 * 1000;

/// Shared periodic sweep interval for transition-event emission and pruning.
/// One shared sweep, not one timer per transaction, per the design.
const SWEEP_INTERVAL: Duration = Duration::from_secs(2);

/// Sanity bound on configured delay/duration seconds so millisecond math
/// against a Unix-epoch clock cannot overflow `i64`. Ten years is far beyond
/// any plausible fault-injection window.
const MAX_REASONABLE_SECS: u64 = 315_360_000;

const CURRENT_SCHEMA_VERSION: u32 = 1;

const JSONRPC_PARSE_ERROR: i64 = -32700;
const JSONRPC_INVALID_REQUEST: i64 = -32600;
const JSONRPC_UPSTREAM_UNAVAILABLE: i64 = -32000;

// -----------------------------------------------------------------------
// Configuration
// -----------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[allow(clippy::enum_variant_names)] // names mirror the actual RPC method names
pub enum Lookup {
    #[serde(rename = "getrawtransaction")]
    GetRawTransaction,
    #[serde(rename = "getmempoolentry")]
    GetMempoolEntry,
    #[serde(rename = "getrawmempool")]
    GetRawMempool,
}

impl Lookup {
    fn parse_setting(name: &str) -> Option<Lookup> {
        match name {
            "getrawtransaction" => Some(Lookup::GetRawTransaction),
            "getmempoolentry" => Some(Lookup::GetMempoolEntry),
            "getrawmempool" => Some(Lookup::GetRawMempool),
            _ => None,
        }
    }

    /// Maps a single-txid-argument lookup method to its `Lookup`.
    /// `getrawmempool` is excluded: it is post-filtered, not short-circuited.
    fn single_target(method: &str) -> Option<Lookup> {
        match method {
            "getrawtransaction" => Some(Lookup::GetRawTransaction),
            "getmempoolentry" => Some(Lookup::GetMempoolEntry),
            _ => None,
        }
    }

    /// Bitcoin Core's real error code/message for this lookup's "not found"
    /// case, reproduced so a masked response is indistinguishable from a
    /// genuine absence.
    fn not_found_error(self) -> (i64, &'static str) {
        match self {
            Lookup::GetRawTransaction => (
                -5,
                "No such mempool or blockchain transaction. Use gettransaction for wallet transactions.",
            ),
            Lookup::GetMempoolEntry => (-5, "Transaction not in mempool"),
            Lookup::GetRawMempool => unreachable!("getrawmempool is filtered, not single-target"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TransientRpcConfig {
    pub enabled: bool,
    pub listen_addr: SocketAddr,
    pub probability_pct: u8,
    pub delay: Duration,
    pub duration_min: Duration,
    pub duration_max: Duration,
    pub seed: i64,
    pub lookups: BTreeSet<Lookup>,
    pub max_body_bytes: usize,
    pub max_batch: usize,
}

impl TransientRpcConfig {
    pub fn from_process_env() -> anyhow::Result<Self> {
        let enabled = parse_bool_env("ENABLE_TRANSIENT_TX_VISIBILITY", false)?;
        let listen_addr = env_or("TRANSIENT_RPC_LISTEN_ADDR", "0.0.0.0:18445")
            .parse::<SocketAddr>()
            .map_err(|error| anyhow::anyhow!("invalid TRANSIENT_RPC_LISTEN_ADDR: {error}"))?;
        let probability_pct = parse_percentage_env("TRANSIENT_TX_PROBABILITY_PCT", 100)?;
        let delay = parse_bounded_secs_env("TRANSIENT_TX_DELAY_SECS", 1)?;
        let duration_min = parse_bounded_secs_env("TRANSIENT_TX_DURATION_MIN_SECS", 5)?;
        let duration_max = parse_bounded_secs_env("TRANSIENT_TX_DURATION_MAX_SECS", 5)?;
        anyhow::ensure!(
            duration_min <= duration_max,
            "TRANSIENT_TX_DURATION_MIN_SECS must be <= TRANSIENT_TX_DURATION_MAX_SECS"
        );
        let seed = env_or("TRANSIENT_TX_SEED", "0")
            .parse::<i64>()
            .map_err(|error| anyhow::anyhow!("invalid TRANSIENT_TX_SEED: {error}"))?;
        let lookups = parse_lookups_env(
            "TRANSIENT_TX_LOOKUPS",
            "getrawtransaction,getmempoolentry,getrawmempool",
        )?;
        let max_body_bytes = parse_positive_usize_env("TRANSIENT_RPC_MAX_BODY_BYTES", 1_048_576)?;
        let max_batch = parse_positive_usize_env("TRANSIENT_RPC_MAX_BATCH", 100)?;

        Ok(Self {
            enabled,
            listen_addr,
            probability_pct,
            delay,
            duration_min,
            duration_max,
            seed,
            lookups,
            max_body_bytes,
            max_batch,
        })
    }
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn parse_bool_env(key: &str, default: bool) -> anyhow::Result<bool> {
    match std::env::var(key) {
        Err(_) => Ok(default),
        Ok(value) => match value.trim() {
            "true" => Ok(true),
            "false" => Ok(false),
            other => anyhow::bail!("invalid {key}: {other:?} (expected \"true\" or \"false\")"),
        },
    }
}

fn parse_percentage_env(key: &str, default: u8) -> anyhow::Result<u8> {
    let value = match std::env::var(key) {
        Err(_) => return Ok(default),
        Ok(value) => value,
    };
    let parsed = value
        .trim()
        .parse::<u32>()
        .map_err(|error| anyhow::anyhow!("invalid {key}: {error}"))?;
    anyhow::ensure!(parsed <= 100, "{key} must be between 0 and 100");
    Ok(parsed as u8)
}

fn parse_bounded_secs_env(key: &str, default: u64) -> anyhow::Result<Duration> {
    let value = match std::env::var(key) {
        Err(_) => return Ok(Duration::from_secs(default)),
        Ok(value) => value,
    };
    let parsed = value
        .trim()
        .parse::<u64>()
        .map_err(|error| anyhow::anyhow!("invalid {key}: {error}"))?;
    anyhow::ensure!(
        parsed <= MAX_REASONABLE_SECS,
        "{key} must be at most {MAX_REASONABLE_SECS} seconds"
    );
    Ok(Duration::from_secs(parsed))
}

fn parse_positive_usize_env(key: &str, default: usize) -> anyhow::Result<usize> {
    let value = match std::env::var(key) {
        Err(_) => return Ok(default),
        Ok(value) => value,
    };
    let parsed = value
        .trim()
        .parse::<usize>()
        .map_err(|error| anyhow::anyhow!("invalid {key}: {error}"))?;
    anyhow::ensure!(parsed > 0, "{key} must be positive");
    Ok(parsed)
}

fn parse_lookups_env(key: &str, default: &str) -> anyhow::Result<BTreeSet<Lookup>> {
    let value = env_or(key, default);
    let mut lookups = BTreeSet::new();
    for raw in value.split(',') {
        let name = raw.trim();
        if name.is_empty() {
            continue;
        }
        let lookup = Lookup::parse_setting(name)
            .ok_or_else(|| anyhow::anyhow!("invalid {key}: unknown lookup {name:?}"))?;
        lookups.insert(lookup);
    }
    Ok(lookups)
}

// -----------------------------------------------------------------------
// Clock
// -----------------------------------------------------------------------

pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_millis() as i64
    }
}

// -----------------------------------------------------------------------
// Deterministic, order-independent seeded selection
// -----------------------------------------------------------------------

fn fnv1a64(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &byte in data {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn domain_hash(domain: &str, seed: i64, txid: &str) -> u64 {
    let mut input = String::with_capacity(domain.len() + txid.len() + 24);
    input.push_str(domain);
    input.push(':');
    input.push_str(&seed.to_string());
    input.push(':');
    input.push_str(txid);
    fnv1a64(input.as_bytes())
}

fn is_selected(seed: i64, txid: &str, probability_pct: u8) -> bool {
    if probability_pct == 0 {
        return false;
    }
    if probability_pct >= 100 {
        return true;
    }
    let roll = domain_hash("simchain-transient-rpc:select", seed, txid) % 100;
    roll < probability_pct as u64
}

fn pick_duration(seed: i64, txid: &str, min: Duration, max: Duration) -> Duration {
    if max <= min {
        return min;
    }
    let span_secs = (max.as_secs() - min.as_secs()) + 1;
    let offset = domain_hash("simchain-transient-rpc:duration", seed, txid) % span_secs;
    min + Duration::from_secs(offset)
}

// -----------------------------------------------------------------------
// Persisted record and store
// -----------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransientTxRecord {
    pub raw_hex: String,
    pub accepted_at_ms: i64,
    pub hidden_at_ms: i64,
    pub restored_at_ms: i64,
    pub lookups: BTreeSet<Lookup>,
    #[serde(default)]
    pub hidden_event_emitted: bool,
    #[serde(default)]
    pub restored_event_emitted: bool,
}

impl TransientTxRecord {
    fn validate(&self, txid: &str) -> anyhow::Result<()> {
        anyhow::ensure!(!txid.is_empty(), "transient-rpc record has an empty txid");
        anyhow::ensure!(
            self.accepted_at_ms <= self.hidden_at_ms,
            "transient-rpc record {txid} has hidden_at before accepted_at"
        );
        anyhow::ensure!(
            self.hidden_at_ms <= self.restored_at_ms,
            "transient-rpc record {txid} has restored_at before hidden_at"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Visible,
    Hidden,
    Restored,
}

fn phase_at(record: &TransientTxRecord, now_ms: i64) -> Phase {
    if now_ms < record.hidden_at_ms {
        Phase::Visible
    } else if now_ms < record.restored_at_ms {
        Phase::Hidden
    } else {
        Phase::Restored
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedState {
    schema_version: u32,
    records: BTreeMap<String, TransientTxRecord>,
}

#[derive(Debug, Default)]
struct TransitionEvents {
    hidden: Vec<String>,
    restored: Vec<String>,
    pruned: usize,
}

#[derive(Debug)]
pub struct TransientRpcState {
    dir: PathBuf,
    path: PathBuf,
    records: Mutex<BTreeMap<String, TransientTxRecord>>,
}

impl TransientRpcState {
    pub fn open(state_dir: &Path) -> anyhow::Result<Self> {
        let dir = state_dir.join("transient-rpc");
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        if let Ok(ownership) = storage::dir_ownership(state_dir, 0o700) {
            let _ = std::os::unix::fs::chown(&dir, Some(ownership.uid), Some(ownership.gid));
        }
        let path = dir.join("state.json");
        let records = match fs::read_to_string(&path) {
            Ok(content) => {
                let persisted: PersistedState =
                    serde_json::from_str(&content).map_err(|error| {
                        anyhow::anyhow!(
                            "transient-rpc state {} is corrupt: {error}",
                            path.display()
                        )
                    })?;
                anyhow::ensure!(
                    persisted.schema_version == CURRENT_SCHEMA_VERSION,
                    "transient-rpc state {} has unsupported schema_version {}",
                    path.display(),
                    persisted.schema_version
                );
                for (txid, record) in &persisted.records {
                    record.validate(txid)?;
                }
                persisted.records
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            dir,
            path,
            records: Mutex::new(records),
        })
    }

    /// Writes the current record set to disk. Callers treat failure as
    /// non-fatal (log and continue): lifecycle persistence is best-effort by
    /// design, since a disk-write failure must not block or fail an
    /// application's broadcast, nor drop the in-memory selection decision
    /// that already governs this process's masking behavior. Only a
    /// restart racing a write failure can lose that decision's durability.
    fn persist(&self, records: &BTreeMap<String, TransientTxRecord>) -> anyhow::Result<()> {
        let persisted = PersistedState {
            schema_version: CURRENT_SCHEMA_VERSION,
            records: records.clone(),
        };
        let mut content = serde_json::to_string_pretty(&persisted)?;
        content.push('\n');
        let ownership = storage::dir_ownership(&self.dir, 0o600)?;
        storage::write_atomic(&self.path, &content, ownership)?;
        Ok(())
    }

    /// Atomically checks, decides, and (if selected) schedules a fresh
    /// record for `txid`. A duplicate successful submission is a no-op: the
    /// original schedule is never extended or reset. Holding the lock across
    /// the whole decision keeps concurrent duplicate submissions from
    /// racing into two competing schedules.
    pub fn record_if_selected(
        &self,
        txid: &str,
        raw_hex: &str,
        now_ms: i64,
        config: &TransientRpcConfig,
    ) {
        let mut records = self.records.lock().expect("transient rpc state lock");
        if records.contains_key(txid) {
            return;
        }
        if !is_selected(config.seed, txid, config.probability_pct) {
            return;
        }
        let duration = pick_duration(config.seed, txid, config.duration_min, config.duration_max);
        let hidden_at_ms = now_ms.saturating_add(config.delay.as_millis() as i64);
        let restored_at_ms = hidden_at_ms.saturating_add(duration.as_millis() as i64);
        let record = TransientTxRecord {
            raw_hex: raw_hex.to_string(),
            accepted_at_ms: now_ms,
            hidden_at_ms,
            restored_at_ms,
            lookups: config.lookups.clone(),
            hidden_event_emitted: false,
            restored_event_emitted: false,
        };
        records.insert(txid.to_string(), record);
        // Persistence failure here is deliberately non-fatal: the caller's
        // `sendrawtransaction` already succeeded upstream, and this
        // in-memory selection still governs masking for the rest of this
        // process's life regardless of whether the write below succeeds.
        if let Err(error) = self.persist(&records) {
            tracing::error!(
                "failed to persist transient-rpc selection for a submitted transaction: {error}"
            );
        }
    }

    /// True if `txid` is currently hidden from `lookup`, using the lookup
    /// set captured on the record at selection time (not the live config).
    pub fn is_masked(&self, txid: &str, lookup: Lookup, now_ms: i64) -> bool {
        let records = self.records.lock().expect("transient rpc state lock");
        match records.get(txid) {
            Some(record) => {
                record.lookups.contains(&lookup) && phase_at(record, now_ms) == Phase::Hidden
            }
            None => false,
        }
    }

    /// Snapshot of every txid currently hidden from `getrawmempool`, for
    /// bulk filtering without a lock re-acquisition per candidate txid.
    pub fn hidden_for_mempool(&self, now_ms: i64) -> HashSet<String> {
        let records = self.records.lock().expect("transient rpc state lock");
        records
            .iter()
            .filter(|(_, record)| {
                record.lookups.contains(&Lookup::GetRawMempool)
                    && phase_at(record, now_ms) == Phase::Hidden
            })
            .map(|(txid, _)| txid.clone())
            .collect()
    }

    #[cfg(test)]
    fn record(&self, txid: &str) -> Option<TransientTxRecord> {
        self.records
            .lock()
            .expect("transient rpc state lock")
            .get(txid)
            .cloned()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.records.lock().expect("transient rpc state lock").len()
    }

    /// Emits any not-yet-emitted hidden/restored transition (so restart
    /// resumes cleanly and each transition logs at most once) and prunes
    /// records that finished restoring more than [`RETENTION_MS`] ago.
    fn sweep(&self, now_ms: i64) -> TransitionEvents {
        let mut records = self.records.lock().expect("transient rpc state lock");
        let mut events = TransitionEvents::default();
        let mut dirty = false;

        for (txid, record) in records.iter_mut() {
            let phase = phase_at(record, now_ms);
            if !record.hidden_event_emitted && matches!(phase, Phase::Hidden | Phase::Restored) {
                record.hidden_event_emitted = true;
                events.hidden.push(txid.clone());
                dirty = true;
            }
            if !record.restored_event_emitted && phase == Phase::Restored {
                record.restored_event_emitted = true;
                events.restored.push(txid.clone());
                dirty = true;
            }
        }

        let before = records.len();
        records.retain(|_, record| {
            !(record.restored_event_emitted && now_ms - record.restored_at_ms > RETENTION_MS)
        });
        events.pruned = before - records.len();
        if events.pruned > 0 {
            dirty = true;
        }

        if dirty {
            // Same non-fatal treatment as `record_if_selected`: the
            // in-memory phase transitions above already took effect, so a
            // write failure only risks re-logging an already-emitted event
            // after a restart, never incorrect masking in this process.
            if let Err(error) = self.persist(&records) {
                tracing::error!("failed to persist transient-rpc sweep results: {error}");
            }
        }
        events
    }
}

fn log_sweep(events: &TransitionEvents) {
    for txid in &events.hidden {
        tracing::info!(
            txid,
            endpoint = "transient-rpc",
            "transient transaction hidden"
        );
    }
    for txid in &events.restored {
        tracing::info!(
            txid,
            endpoint = "transient-rpc",
            "transient transaction restored"
        );
    }
    if events.pruned > 0 {
        tracing::info!(
            count = events.pruned,
            "pruned completed transient-rpc records"
        );
    }
}

pub fn spawn_sweeper(state: Arc<TransientRpcState>, clock: Arc<dyn Clock>) {
    tokio::task::spawn_blocking(move || loop {
        log_sweep(&state.sweep(clock.now_ms()));
        std::thread::sleep(SWEEP_INTERVAL);
    });
}

// -----------------------------------------------------------------------
// Upstream forwarding
// -----------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct UpstreamCall {
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Clone)]
pub struct UpstreamOutcome {
    pub result: Option<Value>,
    pub error: Option<(i64, String)>,
}

impl UpstreamOutcome {
    fn ok(value: Value) -> Self {
        Self {
            result: Some(value),
            error: None,
        }
    }

    fn error(code: i64, message: String) -> Self {
        Self {
            result: None,
            error: Some((code, message)),
        }
    }
}

pub trait Upstream: Send + Sync {
    /// Forwards one or more calls to node1 in one batch, returning one
    /// outcome per call in the same order. An `Err` means the whole batch
    /// failed at the transport level (connect/timeout/protocol failure)
    /// before any per-call result was available.
    fn call_batch(&self, calls: &[UpstreamCall]) -> Result<Vec<UpstreamOutcome>, String>;
}

pub struct RpcUpstream {
    client: JsonRpcClient,
}

impl RpcUpstream {
    pub fn new(node1_url: &str) -> anyhow::Result<Self> {
        Ok(Self {
            client: simchain_common::create_jsonrpc_client(node1_url)?,
        })
    }
}

impl Upstream for RpcUpstream {
    fn call_batch(&self, calls: &[UpstreamCall]) -> Result<Vec<UpstreamOutcome>, String> {
        if calls.is_empty() {
            return Ok(Vec::new());
        }
        let raw_params: Vec<Option<Box<serde_json::value::RawValue>>> = calls
            .iter()
            .map(|call| {
                if call.params.is_null() {
                    None
                } else {
                    serde_json::value::to_raw_value(&call.params).ok()
                }
            })
            .collect();
        let requests: Vec<jsonrpc::Request> = calls
            .iter()
            .zip(raw_params.iter())
            .map(|(call, params)| {
                self.client
                    .build_request(call.method.as_str(), params.as_deref())
            })
            .collect();
        match self.client.send_batch(&requests) {
            Ok(responses) => Ok(responses
                .into_iter()
                .map(|maybe_response| match maybe_response {
                    Some(response) => outcome_from_response(response),
                    None => UpstreamOutcome::error(
                        JSONRPC_UPSTREAM_UNAVAILABLE,
                        "no response from upstream".to_string(),
                    ),
                })
                .collect()),
            Err(error) => Err(error.to_string()),
        }
    }
}

fn outcome_from_response(response: jsonrpc::Response) -> UpstreamOutcome {
    if let Some(error) = response.error {
        UpstreamOutcome::error(error.code as i64, error.message)
    } else {
        let value = response
            .result
            .map(|raw| serde_json::from_str(raw.get()).unwrap_or(Value::Null))
            .unwrap_or(Value::Null);
        UpstreamOutcome::ok(value)
    }
}

// -----------------------------------------------------------------------
// HTTP surface
// -----------------------------------------------------------------------

pub struct TransientRpcContext {
    pub config: TransientRpcConfig,
    pub state: Arc<TransientRpcState>,
    pub upstream: Arc<dyn Upstream>,
    pub clock: Arc<dyn Clock>,
    expected_authorization: String,
}

impl TransientRpcContext {
    pub fn new(
        config: TransientRpcConfig,
        state: Arc<TransientRpcState>,
        upstream: Arc<dyn Upstream>,
        clock: Arc<dyn Clock>,
        rpc_user: &str,
        rpc_pass: &str,
    ) -> Self {
        let expected_authorization = format!(
            "Basic {}",
            base64_encode(format!("{rpc_user}:{rpc_pass}").as_bytes())
        );
        Self {
            config,
            state,
            upstream,
            clock,
            expected_authorization,
        }
    }
}

pub fn router(ctx: Arc<TransientRpcContext>) -> Router {
    Router::new()
        .route("/", post(rpc_handler))
        .layer(DefaultBodyLimit::max(ctx.config.max_body_bytes))
        .layer(middleware::from_fn_with_state(
            ctx.clone(),
            require_basic_auth,
        ))
        .with_state(ctx)
}

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Minimal RFC 4648 base64 encoder. No new dependency is approved for this
/// change, and the only use is encoding the expected `user:pass` value once
/// at startup, so a small hand-rolled encoder is preferable to a new crate.
fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(BASE64_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(BASE64_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            BASE64_ALPHABET[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            BASE64_ALPHABET[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Constant-time-ish comparison so the auth guard is not a timing oracle.
/// Mirrors `api::token_matches`.
fn constant_time_eq(expected: &str, provided: &str) -> bool {
    let expected = expected.as_bytes();
    let provided = provided.as_bytes();
    if expected.len() != provided.len() {
        return false;
    }
    expected
        .iter()
        .zip(provided)
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

async fn require_basic_auth(
    State(ctx): State<Arc<TransientRpcContext>>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let authorized = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(|value| constant_time_eq(&ctx.expected_authorization, value))
        .unwrap_or(false);
    if authorized {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(WWW_AUTHENTICATE, "Basic realm=\"transient-rpc\"")],
        )
            .into_response()
    }
}

/// One parsed JSON-RPC request item. `id: None` means the field was absent
/// from the object (a JSON-RPC 2.0 notification: process it, but never
/// return a response entry for it). `id: Some(Value::Null)` means the
/// caller sent an explicit `"id": null`, which does get a response.
enum ParsedItem {
    Valid {
        id: Option<Value>,
        jsonrpc: Option<Value>,
        method: String,
        params: Value,
    },
    Invalid {
        id: Option<Value>,
        jsonrpc: Option<Value>,
    },
}

fn parse_item(value: Value) -> ParsedItem {
    let Value::Object(map) = value else {
        // Not an object at all: there is no "id" key to inspect for absence,
        // so this can never be treated as a notification. Force a response
        // (id null) rather than silently dropping the malformed item.
        return ParsedItem::Invalid {
            id: Some(Value::Null),
            jsonrpc: None,
        };
    };
    let id = map.get("id").cloned();
    let jsonrpc = map.get("jsonrpc").cloned();
    match map.get("method") {
        Some(Value::String(method)) => ParsedItem::Valid {
            id,
            jsonrpc,
            method: method.clone(),
            params: map.get("params").cloned().unwrap_or(Value::Null),
        },
        _ => ParsedItem::Invalid { id, jsonrpc },
    }
}

/// Reads a method's first RPC parameter, accepting both Bitcoin Core's
/// positional-array form (`"params": [value, ...]`) and its named-object
/// form (`"params": {"<param_name>": value, ...}`, supported by Core since
/// v0.19). `param_name` must be the real Bitcoin Core parameter name for
/// the method being read (e.g. `"txid"`, `"hexstring"`).
fn first_string_param(param_name: &str, params: &Value) -> Option<String> {
    match params {
        Value::Array(items) => items.first()?.as_str().map(str::to_string),
        Value::Object(map) => map.get(param_name)?.as_str().map(str::to_string),
        _ => None,
    }
}

fn build_response_object(
    jsonrpc_echo: Option<Value>,
    id: Value,
    outcome: UpstreamOutcome,
) -> Value {
    let mut map = Map::new();
    if let Some(jsonrpc) = jsonrpc_echo {
        map.insert("jsonrpc".to_string(), jsonrpc);
    }
    match outcome.error {
        Some((code, message)) => {
            map.insert("result".to_string(), Value::Null);
            map.insert(
                "error".to_string(),
                serde_json::json!({"code": code, "message": message}),
            );
        }
        None => {
            map.insert("result".to_string(), outcome.result.unwrap_or(Value::Null));
            map.insert("error".to_string(), Value::Null);
        }
    }
    map.insert("id".to_string(), id);
    Value::Object(map)
}

fn plain_error_response(status: StatusCode, id: Value, code: i64, message: &str) -> Response {
    let body = serde_json::json!({
        "result": Value::Null,
        "error": {"code": code, "message": message},
        "id": id,
    });
    (status, Json(body)).into_response()
}

async fn rpc_handler(State(ctx): State<Arc<TransientRpcContext>>, body: Bytes) -> Response {
    tokio::task::spawn_blocking(move || handle_body(&ctx, &body))
        .await
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn handle_body(ctx: &TransientRpcContext, body: &[u8]) -> Response {
    let value: Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => {
            return plain_error_response(
                StatusCode::BAD_REQUEST,
                Value::Null,
                JSONRPC_PARSE_ERROR,
                "Parse error",
            )
        }
    };

    match value {
        Value::Array(items) => handle_batch(ctx, items),
        Value::Object(_) => handle_single(ctx, value),
        _ => plain_error_response(
            StatusCode::BAD_REQUEST,
            Value::Null,
            JSONRPC_INVALID_REQUEST,
            "Invalid Request",
        ),
    }
}

fn handle_single(ctx: &TransientRpcContext, item: Value) -> Response {
    let parsed = parse_item(item);
    let mut responses = process_items(ctx, vec![parsed]);
    match responses.remove(0) {
        Some(value) => (StatusCode::OK, Json(value)).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

fn handle_batch(ctx: &TransientRpcContext, items: Vec<Value>) -> Response {
    if items.is_empty() {
        return plain_error_response(
            StatusCode::BAD_REQUEST,
            Value::Null,
            JSONRPC_INVALID_REQUEST,
            "Invalid Request",
        );
    }
    if items.len() > ctx.config.max_batch {
        return plain_error_response(
            StatusCode::BAD_REQUEST,
            Value::Null,
            JSONRPC_INVALID_REQUEST,
            "batch too large",
        );
    }
    let parsed: Vec<ParsedItem> = items.into_iter().map(parse_item).collect();
    let responses: Vec<Value> = process_items(ctx, parsed).into_iter().flatten().collect();
    if responses.is_empty() {
        StatusCode::NO_CONTENT.into_response()
    } else {
        (StatusCode::OK, Json(Value::Array(responses))).into_response()
    }
}

/// What happens to a forwarded call's result before it is returned.
enum Post {
    None,
    SendRawTransaction,
    FilterMempool,
}

enum Action {
    Invalid,
    Synthetic {
        code: i64,
        message: &'static str,
    },
    Forward {
        method: String,
        params: Value,
        post: Post,
    },
}

fn plan_action(ctx: &TransientRpcContext, method: &str, params: &Value, now_ms: i64) -> Action {
    if let Some(lookup) = Lookup::single_target(method) {
        if let Some(txid) = first_string_param("txid", params) {
            if ctx.state.is_masked(&txid, lookup, now_ms) {
                let (code, message) = lookup.not_found_error();
                return Action::Synthetic { code, message };
            }
        }
        return Action::Forward {
            method: method.to_string(),
            params: params.clone(),
            post: Post::None,
        };
    }
    if method == "getrawmempool" {
        return Action::Forward {
            method: method.to_string(),
            params: params.clone(),
            post: Post::FilterMempool,
        };
    }
    if method == "sendrawtransaction" {
        return Action::Forward {
            method: method.to_string(),
            params: params.clone(),
            post: Post::SendRawTransaction,
        };
    }
    Action::Forward {
        method: method.to_string(),
        params: params.clone(),
        post: Post::None,
    }
}

fn finalize_outcome(
    ctx: &TransientRpcContext,
    params: &Value,
    post: Post,
    outcome: UpstreamOutcome,
    now_ms: i64,
) -> UpstreamOutcome {
    match post {
        Post::None => outcome,
        Post::SendRawTransaction => {
            if outcome.error.is_none() {
                if let Some(Value::String(txid)) = &outcome.result {
                    if let Some(raw_hex) = first_string_param("hexstring", params) {
                        ctx.state
                            .record_if_selected(txid, &raw_hex, now_ms, &ctx.config);
                    }
                }
            }
            outcome
        }
        Post::FilterMempool => match outcome.result {
            Some(result) => UpstreamOutcome {
                result: Some(filter_mempool_result(ctx, result, now_ms)),
                error: outcome.error,
            },
            None => outcome,
        },
    }
}

fn filter_mempool_result(ctx: &TransientRpcContext, result: Value, now_ms: i64) -> Value {
    let hidden = ctx.state.hidden_for_mempool(now_ms);
    if hidden.is_empty() {
        return result;
    }
    match result {
        Value::Array(txids) => Value::Array(
            txids
                .into_iter()
                .filter(|txid| !matches!(txid.as_str(), Some(txid) if hidden.contains(txid)))
                .collect(),
        ),
        Value::Object(mut map) => {
            for txid in &hidden {
                map.remove(txid);
            }
            Value::Object(map)
        }
        other => other,
    }
}

fn process_items(ctx: &TransientRpcContext, items: Vec<ParsedItem>) -> Vec<Option<Value>> {
    let now_ms = ctx.clock.now_ms();
    let actions: Vec<Action> = items
        .iter()
        .map(|item| match item {
            ParsedItem::Invalid { .. } => Action::Invalid,
            ParsedItem::Valid { method, params, .. } => plan_action(ctx, method, params, now_ms),
        })
        .collect();

    let mut upstream_batch = Vec::new();
    let mut upstream_positions = Vec::new();
    for (index, action) in actions.iter().enumerate() {
        if let Action::Forward { method, params, .. } = action {
            upstream_positions.push(index);
            upstream_batch.push(UpstreamCall {
                method: method.clone(),
                params: params.clone(),
            });
        }
    }

    let upstream_results: Vec<UpstreamOutcome> = if upstream_batch.is_empty() {
        Vec::new()
    } else {
        match ctx.upstream.call_batch(&upstream_batch) {
            Ok(results) => results,
            Err(error) => {
                tracing::warn!("transient-rpc upstream request failed: {error}");
                upstream_batch
                    .iter()
                    .map(|_| {
                        UpstreamOutcome::error(
                            JSONRPC_UPSTREAM_UNAVAILABLE,
                            "Upstream request failed".to_string(),
                        )
                    })
                    .collect()
            }
        }
    };

    let mut upstream_slots: Vec<Option<UpstreamOutcome>> = vec![None; items.len()];
    for (position, outcome) in upstream_positions.into_iter().zip(upstream_results) {
        upstream_slots[position] = Some(outcome);
    }

    let mut actions = actions;
    items
        .into_iter()
        .zip(actions.drain(..))
        .zip(upstream_slots)
        .map(|((item, action), upstream_outcome)| {
            let (id, jsonrpc_echo) = match &item {
                ParsedItem::Valid { id, jsonrpc, .. } | ParsedItem::Invalid { id, jsonrpc } => {
                    (id.clone(), jsonrpc.clone())
                }
            };
            let is_notification = id.is_none();
            let id_value = id.unwrap_or(Value::Null);

            let outcome = match action {
                Action::Invalid => {
                    UpstreamOutcome::error(JSONRPC_INVALID_REQUEST, "Invalid Request".to_string())
                }
                Action::Synthetic { code, message } => {
                    UpstreamOutcome::error(code, message.to_string())
                }
                Action::Forward { params, post, .. } => {
                    let outcome = upstream_outcome.expect("forwarded action has an upstream slot");
                    finalize_outcome(ctx, &params, post, outcome, now_ms)
                }
            };

            if is_notification {
                None
            } else {
                Some(build_response_object(jsonrpc_echo, id_value, outcome))
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, Request as HttpRequest};
    use http_body_util::BodyExt;
    use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
    use std::sync::Mutex as StdMutex;
    use tower::ServiceExt;

    // -- config parsing --------------------------------------------------

    fn clear_env() {
        for key in [
            "ENABLE_TRANSIENT_TX_VISIBILITY",
            "TRANSIENT_RPC_LISTEN_ADDR",
            "TRANSIENT_TX_PROBABILITY_PCT",
            "TRANSIENT_TX_DELAY_SECS",
            "TRANSIENT_TX_DURATION_MIN_SECS",
            "TRANSIENT_TX_DURATION_MAX_SECS",
            "TRANSIENT_TX_SEED",
            "TRANSIENT_TX_LOOKUPS",
            "TRANSIENT_RPC_MAX_BODY_BYTES",
            "TRANSIENT_RPC_MAX_BATCH",
        ] {
            std::env::remove_var(key);
        }
    }

    #[test]
    fn defaults_are_disabled_and_full_lookup_set() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_env();
        let config = TransientRpcConfig::from_process_env().expect("config");
        assert!(!config.enabled);
        assert_eq!(config.probability_pct, 100);
        assert_eq!(config.delay, Duration::from_secs(1));
        assert_eq!(config.duration_min, Duration::from_secs(5));
        assert_eq!(config.duration_max, Duration::from_secs(5));
        assert_eq!(config.seed, 0);
        assert_eq!(config.lookups.len(), 3);
        assert_eq!(config.max_body_bytes, 1_048_576);
        assert_eq!(config.max_batch, 100);
    }

    #[test]
    fn invalid_percentage_fails_startup_naming_the_setting() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_env();
        std::env::set_var("TRANSIENT_TX_PROBABILITY_PCT", "101");
        let error = TransientRpcConfig::from_process_env().expect_err("must reject");
        assert!(error.to_string().contains("TRANSIENT_TX_PROBABILITY_PCT"));
        clear_env();
    }

    #[test]
    fn invalid_seed_fails_startup() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_env();
        std::env::set_var("TRANSIENT_TX_SEED", "not-a-number");
        let error = TransientRpcConfig::from_process_env().expect_err("must reject");
        assert!(error.to_string().contains("TRANSIENT_TX_SEED"));
        clear_env();
    }

    #[test]
    fn unknown_lookup_fails_startup() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_env();
        std::env::set_var("TRANSIENT_TX_LOOKUPS", "getrawtransaction,bogus");
        let error = TransientRpcConfig::from_process_env().expect_err("must reject");
        assert!(error.to_string().contains("TRANSIENT_TX_LOOKUPS"));
        clear_env();
    }

    #[test]
    fn invalid_listen_addr_fails_startup() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_env();
        std::env::set_var("TRANSIENT_RPC_LISTEN_ADDR", "not-an-address");
        let error = TransientRpcConfig::from_process_env().expect_err("must reject");
        assert!(error.to_string().contains("TRANSIENT_RPC_LISTEN_ADDR"));
        clear_env();
    }

    #[test]
    fn invalid_batch_and_body_limits_fail_startup() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_env();
        std::env::set_var("TRANSIENT_RPC_MAX_BATCH", "0");
        let error = TransientRpcConfig::from_process_env().expect_err("must reject");
        assert!(error.to_string().contains("TRANSIENT_RPC_MAX_BATCH"));
        clear_env();
        std::env::set_var("TRANSIENT_RPC_MAX_BODY_BYTES", "0");
        let error = TransientRpcConfig::from_process_env().expect_err("must reject");
        assert!(error.to_string().contains("TRANSIENT_RPC_MAX_BODY_BYTES"));
        clear_env();
    }

    #[test]
    fn min_greater_than_max_fails_startup() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_env();
        std::env::set_var("TRANSIENT_TX_DURATION_MIN_SECS", "10");
        std::env::set_var("TRANSIENT_TX_DURATION_MAX_SECS", "5");
        let error = TransientRpcConfig::from_process_env().expect_err("must reject");
        assert!(error.to_string().contains("DURATION_MIN_SECS"));
        clear_env();
    }

    #[test]
    fn overflow_sized_time_fails_startup() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_env();
        std::env::set_var("TRANSIENT_TX_DELAY_SECS", "99999999999999999999");
        let error = TransientRpcConfig::from_process_env().expect_err("must reject");
        assert!(error.to_string().contains("TRANSIENT_TX_DELAY_SECS"));
        clear_env();
        std::env::set_var("TRANSIENT_TX_DELAY_SECS", "99999999999");
        let error = TransientRpcConfig::from_process_env().expect_err("must reject");
        assert!(error.to_string().contains("TRANSIENT_TX_DELAY_SECS"));
        clear_env();
    }

    // A process-wide env-var lock: `std::env::set_var` mutates global state,
    // so these config tests must not interleave with each other across
    // `cargo test`'s default multi-threaded runner within this module.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    // -- selection/duration hashing --------------------------------------

    #[test]
    fn probability_zero_never_selects_and_hundred_always_selects() {
        for txid in ["a", "b", "deadbeef"] {
            assert!(!is_selected(0, txid, 0));
            assert!(is_selected(0, txid, 100));
        }
    }

    #[test]
    fn selection_is_deterministic_and_order_independent() {
        let seed = 42;
        let txids = ["tx-a", "tx-b", "tx-c", "tx-d", "tx-e"];
        let forward: Vec<bool> = txids.iter().map(|t| is_selected(seed, t, 50)).collect();
        let mut reversed_ids: Vec<&str> = txids.to_vec();
        reversed_ids.reverse();
        let backward: Vec<bool> = reversed_ids
            .iter()
            .map(|t| is_selected(seed, t, 50))
            .collect();
        let mut backward = backward;
        backward.reverse();
        assert_eq!(forward, backward);

        let durations: Vec<Duration> = txids
            .iter()
            .map(|t| pick_duration(seed, t, Duration::from_secs(1), Duration::from_secs(10)))
            .collect();
        let durations_again: Vec<Duration> = txids
            .iter()
            .map(|t| pick_duration(seed, t, Duration::from_secs(1), Duration::from_secs(10)))
            .collect();
        assert_eq!(durations, durations_again);
    }

    #[test]
    fn different_seed_can_change_selection_or_duration() {
        // Not guaranteed for every txid, but across a spread of txids at
        // least one must differ, proving the seed is load-bearing.
        let txids: Vec<String> = (0..40).map(|i| format!("txid-{i}")).collect();
        let selected_a: Vec<bool> = txids.iter().map(|t| is_selected(1, t, 50)).collect();
        let selected_b: Vec<bool> = txids.iter().map(|t| is_selected(2, t, 50)).collect();
        assert_ne!(selected_a, selected_b);
    }

    #[test]
    fn duration_range_endpoints_are_inclusive() {
        let mut saw_min = false;
        let mut saw_max = false;
        for i in 0..200 {
            let txid = format!("range-{i}");
            let d = pick_duration(7, &txid, Duration::from_secs(1), Duration::from_secs(3));
            assert!(d >= Duration::from_secs(1) && d <= Duration::from_secs(3));
            saw_min |= d == Duration::from_secs(1);
            saw_max |= d == Duration::from_secs(3);
        }
        assert!(saw_min && saw_max);
    }

    #[test]
    fn duration_is_fixed_when_min_equals_max() {
        for i in 0..20 {
            let txid = format!("fixed-{i}");
            let d = pick_duration(1, &txid, Duration::from_secs(5), Duration::from_secs(5));
            assert_eq!(d, Duration::from_secs(5));
        }
    }

    // -- phase computation -------------------------------------------------

    fn record(accepted: i64, hidden: i64, restored: i64) -> TransientTxRecord {
        TransientTxRecord {
            raw_hex: "00".to_string(),
            accepted_at_ms: accepted,
            hidden_at_ms: hidden,
            restored_at_ms: restored,
            lookups: BTreeSet::from([Lookup::GetRawTransaction]),
            hidden_event_emitted: false,
            restored_event_emitted: false,
        }
    }

    #[test]
    fn phase_transitions_across_the_lifecycle() {
        let r = record(0, 1000, 6000);
        assert_eq!(phase_at(&r, 0), Phase::Visible);
        assert_eq!(phase_at(&r, 999), Phase::Visible);
        assert_eq!(phase_at(&r, 1000), Phase::Hidden);
        assert_eq!(phase_at(&r, 5999), Phase::Hidden);
        assert_eq!(phase_at(&r, 6000), Phase::Restored);
        assert_eq!(phase_at(&r, 999_999), Phase::Restored);
    }

    #[test]
    fn zero_duration_has_no_observable_hidden_interval() {
        let r = record(0, 1000, 1000);
        assert_eq!(phase_at(&r, 999), Phase::Visible);
        assert_eq!(phase_at(&r, 1000), Phase::Restored);
    }

    #[test]
    fn zero_delay_permits_immediate_hiding() {
        let r = record(1000, 1000, 2000);
        assert_eq!(phase_at(&r, 1000), Phase::Hidden);
    }

    // -- store -------------------------------------------------------------

    fn test_config(
        seed: i64,
        probability_pct: u8,
        delay_secs: u64,
        duration_secs: u64,
    ) -> TransientRpcConfig {
        TransientRpcConfig {
            enabled: true,
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            probability_pct,
            delay: Duration::from_secs(delay_secs),
            duration_min: Duration::from_secs(duration_secs),
            duration_max: Duration::from_secs(duration_secs),
            seed,
            lookups: BTreeSet::from([
                Lookup::GetRawTransaction,
                Lookup::GetMempoolEntry,
                Lookup::GetRawMempool,
            ]),
            max_body_bytes: 1_048_576,
            max_batch: 100,
        }
    }

    #[test]
    fn duplicate_submission_keeps_the_original_schedule() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = TransientRpcState::open(dir.path()).expect("state");
        let config = test_config(1, 100, 1, 5);
        state.record_if_selected("tx1", "aa", 1_000, &config);
        let first = state.record("tx1").expect("record");
        state.record_if_selected("tx1", "aa", 50_000, &config);
        let second = state.record("tx1").expect("record");
        assert_eq!(first, second);
        assert_eq!(state.len(), 1);
    }

    #[test]
    fn probability_zero_creates_no_record() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = TransientRpcState::open(dir.path()).expect("state");
        let config = test_config(1, 0, 1, 5);
        state.record_if_selected("tx1", "aa", 1_000, &config);
        assert_eq!(state.len(), 0);
    }

    #[test]
    fn concurrent_duplicate_submissions_produce_one_schedule() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = Arc::new(TransientRpcState::open(dir.path()).expect("state"));
        let config = Arc::new(test_config(1, 100, 1, 5));
        let mut handles = Vec::new();
        for _ in 0..16 {
            let state = state.clone();
            let config = config.clone();
            handles.push(std::thread::spawn(move || {
                state.record_if_selected("shared-tx", "aa", 1_000, &config);
            }));
        }
        for handle in handles {
            handle.join().expect("thread");
        }
        assert_eq!(state.len(), 1);
    }

    #[test]
    fn record_if_selected_survives_persist_failure() {
        // Durability is explicitly best-effort here: a disk-write failure
        // must not stop the in-memory selection from taking effect, since
        // the upstream broadcast already succeeded by the time this runs.
        let dir = tempfile::tempdir().expect("tempdir");
        let state = TransientRpcState::open(dir.path()).expect("state");
        let subdir = dir.path().join("transient-rpc");
        fs::set_permissions(&subdir, fs::Permissions::from_mode(0o500)).expect("chmod");

        let config = test_config(1, 100, 0, 5);
        state.record_if_selected("tx1", "aa", 0, &config);

        fs::set_permissions(&subdir, fs::Permissions::from_mode(0o700)).expect("restore chmod");

        assert_eq!(state.len(), 1);
        assert!(state.is_masked("tx1", Lookup::GetRawTransaction, 0));
        assert!(!subdir.join("state.json").exists());
    }

    #[test]
    fn sweep_survives_persist_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = TransientRpcState::open(dir.path()).expect("state");
        let config = test_config(1, 100, 0, 0);
        state.record_if_selected("tx1", "aa", 0, &config);

        let subdir = dir.path().join("transient-rpc");
        fs::set_permissions(&subdir, fs::Permissions::from_mode(0o500)).expect("chmod");
        let events = state.sweep(0);
        fs::set_permissions(&subdir, fs::Permissions::from_mode(0o700)).expect("restore chmod");

        // The in-memory transition still fires exactly once even though the
        // write recording it failed.
        assert_eq!(events.hidden, vec!["tx1".to_string()]);
        assert_eq!(events.restored, vec!["tx1".to_string()]);
        let events_again = state.sweep(0);
        assert!(events_again.hidden.is_empty());
        assert!(events_again.restored.is_empty());
    }

    #[test]
    fn corrupt_state_file_fails_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let subdir = dir.path().join("transient-rpc");
        fs::create_dir_all(&subdir).expect("subdir");
        fs::write(subdir.join("state.json"), "{not json").expect("write");
        let error = TransientRpcState::open(dir.path()).expect_err("must fail closed");
        assert!(error.to_string().contains("corrupt"));
    }

    #[test]
    fn sweep_emits_each_transition_once_and_prunes_after_retention() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = TransientRpcState::open(dir.path()).expect("state");
        let config = test_config(1, 100, 0, 0);
        state.record_if_selected("tx1", "aa", 0, &config);

        let events = state.sweep(0);
        assert_eq!(events.hidden, vec!["tx1".to_string()]);
        assert_eq!(events.restored, vec!["tx1".to_string()]);

        let events_again = state.sweep(0);
        assert!(events_again.hidden.is_empty());
        assert!(events_again.restored.is_empty());

        let events_pruned = state.sweep(RETENTION_MS + 1);
        assert_eq!(events_pruned.pruned, 1);
        assert_eq!(state.len(), 0);
    }

    #[test]
    fn restart_resumes_and_emits_overdue_restoration_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        {
            let state = TransientRpcState::open(dir.path()).expect("state");
            let config = test_config(1, 100, 0, 1);
            state.record_if_selected("tx1", "aa", 0, &config);
        }
        // Reopen (simulating a restart) long after restoration was due.
        let state = TransientRpcState::open(dir.path()).expect("reopened state");
        let events = state.sweep(10_000);
        assert_eq!(events.restored, vec!["tx1".to_string()]);
        let events_again = state.sweep(10_001);
        assert!(events_again.restored.is_empty());
    }

    #[test]
    fn restart_resumes_scheduled_and_currently_hidden_records() {
        let dir = tempfile::tempdir().expect("tempdir");
        {
            let state = TransientRpcState::open(dir.path()).expect("state");
            // Long delay: still scheduled (not yet hidden) at restart.
            let scheduled_config = test_config(1, 100, 100, 5);
            state.record_if_selected("scheduled-tx", "aa", 0, &scheduled_config);
            // Short delay, long duration: currently hidden at restart.
            let hidden_config = test_config(1, 100, 1, 100);
            state.record_if_selected("hidden-tx", "bb", 0, &hidden_config);
        }

        // Reopen (simulating a restart) while "hidden-tx" is inside its
        // hidden window (hidden_at=1_000ms, restored_at=101_000ms) and
        // "scheduled-tx" has not yet reached its hidden_at (100_000ms).
        let state = TransientRpcState::open(dir.path()).expect("reopened state");
        let now_ms = 50_000;
        assert!(!state.is_masked("scheduled-tx", Lookup::GetRawTransaction, now_ms));
        assert!(state.is_masked("hidden-tx", Lookup::GetRawTransaction, now_ms));
        let hidden_set = state.hidden_for_mempool(now_ms);
        assert!(hidden_set.contains("hidden-tx"));
        assert!(!hidden_set.contains("scheduled-tx"));

        // Resumed phases keep advancing normally past the restart.
        assert!(state.is_masked("scheduled-tx", Lookup::GetRawTransaction, 100_500));
        assert!(!state.is_masked("hidden-tx", Lookup::GetRawTransaction, 101_500));
    }

    // -- HTTP layer ----------------------------------------------------------

    struct MockUpstream {
        calls: StdMutex<Vec<UpstreamCall>>,
        fail: AtomicBool,
    }

    impl MockUpstream {
        fn new() -> Self {
            Self {
                calls: StdMutex::new(Vec::new()),
                fail: AtomicBool::new(false),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    impl Upstream for MockUpstream {
        fn call_batch(&self, calls: &[UpstreamCall]) -> Result<Vec<UpstreamOutcome>, String> {
            self.calls.lock().unwrap().extend(calls.iter().cloned());
            if self.fail.load(Ordering::SeqCst) {
                return Err("mock transport failure".to_string());
            }
            Ok(calls
                .iter()
                .map(|call| match call.method.as_str() {
                    "sendrawtransaction" => {
                        let raw = first_string_param("hexstring", &call.params);
                        match raw.as_deref() {
                            Some("bad-hex") => {
                                UpstreamOutcome::error(-26, "bad-txns-rejected".to_string())
                            }
                            Some(raw_hex) => UpstreamOutcome::ok(Value::String(mock_txid(raw_hex))),
                            None => UpstreamOutcome::error(-1, "missing param".to_string()),
                        }
                    }
                    "getrawtransaction" => {
                        UpstreamOutcome::ok(Value::String("cafebabe".to_string()))
                    }
                    "getmempoolentry" => UpstreamOutcome::ok(serde_json::json!({"vsize": 200})),
                    "getrawmempool" => {
                        let verbose = call
                            .params
                            .as_array()
                            .and_then(|p| p.first())
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        if verbose {
                            UpstreamOutcome::ok(serde_json::json!({
                                "tx-visible": {"vsize": 100},
                                "tx-hidden": {"vsize": 100},
                            }))
                        } else {
                            UpstreamOutcome::ok(serde_json::json!(["tx-visible", "tx-hidden"]))
                        }
                    }
                    "other_method" => UpstreamOutcome::ok(Value::Bool(true)),
                    _ => UpstreamOutcome::error(-32601, "Method not found".to_string()),
                })
                .collect())
        }
    }

    fn mock_txid(raw_hex: &str) -> String {
        format!("{raw_hex}-txid")
    }

    struct FakeClock(AtomicI64);

    impl FakeClock {
        fn new(now_ms: i64) -> Self {
            Self(AtomicI64::new(now_ms))
        }

        fn set(&self, now_ms: i64) {
            self.0.store(now_ms, Ordering::SeqCst);
        }
    }

    impl Clock for FakeClock {
        fn now_ms(&self) -> i64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    struct Fixture {
        router: Router,
        state: Arc<TransientRpcState>,
        upstream: Arc<MockUpstream>,
        clock: Arc<FakeClock>,
        _dir: tempfile::TempDir,
    }

    fn fixture(config: TransientRpcConfig) -> Fixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = Arc::new(TransientRpcState::open(dir.path()).expect("state"));
        let upstream = Arc::new(MockUpstream::new());
        let clock = Arc::new(FakeClock::new(1_000_000));
        let ctx = Arc::new(TransientRpcContext::new(
            config,
            state.clone(),
            upstream.clone(),
            clock.clone(),
            "foo",
            "rpcpassword",
        ));
        Fixture {
            router: router(ctx),
            state,
            upstream,
            clock,
            _dir: dir,
        }
    }

    fn auth_header() -> String {
        format!("Basic {}", base64_encode(b"foo:rpcpassword"))
    }

    fn post_json(body: Value, auth: Option<&str>) -> HttpRequest<Body> {
        let mut builder = HttpRequest::post("/").header(header::CONTENT_TYPE, "application/json");
        if let Some(auth) = auth {
            builder = builder.header(header::AUTHORIZATION, auth);
        }
        builder.body(Body::from(body.to_string())).expect("request")
    }

    async fn send(router: &Router, request: HttpRequest<Body>) -> (StatusCode, Bytes) {
        let response = router.clone().oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        (status, bytes)
    }

    fn json_body(bytes: &Bytes) -> Value {
        serde_json::from_slice(bytes).expect("json body")
    }

    #[tokio::test]
    async fn missing_auth_is_rejected_without_forwarding() {
        let fx = fixture(test_config(1, 100, 1, 5));
        let (status, _) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "getblockcount", "id": 1}),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(fx.upstream.call_count(), 0);
    }

    #[tokio::test]
    async fn wrong_auth_is_rejected_without_forwarding() {
        let fx = fixture(test_config(1, 100, 1, 5));
        let (status, _) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "getblockcount", "id": 1}),
                Some("Basic d3Jvbmc6d3Jvbmc="),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(fx.upstream.call_count(), 0);
    }

    #[tokio::test]
    async fn malformed_json_is_rejected() {
        let fx = fixture(test_config(1, 100, 1, 5));
        let request = HttpRequest::post("/")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, auth_header())
            .body(Body::from("{not json"))
            .expect("request");
        let (status, body) = send(&fx.router, request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json_body(&body)["error"]["code"], JSONRPC_PARSE_ERROR);
        assert_eq!(fx.upstream.call_count(), 0);
    }

    #[tokio::test]
    async fn empty_batch_is_rejected() {
        let fx = fixture(test_config(1, 100, 1, 5));
        let (status, _) = send(
            &fx.router,
            post_json(serde_json::json!([]), Some(&auth_header())),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn oversized_batch_is_rejected_without_forwarding() {
        let mut config = test_config(1, 100, 1, 5);
        config.max_batch = 2;
        let fx = fixture(config);
        let batch: Vec<Value> = (0..3)
            .map(|i| serde_json::json!({"method": "getblockcount", "id": i}))
            .collect();
        let (status, _) = send(
            &fx.router,
            post_json(Value::Array(batch), Some(&auth_header())),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(fx.upstream.call_count(), 0);
    }

    #[tokio::test]
    async fn oversized_body_is_rejected() {
        let mut config = test_config(1, 100, 1, 5);
        config.max_body_bytes = 16;
        let fx = fixture(config);
        let (status, _) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "getblockcount", "params": [1,2,3,4,5,6,7,8,9], "id": 1}),
                Some(&auth_header()),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn plain_passthrough_forwards_unchanged() {
        let fx = fixture(test_config(1, 100, 1, 5));
        let (status, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "other_method", "id": 7, "jsonrpc": "2.0"}),
                Some(&auth_header()),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = json_body(&body);
        assert_eq!(body["id"], 7);
        assert_eq!(body["jsonrpc"], "2.0");
        assert_eq!(body["result"], true);
        assert_eq!(body["error"], Value::Null);
        assert_eq!(fx.upstream.call_count(), 1);
    }

    #[tokio::test]
    async fn selected_transaction_lifecycle_masks_and_then_restores() {
        let fx = fixture(test_config(1, 100, 1, 5));
        let (status, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "sendrawtransaction", "params": ["deadbeef", 0], "id": 1}),
                Some(&auth_header()),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let txid = json_body(&body)["result"].as_str().unwrap().to_string();
        assert_eq!(fx.state.len(), 1);

        // Before the delay elapses: still visible.
        let (_, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "getrawtransaction", "params": [txid], "id": 2}),
                Some(&auth_header()),
            ),
        )
        .await;
        assert_eq!(json_body(&body)["result"], "cafebabe");

        // Advance into the hidden window.
        fx.clock.set(1_000_000 + 2_000);
        let (_, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "getrawtransaction", "params": [txid], "id": 3}),
                Some(&auth_header()),
            ),
        )
        .await;
        let body = json_body(&body);
        assert_eq!(body["error"]["code"], -5);
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("No such mempool or blockchain transaction"));

        let (_, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "getmempoolentry", "params": [txid], "id": 4}),
                Some(&auth_header()),
            ),
        )
        .await;
        assert_eq!(
            json_body(&body)["error"]["message"],
            "Transaction not in mempool"
        );

        // Upstream must not have been called for either masked lookup: only
        // the initial sendrawtransaction and the one pre-delay lookup above.
        assert_eq!(fx.upstream.call_count(), 2);

        // After the interval: visible again, no resubmission needed.
        fx.clock.set(1_000_000 + 10_000);
        let (_, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "getrawtransaction", "params": [txid], "id": 5}),
                Some(&auth_header()),
            ),
        )
        .await;
        assert_eq!(json_body(&body)["result"], "cafebabe");
        assert_eq!(fx.upstream.call_count(), 3);
    }

    #[tokio::test]
    async fn probability_zero_never_masks() {
        let fx = fixture(test_config(1, 0, 0, 5));
        let (_, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "sendrawtransaction", "params": ["deadbeef", 0], "id": 1}),
                Some(&auth_header()),
            ),
        )
        .await;
        let txid = json_body(&body)["result"].as_str().unwrap().to_string();
        assert_eq!(fx.state.len(), 0);

        fx.clock.set(1_000_000 + 100);
        let (_, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "getrawtransaction", "params": [txid], "id": 2}),
                Some(&auth_header()),
            ),
        )
        .await;
        assert_eq!(json_body(&body)["result"], "cafebabe");
    }

    #[tokio::test]
    async fn each_lookup_enabled_alone_masks_only_that_method() {
        let mut config = test_config(1, 100, 0, 10);
        config.lookups = BTreeSet::from([Lookup::GetMempoolEntry]);
        let fx = fixture(config);
        let (_, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "sendrawtransaction", "params": ["deadbeef", 0], "id": 1}),
                Some(&auth_header()),
            ),
        )
        .await;
        let txid = json_body(&body)["result"].as_str().unwrap().to_string();

        fx.clock.set(1_000_000 + 1);
        let (_, raw_tx_body) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "getrawtransaction", "params": [txid], "id": 2}),
                Some(&auth_header()),
            ),
        )
        .await;
        assert_eq!(json_body(&raw_tx_body)["result"], "cafebabe");

        let (_, entry_body) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "getmempoolentry", "params": [txid], "id": 3}),
                Some(&auth_header()),
            ),
        )
        .await;
        assert_eq!(
            json_body(&entry_body)["error"]["message"],
            "Transaction not in mempool"
        );
    }

    #[tokio::test]
    async fn object_params_are_recognized_for_selection_and_masking() {
        // Bitcoin Core accepts JSON-RPC 2.0 named-object params in addition
        // to the positional-array form; the endpoint must recognize both.
        let fx = fixture(test_config(1, 100, 1, 5));
        let (status, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({
                    "method": "sendrawtransaction",
                    "params": {"hexstring": "deadbeef", "maxfeerate": 0},
                    "id": 1
                }),
                Some(&auth_header()),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let txid = json_body(&body)["result"].as_str().unwrap().to_string();
        assert_eq!(fx.state.len(), 1);

        // Before the delay elapses: still visible through an object-param lookup.
        let (_, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({
                    "method": "getrawtransaction",
                    "params": {"txid": txid, "verbose": false},
                    "id": 2
                }),
                Some(&auth_header()),
            ),
        )
        .await;
        assert_eq!(json_body(&body)["result"], "cafebabe");

        // Advance into the hidden window: object-param lookups must be masked too.
        fx.clock.set(1_000_000 + 2_000);
        let (_, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({
                    "method": "getrawtransaction",
                    "params": {"txid": txid, "verbose": false},
                    "id": 3
                }),
                Some(&auth_header()),
            ),
        )
        .await;
        let body = json_body(&body);
        assert_eq!(body["error"]["code"], -5);

        let (_, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({
                    "method": "getmempoolentry",
                    "params": {"txid": txid},
                    "id": 4
                }),
                Some(&auth_header()),
            ),
        )
        .await;
        assert_eq!(
            json_body(&body)["error"]["message"],
            "Transaction not in mempool"
        );
    }

    #[tokio::test]
    async fn transaction_not_submitted_through_this_endpoint_is_never_masked() {
        // A transaction visible on node1 through the spammer or direct RPC
        // (never sent as sendrawtransaction through this endpoint) has no
        // record here, so it must always forward node1's real answer.
        let fx = fixture(test_config(1, 100, 0, 3600));
        let (_, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "getrawtransaction", "params": ["spammer-txid"], "id": 1}),
                Some(&auth_header()),
            ),
        )
        .await;
        assert_eq!(json_body(&body)["result"], "cafebabe");

        let (_, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "getmempoolentry", "params": ["spammer-txid"], "id": 2}),
                Some(&auth_header()),
            ),
        )
        .await;
        assert_eq!(json_body(&body)["result"]["vsize"], 200);

        let (_, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "getrawmempool", "params": [false], "id": 3}),
                Some(&auth_header()),
            ),
        )
        .await;
        let array: Vec<String> = json_body(&body)["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            array,
            vec!["tx-visible".to_string(), "tx-hidden".to_string()]
        );
        assert_eq!(fx.state.len(), 0);
    }

    #[tokio::test]
    async fn getrawmempool_filters_hidden_txid_in_both_verbose_and_non_verbose_forms() {
        let fx = fixture(test_config(1, 100, 0, 3600));
        // Select "tx-hidden" directly by driving the record store, since the
        // mock upstream's canned getrawmempool result names it explicitly.
        fx.state
            .record_if_selected("tx-hidden", "aa", fx.clock.now_ms(), &fixture_config());
        fx.clock.set(fx.clock.now_ms() + 1);

        let (_, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "getrawmempool", "params": [false], "id": 1}),
                Some(&auth_header()),
            ),
        )
        .await;
        let result = json_body(&body)["result"].clone();
        let array: Vec<String> = result
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(array, vec!["tx-visible".to_string()]);

        let (_, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "getrawmempool", "params": [true], "id": 2}),
                Some(&auth_header()),
            ),
        )
        .await;
        let result = json_body(&body)["result"].clone();
        let object = result.as_object().unwrap();
        assert!(object.contains_key("tx-visible"));
        assert!(!object.contains_key("tx-hidden"));
    }

    fn fixture_config() -> TransientRpcConfig {
        test_config(1, 100, 0, 3600)
    }

    #[tokio::test]
    async fn duplicate_submission_over_http_keeps_the_first_schedule() {
        let fx = fixture(test_config(1, 100, 1, 5));
        let call =
            serde_json::json!({"method": "sendrawtransaction", "params": ["deadbeef", 0], "id": 1});
        let (_, first) = send(&fx.router, post_json(call.clone(), Some(&auth_header()))).await;
        let txid = json_body(&first)["result"].as_str().unwrap().to_string();
        let first_record = fx.state.record(&txid).expect("record");

        fx.clock.set(1_000_000 + 500);
        let (_, second) = send(&fx.router, post_json(call, Some(&auth_header()))).await;
        assert_eq!(json_body(&second)["result"].as_str().unwrap(), txid);
        let second_record = fx.state.record(&txid).expect("record");
        assert_eq!(first_record, second_record);
    }

    #[tokio::test]
    async fn rejected_broadcast_creates_no_record() {
        let fx = fixture(test_config(1, 100, 1, 5));
        let (_, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "sendrawtransaction", "params": ["bad-hex", 0], "id": 1}),
                Some(&auth_header()),
            ),
        )
        .await;
        assert_eq!(json_body(&body)["error"]["code"], -26);
        assert_eq!(fx.state.len(), 0);
    }

    #[tokio::test]
    async fn upstream_transport_failure_is_bounded_and_creates_no_record() {
        let fx = fixture(test_config(1, 100, 1, 5));
        fx.upstream.fail.store(true, Ordering::SeqCst);
        let (status, body) = send(
            &fx.router,
            post_json(
                serde_json::json!({"method": "sendrawtransaction", "params": ["deadbeef", 0], "id": 1}),
                Some(&auth_header()),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = json_body(&body);
        assert_eq!(body["error"]["code"], JSONRPC_UPSTREAM_UNAVAILABLE);
        assert_eq!(fx.state.len(), 0);
    }

    #[tokio::test]
    async fn mixed_batch_preserves_ids_ordering_and_drops_notifications() {
        let fx = fixture(test_config(1, 100, 1, 5));
        let batch = serde_json::json!([
            {"method": "other_method", "id": "a"},
            {"method": "other_method"}, // notification: no id, no response entry
            {"params": [], "id": "b"},   // invalid: no method
            {"method": "other_method", "id": "c"},
        ]);
        let (status, body) = send(&fx.router, post_json(batch, Some(&auth_header()))).await;
        assert_eq!(status, StatusCode::OK);
        let responses = json_body(&body);
        let array = responses.as_array().unwrap();
        assert_eq!(array.len(), 3);
        assert_eq!(array[0]["id"], "a");
        assert_eq!(array[0]["result"], true);
        assert_eq!(array[1]["id"], "b");
        assert_eq!(array[1]["error"]["code"], JSONRPC_INVALID_REQUEST);
        assert_eq!(array[2]["id"], "c");
    }

    #[tokio::test]
    async fn non_object_batch_item_still_gets_an_error_response() {
        let fx = fixture(test_config(1, 100, 1, 5));
        // A bare number has no "id" key to be absent, so it must not be
        // silently dropped the way a real notification is.
        let batch = serde_json::json!([42, {"method": "other_method", "id": 1}]);
        let (status, body) = send(&fx.router, post_json(batch, Some(&auth_header()))).await;
        assert_eq!(status, StatusCode::OK);
        let array = json_body(&body).as_array().unwrap().clone();
        assert_eq!(array.len(), 2);
        assert_eq!(array[0]["id"], Value::Null);
        assert_eq!(array[0]["error"]["code"], JSONRPC_INVALID_REQUEST);
        assert_eq!(array[1]["id"], 1);
    }

    #[tokio::test]
    async fn all_notification_batch_returns_no_content() {
        let fx = fixture(test_config(1, 100, 1, 5));
        let batch = serde_json::json!([
            {"method": "other_method"},
            {"method": "other_method"},
        ]);
        let (status, _) = send(&fx.router, post_json(batch, Some(&auth_header()))).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn concurrent_duplicate_submissions_over_http_produce_one_schedule() {
        let fx = fixture(test_config(1, 100, 1, 5));
        let router = fx.router.clone();
        let call =
            serde_json::json!({"method": "sendrawtransaction", "params": ["deadbeef", 0], "id": 1});
        let auth = auth_header();
        let mut handles = Vec::new();
        for _ in 0..8 {
            let router = router.clone();
            let call = call.clone();
            let auth = auth.clone();
            handles.push(tokio::spawn(async move {
                send(&router, post_json(call, Some(&auth))).await
            }));
        }
        for handle in handles {
            let (status, _) = handle.await.expect("task");
            assert_eq!(status, StatusCode::OK);
        }
        assert_eq!(fx.state.len(), 1);
    }
}
