#!/usr/bin/env python3
"""Independent oracle for vibe-crypto, written by the security reviewer of the crypto branch
(not by the library's author): emits test vectors (one per line, space-separated hex fields,
"-" for empty) computed with slow big-integer reference code written from the RFCs (RFC 8032
section 6, RFC 7748 section 5, RFC 8439, OpenSSH PROTOCOL.chacha20poly1305) plus
hashlib/hmac. Consumed by tests/oracle.rs.

    python3 -I gen.py OUT [SEED [SCALE]]

SCALE multiplies the number of random vectors of each kind (default 1.0; the committed
tests/vectors/oracle/vectors.txt is seed 1234, scale 0.4)."""
import hashlib, hmac, os, random, struct, sys

rnd = random.Random(int(sys.argv[2]) if len(sys.argv) > 2 else 1234)
SCALE = float(sys.argv[3]) if len(sys.argv) > 3 else 1.0
def N(n): return max(1, int(n * SCALE))
def rb(n): return bytes(rnd.getrandbits(8) for _ in range(n))
out = open(sys.argv[1], "w")
def emit(kind, *fields):
    out.write(kind + " " + " ".join(f.hex() if f else "-" for f in fields) + "\n")

# ---------------------------------------------------------------- Ed25519 (RFC 8032 ref)
p = 2**255 - 19
q = 2**252 + 27742317777372353535851937790883648493
def inv(x): return pow(x, p - 2, p)
d = -121665 * inv(121666) % p
def padd(P, Q):
    A = (P[1] - P[0]) * (Q[1] - Q[0]) % p
    B = (P[1] + P[0]) * (Q[1] + Q[0]) % p
    C = 2 * P[3] * Q[3] * d % p
    D = 2 * P[2] * Q[2] % p
    E, F, G, H = B - A, D - C, D + C, B + A
    return (E * F % p, G * H % p, F * G % p, E * H % p)
def pmul(s, P):
    Q = (0, 1, 1, 0)
    while s > 0:
        if s & 1: Q = padd(Q, P)
        P = padd(P, P); s >>= 1
    return Q
def peq(P, Q):
    return (P[0] * Q[2] - Q[0] * P[2]) % p == 0 and (P[1] * Q[2] - Q[1] * P[2]) % p == 0
