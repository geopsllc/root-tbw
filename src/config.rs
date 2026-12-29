//! Configuration file (TOML). Every rule is checked at load time. Amounts are parsed exactly (no
//! floats) into base units of ROOT (10^-18).
//!
//! The share, the interval and the payout address are NOT settings: they are the validator's
//! on-chain terms (SHARE_DECLARE), which the network measures the payments against.

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub const BPS: u64 = 10_000;
pub const ROOT: u128 = 1_000_000_000_000_000_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    network: RawNetwork,
    validator: RawValidator,
    #[serde(default)]
    payout: RawPayout,
    #[serde(default)]
    storage: RawStorage,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNetwork {
    api: String,
    #[serde(default)]
    indexer: Option<String>,
    #[serde(default = "default_rate")]
    requests_per_minute: u32,
    #[serde(default = "default_confirmations")]
    confirmations: u64,
    #[serde(default = "default_poll")]
    poll_seconds: u64,
}
fn default_rate() -> u32 {
    240
}
fn default_confirmations() -> u64 {
    3
}
fn default_poll() -> u64 {
    30
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawValidator {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPayout {
    #[serde(default = "yes")]
    enabled: bool,
    #[serde(default)]
    memo: String,
    #[serde(default)]
    keep_address: Option<String>,
    #[serde(default = "yes")]
    sweep: bool,
    #[serde(default)]
    min_amount: Option<toml::Value>,
    #[serde(default)]
    max_fee: Option<toml::Value>,
    #[serde(default = "default_delay")]
    delay_minutes: u64,
    #[serde(default)]
    secret_file: Option<String>,
}
fn yes() -> bool {
    true
}
fn default_delay() -> u64 {
    0
}
impl Default for RawPayout {
    fn default() -> Self {
        RawPayout { enabled: true, memo: String::new(), keep_address: None, sweep: true, min_amount: None, max_fee: None, delay_minutes: default_delay(), secret_file: None }
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawStorage {
    #[serde(default)]
    data_dir: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub path: PathBuf,
    pub api: String,
    pub indexer: String,
    pub requests_per_minute: u32,
    pub confirmations: u64,
    pub poll_seconds: u64,

    pub validator: String,

    pub payout_enabled: bool,
    pub memo: String,
    /// where the keep (pool minus what the voters are owed, minus fees) is sent; empty: it stays
    pub keep_address: String,
    /// with a keep_address: send everything the validator account holds beyond what its voters
    /// are still owed (and the fees) to keep_address, not just each interval's keep
    pub sweep: bool,
    /// base units; voters owed less are not paid (the network shows them as a shortfall)
    pub min_amount: u128,
    /// base units: the highest fee one transaction may cost
    pub max_fee: u128,
    /// wait this long after an interval ends before settling it
    pub delay_minutes: u64,
    pub secret_file: PathBuf,

    pub data_dir: PathBuf,
}

/// Parse a decimal ROOT amount ("10", "0.5", 12.25) into base units, exactly.
pub fn parse_root(v: &toml::Value) -> Result<u128> {
    let s = match v {
        toml::Value::String(s) => s.trim().to_string(),
        toml::Value::Integer(i) if *i >= 0 => i.to_string(),
        toml::Value::Float(f) if *f >= 0.0 && f.is_finite() => format!("{f}"),
        _ => bail!("not a non-negative ROOT amount: {v}"),
    };
    parse_decimal(&s, 18).with_context(|| format!("bad ROOT amount {s:?}"))
}

pub fn parse_decimal(s: &str, decimals: u32) -> Result<u128> {
    let (int, frac) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => (s, ""),
    };
    if int.is_empty() && frac.is_empty() || !int.chars().all(|c| c.is_ascii_digit()) || !frac.chars().all(|c| c.is_ascii_digit()) {
        bail!("not a number");
    }
    let frac = frac.trim_end_matches('0');
    if frac.len() as u32 > decimals {
        bail!("too many decimals");
    }
    let scale = 10u128.pow(decimals);
    let i: u128 = if int.is_empty() { 0 } else { int.parse()? };
    let f: u128 = if frac.is_empty() { 0 } else { format!("{frac:0<width$}", width = decimals as usize).parse()? };
    i.checked_mul(scale).and_then(|x| x.checked_add(f)).ok_or_else(|| anyhow!("number too large"))
}

/// Base units as ROOT, every digit (no rounding): "1.62", "0.000000000000000001".
pub fn fmt_root(units: u128) -> String {
    let s = format!("{}.{:018}", units / ROOT, units % ROOT);
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Base units as ROOT with at most 8 decimals, rounded down, for tables.
pub fn fmt_root8(units: u128) -> String {
    fmt_root(units - units % 10_000_000_000)
}

pub fn fmt_pct(bps: u64) -> String {
    if bps % 100 == 0 {
        format!("{}%", bps / 100)
    } else {
        format!("{}.{:02}%", bps / 100, bps % 100).replace("0%", "%")
    }
}

pub fn default_config_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".root-tbw").join("config.toml")
}

fn check_address(a: &str, what: &str) -> Result<String> {
    crate::ice::normalize(a).ok_or_else(|| anyhow!("{what}: {:?} is not a valid tice1 address", a.trim()))
}

fn check_url(u: &str, what: &str) -> Result<String> {
    let u = u.trim().trim_end_matches('/').to_string();
    if !(u.starts_with("http://") || u.starts_with("https://")) {
        bail!("{what} must start with http:// or https://");
    }
    Ok(u)
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path).with_context(|| format!("cannot read config {}", path.display()))?;
        Self::parse(&text, path)
    }

    pub fn parse(text: &str, path: &Path) -> Result<Config> {
        let raw: Raw = toml::from_str(text).context("config file")?;
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
        let resolve = |p: &str| -> PathBuf {
            let p = PathBuf::from(p);
            if p.is_absolute() {
                p
            } else {
                dir.join(p)
            }
        };

        let api = check_url(&raw.network.api, "network.api")?;
        let indexer = match &raw.network.indexer {
            Some(u) => check_url(u, "network.indexer")?,
            None => crate::api::default_indexer(&api).ok_or_else(|| anyhow!("set network.indexer: it cannot be derived from network.api"))?,
        };
        if raw.network.confirmations == 0 || raw.network.confirmations > 1000 {
            bail!("network.confirmations must be between 1 and 1000");
        }
        if raw.network.poll_seconds < 8 {
            bail!("network.poll_seconds must be at least 8 (one block)");
        }
        let name = raw.validator.name.trim().to_string();
        if name.is_empty() {
            bail!("validator.name is empty");
        }
        if !name.starts_with("tice1") && !(name.len() <= 20 && name.bytes().all(|c| c.is_ascii_lowercase())) {
            bail!("validator.name: a validator name is 1 to 20 letters a to z (or give its tice1 address)");
        }

        let p = raw.payout;
        if p.memo.trim().len() > crate::ice::MAX_MEMO {
            bail!("payout.memo is limited to {} bytes", crate::ice::MAX_MEMO);
        }
        if crate::ice::looks_like_phrase(&p.memo) {
            bail!("a payout memo looks like a recovery phrase; memos are public");
        }
        let keep_address = match &p.keep_address {
            Some(a) if !a.trim().is_empty() => check_address(a, "payout.keep_address")?,
            _ => String::new(),
        };
        let min_amount = match &p.min_amount {
            Some(v) => parse_root(v).context("payout.min_amount")?,
            None => 0,
        };
        let max_fee = match &p.max_fee {
            Some(v) => parse_root(v).context("payout.max_fee")?,
            None => ROOT,
        };
        if max_fee == 0 {
            bail!("payout.max_fee must be above zero");
        }
        if p.delay_minutes > 12 * 60 {
            bail!("payout.delay_minutes is at most 720 (the payments must land inside the receipt window)");
        }

        Ok(Config {
            path: path.to_path_buf(),
            api,
            indexer,
            requests_per_minute: raw.network.requests_per_minute,
            confirmations: raw.network.confirmations,
            poll_seconds: raw.network.poll_seconds,
            validator: name,
            payout_enabled: p.enabled,
            memo: p.memo.trim().to_string(),
            keep_address,
            sweep: p.sweep,
            min_amount,
            max_fee,
            delay_minutes: p.delay_minutes,
            secret_file: resolve(p.secret_file.as_deref().unwrap_or("secret.toml")),
            data_dir: resolve(raw.storage.data_dir.as_deref().unwrap_or(".")),
        })
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("root-tbw.db")
    }
}

