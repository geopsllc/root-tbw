//! Following the chain and settling intervals.
//!
//! root-tbw does not run its own allocation. For each interval of the validator's declared terms
//! it asks the indexer what every voter is owed (`expected`, computed from the round snapshots and
//! the split votes, indexer.md section 6.4) and what the network already credits to them from the
//! payout address, and pays the difference inside the receipt window. The portal then shows no
//! shortfall. The local copies of blocks, votes and terms are there to find the voters to ask
//! about, to check the network's figures, and for the tables.

use crate::api::{Api, Measured};
use crate::config::{fmt_root, Config, BPS};
use crate::db::{self, IntervalRow};
use crate::terms::{self, Interval};
use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Who and where: fixed at init.
#[derive(Clone, Debug)]
pub struct Me {
    pub name: String,
    pub address: String,
    pub network: String,
    pub chain_id: u64,
    pub genesis: String,
    pub epoch_unix: i64,
}

impl Me {
    pub fn load(c: &Connection) -> Result<Me> {
        let g = |k: &str| -> Result<String> { db::get(c, k)?.with_context(|| format!("database has no {k}: run  root-tbw init")) };
        Ok(Me {
            name: g("validator_name")?,
            address: g("validator_address")?,
            network: g("network")?,
            chain_id: g("chain_id")?.parse()?,
            genesis: g("genesis")?,
            epoch_unix: g("epoch_unix")?.parse()?,
        })
    }
    /// Unix milliseconds -> protocol seconds.
    pub fn proto(&self, ms: i64) -> i64 {
        ms.div_euclid(1000) - self.epoch_unix
    }
    /// Protocol seconds -> unix milliseconds.
    pub fn ms(&self, s: i64) -> i64 {
        (s + self.epoch_unix) * 1000
    }
}

/// Days of forged blocks read at init (enough to check the pool of a weekly interval and its window).
const BLOCK_DAYS: u64 = 15;
/// Blocks per day at 8 s.
const BLOCKS_PER_DAY: u64 = 10_800;
/// Payout rounds per interval: the first payment, then top-ups if the network still shows a gap.
pub const MAX_ROUNDS: i64 = 3;
/// Do not start paying an interval whose receipt window ends sooner than this (seconds).
const LATE_MARGIN: i64 = 15 * 60;

/// Create the database: record who we are, read the terms, the voters and recent blocks.
pub fn initialize(cfg: &Config, api: &mut Api, conn: &mut Connection, settle_open_window: bool) -> Result<Me> {
    if db::get(conn, "validator_name")?.is_some() {
        bail!("{} is already initialized; delete it to start again", cfg.db_path().display());
    }
    let chain = api.chain()?;
    let v = api.validator(&cfg.validator)?.with_context(|| format!("validator {} not found on {}", cfg.validator, chain.network))?;
    let st = api.indexer_status()?;
    if st.chain_id != chain.chain_id || st.genesis != chain.genesis {
        bail!("the indexer {} follows another chain than the relay {}", cfg.indexer, cfg.api);
    }
    let me = Me { name: v.name.clone(), address: v.address.clone(), network: chain.network.clone(), chain_id: chain.chain_id, genesis: chain.genesis.clone(), epoch_unix: chain.epoch_unix };
    let now_s = me.proto(st.ts_ms);
    // intervals ending after this are settled by root-tbw; earlier ones were the operator's business
    let settle_after = if settle_open_window { now_s - 7 * terms::DAY } else { now_s };
    let tx = conn.transaction()?;
    for (k, val) in [
        ("validator_name", me.name.clone()),
        ("validator_address", me.address.clone()),
        ("network", me.network.clone()),
        ("chain_id", me.chain_id.to_string()),
        ("genesis", me.genesis.clone()),
        ("epoch_unix", me.epoch_unix.to_string()),
        ("settle_after_s", settle_after.to_string()),
        ("blocks_from", st.height.saturating_sub(BLOCK_DAYS * BLOCKS_PER_DAY).max(1).to_string()),
        ("last_block_height", st.height.saturating_sub(BLOCK_DAYS * BLOCKS_PER_DAY).to_string()),
        ("last_vote_height", "0".into()),
        ("created_at", db::now().to_string()),
    ] {
        db::set(&tx, k, &val)?;
    }
    tx.commit()?;
    crate::info!("{} ({}) on {} chain {}, indexer at height {}", me.name, me.address, me.network, me.chain_id, st.height);
    let mut s = Sync { api, conn, me: &me };
    s.terms()?;
    if db::declarations(s.conn, me.epoch_unix)?.is_empty() {
        crate::info!("terms: none declared yet. Send a SHARE_DECLARE from the wallet; root-tbw picks it up and starts with its first interval");
    }
    s.step(true)?;
    s.voter_check()?;
    Ok(me)
}

pub struct Sync<'a> {
    pub api: &'a mut Api,
    pub conn: &'a mut Connection,
    pub me: &'a Me,
}

pub struct StepResult {
    pub height: u64,
    pub ts_ms: i64,
}

