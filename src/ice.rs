//! IceRoot keys and transactions, through the official SDK (iceroot-network/sdk-rust): ML-DSA-65
//! account keys from a 24-word recovery phrase (m/44'/1'/0'/0'/0' on testnet and devnets),
//! Bech32m `tice1…` addresses, transaction bytes, fee floors and signatures bound to the chain id
//! and genesis hash. The phrase is parsed into a key once and never written anywhere.
//! (Same calls as IceRoot Wallet's iceroot.rs, where they are tested against the live devnet.)

use anyhow::{anyhow, bail, Result};
use iceroot_sdk_core::amount::Amount;
use iceroot_sdk_core::profile::{Hrp, IdDevnetOptions, Profile};
use iceroot_sdk_core::{AccountOptions, Mnemonic};
use iceroot_sdk_id::wire::OperationKind;
use iceroot_sdk_id::{FeeSchedule, IdAccount, IdAddress, IdBuilder, IdChain, MlDsaKey};
use std::collections::BTreeMap;

/// The public testnet's identity (heartwood v0.1.0-testnet.1): a node of another chain is refused.
pub const TESTNET_CHAIN_ID: u64 = 17668;
pub const TESTNET_GENESIS: &str = "355df584875be7a1f2d5c581afc3e6cb161e70fc9ea114922336139c16a9f454";
/// The most outputs of one transfer (operations.md).
pub const MAX_OUTPUTS: usize = 256;
/// The longest memo, bytes.
pub const MAX_MEMO: usize = 255;

/// The network a node serves, from /network/configuration.
#[derive(Clone, Debug)]
pub struct Chain {
    /// "testnet" or "devnet": the network_identifier.network of every request
    pub network: String,
    pub chain_id: u64,
    pub genesis: String,
    /// "2026-12-11T18:00:00Z"
    pub epoch: String,
    /// the epoch as Unix seconds: protocol time 0
    pub epoch_unix: i64,
}

impl Chain {
    pub fn check(&self) -> Result<()> {
        if self.network == "testnet" && (self.chain_id != TESTNET_CHAIN_ID || !self.genesis.eq_ignore_ascii_case(TESTNET_GENESIS)) {
            bail!("the node says it is on the IceRoot testnet, but its chain id {} or genesis hash is not the testnet's", self.chain_id);
        }
        if self.network != "testnet" && self.network != "devnet" {
            bail!("network {:?} is not supported yet (testnet and devnet only)", self.network);
        }
        Ok(())
    }

    fn load(&self) -> Result<IdChain> {
        self.check()?;
        let ports = |base: u64| serde_json::json!({ "p2p": base, "api": base + 1, "indexer": base + 2 });
        let network = serde_json::json!({
            "name": self.network,
            "chainId": self.chain_id,
            "hrp": "tice",
            "genesisHash": self.genesis.to_ascii_lowercase(),
            "epoch": self.epoch,
            "token": { "symbol": "ROOT", "decimals": 18 },
            "slip44": 1,
            "ports": ports(self.chain_id),
        });
        IdChain::load(&profile()?, &network.to_string()).map_err(|e| anyhow!("{e}"))
    }
}

/// The fee parameters in force, from /network/fees.
#[derive(Clone, Debug)]
pub struct Fees {
    pub min_fee: u128,
    pub witness_allowance: u64,
    pub add_on_bytes: BTreeMap<String, u64>,
}

impl Fees {
    fn schedule(&self) -> Result<FeeSchedule> {
        let mut s = FeeSchedule::new(self.min_fee, self.witness_allowance).map_err(|e| anyhow!("{e}"))?;
        for (name, kind) in [("TRANSFER", OperationKind::Transfer), ("SHARE_DECLARE", OperationKind::ShareDeclare)] {
            if let Some(b) = self.add_on_bytes.get(name) {
                s = s.with_addon_bytes(kind, *b).map_err(|e| anyhow!("{e}"))?;
            }
        }
        Ok(s)
    }
}

/// The SDK profile of IceRoot's test networks (testnet and devnets share coin type 1 and `tice`).
fn profile() -> Result<Profile> {
    Profile::id_devnet(IdDevnetOptions::default()).map_err(|e| anyhow!("{e}"))
}

/// The canonical (lower case) form of a `tice1…` address, or None when it is not one.
pub fn normalize(address: &str) -> Option<String> {
    IdAddress::parse(address.trim(), Hrp::Tice).ok().map(|a| a.to_text(Hrp::Tice))
}