def pneg(P): return ((-P[0]) % p, P[1], P[2], (-P[3]) % p)
IDENT = (0, 1, 1, 0)
sqrt_m1 = pow(2, (p - 1) // 4, p)
def recover_x(y, sign):
    if y >= p: return None
    x2 = (y * y - 1) * inv(d * y * y + 1) % p
    if x2 == 0:
        return None if sign else 0
    x = pow(x2, (p + 3) // 8, p)
    if (x * x - x2) % p != 0: x = x * sqrt_m1 % p
    if (x * x - x2) % p != 0: return None
    if (x & 1) != sign: x = p - x
    return x
gy = 4 * inv(5) % p
gx = recover_x(gy, 0)
G = (gx, gy, 1, gx * gy % p)
def compress(P):
    zi = inv(P[2]); x = P[0] * zi % p; y = P[1] * zi % p
    return (y | ((x & 1) << 255)).to_bytes(32, "little")
def decompress(s):
    y = int.from_bytes(s, "little"); sign = y >> 255; y &= (1 << 255) - 1
    x = recover_x(y, sign)
    if x is None: return None
    return (x, y, 1, x * y % p)
def sha512(b): return hashlib.sha512(b).digest()
def hq(b): return int.from_bytes(sha512(b), "little") % q
def expand(seed):
    h = sha512(seed); a = int.from_bytes(h[:32], "little")
    a &= (1 << 254) - 8; a |= 1 << 254
    return a, h[32:]
def sign(seed, msg):
    a, prefix = expand(seed)
    A = compress(pmul(a, G))
    r = hq(prefix + msg); Rs = compress(pmul(r, G))
    s = (r + hq(Rs + A + msg) * a) % q
    return A, Rs + s.to_bytes(32, "little")
def small(P): return peq(pmul(8, P), IDENT)
def strict_verify(pk, msg, sig):
    A = decompress(pk)
    if A is None or small(A): return None  # key rejected
    s = int.from_bytes(sig[32:], "little")
    if s >= q: return False
    R = decompress(sig[:32])
    if R is None or small(R): return False
    k = hq(sig[:32] + pk + msg)
    return peq(pmul(s, G), padd(R, pmul(k, A)))

# 8-torsion points
torsion = []
while len(torsion) < 8:
    y = rnd.getrandbits(255) % p
    x = recover_x(y, 0)
    if x is None: continue
    P = pmul(q, (x, y, 1, x * y % p))
    if any(peq(P, T) for T in torsion): continue
    torsion.append(P)
T8 = [T for T in torsion if not peq(pmul(4, T), IDENT)]
assert len(T8) == 4

# keygen + sign + verify for random seeds and messages
for i in range(N(400)):
    seed = rb(32) if i > 3 else [bytes(32), b"\xff" * 32, bytes([1]) + bytes(31), bytes(31) + b"\x80"][i]
    msg = rb(rnd.choice([0, 1, 31, 32, 63, 64, 111, 112, 127, 128, 129, 200, 1000]))
    A, sig = sign(seed, msg)
    emit("ed_sign", seed, msg, A, sig)

def emit_verify(pk, msg, sig):
    v = strict_verify(pk, msg, sig)
    emit("ed_verify", pk, msg, sig, b"\x02" if v is None else (b"\x01" if v else b"\x00"))

for i in range(N(600)):
    seed = rb(32); msg = rb(rnd.randrange(0, 80))
    A, sig = sign(seed, msg)
    a, prefix = expand(seed)
    kind = i % 12
    if kind == 0:
        emit_verify(A, msg, sig)
    elif kind == 1:  # bit flip anywhere
        s = bytearray(sig); b = rnd.randrange(512); s[b // 8] ^= 1 << (b % 8)
        emit_verify(A, msg, bytes(s))
    elif kind == 2:  # S + L (non-canonical S), and S + k*L for bigger k
        s = int.from_bytes(sig[32:], "little") + q * rnd.choice([1, 2, 3, 15])
        if s < 2**256: emit_verify(A, msg, sig[:32] + s.to_bytes(32, "little"))
    elif kind == 3:  # mixed-order public key A' = aB + T, honest signature w.r.t. A'
        T = rnd.choice(torsion[1:])
        Ap = padd(pmul(a, G), T); Aps = compress(Ap)
        r = hq(prefix + msg); Rs = compress(pmul(r, G))
        s = (r + hq(Rs + Aps + msg) * a) % q
        emit_verify(Aps, msg, Rs + s.to_bytes(32, "little"))
    elif kind == 4:  # mixed-order R
        T = rnd.choice(torsion[1:])
        r = hq(prefix + msg); Rp = padd(pmul(r, G), T); Rs = compress(Rp)
        s = (r + hq(Rs + A + msg) * a) % q
        emit_verify(A, msg, Rs + s.to_bytes(32, "little"))
    elif kind == 5:  # small-order R, S chosen so that the cofactored equation holds
        T = rnd.choice(torsion); Rs = compress(T)
        k = hq(Rs + A + msg); s = (k * a) % q
        emit_verify(A, msg, Rs + s.to_bytes(32, "little"))
    elif kind == 6:  # small-order public key
        T = rnd.choice(torsion); emit_verify(compress(T), msg, sig)
    elif kind == 7:  # non-canonical y in R or A (y + p for small y)
        y = rnd.randrange(0, 19); enc = (y + p) | (rnd.getrandbits(1) << 255)
        which = rnd.randrange(2)
        if which: emit_verify(enc.to_bytes(32, "little"), msg, sig)
        else: emit_verify(A, msg, enc.to_bytes(32, "little") + sig[32:])
    elif kind == 8:  # x = 0 with sign bit set (y = 1 or y = -1), both as R and A
        y = rnd.choice([1, p - 1]); enc = (y | (1 << 255)).to_bytes(32, "little")
        if rnd.randrange(2): emit_verify(enc, msg, sig)
        else: emit_verify(A, msg, enc + sig[32:])
    elif kind == 9:  # random R bytes / random A bytes (often not on curve)
        if rnd.randrange(2): emit_verify(rb(32), msg, sig)
        else: emit_verify(A, msg, rb(32) + sig[32:])
    elif kind == 10:  # wrong message
        emit_verify(A, msg + b"x", sig)
    else:  # S = 0, S = L - 1
        s = rnd.choice([0, q - 1, q, 2**255 - 1])
        emit_verify(A, msg, sig[:32] + s.to_bytes(32, "little"))

# key decoding of every special y
for y in list(range(0, 30)) + [p - k for k in range(1, 30)] + [p + k for k in range(0, 19)] + [2**255 - 1]:
    for sign_bit in (0, 1):
        enc = (y | (sign_bit << 255)).to_bytes(32, "little")
        P = decompress(enc)
        ok = P is not None and not small(P)
        emit("ed_key", enc, b"\x01" if ok else b"\x00")

# ---------------------------------------------------------------- X25519 (RFC 7748)
A24 = 121665
def clamp(k):
    k = bytearray(k); k[0] &= 248; k[31] &= 127; k[31] |= 64
    return int.from_bytes(k, "little")
def x25519(kb, ub):
    k = clamp(kb)
    u = bytearray(ub); u[31] &= 127; x1 = int.from_bytes(u, "little") % p
    x2, z2, x3, z3, swap = 1, 0, x1, 1, 0
    for t in reversed(range(255)):
        kt = (k >> t) & 1; swap ^= kt
        if swap: x2, x3, z2, z3 = x3, x2, z3, z2
        swap = kt
        A = x2 + z2; AA = A * A; B = x2 - z2; BB = B * B; E = AA - BB
        C = x3 + z3; D = x3 - z3; DA = D * A; CB = C * B
        x3 = (DA + CB) ** 2 % p; z3 = x1 * (DA - CB) ** 2 % p
        x2 = AA * BB % p; z2 = E * (AA + A24 * E) % p
    if swap: x2, x3, z2, z3 = x3, x2, z3, z2
    return (x2 * pow(z2, p - 2, p) % p).to_bytes(32, "little")
special_u = [0, 1, 2, 9, p - 1, p, p + 1, p + 2, 2**255 - 1, 2**255 - 20, 2**255 - 19, 2**255 - 18,
             325606250916557431795983626356110631294008115727848805560023387167927233504,
             39382357235489614581723060781553021112529911719440698176882885853963445705823,
             2**254, 2**251 - 1, (1 << 51) - 1, 1 << 51, 1 << 52, 1 << 204, (1 << 204) - 1]
special_u += [u + p for u in special_u if u + p < 2**256]
special_k = [bytes(32), b"\xff" * 32, bytes([8]) + bytes(31), b"\x07" + b"\xff" * 31]
for i in range(N(600)):
    k = rnd.choice(special_k) if i % 7 == 0 else rb(32)
    if i % 3 == 0:
        u = (rnd.choice(special_u) % 2**256).to_bytes(32, "little")
    elif i % 3 == 1:
        u = rb(32)
    else:
        # high bit set on purpose
        u = bytearray(rb(32)); u[31] |= 0x80; u = bytes(u)
    emit("x25519", k, u, x25519(k, u))
# iterate 1000 times (RFC 7748 5.2) as an extra check of the reference itself
k = u = (9).to_bytes(32, "little")
for _ in range(1000):
    k, u = x25519(k, u), k
emit("x25519_iter1000", k)

# ---------------------------------------------------------------- ChaCha20 / Poly1305
def rotl(v, c): return ((v << c) & 0xffffffff) | (v >> (32 - c))
def qr(x, a, b, c, dd):
    x[a] = (x[a] + x[b]) & 0xffffffff; x[dd] = rotl(x[dd] ^ x[a], 16)
    x[c] = (x[c] + x[dd]) & 0xffffffff; x[b] = rotl(x[b] ^ x[c], 12)
    x[a] = (x[a] + x[b]) & 0xffffffff; x[dd] = rotl(x[dd] ^ x[a], 8)
    x[c] = (x[c] + x[dd]) & 0xffffffff; x[b] = rotl(x[b] ^ x[c], 7)
def chacha_block(key, words1215):
    st = [0x61707865, 0x3320646e, 0x79622d32, 0x6b206574] + list(struct.unpack("<8I", key)) + words1215
    x = st[:]
    for _ in range(10):
        qr(x, 0, 4, 8, 12); qr(x, 1, 5, 9, 13); qr(x, 2, 6, 10, 14); qr(x, 3, 7, 11, 15)
        qr(x, 0, 5, 10, 15); qr(x, 1, 6, 11, 12); qr(x, 2, 7, 8, 13); qr(x, 3, 4, 9, 14)
    return struct.pack("<16I", *[(a + b) & 0xffffffff for a, b in zip(x, st)])
def chacha_ietf(key, nonce, ctr, n):
    o = b""; n32 = list(struct.unpack("<3I", nonce))
    while len(o) < n:
        o += chacha_block(key, [ctr] + n32); ctr += 1
    return o[:n]
def chacha_legacy(key, nonce, ctr, n):
    o = b""; n32 = list(struct.unpack("<2I", nonce))
    while len(o) < n:
        o += chacha_block(key, [ctr & 0xffffffff, ctr >> 32] + n32); ctr = (ctr + 1) % 2**64
    return o[:n]
def poly1305(key, msg):
    r = int.from_bytes(key[:16], "little") & 0x0ffffffc0ffffffc0ffffffc0fffffff
    s = int.from_bytes(key[16:], "little"); P = 2**130 - 5; acc = 0
    for i in range(0, len(msg), 16):
        acc = (acc + int.from_bytes(msg[i:i + 16] + b"\x01", "little")) * r % P
    return ((acc + s) % 2**128).to_bytes(16, "little")
def pad16(b): return b"\x00" * (-len(b) % 16)
def aead_enc(key, nonce, aad, pt):
    otk = chacha_ietf(key, nonce, 0, 32)
    ct = bytes(a ^ b for a, b in zip(pt, chacha_ietf(key, nonce, 1, len(pt))))
    mac = poly1305(otk, aad + pad16(aad) + ct + pad16(ct) + struct.pack("<QQ", len(aad), len(ct)))
    return ct + mac
for i in range(N(300)):
    key = rb(32); nonce = rb(12); aad = rb(rnd.choice([0, 1, 15, 16, 17, 40])); pt = rb(rnd.randrange(0, 300))
    emit("aead", key, nonce, aad, pt, aead_enc(key, nonce, aad, pt))
for i in range(N(200)):
    key = rb(32)
    if i % 2:
        nonce = rb(8)
        ctr = rnd.choice([0, 1, 2**32 - 2, 2**32 - 1, 2**32, 2**63, 2**64 - 3, rnd.getrandbits(64)])
        n = rnd.randrange(1, 300)
        if ctr + (n + 63) // 64 > 2**64: n = (2**64 - ctr) * 64
        emit("chacha_legacy", key, nonce, ctr.to_bytes(8, "little"), n.to_bytes(4, "little"),
             chacha_legacy(key, nonce, ctr, n))
    else:
        nonce = rb(12)
        ctr = rnd.choice([0, 1, 2**31, 2**32 - 3, rnd.getrandbits(32)])
        n = rnd.randrange(1, 300)
        if ctr + (n + 63) // 64 > 2**32: n = (2**32 - ctr) * 64
        emit("chacha_ietf", key, nonce, ctr.to_bytes(4, "little"), n.to_bytes(4, "little"),
             chacha_ietf(key, nonce, ctr, n))
# Poly1305 with adversarial keys: r maximal after clamping, s = all ones, messages of 0xff
rmax = bytes.fromhex("ffffff0ffcffff0ffcffff0ffcffff0f")
for i in range(N(400)):
    key = rnd.choice([rmax + b"\xff" * 16, rmax + rb(16), rb(32), bytes(16) + rb(16), rmax + bytes(16)])
    msg = rnd.choice([b"\xff" * rnd.randrange(0, 400), rb(rnd.randrange(0, 400)),
                      bytes(rnd.randrange(0, 100)), (b"\xff" * 15 + b"\x00") * rnd.randrange(1, 20)])
    emit("poly1305", key, msg, poly1305(key, msg))

# chacha20-poly1305@openssh.com (PROTOCOL.chacha20poly1305): K_2 = key[0:32] (payload, MAC
# key), K_1 = key[32:64] (length); nonce = seqnr as 64-bit big-endian; payload from block 1.
def openssh_seal(key, seq, packet):
    k2, k1 = key[:32], key[32:]
    nonce = struct.pack(">Q", seq)
    enc_len = bytes(a ^ b for a, b in zip(packet[:4], chacha_legacy(k1, nonce, 0, 4)))
    enc_rest = bytes(a ^ b for a, b in zip(packet[4:], chacha_legacy(k2, nonce, 1, len(packet) - 4)))
    ct = enc_len + enc_rest
    return ct + poly1305(chacha_legacy(k2, nonce, 0, 32), ct)
for i in range(N(150)):
    key = rb(64)
    seq = rnd.choice([0, 1, 2, 3, 255, 256, 2**31, 2**32 - 1, rnd.getrandbits(32)])
    body = rb(rnd.choice([1, 7, 12, 15, 16, 31, 63, 64, 65, rnd.randrange(1, 600)]))
    packet = struct.pack(">I", len(body)) + body
    emit("openssh_chachapoly", key, seq.to_bytes(4, "big"), packet, openssh_seal(key, seq, packet))

# ---------------------------------------------------------------- SHA-2, HMAC, HKDF
for i in range(N(300)):
    m = rb(rnd.choice([0, 1, 55, 56, 63, 64, 65, 111, 112, 119, 120, 127, 128, 129, 239, 240, 255, 256, rnd.randrange(0, 2000)]))
    emit("sha", m, hashlib.sha256(m).digest(), hashlib.sha384(m).digest(), hashlib.sha512(m).digest())
for i in range(N(300)):
    key = rb(rnd.choice([0, 1, 16, 32, 48, 63, 64, 65, 127, 128, 129, 200, 300]))
    m = rb(rnd.randrange(0, 300))
    emit("hmac", key, m, hmac.new(key, m, "sha256").digest(), hmac.new(key, m, "sha384").digest(),
         hmac.new(key, m, "sha512").digest())
def hkdf(h, salt, ikm, info, L):
    hl = hashlib.new(h).digest_size
    if not salt: salt = bytes(hl)
    prk = hmac.new(salt, ikm, h).digest(); t = b""; okm = b""; i = 1
    while len(okm) < L:
        t = hmac.new(prk, t + info + bytes([i]), h).digest(); okm += t; i += 1
    return okm[:L]
for i in range(N(150)):
    h = rnd.choice(["sha256", "sha384", "sha512"]); hl = hashlib.new(h).digest_size
    salt = rb(rnd.choice([0, 1, 32, 64, 129, 200])); ikm = rb(rnd.randrange(0, 100)); info = rb(rnd.randrange(0, 60))
    L = rnd.choice([0, 1, hl - 1, hl, hl + 1, 2 * hl, 255 * hl, rnd.randrange(0, 255 * hl + 1)])
    emit("hkdf", h.encode(), salt, ikm, info, L.to_bytes(4, "little"), hkdf(h, salt, ikm, info, L))
out.close()
