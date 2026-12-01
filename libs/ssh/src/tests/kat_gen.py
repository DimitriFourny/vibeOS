#!/usr/bin/env python3
"""Expected values for `tests::kat::full_transcript_known_answers`, computed independently of the
Rust code (hashlib, and X25519/Ed25519 written here from RFC 7748 and RFC 8032).

The test runs a server seeded TestRng(1) against the test client seeded TestRng(2) (splitmix64),
then a client-initiated re-key. Randomness is drawn, in order:
  server: KEXINIT cookie (16), ephemeral X25519 key (32); re-key: cookie (16), ephemeral (32)
  client: KEXINIT cookie (16), ephemeral (32);           re-key: cookie (16), ephemeral (32)
Run: python3 -I libs/ssh/src/tests/kat_gen.py
"""
import hashlib
import struct

M64 = (1 << 64) - 1


class SplitMix:
    def __init__(self, s):
        self.s = s

    def next(self):
        self.s = (self.s + 0x9E3779B97F4A7C15) & M64
        z = self.s
        z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & M64
        z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & M64
        return z ^ (z >> 31)

    def bytes(self, n):
        out = b""
        while len(out) < n:
            out += struct.pack("<Q", self.next())
        return out[:n]


P = 2**255 - 19


def x25519(k, u):
    k = bytearray(k)
    k[0] &= 248
    k[31] &= 127
    k[31] |= 64
    k = int.from_bytes(k, "little")
    x1 = int.from_bytes(u, "little") & ((1 << 255) - 1)
    x2, z2, x3, z3, swap = 1, 0, x1, 1, 0
    for t in reversed(range(255)):
        kt = (k >> t) & 1
        swap ^= kt
        if swap:
            x2, x3, z2, z3 = x3, x2, z3, z2
        swap = kt
        a, b = (x2 + z2) % P, (x2 - z2) % P
        aa, bb = a * a % P, b * b % P
        e = (aa - bb) % P
        c, d = (x3 + z3) % P, (x3 - z3) % P
        da, cb = d * a % P, c * b % P
        x3 = (da + cb) ** 2 % P
        z3 = x1 * (da - cb) ** 2 % P
        x2 = aa * bb % P
        z2 = e * (aa + 121665 * e) % P
    if swap:
        x2, x3, z2, z3 = x3, x2, z3, z2
    return (x2 * pow(z2, P - 2, P) % P).to_bytes(32, "little")


# Ed25519 public key from a seed (RFC 8032 section 5.1.5), extended coordinates.
D = -121665 * pow(121666, P - 2, P) % P


def padd(p, q):
    x1, y1, z1, t1 = p
    x2, y2, z2, t2 = q
    a = (y1 - x1) * (y2 - x2) % P
    b = (y1 + x1) * (y2 + x2) % P
    c = 2 * t1 * t2 * D % P
    d = 2 * z1 * z2 % P
    e, f, g, h = b - a, d - c, d + c, b + a
    return (e * f % P, g * h % P, f * g % P, e * h % P)


def smul(s, p):
    q = (0, 1, 1, 0)
    while s:
        if s & 1:
            q = padd(q, p)
        p = padd(p, p)
        s >>= 1
    return q


By = 4 * pow(5, P - 2, P) % P
Bx2 = (By * By - 1) * pow(D * By * By + 1, P - 2, P) % P
Bx = pow(Bx2, (P + 3) // 8, P)
if (Bx * Bx - Bx2) % P:
    Bx = Bx * pow(2, (P - 1) // 4, P) % P
if Bx & 1:
    Bx = P - Bx
B = (Bx, By, 1, Bx * By % P)


def ed25519_public(seed):
    h = hashlib.sha512(seed).digest()
    a = int.from_bytes(h[:32], "little")
    a &= (1 << 254) - 8
    a |= 1 << 254
    x, y, z, _ = smul(a, B)
    zi = pow(z, P - 2, P)
    x, y = x * zi % P, y * zi % P
    return (y | ((x & 1) << 255)).to_bytes(32, "little")


# The primitives against their RFCs first (RFC 7748 section 6.1, RFC 8032 section 7.1 TEST 1).
assert x25519(bytes.fromhex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a"),
              (9).to_bytes(32, "little")).hex() == \
    "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"
assert ed25519_public(bytes.fromhex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")).hex() == \
    "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"


def s(b):
    return struct.pack(">I", len(b)) + b


def mpint(b):
    b = b.lstrip(b"\0")
    if b and b[0] & 0x80:
        b = b"\0" + b
    return s(b)


def kexinit(cookie, kex):
    v = bytes([20]) + cookie
    for l in [kex, "ssh-ed25519", "chacha20-poly1305@openssh.com", "chacha20-poly1305@openssh.com",
              "", "", "none", "none", "", ""]:
        v += s(l.encode())
    return v + b"\0" + b"\0\0\0\0"


SERVER_KEX = "curve25519-sha256,curve25519-sha256@libssh.org,kex-strict-s-v00@openssh.com"
CLIENT_KEX = "curve25519-sha256,ext-info-c,kex-strict-c-v00@openssh.com"
V_C = b"SSH-2.0-vibeOS_testclient"
V_S = b"SSH-2.0-vibeOS_sshd_1"

host = ed25519_public(bytes([0x11] * 32))
k_s = s(b"ssh-ed25519") + s(host)
srng, crng = SplitMix(1), SplitMix(2)
sid = None
for round in ("initial", "rekey"):
    i_s = kexinit(srng.bytes(16), SERVER_KEX)
    e_s = srng.bytes(32)
    i_c = kexinit(crng.bytes(16), CLIENT_KEX)
    e_c = crng.bytes(32)
    base = (9).to_bytes(32, "little")
    q_c, q_s = x25519(e_c, base), x25519(e_s, base)
    k = x25519(e_s, q_c)
    assert k == x25519(e_c, q_s)
    km = mpint(k)
    h = hashlib.sha256(s(V_C) + s(V_S) + s(i_c) + s(i_s) + s(k_s) + s(q_c) + s(q_s) + km).digest()
    sid = sid or h

    def key(letter):
        k1 = hashlib.sha256(km + h + letter + sid).digest()
        return k1 + hashlib.sha256(km + h + k1).digest()

    print(f"{round}: H   = {h.hex()}")
    print(f"{round}: C   = {key(b'C').hex()}")
    print(f"{round}: D   = {key(b'D').hex()}")
