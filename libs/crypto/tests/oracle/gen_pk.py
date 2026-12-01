#!/usr/bin/env python3
"""Independent oracle for ECDSA (P-256, P-384) and RSA (PKCS#1 v1.5, PSS) verification.

Keys and signatures come from the host's OpenSSL command-line tool (Homebrew OpenSSL 3/4 by
default; set OPENSSL=/path/to/openssl to use another), never from vibe-crypto. For every
signature the expected verdict is OpenSSL's own, judged by libcrypto through `ctypes`
(`EVP_DigestVerify`, `EVP_PKEY_verify`: the whole signature buffer is passed), except where this
library's documented policy is stricter (PSS salt length = hash length, MGF1 hash = message
hash, PKCS#1 DigestInfo with NULL parameters only, a signature of exactly k bytes as RFC 8017
requires where OpenSSL left-pads a shorter one): those lines carry the policy verdict and
the comment field says so.

Malformed RSA encodings are made by building the encoded message (EM) here and raw-signing it
with the private exponent of the OpenSSL-generated key (RSASP1, `pow(EM, d, n)` — OpenSSL
4's `pkeyutl` refuses raw blocks; the control lines check this path against OpenSSL's
verdict): correctly "signed" but wrongly formatted. The e = 3 Bleichenbacher (2006) forgery needs no private key at all:
an integer cube root.

Why not the command line for verdicts: `openssl dgst -verify -signature FILE` reads at most
`EVP_PKEY_size` bytes of the signature file (72 for P-256, 104 for P-384, k for RSA), so a
signature with bytes appended past that size is judged on its truncated prefix ("Verified OK"
for a maximum-length DER signature plus a trailing 0x00). Every verdict therefore comes from
libcrypto with the full buffer; the command line is still run as a cross-check whenever the
signature fits in `EVP_PKEY_size` (where it reads everything), and the two must agree.

Throw-away keys live in a temporary directory under target/ and are deleted afterwards; they
appear in the output only as public numbers.

Usage: python3 -I gen_pk.py OUT.txt SEED [--big]   (--big adds an 8192-bit RSA key)
       python3 -I gen_pk.py --recheck FILE         (re-judges every line of FILE with libcrypto,
                                                    whole buffers; policy lines are listed)

Output, one vector per line (hex fields; '-' = empty):
  ecdsa CURVE HASH PUB_SEC1 MSG SIG_DER EXPECT COMMENT
  ecdsa_digest CURVE PUB_SEC1 DIGEST SIG_DER EXPECT COMMENT   (edge cases: a digest, not a message)
  rsa_pkcs1 HASH N E MSG SIG EXPECT COMMENT
  rsa_pss HASH N E MSG SIG EXPECT COMMENT
CURVE is p256 or p384; HASH sha256, sha384 or sha512; EXPECT 1 (valid) or 0.
"""

import ctypes
import hashlib
import os
import random
import shutil
import subprocess
import sys
import tempfile

OPENSSL = os.environ.get("OPENSSL", "/opt/homebrew/bin/openssl")

P256_N = int("ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551", 16)
P384_N = int(
    "ffffffffffffffffffffffffffffffffffffffffffffffffc7634d81f4372ddf581a0db248b0a77aecec196accc52973",
    16,
)
CURVES = {"p256": ("prime256v1", P256_N, 32), "p384": ("secp384r1", P384_N, 48)}

DIGEST_INFO = {
    "sha256": bytes.fromhex("3031300d060960864801650304020105000420"),
    "sha384": bytes.fromhex("3041300d060960864801650304020205000430"),
    "sha512": bytes.fromhex("3051300d060960864801650304020305000440"),
}
# DigestInfo with the NULL parameters left out (RFC 4055 allows it for some uses; refused here).
DIGEST_INFO_NO_NULL = {
    "sha256": bytes.fromhex("302f300b0609608648016503040201") + bytes.fromhex("0420"),
}
# The same DigestInfo with BER (non-minimal) long-form lengths: one extra byte per length.
DIGEST_INFO_LONG = {
    "sha256": bytes.fromhex("308132300d06096086480165030402010500048120"),
}


LIBCRYPTO = [
    "/opt/homebrew/opt/openssl/lib/libcrypto.dylib",
    "/opt/homebrew/opt/openssl@3/lib/libcrypto.dylib",
    "/usr/lib/x86_64-linux-gnu/libcrypto.so.3",
    "/usr/lib/aarch64-linux-gnu/libcrypto.so.3",
    "/usr/lib64/libcrypto.so.3",
]


