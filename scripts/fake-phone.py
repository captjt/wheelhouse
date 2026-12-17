#!/usr/bin/env python3
"""A stand-in phone for tests: Web Push keys/decryption (RFC 8291, aes128gcm)
and a change-feed client (snapshot, long-polled changes, and a resnapshot on 410).

    uv run -q --with cryptography python -I scripts/fake-phone.py keys DIR
        writes DIR/phone.pem and DIR/auth, prints the subscription as JSON
    uv run -q --with cryptography python -I scripts/fake-phone.py open DIR BASE64URL
        prints what the sealed push says
    python3 scripts/fake-phone.py feed --url http://127.0.0.1:PORT --out OUT.jsonl [...]
        takes GET /api/v1/snapshot, follows GET /api/v1/changes, handles 410
        cursor_expired by dropping cached state and resnapshotting, and records
        when each change became visible. Uses stdlib Python 3 only.
"""
import argparse
import base64
import hashlib
import hmac
import http.client
import json
import os
import sys
import time
import urllib.parse


def b64(b: bytes) -> str:
    return base64.urlsafe_b64encode(b).rstrip(b"=").decode()


def unb64(s: str) -> bytes:
    return base64.urlsafe_b64decode(s + "=" * (-len(s) % 4))


def hkdf(salt: bytes, ikm: bytes, info: bytes, n: int) -> bytes:
    prk = hmac.new(salt, ikm, hashlib.sha256).digest()
    return hmac.new(prk, info + b"\x01", hashlib.sha256).digest()[:n]


def point(k) -> bytes:
    from cryptography.hazmat.primitives import serialization

    return k.public_bytes(serialization.Encoding.X962, serialization.PublicFormat.UncompressedPoint)


def keys(d: str) -> None:
    from cryptography.hazmat.primitives import serialization
    from cryptography.hazmat.primitives.asymmetric import ec

    os.makedirs(d, exist_ok=True)
    priv = ec.generate_private_key(ec.SECP256R1())
    auth = os.urandom(16)
    with open(os.path.join(d, "phone.pem"), "wb") as f:
        f.write(priv.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()))
    with open(os.path.join(d, "auth"), "w") as f:
        f.write(b64(auth))
    # A push service no test ever reaches: with WH_PUSH_SINK set, nothing is sent.
    endpoint = "https://push.invalid/phone/" + b64(os.urandom(8))
    print(json.dumps({"endpoint": endpoint, "keys": {"p256dh": b64(point(priv.public_key())), "auth": b64(auth)}}))


def open_(d: str, sealed: str) -> None:
    from cryptography.hazmat.primitives import serialization
    from cryptography.hazmat.primitives.asymmetric import ec
    from cryptography.hazmat.primitives.ciphers.aead import AESGCM

    with open(os.path.join(d, "phone.pem"), "rb") as f:
        priv = serialization.load_pem_private_key(f.read(), None)
    with open(os.path.join(d, "auth")) as f:
        auth = unb64(f.read().strip())
    body = unb64(sealed)
    salt, rs, idlen = body[:16], int.from_bytes(body[16:20], "big"), body[20]
    sender = body[21 : 21 + idlen]
    ciphertext = body[21 + idlen :]
    assert idlen == 65 and len(ciphertext) <= rs, "not one aes128gcm record"
    shared = priv.exchange(ec.ECDH(), ec.EllipticCurvePublicKey.from_encoded_point(ec.SECP256R1(), sender))
    ikm = hkdf(auth, shared, b"WebPush: info\x00" + point(priv.public_key()) + sender, 32)
    cek = hkdf(salt, ikm, b"Content-Encoding: aes128gcm\x00", 16)
    nonce = hkdf(salt, ikm, b"Content-Encoding: nonce\x00", 12)
    plain = AESGCM(cek).decrypt(nonce, ciphertext, None).rstrip(b"\x00")
    assert plain.endswith(b"\x02"), "not the last record"
    sys.stdout.write(plain[:-1].decode())


def subject_key(subj: dict) -> str:
    kind = subj.get("kind", "other")
    if kind == "run":
        return f"run:{subj.get('run', '')}"
    if kind == "worker":
        return f"worker:{subj.get('worker', '')}"
    if kind == "provider":
        return f"provider:{subj.get('provider', '')}"
    if kind == "pool":
        return f"pool:{subj.get('pool', '')}"
    if kind == "docket":
        return f"docket:{subj.get('docket', '')}"
    if kind == "effect":
        return f"effect:{subj.get('effect', '')}"
    if kind == "lineage":
        return f"lineage:{subj.get('lineage', '')}"
    return f"{kind}:unknown"


