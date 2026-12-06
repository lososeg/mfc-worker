use sha2::{Digest, Sha256};

pub type Hash = [u8; 32];

pub fn decode_hash(value: &str) -> Result<Hash, hex::FromHexError> {
    let value = value.strip_prefix("0x").ok_or(hex::FromHexError::InvalidStringLength)?;
    let mut bytes = [0; 32];
    hex::decode_to_slice(value, &mut bytes)?;
    Ok(bytes)
}

pub fn encode_hash(hash: &Hash) -> String {
    format!("0x{}", hex::encode(hash))
}

pub fn hash_nonce(pre_hash: &Hash, nonce: u64) -> Hash {
    let mut input = [0; 40];
    input[..32].copy_from_slice(pre_hash);
    input[32..].copy_from_slice(&nonce.to_le_bytes());
    Sha256::digest(input).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_the_pre_hash_and_little_endian_nonce_once() {
        let pre_hash = core::array::from_fn(|index| index as u8);
        assert_eq!(
            encode_hash(&hash_nonce(&pre_hash, 0x0102_0304_0506_0708)),
            "0x274f6dfc0ba0483101627cb1d7ce93fe22fc86e1df03e3c403a82b2ad308fbda",
        );
    }
}
