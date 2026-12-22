//! Paying a plan: ROOT transfers of up to 256 outputs from the payout address, one nonce slot
//! each, and following them until they are confirmed.

use crate::api::Api;
use crate::config::{fmt_root, Config};
use crate::db;
use crate::engine::{fmt_time, Me, Plan};
use crate::ice::{self, Chain, Fees, Signer};
use anyhow::{bail, Result};
use rusqlite::{params, Connection};
use std::collections::BTreeMap;

/// Resend a transaction the pool no longer holds after this many seconds.
const REBROADCAST_SECS: i64 = 180;
/// Warn about a slot after this many sends.
const STUCK_AFTER: i64 = 10;
/// How long a nonce may look used (relay) without the indexer showing our transaction.
const USED_GRACE_SECS: i64 = 600;
/// The pool's limit of transactions per submission.
const SUBMIT_MAX: usize = 40;

/// payout.sweep: what the payer may send to keep_address beyond `plan`'s voter payments (before
/// fees), or None when sweeping does not apply (no keep_address, sweep off, the payer is not the
/// validator account) or root-tbw cannot tell what its voters are still owed.
fn sweep_amount(cfg: &Config, conn: &Connection, me: &Me, payer: &str, balance: u128, plan: &Plan) -> Result<Option<u128>> {
    if !sweeps(cfg, me, payer) {
        return Ok(None);
    }
    let now_s = me.proto(chrono::Utc::now().timestamp_millis());
    let mut paying: BTreeMap<i64, u128> = plan.intervals.iter().map(|s| (*s, 0)).collect();
    for per in plan.due.values() {
        for (s, a) in per {
            *paying.entry(*s).or_default() += a;
        }
    }
    let Some(reserve) = crate::engine::reserve(conn, me, now_s, &paying)? else {
        crate::info!("sweep: root-tbw's block history does not cover every unsettled interval yet; only the intervals' keep is sent");
        return Ok(None);
    };
    Ok(Some(balance.saturating_sub(plan.total_due()).saturating_sub(reserve)))
}

/// payout.sweep applies when paying from `payer`: it is on, there is a keep_address and the payer
/// is the validator account.
pub fn sweeps(cfg: &Config, me: &Me, payer: &str) -> bool {
    cfg.sweep && !cfg.keep_address.is_empty() && payer == me.address
}

/// The payout address of the terms in force.
pub fn payer_now(conn: &Connection, me: &Me) -> Result<Option<String>> {
    let decls = db::declarations(conn, me.epoch_unix)?;
    Ok(crate::terms::current(&decls, me.proto(chrono::Utc::now().timestamp_millis())).map(|i| i.payout))
}

/// Store about what a payout would send to keep_address now, for  status --json  (meta sweep_now:
/// "unix-seconds amount"): the balance beyond what voters are still owed, before fees. One
/// request. Nothing is stored when the sweep does not apply or root-tbw cannot tell.
pub fn store_sweep_now(cfg: &Config, api: &mut Api, conn: &Connection, me: &Me) -> Result<()> {
    let applies = payer_now(conn, me)?.is_some_and(|p| sweeps(cfg, me, &p));
    let now_s = me.proto(chrono::Utc::now().timestamp_millis());
    let reserve = if applies { crate::engine::reserve(conn, me, now_s, &BTreeMap::new())? } else { None };
    let Some(reserve) = reserve else {
        conn.execute("DELETE FROM meta WHERE key='sweep_now'", [])?;
        return Ok(());
    };
    let balance = api.account(&me.address)?.balance;
    db::set(conn, "sweep_now", &format!("{} {}", db::now(), balance.saturating_sub(reserve)))
}

/// The outputs of a plan, merged per address, largest first. The keep (minus `fees`) is added to
/// keep_address's output.
pub fn outputs(cfg: &Config, plan: &Plan, fees: u128) -> Vec<(String, u128)> {
    let mut m: BTreeMap<String, u128> = plan.due.keys().map(|a| (a.clone(), plan.voter_total(a))).collect();
    let keep = plan.keep_total().saturating_sub(fees);
    if keep > 0 && !cfg.keep_address.is_empty() {
        *m.entry(cfg.keep_address.clone()).or_default() += keep;
    }
    let mut v: Vec<(String, u128)> = m.into_iter().filter(|x| x.1 > 0).collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    v
}

