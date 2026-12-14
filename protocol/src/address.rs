use bech32::{Bech32m, primitives::decode::CheckedHrpstring};

use crate::pow::decode_hash;

pub type AccountId = [u8; 32];

/// Decode a canonical MFChain mainnet or testnet address, or a hex AccountId.
pub fn decode_account(address: &str) -> Option<AccountId> {
    if address.starts_with("0x") {
        return decode_hash(address).ok();
    }
    if !matches!(address.len(), 64 | 65) {
        return None;
    }

    let account = CheckedHrpstring::new::<Bech32m>(address).ok()?;
    let hrp = account.hrp();
    if !matches!(hrp.as_str(), "mfcx" | "tmfcx") {
        return None;
    }
    let bytes: [u8; 33] = account.byte_iter().collect::<Vec<_>>().try_into().ok()?;
    // Re-encoding checks canonical case and zero padding in addition to the checksum.
    if bytes[0] != 0 || bech32::encode::<Bech32m>(hrp, &bytes).ok()?.as_str() != address {
        return None;
    }
    bytes[1..].try_into().ok()
}
