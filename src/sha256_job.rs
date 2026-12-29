use anyhow::{Result, ensure};
use mfc_pool_protocol::pow::{Hash, hash_nonce};

// All three GPU kernels read the same 24 words: preHash, target, then a..h.
pub(super) const WORD_COUNT: usize = 24;

pub(super) fn words(pre_hash: &Hash, target: &Hash) -> [u32; WORD_COUNT] {
    let prefix = message_words(pre_hash);
    let mut job = [0; WORD_COUNT];
    job[..8].copy_from_slice(&prefix);
    job[8..16].copy_from_slice(&message_words(target));
    job[16..].copy_from_slice(&prefix_state(prefix));
    job
}

fn message_words(hash: &Hash) -> [u32; 8] {
    let (chunks, _) = hash.as_chunks::<4>();
    core::array::from_fn(|i| u32::from_be_bytes(chunks[i]))
}

// The nonce first appears in W[8]. Resume this same SHA-256 block on the GPU
// before adding the initial hash values, which happens only after round 64.
fn prefix_state(prefix: [u32; 8]) -> [u32; 8] {
    const K: [u32; 8] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    for (word, k) in prefix.into_iter().zip(K) {
        let [a, b, c, d, e, f, g, h] = state;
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
        state = [t1.wrapping_add(t2), a, b, c, d.wrapping_add(t1), e, f, g];
    }
    state
}

// Exercise the same prefix changes and boundary cases through each real driver.
pub(super) fn self_test(
    mut run: impl FnMut(&Hash, &Hash, u64, usize) -> Result<Vec<u32>>,
) -> Result<usize> {
    let prefix = core::array::from_fn(|i| (i as u8).wrapping_mul(29));
    let mut sparse = [u8::MAX; 32];
    sparse[0] = 0;
    let boundary = 0x0102_0304_0506_0708;
    let tail = u64::MAX - 514;
    let cases = [
        (prefix, 0, crate::tuning::MIN_BATCH, sparse),
        ([0; 32], u64::from(u32::MAX) - 511, 1_031, sparse),
        ([255; 32], u64::MAX - 129, 130, [255; 32]),
        (prefix, boundary, 1, hash_nonce(&prefix, boundary)),
        (prefix, tail, 515, [0; 32]),
        (prefix, tail, 515, hash_nonce(&prefix, u64::MAX)),
        (prefix, tail, 515, [255; 32]),
    ];
    let mut hashes = 0;
    for (pre_hash, first, count, target) in cases {
        let mut found = run(&pre_hash, &target, first, count)?;
        found.sort_unstable();
        let expected: Vec<_> = (0..count as u32)
            .filter(|&offset| hash_nonce(&pre_hash, first + u64::from(offset)) <= target)
            .collect();
        ensure!(
            found == expected,
            "GPU SHA-256 did not match CPU results at nonce {first}"
        );
        hashes += count;
    }
    Ok(hashes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_test_rejects_a_stale_prefix_even_when_the_target_is_unchanged() {
        let mut first_job = None;
        let mut calls = 0;
        let result = self_test(|prefix, target, first, count| {
            calls += 1;
            let stale = first_job.get_or_insert(*prefix);
            Ok((0..count as u32)
                .filter(|&offset| hash_nonce(stale, first + u64::from(offset)) <= *target)
                .collect())
        });
        assert!(result.is_err());
        assert_eq!(calls, 2);
    }

    #[test]
    fn job_contains_the_original_prefix_target_and_round_eight_state() {
        let prefix = core::array::from_fn(|i| i as u8);
        let target = core::array::from_fn(|i| 255 - i as u8);
        let job = words(&prefix, &target);
        assert_eq!(
            job[..8]
                .iter()
                .flat_map(|w| w.to_be_bytes())
                .collect::<Vec<_>>(),
            prefix
        );
        assert_eq!(
            job[8..16]
                .iter()
                .flat_map(|w| w.to_be_bytes())
                .collect::<Vec<_>>(),
            target
        );
        assert_eq!(
            job[16..],
            [
                0xa7f846b4, 0x539008e4, 0x2bf3d41b, 0x897ab76f, 0x2fa8f3b6, 0x586af4bf, 0x44d028a2,
                0xab9771bc,
            ]
        );
        assert_eq!(job[16..], words(&prefix, &[0; 32])[16..]);
    }
}
