mod api;
mod config;
mod db;
mod engine;
mod ice;
mod log;
mod payout;
mod service;
mod terms;
mod upgrade;

use anyhow::{anyhow, bail, Context, Result};
use api::Api;
use clap::{Parser, Subcommand};
use config::{fmt_pct, fmt_root, fmt_root8, Config, BPS};
use engine::{fmt_time, Me, Sync};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const AFTER_HELP: &str = "\
Getting started:
  root-tbw init                      record the validator, read its terms, voters and blocks
  root-tbw check                     check config, API and secret; changes nothing
  sudo root-tbw service install      install the systemd service (or: service install --rootless)
  root-tbw start                     start it;  root-tbw logs -f  to follow it

The share, the interval and the payout address are your on-chain terms: send a SHARE_DECLARE
from your wallet. root-tbw reads them and pays each interval exactly what the network measures.

Day to day:
  root-tbw status                    terms, current interval, sync, payouts in flight
  root-tbw intervals [ID]            settled intervals, or one interval voter by voter
  root-tbw voters [--all]            voters now, with what they were owed and credited
  root-tbw blocks [-n 50]            your last blocks and their forger payouts
  root-tbw payouts [ID]              payout history, or one payout in detail
  root-tbw settle-now                check the ended intervals now (skips payout.delay_minutes, not finality)
  root-tbw reload                    re-read the config after editing it
  root-tbw upgrade [--check]         install the newest release (keeps config, secret, data)

The config is ~/.root-tbw/config.toml unless -c/--config or ROOT_TBW_CONFIG says otherwise.
Every option is explained in config.example.toml. More: root-tbw <command> --help";