/// Split outputs into transactions: at most 256 outputs, each fee at most max_fee.
pub fn chunks(cfg: &Config, chain: &Chain, fees: &Fees, payer: &str, nonce: u64, outs: &[(String, u128)]) -> Result<Vec<(Vec<(String, u128)>, u128)>> {
    let mut out = Vec::new();
    let mut rest = outs;
    let mut n = nonce;
    while !rest.is_empty() {
        let mut take = rest.len().min(ice::MAX_OUTPUTS);
        loop {
            let (fee, _) = ice::transfer_fee(chain, fees, payer, n, &cfg.memo, &rest[..take])?;
            if fee <= cfg.max_fee {
                out.push((rest[..take].to_vec(), fee));
                break;
            }
            if take == 1 {
                bail!("one payment costs a fee of {} ROOT, above payout.max_fee ({} ROOT)", fmt_root(fee), fmt_root(cfg.max_fee));
            }
            take = take.div_ceil(2);
        }
        rest = &rest[take..];
        n += 1;
    }
    Ok(out)
}

fn plan_fees(cfg: &Config, chain: &Chain, fees: &Fees, payer: &str, nonce: u64, plan: &Plan) -> Result<(Vec<(String, u128)>, Vec<(Vec<(String, u128)>, u128)>)> {
    // the keep pays the fees; amounts of other sizes change the fee by a few bytes at most, so
    // the fee is worked out once more with the final keep
    let first = chunks(cfg, chain, fees, payer, nonce, &outputs(cfg, plan, 0))?;
    let f: u128 = first.iter().map(|c| c.1).sum();
    let outs = outputs(cfg, plan, f);
    let txs = chunks(cfg, chain, fees, payer, nonce, &outs)?;
    Ok((outs, txs))
}

/// Record a plan without sending anything (shadow mode).
pub fn record_shadow(cfg: &Config, chain: &Chain, fees: &Fees, conn: &mut Connection, me: &Me, payer: &str, plan: &Plan) -> Result<i64> {
    let (outs, txs) = plan_fees(cfg, chain, fees, payer, 1, plan)?;
    let fee: u128 = txs.iter().map(|c| c.1).sum();
    let total: u128 = outs.iter().map(|o| o.1).sum();
    let tx = conn.transaction()?;
    let id = new_payout(&tx, "shadow", "shadow", plan, total, fee)?;
    for (a, amt) in &outs {
        let kind = if plan.due.contains_key(a) { "voter" } else { "keep" };
        tx.execute("INSERT INTO payout_items(payout_id,address,kind,amount,slot) VALUES(?1,?2,?3,?4,NULL)", params![id, a, kind, amt.to_string()])?;
    }
    mark_sent(&tx, plan, "shadow")?;
    tx.commit()?;
    crate::info!(
        "SHADOW payout #{id} for {}: {} ROOT to {} voter(s){} in {} transaction(s), fees {} ROOT. Nothing was sent",
        intervals_text(me, plan),
        fmt_root(plan.total_due()),
        plan.due.len(),
        keep_text(cfg, plan, fee),
        txs.len(),
        fmt_root(fee)
    );
    Ok(id)
}

