use mfc_pool_protocol::pow::Hash;

// OpenCL reads eight big-endian message words, eight target words, then a..h.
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

#[cfg(test)]
mod tests {
    use super::*;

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