#[derive(Parser)]
#[command(name = "root-tbw", version, after_help = AFTER_HELP, about = "Reward sharing for IceRoot validators, paid exactly as the network measures it")]
struct Cli {
    /// Config file [default: ~/.root-tbw/config.toml]
    #[arg(short, long, global = true, env = "ROOT_TBW_CONFIG")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create the database: record the validator, read its terms, voters and recent blocks
    Init {
        /// Also settle the interval whose receipt window is still open (default: only intervals
        /// that end after init)
        #[arg(long)]
        settle_open_window: bool,
    },
    /// Run the service in the foreground (systemd runs this)
    Run,
    /// Check the config, the API and the secret without changing anything
    Check,
    /// Terms, current interval, sync and payout state
    Status {
        /// Print it as JSON, for monitoring tools (amounts in base units, times in unix ms)
        #[arg(long)]
        json: bool,
    },
    /// Intervals and how they were settled, or one interval voter by voter
    Intervals {
        /// Show this interval in detail (the ID column of the list)
        id: Option<i64>,
        /// How many intervals to list
        #[arg(short = 'n', long, default_value_t = 14)]
        limit: usize,
    },
    /// The validator's voters, with what each was owed and credited
    Voters {
        /// Include accounts that no longer vote for the validator
        #[arg(long)]
        all: bool,
    },
    /// The validator's blocks and their forger payouts
    Blocks {
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// Recent payouts, or one payout in detail
    Payouts {
        id: Option<i64>,
        #[arg(short = 'n', long, default_value_t = 10)]
        limit: usize,
    },
    /// Ask the running service to check the ended intervals now
    SettleNow,
    /// Show the service log (journald)
    Logs {
        #[arg(short, long)]
        follow: bool,
        #[arg(short = 'n', long, default_value_t = 100)]
        lines: u32,
        /// e.g. "1 hour ago", "today", "2026-12-20 10:00"
        #[arg(long)]
        since: Option<String>,
    },
    /// Install / remove the systemd service (sudo; or --rootless for a user service)
    Service {
        #[command(subcommand)]
        action: service::ServiceCmd,
    },
    /// systemctl start root-tbw
    Start,
    /// systemctl stop root-tbw
    Stop,
    /// systemctl restart root-tbw
    Restart,
    /// Re-read the config without a restart
    Reload,
    /// Install the newest release and restart the service (config, secret and database are kept)
    Upgrade {
        #[arg(long)]
        check: bool,
        #[arg(long)]
        version: Option<String>,
        #[arg(long)]
        from_source: bool,
        #[arg(long)]
        force: bool,
    },
}

fn main() {
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let cli = Cli::parse();
    if let Err(e) = real_main(cli) {
        error!("{e:#}");
        let code = if e.downcast_ref::<Fatal>().is_some() { 2 } else { 1 };
        std::process::exit(code);
    }
}

/// An error that a restart cannot fix. systemd does not restart on it.
#[derive(Debug)]
struct Fatal(String);
impl std::fmt::Display for Fatal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Fatal {}

fn config_path(cli: &Cli) -> PathBuf {
    cli.config.clone().unwrap_or_else(config::default_config_path)
}

fn real_main(cli: Cli) -> Result<()> {
    match &cli.cmd {
        Cmd::Logs { follow, lines, since } => return service::logs(*follow, *lines, since.as_deref()),
        Cmd::Service { action } => return service::run(action, &config_path(&cli)),
        Cmd::Start => return service::systemctl("start"),
        Cmd::Stop => return service::systemctl("stop"),
        Cmd::Restart => return service::systemctl("restart"),
        Cmd::Reload => return service::systemctl("reload"),
        Cmd::Upgrade { check, version, from_source, force } => return upgrade::run(&config_path(&cli), *check, version.as_deref(), *from_source, *force),
        _ => {}
    }
    let cfg = Config::load(&config_path(&cli)).map_err(|e| anyhow!(Fatal(format!("{e:#}"))))?;
    match &cli.cmd {
        Cmd::Init { settle_open_window } => cmd_init(&cfg, *settle_open_window),
        Cmd::Run => cmd_run(&cli, cfg),
        Cmd::Check => cmd_check(&cfg),
        Cmd::Status { json: false } => cmd_status(&cfg),
        Cmd::Status { json: true } => cmd_status_json(&cfg),
        Cmd::Intervals { id, limit } => cmd_intervals(&cfg, *id, *limit),
        Cmd::Voters { all } => cmd_voters(&cfg, *all),
        Cmd::Blocks { limit } => cmd_blocks(&cfg, *limit),
        Cmd::Payouts { id, limit } => cmd_payouts(&cfg, *id, *limit),
        Cmd::SettleNow => queue(&cfg, "settle-now"),
        _ => unreachable!(),
    }
}

fn open_db(cfg: &Config) -> Result<Connection> {
    let p = cfg.db_path();
    if !p.exists() {
        bail!("no database at {}: run  root-tbw init", p.display());
    }
    db::open(&p)
}

fn api_for(cfg: &Config) -> Api {
    Api::new(&cfg.api, &cfg.indexer, cfg.requests_per_minute)
}

fn signer_for(cfg: &Config) -> Result<ice::Signer> {
    let secret = config::load_secret(cfg)?;
    ice::Signer::from_phrase(secret.phrase.trim()).map_err(|e| anyhow!(Fatal(format!("secret file: {e:#}"))))
}

fn now_s(conn: &Connection, me: &Me) -> i64 {
    let ms = db::get(conn, "indexed").ok().flatten().and_then(|v| v.split(' ').nth(1).and_then(|x| x.parse().ok())).unwrap_or(db::now() * 1000);
    me.proto(ms)
}

fn cmd_init(cfg: &Config, settle_open_window: bool) -> Result<()> {
    let _lock = db::lock(&cfg.data_dir)?;
    let mut conn = db::open(&cfg.db_path())?;
    let mut api = api_for(cfg);
    let me = engine::initialize(cfg, &mut api, &mut conn, settle_open_window)?;
    let voters: i64 = conn.query_row("SELECT COUNT(*) FROM voters WHERE left_ms IS NULL", [], |r| r.get(0))?;
    let blocks: i64 = conn.query_row("SELECT COUNT(*) FROM blocks", [], |r| r.get(0))?;
    info!("initialized {} with {voters} voter(s) and {blocks} recent block(s), {} API requests. Next: root-tbw check, then start the service", me.name, api.requests);
    Ok(())
}

fn cmd_check(cfg: &Config) -> Result<()> {
    let mut api = api_for(cfg);
    let chain = api.chain()?;
    let (tip, _) = api.tip()?;
    let st = api.indexer_status()?;
    println!("config      {} OK", cfg.path.display());
    println!("relay       {} {} chain {} at height {tip}", cfg.api, chain.network, chain.chain_id);
    println!("indexer     {} at height {} ({})", cfg.indexer, st.height, st.state);
    if st.chain_id != chain.chain_id || st.genesis != chain.genesis {
        bail!("the indexer follows another chain than the relay");
    }
    let v = api.validator(&cfg.validator)?.ok_or_else(|| anyhow!("validator {} not found", cfg.validator))?;
    println!(
        "validator   {} {} {}{}",
        v.name,
        v.address,
        v.status,
        match v.rank {
            Some(r) => format!(", rank {r}{}", if v.seated { " (seated)" } else { "" }),
            None => String::new(),
        }
    );
    println!("votes       {} voter(s), weight {} ROOT at the latest round snapshot", v.voters, fmt_root8(v.vote_weight));
    let terms = api.terms(&v.name)?;
    let payout_addr = match terms.last() {
        Some(t) => {
            println!(
                "terms       {} to voters every {} day(s), paid from {}, from {}",
                fmt_pct(t.share_bp as u64),
                t.days,
                t.payout,
                fmt_time((t.effective_s + chain.epoch_unix) * 1000)
            );
            Some(t.payout.clone())
        }
        None => {
            println!("terms       NONE declared yet: send a SHARE_DECLARE from the wallet; nothing is owed until it takes effect");
            None
        }
    };
    let fees = api.fees()?;
    println!("fees        {} ROOT per byte; payout.max_fee {} ROOT per transaction", fmt_root(fees.min_fee), fmt_root(cfg.max_fee));
    if !cfg.keep_address.is_empty() {
        if payout_addr.as_deref().is_some_and(|p| p != v.address) {
            println!("keep        payout.keep_address is ignored: the payout address is not the validator account, so it receives no rewards");
        } else {
            println!("keep        what voters are not owed (pool - owed - fees) goes to {}", cfg.keep_address);
            if cfg.sweep {
                println!("sweep       every payout also sends all beyond what voters are still owed to {}", cfg.keep_address);
            }
        }
    }
    if cfg.payout_enabled {
        let s = signer_for(cfg)?;
        let a = api.account(&s.address)?;
        println!("secret      OK, signs as {}", s.address);
        println!("balance     {} ROOT (next nonce {})", fmt_root8(a.balance), a.nonce.max(a.mempool_nonce) + 1);
        match payout_addr {
            Some(p) if p != s.address => bail!(Fatal(format!("the terms name the payout address {p}, but the secret belongs to {}: payments must come from {p}", s.address))),
            _ => {}
        }
    } else {
        println!("payouts     SHADOW mode: intervals are checked and payouts recorded, nothing is sent");
    }
    if cfg.db_path().exists() {
        let c = db::open(&cfg.db_path())?;
        if let Some(n) = db::get(&c, "validator_name")? {
            if n != v.name {
                bail!(Fatal(format!("the database belongs to validator {n}, the config names {}", v.name)));
            }
            println!("database    {} OK", cfg.db_path().display());
        }
    } else {
        println!("database    not created yet: run  root-tbw init");
    }
    Ok(())
}

fn queue(cfg: &Config, cmd: &str) -> Result<()> {
    let conn = open_db(cfg)?;
    conn.execute("INSERT INTO commands(cmd,created_at) VALUES(?1,?2)", params![cmd, db::now()])?;
    if db::is_locked(&cfg.data_dir) {
        println!("queued; the running service picks it up within {} s (watch: root-tbw logs -f)", cfg.poll_seconds);
    } else {
        println!("queued, but the service is not running: it runs when the service starts");
    }
    Ok(())
}

fn cmd_status(cfg: &Config) -> Result<()> {
    let conn = open_db(cfg)?;
    let me = Me::load(&conn)?;
    let now = now_s(&conn, &me);
    println!("validator   {} {} ({} chain {})", me.name, me.address, me.network, me.chain_id);
    println!("mode        {}", if cfg.payout_enabled { "live payouts" } else { "SHADOW (nothing is sent)" });
    println!("service     {}", if db::is_locked(&cfg.data_dir) { "running" } else { "not running" });
    if let Some(v) = db::get(&conn, "indexed")? {
        let mut it = v.split(' ');
        let h = it.next().unwrap_or("?");
        let ms: i64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        println!("indexed     height {h}, block time {}", fmt_time(ms));
    }
    let decls = db::declarations(&conn, me.epoch_unix)?;
    match terms::current(&decls, now) {
        Some(i) => {
            println!("terms       {} to voters every {} day(s), paid from {}", fmt_pct(i.share_bp as u64), i.days, i.payout);
            println!("interval    {} to {} (payments for it count until {})", fmt_time(me.ms(i.start)), fmt_time(me.ms(i.end)), fmt_time(me.ms(i.window_end())));
        }
        None => println!("terms       none in force"),
    }
    if let Some(p) = terms::pending(&decls, now) {
        println!("pending     {} every {} day(s) from {}", fmt_pct(p.share_bp as u64), p.days, fmt_time(me.ms(p.effective())));
    }
    if let Some(c) = db::get(&conn, "last_check")? {
        let mut it = c.split(' ');
        let t: i64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        println!("voters      last checked {} ({} change(s))", fmt_time(t * 1000), it.next().unwrap_or("0"));
    }
    let open: i64 = conn.query_row("SELECT COUNT(*) FROM intervals WHERE status IN ('waiting','paying')", [], |r| r.get(0))?;
    let bad: i64 = conn.query_row("SELECT COUNT(*) FROM intervals WHERE status IN ('short','late')", [], |r| r.get(0))?;
    let flight: i64 = conn.query_row("SELECT COUNT(*) FROM slots WHERE status='pending'", [], |r| r.get(0))?;
    println!("intervals   {open} being settled, {bad} short or late, {flight} transaction(s) in flight");
    if let Some(r) = db::intervals(&conn, "WHERE status NOT IN ('waiting')", 1)?.first() {
        println!("last        {} {}: expected {} ROOT, credited {} ROOT", fmt_time(me.ms(r.start_s)), r.status, fmt_root8(r.expected), fmt_root8(r.credited));
    }
    Ok(())
}

/// `status --json`: the same facts as `status` plus the last intervals and payouts, for
/// monitoring. Amounts are base-unit strings, times unix milliseconds. Fields are only added.
fn cmd_status_json(cfg: &Config) -> Result<()> {
    use serde_json::{json, Value};
    let conn = open_db(cfg)?;
    let me = Me::load(&conn)?;
    let now = now_s(&conn, &me);
    let (indexed_height, indexed_ms) = match db::get(&conn, "indexed")? {
        Some(v) => {
            let mut it = v.split(' ');
            (it.next().and_then(|x| x.parse::<u64>().ok()), it.next().and_then(|x| x.parse::<i64>().ok()))
        }
        None => (None, None),
    };
    let decls = db::declarations(&conn, me.epoch_unix)?;
    let cur = terms::current(&decls, now);
    let terms = cur.as_ref().map(|i| {
        json!({ "share_bp": i.share_bp, "days": i.days, "payout": i.payout, "interval_start": me.ms(i.start), "interval_end": me.ms(i.end), "window_end": me.ms(i.window_end()) })
    });
    let pending = terms::pending(&decls, now).map(|p| json!({ "share_bp": p.share_bp, "days": p.days, "payout": p.payout, "effective": me.ms(p.effective()) }));
    let last_check = db::get(&conn, "last_check")?.map(|c| {
        let mut it = c.split(' ');
        json!({ "at": it.next().and_then(|x| x.parse::<i64>().ok()).unwrap_or(0) * 1000, "changes": it.next().and_then(|x| x.parse::<i64>().ok()).unwrap_or(0) })
    });
    let count = |sql: &str| -> Result<i64> { Ok(conn.query_row(sql, [], |r| r.get(0))?) };
    let intervals: Vec<Value> = db::intervals(&conn, "", 7)?
        .iter()
        .map(|r| {
            json!({
                "start": me.ms(r.start_s), "end": me.ms(r.end_s), "share_bp": r.share_bp, "days": r.days, "status": r.status,
                "pool": r.pool.to_string(), "owed": r.owed.to_string(), "expected": r.expected.to_string(), "credited": r.credited.to_string(),
                "voters": r.voters, "rounds": r.rounds, "note": r.note,
            })
        })
        .collect();
    // The validator's forged blocks as root-tbw has read them.
    // share_bp is the terms in force at the block (0 before any); voters/kept split its payout
    // the way an interval pool is split.
    let block = |r: &rusqlite::Row| -> rusqlite::Result<Value> {
        let at: i64 = r.get(1)?;
        let payout: String = r.get(5)?;
        let bp = terms::in_force(&decls, me.proto(at)).map_or(0, |d| d.share_bp) as u128;
        let voters = db::amt(&payout) * bp / BPS as u128;
        Ok(json!({ "height": r.get::<_, i64>(0)?, "at": at, "round": r.get::<_, i64>(2)?, "reward": r.get::<_, String>(3)?, "fee": r.get::<_, String>(4)?,
                   "payout": payout, "share_bp": bp, "voters": voters.to_string(), "kept": (db::amt(&payout) - voters).to_string() }))
    };
    let mut st = conn.prepare("SELECT height, ts_ms, round, reward, fee, payout FROM blocks ORDER BY height DESC LIMIT 5")?;
    let recent_blocks: Vec<Value> = st.query_map([], block)?.collect::<rusqlite::Result<_>>()?;
    let (in_interval, interval_payout) = match &cur {
        Some(i) => {
            let mut st = conn.prepare("SELECT payout FROM blocks WHERE ts_ms >= ?1 AND ts_ms < ?2")?;
            let p: Vec<String> = st.query_map(params![me.ms(i.start), me.ms(i.end)], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            (p.len() as i64, p.iter().map(|x| db::amt(x)).sum::<u128>())
        }
        None => (0, 0),
    };
    let blocks = json!({
        "count": count("SELECT COUNT(*) FROM blocks")?,
        "scanned_height": db::get_i64(&conn, "last_block_height")?,
        "since_height": db::get_i64(&conn, "blocks_from")?,
        "in_interval": in_interval,
        "interval_payout": interval_payout.to_string(),
        "recent": recent_blocks,
    });
    // Live payouts that went through, all time.
    let mut st = conn.prepare("SELECT total, fees FROM payouts WHERE mode='live' AND status='done'")?;
    let done: Vec<(String, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    let paid = json!({
        "count": done.len(),
        "total": done.iter().map(|d| db::amt(&d.0)).sum::<u128>().to_string(),
        "fees": done.iter().map(|d| db::amt(&d.1)).sum::<u128>().to_string(),
        "failed": count("SELECT COUNT(*) FROM payouts WHERE status='failed'")?,
        "pending": count("SELECT COUNT(*) FROM payouts WHERE status='pending'")?,
    });
    let mut st = conn.prepare(
        "SELECT p.id, p.created_at, p.mode, p.status, p.intervals, p.total, p.fees,
                (SELECT COUNT(*) FROM payout_items i WHERE i.payout_id=p.id AND i.kind='voter')
         FROM payouts p ORDER BY p.id DESC LIMIT 5",
    )?;
    let payouts: Vec<Value> = st
        .query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?, "at": r.get::<_, i64>(1)? * 1000, "mode": r.get::<_, String>(2)?, "status": r.get::<_, String>(3)?,
                "intervals": r.get::<_, String>(4)?.split(',').filter_map(|x| x.trim().parse::<i64>().ok()).map(|s| me.ms(s)).collect::<Vec<_>>(),
                "total": r.get::<_, String>(5)?, "fees": r.get::<_, String>(6)?, "voters": r.get::<_, i64>(7)?,
            }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    // The last live payout that went through: when it was made and the highest block its transactions landed in.
    let last_payout = conn
        .query_row(
            "SELECT p.created_at, (SELECT MAX(height) FROM slots s WHERE s.payout_id=p.id) FROM payouts p
             WHERE p.mode='live' AND p.status='done' ORDER BY p.id DESC LIMIT 1",
            [],
            |r| Ok(json!({ "at": r.get::<_, i64>(0)? * 1000, "height": r.get::<_, Option<i64>>(1)? })),
        )
        .optional()?;
    // Stored by the running service; not valid while a payout is in flight.
    let in_flight = count("SELECT COUNT(*) FROM slots WHERE status='pending'")?;
    let sweep = payout::payer_now(&conn, &me)?.is_some_and(|p| payout::sweeps(cfg, &me, &p));
    let sweep_now = db::get(&conn, "sweep_now")?
        .filter(|_| sweep && in_flight == 0)
        .and_then(|v| v.split_once(' ').and_then(|(t, a)| Some((t.parse::<i64>().ok()? * 1000, a.to_string()))));
    let out = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "validator": { "name": me.name, "address": me.address, "network": me.network, "chain_id": me.chain_id },
        "live": cfg.payout_enabled,
        "running": db::is_locked(&cfg.data_dir),
        "indexed": { "height": indexed_height, "at": indexed_ms },
        "terms": terms,
        "pending_terms": pending,
        "last_check": last_check,
        "settling": count("SELECT COUNT(*) FROM intervals WHERE status IN ('waiting','paying')")?,
        "short_or_late": count("SELECT COUNT(*) FROM intervals WHERE status IN ('short','late')")?,
        "in_flight": in_flight,
        "sweep": sweep,
        "sweep_now": sweep_now.as_ref().map(|x| &x.1),
        "sweep_now_at": sweep_now.as_ref().map(|x| x.0),
        "blocks": blocks,
        "intervals": intervals,
        "paid": paid,
        "payouts": payouts,
        "last_payout": last_payout,
    });
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

fn cmd_intervals(cfg: &Config, id: Option<i64>, limit: usize) -> Result<()> {
    let conn = open_db(cfg)?;
    let me = Me::load(&conn)?;
    if let Some(id) = id {
        let r = db::interval(&conn, id)?.ok_or_else(|| anyhow!("no interval {id}"))?;
        println!("interval {} to {} ({} day(s)), share {}, paid from {}", fmt_time(me.ms(r.start_s)), fmt_time(me.ms(r.end_s)), r.days, fmt_pct(r.share_bp as u64), r.payout);
        println!("pool {} ROOT, owed {} ROOT, expected {} ROOT, credited {} ROOT; {} ({} payout(s))", fmt_root(r.pool), fmt_root(r.owed), fmt_root(r.expected), fmt_root(r.credited), r.status, r.rounds);
        if let Some(n) = &r.note {
            println!("note: {n}");
        }
        println!("\n{:<64} {:>18} {:>18} {:>18}", "voter", "expected", "credited", "sent");
        let mut st = conn.prepare("SELECT address, expected, credited, sent FROM lines WHERE start_s=?1 ORDER BY CAST(expected AS REAL) DESC")?;
        let rows = st.query_map(params![id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))?;
        for row in rows {
            let (a, e, c, s) = row?;
            println!("{a:<64} {:>18} {:>18} {:>18}", fmt_root8(db::amt(&e)), fmt_root8(db::amt(&c)), fmt_root8(db::amt(&s)));
        }
        println!("\nexpected and credited are the network's figures as of the last check");
        return Ok(());
    }
    println!("{:>9} {:<17} {:>4} {:>6} {:>12} {:>12} {:>12} {:>12} {:>6}  status", "ID", "start", "days", "share", "pool", "owed", "expected", "credited", "voters");
    for r in db::intervals(&conn, "", limit)? {
        println!(
            "{:>9} {:<17} {:>4} {:>6} {:>12} {:>12} {:>12} {:>12} {:>6}  {}{}",
            r.start_s,
            fmt_time(me.ms(r.start_s)).trim_end_matches(" UTC"),
            r.days,
            fmt_pct(r.share_bp as u64),
            fmt_root8(r.pool),
            fmt_root8(r.owed),
            fmt_root8(r.expected),
            fmt_root8(r.credited),
            r.voters,
            r.status,
            r.note.as_deref().map(|n| format!(" ({n})")).unwrap_or_default()
        );
    }
    println!("root-tbw intervals ID  shows one interval voter by voter");
    Ok(())
}

fn cmd_voters(cfg: &Config, all: bool) -> Result<()> {
    let conn = open_db(cfg)?;
    let me = Me::load(&conn)?;
    let mut api = api_for(cfg);
    let now = api.voters_now(&me.name)?;
    let totals = |a: &str| -> (u128, u128) {
        let mut st = conn.prepare_cached("SELECT expected, credited FROM lines WHERE address=?1").unwrap();
        let rows = st.query_map(params![a], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).unwrap();
        rows.flatten().fold((0, 0), |acc, (e, c)| (acc.0 + db::amt(&e), acc.1 + db::amt(&c)))
    };
    println!("{:<64} {:>14} {:>6} {:>14} {:>14} {:>14}", "voter", "balance", "split", "weight", "expected", "credited");
    let mut weight = 0u128;
    for v in &now {
        let (e, c) = totals(&v.address);
        weight += if v.counts { v.weight } else { 0 };
        println!(
            "{:<64} {:>14} {:>6} {:>14} {:>14} {:>14}{}",
            v.address,
            fmt_root8(v.balance),
            fmt_pct(v.basis_points),
            fmt_root8(v.weight),
            fmt_root8(e),
            fmt_root8(c),
            if v.counts { "" } else { "  no weight (above 5% of supply)" }
        );
    }
    if all {
        let mut st = conn.prepare("SELECT address, left_ms FROM voters WHERE left_ms IS NOT NULL ORDER BY left_ms DESC")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows {
            let (a, left) = row?;
            let (e, c) = totals(&a);
            println!("{a:<64} {:>14} {:>6} {:>14} {:>14} {:>14}  left {}", "-", "-", "-", fmt_root8(e), fmt_root8(c), fmt_time(left));
        }
    }
    println!("{} voter(s), weight {} ROOT now; expected and credited are totals over the intervals root-tbw checked", now.len(), fmt_root8(weight));
    Ok(())
}

fn cmd_blocks(cfg: &Config, limit: usize) -> Result<()> {
    let conn = open_db(cfg)?;
    println!("{:>9} {:<17} {:>8} {:>12} {:>12} {:>12}", "height", "time", "round", "reward", "fees", "payout");
    let mut st = conn.prepare("SELECT height, ts_ms, round, reward, fee, payout FROM blocks ORDER BY height DESC LIMIT ?1")?;
    let rows = st.query_map(params![limit as i64], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?)))?;
    for row in rows {
        let (h, ts, round, reward, fee, payout) = row?;
        println!(
            "{h:>9} {:<17} {round:>8} {:>12} {:>12} {:>12}",
            fmt_time(ts).trim_end_matches(" UTC"),
            fmt_root8(db::amt(&reward)),
            fmt_root8(db::amt(&fee)),
            fmt_root8(db::amt(&payout))
        );
    }
    println!("payout = reward - donations + fees - burned fees: what the network counts in the interval's pool");
    Ok(())
}

