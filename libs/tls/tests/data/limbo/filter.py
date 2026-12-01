#!/usr/bin/env python3
"""Makes the committed subset of C2SP x509-limbo's `limbo.json` (the full file is 41.8 MB).

Usage: python3 -I filter.py FULL_limbo.json OUT_limbo-subset.json

Data only: testcases are copied unmodified (same JSON objects, compact separators), in the
original order. The filter:
  * every testcase whose id does not start with `bettertls::` (rfc5280, webpki, crl, online,
    pathlen, pathological, rfc9881, cve, invalid: all of them);
  * every `bettertls::pathbuilding::*` testcase;
  * of the 9,491 `bettertls::nameconstraints::tcN` testcases, those with N % 16 == 0 (a
    deterministic, uniform sample: the suite enumerates constraint/SAN combinations in
    order, so every stride covers every combination family).
The runner (`libs/tls/tests/x509_limbo.rs`) also runs a full file when `LIMBO_JSON` names it.
"""
import hashlib
import json
import sys


def keep(t):
    i = t["id"]
    if not i.startswith("bettertls::"):
        return True
    if i.startswith("bettertls::pathbuilding::"):
        return True
    if i.startswith("bettertls::nameconstraints::tc"):
        return int(i[len("bettertls::nameconstraints::tc"):]) % 16 == 0
    return False


def main():
    src, dst = sys.argv[1], sys.argv[2]
    raw = open(src, "rb").read()
    d = json.loads(raw)
    sub = [t for t in d["testcases"] if keep(t)]
    out = {"version": d["version"], "testcases": sub}
    open(dst, "w").write(json.dumps(out, separators=(",", ":"), ensure_ascii=True) + "\n")
    print(f"{src}: sha256 {hashlib.sha256(raw).hexdigest()}, {len(d['testcases'])} testcases;"
          f" kept {len(sub)} -> {dst}", file=sys.stderr)


if __name__ == "__main__":
    main()
