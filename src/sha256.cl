__constant uint K[64] = {
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2
};

inline uint rotr(uint value, uint bits) {
    return rotate(value, 32u - bits);
}

inline uint reverse_bytes(uint value) {
    return (value >> 24) | ((value >> 8) & 0xff00u) |
           ((value & 0xff00u) << 8) | (value << 24);
}

inline uint word_meets_target(uint hash, uint target, uint lower_words_meet_target) {
    return (hash < target) | ((hash == target) & lower_words_meet_target);
}

inline uint meets_target(uint a, uint b, uint c, uint d, uint e, uint f, uint g, uint h,
                         __constant const uint *target) {
    // A more significant word overrides the result for all lower words unless
    // it matches. Keep this branch-free before the final decision to emit a nonce.
    uint meets = h <= target[7];
    meets = word_meets_target(g, target[6], meets);
    meets = word_meets_target(f, target[5], meets);
    meets = word_meets_target(e, target[4], meets);
    meets = word_meets_target(d, target[3], meets);
    meets = word_meets_target(c, target[2], meets);
    meets = word_meets_target(b, target[1], meets);
    return word_meets_target(a, target[0], meets);
}

inline uint schedule_word(uint x, uint y, uint oldest, uint previous) {
    const uint s0 = rotr(x, 7) ^ rotr(x, 18) ^ (x >> 3);
    const uint s1 = rotr(y, 17) ^ rotr(y, 19) ^ (y >> 10);
    return oldest + s0 + previous + s1;
}

inline uint round_first(uint e, uint f, uint g, uint h, uint k, uint word) {
    const uint sum = rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25);
    return h + sum + ((e & f) ^ (~e & g)) + k + word;
}

inline uint round_second(uint a, uint b, uint c) {
    const uint sum = rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22);
    return sum + ((a & b) ^ (a & c) ^ (b & c));
}

__kernel void search_nonces(__constant const uint *job, ulong first_nonce,
                            volatile __global uint *found, __global uint *offsets) {
    const uint offset = (uint)get_global_id(0);
    const ulong nonce = first_nonce + offset;

    // SHA-256 consumes big-endian words. The protocol appends a little-endian nonce.
    uint words[16];
    for (uint i = 0; i < 8; ++i) words[i] = job[i];
    words[8] = reverse_bytes((uint)nonce);
    words[9] = reverse_bytes((uint)(nonce >> 32));
    words[10] = 0x80000000u;
    for (uint i = 11; i < 15; ++i) words[i] = 0;
    words[15] = 320u;

    // The host ran rounds 0..7 once for this job. W[0..7] still feed the schedule.
    uint a = job[16], b = job[17], c = job[18], d = job[19];
    uint e = job[20], f = job[21], g = job[22], h = job[23];
    for (uint i = 8; i < 62; ++i) {
        const uint index = i & 15u;
        if (i >= 16) {
            words[index] = schedule_word(words[(i + 1) & 15u], words[(i + 14) & 15u],
                                         words[index], words[(i + 9) & 15u]);
        }
        const uint first = round_first(e, f, g, h, K[i], words[index]);
        const uint second = round_second(a, b, c);
        h = g; g = f; f = e; e = d + first;
        d = c; c = b; b = a; a = first + second;
    }

    // Compute the final two rounds explicitly. The second and third digest
    // words come from the preceding values of a, which driver 3444.0 lost
    // when the optimized loop advanced all 64 rounds.
    const uint word62 = schedule_word(words[15], words[12], words[14], words[7]);
    const uint word63 = schedule_word(words[0], words[13], words[15], words[8]);
    const uint first62 = round_first(e, f, g, h, K[62], word62);
    const uint a63 = first62 + round_second(a, b, c);
    const uint e63 = d + first62;
    const uint first63 = round_first(e63, e, f, g, K[63], word63);
    const uint a64 = first63 + round_second(a63, a, b);
    const uint e64 = c + first63;

    if (meets_target(a64 + 0x6a09e667u, a63 + 0xbb67ae85u, a + 0x3c6ef372u, b + 0xa54ff53au,
                     e64 + 0x510e527fu, e63 + 0x9b05688cu, e + 0x1f83d9abu, f + 0x5be0cd19u,
                     job + 8)) {
        offsets[atomic_inc(found)] = offset;
    }
}
