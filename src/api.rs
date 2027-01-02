//! IceRoot API client (blocking). Every route is a POST of a JSON object that names the network
//! (heartwood-core docs/spec/api.md and indexer.md). Two services:
//!   relay   (node API): live state, the pool, submission
//!   indexer: history (blocks by producer, votes, declarations, transactions by id) and the
//!            network's own reward-sharing measurement (/validator/sharing)
//! The public edge limits each client per 60 s window (HTTP 429 with Retry-After) and the indexer
//! allows one heavy read at a time per client (503 `unavailable`): both are waited out here.
//! Amounts are base units of ROOT (10^-18) as decimal strings; they are parsed to u128.

use crate::warn;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub struct Pace {
    budget: u32,
    window_start: Instant,
    used: u32,
}

impl Pace {
    fn new(budget: u32) -> Pace {
        Pace { budget, window_start: Instant::now(), used: 0 }
    }
    fn wait(&mut self) {
        if self.budget == 0 {
            return;
        }
        if self.window_start.elapsed() >= Duration::from_secs(60) {
            self.window_start = Instant::now();
            self.used = 0;
        }
        if self.used >= self.budget {
            std::thread::sleep(Duration::from_secs(60).saturating_sub(self.window_start.elapsed()));
            self.window_start = Instant::now();
            self.used = 0;
        }
        self.used += 1;
    }
}

/// An answer of the API that is an error object: `{code, message, retriable, details}`.
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
    pub refusal: Option<String>,
    pub route: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {} on {}", self.status, self.message, self.route)?;
        if let Some(r) = &self.refusal {
            write!(f, " ({r})")?;
        }
        Ok(())
    }
}
impl std::error::Error for ApiError {}

pub struct Api {
    relay: String,
    indexer: String,
    network: Option<String>,
    agent: ureq::Agent,
    pace: Pace,
    pub requests: u64,
    /// Lowest height an indexer answer was made at since `mark()`: an instance behind the
    /// gateway can answer from an older height than the indexer's status said.
    seen_at: Option<u64>,
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or_default().to_string()
}

/// A decimal string (or number) of base units.
pub fn units(v: &Value) -> u128 {
    match v {
        Value::String(x) => x.trim().parse().unwrap_or(0),
        Value::Number(n) => n.as_u64().map(u128::from).unwrap_or(0),
        _ => 0,
    }
}

fn u(v: &Value) -> u64 {
    match v {
        Value::String(x) => x.trim().parse().unwrap_or(0),
        Value::Number(n) => n.as_u64().unwrap_or(0),
        _ => 0,
    }
}

fn root_balance(balances: &Value) -> u128 {
    balances
        .as_array()
        .into_iter()
        .flatten()
        .find(|b| b["currency"]["metadata"]["asset_id"].as_str().map_or(b["currency"]["symbol"] == "ROOT", |id| id.bytes().all(|c| c == b'0')))
        .map(|b| units(&b["value"]))
        .unwrap_or(0)
}

#[derive(Clone, Debug)]
pub struct Validator {
    pub name: String,
    pub address: String,
    /// active | resigned_temporary | resigned_permanent
    pub status: String,
    pub rank: Option<u64>,
    pub seated: bool,
    pub vote_weight: u128,
    pub voters: u64,
}

#[derive(Clone, Debug)]
pub struct Account {
    pub nonce: u64,
    pub mempool_nonce: u64,
    pub balance: u128,
}

#[derive(Clone, Debug)]
pub struct VoterNow {
    pub address: String,
    pub balance: u128,
    pub basis_points: u64,
    pub weight: u128,
    /// false: above the supply threshold at the latest snapshot, so it carries no weight
    pub counts: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OwnBlock {
    pub height: u64,
    pub id: String,
    pub ts_ms: i64,
    pub round: u64,
    pub transactions: u64,
    pub reward: u128,
    pub total_fee: u128,
    pub forger_payout: u128,
}

#[derive(Clone, Debug)]
pub struct VoteRow {
    pub height: u64,
    pub ts_ms: i64,
    pub voter: String,
    /// (validator name, basis points); empty for a withdrawal
    pub entries: Vec<(String, u64)>,
}

#[derive(Clone, Debug)]
pub struct TermsRow {
    pub height: u64,
    pub at_ms: i64,
    pub tx_id: String,
    pub share_bp: u16,
    pub days: u8,
    pub payout: String,
    /// protocol seconds, as the indexer computed it
    pub effective_s: i64,
}

/// One voter of an interval (/validator/sharing/voters).
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub address: String,
    pub expected: u128,
    pub credited: u128,
}