/// Sign and send a plan from the payout address. Returns the payout id.
pub fn send(cfg: &Config, api: &mut Api, chain: &Chain, conn: &mut Connection, me: &Me, signer: &Signer, plan: &Plan) -> Result<Option<i64>> {
    let fees = api.fees()?;
    let acct = api.account(&signer.address)?;
    let nonce = acct.nonce.max(acct.mempool_nonce) + 1;
    let mut plan = plan.clone();
    plan.sweep = sweep_amount(cfg, conn, me, &signer.address, acct.balance, &plan)?;
    let plan = &plan;
    let (outs, txs) = plan_fees(cfg, chain, &fees, &signer.address, nonce, plan)?;
    if outs.is_empty() {
        return Ok(None);
    }
    let fee: u128 = txs.iter().map(|c| c.1).sum();
    let total: u128 = outs.iter().map(|o| o.1).sum();

    if acct.balance < total + fee {
        bail!(
            "the payout address {} holds {} ROOT; this payout needs {} ROOT ({} ROOT plus {} ROOT fees). Nothing was sent",
            signer.address,
            fmt_root(acct.balance),
            fmt_root(total + fee),
            fmt_root(total),
            fmt_root(fee)
        );
    }
    // sign everything and store it before the first byte leaves: a crash after this point resends
    // the same transactions at the same nonces, never new ones
    let mut signed = Vec::new();
    for (i, (o, _)) in txs.iter().enumerate() {
        signed.push((nonce + i as u64, o.clone(), ice::transfer(chain, &fees, signer, nonce + i as u64, &cfg.memo, o)?));
    }
    let id = {
        let tx = conn.transaction()?;
        let id = new_payout(&tx, "live", "pending", plan, total, fee)?;
        for (n, o, s) in &signed {
            tx.execute(
                "INSERT INTO slots(nonce,payout_id,tx_id,hex,fee,status) VALUES(?1,?2,?3,?4,?5,'pending')",
                params![*n as i64, id, s.id, s.hex, s.fee.to_string()],
            )?;
            for (a, amt) in o {
                let kind = if plan.due.contains_key(a) { "voter" } else { "keep" };
                tx.execute("INSERT INTO payout_items(payout_id,address,kind,amount,slot) VALUES(?1,?2,?3,?4,?5)", params![id, a, kind, amt.to_string(), *n as i64])?;
            }
        }
        mark_sent(&tx, plan, "paying")?;
        tx.commit()?;
        id
    };
    crate::info!(
        "payout #{id} for {}: {} ROOT to {} voter(s){} in {} transaction(s) from nonce {nonce}, fees {} ROOT",
        intervals_text(me, plan),
        fmt_root(plan.total_due()),
        plan.due.len(),
        keep_text(cfg, plan, fee),
        signed.len(),
        fmt_root(fee)
    );
    if !plan.dust.is_empty() {
        crate::info!("payout #{id}: {} voter(s) under payout.min_amount left out ({} ROOT in all)", plan.dust.len(), fmt_root(plan.dust.iter().map(|d| d.1).sum()));
    }
    let batch: Vec<(String, String)> = signed.iter().map(|(_, _, s)| (s.id.clone(), s.hex.clone())).collect();
    broadcast(api, conn, &batch)?;
    Ok(Some(id))
}

fn new_payout(c: &Connection, mode: &str, status: &str, plan: &Plan, total: u128, fee: u128) -> Result<i64> {
    let ivs = plan.intervals.iter().map(|s| s.to_string()).collect::<Vec<_>>().join(",");
    c.execute(
        "INSERT INTO payouts(created_at,mode,status,intervals,total,fees) VALUES(?1,?2,?3,?4,?5,?6)",
        params![db::now(), mode, status, ivs, total.to_string(), fee.to_string()],
    )?;
    Ok(c.last_insert_rowid())
}

/// Record what each line was sent and move the intervals on.
fn mark_sent(c: &Connection, plan: &Plan, status: &str) -> Result<()> {
    for (a, per) in &plan.due {
        for (s, amt) in per {
            let prev: String = c.query_row("SELECT sent FROM lines WHERE start_s=?1 AND address=?2", params![s, a], |r| r.get(0)).unwrap_or_else(|_| "0".into());
            c.execute("UPDATE lines SET sent=?1 WHERE start_s=?2 AND address=?3", params![(db::amt(&prev) + amt).to_string(), s, a])?;
        }
    }
    for s in &plan.intervals {
        let keep = plan.keep.iter().any(|k| k.0 == *s);
        c.execute(
            "UPDATE intervals SET status=?1, rounds=rounds+1, keep_paid=MAX(keep_paid, ?2) WHERE start_s=?3",
            params![status, keep as i64, s],
        )?;
    }
    Ok(())
}

fn intervals_text(me: &Me, plan: &Plan) -> String {
    let v: Vec<String> = plan.intervals.iter().map(|s| fmt_time(me.ms(*s))).collect();
    if v.len() == 1 {
        format!("the interval from {}", v[0])
    } else {
        format!("the intervals from {}", v.join(", "))
    }
}

fn keep_text(cfg: &Config, plan: &Plan, fee: u128) -> String {
    let k = plan.keep_total().saturating_sub(fee);
    if k > 0 && plan.sweep.is_some() {
        format!(", swept {} ROOT (all beyond what voters are still owed) to {}", fmt_root(k), cfg.keep_address)
    } else if k > 0 {
        format!(", keep {} ROOT to {}", fmt_root(k), cfg.keep_address)
    } else {
        String::new()
    }
}

