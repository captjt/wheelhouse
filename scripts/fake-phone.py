#!/usr/bin/env python3
"""A stand-in phone for tests: a Web Push subscription's keys, made here, and
the one thing that can open a push sealed for it (RFC 8291, aes128gcm). The
hubs never get its private key; a test checks that what a hub kept is only
ciphertext, and that this phone opens it.

    uv run -q --with cryptography python -I scripts/fake-phone.py keys DIR
        writes DIR/phone.pem and DIR/auth, prints the subscription as JSON
    uv run -q --with cryptography python -I scripts/fake-phone.py open DIR BASE64URL
        prints what the sealed push says
"""
import base64
import hashlib
import hmac
import json
import os
import sys

from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.hazmat.primitives.ciphers.aead import AESGCM


def b64(b: bytes) -> str:
    return base64.urlsafe_b64encode(b).rstrip(b"=").decode()


def unb64(s: str) -> bytes:
    return base64.urlsafe_b64decode(s + "=" * (-len(s) % 4))


def hkdf(salt: bytes, ikm: bytes, info: bytes, n: int) -> bytes:
    prk = hmac.new(salt, ikm, hashlib.sha256).digest()
    return hmac.new(prk, info + b"\x01", hashlib.sha256).digest()[:n]


def point(k) -> bytes:
    return k.public_bytes(serialization.Encoding.X962, serialization.PublicFormat.UncompressedPoint)


def keys(d: str) -> None:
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


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "keys":
        keys(sys.argv[2])
    elif len(sys.argv) == 4 and sys.argv[1] == "open":
        open_(sys.argv[2], sys.argv[3])
    else:
        sys.exit(__doc__)