/// One interval of /validator/sharing.
#[derive(Clone, Debug, PartialEq)]
pub struct Measured {
    pub start_ms: i64,
    pub end_ms: i64,
    /// settling (receipt window open) | closed
    pub state: String,
    pub share_bp: u16,
    pub days: u8,
    pub payout: String,
    pub pool: u128,
    pub owed: u128,
    pub expected: u128,
    pub credited: u128,
    pub shortfall: u128,
    pub snapshots: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Submitted {
    /// the refusal code of an invalid transaction (nonce_too_low, fee_too_low, insufficient_balance, ...)
    pub refusal: Option<String>,
}

#[derive(Clone, Debug)]
pub struct IndexerStatus {
    pub chain_id: u64,
    pub genesis: String,
    pub height: u64,
    pub ts_ms: i64,
    /// following | catching up | halted ...
    pub state: String,
}

impl Api {
    pub fn new(relay: &str, indexer: &str, requests_per_minute: u32) -> Api {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            .user_agent(concat!("root-tbw/", env!("CARGO_PKG_VERSION")))
            .build();
        Api {
            relay: relay.trim_end_matches('/').to_string(),
            indexer: indexer.trim_end_matches('/').to_string(),
            network: None,
            agent,
            pace: Pace::new(requests_per_minute),
            requests: 0,
            seen_at: None,
        }
    }

    /// Start tracking the heights indexer answers were made at.
    pub fn mark(&mut self) {
        self.seen_at = None;
    }

    /// The lowest height an indexer answer was made at since `mark()` (None: no answer said).
    pub fn seen_at(&self) -> Option<u64> {
        self.seen_at
    }

    /// The network this relay serves ("testnet", "devnet"), named in every request.
    pub fn network(&mut self) -> Result<String> {
        if let Some(n) = &self.network {
            return Ok(n.clone());
        }
        let v = self.raw(true, "/network/list", json!({}))?;
        let n = v["network_identifiers"][0]["network"].as_str().ok_or_else(|| anyhow!("the node names no network in /network/list"))?.to_string();
        self.network = Some(n.clone());
        Ok(n)
    }

    fn raw(&mut self, relay: bool, route: &str, body: Value) -> Result<Value> {
        let url = format!("{}{route}", if relay { &self.relay } else { &self.indexer });
        let mut net_retries = [1.0f64, 3.0, 8.0, 15.0].into_iter();
        // 502/504 from the gateway: usually one bad backend behind the load balancer, and the next
        // request reaches a good one. Resending is safe for /transaction/submit too: it posts the
        // same signed bytes, and a second copy is refused as already_in_pool / already_confirmed.
        let mut gateway_retries = [0.2f64, 0.5, 1.0, 2.0, 4.0, 8.0].into_iter();
        let mut busy = 0u32;
        let mut limited = 0u32;
        loop {
            self.pace.wait();
            self.requests += 1;
            match self.agent.post(&url).set("content-type", "application/json").send_json(body.clone()) {
                Ok(r) => return r.into_json().with_context(|| format!("bad JSON from {route}")),
                Err(ureq::Error::Status(429, r)) => {
                    let wait = r.header("retry-after").and_then(|v| v.parse::<f64>().ok()).unwrap_or(60.0).clamp(1.0, 300.0);
                    limited += 1;
                    if limited % 5 == 1 {
                        warn!("API rate limit hit, pausing {wait:.0}s (lower network.requests_per_minute, or use your own node)");
                    }
                    std::thread::sleep(Duration::from_secs_f64(wait));
                }
                Err(ureq::Error::Status(code, r)) => {
                    let text = r.into_string().unwrap_or_default();
                    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                    let message = v.get("message").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| text.chars().take(200).collect());
                    if code == 502 || code == 504 {
                        if let Some(w) = gateway_retries.next() {
                            std::thread::sleep(Duration::from_secs_f64(w));
                            continue;
                        }
                    }
                    // a busy indexer (one heavy read at a time) or a node restarting: try again
                    if code == 503 || (code >= 500 && v.get("retriable").and_then(Value::as_bool) == Some(true)) {
                        busy += 1;
                        if busy <= 12 {
                            std::thread::sleep(Duration::from_secs(u64::from(busy.min(6)) * 2));
                            continue;
                        }
                    }
                    // a 422 of /transaction/submit still has the per-transaction answer
                    if route == "/transaction/submit" && v.get("invalid").is_some() {
                        return Ok(v);
                    }
                    return Err(anyhow!(ApiError {
                        status: code,
                        message,
                        refusal: v["details"]["refusal"].as_str().map(str::to_string),
                        route: route.to_string(),
                    }));
                }
                Err(e) => match net_retries.next() {
                    Some(w) => std::thread::sleep(Duration::from_secs_f64(w)),
                    None => bail!("API unreachable ({url}): {e}"),
                },
            }
        }
    }

