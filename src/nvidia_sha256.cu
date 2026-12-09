// SHA-256 routines from mfcoin-2 (Unlicense).
// https://github.com/PavelMuntyan/mfcoin-2/blob/9f569b518d74235d94c9fe80334b359aa0008afd/mining/cuda-sha256.cu

using uint32_t = unsigned int;
using uint64_t = unsigned long long;

__device__ __constant__ uint32_t SHA256_K[64] = {
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2
};

__device__ __forceinline__ uint32_t rotateRight(uint32_t value, uint32_t bits) {
    return (value >> bits) | (value << (32 - bits));
}

__device__ __forceinline__ void hashNonce(const uint32_t* preHash, uint64_t nonce, uint32_t* digest) {
    uint32_t words[64];
#pragma unroll
    for (int index = 0; index < 8; ++index) words[index] = preHash[index];
    words[8] = __byte_perm(static_cast<uint32_t>(nonce), 0, 0x0123);
    words[9] = __byte_perm(static_cast<uint32_t>(nonce >> 32), 0, 0x0123);
    words[10] = 0x80000000;
#pragma unroll
    for (int index = 11; index < 15; ++index) words[index] = 0;
    words[15] = 320;
#pragma unroll
    for (int index = 16; index < 64; ++index) {
        const uint32_t x = words[index - 15];
        const uint32_t y = words[index - 2];
        const uint32_t s0 = rotateRight(x, 7) ^ rotateRight(x, 18) ^ (x >> 3);
        const uint32_t s1 = rotateRight(y, 17) ^ rotateRight(y, 19) ^ (y >> 10);
        words[index] = words[index - 16] + s0 + words[index - 7] + s1;
    }
    uint32_t a = 0x6a09e667;
    uint32_t b = 0xbb67ae85;
    uint32_t c = 0x3c6ef372;
    uint32_t d = 0xa54ff53a;
    uint32_t e = 0x510e527f;
    uint32_t f = 0x9b05688c;
    uint32_t g = 0x1f83d9ab;
    uint32_t h = 0x5be0cd19;
#pragma unroll
    for (int index = 0; index < 64; ++index) {
        const uint32_t s1 = rotateRight(e, 6) ^ rotateRight(e, 11) ^ rotateRight(e, 25);
        const uint32_t choice = (e & f) ^ (~e & g);
        const uint32_t first = h + s1 + choice + SHA256_K[index] + words[index];
        const uint32_t s0 = rotateRight(a, 2) ^ rotateRight(a, 13) ^ rotateRight(a, 22);
        const uint32_t majority = (a & b) ^ (a & c) ^ (b & c);
        const uint32_t second = s0 + majority;
        h = g;
        g = f;
        f = e;
        e = d + first;
        d = c;
        c = b;
        b = a;
        a = first + second;
    }
    digest[0] = a + 0x6a09e667;
    digest[1] = b + 0xbb67ae85;
    digest[2] = c + 0x3c6ef372;
    digest[3] = d + 0xa54ff53a;
    digest[4] = e + 0x510e527f;
    digest[5] = f + 0x9b05688c;
    digest[6] = g + 0x1f83d9ab;
    digest[7] = h + 0x5be0cd19;
}

__device__ __forceinline__ bool meetsTarget(const uint32_t* digest, const uint32_t* target) {
#pragma unroll
    for (int index = 0; index < 8; ++index) {
        if (digest[index] < target[index]) return true;
        if (digest[index] > target[index]) return false;
    }
    return true;
}

// Return every matching offset. The caller allocates space for one result per thread.
extern "C" __global__ void mineShares(const uint32_t* job, uint64_t first, uint32_t count,
                                      uint32_t* found, uint32_t* offsets) {
    const uint32_t offset = blockIdx.x * blockDim.x + threadIdx.x;
    if (offset >= count) return;

    uint32_t digest[8];
    hashNonce(job, first + offset, digest);
    if (meetsTarget(digest, job + 8)) {
        offsets[atomicAdd(found, 1u)] = offset;
    }
}
