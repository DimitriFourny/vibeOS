#!/usr/bin/env python3
"""Throw-away X.509 test corpus for vibe-tls, built with the host's OpenSSL.

    python3 -I libs/tls/tests/x509/gen_corpus.py corpus OUTDIR   # the path-validation cases
    python3 -I libs/tls/tests/x509/gen_corpus.py server OUTDIR   # certificates for TLS servers

Certificates are assembled here from their ASN.1 definitions (RFC 5280) by a small DER
writer, so every odd case (v1 intermediates, unknown critical extensions, explicit DEFAULT
values, name constraints of any form, SHA-1 signatures, ...) can be made; keys come from
`openssl genpkey` and every signature from `openssl dgst -sign` / `pkeyutl -sign`.

corpus: OUTDIR/certs/<name>.der and OUTDIR/manifest.txt, one case per line:
    <case> <server name> <now (unix)> <expected> <chain: leaf,rest...> <anchors>
`expected` is `ok` or a `CertError` variant name. Each case is also given to
`openssl verify` (-x509_strict, -purpose sslserver, -auth_level 2) and the script checks
that OpenSSL accepts exactly the cases we accept, except the documented policy differences
in OPENSSL_DIFFERS. Validity is fixed (2025..2060, `now` = 2030-01-01) so the committed
copy stays valid.

server: OUTDIR/server/ca.pem (+ ca.der), <kind>.pem (leaf + intermediate) and <kind>.key for
kind in rsa2048, p256, p384, ed25519, plus expired, wronghost, untrusted; valid from a day
ago for ten years. Private keys are written only under OUTDIR (keep it under target/).
"""

import base64
import hashlib
import datetime
import ipaddress
import os
import subprocess
import sys
import tempfile

OPENSSL = os.environ.get("OPENSSL", "/opt/homebrew/bin/openssl")

# ---- DER writer ---------------------------------------------------------------------------