fn parse_address(a: &str) -> Result<IdAddress> {
    IdAddress::parse(a.trim(), Hrp::Tice).map_err(|_| anyhow!("{a:?} is not a tice1 address"))
}

/// A BIP39 phrase of any standard length, so one never ends up in a public memo.
pub fn looks_like_phrase(text: &str) -> bool {
    let words = zeroize::Zeroizing::new(text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase());
    matches!(words.split(' ').count(), 12 | 15 | 18 | 21 | 24) && bip39::Mnemonic::parse_in_normalized(bip39::Language::English, &words).is_ok()
}

/// The account key of the payout address. Holds the ML-DSA-65 key only, not the phrase.
pub struct Signer {
    key: IdAccount,
    pub address: String,
}

impl Signer {
    pub fn from_phrase(phrase: &str) -> Result<Signer> {
        let words = zeroize::Zeroizing::new(phrase.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase());
        let n = words.split(' ').count();
        if n < 18 {
            bail!("an IceRoot recovery phrase has 24 words (18 or 21 also work); this one has {n}");
        }
        let m = Mnemonic::parse(&words).map_err(|_| anyhow!("the recovery phrase in the secret file is not valid (check the words and their order)"))?;
        let key = IdAccount::from_phrase(&profile()?, &m, &AccountOptions { account: 0, index: 0, passphrase: "" }).map_err(|e| anyhow!("{e}"))?;
        let address = key.address_text(Hrp::Tice);
        Ok(Signer { key, address })
    }

    fn key(&self) -> &MlDsaKey {
        self.key.key()
    }
}

/// A signed transaction, ready for /transaction/submit.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct Signed {
    pub id: String,
    pub hex: String,
    /// base units of ROOT
    pub fee: u128,
    pub size: usize,
}

fn builder(chain: &Chain, fees: &Fees, sender: &str, nonce: u64, memo: &str) -> Result<IdBuilder> {
    if nonce == 0 {
        bail!("nonce 0 is never valid (the first transaction of an account has nonce 1)");
    }
    let memo = memo.trim();
    if memo.len() > MAX_MEMO {
        bail!("the memo is longer than {MAX_MEMO} bytes");
    }
    if looks_like_phrase(memo) {
        bail!("the memo looks like a recovery phrase; memos are public, so nothing was signed");
    }
    let mut b = IdBuilder::new(&chain.load()?, fees.schedule()?, parse_address(sender)?, nonce).map_err(|e| anyhow!("{e}"))?;
    if !memo.is_empty() {
        b = b.with_memo(memo).map_err(|e| anyhow!("{e}"))?;
    }
    Ok(b)
}

fn outputs(outs: &[(String, u128)]) -> Result<Vec<(IdAddress, Amount)>> {
    if outs.is_empty() || outs.len() > MAX_OUTPUTS {
        bail!("a transfer has 1 to {MAX_OUTPUTS} outputs, not {}", outs.len());
    }
    outs.iter()
        .map(|(to, amount)| {
            if *amount == 0 {
                bail!("an output of 0 to {to}");
            }
            Ok((parse_address(to)?, Amount::from_base_units(*amount)))
        })
        .collect()
}

/// The fee floor and size of a ROOT transfer, before it is signed (the fee depends on the size,
/// which the SDK plans for, witness included).
pub fn transfer_fee(chain: &Chain, fees: &Fees, sender: &str, nonce: u64, memo: &str, outs: &[(String, u128)]) -> Result<(u128, usize)> {
    let d = builder(chain, fees, sender, nonce, memo)?.transfer(&outputs(outs)?).map_err(|e| anyhow!("{e}"))?;
    Ok((d.fee().base_units(), d.length()))
}

/// A signed ROOT transfer with 1 to 256 outputs and one memo, at the fee floor.
pub fn transfer(chain: &Chain, fees: &Fees, signer: &Signer, nonce: u64, memo: &str, outs: &[(String, u128)]) -> Result<Signed> {
    let d = builder(chain, fees, &signer.address, nonce, memo)?.transfer(&outputs(outs)?).map_err(|e| anyhow!("{e}"))?;
    let tx = d.sign(&[(0, signer.key())]).map_err(|e| anyhow!("{e}"))?;
    Ok(Signed { id: tx.id_hex(), hex: tx.to_hex(), fee: tx.fee().base_units(), size: tx.len() })
}