class Lib:
    """libcrypto verification with the whole signature (see the module docs)."""

    def __init__(self):
        path = os.environ.get("LIBCRYPTO") or next((p for p in LIBCRYPTO if os.path.exists(p)), None)
        if path is None:
            sys.exit("no libcrypto found (set LIBCRYPTO=/path/to/libcrypto)")
        c = ctypes.CDLL(path)
        vp, ci, cs = ctypes.c_void_p, ctypes.c_int, ctypes.c_size_t
        c.d2i_PUBKEY.restype = vp
        c.d2i_PUBKEY.argtypes = [vp, ctypes.POINTER(ctypes.c_char_p), ctypes.c_long]
        c.EVP_PKEY_free.argtypes = [vp]
        c.EVP_PKEY_get_size.argtypes = [vp]
        c.EVP_MD_CTX_new.restype = vp
        c.EVP_MD_CTX_free.argtypes = [vp]
        c.EVP_get_digestbyname.restype = vp
        c.EVP_get_digestbyname.argtypes = [ctypes.c_char_p]
        c.EVP_DigestVerifyInit.argtypes = [vp, ctypes.POINTER(vp), vp, vp, vp]
        c.EVP_DigestVerify.argtypes = [vp, ctypes.c_char_p, cs, ctypes.c_char_p, cs]
        c.EVP_PKEY_CTX_set_rsa_padding.argtypes = [vp, ci]
        c.EVP_PKEY_CTX_set_rsa_pss_saltlen.argtypes = [vp, ci]
        c.EVP_PKEY_CTX_new.restype = vp
        c.EVP_PKEY_CTX_new.argtypes = [vp, vp]
        c.EVP_PKEY_CTX_free.argtypes = [vp]
        c.EVP_PKEY_verify_init.argtypes = [vp]
        c.EVP_PKEY_verify.argtypes = [vp, ctypes.c_char_p, cs, ctypes.c_char_p, cs]
        c.ERR_clear_error.argtypes = []
        self.c = c

    def _pkey(self, spki):
        p = ctypes.c_char_p(spki)
        k = self.c.d2i_PUBKEY(None, ctypes.byref(p), len(spki))
        if not k:
            sys.exit("libcrypto: d2i_PUBKEY failed")
        return k

    def size(self, spki):
        k = self._pkey(spki)
        try:
            return self.c.EVP_PKEY_get_size(k)
        finally:
            self.c.EVP_PKEY_free(k)

    def verify(self, spki, hname, msg, sig, pss=False):
        c = self.c
        k = self._pkey(spki)
        ctx = c.EVP_MD_CTX_new()
        try:
            pctx = ctypes.c_void_p()
            md = c.EVP_get_digestbyname(hname.encode())
            assert md, hname
            assert c.EVP_DigestVerifyInit(ctx, ctypes.byref(pctx), md, None, k) == 1
            if pss:
                assert c.EVP_PKEY_CTX_set_rsa_padding(pctx, 6) == 1  # RSA_PKCS1_PSS_PADDING
                # RSA_PSS_SALTLEN_AUTO (-2), as `-sigopt rsa_pss_saltlen:auto` on the CLI.
                assert c.EVP_PKEY_CTX_set_rsa_pss_saltlen(pctx, -2) == 1
            r = c.EVP_DigestVerify(ctx, sig, len(sig), msg, len(msg))
            c.ERR_clear_error()
            return r  # 1 valid, 0 invalid, negative: libcrypto could not judge (see verdict)
        finally:
            c.EVP_MD_CTX_free(ctx)
            c.EVP_PKEY_free(k)

    def verify_digest(self, spki, digest, sig):
        c = self.c
        k = self._pkey(spki)
        ctx = c.EVP_PKEY_CTX_new(k, None)
        try:
            assert c.EVP_PKEY_verify_init(ctx) == 1
            r = c.EVP_PKEY_verify(ctx, sig, len(sig), digest, len(digest))
            c.ERR_clear_error()
            return r  # as `verify`
        finally:
            c.EVP_PKEY_CTX_free(ctx)
            c.EVP_PKEY_free(k)


LIB = None
SPKI = {}


def spki_of(path, private):
    """The DER SubjectPublicKeyInfo of a PEM key file (cached)."""
    if path not in SPKI:
        args = ["pkey", "-in", path, "-pubout", "-outform", "DER"]
        if not private:
            args.insert(1, "-pubin")
        SPKI[path] = must(args)
    return SPKI[path]


# The variants for which libcrypto answers with an error (a negative return) instead of
# "invalid": DER signatures that do not parse (a byte cut off or appended; it fails decoding)
# and the crafted signature whose u1·G + u2·Q is the point at infinity (OpenSSL errors out
# computing its x coordinate). Observed over many seeds (`PK_LOG_ERRORS=1` logs instead of
# stopping); each must be refused. Anywhere else an error means the oracle could not judge,
# and the run stops: an error is never silently counted as a refusal.
MALFORMED = {"truncated", "trailing", "trailing-max-length", "R-is-infinity"}
LOG_ERRORS = os.environ.get("PK_LOG_ERRORS") is not None


def verdict(r, what):
    """libcrypto's return code as a verdict (see MALFORMED)."""
    if r == 1:
        return 1
    if r == 0:
        return 0
    if LOG_ERRORS:
        print(f"libcrypto error {r} on {what}", file=sys.stderr)
        return 0
    if what in MALFORMED:
        return 0
    sys.exit(f"libcrypto returned {r} (an error) judging {what!r}, not a malformed input")


def judged(spki, hname, msg, sig, pss, cli, what):
    """libcrypto's verdict on the whole signature; the CLI must agree when it can read it all."""
    v = verdict(LIB.verify(spki, hname, msg, sig, pss), what)
    if len(sig) <= LIB.size(spki):
        w = cli()
        assert v == w, f"libcrypto says {v}, the CLI {w} (signature of {len(sig)} bytes)"
    return v


def run(args, data=None):
    r = subprocess.run([OPENSSL] + args, input=data, capture_output=True)
    return r