fn cmd_payouts(cfg: &Config, id: Option<i64>, limit: usize) -> Result<()> {
    let conn = open_db(cfg)?;
    let me = Me::load(&conn)?;
    if let Some(id) = id {
        let (created, mode, status, ivs, total, fees): (i64, String, String, String, String, String) = conn
            .query_row("SELECT created_at, mode, status, intervals, total, fees FROM payouts WHERE id=?1", params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
            .with_context(|| format!("no payout {id}"))?;
        let ivs: Vec<String> = ivs.split(',').filter_map(|s| s.parse::<i64>().ok()).map(|s| fmt_time(me.ms(s))).collect();
        println!("payout #{id} {mode} {status}, {} ROOT plus {} ROOT fees, made {}", fmt_root(db::amt(&total)), fmt_root(db::amt(&fees)), fmt_time(created * 1000));
        println!("for the interval(s) from {}", ivs.join(", "));
        let mut st = conn.prepare("SELECT nonce, tx_id, fee, status, height, attempts, last_error FROM slots WHERE payout_id=?1 ORDER BY nonce")?;
        let rows = st.query_map(params![id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, Option<i64>>(4)?, r.get::<_, i64>(5)?, r.get::<_, Option<String>>(6)?)))?;
        for row in rows {
            let (n, tx, fee, status, h, att, err) = row?;
            println!(
                "  nonce {n} {tx} {status}{} fee {} ROOT, sent {att}x{}",
                h.map(|h| format!(" at {h}")).unwrap_or_default(),
                fmt_root(db::amt(&fee)),
                err.map(|e| format!(", last error: {e}")).unwrap_or_default()
            );
        }
        let mut st = conn.prepare("SELECT address, kind, amount FROM payout_items WHERE payout_id=?1 ORDER BY CAST(amount AS REAL) DESC")?;
        let rows = st.query_map(params![id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?;
        for row in rows {
            let (a, kind, amt) = row?;
            println!("  {a} {:>22} {kind}", fmt_root(db::amt(&amt)));
        }
        return Ok(());
    }
    println!("{:>5} {:<17} {:<7} {:<8} {:>14} {:>12}  intervals", "ID", "made", "mode", "status", "total", "fees");
    let mut st = conn.prepare("SELECT id, created_at, mode, status, total, fees, intervals FROM payouts ORDER BY id DESC LIMIT ?1")?;
    let rows = st.query_map(params![limit as i64], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?, r.get::<_, String>(6)?)))?;
    for row in rows {
        let (id, t, mode, status, total, fees, ivs) = row?;
        let n = ivs.split(',').filter(|s| !s.is_empty()).count();
        println!("{id:>5} {:<17} {mode:<7} {status:<8} {:>14} {:>12}  {n}", fmt_time(t * 1000).trim_end_matches(" UTC"), fmt_root8(db::amt(&total)), fmt_root8(db::amt(&fees)));
    }
    Ok(())
}

