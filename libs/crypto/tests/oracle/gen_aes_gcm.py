#!/usr/bin/env python3
"""AES and AES-GCM vectors from an independent implementation: OpenSSL's libcrypto (EVP API)
through ctypes. Offline; reads nothing but the library.

    python3 -I libs/crypto/tests/oracle/gen_aes_gcm.py OUT SEED SCALE [LIBCRYPTO]

Output lines (hex, "-" for empty), read by tests/aes_gcm.rs:
    aes KEY BLOCK CIPHERTEXT
    gcm KEY IV AAD PLAINTEXT CIPHERTEXT TAG

Before generating, the script checks that the library reproduces the FIPS 197 and GCM
specification vectors that tests/aes_gcm.rs hard-codes (so a hard-coded typo and an oracle
problem are both caught: each source checks the other).
"""

import ctypes
import random
import sys

DEFAULT_LIBS = [
    "/opt/homebrew/opt/openssl/lib/libcrypto.dylib",
    "/opt/homebrew/opt/openssl@3/lib/libcrypto.dylib",
    "/usr/lib/x86_64-linux-gnu/libcrypto.so.3",
    "/usr/lib/aarch64-linux-gnu/libcrypto.so.3",
    "/usr/lib64/libcrypto.so.3",
]

EVP_CTRL_GCM_GET_TAG = 0x10


class Lib:
    def __init__(self, path):
        c = ctypes.CDLL(path)
        vp = ctypes.c_void_p
        c.EVP_CIPHER_CTX_new.restype = vp
        c.EVP_CIPHER_CTX_free.argtypes = [vp]
        for n in ["EVP_aes_128_gcm", "EVP_aes_256_gcm", "EVP_aes_128_ecb", "EVP_aes_256_ecb"]:
            getattr(c, n).restype = vp
        c.EVP_EncryptInit_ex.argtypes = [vp, vp, vp, ctypes.c_char_p, ctypes.c_char_p]
        c.EVP_EncryptUpdate.argtypes = [vp, vp, ctypes.POINTER(ctypes.c_int), ctypes.c_char_p, ctypes.c_int]
        c.EVP_EncryptFinal_ex.argtypes = [vp, vp, ctypes.POINTER(ctypes.c_int)]
        c.EVP_CIPHER_CTX_ctrl.argtypes = [vp, ctypes.c_int, ctypes.c_int, vp]
        c.EVP_CIPHER_CTX_set_padding.argtypes = [vp, ctypes.c_int]
        self.c = c

    def _ctx(self, cipher, key, iv):
        ctx = self.c.EVP_CIPHER_CTX_new()
        assert ctx
        assert self.c.EVP_EncryptInit_ex(ctx, cipher, None, key, iv) == 1
        return ctx

    def ecb(self, key, block):
        assert len(block) == 16
        cipher = self.c.EVP_aes_128_ecb() if len(key) == 16 else self.c.EVP_aes_256_ecb()
        ctx = self._ctx(cipher, key, None)
        self.c.EVP_CIPHER_CTX_set_padding(ctx, 0)
        out = ctypes.create_string_buffer(32)
        n = ctypes.c_int(0)
        assert self.c.EVP_EncryptUpdate(ctx, out, ctypes.byref(n), block, 16) == 1
        assert n.value == 16
        self.c.EVP_CIPHER_CTX_free(ctx)
        return out.raw[:16]

    def gcm(self, key, iv, aad, pt):
        assert len(iv) == 12  # the default IV length: no SET_IVLEN needed
        cipher = self.c.EVP_aes_128_gcm() if len(key) == 16 else self.c.EVP_aes_256_gcm()
        ctx = self._ctx(cipher, key, iv)
        n = ctypes.c_int(0)
        if aad:
            assert self.c.EVP_EncryptUpdate(ctx, None, ctypes.byref(n), aad, len(aad)) == 1
        out = ctypes.create_string_buffer(len(pt) + 16)
        total = 0
        if pt:
            assert self.c.EVP_EncryptUpdate(ctx, out, ctypes.byref(n), pt, len(pt)) == 1
            total = n.value
        tail = ctypes.create_string_buffer(32)
        assert self.c.EVP_EncryptFinal_ex(ctx, tail, ctypes.byref(n)) == 1
        assert n.value == 0 and total == len(pt)
        tag = ctypes.create_string_buffer(16)
        assert self.c.EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_GCM_GET_TAG, 16, tag) == 1
        self.c.EVP_CIPHER_CTX_free(ctx)
        return out.raw[: len(pt)], tag.raw


def h(b):
    return b.hex() if b else "-"