def compact_summary(subj: dict, obj) -> dict:
    """Keep compact fields needed for latency and visibility checks."""
    if not isinstance(obj, dict):
        return {}
    kind = subj.get("kind")
    if kind == "run":
        out = {"status": obj.get("status"), "docket": obj.get("docket")}
        attempts = obj.get("attempts") or []
        if attempts:
            cur = attempts[-1]
            out["attempt_n"] = cur.get("n")
            out["phase"] = cur.get("phase")
            out["reason"] = cur.get("reason")
            out["obs"] = (cur.get("observation") or {}).get("quality") if isinstance(cur.get("observation"), dict) else None
        return out
    if kind == "effect":
        return {"state": obj.get("state"), "op_key": obj.get("op_key"), "sends": obj.get("sends")}
    if kind == "worker":
        return {"state": obj.get("state"), "label": obj.get("label")}
    if kind == "docket":
        return {"head": obj.get("head"), "status": obj.get("status")}
    return {}


class HttpClient:
    def __init__(self, base_url: str, timeout_s: float = 30.0):
        parsed = urllib.parse.urlparse(base_url)
        self.host = parsed.hostname or "127.0.0.1"
        self.port = parsed.port or (443 if parsed.scheme == "https" else 80)
        self.timeout_s = timeout_s
        self.conn = None

    def _connect(self):
        if self.conn is not None:
            try:
                self.conn.close()
            except Exception:
                pass
        self.conn = http.client.HTTPConnection(self.host, self.port, timeout=self.timeout_s)

    def get_json(self, path: str) -> tuple[int, dict]:
        last_err = None
        for attempt in range(2):
            if self.conn is None:
                self._connect()
            try:
                self.conn.request("GET", path, headers={"x-wheelhouse": "1", "connection": "keep-alive"})
                resp = self.conn.getresponse()
                raw = resp.read()
                status = resp.status
                body = json.loads(raw.decode("utf-8")) if raw else {}
                return status, body
            except (http.client.HTTPException, OSError) as e:
                last_err = e
                self._connect()
                if attempt == 1:
                    raise
        raise last_err


def now_ms() -> int:
    return time.time_ns() // 1_000_000


def cursor_seq(cur: str) -> int:
    parts = cur.split(".")
    if len(parts) != 3 or parts[0] != "c1":
        raise RuntimeError(f"malformed feed cursor: {cur!r}")
    return int(parts[2])


