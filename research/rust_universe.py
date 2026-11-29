#!/usr/bin/env python3
"""Rank liquid Rust skins for the Rust profile's watchlist. GET-only.

Candidates come from Waxpeer's public Rust price list (listing count and lowest ask).
For each candidate, DMarket's signed read-only endpoints give the verified sales tape
(`/trade-aggregator/v1/last-sales`), the lowest ask (`/marketplace-api/v2/offers`) and
the best target (`/marketplace-api/v1/targets-by-title`). Needs DMARKET_PUBLIC_KEY and
DMARKET_SECRET_KEY in the environment; requests are paced at 4/s, under DMarket's 6/s.

    python3 research/rust_universe.py --candidates 80 --out rust_universe.json
"""
import argparse
import hashlib
import json
import os
import statistics
import time
import urllib.parse
import urllib.request

DMARKET = "https://api.dmarket.com"
WAXPEER_PRICES = "https://api.waxpeer.com/v1/prices?game=rust&min_price=0&max_price=100000000"
PACE_SECONDS = 0.25

# Pure-Python Ed25519 signing (RFC 8032), used when PyNaCl is not installed.
_P = 2**255 - 19
_L = 2**252 + 27742317777372353535851937790883648493
_D = -121665 * pow(121666, _P - 2, _P) % _P
_GY = 4 * pow(5, _P - 2, _P) % _P