/// How often the terms are re-read and the voter list compared with the relay's.
const SWEEP_EVERY: Duration = Duration::from_secs(600);
const TERMS_EVERY: Duration = Duration::from_secs(600);
const VOTERS_EVERY: Duration = Duration::from_secs(3600);
/// An interval that still needs paying is asked about at most this often.
const RECHECK_SECS: i64 = 300;

/// About what a payout would sweep, for  status --json : after payouts and settled intervals, else
/// every 10 minutes. Only shown, so a failed request waits for the next time.
fn refresh_sweep_now(cfg: &Config, api: &mut Api, conn: &Connection, me: &Me, seen: &mut Option<(String, Instant)>) -> Result<()> {
    let in_flight = db::pending_slots(conn)?.iter().any(|s| s.status == "pending");
    if in_flight {
        conn.execute("DELETE FROM meta WHERE key='sweep_now'", [])?;
    }
    if in_flight || db::get_i64(conn, "last_block_height")?.unwrap_or(0) < db::get_i64(conn, "await_height")?.unwrap_or(0) {
        return Ok(());
    }
    let key: String = conn.query_row(
        "SELECT (SELECT COALESCE(MAX(id),0) FROM payouts) || ' ' || (SELECT COUNT(*) FROM intervals WHERE status IN ('waiting','paying'))",
        [],
        |r| r.get(0),
    )?;
    let key = format!("{key} {} {}", cfg.sweep, cfg.keep_address);
    if !seen.as_ref().is_some_and(|(k, t)| *k == key && t.elapsed() < SWEEP_EVERY) {
        let _ = payout::store_sweep_now(cfg, api, conn, me);
        *seen = Some((key, Instant::now()));
    }
    Ok(())
}

