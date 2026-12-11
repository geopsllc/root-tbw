//! SQLite storage. One file, WAL mode, every state change in a transaction. Amounts are base
//! units of ROOT (10^-18) as decimal text: they do not fit a 64-bit integer.

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;

pub const SCHEMA_VERSION: i64 = 1;
pub const CHAIN: &str = "iceroot";

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);

-- the validator's forged blocks (for the tables and to check the network's pool figure)
CREATE TABLE IF NOT EXISTS blocks (
  height INTEGER PRIMARY KEY,
  id TEXT NOT NULL,
  ts_ms INTEGER NOT NULL,
  round INTEGER NOT NULL,
  reward TEXT NOT NULL,
  fee TEXT NOT NULL,
  payout TEXT NOT NULL          -- forger_payout: reward - donations + fee - burned
);

-- every account whose vote has named the validator: when it first did, and when it stopped
CREATE TABLE IF NOT EXISTS voters (
  address TEXT PRIMARY KEY,
  first_ms INTEGER NOT NULL,
  left_ms INTEGER,              -- NULL: still voting for the validator
  last_height INTEGER NOT NULL  -- height of its latest vote seen
);

-- the validator's SHARE_DECLARE transactions, block order
CREATE TABLE IF NOT EXISTS terms (
  height INTEGER NOT NULL,
  tx_id TEXT PRIMARY KEY,
  at_ms INTEGER NOT NULL,
  effective_s INTEGER NOT NULL,
  share_bp INTEGER NOT NULL,
  days INTEGER NOT NULL,
  payout TEXT NOT NULL
);

-- intervals [start_s, end_s) in protocol seconds, with the network's figures as last read
CREATE TABLE IF NOT EXISTS intervals (
  start_s INTEGER PRIMARY KEY,
  end_s INTEGER NOT NULL,
  share_bp INTEGER NOT NULL,
  days INTEGER NOT NULL,
  payout TEXT NOT NULL,
  pool TEXT NOT NULL DEFAULT '0',
  owed TEXT NOT NULL DEFAULT '0',
  expected TEXT NOT NULL DEFAULT '0',
  credited TEXT NOT NULL DEFAULT '0',
  voters INTEGER NOT NULL DEFAULT 0,      -- voters with an expected share
  status TEXT NOT NULL,                   -- waiting | paying | settled | short | late | skipped | shadow
  rounds INTEGER NOT NULL DEFAULT 0,      -- payouts sent for it
  keep_paid INTEGER NOT NULL DEFAULT 0,
  checked_at INTEGER NOT NULL DEFAULT 0,
  note TEXT
);

