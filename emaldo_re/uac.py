"""UAC/OAuth2 helpers for the Emaldo cloud API (issue #62).

App 3.0.1 moved user authentication to ``uac.emaldo.com`` (OAuth2 +
Cloudflare Turnstile) and authenticated resource calls to a ``gm=6``
JWE + ``Authorization: Bearer`` envelope on the same ``/<path>/<APP_ID>``
URLs.  The legacy RC4/gm=1 flow still works during the grace period;
this module implements the replacement path without touching the older
one.

The UAC login/refresh/logout calls are plain JSON; only resource calls
use the JWE envelope.  A request JWE carries a random 32-byte
``resp_key`` inside the encrypted JSON; the server encrypts ``Result``
as a ``dir``/``A128CBC-HS256`` JWE under that key.
"""

from __future__ import annotations

import base64
import json
import secrets
from typing import Any

from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import padding
from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes
from cryptography.hazmat.primitives.hmac import HMAC
from cryptography.hazmat.primitives.padding import PKCS7

UAC_HOST = "uac.emaldo.com"
UAC_CLIENT_ID = "emaldo_app"

# Public u3.e build constant from the 3.0.1 APK (public key, not a secret).
UAC_PUBLIC_KEY_DER_B64 = (
    "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAzltR7SC4wVUQHPTiA7vk"
    "J2nMt77E+CfSO6CDpgSQYSJmgOxQ5F5cRGdSABfTFGPLHTMSNnvRtDdrfiaNNg2"
    "NdIFQFCYuHEtjsTXDgC+6ZeLwLdmzY+etxukkjUHF6FK3PNPE05nmnwEiLROTZR"
    "727iyv7Y9GMdKQrwfpCKtg8ra3DXMaHZNh1uPHt4GetYlnWdsDjz97i+Tr1WV36"
    "RXtta0IYkNe78ehyAUmmsMZvbpvS1hb5B6Jpp4vQ7wlZZa7DofSIQBJ5SzCiBkP"
    "NIgvbXmrv1b+Q6GiHoPrX3WCwcpT3KVUr+5LGWuU2mc+LZBUb2iHAV1u++PlP1u"
    "TSr+dhQIDAQAB"
)

JWE_KID = "blackhole-app-body"
JWE_ALG = "RSA-OAEP-256"
JWE_ENC = "A128CBC-HS256"


class UacError(Exception):
    """Raised when UAC login/JWE operations fail."""


def b64url_encode(data: bytes) -> str:
    """Base64url without padding (JWE compact serialization)."""
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def b64url_decode(text: str) -> bytes:
    """Decode unpadded base64url."""
    pad = "=" * (-len(text) % 4)
    return base64.urlsafe_b64decode(text + pad)


def load_public_key(der_b64: str | None = None):
    """Load the UAC RSA public key from the embedded SPKI DER constant."""
    b64 = der_b64 or UAC_PUBLIC_KEY_DER_B64
    der = base64.b64decode(b64)
    key = serialization.load_der_public_key(der)
    if not hasattr(key, "encrypt"):
        raise UacError("UAC public key is not an RSA public key")
    return key


def _aes_cbc_encrypt(key: bytes, iv: bytes, plaintext: bytes) -> bytes:
    padder = PKCS7(128).padder()
    padded = padder.update(plaintext) + padder.finalize()
    encryptor = Cipher(algorithms.AES(key), modes.CBC(iv)).encryptor()
    return encryptor.update(padded) + encryptor.finalize()


def _aes_cbc_decrypt(key: bytes, iv: bytes, ciphertext: bytes) -> bytes:
    decryptor = Cipher(algorithms.AES(key), modes.CBC(iv)).decryptor()
    padded = decryptor.update(ciphertext) + decryptor.finalize()
    unpadder = PKCS7(128).unpadder()
    return unpadder.update(padded) + unpadder.finalize()


def _a128cbc_hs256_tag(
    mac_key: bytes, protected: str, iv: bytes, ciphertext: bytes
) -> bytes:
    """HMAC-SHA256 truncated to 128 bits over AAD || IV || CT || AL."""
    al = (len(protected.encode("ascii")) * 8).to_bytes(8, "big")
    mac = HMAC(mac_key, hashes.SHA256())
    mac.update(protected.encode("ascii"))
    mac.update(iv)
    mac.update(ciphertext)
    mac.update(al)
    return mac.finalize()[:16]