fn cmd_run(cli: &Cli, mut cfg: Config) -> Result<()> {
    let _lock = db::lock(&cfg.data_dir)?;
    let stop = Arc::new(AtomicBool::new(false));
    let hup = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, stop.clone())?;
    signal_hook::flag::register(signal_hook::consts::SIGINT, stop.clone())?;
    signal_hook::flag::register(signal_hook::consts::SIGHUP, hup.clone())?;

    let mut conn = open_db(&cfg)?;
    let me = Me::load(&conn)?;
    let mut api = api_for(&cfg);
    let chain = api.chain()?;
    if chain.chain_id != me.chain_id || chain.genesis != me.genesis {
        bail!(Fatal(format!("{} serves chain {}, this database belongs to chain {}", cfg.api, chain.chain_id, me.chain_id)));
    }
    if cfg.validator != me.name && cfg.validator != me.address {
        bail!(Fatal(format!("the database belongs to validator {}, the config names {}", me.name, cfg.validator)));
    }
    let mut signer = if cfg.payout_enabled { Some(signer_for(&cfg)?) } else { None };
    info!(
        "root-tbw {} started for {} ({}) on {}, {} mode{}",
        env!("CARGO_PKG_VERSION"),
        me.name,
        me.address,
        me.network,
        if cfg.payout_enabled { "live payout" } else { "SHADOW" },
        signer.as_ref().map(|s| format!(", paying from {}", s.address)).unwrap_or_default()
    );
    let mut last_terms: Option<Instant> = None;
    let mut last_voters: Option<Instant> = None;
    let mut warned_payer = String::new();
    // the stored sweep amount: what it was worked out for, and when
    let mut sweep_seen: Option<(String, Instant)> = None;

    'main: while !stop.load(Ordering::Relaxed) {
        if hup.swap(false, Ordering::Relaxed) {
            match Config::load(&config_path(cli)).and_then(|c| {
                if c.api != cfg.api || c.indexer != cfg.indexer || c.validator != cfg.validator || c.data_dir != cfg.data_dir {
                    bail!("network.api, network.indexer, validator.name and storage.data_dir need a restart");
                }
                Ok(c)
            }) {
                Ok(c) => match if c.payout_enabled { signer_for(&c).map(Some) } else { Ok(None) } {
                    Ok(s) => {
                        cfg = c;
                        signer = s;
                        info!("config reloaded ({} mode)", if cfg.payout_enabled { "live" } else { "shadow" });
                    }
                    Err(e) => error!("config NOT reloaded, keeping the old one: {e:#}"),
                },
                Err(e) => error!("config NOT reloaded, keeping the old one: {e:#}"),
            }
        }
        let step = (|| -> Result<()> {
            let mut force = false;
            let cmds: Vec<(i64, String)> = {
                let mut st = conn.prepare("SELECT id, cmd FROM commands WHERE done_at IS NULL ORDER BY id")?;
                let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            for (id, cmd) in cmds {
                let result = if cmd == "settle-now" {
                    force = true;
                    "ok"
                } else {
                    "unknown command"
                };
                conn.execute("UPDATE commands SET done_at=?1, result=?2 WHERE id=?3", params![db::now(), result, id])?;
            }

            if cfg.payout_enabled {
                payout::resolve(&cfg, &mut api, &chain, &mut conn, signer.as_ref())?;
            }

            let r = {
                let mut s = Sync { api: &mut api, conn: &mut conn, me: &me };
                if last_terms.map_or(true, |t| t.elapsed() > TERMS_EVERY) || force {
                    s.terms()?;
                    last_terms = Some(Instant::now());
                }
                let r = s.step(false)?;
                if last_voters.map_or(true, |t| t.elapsed() > VOTERS_EVERY) {
                    let n = s.voter_check()?;
                    if n > 0 {
                        info!("voter check: {n} account(s) stopped voting for {}", me.name);
                    }
                    last_voters = Some(Instant::now());
                }
                r
            };

            // settle
            if db::pending_slots(&conn)?.iter().any(|s| s.status == "pending") {
                return Ok(());
            }
            if (r.height as i64) < db::get_i64(&conn, "await_height")?.unwrap_or(0) {
                return Ok(()); // the indexer has not reached our last payout yet
            }
            if !engine::unsettled(&conn, &me, me.proto(r.ts_ms))? {
                return Ok(());
            }
            // an interval is complete once a block at or after its end is final (no block can be
            // added to it any more) and the indexer has read that far
            let (_, final_ms) = api.finalized()?;
            let now = me.proto(r.ts_ms.min(final_ms));
            let mut cfg_now = cfg.clone();
            if force {
                cfg_now.delay_minutes = 0;
            }
            let due: Vec<_> = engine::refresh_intervals(&cfg_now, &conn, &me, now)?.into_iter().filter(|i| force || db::now() - i.checked_at >= RECHECK_SECS).collect();
            if due.is_empty() {
                return Ok(());
            }
            if let Some(s) = &signer {
                if let Some(bad) = due.iter().find(|i| i.payout != s.address) {
                    if warned_payer != bad.payout {
                        error!("the terms name the payout address {}, but the secret file belongs to {}: nothing can be paid until they match", bad.payout, s.address);
                        warned_payer = bad.payout.clone();
                    }
                    return Ok(());
                }
            }
            let plan = engine::plan(&cfg, &mut api, &conn, &me, &due)?;
            if plan.intervals.is_empty() {
                return Ok(());
            }
            if plan.due.is_empty() && plan.keep.is_empty() {
                for s in &plan.intervals {
                    conn.execute(
                        "UPDATE intervals SET status='short', note=?1 WHERE start_s=?2",
                        params![format!("{} voter(s) owed less than payout.min_amount were not paid", plan.dust.len()), s],
                    )?;
                }
                warn!("{} interval(s) left short: only amounts under payout.min_amount were still due", plan.intervals.len());
                return Ok(());
            }
            match &signer {
                Some(s) => {
                    if let Err(e) = payout::send(&cfg, &mut api, &chain, &mut conn, &me, s, &plan) {
                        error!("payout: {e:#}");
                    }
                }
                None => {
                    let fees = api.fees()?;
                    let payer = plan.intervals.first().and_then(|s| db::interval(&conn, *s).ok().flatten()).map(|i| i.payout).unwrap_or_else(|| me.address.clone());
                    payout::record_shadow(&cfg, &chain, &fees, &mut conn, &me, &payer, &plan)?;
                }
            }
            Ok(())
        })();
        if let Err(e) = step {
            error!("{e:#}");
        } else if let Err(e) = refresh_sweep_now(&cfg, &mut api, &conn, &me, &mut sweep_seen) {
            error!("{e:#}");
        }
        for _ in 0..cfg.poll_seconds {
            if stop.load(Ordering::Relaxed) || hup.load(Ordering::Relaxed) {
                continue 'main;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    info!("stopped cleanly");
    Ok(())
}