/// Secret file: `phrase = "..."`, the recovery phrase of the payout address (the address the
/// validator's terms name; usually the validator account itself).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Secret {
    pub phrase: String,
}

impl Drop for Secret {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.phrase.zeroize();
    }
}

/// Load the recovery phrase. A systemd credential named `secret` wins
/// (LoadCredential= / LoadCredentialEncrypted=); otherwise the secret file, which must not be
/// readable by group or others.
pub fn load_secret(cfg: &Config) -> Result<Secret> {
    let path = match std::env::var_os("CREDENTIALS_DIRECTORY") {
        Some(d) if Path::new(&d).join("secret").exists() => PathBuf::from(d).join("secret"),
        _ => {
            use std::os::unix::fs::MetadataExt;
            let p = cfg.secret_file.clone();
            let md = std::fs::metadata(&p).with_context(|| format!("cannot read secret file {}", p.display()))?;
            if md.mode() & 0o077 != 0 {
                bail!("secret file {} is readable by other users: run  chmod 600 {}", p.display(), p.display());
            }
            if md.uid() != unsafe { libc::geteuid() } {
                bail!("secret file {} is not owned by the user running root-tbw", p.display());
            }
            p
        }
    };
    let text = zeroize::Zeroizing::new(std::fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?);
    let s: Secret = toml::from_str(&text).map_err(|_| anyhow!("secret file {} must hold  phrase = \"...\"  (the payout address's 24 words)", path.display()))?;
    if s.phrase.trim().is_empty() {
        bail!("secret file {}: phrase is empty", path.display());
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
[network]
api = "https://api-testnet.iceroot.com/api"
[validator]
name = "myvalidator"
[payout]
memo = "myvalidator - reward sharing"
"#;

    fn parse(s: &str) -> Result<Config> {
        Config::parse(s, Path::new("/tmp/x/config.toml"))
    }

    #[test]
    fn amounts_and_percent() {
        assert_eq!(parse_root(&toml::Value::String("10".into())).unwrap(), 10 * ROOT);
        assert_eq!(parse_root(&toml::Value::String("0.000000000000000001".into())).unwrap(), 1);
        assert_eq!(parse_root(&toml::Value::Float(0.1)).unwrap(), ROOT / 10);
        assert!(parse_root(&toml::Value::String("0.0000000000000000001".into())).is_err());
        assert!(parse_root(&toml::Value::Integer(-1)).is_err());
        assert_eq!(fmt_root(1_620_000_000_000_000_000), "1.62");
        assert_eq!(fmt_root(1), "0.000000000000000001");
        assert_eq!(fmt_root(0), "0");
        assert_eq!(fmt_root8(1_234_567_891_234_567_891), "1.23456789");
        assert_eq!(fmt_pct(9000), "90%");
        assert_eq!(fmt_pct(8550), "85.5%");
    }

    #[test]
    fn base_config() {
        let c = parse(BASE).unwrap();
        assert_eq!(c.indexer, "https://api-testnet.iceroot.com/indexer/api");
        assert_eq!(c.secret_file, PathBuf::from("/tmp/x/secret.toml"));
        assert_eq!(c.max_fee, ROOT);
        assert_eq!(c.requests_per_minute, 240);
        assert!(c.payout_enabled);
    }

    #[test]
    fn example_config_parses() {
        let c = parse(include_str!("../config.example.toml")).unwrap();
        assert_eq!(c.validator, "myvalidator");
        assert_eq!(c.indexer, "https://api-testnet.iceroot.com/indexer/api");
        assert!(c.keep_address.is_empty());
        assert!(c.sweep);
        assert!(!parse(&BASE.replace("[payout]", "[payout]\nsweep = false")).unwrap().sweep);
    }

    #[test]
    fn rejects_bad_settings() {
        assert!(parse(&BASE.replace("[payout]", "[payout]\nbogus = 1")).is_err());
        assert!(parse(&BASE.replace("[payout]", "[payout]\nkeep_address = \"0x7783464d965A1E6a13B19b8222C56C53d32414ad\"")).is_err());
        assert!(parse(&BASE.replace("name = \"myvalidator\"", "name = \"MyValidator1\"")).is_err());
        assert!(parse(&BASE.replace("https://api-testnet.iceroot.com/api", "http://example.org/api")).is_err());
        assert!(parse(&BASE.replace("\"https://api-testnet.iceroot.com/api\"", "\"http://example.org/api\"\nindexer = \"http://example.org/indexer\"")).is_ok());
        assert!(parse(&BASE.replace("[payout]", "[payout]\ndelay_minutes = 9999")).is_err());
        // a share is not a setting: the terms are on-chain
        assert!(parse(&format!("{BASE}\n[share]\npercent = 90\n")).is_err());
    }
}