def encrypt_request_jwe(
    payload: dict[str, Any],
    public_key: Any | None = None,
    *,
    resp_key: bytes | None = None,
) -> tuple[str, bytes]:
    """Encrypt an API request payload as a compact JWE.

    Returns ``(jwe_compact, resp_key)``.  The payload object gets a new
    ``resp_key`` member (base64url of the 32-byte key) before encryption,
    matching the app's ``vb4`` JWE builder.
    """
    if not isinstance(payload, dict):
        raise UacError("UAC JWE payload must be a JSON object")
    key = public_key if public_key is not None else load_public_key()
    if resp_key is None:
        resp_key = secrets.token_bytes(32)
    elif len(resp_key) != 32:
        raise UacError("resp_key must be 32 bytes")

    body = dict(payload)
    body["resp_key"] = b64url_encode(resp_key)
    plaintext = json.dumps(body, separators=(",", ":")).encode("utf-8")

    header = {"alg": JWE_ALG, "enc": JWE_ENC, "kid": JWE_KID}
    protected = b64url_encode(
        json.dumps(header, separators=(",", ":"), sort_keys=True).encode("utf-8")
    )
    cek = secrets.token_bytes(32)
    mac_key, enc_key = cek[:16], cek[16:]
    iv = secrets.token_bytes(16)
    ciphertext = _aes_cbc_encrypt(enc_key, iv, plaintext)
    tag = _a128cbc_hs256_tag(mac_key, protected, iv, ciphertext)
    encrypted_key = key.encrypt(
        cek,
        padding.OAEP(
            mgf=padding.MGF1(algorithm=hashes.SHA256()),
            algorithm=hashes.SHA256(),
            label=None,
        ),
    )
    compact = ".".join(
        [
            protected,
            b64url_encode(encrypted_key),
            b64url_encode(iv),
            b64url_encode(ciphertext),
            b64url_encode(tag),
        ]
    )
    return compact, resp_key


def decrypt_response_jwe(
    compact: str, resp_key: bytes, *, private_key: Any | None = None
) -> Any:
    """Decrypt a UAC response ``Result`` JWE.

    Response JWEs use ``dir``/``A128CBC-HS256`` with ``resp_key`` as the
    CEK (first 16 bytes HMAC key, last 16 bytes AES key).  For a
    hypothetical RSA response JWE a private key can be supplied, but the
    app's observed response is direct-key encryption.
    """
    parts = compact.split(".")
    if len(parts) != 5:
        raise UacError("response Result is not a 5-part compact JWE")
    protected_b64, encrypted_key_b64, iv_b64, ct_b64, tag_b64 = parts
    try:
        header = json.loads(b64url_decode(protected_b64))
    except Exception as exc:
        raise UacError(f"invalid response JWE header: {exc}") from exc

    alg = header.get("alg")
    enc = header.get("enc")
    if enc != JWE_ENC:
        raise UacError(f"unsupported response JWE enc: {enc!r}")

    if alg == "dir":
        if len(resp_key) != 32:
            raise UacError("resp_key must be 32 bytes")
        cek = resp_key
    elif alg == JWE_ALG and private_key is not None:
        cek = private_key.decrypt(
            b64url_decode(encrypted_key_b64),
            padding.OAEP(
                mgf=padding.MGF1(algorithm=hashes.SHA256()),
                algorithm=hashes.SHA256(),
                label=None,
            ),
        )
    else:
        raise UacError(f"unsupported response JWE alg: {alg!r}")

    mac_key, enc_key = cek[:16], cek[16:]
    iv = b64url_decode(iv_b64)
    ciphertext = b64url_decode(ct_b64)
    tag = b64url_decode(tag_b64)
    expected = _a128cbc_hs256_tag(mac_key, protected_b64, iv, ciphertext)
    if not secrets.compare_digest(tag[:16], expected):
        raise UacError("response JWE authentication tag mismatch")

    plaintext = _aes_cbc_decrypt(enc_key, iv, ciphertext)
    text = plaintext.decode("utf-8")
    try:
        return json.loads(text)
    except json.JSONDecodeError:
        return text


def encrypt_response_jwe(result: Any, resp_key: bytes) -> str:
    """Encrypt a ``Result`` value as a ``dir``/A128CBC-HS256 JWE.

    Used by the offline tests and useful for local/mock UAC servers.  The
    real server generates the same compact shape with ``resp_key``.
    """
    if isinstance(result, (dict, list)):
        plaintext = json.dumps(result, separators=(",", ":")).encode("utf-8")
    elif isinstance(result, str):
        plaintext = result.encode("utf-8")
    else:
        plaintext = json.dumps(result, separators=(",", ":")).encode("utf-8")
    header = {"alg": "dir", "enc": JWE_ENC}
    protected = b64url_encode(
        json.dumps(header, separators=(",", ":"), sort_keys=True).encode("utf-8")
    )
    iv = secrets.token_bytes(16)
    mac_key, enc_key = resp_key[:16], resp_key[16:]
    ciphertext = _aes_cbc_encrypt(enc_key, iv, plaintext)
    tag = _a128cbc_hs256_tag(mac_key, protected, iv, ciphertext)
    return ".".join(
        [
            protected,
            "",
            b64url_encode(iv),
            b64url_encode(ciphertext),
            b64url_encode(tag),
        ]
    )


def normalize_uac_token_response(response: dict[str, Any]) -> dict[str, Any]:
    """Extract the UAC token data from a UacResponse envelope.

    Success is gated on a non-empty ``access_token`` (not on the numeric
    ``code``), matching the app's handler.
    """
    data = response.get("data") if isinstance(response, dict) else None
    if not isinstance(data, dict) or not data.get("access_token"):
        message = response.get("message") if isinstance(response, dict) else ""
        raise UacError(f"UAC login/refresh failed: {message or response!r}")
    tokens = {
        "access_token": data["access_token"],
        "refresh_token": data.get("refresh_token", ""),
        "token_type": data.get("token_type", "bearer"),
        "expires_in": int(data.get("expires_in") or 3600),
        "scope": data.get("scope", []),
    }
    if isinstance(data.get("user"), dict):
        tokens["user"] = data["user"]
    return tokens