def _xrecover(y):
    xx = (y * y - 1) * pow(_D * y * y + 1, _P - 2, _P)
    x = pow(xx, (_P + 3) // 8, _P)
    if (x * x - xx) % _P:
        x = x * pow(2, (_P - 1) // 4, _P) % _P
    return _P - x if x % 2 else x


_G = (_xrecover(_GY), _GY, 1, _xrecover(_GY) * _GY % _P)


def _add(a, b):
    x1, y1, z1, t1 = a
    x2, y2, z2, t2 = b
    aa = (y1 - x1) * (y2 - x2) % _P
    bb = (y1 + x1) * (y2 + x2) % _P
    cc = 2 * t1 * t2 * _D % _P
    dd = 2 * z1 * z2 % _P
    e, f, g, h = bb - aa, dd - cc, dd + cc, bb + aa
    return (e * f % _P, g * h % _P, f * g % _P, e * h % _P)


def _mul(s, point):
    q = (0, 1, 1, 0)
    while s:
        if s & 1:
            q = _add(q, point)
        point = _add(point, point)
        s >>= 1
    return q


def _encode(point):
    x, y, z, _ = point
    zi = pow(z, _P - 2, _P)
    x, y = x * zi % _P, y * zi % _P
    return (y | ((x & 1) << 255)).to_bytes(32, "little")


def ed25519_sign(seed, message):
    try:
        import nacl.signing

        return nacl.signing.SigningKey(seed).sign(message).signature
    except ImportError:
        pass
    h = hashlib.sha512(seed).digest()
    a = int.from_bytes(h[:32], "little")
    a &= (1 << 254) - 8
    a |= 1 << 254
    public = _encode(_mul(a, _G))
    r = int.from_bytes(hashlib.sha512(h[32:] + message).digest(), "little") % _L
    big_r = _encode(_mul(r, _G))
    k = int.from_bytes(hashlib.sha512(big_r + public + message).digest(), "little") % _L
    return big_r + ((r + k * a) % _L).to_bytes(32, "little")


class DMarket:
    def __init__(self):
        self.public = os.environ["DMARKET_PUBLIC_KEY"].strip().lower()
        self.seed = bytes.fromhex(os.environ["DMARKET_SECRET_KEY"].strip())[:32]
        self.last = 0.0

    def get(self, path, query="", signed_path=None):
        wait = self.last + PACE_SECONDS - time.time()
        if wait > 0:
            time.sleep(wait)
        self.last = time.time()
        ts = str(int(time.time()))
        to_sign = "GET" + (signed_path or path) + (("?" + query) if query else "") + ts
        sig = ed25519_sign(self.seed, to_sign.encode()).hex()
        url = DMARKET + path + (("?" + query) if query else "")
        req = urllib.request.Request(url, method="GET", headers={
            "X-Api-Key": self.public,
            "X-Sign-Date": ts,
            "X-Request-Sign": "dmar ed25519 " + sig,
            "Accept": "application/json",
        })
        with urllib.request.urlopen(req, timeout=30) as resp:
            return json.load(resp)


def dollars_to_cents(value):
    """Last-sales prices are USD decimals ("7", "118.00")."""
    return round(float(value) * 100)


def q(pairs):
    return urllib.parse.urlencode(pairs, quote_via=urllib.parse.quote)


def dmarket_stats(dm, title, now):
    sales, offset = [], 0
    while offset < 200:
        pairs = [("gameId", "rust"), ("title", title), ("limit", "20")]
        if offset:
            pairs.append(("offset", str(offset)))
        rows = dm.get("/trade-aggregator/v1/last-sales", q(pairs)).get("sales") or []
        sales += [(int(r["date"]), dollars_to_cents(r["price"]), r.get("txOperationType")) for r in rows]
        if len(rows) < 20 or int(rows[-1]["date"]) < now - 30 * 86400:
            break
        offset += 20
    d7 = [p for t, p, _ in sales if t >= now - 7 * 86400]
    d30 = [p for t, p, _ in sales if t >= now - 30 * 86400]
    offers = dm.get("/marketplace-api/v2/offers", q([
        ("gameId", "rust"), ("title", title), ("orderBy", "price"), ("orderDir", "asc"), ("limit", "5"),
    ]))
    asks = [
        int(o["priceCents"])
        for o in offers.get("items") or []
        if o.get("priceCents") and not o.get("locked")
        and (o.get("attributes") or {}).get("title") == title
    ]
    base = "/marketplace-api/v1/targets-by-title/rust/"
    targets = dm.get(base + urllib.parse.quote(title, safe=""), signed_path=base + title)
    bids = [
        int(o["price"])
        for o in targets.get("orders") or []
        if o.get("price") and o.get("title") == title
        and all(v == "any" for v in (o.get("attributes") or {}).values())
    ]
    return {
        "dm_sales_7d": len(d7),
        "dm_sales_30d": len(d30),
        "dm_median_7d": statistics.median(d7) if d7 else None,
        "dm_target_sales_30d": sum(1 for t, _, k in sales if t >= now - 30 * 86400 and k == "Target"),
        "dm_best_ask": min(asks) if asks else None,
        "dm_best_target": max(bids) if bids else None,
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--candidates", type=int, default=80)
    ap.add_argument("--min-price-cents", type=int, default=300)
    ap.add_argument("--out", default="rust_universe.json")
    args = ap.parse_args()
    with urllib.request.urlopen(urllib.request.Request(WAXPEER_PRICES, headers={"Accept": "application/json"}), timeout=60) as resp:
        wax = json.load(resp)["items"]
    wax = [w for w in wax if w.get("min") and w["min"] / 10 >= args.min_price_cents]
    wax.sort(key=lambda w: w.get("count", 0), reverse=True)
    dm, now, rows = DMarket(), int(time.time()), []
    for w in wax[: args.candidates]:
        row = {"name": w["name"], "wax_count": w.get("count", 0), "wax_min": w["min"] // 10}
        try:
            row.update(dmarket_stats(dm, w["name"], now))
        except Exception as error:  # one bad title must not stop the scan
            row["error"] = str(error)[:200]
        if row.get("dm_median_7d") and row.get("dm_best_target"):
            row["target_vs_median_pct"] = round(100 * (row["dm_median_7d"] - row["dm_best_target"]) / row["dm_median_7d"], 2)
        if row.get("dm_median_7d") and row.get("dm_best_ask"):
            row["ask_vs_median_pct"] = round(100 * (row["dm_best_ask"] - row["dm_median_7d"]) / row["dm_median_7d"], 2)
        rows.append(row)
        print(json.dumps(row), flush=True)
    rows.sort(key=lambda r: r.get("dm_sales_7d", 0), reverse=True)
    with open(args.out, "w") as f:
        json.dump(rows, f, indent=1)


if __name__ == "__main__":
    main()