def tlv(tag, content):
    n = len(content)
    if n < 0x80:
        ln = bytes([n])
    else:
        b = n.to_bytes((n.bit_length() + 7) // 8, "big")
        ln = bytes([0x80 | len(b)]) + b
    return bytes([tag]) + ln + content


def seq(*items):
    return tlv(0x30, b"".join(items))


def set_(*items):
    return tlv(0x31, b"".join(items))


def integer(v):
    if v == 0:
        return tlv(0x02, b"\x00")
    b = v.to_bytes((v.bit_length() + 8) // 8, "big", signed=True)
    while len(b) > 1 and b[0] == 0 and b[1] < 0x80:
        b = b[1:]
    return tlv(0x02, b)


def oid(dotted):
    parts = [int(x) for x in dotted.split(".")]
    out = bytearray([40 * parts[0] + parts[1]])
    for p in parts[2:]:
        enc = [p & 0x7F]
        p >>= 7
        while p:
            enc.append(0x80 | (p & 0x7F))
            p >>= 7
        out += bytes(reversed(enc))
    return tlv(0x06, bytes(out))


def octets(b):
    return tlv(0x04, b)


def bits(b, unused=0):
    return tlv(0x03, bytes([unused]) + b)


def boolean(v):
    return tlv(0x01, b"\xff" if v else b"\x00")


NULL = tlv(0x05, b"")


def utf8(s):
    return tlv(0x0C, s.encode())


def ctx(n, content, constructed=True):
    return tlv((0xA0 if constructed else 0x80) | n, content)


def time_(t):
    d = datetime.datetime.fromtimestamp(t, datetime.timezone.utc)
    if d.year < 2050:
        return tlv(0x17, d.strftime("%y%m%d%H%M%SZ").encode())
    return tlv(0x18, d.strftime("%Y%m%d%H%M%SZ").encode())


def name(cn, org="vibe-tls test"):
    return seq(
        set_(seq(oid("2.5.4.10"), utf8(org))),
        set_(seq(oid("2.5.4.3"), utf8(cn))),
    )


def pem(der, label="CERTIFICATE"):
    b = base64.encodebytes(der).decode().replace("\n", "")
    lines = [b[i : i + 64] for i in range(0, len(b), 64)]
    return f"-----BEGIN {label}-----\n" + "\n".join(lines) + f"\n-----END {label}-----\n"


# ---- algorithms and keys ------------------------------------------------------------------

HASH_OID = {"sha256": "2.16.840.1.101.3.4.2.1", "sha384": "2.16.840.1.101.3.4.2.2",
            "sha512": "2.16.840.1.101.3.4.2.3"}
HLEN = {"sha256": 32, "sha384": 48, "sha512": 64}


def alg_id(alg):
    kind, h = alg
    if kind == "rsa":
        o = {"sha256": "1.2.840.113549.1.1.11", "sha384": "1.2.840.113549.1.1.12",
             "sha512": "1.2.840.113549.1.1.13", "sha1": "1.2.840.113549.1.1.5"}[h]
        return seq(oid(o), NULL)
    if kind == "pss":
        hid = seq(oid(HASH_OID[h]), NULL)
        params = seq(ctx(0, hid), ctx(1, seq(oid("1.2.840.113549.1.1.8"), hid)),
                     ctx(2, integer(HLEN[h])))
        return seq(oid("1.2.840.113549.1.1.10"), params)
    if kind == "ecdsa":
        o = {"sha256": "1.2.840.10045.4.3.2", "sha384": "1.2.840.10045.4.3.3",
             "sha512": "1.2.840.10045.4.3.4"}[h]
        return seq(oid(o))
    if kind == "ed25519":
        return seq(oid("1.3.101.112"))
    raise ValueError(alg)


def run(*args, stdin=None):
    return subprocess.run([OPENSSL, *args], input=stdin, capture_output=True, check=True).stdout


class Key:
    def __init__(self, workdir, label, kind):
        self.kind = kind
        self.path = os.path.join(workdir, "keys", label + ".key")
        os.makedirs(os.path.dirname(self.path), exist_ok=True)
        if kind.startswith("rsa"):
            run("genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:" + kind[3:],
                "-out", self.path)
        elif kind in ("p256", "p384"):
            curve = {"p256": "P-256", "p384": "P-384"}[kind]
            run("genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:" + curve,
                "-pkeyopt", "ec_param_enc:named_curve", "-out", self.path)
        elif kind == "ed25519":
            run("genpkey", "-algorithm", "ED25519", "-out", self.path)
        else:
            raise ValueError(kind)
        self.spki = run("pkey", "-in", self.path, "-pubout", "-outform", "DER")

    def default_alg(self):
        return {"p256": ("ecdsa", "sha256"), "p384": ("ecdsa", "sha384"),
                "ed25519": ("ed25519", None)}.get(self.kind, ("rsa", "sha256"))

    def sign(self, alg, data):
        kind, h = alg
        with tempfile.NamedTemporaryFile(delete=False) as f:
            f.write(data)
            tbs = f.name
        try:
            if kind == "ed25519":
                return run("pkeyutl", "-sign", "-inkey", self.path, "-rawin", "-in", tbs)
            args = ["dgst", "-" + h, "-sign", self.path]
            if kind == "pss":
                args += ["-sigopt", "rsa_padding_mode:pss", "-sigopt", "rsa_pss_saltlen:digest",
                         "-sigopt", "rsa_mgf1_md:" + h]
            return run(*args, tbs)
        finally:
            os.unlink(tbs)


# ---- extensions ---------------------------------------------------------------------------


def der_split(b):
    """(tag, contents, rest) of the first TLV (generator-side reader for our own output)."""
    tag, n = b[0], b[1]
    i = 2
    if n & 0x80:
        k = n & 0x7F
        n = int.from_bytes(b[2 : 2 + k], "big")
        i = 2 + k
    return tag, b[i : i + n], b[i + n :]


def key_id(spki):
    """RFC 5280 4.2.1.2 method 1: SHA-1 of the subjectPublicKey BIT STRING contents."""
    _, body, _ = der_split(spki)
    _, _, rest = der_split(body)  # skip the AlgorithmIdentifier
    _, bitstring, _ = der_split(rest)
    return hashlib.sha1(bitstring[1:]).digest()


def ext(o, value, critical=None):
    items = [oid(o)]
    if critical is not None:
        items.append(boolean(critical))
    items.append(octets(value))
    return seq(*items)


def bc(ca=True, path_len=None, critical=True, explicit_false=False):
    inner = b""
    if ca:
        inner += boolean(True)
    elif explicit_false:
        inner += boolean(False)
    if path_len is not None:
        inner += integer(path_len)
    return ext("2.5.29.19", seq(inner), critical or None)


def ku(*names, critical=True):
    order = ["digitalSignature", "nonRepudiation", "keyEncipherment", "dataEncipherment",
             "keyAgreement", "keyCertSign", "cRLSign", "encipherOnly", "decipherOnly"]
    v = 0
    top = 0
    for n in names:
        i = order.index(n)
        v |= 1 << (15 - i)
        top = max(top, i)
    nbytes = 1 if top < 8 else 2
    raw = v.to_bytes(2, "big")[:nbytes]
    unused = 0
    last = raw[-1]
    while unused < 8 and not (last >> unused) & 1:
        unused += 1
    return ext("2.5.29.15", bits(raw, unused), critical or None)


EKU = {"server": "1.3.6.1.5.5.7.3.1", "client": "1.3.6.1.5.5.7.3.2", "any": "2.5.29.37.0"}


def eku(*names):
    return ext("2.5.29.37", seq(*[oid(EKU[n]) for n in names]))


def general_name(kind, v):
    if kind == "dns":
        return tlv(0x82, v.encode())
    if kind == "ip":
        return tlv(0x87, ipaddress.ip_address(v).packed)
    if kind == "ipnet":
        net = ipaddress.ip_network(v)
        return tlv(0x87, net.network_address.packed + net.netmask.packed)
    if kind == "dir":
        return ctx(4, name(v))
    if kind == "email":
        return tlv(0x81, v.encode())
    if kind == "uri":
        return tlv(0x86, v.encode())
    raise ValueError(kind)


def san(*entries, dns=(), ip=()):
    items = [general_name("dns", d) for d in dns] + [general_name("ip", i) for i in ip]
    items += list(entries)
    return ext("2.5.29.17", seq(*items))


def nc(permitted=(), excluded=()):
    def subtrees(lst):
        return b"".join(seq(general_name(k, v)) for k, v in lst)
    inner = b""
    if permitted:
        inner += ctx(0, subtrees(permitted))
    if excluded:
        inner += ctx(1, subtrees(excluded))
    return ext("2.5.29.30", seq(inner), True)


UNKNOWN = "1.3.6.1.4.1.55555.1.1"

# ---- certificates -------------------------------------------------------------------------

T2025 = 1735689600
T2026 = 1767225600
T2040 = 2208988800
T2060 = 2840140800
NOW = 1893456000  # 2030-01-01


class Maker:
    def __init__(self, workdir):
        self.workdir = workdir
        self.keys = {}
        self.serial = 1000

    def key(self, label, kind):
        if label not in self.keys:
            self.keys[label] = Key(self.workdir, label, kind)
        return self.keys[label]

    def cert(self, subject, key, issuer=None, issuer_key=None, exts=(), alg=None,
             nb=T2025, na=T2060, version=3, mutate_tbs=None, mutate_sig=False, outer_alg=None,
             serial=None, version_field=None, tail=b"", ext_list=None, alg_bytes=None):
        """`version_field`, `tail` (raw fields after the key), `ext_list` (raw extensions
        field contents) and `alg_bytes` (the AlgorithmIdentifier written in both places)
        make malformed certificates; the signature is still genuine."""
        issuer = issuer or subject
        issuer_key = issuer_key or key
        alg = alg or issuer_key.default_alg()
        self.serial += 1
        fields = []
        if version_field is not None:
            fields.append(version_field)
        elif version == 3:
            fields.append(ctx(0, integer(2)))
        aid = alg_bytes or alg_id(alg)
        fields += [serial if serial is not None else integer(self.serial), aid, name(issuer),
                   seq(time_(nb), time_(na)), name(subject), key.spki, tail]
        if ext_list is not None:
            fields.append(ctx(3, ext_list))
        elif version == 3:
            ids = (ext("2.5.29.14", octets(key_id(key.spki))),
                   ext("2.5.29.35", seq(tlv(0x80, key_id(issuer_key.spki)))))
            fields.append(ctx(3, seq(*ids, *exts)))
        tbs = seq(*fields)
        sig = issuer_key.sign(alg, tbs)
        if mutate_tbs:
            tbs = mutate_tbs(tbs)
        if mutate_sig:
            sig = sig[:-1] + bytes([sig[-1] ^ 1])
        return seq(tbs, outer_alg or aid, bits(sig))


CA_EXTS = (bc(True), ku("keyCertSign", "cRLSign"))
LEAF_KU = ku("digitalSignature")


def leaf_exts(names=("tls.test",), ips=(), extra=(), with_ku=True):
    e = []
    if names or ips:
        e.append(san(dns=names, ip=ips))
    if with_ku:
        e.append(LEAF_KU)
    e.append(eku("server"))
    return tuple(e) + tuple(extra)


# OpenSSL accepts these and we refuse them (or the reverse), by documented policy.
OPENSSL_DIFFERS = {
    "leaf_is_ca": "a CA certificate as the server's own (webpki CaUsedAsEndEntity)",
    "oversize_san": "certificates above 16 KiB refused",
    "deep_chain": "paths above 8 certificates refused",
    "too_many_certs": "more than 10 certificates in a chain refused",
    "good_root_v1": "a v1 root is an anchor (RFC 5280 6.1.1(d), Go); -x509_strict refuses it",
    "wildcard_partial": "only whole-label wildcards (CA/B BR 7.1.4.2, webpki); OpenSSL allows f*",
    "leaf_ku_no_digsig": "TLS 1.3 needs digitalSignature when keyUsage is present (RFC 5280 "
                         "4.2.1.3); OpenSSL also accepts keyEncipherment for TLS 1.2 RSA",
    "nc_excluded_wildcard": "a wildcard that may stand for an excluded name is refused",
    "cross_expired_anchor": "path building backtracks past an expired anchor (Go, webpki)",
    "version_v4": "only v1 and v3 exist",
    "serial_21_bytes": "serial numbers of at most 20 octets (RFC 5280 4.1.2.2)",
    "too_many_extensions": "at most 128 extensions",
    "int_eku_any": "anyExtendedKeyUsage on an intermediate permits serverAuth (RFC 5280 "
                   "4.2.1.12; Go, Chromium); OpenSSL's purpose check refuses it",
    "root_eku_client": "an anchor's own EKU is not enforced: the store decides trust (webpki, "
                       "Mozilla); OpenSSL checks the anchor's purpose",
    "key_usage_unused_bits_set": "unused bits of a BIT STRING must be zero (X.690 11.2.1)",
    "san_ip_5_bytes": "iPAddress is 4 or 16 octets (RFC 5280 4.2.1.6)",
    "rsa_alg_with_garbage_params": "NULL parameters only",
    "ecdsa_alg_with_null": "parameters absent (RFC 5758 3.2)",
    "ed25519_alg_with_params": "parameters absent (RFC 8410 3)",
    "pss_explicit_trailer": "DEFAULT trailerField encoded (X.690 11.5)",
    "extra_v1": "a refused extra with the issuer's name is skipped and the search backtracks "
                "(webpki, Go); OpenSSL takes the first match",
    "extra_v2": "an unparsable extra (v2) is skipped; OpenSSL takes it and fails",
    "extra_unknown_critical": "a refused extra is skipped (backtracking); OpenSSL takes it",
    "nc_excluded_wildcard_base": "a constraint base that is not a host name fails closed; "
                                 "OpenSSL lets it exclude nothing",
}


def corpus(out):
    work = os.path.join(out, "work")
    m = Maker(work)
    certs = {}
    cases = []

    def put(n, der):
        certs[n] = der
        return n

    def case(cname, host, expect, chain, anchors, now=NOW):
        cases.append((cname, host, now, expect, chain, anchors))

    rsa_root = m.key("root_rsa", "rsa2048")
    root = put("root", m.cert("Root CA", rsa_root, exts=CA_EXTS))
    int_rsa = m.key("int_rsa", "rsa2048")
    int_ = put("int", m.cert("Intermediate RSA", int_rsa, "Root CA", rsa_root, exts=CA_EXTS))

    def leaf(n, key, iss="Intermediate RSA", ikey=int_rsa, **kw):
        exts = kw.pop("exts", leaf_exts())
        return put(n, m.cert(kw.pop("cn", "leaf " + n), key, iss, ikey, exts=exts, **kw))

    k_leaf = m.key("leaf_rsa", "rsa2048")
    k_p256 = m.key("leaf_p256", "p256")
    k_p384 = m.key("leaf_p384", "p384")
    k_ed = m.key("leaf_ed25519", "ed25519")

    # Good chains, every key and signature type.
    case("good_rsa2048", "tls.test", "ok", [leaf("l_rsa", k_leaf), int_], [root])
    for h in ("sha384", "sha512"):
        case(f"good_rsa_{h}", "tls.test", "ok",
             [leaf(f"l_rsa_{h}", k_leaf, alg=("rsa", h)), int_], [root])
    for h in ("sha256", "sha384", "sha512"):
        case(f"good_pss_{h}", "tls.test", "ok",
             [leaf(f"l_pss_{h}", k_p256, alg=("pss", h)), int_], [root])
    int4096_k = m.key("int_rsa4096", "rsa4096")
    int4096 = put("int4096", m.cert("Intermediate RSA4096", int4096_k, "Root CA", rsa_root,
                                    exts=CA_EXTS, alg=("rsa", "sha384")))
    case("good_rsa4096_int", "tls.test", "ok",
         [leaf("l_by4096", k_leaf, "Intermediate RSA4096", int4096_k), int4096], [root])
    int256_k = m.key("int_p256", "p256")
    int256 = put("int256", m.cert("Intermediate P256", int256_k, "Root CA", rsa_root,
                                  exts=CA_EXTS))
    case("good_p256", "tls.test", "ok",
         [leaf("l_p256", k_p256, "Intermediate P256", int256_k), int256], [root])
    case("good_p256_sha384", "tls.test", "ok",
         [leaf("l_p256_384", k_p384, "Intermediate P256", int256_k, alg=("ecdsa", "sha384")),
          int256], [root])
    int384_k = m.key("int_p384", "p384")
    int384 = put("int384", m.cert("Intermediate P384", int384_k, "Root CA", rsa_root,
                                  exts=CA_EXTS))
    case("good_p384", "tls.test", "ok",
         [leaf("l_p384", k_p384, "Intermediate P384", int384_k), int384], [root])
    case("good_p384_sha512", "tls.test", "ok",
         [leaf("l_p384_512", k_leaf, "Intermediate P384", int384_k,
               alg=("ecdsa", "sha512")), int384], [root])
    inted_k = m.key("int_ed25519", "ed25519")
    inted = put("inted", m.cert("Intermediate Ed25519", inted_k, "Root CA", rsa_root,
                                exts=CA_EXTS))
    case("good_ed25519", "tls.test", "ok",
         [leaf("l_ed", k_ed, "Intermediate Ed25519", inted_k), inted], [root])
    other_root_k = m.key("other_root", "p256")
    other_root = put("other_root", m.cert("Other Root", other_root_k, exts=CA_EXTS))
    case("good_extras_unordered", "tls.test", "ok",
         [leaf("l_rsa", k_leaf), other_root, int256, int_], [root, other_root])
    case("good_leaf_only_trusted_int", "tls.test", "ok", [leaf("l_rsa", k_leaf)], [int_, root])
    root_v1 = put("root_v1", m.cert("Root V1", m.key("root_v1", "rsa2048"), version=1))
    int_under_v1 = put("int_under_v1", m.cert("Intermediate RSA", int_rsa, "Root V1",
                                              m.keys["root_v1"], exts=CA_EXTS))
    case("good_root_v1", "tls.test", "ok", [leaf("l_rsa", k_leaf), int_under_v1], [root_v1])

    # Validity.
    case("leaf_expired", "tls.test", "Expired",
         [leaf("l_expired", k_leaf, nb=T2025, na=T2026), int_], [root])
    case("leaf_not_yet_valid", "tls.test", "NotYetValid",
         [leaf("l_future", k_leaf, nb=T2040), int_], [root])
    int_exp = put("int_expired", m.cert("Intermediate RSA", int_rsa, "Root CA", rsa_root,
                                        exts=CA_EXTS, na=T2026))
    case("int_expired", "tls.test", "Expired", [leaf("l_rsa", k_leaf), int_exp], [root])
    int_fut = put("int_future", m.cert("Intermediate RSA", int_rsa, "Root CA", rsa_root,
                                       exts=CA_EXTS, nb=T2040))
    case("int_not_yet_valid", "tls.test", "NotYetValid", [leaf("l_rsa", k_leaf), int_fut], [root])
    root_exp = put("root_expired", m.cert("Root CA", rsa_root, exts=CA_EXTS, na=T2026))
    case("root_expired", "tls.test", "Expired", [leaf("l_rsa", k_leaf), int_], [root_exp])
    case("good_before_expiry", "tls.test", "ok",
         [leaf("l_expired", k_leaf, nb=T2025, na=T2026), int_], [root], now=T2025 + 86400)

    # Host names.
    case("wrong_host", "other.test", "HostnameMismatch", [leaf("l_rsa", k_leaf), int_], [root])
    wild = leaf("l_wild", k_leaf, exts=leaf_exts(("*.wild.test",)))
    case("wildcard_ok", "a.wild.test", "ok", [wild, int_], [root])
    case("wildcard_deeper", "a.b.wild.test", "HostnameMismatch", [wild, int_], [root])
    case("wildcard_bare", "wild.test", "HostnameMismatch", [wild, int_], [root])
    case("wildcard_one_label", "a.test", "HostnameMismatch",
         [leaf("l_wild_tld", k_leaf, exts=leaf_exts(("*.test",))), int_], [root])
    case("wildcard_partial", "foo.wild.test", "HostnameMismatch",
         [leaf("l_wild_partial", k_leaf, exts=leaf_exts(("f*.wild.test",))), int_], [root])
    case("wildcard_middle", "a.b.wild.test", "HostnameMismatch",
         [leaf("l_wild_mid", k_leaf, exts=leaf_exts(("a.*.wild.test",))), int_], [root])
    case("wildcard_vs_ip", "127.0.0.1", "HostnameMismatch",
         [leaf("l_wild_ip", k_leaf, exts=leaf_exts(("*.0.0.1",))), int_], [root])
    case("dns_vs_ip", "127.0.0.1", "HostnameMismatch",
         [leaf("l_dns_ip", k_leaf, exts=leaf_exts(("127.0.0.1",))), int_], [root])
    ipleaf = leaf("l_ip", k_leaf, exts=leaf_exts(("tls.test",), ("10.0.2.2", "127.0.0.1")))
    case("ip_ok", "10.0.2.2", "ok", [ipleaf, int_], [root])
    case("ip_wrong", "10.0.2.3", "HostnameMismatch", [ipleaf, int_], [root])
    case("case_insensitive", "TLS.Test", "ok",
         [leaf("l_upper", k_leaf, exts=leaf_exts(("Tls.TEST",))), int_], [root])
    case("cn_only", "tls.test", "HostnameMismatch",
         [leaf("l_cn_only", k_leaf, cn="tls.test", exts=(LEAF_KU, eku("server"))), int_],
         [root])

    # CA flag and path length.
    int_nobc = put("int_no_bc", m.cert("Intermediate RSA", int_rsa, "Root CA", rsa_root,
                                       exts=(ku("keyCertSign"),)))
    case("int_no_basic_constraints", "tls.test", "NotCa", [leaf("l_rsa", k_leaf), int_nobc],
         [root])
    int_cafalse = put("int_ca_false", m.cert("Intermediate RSA", int_rsa, "Root CA", rsa_root,
                                             exts=(bc(False), ku("keyCertSign"))))
    case("int_ca_false", "tls.test", "NotCa", [leaf("l_rsa", k_leaf), int_cafalse], [root])
    int_v1 = put("int_v1", m.cert("Intermediate RSA", int_rsa, "Root CA", rsa_root, version=1))
    case("int_v1", "tls.test", "NotCa", [leaf("l_rsa", k_leaf), int_v1], [root])
    root_nobc = put("root_no_ca", m.cert("Root CA", rsa_root, exts=(bc(False),)))
    case("anchor_ca_false", "tls.test", "NotCa", [leaf("l_rsa", k_leaf), int_], [root_nobc])
    i1k = m.key("int1", "p256")
    i2k = m.key("int2", "p256")
    i1_pl0 = put("int1_pl0", m.cert("Int One", i1k, "Root CA", rsa_root,
                                    exts=(bc(True, 0), ku("keyCertSign"))))
    i1_pl1 = put("int1_pl1", m.cert("Int One", i1k, "Root CA", rsa_root,
                                    exts=(bc(True, 1), ku("keyCertSign"))))
    i2 = put("int2", m.cert("Int Two", i2k, "Int One", i1k, exts=CA_EXTS))
    l_under2 = leaf("l_under2", k_p256, "Int Two", i2k)
    case("pathlen0_exceeded", "tls.test", "PathLenExceeded", [l_under2, i2, i1_pl0], [root])
    case("pathlen1_at_limit", "tls.test", "ok", [l_under2, i2, i1_pl1], [root])
    case("pathlen0_ok", "tls.test", "ok", [leaf("l_under1", k_p256, "Int One", i1k), i1_pl0],
         [root])
    root_pl0 = put("root_pl0", m.cert("Root CA", rsa_root, exts=(bc(True, 0), ku("keyCertSign"))))
    i1_plain = put("int1_plain", m.cert("Int One", i1k, "Root CA", rsa_root, exts=CA_EXTS))
    case("root_pathlen0_exceeded", "tls.test", "PathLenExceeded", [l_under2, i2, i1_plain],
         [root_pl0])

    # Key usage and extended key usage.
    int_ku = put("int_ku_no_certsign", m.cert("Intermediate RSA", int_rsa, "Root CA", rsa_root,
                                              exts=(bc(True), ku("digitalSignature"))))
    case("int_ku_no_certsign", "tls.test", "BadKeyUsage", [leaf("l_rsa", k_leaf), int_ku], [root])
    case("leaf_ku_no_digsig", "tls.test", "BadKeyUsage",
         [leaf("l_ku_kenc", k_leaf, exts=(san(dns=["tls.test"]), ku("keyEncipherment"),
                                          eku("server"))), int_], [root])
    case("leaf_no_ku", "tls.test", "ok",
         [leaf("l_no_ku", k_leaf, exts=leaf_exts(with_ku=False)), int_], [root])
    case("leaf_eku_client", "tls.test", "BadExtendedKeyUsage",
         [leaf("l_eku_client", k_leaf, exts=(san(dns=["tls.test"]), LEAF_KU, eku("client"))),
          int_], [root])
    case("leaf_eku_any", "tls.test", "BadExtendedKeyUsage",
         [leaf("l_eku_any", k_leaf, exts=(san(dns=["tls.test"]), LEAF_KU, eku("any"))), int_],
         [root])
    case("leaf_eku_server_client", "tls.test", "ok",
         [leaf("l_eku_both", k_leaf, exts=(san(dns=["tls.test"]), LEAF_KU,
                                           eku("client", "server"))), int_], [root])
    case("leaf_no_eku", "tls.test", "ok",
         [leaf("l_no_eku", k_leaf, exts=(san(dns=["tls.test"]), LEAF_KU)), int_], [root])
    int_ekuc = put("int_eku_client", m.cert("Intermediate RSA", int_rsa, "Root CA", rsa_root,
                                            exts=CA_EXTS + (eku("client"),)))
    case("int_eku_client", "tls.test", "BadExtendedKeyUsage", [leaf("l_rsa", k_leaf), int_ekuc],
         [root])
    int_ekua = put("int_eku_any", m.cert("Intermediate RSA", int_rsa, "Root CA", rsa_root,
                                         exts=CA_EXTS + (eku("any"),)))
    # anyExtendedKeyUsage on an intermediate permits serverAuth (RFC 5280 4.2.1.12; Go,
    # OpenSSL); on the leaf it does not (leaf_eku_any above).
    case("int_eku_any", "tls.test", "ok", [leaf("l_rsa", k_leaf), int_ekua], [root])
    int_ekus = put("int_eku_server", m.cert("Intermediate RSA", int_rsa, "Root CA", rsa_root,
                                            exts=CA_EXTS + (eku("server", "client"),)))
    case("int_eku_server", "tls.test", "ok", [leaf("l_rsa", k_leaf), int_ekus], [root])
    root_ekuc = put("root_eku_client", m.cert("Root CA", rsa_root, exts=CA_EXTS + (eku("client"),)))
    # An anchor's own EKU is not enforced (webpki, Mozilla); an intermediate's is
    # (int_eku_client above).
    case("root_eku_client", "tls.test", "ok", [leaf("l_rsa", k_leaf), int_], [root_ekuc])

    # Critical extensions and encodings.
    unk = ext(UNKNOWN, b"\x05\x00", True)
    case("leaf_unknown_critical", "tls.test", "UnknownCriticalExtension",
         [leaf("l_unk_crit", k_leaf, exts=leaf_exts(extra=(unk,))), int_], [root])
    case("leaf_unknown_noncritical", "tls.test", "ok",
         [leaf("l_unk", k_leaf, exts=leaf_exts(extra=(ext(UNKNOWN, b"\x05\x00"),))), int_],
         [root])
    int_unk = put("int_unknown_critical", m.cert("Intermediate RSA", int_rsa, "Root CA",
                                                 rsa_root, exts=CA_EXTS + (unk,)))
    case("int_unknown_critical", "tls.test", "UnknownCriticalExtension",
         [leaf("l_rsa", k_leaf), int_unk], [root])
    # An explicitly encoded DEFAULT FALSE is tolerated for `critical` and `cA` only (X.690
    # 11.5 forbids it, real CAs issued it); explicit_v1 and pss_explicit_trailer below stay
    # refused, and an explicit TRUE on an unknown extension is leaf_unknown_critical.
    case("explicit_false_critical", "tls.test", "ok",
         [leaf("l_false_crit", k_leaf, exts=leaf_exts(extra=(ext(UNKNOWN, b"\x05\x00", False),))),
          int_], [root])
    case("explicit_false_ca", "tls.test", "ok",
         [leaf("l_false_ca", k_leaf, exts=leaf_exts(extra=(bc(False, explicit_false=True),))),
          int_], [root])
    int_xfalse = put("int_explicit_ca_false", m.cert("Intermediate RSA", int_rsa, "Root CA",
                                                     rsa_root, exts=(bc(False, explicit_false=True),
                                                                     ku("keyCertSign"))))
    case("int_explicit_ca_false", "tls.test", "NotCa", [leaf("l_rsa", k_leaf), int_xfalse],
         [root])
    case("duplicate_extension", "tls.test", "BadEncoding",
         [leaf("l_dup", k_leaf, exts=leaf_exts(extra=(san(dns=["tls.test"]),))), int_], [root])
    case("outer_alg_mismatch", "tls.test", "BadEncoding",
         [leaf("l_outer", k_leaf, outer_alg=alg_id(("rsa", "sha384"))), int_], [root])
    case("leaf_is_ca", "tls.test", "CaUsedAsLeaf",
         [leaf("l_ca", k_leaf, exts=leaf_exts(extra=(bc(True),))), int_], [root])
    ss = put("selfsigned", m.cert("self", k_p256, exts=(bc(True), san(dns=["tls.test"]))))
    case("selfsigned_trusted", "tls.test", "ok", [ss], [ss])
    case("selfsigned_untrusted", "tls.test", "CaUsedAsLeaf", [ss], [root])

    # Name constraints.
    def nc_int(n, constraint):
        return put(n, m.cert("Intermediate NC", int256_k, "Root CA", rsa_root,
                             exts=CA_EXTS + (constraint,)))

    def under_nc(n, names=("tls.test",), ips=()):
        return leaf(n, k_p256, "Intermediate NC", int256_k, exts=leaf_exts(names, ips))

    nc_ok = nc_int("int_nc_test", nc(permitted=[("dns", "test")]))
    case("nc_permitted_ok", "tls.test", "ok", [under_nc("l_nc"), nc_ok], [root])
    nc_org = nc_int("int_nc_org", nc(permitted=[("dns", "example.org")]))
    case("nc_permitted_violation", "tls.test", "NameConstraintViolation",
         [under_nc("l_nc"), nc_org], [root])
    nc_ex = nc_int("int_nc_excl", nc(excluded=[("dns", "tls.test")]))
    case("nc_excluded", "tls.test", "NameConstraintViolation", [under_nc("l_nc"), nc_ex], [root])
    nc_exw = nc_int("int_nc_excl_wild", nc(excluded=[("dns", "a.wild.test")]))
    case("nc_excluded_wildcard", "b.wild.test", "NameConstraintViolation",
         [under_nc("l_nc_wild", ("*.wild.test",)), nc_exw], [root])
    case("nc_other_san_violates", "tls.test", "NameConstraintViolation",
         [under_nc("l_nc_two", ("tls.test", "evil.example.org")), nc_ok], [root])
    nc_ip = nc_int("int_nc_ip", nc(permitted=[("ipnet", "10.0.0.0/8"), ("dns", "test")]))
    case("nc_ip_ok", "10.0.2.2", "ok", [under_nc("l_nc_ip", ("tls.test",), ("10.0.2.2",)), nc_ip],
         [root])
    case("nc_ip_violation", "192.168.1.1",
         "NameConstraintViolation",
         [under_nc("l_nc_ip_bad", ("tls.test",), ("192.168.1.1",)), nc_ip], [root])
    nc_dir = nc_int("int_nc_dir", nc(permitted=[("dir", "Somebody")]))
    case("nc_dirname", "tls.test", "UnsupportedNameConstraint", [under_nc("l_nc"), nc_dir], [root])
    # Forms not implemented (rfc822Name, URI): satisfied when nothing below has a SAN of that
    # form (RFC 5280 4.2.1.10), fail closed when something does.
    nc_mail = nc_int("int_nc_email", nc(permitted=[("email", "example.org")]))
    case("nc_email_no_email_san", "tls.test", "ok", [under_nc("l_nc"), nc_mail], [root])
    l_mail = leaf("l_nc_email", k_p256, "Intermediate NC", int256_k,
                  exts=(san(general_name("email", "x@tls.test"), dns=["tls.test"]), LEAF_KU,
                        eku("server")))
    case("nc_email_with_email_san", "tls.test", "UnsupportedNameConstraint", [l_mail, nc_mail],
         [root])
    nc_uri = nc_int("int_nc_uri", nc(excluded=[("uri", "evil.example")]))
    case("nc_uri_no_uri_san", "tls.test", "ok", [under_nc("l_nc"), nc_uri], [root])
    case("nc_uri_with_email_san", "tls.test", "ok", [l_mail, nc_uri], [root])
    # Constraint bases that are not host names exclude or permit nothing we could check.
    nc_wbase = nc_int("int_nc_wild_base", nc(excluded=[("dns", "*.tls.test")]))
    case("nc_excluded_wildcard_base", "tls.test", "UnsupportedNameConstraint",
         [under_nc("l_nc"), nc_wbase], [root])
    nc_dot = nc_int("int_nc_trailing_dot", nc(permitted=[("dns", "test.")]))
    case("nc_permitted_trailing_dot", "tls.test", "UnsupportedNameConstraint",
         [under_nc("l_nc"), nc_dot], [root])
    root_nc = put("root_nc", m.cert("Root CA", rsa_root, exts=CA_EXTS +
                                    (nc(permitted=[("dns", "example.org")]),)))
    case("nc_on_anchor", "tls.test", "NameConstraintViolation", [leaf("l_rsa", k_leaf), int_],
         [root_nc])

    # Weak keys and algorithms, bad signatures.
    k1024 = m.key("rsa1024", "rsa1024")
    case("weak_leaf_key", "tls.test", "WeakKey", [leaf("l_1024", k1024), int_], [root])
    int1024 = put("int1024", m.cert("Intermediate RSA", k1024, "Root CA", rsa_root, exts=CA_EXTS))
    case("weak_int_key", "tls.test", "WeakKey", [leaf("l_rsa_by1024", k_leaf, ikey=k1024),
                                                  int1024], [root])
    case("sha1_leaf", "tls.test", "WeakAlgorithm", [leaf("l_sha1", k_leaf, alg=("rsa", "sha1")),
                                                     int_], [root])

    def flip_cn(tbs):
        i = tbs.rfind(b"leaf ")
        return tbs[:i] + b"Leaf " + tbs[i + 5:]

    case("bad_sig_leaf", "tls.test", "BadSignature",
         [leaf("l_badsig", k_leaf, mutate_sig=True), int_], [root])
    case("bad_tbs_leaf", "tls.test", "BadSignature",
         [leaf("l_badtbs", k_leaf, mutate_tbs=flip_cn), int_], [root])
    int_bad = put("int_badsig", m.cert("Intermediate RSA", int_rsa, "Root CA", rsa_root,
                                       exts=CA_EXTS, mutate_sig=True))
    case("bad_sig_int", "tls.test", "BadSignature", [leaf("l_rsa", k_leaf), int_bad], [root])
    case("bad_sig_ed25519", "tls.test", "BadSignature",
         [leaf("l_ed_bad", k_ed, "Intermediate Ed25519", inted_k, mutate_sig=True), inted], [root])
    case("bad_sig_p384", "tls.test", "BadSignature",
         [leaf("l_p384_bad", k_p384, "Intermediate P384", int384_k, mutate_sig=True), int384],
         [root])
    # The right name signed by the wrong key.
    impostor = put("int_impostor", m.cert("Intermediate RSA", m.key("impostor", "rsa2048"),
                                          "Root CA", m.key("impostor", "rsa2048"), exts=CA_EXTS))
    case("wrong_issuer_key", "tls.test", "BadSignature", [leaf("l_rsa", k_leaf), impostor], [root])

    # Paths: missing pieces, cross-signs, loops, size limits.
    case("no_anchor", "tls.test", "UnknownIssuer", [leaf("l_rsa", k_leaf), int_], [other_root])
    case("missing_intermediate", "tls.test", "UnknownIssuer", [leaf("l_rsa", k_leaf)], [root])
    old_k = m.key("old_root", "rsa2048")
    new_k = m.key("new_root", "p384")
    old_root = put("old_root", m.cert("Old Root", old_k, exts=CA_EXTS))
    new_root_exp = put("new_root_expired", m.cert("New Root", new_k, exts=CA_EXTS, na=T2026))
    cross_exp = put("cross_expired", m.cert("New Root", new_k, "Old Root", old_k, exts=CA_EXTS,
                                            na=T2026))
    cross_ok = put("cross_ok", m.cert("New Root", new_k, "Old Root", old_k, exts=CA_EXTS))
    int_new = put("int_new", m.cert("Intermediate New", int256_k, "New Root", new_k, exts=CA_EXTS))
    l_new = leaf("l_new", k_p256, "Intermediate New", int256_k)
    case("cross_backtrack", "tls.test", "ok", [l_new, int_new, cross_exp, cross_ok], [old_root])
    case("cross_only_expired", "tls.test", "Expired", [l_new, int_new, cross_exp], [old_root])
    case("cross_expired_anchor", "tls.test", "ok", [l_new, int_new, cross_ok],
         [new_root_exp, old_root])
    ak = m.key("loop_a", "p256")
    bk = m.key("loop_b", "p256")
    a_by_b = put("loop_a", m.cert("Loop A", ak, "Loop B", bk, exts=CA_EXTS))
    b_by_a = put("loop_b", m.cert("Loop B", bk, "Loop A", ak, exts=CA_EXTS))
    case("loop", "tls.test", "UnknownIssuer", [leaf("l_loop", k_p256, "Loop A", ak), a_by_b, b_by_a],
         [root])
    many = [f"host{i}.example.test" for i in range(1200)]
    case("oversize_san", "tls.test", "BadEncoding",
         [leaf("l_big", k_leaf, exts=leaf_exts(["tls.test"] + many)), int_], [root])
    case("too_many_certs", "tls.test", "ChainTooLong",
         [leaf("l_rsa", k_leaf), int_] + [other_root] * 9, [root])
    chain_keys = [m.key(f"deep{i}", "p256") for i in range(8)]
    prev_name, prev_key, deep = "Root CA", rsa_root, []
    for i, k in enumerate(chain_keys):
        deep.append(put(f"deep{i}", m.cert(f"Deep {i}", k, prev_name, prev_key, exts=CA_EXTS)))
        prev_name, prev_key = f"Deep {i}", k
    l_deep = leaf("l_deep", k_p256, prev_name, prev_key)
    case("deep_chain", "tls.test", "ChainTooLong", [l_deep] + list(reversed(deep)), [root])
    case("deep_chain_at_limit", "tls.test", "ok", [leaf("l_deep6", k_p256, "Deep 5",
                                                         chain_keys[5])] + list(reversed(deep[:6])),
         [root])

    # Encodings the parser refuses (each signature genuine, so only the parser can object).
    def bad(cname, **kw):
        case(cname, "tls.test", "BadEncoding", [leaf("l_" + cname, k_leaf, **kw), int_], [root])

    bad("explicit_v1", version_field=ctx(0, integer(0)))
    bad("version_v2", version_field=ctx(0, integer(1)))
    bad("version_v4", version_field=ctx(0, integer(3)))
    bad("serial_21_bytes", serial=integer(0x7F << 160 | 1))
    bad("serial_non_minimal", serial=tlv(0x02, b"\x00\x01"))
    case("serial_negative", "tls.test", "ok",
         [leaf("l_serial_neg", k_leaf, serial=integer(-5)), int_], [root])
    case("serial_20_bytes_high_bit", "tls.test", "ok",
         [leaf("l_serial_20", k_leaf, serial=integer(0xFF << 152 | 1)), int_], [root])
    bad("unique_id_in_v1", version=1, tail=tlv(0x81, b"\x00\x01"))
    case("unique_id_in_v3", "tls.test", "ok",
         [leaf("l_uid_v3", k_leaf, tail=tlv(0x81, b"\x00\x01")), int_], [root])
    bad("extensions_in_v1", version_field=b"", ext_list=seq(san(dns=["tls.test"])))
    bad("empty_extensions", ext_list=seq())
    bad("too_many_extensions",
        exts=leaf_exts(extra=tuple(ext(f"1.3.6.1.4.1.55555.2.{i}", b"\x05\x00")
                                   for i in range(124))))
    case("max_extensions", "tls.test", "ok",
         [leaf("l_max_ext", k_leaf, exts=leaf_exts(extra=tuple(
             ext(f"1.3.6.1.4.1.55555.2.{i}", b"\x05\x00") for i in range(123)))), int_], [root])
    bad("empty_key_usage", exts=(san(dns=["tls.test"]), ext("2.5.29.15", bits(b""), True)))
    bad("key_usage_unused_bits_set", exts=(san(dns=["tls.test"]),
                                           ext("2.5.29.15", bits(b"\x81", 7), True)))
    bad("empty_eku", exts=(san(dns=["tls.test"]), LEAF_KU, ext("2.5.29.37", seq())))
    bad("empty_san", exts=(ext("2.5.29.17", seq()), LEAF_KU))
    bad("san_dns_with_space", exts=(san(tlv(0x82, b"tls test")), LEAF_KU))
    bad("san_ip_5_bytes", exts=(san(tlv(0x87, b"\x0a\x00\x02\x02\x00"), dns=["tls.test"]),
                                LEAF_KU))
    # Absent RSA parameters are accepted (RFC 4055 5); NULL in one place and absent in the
    # other is a mismatch of the two AlgorithmIdentifiers (RFC 5280 4.1.1.2).
    case("rsa_alg_without_null", "tls.test", "ok",
         [leaf("l_rsa_alg_without_null", k_leaf, alg_bytes=seq(oid("1.2.840.113549.1.1.11"))),
          int_], [root])
    bad("rsa_alg_absent_inner_null_outer", alg_bytes=seq(oid("1.2.840.113549.1.1.11")),
        outer_alg=seq(oid("1.2.840.113549.1.1.11"), NULL))
    bad("rsa_alg_with_garbage_params",
        alg_bytes=seq(oid("1.2.840.113549.1.1.11"), integer(0)))
    bad("bc_trailing_data", exts=leaf_exts(extra=(ext("2.5.29.19", seq(integer(1), integer(1)),
                                                      True),)))
    p256_by = lambda cname, **kw: case(cname, "tls.test", "BadEncoding",
                                       [leaf("l_" + cname, k_p256, "Intermediate P256", int256_k,
                                             **kw), int256], [root])
    p256_by("ecdsa_alg_with_null", alg_bytes=seq(oid("1.2.840.10045.4.3.2"), NULL))
    case("ed25519_alg_with_params", "tls.test", "BadEncoding",
         [leaf("l_ed_params", k_ed, "Intermediate Ed25519", inted_k,
               alg_bytes=seq(oid("1.3.101.112"), NULL)), inted], [root])

    def pss_params(h, mgf_h=None, salt=None, trailer=False, hash_null=True):
        hid = seq(oid(HASH_OID[h]), NULL) if hash_null else seq(oid(HASH_OID[h]))
        mid = seq(oid(HASH_OID[mgf_h or h]), NULL)
        items = [ctx(0, hid), ctx(1, seq(oid("1.2.840.113549.1.1.8"), mid)),
                 ctx(2, integer(HLEN[h] if salt is None else salt))]
        if trailer:
            items.append(ctx(3, integer(1)))
        return seq(oid("1.2.840.113549.1.1.10"), seq(*items))

    case("pss_hash_params_absent", "tls.test", "ok",
         [leaf("l_pss_noparam", k_leaf, alg=("pss", "sha256"),
               alg_bytes=pss_params("sha256", hash_null=False)), int_], [root])
    # These are genuine signatures under OpenSSL's defaults for the claimed parameters only
    # where the parameters match; the parser refuses them before any signature check.
    case("pss_salt_20", "tls.test", "UnsupportedAlgorithm",
         [leaf("l_pss_salt", k_leaf, alg=("pss", "sha256"),
               alg_bytes=pss_params("sha256", salt=20)), int_], [root])
    case("pss_mgf_other_hash", "tls.test", "UnsupportedAlgorithm",
         [leaf("l_pss_mgf", k_leaf, alg=("pss", "sha256"),
               alg_bytes=pss_params("sha256", mgf_h="sha384")), int_], [root])
    bad("pss_explicit_trailer", alg=("pss", "sha256"),
        alg_bytes=pss_params("sha256", trailer=True))
    case("pss_no_params", "tls.test", "UnsupportedAlgorithm",
         [leaf("l_pss_none", k_leaf, alg=("pss", "sha256"),
               alg_bytes=seq(oid("1.2.840.113549.1.1.10"))), int_], [root])
    case("unknown_sig_alg", "tls.test", "UnsupportedAlgorithm",
         [leaf("l_sha224", k_leaf, alg_bytes=seq(oid("1.2.840.113549.1.1.14"), NULL)), int_],
         [root])
    case("md5_sig_alg", "tls.test", "WeakAlgorithm",
         [leaf("l_md5", k_leaf, alg_bytes=seq(oid("1.2.840.113549.1.1.4"), NULL)), int_],
         [root])
    case("ecdsa_sha1_sig_alg", "tls.test", "WeakAlgorithm",
         [leaf("l_ecdsa_sha1", k_p256, "Intermediate P256", int256_k,
               alg_bytes=seq(oid("1.2.840.10045.4.1"))), int256], [root])

    # A renamed root (right key, other name) must not anchor a chain naming "Root CA"; the
    # Rust tests also give it through a store that ignores the subject.
    renamed = put("root_renamed", m.cert("Renamed Root", rsa_root, exts=CA_EXTS))
    case("renamed_root", "tls.test", "UnknownIssuer", [leaf("l_rsa", k_leaf), int_], [renamed])
    # A leaf whose subject is an anchor's name is not that anchor.
    case("leaf_named_like_anchor", "tls.test", "UnknownIssuer",
         [put("l_named_root", m.cert("Root CA", k_leaf, "Intermediate RSA", int_rsa,
                                     exts=leaf_exts()))], [root])
    # A dead-end branch first, then an expired one: the expiry is the better explanation.
    dead_end = put("int_dead_end", m.cert("Intermediate RSA", int_rsa, "Nowhere CA",
                                          m.key("nowhere", "p256"), exts=CA_EXTS))
    case("dead_end_then_expired", "tls.test", "Expired",
         [leaf("l_rsa", k_leaf), dead_end, int_exp], [root])
    # A self-signed non-CA leaf sent twice is not its own issuer.
    ss2 = put("selfsigned_noca", m.cert("self2", k_p256, exts=leaf_exts()))
    case("selfsigned_noca_duplicated", "tls.test", "UnknownIssuer", [ss2, ss2], [root])

    # Self-issued intermediates (key rollover) do not count against pathLen.
    i1b = m.key("int1_rollover", "p256")
    rollover = put("int1_rollover", m.cert("Int One", i1b, "Int One", i1k, exts=CA_EXTS))
    case("pathlen_self_issued", "tls.test", "ok",
         [leaf("l_under_rollover", k_p256, "Int One", i1b), rollover, i1_pl0], [root])
    # Extra certificates the server should not have sent: skipped, the path found through
    # the rest. Unparsable ones (garbage, v2, oversized) never become candidates; parsable
    # but refused ones (v1 or unknown-critical "intermediates" with the right name) are
    # tried, refused, and the search backtracks.
    garbage = put("garbage", seq(integer(1)))
    case("extra_garbage", "tls.test", "ok", [leaf("l_rsa", k_leaf), garbage, int_], [root])
    v2 = put("cert_v2", m.cert("Intermediate RSA", int_rsa, "Root CA", rsa_root,
                               exts=CA_EXTS, version_field=ctx(0, integer(1))))
    case("extra_v2", "tls.test", "ok", [leaf("l_rsa", k_leaf), v2, int_], [root])
    case("extra_v1", "tls.test", "ok", [leaf("l_rsa", k_leaf), int_v1, int_], [root])
    case("extra_unknown_critical", "tls.test", "ok", [leaf("l_rsa", k_leaf), int_unk, int_],
         [root])
    case("extra_oversized", "tls.test", "ok", [leaf("l_rsa", k_leaf), "l_big", int_], [root])
    # ... but when the only candidate is unreadable, that is the answer.
    case("only_garbage_intermediate", "tls.test", "BadEncoding", [leaf("l_rsa", k_leaf), garbage],
         [root])
    case("only_v2_intermediate", "tls.test", "BadEncoding", [leaf("l_rsa", k_leaf), v2], [root])

    # Search budgets: many same-name anchors with the wrong key (signature budget), many
    # expired ones (candidate budget). Distinct encodings via distinct serials.
    wrong = [put(f"wrong_anchor{i}", m.cert("Intermediate RSA", m.key("impostor", "rsa2048"),
                                             exts=CA_EXTS)) for i in range(34)]
    case("signature_budget", "tls.test", "ChainTooLong", [leaf("l_rsa", k_leaf)], wrong)
    case("signature_budget_below", "tls.test", "BadSignature", [leaf("l_rsa", k_leaf)], wrong[:30])
    stale = [put(f"stale_anchor{i}", m.cert("Intermediate RSA", int_rsa, exts=CA_EXTS, na=T2026))
             for i in range(66)]
    case("candidate_budget", "tls.test", "ChainTooLong", [leaf("l_rsa", k_leaf)], stale)
    case("candidate_budget_below", "tls.test", "Expired", [leaf("l_rsa", k_leaf)], stale[:60])

    os.makedirs(os.path.join(out, "certs"), exist_ok=True)
    for n, der in certs.items():
        with open(os.path.join(out, "certs", n + ".der"), "wb") as f:
            f.write(der)
    with open(os.path.join(out, "manifest.txt"), "w") as f:
        f.write("# case host now expected chain anchors (generated by gen_corpus.py)\n")
        for c in cases:
            f.write(f"{c[0]} {c[1]} {c[2]} {c[3]} {','.join(c[4])} {','.join(c[5])}\n")
    check_with_openssl(out, certs, cases)
    print(f"{len(cases)} cases, {len(certs)} certificates in {out}")


def check_with_openssl(out, certs, cases):
    """OpenSSL's verdict on each case; ours must agree except for OPENSSL_DIFFERS."""
    tmp = os.path.join(out, "work", "verify")
    os.makedirs(tmp, exist_ok=True)
    disagree = []
    for cname, host, now, expect, chain, anchors in cases:
        def write(fname, names):
            p = os.path.join(tmp, fname)
            with open(p, "w") as f:
                f.write("".join(pem(certs[n]) for n in names))
            return p
        leaf_p = write("leaf.pem", chain[:1])
        args = ["verify", "-x509_strict", "-purpose", "sslserver", "-auth_level", "2",
                "-attime", str(now), "-CAfile", write("anchors.pem", anchors)]
        if len(chain) > 1:
            args += ["-untrusted", write("untrusted.pem", chain[1:])]
        try:
            ipaddress.ip_address(host)
            args += ["-verify_ip", host]
        except ValueError:
            args += ["-verify_hostname", host]
        r = subprocess.run([OPENSSL, *args, leaf_p], capture_output=True)
        ossl_ok = r.returncode == 0
        if ossl_ok != (expect == "ok"):
            disagree.append(cname)
            if cname not in OPENSSL_DIFFERS:
                msg = (r.stdout + r.stderr).decode(errors="replace").strip().splitlines()
                print(f"UNEXPECTED disagreement {cname}: ours {expect}, openssl {msg[-2:]}")
    unexpected = [c for c in disagree if c not in OPENSSL_DIFFERS]
    stale = sorted(set(OPENSSL_DIFFERS) - set(disagree))
    if stale:
        sys.exit(f"listed in OPENSSL_DIFFERS but OpenSSL agrees with us: {stale}")
    print(f"openssl verify agrees on {len(cases) - len(disagree)}/{len(cases)} cases; "
          f"documented differences: {sorted(disagree)}")
    if unexpected:
        sys.exit(f"openssl disagrees on {unexpected}")


def server(out):
    work = os.path.join(out, "work")
    m = Maker(work)
    d = os.path.join(out, "server")
    os.makedirs(d, exist_ok=True)
    now = int(datetime.datetime.now(datetime.timezone.utc).timestamp())
    nb, na = now - 86400, now + 10 * 365 * 86400
    ca_k = m.key("srv_ca", "p256")
    ca = m.cert("vibe-tls test CA", ca_k, exts=CA_EXTS, nb=nb, na=na)
    int_k = m.key("srv_int", "p256")
    int_ = m.cert("vibe-tls test intermediate", int_k, "vibe-tls test CA", ca_k, exts=CA_EXTS,
                  nb=nb, na=na)
    names = ("localhost", "tls.test", "*.wild.test")
    ips = ("127.0.0.1", "10.0.2.2")

    def emit(kind, der, chain_rest, key):
        with open(os.path.join(d, kind + ".pem"), "w") as f:
            f.write(pem(der) + "".join(pem(c) for c in chain_rest))
        with open(key.path) as src, open(os.path.join(d, kind + ".key"), "w") as dst:
            dst.write(src.read())
        os.chmod(os.path.join(d, kind + ".key"), 0o600)

    for kind, kk in (("rsa2048", "rsa2048"), ("p256", "p256"), ("p384", "p384"),
                     ("ed25519", "ed25519")):
        k = m.key("srv_" + kind, kk)
        leaf = m.cert("server " + kind, k, "vibe-tls test intermediate", int_k,
                      exts=leaf_exts(names, ips), nb=nb, na=na)
        emit(kind, leaf, [int_], k)
    k = m.key("srv_expired", "p256")
    emit("expired", m.cert("server expired", k, "vibe-tls test intermediate", int_k,
                           exts=leaf_exts(names, ips), nb=nb - 3 * 86400, na=nb), [int_], k)
    k = m.key("srv_wronghost", "p256")
    emit("wronghost", m.cert("server wronghost", k, "vibe-tls test intermediate", int_k,
                             exts=leaf_exts(("other.test",)), nb=nb, na=na), [int_], k)
    other_k = m.key("srv_other_ca", "p256")
    other = m.cert("untrusted test CA", other_k, exts=CA_EXTS, nb=nb, na=na)
    k = m.key("srv_untrusted", "p256")
    emit("untrusted", m.cert("server untrusted", k, "untrusted test CA", other_k,
                             exts=leaf_exts(names, ips), nb=nb, na=na), [other], k)
    with open(os.path.join(d, "ca.pem"), "w") as f:
        f.write(pem(ca))
    with open(os.path.join(d, "ca.der"), "wb") as f:
        f.write(ca)
    print(f"server certificates in {d}")


if __name__ == "__main__":
    mode = sys.argv[1] if len(sys.argv) > 1 else "corpus"
    out = sys.argv[2] if len(sys.argv) > 2 else "target/tls-x509-corpus"
    {"corpus": corpus, "server": server}[mode](out)