/// Send signed transactions; record each answer on its slot.
fn broadcast(api: &mut Api, conn: &Connection, txs: &[(String, String)]) -> Result<()> {
    for part in txs.chunks(SUBMIT_MAX) {
        let answers = api.submit(part)?;
        for ((id, _), a) in part.iter().zip(answers) {
            let err = match &a.refusal {
                None => None,
                Some(r) if r == "already_in_pool" || r == "already_confirmed" => None,
                Some(r) => Some(r.clone()),
            };
            if let Some(e) = &err {
                crate::warn!("transaction {id} refused: {e}");
            }
            conn.execute(
                "UPDATE slots SET last_broadcast=?1, attempts=attempts+1, last_error=?2 WHERE tx_id=?3",
                params![db::now(), err, id],
            )?;
        }
    }
    Ok(())
}

/// Follow the transactions in flight: confirm, resend, re-sign at the same nonce when the fee
/// floor rose, or give a slot up when its nonce was used by another transaction.
pub fn resolve(cfg: &Config, api: &mut Api, chain: &Chain, conn: &mut Connection, signer: Option<&Signer>) -> Result<()> {
    let slots = db::pending_slots(conn)?;
    if slots.is_empty() {
        return Ok(());
    }
    let mut acct = None;
    let mut resend = Vec::new();
    for s in &slots {
        match api.tx_block(&s.tx_id)? {
            Some((h, conf)) => {
                if conf >= cfg.confirmations {
                    conn.execute("UPDATE slots SET status='confirmed', height=?1, last_error=NULL WHERE nonce=?2", params![h as i64, s.nonce as i64])?;
                    let await_h = db::get_i64(conn, "await_height")?.unwrap_or(0).max(h as i64);
                    db::set(conn, "await_height", &await_h.to_string())?;
                }
            }
            None => {
                if acct.is_none() {
                    let Some(sg) = signer else { return Ok(()) };
                    acct = Some(api.account(&sg.address)?);
                }
                let a = acct.as_ref().unwrap();
                if a.nonce >= s.nonce {
                    // the relay has applied this nonce; the indexer may simply be behind
                    let used_at: Option<i64> = conn.query_row("SELECT used_at FROM slots WHERE nonce=?1", params![s.nonce as i64], |r| r.get(0))?;
                    match used_at {
                        None => {
                            conn.execute("UPDATE slots SET used_at=?1 WHERE nonce=?2", params![db::now(), s.nonce as i64])?;
                        }
                        Some(t) if db::now() - t > USED_GRACE_SECS => {
                            conn.execute("UPDATE slots SET status='failed', last_error='nonce used by another transaction' WHERE nonce=?1", params![s.nonce as i64])?;
                            crate::error!("payout #{}: nonce {} was used by another transaction from the payout address; the interval is checked again", s.payout_id, s.nonce);
                        }
                        Some(_) => {}
                    }
                    continue;
                }
                if db::now() - s.last_broadcast < REBROADCAST_SECS || api.in_pool(&s.tx_id)? {
                    continue;
                }
                if s.attempts == STUCK_AFTER {
                    crate::warn!("payout #{}: transaction {} (nonce {}) is still not in a block after {} sends", s.payout_id, s.tx_id, s.nonce, s.attempts);
                }
                let last_error: Option<String> = conn.query_row("SELECT last_error FROM slots WHERE nonce=?1", params![s.nonce as i64], |r| r.get(0))?;
                if last_error.as_deref() == Some("fee_too_low") {
                    if let Some(sg) = signer {
                        resign(cfg, api, chain, conn, sg, s.nonce, s.payout_id)?;
                        continue;
                    }
                }
                resend.push((s.tx_id.clone(), s.hex.clone()));
            }
        }
    }
    if !resend.is_empty() {
        broadcast(api, conn, &resend)?;
    }
    // payouts whose slots are all done
    let done: Vec<(i64, i64, i64)> = {
        let mut st = conn.prepare(
            "SELECT p.id, SUM(s.status='confirmed'), SUM(s.status='failed') FROM payouts p JOIN slots s ON s.payout_id=p.id
             WHERE p.status='pending' GROUP BY p.id HAVING SUM(s.status='pending')=0",
        )?;
        let r = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        r.collect::<rusqlite::Result<_>>()?
    };
    for (id, ok, failed) in done {
        let status = if failed == 0 { "done" } else if ok == 0 { "failed" } else { "partial" };
        conn.execute("UPDATE payouts SET status=?1 WHERE id=?2", params![status, id])?;
        if failed == 0 {
            crate::info!("payout #{id}: all {ok} transaction(s) confirmed");
        } else {
            crate::warn!("payout #{id}: {ok} transaction(s) confirmed, {failed} failed; the network's figures decide what is paid next");
        }
    }
    Ok(())
}