    fn call(&mut self, relay: bool, route: &str, mut body: Value) -> Result<Value> {
        let n = self.network()?;
        body["network_identifier"] = json!({ "blockchain": "iceroot", "network": n });
        let v = self.raw(relay, route, body)?;
        if !relay {
            if let Some(h) = v["block_identifier"]["index"].as_u64() {
                self.seen_at = Some(self.seen_at.map_or(h, |s| s.min(h)));
            }
        }
        Ok(v)
    }

    /// Every page of a search (newest first). Pinned with `max_block` so that blocks indexed
    /// meanwhile cannot shift the offsets.
    fn pages(&mut self, route: &str, mut body: Value, key: &str, max_rows: usize) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut offset = 0u64;
        loop {
            body["offset"] = json!(offset);
            body["limit"] = json!(100);
            let v = self.call(false, route, body.clone())?;
            if body.get("max_block").is_none() {
                if let Some(h) = v["block_identifier"]["index"].as_u64() {
                    body["max_block"] = json!(h);
                }
            }
            let rows = v[key].as_array().cloned().unwrap_or_default();
            let n = rows.len() as u64;
            out.extend(rows);
            if out.len() > max_rows {
                bail!("{route}: more than {max_rows} rows");
            }
            match v.get("next_offset").and_then(Value::as_u64) {
                Some(next) if n > 0 && next > offset => offset = next,
                _ => break,
            }
        }
        Ok(out)
    }

    // ---------- network ----------

    pub fn chain(&mut self) -> Result<crate::ice::Chain> {
        let network = self.network()?;
        let v = self.call(true, "/network/configuration", json!({}))?;
        let chain = crate::ice::Chain {
            network,
            chain_id: v["chain_id"].as_u64().ok_or_else(|| anyhow!("no chain_id in /network/configuration"))?,
            genesis: s(&v, "genesis_hash"),
            epoch: s(&v, "epoch"),
            epoch_unix: v["epoch_unix"].as_i64().ok_or_else(|| anyhow!("no epoch_unix in /network/configuration"))?,
        };
        chain.check()?;
        Ok(chain)
    }

    pub fn fees(&mut self) -> Result<crate::ice::Fees> {
        let v = self.call(true, "/network/fees", json!({}))?;
        let f = &v["fees"];
        let add_on_bytes: BTreeMap<String, u64> = f["add_on_bytes"].as_object().map(|o| o.iter().map(|(k, v)| (k.clone(), u(v))).collect()).unwrap_or_default();
        Ok(crate::ice::Fees {
            min_fee: units(&f["min_fee"]),
            witness_allowance: u(&f["witness_allowance"]["ml-dsa-65"]),
            add_on_bytes,
        })
    }

    /// The relay's tip (height, block time ms).
    pub fn tip(&mut self) -> Result<(u64, i64)> {
        let v = self.call(true, "/network/status", json!({}))?;
        Ok((v["current_block_identifier"]["index"].as_u64().unwrap_or(0), v["current_block_timestamp"].as_i64().unwrap_or(0)))
    }

    /// The relay's last final block (BFT finality): (height, block time ms).
    pub fn finalized(&mut self) -> Result<(u64, i64)> {
        let v = self.call(true, "/network/status", json!({}))?;
        let h = v["metadata"]["finalized_height"].as_u64().ok_or_else(|| anyhow!("no finalized_height in /network/status"))?;
        let b = self.call(true, "/block", json!({ "block_identifier": { "index": h } }))?;
        let b = if b.get("block").is_some() { &b["block"] } else { &b };
        let ts = b["timestamp"].as_i64().ok_or_else(|| anyhow!("no timestamp for block {h}"))?;
        Ok((h, ts))
    }

    pub fn indexer_status(&mut self) -> Result<IndexerStatus> {
        let v = self.call(false, "/indexer/status", json!({}))?;
        Ok(IndexerStatus {
            chain_id: v["chain_id"].as_u64().unwrap_or(0),
            genesis: s(&v, "genesis_hash"),
            height: v["indexed_block_identifier"]["index"].as_u64().unwrap_or(0),
            ts_ms: v["indexed_timestamp"].as_i64().unwrap_or(0),
            state: s(&v, "state"),
        })
    }

    // ---------- validators and accounts ----------

    fn vid(name_or_address: &str) -> Value {
        if name_or_address.starts_with("tice1") || name_or_address.starts_with("ice1") {
            json!({ "address": name_or_address })
        } else {
            json!({ "name": name_or_address })
        }
    }

    pub fn validator(&mut self, name_or_address: &str) -> Result<Option<Validator>> {
        match self.call(true, "/validator", json!({ "validator_identifier": Self::vid(name_or_address) })) {
            Ok(v) => {
                let x = &v["validator"];
                let r = &x["ranking"];
                Ok(Some(Validator {
                    name: s(x, "name"),
                    address: s(x, "address"),
                    status: s(x, "status"),
                    rank: r["rank"].as_u64(),
                    seated: r["seated"].as_bool().unwrap_or(false),
                    vote_weight: units(&r["vote_weight"]),
                    voters: r["voters"].as_u64().unwrap_or(0),
                }))
            }
            Err(e) if e.downcast_ref::<ApiError>().is_some_and(|a| a.message.contains("not_found")) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn account(&mut self, address: &str) -> Result<Account> {
        let v = self.call(true, "/account/details", json!({ "account_identifier": { "address": address } }))?;
        Ok(Account {
            nonce: u(&v["nonce"]),
            mempool_nonce: u(&v["mempool_nonce"]),
            balance: root_balance(&v["balances"]),
        })
    }

    /// The voters of a validator at the tip (relay), weight descending.
    pub fn voters_now(&mut self, name: &str) -> Result<Vec<VoterNow>> {
        let mut out = Vec::new();
        let mut offset = 0;
        loop {
            let v = self.call(true, "/validator/voters", json!({ "validator_identifier": Self::vid(name), "offset": offset, "limit": 100 }))?;
            let rows = v["voters"].as_array().cloned().unwrap_or_default();
            let n = rows.len();
            for r in rows {
                out.push(VoterNow {
                    address: s(&r, "address"),
                    balance: units(&r["balance"]),
                    basis_points: u(&r["basis_points"]),
                    weight: units(&r["weight"]),
                    counts: r["counts"].as_bool().unwrap_or(true),
                });
            }
            offset += n;
            let total = v["total_count"].as_u64().unwrap_or(0) as usize;
            if n == 0 || offset >= total || offset > 100_000 {
                break;
            }
        }
        Ok(out)
    }

    // ---------- history (indexer) ----------

    /// The validator's blocks with heights in [min, max], oldest first.
    pub fn own_blocks(&mut self, name: &str, min: u64, max: u64) -> Result<Vec<OwnBlock>> {
        let rows = self.pages("/search/blocks", json!({ "validator_identifier": Self::vid(name), "min_block": min, "max_block": max }), "blocks", 1_000_000)?;
        let mut out: Vec<OwnBlock> = rows
            .iter()
            .map(|b| OwnBlock {
                height: b["block_identifier"]["index"].as_u64().unwrap_or(0),
                id: s(&b["block_identifier"], "hash"),
                ts_ms: b["timestamp"].as_i64().unwrap_or(0),
                round: b["round"].as_u64().unwrap_or(0),
                transactions: b["number_of_transactions"].as_u64().unwrap_or(0),
                reward: units(&b["reward"]),
                total_fee: units(&b["total_fee"]),
                forger_payout: units(&b["forger_payout"]),
            })
            .collect();
        out.sort_by_key(|b| b.height);
        out.dedup_by_key(|b| b.height);
        Ok(out)
    }

    fn vote_rows(rows: Vec<Value>) -> Vec<VoteRow> {
        let mut out: Vec<VoteRow> = rows
            .iter()
            .map(|r| VoteRow {
                height: r["block_identifier"]["index"].as_u64().unwrap_or(0),
                ts_ms: r["timestamp"].as_i64().unwrap_or(0),
                voter: s(r, "voter"),
                entries: r["votes"].as_array().into_iter().flatten().map(|e| (s(e, "validator"), u(&e["basis_points"]))).collect(),
            })
            .collect();
        out.reverse(); // oldest first
        out
    }

    /// Votes whose list names the validator, in blocks [min, max], oldest first.
    pub fn votes_for(&mut self, name: &str, min: u64, max: u64) -> Result<Vec<VoteRow>> {
        let rows = self.pages("/search/votes", json!({ "validator_identifier": Self::vid(name), "min_block": min, "max_block": max }), "votes", 1_000_000)?;
        Ok(Self::vote_rows(rows))
    }

    /// One account's votes from block `min` on, oldest first.
    pub fn votes_of(&mut self, voter: &str, min: u64, max: u64) -> Result<Vec<VoteRow>> {
        let rows = self.pages("/search/votes", json!({ "voter": voter, "min_block": min, "max_block": max }), "votes", 100_000)?;
        Ok(Self::vote_rows(rows))
    }

    /// The validator's reward-sharing terms (its SHARE_DECLARE transactions, sent from a wallet),
    /// oldest first. Read only: root-tbw never declares terms.
    pub fn terms(&mut self, name: &str) -> Result<Vec<TermsRow>> {
        let mut out = Vec::new();
        let mut offset = 0u64;
        loop {
            let v = self.call(false, "/validator/terms", json!({ "validator_identifier": Self::vid(name), "offset": offset, "limit": 100 }))?;
            let rows = v["terms"].as_array().cloned().unwrap_or_default();
            let n = rows.len() as u64;
            for t in rows {
                out.push(TermsRow {
                    height: t["block_identifier"]["index"].as_u64().unwrap_or(0),
                    at_ms: t["timestamp"].as_i64().unwrap_or(0),
                    tx_id: s(&t["transaction_identifier"], "hash"),
                    share_bp: u(&t["share_basis_points"]) as u16,
                    days: u(&t["interval_days"]) as u8,
                    payout: s(&t, "payout_address"),
                    effective_s: t["effective_from_seconds"].as_i64().unwrap_or(0),
                });
            }
            match v.get("next_offset").and_then(Value::as_u64) {
                Some(next) if n > 0 && next > offset => offset = next,
                _ => break,
            }
        }
        Ok(out)
    }

    /// The network's measurement of the validator's sharing, newest interval first.
    pub fn sharing(&mut self, name: &str, limit: u64) -> Result<Vec<Measured>> {
        let v = self.call(false, "/validator/sharing", json!({ "validator_identifier": Self::vid(name), "limit": limit.clamp(1, 100) }))?;
        Ok(v["intervals"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|i| Measured {
                start_ms: i["start_ms"].as_i64().unwrap_or(0),
                end_ms: i["end_ms"].as_i64().unwrap_or(0),
                state: s(i, "state"),
                share_bp: u(&i["terms"]["share_basis_points"]) as u16,
                days: u(&i["terms"]["interval_days"]) as u8,
                payout: s(&i["terms"], "payout_address"),
                pool: units(&i["pool"]),
                owed: units(&i["owed"]),
                expected: units(&i["expected"]),
                credited: units(&i["credited"]),
                shortfall: units(&i["shortfall"]),
                snapshots: i["snapshots"].as_u64().unwrap_or(0),
            })
            .collect())
    }

    /// Every voter of the ended interval that starts at `start_s` (protocol seconds), also those
    /// that moved their vote since. Indexers have this route from Heartwood 0.2.4 on.
    pub fn sharing_voters(&mut self, name: &str, start_s: i64) -> Result<Vec<Line>> {
        const ROUTE: &str = "/validator/sharing/voters";
        let mut out: Vec<Line> = Vec::new();
        let mut body = json!({ "validator_identifier": Self::vid(name), "start_seconds": start_s, "limit": 100 });
        loop {
            let v = self.call(false, ROUTE, body.clone()).map_err(|e| match e.downcast_ref::<ApiError>() {
                Some(a) if a.status == 404 && !a.message.contains("validator_not_found") => e.context("the indexer cannot list an interval's voters; it needs Heartwood 0.2.4 or later"),
                _ => e,
            })?;
            let rows = v["voters"].as_array().ok_or_else(|| anyhow!("no voters in the answer of {ROUTE}"))?;
            out.extend(rows.iter().map(|r| Line { address: s(r, "address"), expected: units(&r["expected"]), credited: units(&r["credited"]) }));
            match v["next_after"].as_str() {
                Some(a) if !rows.is_empty() && body["after"] != a => body["after"] = json!(a),
                Some(_) => bail!("{ROUTE}: the list does not advance"),
                None => return Ok(out),
            }
        }
    }

    /// Where a transaction is: Some((height, confirmations)) once a block holds it.
    pub fn tx_block(&mut self, id: &str) -> Result<Option<(u64, u64)>> {
        let v = self.call(false, "/search/transactions", json!({ "transaction_identifier": { "hash": id }, "limit": 1 }))?;
        Ok(v["transactions"].as_array().and_then(|a| a.first()).map(|r| {
            (r["block_identifier"]["index"].as_u64().unwrap_or(0), r["transaction"]["metadata"]["confirmations"].as_u64().unwrap_or(0))
        }))
    }

    pub fn in_pool(&mut self, id: &str) -> Result<bool> {
        match self.call(true, "/mempool/transaction", json!({ "transaction_identifier": { "hash": id } })) {
            Ok(_) => Ok(true),
            Err(e) if e.downcast_ref::<ApiError>().is_some_and(|a| a.message.contains("not_found")) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Submit signed transactions `(id, hex)` in nonce order (at most 40, the pool's limit per
    /// request); one answer per transaction.
    pub fn submit(&mut self, txs: &[(String, String)]) -> Result<Vec<Submitted>> {
        let body = json!({ "transactions": txs.iter().map(|(_, h)| json!({ "signed_transaction": h })).collect::<Vec<_>>() });
        let v = self.call(true, "/transaction/submit", body)?;
        let mut out = vec![Submitted { refusal: None }; txs.len()];
        for bad in v["invalid"].as_array().into_iter().flatten() {
            if let Some(i) = bad["index"].as_u64().map(|i| i as usize).filter(|i| *i < out.len()) {
                let e = &bad["error"];
                out[i] = Submitted { refusal: Some(e["details"]["refusal"].as_str().map(str::to_string).unwrap_or_else(|| s(e, "message"))) };
            }
        }
        // `excess`: valid, but the pool (or this sender's share of it) is full; sent again later
        for ex in v["excess"].as_array().into_iter().flatten() {
            let id = s(&ex["transaction_identifier"], "hash");
            if let Some(i) = txs.iter().position(|(t, _)| *t == id) {
                out[i] = Submitted { refusal: Some(format!("excess: {}", s(ex, "reason"))) };
            }
        }
        Ok(out)
    }
}

/// The indexer URL that belongs to a relay URL: the public gateways serve it at /indexer/api, a
/// node serves it on the port after the node API (chain id + 2).
pub fn default_indexer(relay: &str) -> Option<String> {
    let r = relay.trim_end_matches('/');
    if r.contains("iceroot.com") && r.ends_with("/api") && !r.ends_with("/indexer/api") {
        return Some(format!("{}/indexer/api", r.trim_end_matches("/api")));
    }
    for (api, idx) in [(":17669", ":17670"), (":27669", ":27670"), (":7669", ":7670")] {
        if r.contains(api) {
            return Some(r.replacen(api, idx, 1));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexer_urls() {
        assert_eq!(default_indexer("https://api-testnet.iceroot.com/api").as_deref(), Some("https://api-testnet.iceroot.com/indexer/api"));
        assert_eq!(default_indexer("https://api-devnet.iceroot.com/api/").as_deref(), Some("https://api-devnet.iceroot.com/indexer/api"));
        assert_eq!(default_indexer("http://127.0.0.1:17669/api").as_deref(), Some("http://127.0.0.1:17670/api"));
        assert_eq!(default_indexer("http://example.org/api"), None);
    }

    #[test]
    fn amounts_and_balances() {
        assert_eq!(units(&json!("1139000103227594339622640")), 1_139_000_103_227_594_339_622_640);
        assert_eq!(units(&json!(7)), 7);
        assert_eq!(units(&json!("x")), 0);
        let b = json!([
            { "value": "5", "currency": { "symbol": "GLD", "decimals": 2, "metadata": { "asset_id": "a96e3b47f08b8c29cc903fd357701c429b9f009ee7d11621615acd8f5bdc6f67" } } },
            { "value": "42", "currency": { "symbol": "ROOT", "decimals": 18, "metadata": { "asset_id": "0000000000000000000000000000000000000000000000000000000000000000" } } }
        ]);
        assert_eq!(root_balance(&b), 42);
    }
}
