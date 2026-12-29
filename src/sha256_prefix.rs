//! One 40-byte PoW message occupies one SHA-256 block. Only the first
//! eight rounds can be evaluated from the job's preHash alone.
use mfc_pool_protocol::pow::Hash;

const INITIAL: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

#[rustfmt::skip]
const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

pub(crate) fn message_words(hash: &Hash) -> [u32; 8] {
    let (chunks, _) = hash.as_chunks::<4>();
    core::array::from_fn(|i| u32::from_be_bytes(chunks[i]))
}

pub(crate) fn prefix_state(prefix: [u32; 8]) -> [u32; 8] {
    let mut state = INITIAL;
    for (word, k) in prefix.into_iter().zip(K) {
        round(&mut state, word, k);
    }
    state
}

#[inline(always)]
fn round(state: &mut [u32; 8], word: u32, k: u32) {
    let [a, b, c, d, e, f, g, h] = *state;
    let sum_e = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
    let choose = (e & f) ^ (!e & g);
    let t1 = h
        .wrapping_add(sum_e)
        .wrapping_add(choose)
        .wrapping_add(k)
        .wrapping_add(word);
    let sum_a = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
    let majority = (a & b) ^ (a & c) ^ (b & c);
    let t2 = sum_a.wrapping_add(majority);
    *state = [t1.wrapping_add(t2), a, b, c, d.wrapping_add(t1), e, f, g];
}

// Only the explicitly selected experimental CPU build uses this path.
// The protocol and all independent validation keep using sha2.
#[cfg(any(test, feature = "experimental-cpu-prefix8"))]
pub(crate) fn prepare(pre_hash: &Hash) -> impl Fn(u64) -> Hash + Copy + use<> {
    let prefix = message_words(pre_hash);
    let initial = prefix_state(prefix);
    move |nonce| {
        let mut w = [0u32; 16];
        w[..8].copy_from_slice(&prefix);
        w[8] = (nonce as u32).swap_bytes();
        w[9] = ((nonce >> 32) as u32).swap_bytes();
        w[10] = 0x8000_0000;
        w[15] = 40 * 8;
        let mut state = initial;
        for i in 8..16 {
            round(&mut state, w[i], K[i]);
        }

        // Keep the schedule in a 16-word ring. Static indices let the compiler
        // keep message words in registers without indexing a 64-word array.
        macro_rules! expand_rounds {
            ($base:literal, $($i:literal),*) => {$({
                let x = w[($i + 1) % 16];
                let y = w[($i + 14) % 16];
                let s0 = x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3);
                let s1 = y.rotate_right(17) ^ y.rotate_right(19) ^ (y >> 10);
                w[$i] = w[$i].wrapping_add(s0).wrapping_add(w[($i + 9) % 16]).wrapping_add(s1);
                round(&mut state, w[$i], K[$base + $i]);
            })*};
        }
        expand_rounds!(16, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
        expand_rounds!(32, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
        expand_rounds!(48, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);

        let mut result = [0; 32];
        for (bytes, (value, iv)) in result
            .chunks_exact_mut(4)
            .zip(state.into_iter().zip(INITIAL))
        {
            bytes.copy_from_slice(&value.wrapping_add(iv).to_be_bytes());
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mfc_pool_protocol::pow::hash_nonce;

    #[test]
    fn prepared_hash_matches_all_bytes_of_the_protocol_digest() {
        let original = core::array::from_fn(|i| i as u8);
        let mut prefixes = vec![original, [0; 32], [255; 32]];
        for index in 0..32 {
            let mut changed = original;
            changed[index] ^= 0xff;
            prefixes.push(changed);
        }
        for prefix in prefixes {
            let prepared = prepare(&prefix);
            for nonce in [
                0,
                1,
                u32::MAX as u64,
                1_u64 << 32,
                0x0102_0304_0506_0708,
                u64::MAX - 1,
                u64::MAX,
            ]
            .into_iter()
            .chain((0..512_u64).map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15)))
            {
                assert_eq!(
                    prepared(nonce),
                    hash_nonce(&prefix, nonce),
                    "{prefix:?}, {nonce}"
                );
            }
        }
    }
}