fn resign(cfg: &Config, api: &mut Api, chain: &Chain, conn: &Connection, signer: &Signer, nonce: u64, payout_id: i64) -> Result<()> {
    let outs: Vec<(String, u128)> = {
        let mut st = conn.prepare("SELECT address, amount FROM payout_items WHERE payout_id=?1 AND slot=?2 ORDER BY CAST(amount AS REAL) DESC, address")?;
        let r = st.query_map(params![payout_id, nonce as i64], |r| Ok((r.get::<_, String>(0)?, db::amt(&r.get::<_, String>(1)?))))?;
        r.collect::<rusqlite::Result<_>>()?
    };
    let fees = api.fees()?;
    let s = ice::transfer(chain, &fees, signer, nonce, &cfg.memo, &outs)?;
    if s.fee > cfg.max_fee {
        bail!("payout #{payout_id}: the fee floor rose to {} ROOT for nonce {nonce}, above payout.max_fee", fmt_root(s.fee));
    }
    conn.execute(
        "UPDATE slots SET tx_id=?1, hex=?2, fee=?3, last_error=NULL WHERE nonce=?4",
        params![s.id, s.hex, s.fee.to_string(), nonce as i64],
    )?;
    crate::info!("payout #{payout_id}: re-signed nonce {nonce} at the new fee floor ({} ROOT)", fmt_root(s.fee));
    broadcast(api, conn, &[(s.id, s.hex)])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(extra: &str) -> Config {
        Config::parse(&format!("[network]\napi=\"https://api-devnet.iceroot.com/api\"\n[validator]\nname=\"v\"\n[payout]\nmemo=\"m\"\n{extra}"), std::path::Path::new("/tmp/c.toml")).unwrap()
    }

    fn addr(i: u8) -> String {
        // valid devnet addresses from the SDK test phrase at different indexes are not needed here:
        // outputs() does not parse addresses
        format!("tice1{i:02}")
    }

    #[test]
    fn outputs_merge_keep_and_sort() {
        let mut p = Plan::default();
        p.intervals = vec![86400, 172800];
        p.due.entry(addr(1)).or_default().insert(86400, 5);
        p.due.entry(addr(1)).or_default().insert(172800, 7);
        p.due.entry(addr(2)).or_default().insert(86400, 20);
        p.keep = vec![(86400, 100), (172800, 50)];
        // no keep address: the keep stays with the payout address
        assert_eq!(outputs(&cfg(""), &p, 10), vec![(addr(2), 20), (addr(1), 12)]);
        let c = cfg("keep_address=\"tice1qqqsyqcyq5rqwzqfpg9scrgwpugpzysnzs23v9ccrydpk8qarc0sfws6vj\"");
        let k = "tice1qqqsyqcyq5rqwzqfpg9scrgwpugpzysnzs23v9ccrydpk8qarc0sfws6vj".to_string();
        assert_eq!(outputs(&c, &p, 10), vec![(k.clone(), 140), (addr(2), 20), (addr(1), 12)]);
        // the keep address also votes: one output, its due plus the keep
        p.due.entry(k.clone()).or_default().insert(86400, 3);
        assert_eq!(outputs(&c, &p, 150)[0], (addr(2), 20));
        assert_eq!(outputs(&c, &p, 149).iter().find(|o| o.0 == k).unwrap().1, 4);
        // payout.sweep: the swept amount replaces the intervals' keep
        p.sweep = Some(1_000);
        assert_eq!(outputs(&c, &p, 10).iter().find(|o| o.0 == k).unwrap().1, 3 + 990);
    }
}