def x(s):
    return bytes.fromhex(s)


P64 = x(
    "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a72"
    "1c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b391aafd255"
)
A20 = x("feedfacedeadbeeffeedfacedeadbeefabaddad2")
K1 = x("feffe9928665731c6d6a8f9467308308")
IV1 = x("cafebabefacedbaddecaf888")

# (key, iv, aad, pt, ct, tag): GCM specification test cases 1-4 and 13-16.
GCM_SPEC = [
    (bytes(16), bytes(12), b"", b"", b"", x("58e2fccefa7e3061367f1d57a4e7455a")),
    (bytes(16), bytes(12), b"", bytes(16), x("0388dace60b6a392f328c2b971b2fe78"),
     x("ab6e47d42cec13bdf53a67b21257bddf")),
    (K1, IV1, b"", P64,
     x("42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e"
       "21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e091473f5985"),
     x("4d5c2af327cd64a62cf35abd2ba6fab4")),
    (K1, IV1, A20, P64[:60],
     x("42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e"
       "21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e091"),
     x("5bc94fbc3221a5db94fae95ae7121a47")),
    (bytes(32), bytes(12), b"", b"", b"", x("530f8afbc74536b9a963b4f1c4cb738b")),
    (bytes(32), bytes(12), b"", bytes(16), x("cea7403d4d606b6e074ec5d3baf39d18"),
     x("d0d1c8a799996bf0265b98b5d48ab919")),
    (K1 + K1, IV1, b"", P64,
     x("522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa"
       "8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662898015ad"),
     x("b094dac5d93471bdec1a502270e3cc6c")),
    (K1 + K1, IV1, A20, P64[:60],
     x("522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa"
       "8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662"),
     x("76fc6ece0f4e1768cddf8853bb2d551b")),
]

# (key, block, ct): FIPS 197 appendix B, C.1, C.3.
AES_SPEC = [
    (x("2b7e151628aed2a6abf7158809cf4f3c"), x("3243f6a8885a308d313198a2e0370734"),
     x("3925841d02dc09fbdc118597196a0b32")),
    (x("000102030405060708090a0b0c0d0e0f"), x("00112233445566778899aabbccddeeff"),
     x("69c4e0d86a7b0430d8cdb78070b4c55a")),
    (x("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"),
     x("00112233445566778899aabbccddeeff"), x("8ea2b7ca516745bfeafc49904b496089")),
]


def main():
    out_path, seed, scale = sys.argv[1], int(sys.argv[2]), float(sys.argv[3])
    lib_path = sys.argv[4] if len(sys.argv) > 4 else None
    if lib_path is None:
        import os
        lib_path = next((p for p in DEFAULT_LIBS if os.path.exists(p)), None)
        if lib_path is None:
            sys.exit("no libcrypto found (pass its path as the 4th argument)")
    lib = Lib(lib_path)
    for k, b, c in AES_SPEC:
        assert lib.ecb(k, b) == c, "FIPS 197 vector disagrees with the library"
    for k, iv, a, p, c, t in GCM_SPEC:
        assert lib.gcm(k, iv, a, p) == (c, t), "GCM spec vector disagrees with the library"

    r = random.Random(seed)
    rb = lambda n: bytes(r.getrandbits(8) for _ in range(n))
    lines = []
    for _ in range(int(400 * scale)):
        k = rb(r.choice([16, 32]))
        b = rb(16)
        lines.append(f"aes {h(k)} {h(b)} {h(lib.ecb(k, b))}")
    # Every length 0..=600 (key sizes alternating; both around each 16-byte boundary), then
    # random lengths (log-uniform up to 4 KiB) and two record-sized ones, with varied AAD shapes.
    cases = []
    for n in range(0, 601):
        sizes = (16, 32) if n % 16 in (0, 1, 15) else ((16,) if n % 2 else (32,))
        cases += [(n, k) for k in sizes]
    cases += [(r.randrange(0, 1 << r.randrange(5, 13)), r.choice([16, 32])) for _ in range(int(400 * scale))]
    cases += [(4097, 16), (16385, 32)]
    for n, klen in cases:
        k, iv, p = rb(klen), rb(12), rb(n)
        alen = [0, 0, 5, 13, 16, 32 + r.randrange(40), r.randrange(600)][r.randrange(7)]
        a = rb(alen)
        c, t = lib.gcm(k, iv, a, p)
        lines.append(f"gcm {h(k)} {h(iv)} {h(a)} {h(p)} {h(c)} {h(t)}")
    with open(out_path, "w") as f:
        f.write("\n".join(lines) + "\n")
    print(f"{len(lines)} vectors from {lib_path}")


main()
