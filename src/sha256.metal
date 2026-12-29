#include <metal_stdlib>
using namespace metal;

constant uint K[64] = {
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
    return (value >> bits) | (value << (32u - bits));
}

inline uint reverse_bytes(uint value) {
    return (value >> 24) | ((value >> 8) & 0xff00u) |
           ((value & 0xff00u) << 8) | (value << 24);
}

kernel void search_nonces(constant uint *job [[buffer(0)]],
                          device atomic_uint *found [[buffer(1)]],
                          device uint *offsets [[buffer(2)]],
                          uint offset [[thread_position_in_grid]]) {
    // The final three words are updated for each dispatch.
    if (offset >= job[26]) return;
    const uint low = job[24] + offset;
    const uint high = job[25] + uint(low < job[24]);

    // SHA-256 consumes big-endian words. The protocol appends a little-endian nonce.
    uint words[16];
    for (uint i = 0; i < 8; ++i) words[i] = job[i];
    words[8] = reverse_bytes(low);
    words[9] = reverse_bytes(high);
    words[10] = 0x80000000u;
    for (uint i = 11; i < 15; ++i) words[i] = 0;
    words[15] = 320u;

    // The first eight rounds depend only on the job prefix.
    uint a = job[16], b = job[17], c = job[18], d = job[19];
    uint e = job[20], f = job[21], g = job[22], h = job[23];
    for (uint i = 8; i < 64; ++i) {
        const uint index = i & 15u;
        if (i >= 16) {
            const uint x = words[(i + 1) & 15u];
            const uint y = words[(i + 14) & 15u];
            const uint s0 = rotr(x, 7) ^ rotr(x, 18) ^ (x >> 3);
            const uint s1 = rotr(y, 17) ^ rotr(y, 19) ^ (y >> 10);
            words[index] += s0 + words[(i + 9) & 15u] + s1;
        }
        const uint e_sum = rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25);
        const uint a_sum = rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22);
        const uint first = h + e_sum + ((e & f) ^ (~e & g)) + K[i] + words[index];
        const uint second = a_sum + ((a & b) ^ (a & c) ^ (b & c));
        h = g; g = f; f = e; e = d + first;
        d = c; c = b; b = a; a = first + second;
    }

    const uint digest[8] = { a + 0x6a09e667u, b + 0xbb67ae85u, c + 0x3c6ef372u, d + 0xa54ff53au,
                             e + 0x510e527fu, f + 0x9b05688cu, g + 0x1f83d9abu, h + 0x5be0cd19u };
    for (uint i = 0; i < 8; ++i) {
        if (digest[i] > job[8 + i]) return;
        if (digest[i] < job[8 + i]) break;
    }
    offsets[atomic_fetch_add_explicit(found, 1u, memory_order_relaxed)] = offset;
}