impl Sync<'_> {
    /// Read new forged blocks and votes up to the indexed tip.
    pub fn step(&mut self, verbose: bool) -> Result<StepResult> {
        let st = self.api.indexer_status()?;
        if st.chain_id != self.me.chain_id || st.genesis != self.me.genesis {
            bail!("the indexer follows another chain (chain id {}) than this database ({})", st.chain_id, self.me.chain_id);
        }
        let last_b = db::get_i64(self.conn, "last_block_height")?.unwrap_or(0) as u64;
        let last_v = db::get_i64(self.conn, "last_vote_height")?.unwrap_or(0) as u64;
        if st.height > last_b {
            if verbose && st.height - last_b > 1000 {
                crate::info!("reading forged blocks {}..{}", last_b + 1, st.height);
            }
            self.api.mark();
            let blocks = self.api.own_blocks(&self.me.name, last_b + 1, st.height)?;
            // an answer made at a lower height than the status said: only that far is read
            let upto = self.api.seen_at().map_or(st.height, |h| h.min(st.height));
            let tx = self.conn.transaction()?;
            for b in &blocks {
                tx.execute(
                    "INSERT OR REPLACE INTO blocks(height,id,ts_ms,round,reward,fee,payout) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                    params![b.height as i64, b.id, b.ts_ms, b.round as i64, b.reward.to_string(), b.total_fee.to_string(), b.forger_payout.to_string()],
                )?;
            }
            db::set(&tx, "last_block_height", &upto.max(last_b).to_string())?;
            tx.commit()?;
        }
        if st.height > last_v {
            if verbose && last_v == 0 {
                crate::info!("reading the vote history that names {}", self.me.name);
            }
            self.api.mark();
            let votes = self.api.votes_for(&self.me.name, last_v + 1, st.height)?;
            let upto = self.api.seen_at().map_or(st.height, |h| h.min(st.height));
            let tx = self.conn.transaction()?;
            for v in &votes {
                if !v.entries.iter().any(|(n, bp)| *n == self.me.name && *bp > 0) {
                    continue;
                }
                tx.execute(
                    "INSERT INTO voters(address, first_ms, left_ms, last_height) VALUES(?1,?2,NULL,?3)
                     ON CONFLICT(address) DO UPDATE SET left_ms=NULL, last_height=MAX(last_height, excluded.last_height)",
                    params![v.voter, v.ts_ms, v.height as i64],
                )?;
            }
            db::set(&tx, "last_vote_height", &upto.max(last_v).to_string())?;
            tx.commit()?;
        }
        db::set(self.conn, "indexed", &format!("{} {}", st.height, st.ts_ms))?;
        Ok(StepResult { height: st.height, ts_ms: st.ts_ms })
    }

    /// Re-read the terms timeline. Returns true when it changed.
    pub fn terms(&mut self) -> Result<bool> {
        let rows = self.api.terms(&self.me.name)?;
        let before: i64 = self.conn.query_row("SELECT COUNT(*) FROM terms", [], |r| r.get(0))?;
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM terms", [])?;
        for t in &rows {
            let d = terms::Declaration { at: self.me.proto(t.at_ms), share_bp: t.share_bp, days: t.days, payout: t.payout.clone() };
            if d.effective() != t.effective_s {
                crate::warn!("terms {}: the indexer says they take effect at {} s, root-tbw computes {} s", t.tx_id, t.effective_s, d.effective());
            }
            tx.execute(
                "INSERT INTO terms(height, tx_id, at_ms, effective_s, share_bp, days, payout) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![t.height as i64, t.tx_id, t.at_ms, t.effective_s, t.share_bp as i64, t.days as i64, t.payout],
            )?;
        }
        tx.commit()?;
        if rows.len() as i64 != before {
            match rows.last() {
                Some(t) => crate::info!(
                    "terms: {} to voters every {} day(s), paid from {}, in force from {} (declared at height {})",
                    crate::config::fmt_pct(t.share_bp as u64),
                    t.days,
                    t.payout,
                    fmt_time(self.me.ms(t.effective_s)),
                    t.height
                ),
                None => crate::info!("terms: {} has declared no reward-sharing terms yet (SHARE_DECLARE, sent from the wallet)", self.me.name),
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// Compare the stored voters with the relay's list: an account that stopped naming the
    /// validator gets the time of the vote that dropped it. Returns the number of changes.
    pub fn voter_check(&mut self) -> Result<usize> {
        let now: HashMap<String, bool> = self.api.voters_now(&self.me.name)?.into_iter().map(|v| (v.address, v.counts)).collect();
        let stored: Vec<(String, i64)> = {
            let mut st = self.conn.prepare("SELECT address, last_height FROM voters WHERE left_ms IS NULL")?;
            let r = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            r.collect::<rusqlite::Result<_>>()?
        };
        let tip = db::get_i64(self.conn, "last_vote_height")?.unwrap_or(0) as u64;
        let mut changed = 0;
        for (a, h) in stored {
            if now.contains_key(&a) {
                continue;
            }
            let later = self.api.votes_of(&a, h as u64 + 1, tip.max(h as u64 + 1))?;
            if let Some(v) = later.iter().find(|v| !v.entries.iter().any(|(n, bp)| *n == self.me.name && *bp > 0)) {
                self.conn.execute("UPDATE voters SET left_ms=?1 WHERE address=?2", params![v.ts_ms, a])?;
                changed += 1;
            }
        }
        // a voter the relay lists but the index has not shown yet is picked up by the next step
        db::set(self.conn, "last_check", &format!("{} {}", db::now(), changed))?;
        Ok(changed)
    }
}

pub fn fmt_time(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string()).unwrap_or_default()
}

// ---------------------------------------------------------------- intervals

/// Whether an interval that ended by `tip_s` still has to be settled. Reads only the database: when
/// false, nothing can be due and the relay need not be asked what is final.
pub fn unsettled(conn: &Connection, me: &Me, tip_s: i64) -> Result<bool> {
    let open: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM intervals WHERE status IN ('waiting','paying') AND end_s <= ?1)", params![tip_s], |r| r.get(0))?;
    if open {
        return Ok(true);
    }
    let settle_after = db::get_i64(conn, "settle_after_s")?.unwrap_or(i64::MAX);
    for iv in terms::ended(&db::declarations(conn, me.epoch_unix)?, tip_s) {
        if iv.end > settle_after && db::interval(conn, iv.start)?.is_none() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Add the intervals that ended by `now_s` and that root-tbw settles; mark the ones whose
/// receipt window passed unsettled. Returns the intervals that are due for a check.
pub fn refresh_intervals(cfg: &Config, conn: &Connection, me: &Me, now_s: i64) -> Result<Vec<IntervalRow>> {
    let decls = db::declarations(conn, me.epoch_unix)?;
    let settle_after = db::get_i64(conn, "settle_after_s")?.unwrap_or(i64::MAX);
    for iv in terms::ended(&decls, now_s) {
        if iv.end <= settle_after || db::interval(conn, iv.start)?.is_some() {
            continue;
        }
        let status = if iv.share_bp == 0 { "settled" } else { "waiting" };
        db::save_interval(conn, &new_row(&iv, status))?;
    }
    let mut due = Vec::new();
    for mut r in db::intervals(conn, "WHERE status IN ('waiting','paying')", 1000)? {
        let window_end = r.end_s + (r.end_s - r.start_s);
        if now_s + LATE_MARGIN >= window_end {
            r.status = "late".into();
            r.note = Some("its receipt window ended before it was settled".into());
            db::save_interval(conn, &r)?;
            crate::error!("interval {}: the receipt window ended before root-tbw settled it", fmt_time(me.ms(r.start_s)));
            continue;
        }
        if now_s >= r.end_s + cfg.delay_minutes as i64 * 60 {
            due.push(r);
        }
    }
    due.sort_by_key(|r| r.start_s);
    Ok(due)
}

fn new_row(iv: &Interval, status: &str) -> IntervalRow {
    IntervalRow {
        start_s: iv.start,
        end_s: iv.end,
        share_bp: iv.share_bp,
        days: iv.days,
        payout: iv.payout.clone(),
        pool: 0,
        owed: 0,
        expected: 0,
        credited: 0,
        voters: 0,
        status: status.into(),
        rounds: 0,
        keep_paid: false,
        checked_at: 0,
        note: None,
    }
}

/// The sum of the validator's forger payouts with timestamps in [start, end), if root-tbw has
/// every block of that range.
pub fn local_pool(conn: &Connection, me: &Me, start_s: i64, end_s: i64) -> Result<Option<u128>> {
    let from = db::get_i64(conn, "blocks_from")?.unwrap_or(i64::MAX);
    let first_ts: Option<i64> = conn.query_row("SELECT ts_ms FROM blocks WHERE height >= ?1 ORDER BY height LIMIT 1", params![from], |r| r.get(0)).optional()?;
    // the stored history must start before the interval (a block before it proves it)
    let earlier: Option<i64> = conn.query_row("SELECT MAX(height) FROM blocks WHERE ts_ms < ?1", params![me.ms(start_s)], |r| r.get(0)).optional()?.flatten();
    if first_ts.is_none() || earlier.is_none() {
        return Ok(None);
    }
    let mut st = conn.prepare("SELECT payout FROM blocks WHERE ts_ms >= ?1 AND ts_ms < ?2")?;
    let rows = st.query_map(params![me.ms(start_s), me.ms(end_s)], |r| r.get::<_, String>(0))?;
    let mut sum = 0u128;
    for p in rows {
        sum += db::amt(&p?);
    }
    Ok(Some(sum))
}

/// What the validator account must hold for its voters, for payout.sweep: their share of every
/// interval it pays from that root-tbw has not settled (ended or running), less what the network
/// shows credited and what `paying` (interval start -> amount) pays now, plus the voters' share of
/// one more block (forged but maybe not indexed yet). An interval being paid keeps what the
/// network expects for its voters beyond that: voters left under min_amount. None: root-tbw cannot tell (its block history does
/// not cover an interval), so nothing is swept.
pub fn reserve(conn: &Connection, me: &Me, now_s: i64, paying: &BTreeMap<i64, u128>) -> Result<Option<u128>> {
    let decls = db::declarations(conn, me.epoch_unix)?;
    let settle_after = db::get_i64(conn, "settle_after_s")?.unwrap_or(i64::MAX);
    let mut ivs = terms::ended(&decls, now_s);
    ivs.extend(terms::current(&decls, now_s));
    let mut total = 0u128;
    let mut bp_now = 0u128;
    for iv in ivs {
        if iv.share_bp == 0 || iv.payout != me.address || iv.end <= settle_after || iv.window_end() <= now_s {
            continue;
        }
        bp_now = bp_now.max(iv.share_bp as u128);
        let row = db::interval(conn, iv.start)?;
        if row.as_ref().is_some_and(|r| !matches!(r.status.as_str(), "waiting" | "paying")) {
            continue; // settled, short, late, skipped: nothing more is paid for it
        }
        if let Some(paid) = paying.get(&iv.start) {
            let r = row.as_ref().map_or((0, 0), |r| (r.expected, r.credited));
            total += r.0.saturating_sub(r.1).saturating_sub(*paid);
            continue;
        }
        let owed = match row.as_ref().filter(|r| r.pool > 0) {
            Some(r) => r.owed,
            None => match local_pool(conn, me, iv.start, iv.end)? {
                Some(pool) => pool * iv.share_bp as u128 / BPS as u128,
                None => return Ok(None),
            },
        };
        total += owed.saturating_sub(row.map_or(0, |r| r.credited));
    }
    let last: Option<String> = conn.query_row("SELECT payout FROM blocks ORDER BY height DESC LIMIT 1", [], |r| r.get(0)).optional()?;
    total += last.map_or(0, |p| db::amt(&p)) * bp_now / BPS as u128;
    Ok(Some(total))
}

/// Record why an interval was not paid (shown by  root-tbw intervals ; asked again in 5 minutes).
fn refuse(conn: &Connection, why: String, r: &mut IntervalRow) -> anyhow::Error {
    r.checked_at = db::now();
    r.note = Some(why.clone());
    if let Err(e) = db::save_interval(conn, r) {
        return e;
    }
    anyhow::anyhow!(why)
}

/// Read the validator's blocks again from the last stored one before `start_s` to the last
/// height read, replacing the stored rows of that range.
fn reread_blocks(api: &mut Api, conn: &Connection, me: &Me, start_s: i64) -> Result<()> {
    let from: Option<i64> = conn.query_row("SELECT MAX(height) FROM blocks WHERE ts_ms < ?1", params![me.ms(start_s)], |r| r.get(0))?;
    let Some(from) = from else { return Ok(()) };
    let to = db::get_i64(conn, "last_block_height")?.unwrap_or(0);
    if to <= from {
        return Ok(());
    }
    let blocks = api.own_blocks(&me.name, from as u64 + 1, to as u64)?;
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM blocks WHERE height > ?1 AND height <= ?2", params![from, to])?;
    for b in &blocks {
        tx.execute(
            "INSERT OR REPLACE INTO blocks(height,id,ts_ms,round,reward,fee,payout) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![b.height as i64, b.id, b.ts_ms, b.round as i64, b.reward.to_string(), b.total_fee.to_string(), b.forger_payout.to_string()],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// One planned payment run: what each address gets, and why.
#[derive(Clone, Debug, Default)]
pub struct Plan {
    /// start_s of every interval the plan pays for
    pub intervals: Vec<i64>,
    /// voter address -> (interval start_s -> amount still due)
    pub due: BTreeMap<String, BTreeMap<i64, u128>>,
    /// intervals whose keep (pool − owed) goes to keep_address in this plan
    pub keep: Vec<(i64, u128)>,
    /// voters left out for being under min_amount: (address, amount)
    pub dust: Vec<(String, u128)>,
    /// payout.sweep: what goes to keep_address before fees, in place of the intervals' keep
    pub sweep: Option<u128>,
}

impl Plan {
    pub fn voter_total(&self, a: &str) -> u128 {
        self.due.get(a).map(|m| m.values().sum()).unwrap_or(0)
    }
    pub fn total_due(&self) -> u128 {
        self.due.keys().map(|a| self.voter_total(a)).sum()
    }
    pub fn keep_total(&self) -> u128 {
        self.sweep.unwrap_or_else(|| self.keep.iter().map(|k| k.1).sum())
    }
}

/// Check the due intervals against the indexer and work out what is still owed to each voter.
/// Intervals the network shows as fully credited are marked settled here.
pub fn plan(cfg: &Config, api: &mut Api, conn: &Connection, me: &Me, due: &[IntervalRow]) -> Result<Plan> {
    let mut plan = Plan::default();
    if due.is_empty() {
        return Ok(plan);
    }
    // The network's figures for the interval as a whole. Every answer must be made at or above
    // the height of our last payout, or its "credited" may not include it yet.
    let floor = db::get_i64(conn, "await_height")?.unwrap_or(0).max(0) as u64;
    let lagging = |api: &Api| api.seen_at().is_some_and(|h| h < floor);
    api.mark();
    let measured = api.sharing(&me.name, 16)?;
    if lagging(api) {
        crate::info!("the indexer answered from block {}, below our last payout at {floor}; checking again later", api.seen_at().unwrap_or(0));
        return Ok(Plan::default());
    }
    let find = |m: &[Measured], s: i64| m.iter().find(|x| me.proto(x.start_ms) == s).cloned();
    let mut open: Vec<IntervalRow> = Vec::new();
    for r in due {
        let mut r = r.clone();
        let Some(m) = find(&measured, r.start_s) else {
            crate::warn!("interval {}: the indexer does not list it yet; checking again later", fmt_time(me.ms(r.start_s)));
            continue;
        };
        if m.share_bp != r.share_bp || m.days != r.days || m.payout != r.payout {
            return Err(refuse(conn, format!(
                "interval {}: the indexer's terms ({} bp, {} day(s), {}) differ from root-tbw's ({} bp, {} day(s), {}); nothing paid",
                fmt_time(me.ms(r.start_s)),
                m.share_bp,
                m.days,
                m.payout,
                r.share_bp,
                r.days,
                r.payout
            ), &mut r));
        }
        if m.owed != m.pool * r.share_bp as u128 / BPS as u128 || m.expected > m.owed {
            return Err(refuse(conn, format!("interval {}: the indexer's figures do not add up (pool {}, owed {}, expected {}); nothing paid", fmt_time(me.ms(r.start_s)), m.pool, m.owed, m.expected), &mut r));
        }
        match local_pool(conn, me, r.start_s, r.end_s)? {
            Some(p) if p != m.pool => {
                // a block reverted since it was read would explain it: read the range again once
                reread_blocks(api, conn, me, r.start_s)?;
                let p = local_pool(conn, me, r.start_s, r.end_s)?.unwrap_or(0);
                if p != m.pool {
                    return Err(refuse(conn, format!(
                        "interval {}: forged blocks add up to {} ROOT, the indexer's pool is {} ROOT; nothing paid",
                        fmt_time(me.ms(r.start_s)),
                        fmt_root(p),
                        fmt_root(m.pool)
                    ), &mut r));
                }
            }
            Some(_) => {}
            None => crate::info!("interval {}: the pool cannot be checked (root-tbw's block history starts inside it)", fmt_time(me.ms(r.start_s))),
        }
        r.pool = m.pool;
        r.owed = m.owed;
        r.expected = m.expected;
        r.credited = m.credited;
        r.checked_at = db::now();
        if m.credited >= m.expected {
            if r.status != "settled" {
                crate::info!(
                    "interval {}: settled, {} ROOT of {} ROOT expected is credited to voters (pool {} ROOT, share {})",
                    fmt_time(me.ms(r.start_s)),
                    fmt_root(m.credited),
                    fmt_root(m.expected),
                    fmt_root(m.pool),
                    crate::config::fmt_pct(r.share_bp as u64)
                );
            }
            r.status = "settled".into();
            r.note = None;
        } else if r.rounds >= MAX_ROUNDS {
            r.status = "short".into();
            r.note = Some(format!("{} ROOT still not credited after {} payouts", fmt_root(m.expected - m.credited), r.rounds));
            crate::error!("interval {}: {}", fmt_time(me.ms(r.start_s)), r.note.as_deref().unwrap_or(""));
        } else {
            open.push(r.clone());
        }
        db::save_interval(conn, &r)?;
    }
    if open.is_empty() {
        return Ok(plan);
    }

    for r in &mut open {
        let when = fmt_time(me.ms(r.start_s));
        let lines = api.sharing_voters(&me.name, r.start_s)?;
        if lagging(api) {
            crate::info!("the indexer answered from block {}, below our last payout at {floor}; checking again later", api.seen_at().unwrap_or(0));
            return Ok(Plan::default());
        }
        let unique: HashSet<&str> = lines.iter().map(|l| l.address.as_str()).collect();
        let sum: u128 = lines.iter().map(|l| l.expected).sum();
        if unique.len() != lines.len() || sum != r.expected {
            return Err(refuse(conn, format!(
                "interval {when}: the indexer lists {} voter(s) with {} ROOT expected, its total is {} ROOT; nothing paid",
                lines.len(),
                fmt_root(sum),
                fmt_root(r.expected)
            ), r));
        }
        crate::info!("interval {when}: read {} voter(s) from the network", lines.len());
        let tx = conn.unchecked_transaction()?;
        for l in &lines {
            tx.execute(
                "INSERT INTO lines(start_s, address, expected, credited) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(start_s, address) DO UPDATE SET expected=excluded.expected, credited=excluded.credited",
                params![r.start_s, l.address, l.expected.to_string(), l.credited.to_string()],
            )?;
            if l.expected > l.credited {
                plan.due.entry(l.address.clone()).or_default().insert(r.start_s, l.expected - l.credited);
            }
        }
        r.voters = lines.len() as i64;
        r.note = None;
        db::save_interval(&tx, r)?;
        tx.commit()?;
        plan.intervals.push(r.start_s);
        // the keep: pool minus owed, once per interval, when the payout address is the validator account
        if !cfg.keep_address.is_empty() && !r.keep_paid && r.payout == me.address && r.pool > r.owed {
            plan.keep.push((r.start_s, r.pool - r.owed));
        }
    }
    // dust
    let small: Vec<String> = plan.due.keys().filter(|a| plan.voter_total(a) < cfg.min_amount).cloned().collect();
    for a in small {
        let t = plan.voter_total(&a);
        plan.due.remove(&a);
        plan.dust.push((a, t));
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn me() -> Me {
        Me { name: "v".into(), address: "tice1v".into(), network: "devnet".into(), chain_id: 27668, genesis: "g".into(), epoch_unix: 1_000 }
    }

    fn cfg() -> Config {
        Config::parse("[network]\napi=\"https://api-devnet.iceroot.com/api\"\n[validator]\nname=\"v\"\n", std::path::Path::new("/tmp/c.toml")).unwrap()
    }

    fn conn() -> Connection {
        let dir = std::env::temp_dir().join(format!("root-tbw-engine-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&dir);
        db::open(&dir.join("t.db")).unwrap()
    }

    /// A canned indexer: answers /network/list, /validator/sharing and /validator/sharing/voters (two
    /// voters a page).
    fn mock(credited: [&'static str; 3]) -> String {
        mock_expecting(credited, "1064000000000000000")
    }

    fn mock_expecting(credited: [&'static str; 3], expected: &'static str) -> String {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { break };
                let mut buf = vec![0u8; 65536];
                let mut n = 0;
                // read headers and the body
                loop {
                    let k = c.read(&mut buf[n..]).unwrap_or(0);
                    if k == 0 { break }
                    n += k;
                    let t = String::from_utf8_lossy(&buf[..n]).to_string();
                    if let Some(h) = t.find("\r\n\r\n") {
                        let len: usize = t.lines().find_map(|x| x.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap())).unwrap_or(0);
                        if n >= h + 4 + len { break }
                    }
                }
                let t = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = t.split_whitespace().nth(1).unwrap_or("").to_string();
                let body: serde_json::Value = serde_json::from_str(&t[t.find("\r\n\r\n").unwrap() + 4..]).unwrap_or_default();
                let voters = [("tice1x", "239400000000000000"), ("tice1y", "119700000000000000"), ("tice1z", "704900000000000000")];
                let total_c: u128 = credited.iter().map(|c| c.parse::<u128>().unwrap()).sum();
                let iv = serde_json::json!({
                    "start_seconds": 1728000, "end_seconds": 1814400, "start_ms": 1728000000i64, "end_ms": 1814400000i64,
                    "state": "settling",
                    "terms": { "share_basis_points": 2000, "interval_days": 1, "payout_address": "tice1v" },
                    "pool": "5320000000000000000", "owed": "1064000000000000000",
                    "expected": expected, "credited": total_c.to_string(), "snapshots": 4
                });
                let out = if path.ends_with("/network/list") {
                    serde_json::json!({ "network_identifiers": [{ "blockchain": "iceroot", "network": "devnet" }] })
                } else if path.ends_with("/validator/sharing/voters") {
                    assert_eq!(body["start_seconds"], 1728000);
                    let from = body["after"].as_str().map_or(0, |a| voters.iter().position(|x| x.0 == a).unwrap() + 1);
                    let rows: Vec<_> = voters.iter().zip(credited).skip(from).take(2).map(|(v, c)| serde_json::json!({ "address": v.0, "expected": v.1, "credited": c, "shortfall": "0" })).collect();
                    let mut o = serde_json::json!({ "block_identifier": { "index": 500, "hash": "h" }, "interval": iv, "voters": rows, "voter_count": 3, "total_count": 3 });
                    if from + 2 < voters.len() {
                        o["next_after"] = serde_json::json!(voters[from + 1].0);
                    }
                    o
                } else {
                    serde_json::json!({ "block_identifier": { "index": 500, "hash": "h" }, "intervals": [iv], "total_count": 1 })
                };
                let o = out.to_string();
                let _ = write!(c, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{o}", o.len());
            }
        });
        url
    }

    fn me0() -> Me {
        Me { name: "v".into(), address: "tice1v".into(), network: "devnet".into(), chain_id: 27668, genesis: "g".into(), epoch_unix: 0 }
    }

    fn setup(c: &Connection) -> Vec<IntervalRow> {
        db::set(c, "settle_after_s", "0").unwrap();
        c.execute("INSERT INTO terms VALUES(1,'t',0,86400,2000,1,'tice1v')", []).unwrap();
        // the network's list decides who is paid: root-tbw knows one of the three voters, and one that left
        c.execute("INSERT INTO voters VALUES('tice1x', 0, NULL, 1)", []).unwrap();
        c.execute("INSERT INTO voters VALUES('tice1gone', 0, 1000, 1)", []).unwrap();
        // interval 20 of the spec example, 10 minutes after it ended
        let due = refresh_intervals(&cfg(), c, &me0(), 1_814_400 + 600).unwrap();
        due.into_iter().filter(|r| r.start_s == 1_728_000).collect()
    }

    #[test]
    fn plan_pays_what_the_network_shows_missing() {
        // indexer.md 6.6 "One interval": X is paid in full, Y got 0.1 of 0.1197, Z nothing
        let url = mock(["239400000000000000", "100000000000000000", "0"]);
        let mut api = Api::new(&url, &url, 0);
        let c = conn();
        let due = setup(&c);
        assert_eq!(due.len(), 1);
        let p = plan(&cfg(), &mut api, &c, &me0(), &due).unwrap();
        assert_eq!(p.intervals, vec![1_728_000]);
        assert_eq!(p.voter_total("tice1x"), 0);
        assert_eq!(p.voter_total("tice1y"), 19_700_000_000_000_000);
        assert_eq!(p.voter_total("tice1z"), 704_900_000_000_000_000);
        assert_eq!(p.total_due(), 1_064_000_000_000_000_000 - 339_400_000_000_000_000);
        // the network name, the intervals, and two pages of voters
        assert_eq!(api.requests, 4);
        let r = db::interval(&c, 1_728_000).unwrap().unwrap();
        assert_eq!((r.pool, r.owed, r.voters, r.status.as_str()), (5_320_000_000_000_000_000, 1_064_000_000_000_000_000, 3, "waiting"));
        // min_amount leaves Y out as dust
        let mut cf = cfg();
        cf.min_amount = 20_000_000_000_000_000;
        let p = plan(&cf, &mut api, &c, &me0(), &due).unwrap();
        assert_eq!((p.voter_total("tice1y"), p.dust.len()), (0, 1));
    }

    #[test]
    fn plan_refuses_a_voter_list_that_is_not_the_whole_interval() {
        // the list adds up to 1.064 ROOT, the interval says 1.063
        let url = mock_expecting(["0", "0", "0"], "1063000000000000000");
        let c = conn();
        let due = setup(&c);
        let e = plan(&cfg(), &mut Api::new(&url, &url, 0), &c, &me0(), &due).unwrap_err().to_string();
        assert!(e.contains("3 voter(s) with 1.064 ROOT expected, its total is 1.063 ROOT; nothing paid"), "{e}");
        assert!(db::interval(&c, 1_728_000).unwrap().unwrap().note.is_some());
        assert_eq!(c.query_row("SELECT COUNT(*) FROM lines", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }

    /// ROOT_TBW_VALIDATOR=name cargo test live_voter_list -- --ignored --nocapture
    #[test]
    #[ignore = "asks the public testnet indexer"]
    fn live_voter_list() {
        let relay = "https://api-testnet.iceroot.com/api";
        let name = std::env::var("ROOT_TBW_VALIDATOR").unwrap();
        let mut api = Api::new(relay, &crate::api::default_indexer(relay).unwrap(), 240);
        let chain = api.chain().unwrap();
        let m = api.sharing(&name, 1).unwrap().remove(0);
        let before = api.requests;
        let l = api.sharing_voters(&name, m.start_ms / 1000 - chain.epoch_unix).unwrap();
        println!("{} voters in {} requests", l.len(), api.requests - before);
        assert_eq!(l.iter().map(|x| x.expected).sum::<u128>(), m.expected);
        assert_eq!(l.iter().map(|x| x.credited).sum::<u128>(), m.credited);
    }

    fn add_blocks(c: &Connection, payouts: &[(i64, i64, u128)]) {
        db::set(c, "blocks_from", "1").unwrap();
        db::set(c, "last_block_height", "100").unwrap();
        for (h, s, p) in payouts {
            c.execute("INSERT INTO blocks VALUES(?1,'x',?2,0,'0','0',?3)", params![h, s * 1000, p.to_string()]).unwrap();
        }
    }

    #[test]
    fn plan_checks_the_pool_against_own_blocks() {
        // the spec example's three blocks: 1.71 + 1.9 + 1.71 = 5.32 ROOT, plus one before the interval
        let url = mock(["239400000000000000", "100000000000000000", "0"]);
        let c = conn();
        let due = setup(&c);
        add_blocks(&c, &[(1, 1_700_000, 9), (2, 1_730_000, 1_710_000_000_000_000_000), (3, 1_760_000, 1_900_000_000_000_000_000), (4, 1_800_000, 1_710_000_000_000_000_000)]);
        let mut api = Api::new(&url, &url, 0);
        let p = plan(&cfg(), &mut api, &c, &me0(), &due).unwrap();
        assert_eq!(p.total_due(), 724_600_000_000_000_000);
        // a missing block: the range is read again (the mock indexer has none), still short: refused
        c.execute("DELETE FROM blocks WHERE height=4", []).unwrap();
        let e = plan(&cfg(), &mut api, &c, &me0(), &due).unwrap_err().to_string();
        assert!(e.contains("nothing paid"), "{e}");
        let r = db::interval(&c, 1_728_000).unwrap().unwrap();
        assert!(r.checked_at > 0 && r.note.unwrap().contains("forged blocks add up to 0 ROOT, the indexer's pool is 5.32 ROOT"));
    }

    #[test]
    fn plan_waits_for_an_indexer_answer_above_the_last_payout() {
        // the mock indexer answers from block 500; our last payout confirmed at 600: its
        // "credited" may not include that payout yet, so nothing is planned (or written)
        let url = mock(["239400000000000000", "100000000000000000", "0"]);
        let mut api = Api::new(&url, &url, 0);
        let c = conn();
        let due = setup(&c);
        db::set(&c, "await_height", "600").unwrap();
        let p = plan(&cfg(), &mut api, &c, &me0(), &due).unwrap();
        assert!(p.intervals.is_empty() && p.due.is_empty());
        assert_eq!(db::interval(&c, 1_728_000).unwrap().unwrap().checked_at, 0);
        // once the answer is at or above it, the interval is planned as usual
        db::set(&c, "await_height", "500").unwrap();
        let p = plan(&cfg(), &mut api, &c, &me0(), &due).unwrap();
        assert_eq!(p.total_due(), 1_064_000_000_000_000_000 - 339_400_000_000_000_000);
    }

    #[test]
    fn finality_is_asked_only_with_an_interval_to_settle() {
        let c = conn();
        setup(&c); // interval 20 (1728000..1814400) is waiting, 21 runs
        assert!(!unsettled(&c, &me0(), 1_814_399).unwrap());
        assert!(unsettled(&c, &me0(), 1_814_400).unwrap());
        c.execute("UPDATE intervals SET status='paying'", []).unwrap();
        assert!(unsettled(&c, &me0(), 1_815_000).unwrap());
        c.execute("UPDATE intervals SET status='settled'", []).unwrap();
        assert!(!unsettled(&c, &me0(), 1_815_000).unwrap());
        // the next interval ends: it has no row yet, and still counts
        assert!(unsettled(&c, &me0(), 1_900_800).unwrap());
    }

    #[test]
    fn reserve_keeps_what_voters_are_still_owed() {
        let url = mock(["239400000000000000", "100000000000000000", "0"]);
        let c = conn();
        let due = setup(&c);
        // interval 20: 5.32 ROOT (plus a block before it); the running interval 21: 1 ROOT so far
        add_blocks(&c, &[(1, 1_700_000, 9), (2, 1_730_000, 1_710_000_000_000_000_000), (3, 1_760_000, 1_900_000_000_000_000_000), (4, 1_800_000, 1_710_000_000_000_000_000), (5, 1_814_500, crate::config::ROOT)]);
        let now = 1_815_000;
        // 20% of 5.32 (interval 20, nothing credited) + 20% of 1 (interval 21) + 20% of the last block
        let none = BTreeMap::new();
        assert_eq!(reserve(&c, &me0(), now, &none).unwrap(), Some(1_064_000_000_000_000_000 + 2 * 200_000_000_000_000_000));
        // being paid in full now: interval 20 needs nothing more
        let mut api = Api::new(&url, &url, 0);
        let p = plan(&cfg(), &mut api, &c, &me0(), &due).unwrap();
        let paying: BTreeMap<i64, u128> = [(1_728_000, p.total_due())].into();
        assert_eq!(reserve(&c, &me0(), now, &paying).unwrap(), Some(2 * 200_000_000_000_000_000));
        // paid in part (a voter root-tbw has not seen yet): the rest stays reserved
        let part: BTreeMap<i64, u128> = [(1_728_000, p.total_due() - 19_700_000_000_000_000)].into();
        assert_eq!(reserve(&c, &me0(), now, &part).unwrap(), Some(19_700_000_000_000_000 + 2 * 200_000_000_000_000_000));
        // a settled interval holds nothing back
        c.execute("UPDATE intervals SET status='settled' WHERE start_s=1728000", []).unwrap();
        assert_eq!(reserve(&c, &me0(), now, &none).unwrap(), Some(2 * 200_000_000_000_000_000));
        // no block history covering the running interval: cannot tell
        c.execute("DELETE FROM blocks", []).unwrap();
        assert_eq!(reserve(&c, &me0(), now, &none).unwrap(), None);
    }

    #[test]
    fn plan_settles_a_fully_credited_interval() {
        let url = mock(["239400000000000000", "119700000000000000", "704900000000000000"]);
        let mut api = Api::new(&url, &url, 0);
        let c = conn();
        let due = setup(&c);
        let p = plan(&cfg(), &mut api, &c, &me0(), &due).unwrap();
        assert!(p.intervals.is_empty() && p.due.is_empty());
        // no voter was asked: the interval's own figures already show it paid
        assert_eq!(api.requests, 2);
        assert_eq!(db::interval(&c, 1_728_000).unwrap().unwrap().status, "settled");
    }

    #[test]
    fn plan_refuses_other_terms() {
        let url = mock(["0", "0", "0"]);
        let mut api = Api::new(&url, &url, 0);
        let c = conn();
        let mut due = setup(&c);
        due[0].share_bp = 9000;
        assert!(plan(&cfg(), &mut api, &c, &me0(), &due).is_err());
    }

    #[test]
    fn time_conversion() {
        let m = me();
        assert_eq!(m.proto(m.ms(86_400)), 86_400);
        assert_eq!(m.proto(1_000_999), 0);
    }

    #[test]
    fn intervals_are_added_and_go_late() {
        let c = conn();
        let m = me();
        let cfg = cfg();
        db::set(&c, "settle_after_s", &(2 * terms::DAY).to_string()).unwrap();
        // daily terms declared at protocol second 0 -> in force from day 1
        c.execute("INSERT INTO terms VALUES(1,'t',?1,86400,9000,1,'tice1v')", params![m.ms(0)]).unwrap();
        // now: day 4 + 10 minutes. Ended: [1,2) [2,3) [3,4); [1,2) ends at the cutoff: not ours
        let now = 4 * terms::DAY + 600;
        let due = refresh_intervals(&cfg, &c, &m, now).unwrap();
        // [2,3) has its window to day 4: within LATE_MARGIN -> late. [3,4) is due after the 5 min delay
        assert_eq!(due.iter().map(|r| r.start_s).collect::<Vec<_>>(), vec![3 * terms::DAY]);
        assert_eq!(db::interval(&c, 2 * terms::DAY).unwrap().unwrap().status, "late");
        assert!(db::interval(&c, terms::DAY).unwrap().is_none());
    }

    #[test]
    fn pool_needs_full_history() {
        let c = conn();
        let m = me();
        db::set(&c, "blocks_from", "1").unwrap();
        assert_eq!(local_pool(&c, &m, 100, 200).unwrap(), None);
        for (h, s, p) in [(1, 50, 7u128), (2, 100, 1_710_000_000_000_000_000), (3, 150, 1_900_000_000_000_000_000), (4, 200, 5)] {
            c.execute("INSERT INTO blocks VALUES(?1,'x',?2,0,'0','0',?3)", params![h, m.ms(s), p.to_string()]).unwrap();
        }
        assert_eq!(local_pool(&c, &m, 100, 200).unwrap(), Some(3_610_000_000_000_000_000));
    }
}