-- one voter's line for one interval: the network's expected and credited, and what we sent
CREATE TABLE IF NOT EXISTS lines (
  start_s INTEGER NOT NULL,
  address TEXT NOT NULL,
  expected TEXT NOT NULL,
  credited TEXT NOT NULL,
  sent TEXT NOT NULL DEFAULT '0',
  PRIMARY KEY (start_s, address)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS payouts (
  id INTEGER PRIMARY KEY,
  created_at INTEGER NOT NULL,
  mode TEXT NOT NULL,           -- live | shadow
  status TEXT NOT NULL,         -- pending | done | failed | shadow
  intervals TEXT NOT NULL,      -- start_s list, comma separated
  total TEXT NOT NULL,
  fees TEXT NOT NULL DEFAULT '0',
  note TEXT
);

CREATE TABLE IF NOT EXISTS payout_items (
  payout_id INTEGER NOT NULL,
  address TEXT NOT NULL,
  kind TEXT NOT NULL,           -- voter | keep
  amount TEXT NOT NULL,
  slot INTEGER,                 -- nonce of the transaction carrying it
  PRIMARY KEY (payout_id, address)
);

-- one nonce of the payout address, carrying one signed transfer. Re-signing (a fee change) keeps
-- the nonce, so a payment can never be made twice.
CREATE TABLE IF NOT EXISTS slots (
  nonce INTEGER PRIMARY KEY,
  payout_id INTEGER NOT NULL,
  tx_id TEXT NOT NULL,
  hex TEXT NOT NULL,
  fee TEXT NOT NULL,
  status TEXT NOT NULL,         -- pending | confirmed | failed
  height INTEGER,
  last_broadcast INTEGER NOT NULL DEFAULT 0,
  attempts INTEGER NOT NULL DEFAULT 0,
  used_at INTEGER,              -- when the relay first showed the nonce used without our transaction indexed
  last_error TEXT
);

CREATE TABLE IF NOT EXISTS commands (
  id INTEGER PRIMARY KEY,
  cmd TEXT NOT NULL,
  arg TEXT,
  created_at INTEGER NOT NULL,
  done_at INTEGER,
  result TEXT
);
"#;

pub fn open(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let c = Connection::open(path).with_context(|| format!("cannot open database {}", path.display()))?;
    c.busy_timeout(std::time::Duration::from_secs(15))?;
    c.pragma_update(None, "journal_mode", "WAL")?;
    c.pragma_update(None, "synchronous", "FULL")?;
    c.execute_batch(SCHEMA)?;
    let v: Option<String> = c.query_row("SELECT value FROM meta WHERE key='schema'", [], |r| r.get(0)).optional()?;
    match v {
        None => {
            set(&c, "schema", &SCHEMA_VERSION.to_string())?;
            set(&c, "chain", CHAIN)?;
        }
        Some(v) if v.parse::<i64>().unwrap_or(0) > SCHEMA_VERSION => bail!("database {} was written by a newer root-tbw", path.display()),
        Some(_) if get(&c, "chain")?.as_deref() != Some(CHAIN) => bail!("database {} is not a root-tbw database", path.display()),
        _ => {}
    }
    Ok(c)
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

pub fn get(c: &Connection, key: &str) -> Result<Option<String>> {
    Ok(c.query_row("SELECT value FROM meta WHERE key=?1", params![key], |r| r.get(0)).optional()?)
}

pub fn get_i64(c: &Connection, key: &str) -> Result<Option<i64>> {
    Ok(get(c, key)?.and_then(|v| v.parse().ok()))
}

pub fn set(c: &Connection, key: &str, value: &str) -> Result<()> {
    c.execute("INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![key, value])?;
    Ok(())
}

/// A decimal text amount from the database.
pub fn amt(s: &str) -> u128 {
    s.parse().unwrap_or(0)
}

/// Single-instance lock next to the database (released when the process exits).
pub struct Lock(#[allow(dead_code)] std::fs::File);

pub fn lock(dir: &Path) -> Result<Lock> {
    use std::os::unix::io::AsRawFd;
    std::fs::create_dir_all(dir)?;
    let p = dir.join("root-tbw.lock");
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&p).with_context(|| format!("cannot open {}", p.display()))?;
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        bail!("another root-tbw process is using {} (is the service running?)", dir.display());
    }
    Ok(Lock(f))
}

pub fn is_locked(dir: &Path) -> bool {
    use std::os::unix::io::AsRawFd;
    let p = dir.join("root-tbw.lock");
    let Ok(f) = std::fs::OpenOptions::new().write(true).open(&p) else { return false };
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
        false
    } else {
        true
    }
}

/// The declarations in block order, as terms.rs takes them.
pub fn declarations(c: &Connection, epoch_unix: i64) -> Result<Vec<crate::terms::Declaration>> {
    let mut st = c.prepare("SELECT at_ms, share_bp, days, payout FROM terms ORDER BY height, rowid")?;
    let rows = st.query_map([], |r| {
        Ok(crate::terms::Declaration {
            at: r.get::<_, i64>(0)?.div_euclid(1000) - epoch_unix,
            share_bp: r.get::<_, i64>(1)? as u16,
            days: r.get::<_, i64>(2)? as u8,
            payout: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[derive(Clone, Debug)]
pub struct IntervalRow {
    pub start_s: i64,
    pub end_s: i64,
    pub share_bp: u16,
    pub days: u8,
    pub payout: String,
    pub pool: u128,
    pub owed: u128,
    pub expected: u128,
    pub credited: u128,
    pub voters: i64,
    pub status: String,
    pub rounds: i64,
    pub keep_paid: bool,
    pub checked_at: i64,
    pub note: Option<String>,
}

const IV_COLS: &str = "start_s, end_s, share_bp, days, payout, pool, owed, expected, credited, voters, status, rounds, keep_paid, checked_at, note";

fn iv_row(r: &rusqlite::Row) -> rusqlite::Result<IntervalRow> {
    Ok(IntervalRow {
        start_s: r.get(0)?,
        end_s: r.get(1)?,
        share_bp: r.get::<_, i64>(2)? as u16,
        days: r.get::<_, i64>(3)? as u8,
        payout: r.get(4)?,
        pool: amt(&r.get::<_, String>(5)?),
        owed: amt(&r.get::<_, String>(6)?),
        expected: amt(&r.get::<_, String>(7)?),
        credited: amt(&r.get::<_, String>(8)?),
        voters: r.get(9)?,
        status: r.get(10)?,
        rounds: r.get(11)?,
        keep_paid: r.get::<_, i64>(12)? != 0,
        checked_at: r.get(13)?,
        note: r.get(14)?,
    })
}

pub fn intervals(c: &Connection, where_: &str, limit: usize) -> Result<Vec<IntervalRow>> {
    let mut st = c.prepare(&format!("SELECT {IV_COLS} FROM intervals {where_} ORDER BY start_s DESC LIMIT {limit}"))?;
    let rows = st.query_map([], iv_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn interval(c: &Connection, start_s: i64) -> Result<Option<IntervalRow>> {
    Ok(c.query_row(&format!("SELECT {IV_COLS} FROM intervals WHERE start_s=?1"), params![start_s], iv_row).optional()?)
}

pub fn save_interval(c: &Connection, i: &IntervalRow) -> Result<()> {
    c.execute(
        &format!(
            "INSERT INTO intervals({IV_COLS}) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)
             ON CONFLICT(start_s) DO UPDATE SET end_s=excluded.end_s, share_bp=excluded.share_bp, days=excluded.days, payout=excluded.payout,
             pool=excluded.pool, owed=excluded.owed, expected=excluded.expected, credited=excluded.credited, voters=excluded.voters,
             status=excluded.status, rounds=excluded.rounds, keep_paid=excluded.keep_paid, checked_at=excluded.checked_at, note=excluded.note"
        ),
        params![
            i.start_s,
            i.end_s,
            i.share_bp as i64,
            i.days as i64,
            i.payout,
            i.pool.to_string(),
            i.owed.to_string(),
            i.expected.to_string(),
            i.credited.to_string(),
            i.voters,
            i.status,
            i.rounds,
            i.keep_paid as i64,
            i.checked_at,
            i.note
        ],
    )?;
    Ok(())
}

#[derive(Clone, Debug)]
pub struct Slot {
    pub nonce: u64,
    pub payout_id: i64,
    pub tx_id: String,
    pub hex: String,
    pub status: String,
    pub last_broadcast: i64,
    pub attempts: i64,
}

pub fn pending_slots(c: &Connection) -> Result<Vec<Slot>> {
    let mut st = c.prepare("SELECT nonce, payout_id, tx_id, hex, status, last_broadcast, attempts FROM slots WHERE status='pending' ORDER BY nonce")?;
    let rows = st.query_map([], |r| {
        Ok(Slot {
            nonce: r.get::<_, i64>(0)? as u64,
            payout_id: r.get(1)?,
            tx_id: r.get(2)?,
            hex: r.get(3)?,
            status: r.get(4)?,
            last_broadcast: r.get(5)?,
            attempts: r.get(6)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_and_intervals() {
        let dir = std::env::temp_dir().join(format!("root-tbw-db-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let c = open(&dir.join("t.db")).unwrap();
        assert_eq!(get(&c, "chain").unwrap().as_deref(), Some("iceroot"));
        let mut i = IntervalRow {
            start_s: 86400,
            end_s: 172800,
            share_bp: 9000,
            days: 1,
            payout: "tice1x".into(),
            pool: 5_320_000_000_000_000_000,
            owed: 4_788_000_000_000_000_000,
            expected: 0,
            credited: 0,
            voters: 0,
            status: "waiting".into(),
            rounds: 0,
            keep_paid: false,
            checked_at: 0,
            note: None,
        };
        save_interval(&c, &i).unwrap();
        i.status = "settled".into();
        i.credited = u128::MAX;
        save_interval(&c, &i).unwrap();
        let back = interval(&c, 86400).unwrap().unwrap();
        assert_eq!((back.status.as_str(), back.credited, back.pool), ("settled", u128::MAX, 5_320_000_000_000_000_000));
        c.execute("INSERT INTO terms VALUES(5, 'a', ?1, 0, 9000, 1, 'P')", params![(1_000 + 100_000) * 1000]).unwrap();
        let d = declarations(&c, 1_000).unwrap();
        assert_eq!((d[0].at, d[0].effective()), (100_000, 259_200));
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