def feed(argv: list[str]) -> None:
    p = argparse.ArgumentParser(prog="fake-phone.py feed")
    p.add_argument("--url", required=True)
    p.add_argument("--out", required=True)
    p.add_argument("--client-id", default="phone-1")
    p.add_argument("--kinds", default="")
    p.add_argument("--wait-ms", type=int, default=2000)
    p.add_argument("--limit", type=int, default=500)
    p.add_argument("--snapshot-limit", type=int, default=200)
    p.add_argument("--ready-file", default="")
    p.add_argument("--stop-file", default="")
    p.add_argument("--force-410-file", default="")
    p.add_argument("--max-seconds", type=float, default=300.0)
    args = p.parse_args(argv)

    client = HttpClient(args.url, timeout_s=max(10.0, args.wait_ms / 1000.0 + 10.0))
    state: dict[str, tuple[int, dict]] = {}
    out_f = open(args.out, "w", encoding="utf-8", buffering=1)

    def write_rec(rec: dict) -> None:
        out_f.write(json.dumps(rec, separators=(",", ":")) + "\n")

    def take_snapshot() -> tuple[str, int, int]:
        state.clear()
        page_token = None
        cursor = ""
        pages = 0
        total = 0
        retries_410 = 0
        while True:
            params = [("limit", str(args.snapshot_limit))]
            if args.kinds:
                params.append(("kinds", args.kinds))
            if page_token:
                params.append(("page", page_token))
            qs = urllib.parse.urlencode(params)
            status, body = client.get_json(f"/api/v1/snapshot?{qs}")
            if status == 410:
                code = (body.get("error") or {}).get("code")
                if code != "cursor_expired":
                    raise RuntimeError(f"snapshot HTTP 410 without cursor_expired: code={code!r} body={body}")
                retries_410 += 1
                if retries_410 > 20:
                    raise RuntimeError("snapshot hit >20 consecutive 410 cursor_expired responses")
                # Snapshot token expired mid-snapshot; back off briefly and restart cleanly.
                time.sleep(0.05)
                state.clear()
                page_token = None
                pages = 0
                total = 0
                continue
            if status != 200:
                raise RuntimeError(f"snapshot failed HTTP {status}: {body}")
            pages += 1
            cursor = body["cursor"]
            for item in body.get("items", []):
                key = subject_key(item["subject"])
                seq = int(item["seq"])
                prev = state.get(key)
                if prev is None or seq > prev[0]:
                    state[key] = (seq, compact_summary(item["subject"], item.get("object")))
                total += 1
            page_token = body.get("page")
            if not page_token:
                break
        ts = now_ms()
        write_rec(
            {
                "type": "snapshot_done",
                "client": args.client_id,
                "cursor": cursor,
                "next_seq": cursor_seq(cursor),
                "pages": pages,
                "items": total,
                "visible_ms": ts,
                "ts_ms": ts,
            }
        )
        return cursor, pages, total

    cursor, _, _ = take_snapshot()
    if args.ready_file:
        with open(args.ready_file, "w", encoding="utf-8") as rf:
            rf.write(f"{cursor}\n")

    deadline = time.monotonic() + args.max_seconds
    changes_seen = 0
    resnapshots_410 = 0
    polls = 0
    last_410_trigger = ""
    draining = False

    while time.monotonic() < deadline:
        if not draining and args.stop_file and os.path.exists(args.stop_file):
            draining = True

        # Optional seeded 410 trigger: send a real request with a stale epoch cursor
        # so the hub itself answers HTTP 410 cursor_expired, exercising the client's resnapshot.
        use_cursor = cursor
        triggered_410 = False
        if not draining and args.force_410_file and os.path.exists(args.force_410_file):
            try:
                with open(args.force_410_file, "r", encoding="utf-8") as ff:
                    tok = ff.read().strip()
            except FileNotFoundError:
                tok = ""
            if tok and tok != last_410_trigger:
                last_410_trigger = tok
                use_cursor = "c1.0000000000000000.0"
                triggered_410 = True

        wait = 0 if draining else args.wait_ms
        params = [("cursor", use_cursor), ("limit", str(args.limit)), ("wait_ms", str(wait))]
        if args.kinds:
            params.append(("kinds", args.kinds))
        qs = urllib.parse.urlencode(params)
        try:
            status, body = client.get_json(f"/api/v1/changes?{qs}")
        except Exception as e:
            write_rec({"type": "transport_error", "client": args.client_id, "error": str(e), "ts_ms": now_ms()})
            if draining:
                break
            time.sleep(0.05)
            continue

        polls += 1
        if status == 410:
            code = (body.get("error") or {}).get("code")
            if code != "cursor_expired":
                write_rec({"type": "protocol_error", "client": args.client_id, "status": 410, "code": code, "body": body, "ts_ms": now_ms()})
                raise RuntimeError(f"changes HTTP 410 without cursor_expired: code={code!r} body={body}")
            resnapshots_410 += 1
            t0 = now_ms()
            cursor, pages, items = take_snapshot()
            t1 = now_ms()
            write_rec(
                {
                    "type": "resnapshot_410",
                    "client": args.client_id,
                    "status": 410,
                    "code": code,
                    "triggered": triggered_410,
                    "pages": pages,
                    "items": items,
                    "cursor": cursor,
                    "next_seq": cursor_seq(cursor),
                    "visible_ms": t1,
                    "ts_ms": t1,
                    "took_ms": t1 - t0,
                }
            )
            continue

        if status != 200:
            write_rec({"type": "http_error", "client": args.client_id, "status": status, "body": body, "ts_ms": now_ms()})
            if draining:
                break
            time.sleep(0.05)
            continue

        visible_ms = now_ms()
        page_changes = body.get("changes", [])
        poll_seqs = []
        for ch in page_changes:
            key = subject_key(ch["subject"])
            seq = int(ch["seq"])
            poll_seqs.append(seq)
            op = ch.get("op", "upsert")
            prev = state.get(key)
            if prev is not None and seq <= prev[0]:
                continue
            summary = compact_summary(ch["subject"], ch.get("object")) if op != "remove" else {}
            if op == "remove":
                state.pop(key, None)
            else:
                state[key] = (seq, summary)
            changes_seen += 1

        cursor = body["next"]
        more = bool(body.get("more", False))
        write_rec(
            {
                "type": "poll",
                "client": args.client_id,
                "next": cursor,
                "next_seq": cursor_seq(cursor),
                "seqs": poll_seqs,
                "count": len(page_changes),
                "more": more,
                "visible_ms": visible_ms,
            }
        )
        if draining and not more:
            break

    write_rec(
        {
            "type": "done",
            "client": args.client_id,
            "cursor": cursor,
            "polls": polls,
            "changes_seen": changes_seen,
            "resnapshots_410": resnapshots_410,
            "subjects_held": len(state),
            "runs_held": sum(1 for k in state if k.startswith("run:")),
            "effects_held": sum(1 for k in state if k.startswith("effect:")),
            "ts_ms": now_ms(),
        }
    )
    out_f.close()


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "keys":
        keys(sys.argv[2])
    elif len(sys.argv) == 4 and sys.argv[1] == "open":
        open_(sys.argv[2], sys.argv[3])
    elif len(sys.argv) >= 2 and sys.argv[1] == "feed":
        feed(sys.argv[2:])
    else:
        sys.exit(__doc__)