#[cfg(test)]
mod tests {
    use super::*;

    // the SDK's own test phrase (abandon x23 + art): a public, empty account
    const PHRASE: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art";

    pub fn devnet() -> Chain {
        Chain {
            network: "devnet".into(),
            chain_id: 27668,
            genesis: "780acbf08d64b213334714e2b226b3a1f20505cdd17dc8a277714705bb28ab9e".into(),
            epoch: "2026-12-01T01:18:05Z".into(),
            epoch_unix: 1796087885,
        }
    }

    pub fn fees() -> Fees {
        let add_on_bytes = [("TRANSFER", 85u64), ("SHARE_DECLARE", 800_000)].into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        Fees { min_fee: 31_250_000_000_000, witness_allowance: 3000, add_on_bytes }
    }

    #[test]
    fn addresses_and_phrases() {
        let s = Signer::from_phrase(PHRASE).unwrap();
        assert!(s.address.starts_with("tice1") && s.address.len() == 63, "{}", s.address);
        assert_eq!(normalize(&s.address.to_uppercase()).as_deref(), Some(s.address.as_str()));
        assert!(normalize("tice1notanaddress").is_none());
        assert!(Signer::from_phrase("abandon abandon art").is_err());
        assert!(looks_like_phrase(PHRASE));
        assert!(!looks_like_phrase("myvalidator - reward sharing"));
    }

    #[test]
    fn transfers_grow_with_outputs_and_memo() {
        let s = Signer::from_phrase(PHRASE).unwrap();
        let to = |i: u8| {
            // distinct valid addresses: the signer's own with different tags is not possible, so
            // use a fixed set derived from other accounts of the same phrase
            let k = IdAccount::from_phrase(&profile().unwrap(), &Mnemonic::parse(PHRASE).unwrap(), &AccountOptions { account: 0, index: u32::from(i) + 1, passphrase: "" }).unwrap();
            k.address_text(Hrp::Tice)
        };
        let one = vec![(to(0), 1_000_000_000_000_000_000u128)];
        let (f1, n1) = transfer_fee(&devnet(), &fees(), &s.address, 2, "", &one).unwrap();
        let three: Vec<_> = (0..3).map(|i| (to(i), 5u128)).collect();
        let (f3, n3) = transfer_fee(&devnet(), &fees(), &s.address, 2, "", &three).unwrap();
        assert!(n3 > n1 && f3 > f1, "{n1} {n3}");
        let three_big: Vec<_> = (0..3).map(|i| (to(i), 1_000_000_000_000_000_000u128)).collect();
        let (fb, nb) = transfer_fee(&devnet(), &fees(), &s.address, 2, "", &three_big).unwrap();
        // amounts are fixed width: the size and fee do not depend on them
        assert_eq!((nb, fb), (n3, f3));
        // each extra output adds the same bytes and the same fee
        let five: Vec<_> = (0..5).map(|i| (to(i), 5u128)).collect();
        let (f5, n5) = transfer_fee(&devnet(), &fees(), &s.address, 2, "", &five).unwrap();
        assert_eq!((n5 - n3, f5 - f3), (n3 - n1, f3 - f1));
        let (fm, nm) = transfer_fee(&devnet(), &fees(), &s.address, 2, "pool payout", &one).unwrap();
        assert_eq!(nm - n1, "pool payout".len());
        assert!(fm > f1);
        // signing gives the planned size and fee
        let t = transfer(&devnet(), &fees(), &s, 2, "pool payout", &one).unwrap();
        assert_eq!((t.fee, t.size), (fm, nm));
        assert_eq!(t.hex.len(), 2 * t.size);
        assert!(transfer(&devnet(), &fees(), &s, 2, PHRASE, &one).is_err());
        assert!(transfer(&devnet(), &fees(), &s, 2, "", &[(to(0), 0)]).is_err());
        assert!(transfer(&devnet(), &fees(), &s, 0, "", &one).is_err());
    }

    #[test]
    fn testnet_is_pinned() {
        let mut c = devnet();
        c.network = "testnet".into();
        assert!(c.check().is_err());
        c.chain_id = TESTNET_CHAIN_ID;
        c.genesis = TESTNET_GENESIS.into();
        assert!(c.check().is_ok());
        c.network = "mainnet".into();
        assert!(c.check().is_err());
    }
}