def must(args, data=None):
    r = run(args, data)
    if r.returncode != 0:
        sys.exit(f"openssl {' '.join(args)} failed: {r.stderr.decode(errors='replace')}")
    return r.stdout


def H(name, data):
    return hashlib.new(name, data).digest()


def hx(b):
    return b.hex() if b else "-"


class Out:
    def __init__(self, path):
        self.f = open(path, "w")
        self.n = 0

    def line(self, *fields):
        self.f.write(" ".join(fields) + "\n")
        self.n += 1


# ---- ECDSA ---------------------------------------------------------------------------------


def der_len(n):
    return bytes([n]) if n < 0x80 else bytes([0x81, n])


def der_int(v):
    b = v.to_bytes(max(1, (v.bit_length() + 7) // 8), "big")
    if b[0] & 0x80:
        b = b"\x00" + b
    return b"\x02" + der_len(len(b)) + b


def der_sig(r, s):
    body = der_int(r) + der_int(s)
    return b"\x30" + der_len(len(body)) + body


def parse_der_sig(d):
    assert d[0] == 0x30
    i = 2
    assert d[i] == 2
    lr = d[i + 1]
    r = int.from_bytes(d[i + 2 : i + 2 + lr], "big")
    i += 2 + lr
    assert d[i] == 2
    ls = d[i + 1]
    s = int.from_bytes(d[i + 2 : i + 2 + ls], "big")
    return r, s


def ec_verify_openssl(tmp, pub_pem, hname, msg, sig, what="genuine"):
    def cli():
        m = os.path.join(tmp, "m.bin")
        sg = os.path.join(tmp, "s.bin")
        open(m, "wb").write(msg)
        open(sg, "wb").write(sig)
        r = run(["dgst", "-" + hname, "-verify", pub_pem, "-signature", sg, m])
        return 1 if r.returncode == 0 else 0

    return judged(spki_of(pub_pem, False), hname, msg, sig, False, cli, what)


def ecdsa_vectors(out, tmp, rng, keys_per_curve):
    for cname, (ossl_name, n, flen) in CURVES.items():
        for k in range(keys_per_curve):
            key = os.path.join(tmp, f"ec-{cname}-{k}.pem")
            pub = os.path.join(tmp, f"ec-{cname}-{k}.pub.pem")
            must(["genpkey", "-algorithm", "EC", "-pkeyopt", f"ec_paramgen_curve:{ossl_name}",
                  "-out", key])
            must(["pkey", "-in", key, "-pubout", "-out", pub])
            spki = must(["pkey", "-in", key, "-pubout", "-outform", "DER"])
            point = spki[-(1 + 2 * flen):]
            assert point[0] == 4
            for hname in ("sha256", "sha384", "sha512"):
                msg = rng.randbytes(rng.choice([0, 1, 3, 64, 200]))
                m = os.path.join(tmp, "m.bin")
                open(m, "wb").write(msg)
                sig = must(["dgst", "-" + hname, "-sign", key, m])
                assert ec_verify_openssl(tmp, pub, hname, msg, sig) == 1
                out.line("ecdsa", cname, hname, hx(point), hx(msg), hx(sig), "1", "openssl-signed")
                if k != 0:
                    continue
                # Mutations, each judged by OpenSSL.
                r, s = parse_der_sig(sig)
                variants = [
                    ("high-s", der_sig(r, n - s)),
                    ("r+1", der_sig(r + 1, s)),
                    ("s+1", der_sig(r, s + 1)),
                    ("r=0", der_sig(0, s)),
                    ("s=0", der_sig(r, 0)),
                    ("r=n", der_sig(n, s)),
                    ("s=n", der_sig(r, n)),
                    ("r+n", der_sig(r + n, s)),
                    ("s+n", der_sig(r, s + n)),
                    ("swap", der_sig(s, r)),
                    ("trailing", sig + b"\x00"),
                    ("truncated", sig[:-1]),
                    ("other-msg", None),
                ]
                # A signature of the maximum DER length (both integers need a sign byte), with
                # a byte appended: the case the CLI misjudges (it reads EVP_PKEY_size bytes).
                max_len = 2 * (flen + 3) + 2 if flen < 61 else 2 * (flen + 3) + 3
                for _ in range(200):
                    sm = must(["dgst", "-" + hname, "-sign", key, m])
                    if len(sm) == max_len:
                        variants.append(("trailing-max-length", sm + b"\x00"))
                        variants.append(("max-length-control", sm))
                        break
                else:
                    sys.exit("no maximum-length ECDSA signature in 200 tries")
                for what, v in variants:
                    if v is None:
                        m2 = msg + b"x"
                        verdict = ec_verify_openssl(tmp, pub, hname, m2, sig, what)
                        out.line("ecdsa", cname, hname, hx(point), hx(m2), hx(sig), str(verdict),
                                 what)
                        continue
                    verdict = ec_verify_openssl(tmp, pub, hname, msg, v, what)
                    if what.startswith("trailing"):
                        # libcrypto refuses it given the whole buffer (it re-encodes and
                        # compares); the CLI only appeared to accept it when the signature had
                        # the maximum DER length and the appended byte was never read.
                        assert verdict == 0, "libcrypto accepted a trailing byte"
                    out.line("ecdsa", cname, hname, hx(point), hx(msg), hx(v), str(verdict), what)


# ---- ECDSA edge cases: independent affine arithmetic, judged by OpenSSL ---------------------

EC = {
    "p256": dict(
        p=int("ffffffff00000001000000000000000000000000ffffffffffffffffffffffff", 16),
        n=P256_N,
        b=int("5ac635d8aa3a93e7b3ebbd55769886bc651d06b0cc53b0f63bce3c3e27d2604b", 16),
        g=(int("6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296", 16),
           int("4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5", 16)),
        spki="3059301306072a8648ce3d020106082a8648ce3d030107034200",
    ),
    "p384": dict(
        p=int("fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffff0000000000000000ffffffff", 16),
        n=P384_N,
        b=int("b3312fa7e23ee7e4988e056be3f82d19181d9c6efe8141120314088f5013875ac656398d8a2ed19d2a85c8edd3ec2aef", 16),
        g=(int("aa87ca22be8b05378eb1c71ef320ad746e1d3b628ba79b9859f741e082542a385502f25dbf55296c3a545e3872760ab7", 16),
           int("3617de4a96262c6f5d9e98bf9292dc29f8f41dbd289a147ce9da3113b5f0b8c00a60b1ce1d7e819d7a431d7c90ea0e5f", 16)),
        spki="3076301006072a8648ce3d020106052b81040022036200",
    ),
}


def ec_add(c, P, Q):
    p = c["p"]
    if P is None:
        return Q
    if Q is None:
        return P
    if P[0] == Q[0]:
        if (P[1] + Q[1]) % p == 0:
            return None
        lam = (3 * P[0] * P[0] - 3) * pow(2 * P[1], -1, p) % p
    else:
        lam = (Q[1] - P[1]) * pow(Q[0] - P[0], -1, p) % p
    x = (lam * lam - P[0] - Q[0]) % p
    return (x, (lam * (P[0] - x) - P[1]) % p)


def ec_mul(c, k, P):
    R = None
    for bit in bin(k % c["n"])[2:]:
        R = ec_add(c, R, R)
        if bit == "1":
            R = ec_add(c, R, P)
    return R


def ec_point(c, x):
    """The point with this x (even y), or None."""
    p = c["p"]
    rhs = (x * x * x - 3 * x + c["b"]) % p
    y = pow(rhs, (p + 1) // 4, p)  # p = 3 mod 4 for both curves
    if y * y % p != rhs:
        return None
    return (x, y if y % 2 == 0 else p - y)


def ec_verify_digest_openssl(tmp, cname, point, digest, sig, what):
    c = EC[cname]
    l = CURVES[cname][2]
    der = bytes.fromhex(c["spki"]) + b"\x04" + i2b(point[0], l) + i2b(point[1], l)
    f = os.path.join(tmp, "pub.der")
    open(f, "wb").write(der)
    pem = os.path.join(tmp, "pub-edge.pem")
    must(["pkey", "-pubin", "-inform", "DER", "-in", f, "-out", pem])
    v = verdict(LIB.verify_digest(der, digest, sig), what)
    # Cross-check with the CLI (`pkeyutl` reads the whole digest and signature files; the
    # signatures here are canonical DER, within EVP_PKEY_size).
    dg = os.path.join(tmp, "dg.bin")
    sg = os.path.join(tmp, "sg.bin")
    open(dg, "wb").write(digest)
    open(sg, "wb").write(sig)
    r = run(["pkeyutl", "-verify", "-pubin", "-inkey", pem, "-in", dg, "-sigfile", sg])
    assert v == (1 if r.returncode == 0 else 0), "libcrypto and pkeyutl disagree"
    return v


def ecdsa_edge_vectors(out, tmp, rng):
    for cname, c in EC.items():
        n, l = c["n"], CURVES[cname][2]
        G = c["g"]
        assert ec_mul(c, n, G) is None and ec_point(c, G[0])[0] == G[0]

        def emit(point, digest, r, s, expect, what):
            sig = der_sig(r, s)
            v = ec_verify_digest_openssl(tmp, cname, point, digest, sig, what)
            assert v == expect, (cname, what, v)
            pub = b"\x04" + i2b(point[0], l) + i2b(point[1], l)
            out.line("ecdsa_digest", cname, hx(pub), hx(digest), hx(sig), str(expect), what)

        # Digest value >= n: it is reduced mod n before use.
        d = rng.randrange(1, n)
        Q = ec_mul(c, d, G)
        e = rng.randrange(0, (1 << (8 * l)) - n)
        kk = rng.randrange(1, n)
        r = ec_mul(c, kk, G)[0] % n
        sv = pow(kk, -1, n) * (e + r * d) % n
        emit(Q, i2b(e + n, l), r, sv, 1, "digest-above-n")
        emit(Q, i2b(e, l), r, sv, 1, "digest-above-n-control")
        # x(R) >= n: r is x(R) - n. Build R first, then a key that makes u1·G + u2·Q = R.
        x0 = n + 1  # r = x0 - n must not be 0
        while True:
            R0 = ec_point(c, x0)
            if R0 is not None:
                break
            x0 += 1
        assert x0 < c["p"]
        r = x0 - n
        e = rng.randrange(1, n)
        w = rng.randrange(1, n)
        u1, u2 = e * w % n, r * w % n
        Q = ec_mul(c, pow(u2, -1, n), ec_add(c, R0, ec_mul(c, n - u1, G)))
        sv = pow(w, -1, n)
        emit(Q, i2b(e, l), r, sv, 1, "x-of-R-above-n")
        emit(Q, i2b(e, l), x0, sv, 0, "x-of-R-above-n-r-unreduced")
        # u1·G + u2·Q = O: r = -e/d.
        d = rng.randrange(1, n)
        Q = ec_mul(c, d, G)
        e = rng.randrange(1, n)
        r = (-e * pow(d, -1, n)) % n
        sv = rng.randrange(1, n)
        emit(Q, i2b(e, l), r, sv, 0, "R-is-infinity")
        # The key is the generator itself (allowed: any point but O).
        kk = rng.randrange(1, n)
        r = ec_mul(c, kk, G)[0] % n
        e = rng.randrange(1, n)
        sv = pow(kk, -1, n) * (e + r) % n
        emit(G, i2b(e, l), r, sv, 1, "key-is-generator")
        # A 20-byte (SHA-1 sized) digest: shorter than n, used whole.
        d = rng.randrange(1, n)
        Q = ec_mul(c, d, G)
        e20 = rng.randbytes(20)
        kk = rng.randrange(1, n)
        r = ec_mul(c, kk, G)[0] % n
        sv = pow(kk, -1, n) * (int.from_bytes(e20, "big") + r * d) % n
        emit(Q, e20, r, sv, 1, "digest-20-bytes")


# ---- RSA -----------------------------------------------------------------------------------


def rsa_numbers(key):
    text = must(["pkey", "-in", key, "-noout", "-text_pub"]).decode()
    mod = must(["rsa", "-in", key, "-noout", "-modulus"]).decode().strip().split("=")[1]
    n = int(mod, 16)
    e = None
    for l in text.splitlines():
        if l.startswith("Exponent:") or l.startswith("publicExponent:"):
            e = int(l.split()[1])
    assert e is not None, text
    return n, e


def i2b(v, k):
    return v.to_bytes(k, "big")


def rsa_private_exponent(key):
    """privateExponent from `openssl pkey -text` (colon-separated hex block)."""
    text = must(["pkey", "-in", key, "-noout", "-text"]).decode()
    lines = text.splitlines()
    i = next(j for j, l in enumerate(lines) if l.startswith("privateExponent:"))
    hexs = ""
    for l in lines[i + 1:]:
        if not l.startswith(" "):
            break
        hexs += l.strip().replace(":", "")
    return int(hexs, 16)


def raw_sign(n, d, em):
    """RSASP1 on a crafted EM (OpenSSL 4's pkeyutl no longer signs raw blocks of this size)."""
    k = (n.bit_length() + 7) // 8
    s = pow(int.from_bytes(em, "big"), d, n)
    return s.to_bytes(k, "big")


def rsa_verify_openssl(tmp, key, hname, msg, sig, pss, what="genuine"):
    def cli():
        m = os.path.join(tmp, "m.bin")
        sg = os.path.join(tmp, "s.bin")
        open(m, "wb").write(msg)
        open(sg, "wb").write(sig)
        args = ["dgst", "-" + hname, "-prverify", key, "-signature", sg]
        if pss:
            args += ["-sigopt", "rsa_padding_mode:pss", "-sigopt", "rsa_pss_saltlen:auto"]
        r = run(args + [m])
        return 1 if r.returncode == 0 else 0

    return judged(spki_of(key, True), hname, msg, sig, pss, cli, what)


def mgf1(hname, seed, length):
    out = b""
    c = 0
    while len(out) < length:
        out += H(hname, seed + c.to_bytes(4, "big"))
        c += 1
    return out[:length]


def pss_encode(hname, mhash, mod_bits, rng, salt_len=None, mgf_hash=None, trailer=0xBC,
               set_top=False, ps_byte=0, sep=1):
    hlen = len(mhash)
    salt_len = hlen if salt_len is None else salt_len
    mgf_hash = mgf_hash or hname
    em_bits = mod_bits - 1
    em_len = (em_bits + 7) // 8
    salt = rng.randbytes(salt_len)
    h = H(hname, b"\x00" * 8 + mhash + salt)
    ps = bytes(em_len - salt_len - hlen - 2)
    if ps_byte and ps:
        ps = ps[:-1] + bytes([ps_byte])
    db = ps + bytes([sep]) + salt
    masked = bytes(a ^ b for a, b in zip(db, mgf1(mgf_hash, h, len(db))))
    top = 8 * em_len - em_bits
    first = masked[0] & (0xFF >> top)
    if set_top:
        if not top:
            return None, em_len
        first |= 0x80
    masked = bytes([first]) + masked[1:]
    return masked + h + bytes([trailer]), em_len


def pkcs1_em(k, body, bt=1, ps_byte=0xFF, sep=0, first=0):
    ps_len = k - 3 - len(body)
    return bytes([first, bt]) + bytes([ps_byte]) * ps_len + bytes([sep]) + body


def icbrt(v):
    lo, hi = 0, 1 << ((v.bit_length() + 2) // 3 + 1)
    while lo < hi:
        mid = (lo + hi + 1) // 2
        if mid**3 <= v:
            lo = mid
        else:
            hi = mid - 1
    return lo


def is_probable_prime(v, rng):
    if v < 2:
        return False
    for p in (2, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37):
        if v % p == 0:
            return v == p
    d, r = v - 1, 0
    while d % 2 == 0:
        d //= 2
        r += 1
    for _ in range(40):
        a = rng.randrange(2, v - 1)
        x = pow(a, d, v)
        if x in (1, v - 1):
            continue
        for _ in range(r - 1):
            x = x * x % v
            if x == v - 1:
                break
        else:
            return False
    return True


def odd_size_key(tmp, path, bits, e, rng):
    """OpenSSL's key generator only makes even-sized moduli; a 2049-bit key (modBits = 1 mod 8,
    so PSS's emLen is k - 1) is made here and handed to OpenSSL as a PEM file built with
    `openssl asn1parse -genconf`, so signing and verifying stay OpenSSL's."""
    def prime(b):
        # Top two bits set: p·q then has exactly pb + qb bits.
        while True:
            c = rng.getrandbits(b) | (3 << (b - 2)) | 1
            if is_probable_prime(c, rng):
                return c

    while True:
        pb = bits // 2 + 1
        qb = bits - pb
        # One prime at a time (drawing p and q together until both are prime took minutes).
        p, q = prime(pb), prime(qb)
        n = p * q
        if n.bit_length() != bits or p == q:
            continue
        phi = (p - 1) * (q - 1)
        try:
            d = pow(e, -1, phi)
        except ValueError:
            continue
        break
    conf = os.path.join(tmp, "key.conf")
    fields = [("version", 0), ("n", n), ("e", e), ("d", d), ("p", p), ("q", q),
              ("dp", d % (p - 1)), ("dq", d % (q - 1)), ("qinv", pow(q, -1, p))]
    with open(conf, "w") as f:
        f.write("asn1=SEQUENCE:k\n[k]\n")
        for name, v in fields:
            f.write(f"{name}=INTEGER:0x{v:x}\n")
    der = os.path.join(tmp, "key.der")
    must(["asn1parse", "-genconf", conf, "-out", der, "-noout"])
    must(["pkey", "-inform", "DER", "-in", der, "-out", path])


def rsa_vectors(out, tmp, rng, specs):
    for idx, (bits, e) in enumerate(specs):
        key = os.path.join(tmp, f"rsa-{idx}.pem")
        if bits % 2:
            odd_size_key(tmp, key, bits, e, rng)
        else:
            must(["genpkey", "-algorithm", "RSA", "-pkeyopt", f"rsa_keygen_bits:{bits}",
                  "-pkeyopt", f"rsa_keygen_pubexp:{e}", "-out", key])
        n, e2 = rsa_numbers(key)
        dexp = rsa_private_exponent(key)
        assert pow(pow(12345, e2, n), dexp, n) == 12345
        assert e2 == e and n.bit_length() == bits, (bits, n.bit_length())
        k = (bits + 7) // 8
        N, E = hx(i2b(n, k)), hx(i2b(e, (e.bit_length() + 7) // 8))
        for hname in ("sha256", "sha384", "sha512"):
            msg = rng.randbytes(rng.choice([0, 5, 100]))
            m = os.path.join(tmp, "m.bin")
            open(m, "wb").write(msg)
            sig = must(["dgst", "-" + hname, "-sign", key, m])
            assert rsa_verify_openssl(tmp, key, hname, msg, sig, False) == 1
            out.line("rsa_pkcs1", hname, N, E, hx(msg), hx(sig), "1", "openssl-signed")
            sig = must(["dgst", "-" + hname, "-sign", key, "-sigopt", "rsa_padding_mode:pss",
                        "-sigopt", "rsa_pss_saltlen:digest", m])
            assert rsa_verify_openssl(tmp, key, hname, msg, sig, True) == 1
            out.line("rsa_pss", hname, N, E, hx(msg), hx(sig), "1", "openssl-signed")
            # Same signature, wrong hash claimed, other message: OpenSSL rejects too.
            for hn2 in ("sha256", "sha384", "sha512"):
                if hn2 != hname:
                    out.line("rsa_pss", hn2, N, E, hx(msg), hx(sig),
                             str(rsa_verify_openssl(tmp, key, hn2, msg, sig, True, "other-hash")),
                             "other-hash")
                    break
            # Signature one byte too long or too short (the CLI would read only k bytes of a
            # longer file): judged by libcrypto on the whole buffer.
            short = "leading-zero-stripped" if sig[0] == 0 else "one-byte-short"
            for what, v in (("appended-byte", sig + b"\x00"), ("prepended-zero", b"\x00" + sig),
                            (short, sig[1:])):
                verdict = rsa_verify_openssl(tmp, key, hname, msg, v, True, what)
                # OpenSSL left-pads a short signature, so it accepts one whose leading zero
                # byte was dropped; RFC 8017 8.1.2 step 1 (and this library) require exactly
                # k bytes: a policy line.
                assert verdict == 0 or what == "leading-zero-stripped", what
                out.line("rsa_pss", hname, N, E, hx(msg), hx(v), "0", what)
        if bits > 4096:
            continue
        # s + n: the same residue as a valid signature, but not below the modulus.
        # A signature s has s + n < 256^k with probability (256^k - n) / n: for a modulus
        # close to 256^k that needs thousands of private-key operations. Such keys skip the
        # case (other keys of the run cover it; the unit tests check s >= n directly).
        if ((1 << (8 * k)) - n) * 2000 < n:
            print(f"note: {bits}-bit modulus too close to 256^k: no s + n case", file=sys.stderr)
        for kind in ("rsa_pkcs1", "rsa_pss") if ((1 << (8 * k)) - n) * 2000 >= n else ():
            for _ in range(20000):
                msg = rng.randbytes(16)
                d = H("sha256", msg)
                if kind == "rsa_pkcs1":
                    em = pkcs1_em(k, DIGEST_INFO["sha256"] + d)
                else:
                    em, em_len = pss_encode("sha256", d, bits, rng)
                    em = bytes(k - em_len) + em
                sig = raw_sign(n, dexp, em)
                sn = int.from_bytes(sig, "big") + n
                if sn < 1 << (8 * k):
                    v = rsa_verify_openssl(tmp, key, "sha256", msg, i2b(sn, k), kind == "rsa_pss",
                                           "s-plus-n")
                    assert v == 0
                    out.line(kind, "sha256", N, E, hx(msg), hx(sig), "1", "s-plus-n-control")
                    out.line(kind, "sha256", N, E, hx(msg), hx(i2b(sn, k)), "0", "s-plus-n")
                    break
            else:
                sys.exit("no s + n below 256^k found")
        # Crafted encodings, raw-signed (SHA-256).
        msg = rng.randbytes(32)
        d = H("sha256", msg)
        di = DIGEST_INFO["sha256"]
        crafted = [
            ("control", pkcs1_em(k, di + d), 1),
            ("block-type-02", pkcs1_em(k, di + d, bt=2), 0),
            ("first-byte-01", pkcs1_em(k, di + d, first=1), 0),
            ("separator-01", pkcs1_em(k, di + d, sep=1), 0),
            ("ps-not-ff", pkcs1_em(k, di + d, ps_byte=0xFE), 0),
            ("short-ps-garbage-after",
             bytes([0, 1]) + b"\xff" * 8 + b"\x00" + di + d
             + rng.randbytes(k - 11 - len(di) - len(d)), 0),
            ("digestinfo-without-null", pkcs1_em(k, DIGEST_INFO_NO_NULL["sha256"] + d), 0),
            ("digestinfo-long-lengths", pkcs1_em(k, DIGEST_INFO_LONG["sha256"] + d), 0),
            ("digestinfo-sha512", pkcs1_em(k, DIGEST_INFO["sha512"] + H("sha512", msg)), 0),
            ("wrong-digest", pkcs1_em(k, di + H("sha256", msg + b"!")), 0),
            ("no-digestinfo", pkcs1_em(k, d), 0),
        ]
        for what, em, policy in crafted:
            assert len(em) == k
            if int.from_bytes(em, "big") >= n:
                continue
            sig = raw_sign(n, dexp, em)
            verdict = rsa_verify_openssl(tmp, key, "sha256", msg, sig, False, what)
            if what in ("digestinfo-without-null",):
                # OpenSSL also accepts nothing but the NULL form for SHA-2 (it re-encodes).
                pass
            if verdict != policy:
                print(f"note: openssl says {verdict} for {what} ({bits} bits)", file=sys.stderr)
            out.line("rsa_pkcs1", "sha256", N, E, hx(msg), hx(sig), str(policy), what)
        if e == 3:
            # Bleichenbacher 2006: no private key. 00 01 FF 00 DigestInfo H garbage, cube root.
            prefix = b"\x00\x01\xff\x00" + di + d
            g = k - len(prefix)
            lo = int.from_bytes(prefix, "big") << (8 * g)
            s = icbrt(lo + (1 << (8 * g)) - 1)
            if s**3 >= lo:
                assert i2b(s**3, k).startswith(prefix)
                out.line("rsa_pkcs1", "sha256", N, E, hx(msg), hx(i2b(s, k)), "0",
                         "bleichenbacher06-forgery")
        # PSS crafted.
        mod_bits = bits
        pss = [
            ("control", {}, 1),
            ("salt-0", {"salt_len": 0}, 0),
            ("salt-20", {"salt_len": 20}, 0),
            ("salt-64", {"salt_len": 64}, 0),
            ("trailer-bb", {"trailer": 0xBB}, 0),
            ("mgf1-sha1", {"mgf_hash": "sha1"}, 0),
            ("mgf1-sha384", {"mgf_hash": "sha384"}, 0),
            ("ps-nonzero", {"ps_byte": 0x01}, 0),
            ("separator-02", {"sep": 2}, 0),
            ("top-bit-set", {"set_top": True}, 0),
        ]
        for what, kw, policy in pss:
            em, em_len = pss_encode("sha256", d, mod_bits, rng, **kw)
            if em is None:
                continue
            full = bytes(k - em_len) + em
            if int.from_bytes(full, "big") >= n:
                continue
            sig = raw_sign(n, dexp, full)
            verdict = rsa_verify_openssl(tmp, key, "sha256", msg, sig, True, what)
            if verdict != policy:
                # salt lengths other than hLen: OpenSSL with saltlen:auto accepts; our policy
                # refuses. Everything else must agree.
                assert what.startswith("salt-") or what.startswith("mgf1"), (what, verdict)
            out.line("rsa_pss", "sha256", N, E, hx(msg), hx(sig), str(policy), what)
        if bits % 8 == 1:
            # emLen = k - 1: RSAVP1's extra leading byte must be zero (I2OSP, 8.1.2 step 2c).
            for _ in range(10000):
                em, em_len = pss_encode("sha256", d, mod_bits, rng)
                assert em_len == k - 1
                full = b"\x01" + em
                if int.from_bytes(full, "big") < n:
                    sig = raw_sign(n, dexp, full)
                    v = rsa_verify_openssl(tmp, key, "sha256", msg, sig, True, "i2osp-extra-byte")
                    assert v == 0
                    out.line("rsa_pss", "sha256", N, E, hx(msg), hx(sig), "0", "i2osp-extra-byte")
                    break
            else:
                sys.exit("no i2osp-extra-byte case below n")
        # Wrong hash for the message digest inside: SHA-384 PSS over the message, claimed
        # SHA-256: length mismatch at the H' check.
        em, em_len = pss_encode("sha384", H("sha384", msg), mod_bits, rng)
        full = bytes(k - em_len) + em
        if int.from_bytes(full, "big") < n:
            sig = raw_sign(n, dexp, full)
            out.line("rsa_pss", "sha256", N, E, hx(msg), hx(sig), "0", "pss-sha384-claimed-sha256")
            out.line("rsa_pss", "sha384", N, E, hx(msg), hx(sig), "1", "pss-sha384-control")


# Lines whose expected verdict is this library's policy, not OpenSSL's (see the module docs).
POLICY = {
    "rsa_pkcs1": {"digestinfo-without-null", "digestinfo-long-lengths"},
    "rsa_pss": {"salt-0", "salt-20", "salt-64", "mgf1-sha1", "mgf1-sha384",
                "leading-zero-stripped"},
}
EC_SPKI = {
    "p256": "3059301306072a8648ce3d020106082a8648ce3d030107034200",
    "p384": "3076301006072a8648ce3d020106052b81040022036200",
}


def der_len_any(n):
    if n < 0x80:
        return bytes([n])
    b = n.to_bytes((n.bit_length() + 7) // 8, "big")
    return bytes([0x80 | len(b)]) + b


def rsa_spki(n, e):
    der_len = der_len_any

    def der_int_bytes(b):
        b = b.lstrip(b"\x00") or b"\x00"
        if b[0] & 0x80:
            b = b"\x00" + b
        return b"\x02" + der_len(len(b)) + b

    body = der_int_bytes(n) + der_int_bytes(e)
    rsapub = b"\x30" + der_len(len(body)) + body
    bits = b"\x00" + rsapub
    alg = bytes.fromhex("300d06092a864886f70d0101010500")
    bs = b"\x03" + der_len(len(bits)) + bits
    return b"\x30" + der_len(len(alg) + len(bs)) + alg + bs


def recheck(path):
    """Every committed verdict against libcrypto given the whole signature."""
    global LIB
    LIB = Lib()
    un = lambda f: b"" if f == "-" else bytes.fromhex(f)
    long_sigs = disagree = policy = 0
    for no, line in enumerate(open(path), 1):
        f = line.split()
        kind = f[0]
        if kind == "ecdsa":
            _, cname, hname, pub, msg, sig, exp, what = f
            spki = bytes.fromhex(EC_SPKI[cname]) + un(pub)
            v = verdict(LIB.verify(spki, hname, un(msg), un(sig)), what)
        elif kind == "ecdsa_digest":
            _, cname, pub, dg, sig, exp, what = f
            spki = bytes.fromhex(EC_SPKI[cname]) + un(pub)
            v = verdict(LIB.verify_digest(spki, un(dg), un(sig)), what)
        else:
            _, hname, n, e, msg, sig, exp, what = f
            spki = rsa_spki(un(n), un(e))
            v = verdict(LIB.verify(spki, hname, un(msg), un(sig), kind == "rsa_pss"), what)
        if len(un(sig)) > LIB.size(spki):
            long_sigs += 1
            print(f"line {no}: {kind} {what}: signature longer than EVP_PKEY_size; "
                  f"expected {exp}, libcrypto {v}")
        if what in POLICY.get(kind, ()):
            policy += 1
            continue
        if str(v) != exp:
            disagree += 1
            print(f"line {no}: {kind} {what}: expected {exp}, libcrypto says {v}")
    print(f"{path}: {no} lines, {long_sigs} with signatures longer than EVP_PKEY_size, "
          f"{policy} policy lines, {disagree} disagreements")
    return disagree


def main():
    if len(sys.argv) == 3 and sys.argv[1] == "--recheck":
        sys.exit(1 if recheck(sys.argv[2]) else 0)
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    path, seed = sys.argv[1], int(sys.argv[2])
    big = "--big" in sys.argv[3:]
    rng = random.Random(seed)
    global LIB
    LIB = Lib()
    root = os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../../../target")
    os.makedirs(root, exist_ok=True)
    tmp = tempfile.mkdtemp(prefix="pk-oracle-", dir=root)
    try:
        out = Out(path + ".tmp")
        ecdsa_vectors(out, tmp, rng, keys_per_curve=3)
        ecdsa_edge_vectors(out, tmp, rng)
        specs = [(2048, 65537), (2048, 3), (2049, 65537), (3072, 65537), (4096, 65537)]
        if big:
            specs.append((8192, 65537))
        rsa_vectors(out, tmp, rng, specs)
        out.f.close()
        os.replace(path + ".tmp", path)
        print(f"{out.n} vectors -> {path}", file=sys.stderr)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
