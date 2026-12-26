"""Offline tests for the UAC/OAuth2 + gm=6 JWE client path (issue #62)."""

from __future__ import annotations

import base64
import hashlib
import hmac
import json
import secrets
import time
import unittest

from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import padding, rsa
from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes
from cryptography.hazmat.primitives.padding import PKCS7

from emaldo_re import EmaldoClient
from emaldo_re import uac


def _b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def _b64url_dec(text: str) -> bytes:
    return base64.urlsafe_b64decode(text + "=" * (-len(text) % 4))


def _decrypt_request_jwe(compact: str, private_key) -> tuple[dict, dict, bytes]:
    """Test-side JWE decryptor for the request shape produced by uac.py."""
    protected, enc_key, iv, ct, tag = compact.split(".")
    header = json.loads(_b64url_dec(protected))
    cek = private_key.decrypt(
        _b64url_dec(enc_key),
        padding.OAEP(
            mgf=padding.MGF1(algorithm=hashes.SHA256()),
            algorithm=hashes.SHA256(),
            label=None,
        ),
    )
    mac_key, aes_key = cek[:16], cek[16:]
    al = (len(protected.encode("ascii")) * 8).to_bytes(8, "big")
    expected = hmac.new(
        mac_key,
        protected.encode("ascii") + _b64url_dec(iv) + _b64url_dec(ct) + al,
        hashlib.sha256,
    ).digest()[:16]
    assert hmac.compare_digest(expected, _b64url_dec(tag))
    d = Cipher(algorithms.AES(aes_key), modes.CBC(_b64url_dec(iv))).decryptor()
    padded = d.update(_b64url_dec(ct)) + d.finalize()
    unpadder = PKCS7(128).unpadder()
    pt = unpadder.update(padded) + unpadder.finalize()
    body = json.loads(pt.decode("utf-8"))
    resp_key = _b64url_dec(body.pop("resp_key"))
    return header, body, resp_key


class FakeResponse:
    def __init__(self, status_code=200, payload=None, text=""):
        self.status_code = status_code
        self._payload = payload
        self.text = text

    def json(self):
        if self._payload is None:
            raise ValueError("no json")
        return self._payload

    def raise_for_status(self):
        if self.status_code >= 400:
            raise RuntimeError(f"HTTP {self.status_code}")


class FakeHttp:
    def __init__(self, private_key):
        self.private_key = private_key
        self.calls = []
        self.refresh_count = 0
        self.return_401_once = False

    def post(self, url, *, data=None, json=None, headers=None, timeout=None):
        self.calls.append(("POST", url, data, json, headers))
        if url == "https://uac.emaldo.com/api/v1/auth/login-protected":
            assert json["client_id"] == "emaldo_app"
            if headers and headers.get("CF-Turnstile-Response") == "tok":
                pass
            return FakeResponse(
                200,
                {
                    "code": 0,
                    "message": "ok",
                    "data": {
                        "access_token": "access-1",
                        "refresh_token": "refresh-1",
                        "expires_in": 3600,
                        "token_type": "bearer",
                        "scope": ["blackhole:read", "blackhole:write"],
                        "user": {"id": "user-1", "email": json["account"]},
                    },
                },
            )
        if url == "https://uac.emaldo.com/api/v1/auth/refresh":
            assert json["client_id"] == "emaldo_app"
            assert json["refresh_token"].startswith("refresh-")
            self.refresh_count += 1
            n = self.refresh_count + 1
            return FakeResponse(
                200,
                {
                    "code": 0,
                    "message": "ok",
                    "data": {
                        "access_token": f"access-{n}",
                        "refresh_token": f"refresh-{n}",
                        "expires_in": 3600,
                        "token_type": "bearer",
                        "scope": ["blackhole:read", "blackhole:write"],
                    },
                },
            )
        if url == "https://uac.emaldo.com/api/v1/auth/logout":
            return FakeResponse(200, {"code": 0, "message": "ok", "data": {}})
        if url == "https://api.emaldo.com/user/password-login-status/app-1":
            return FakeResponse(
                200, {"login_allowed": False, "captcha_required": True}
            )
        if url.startswith("https://api.emaldo.com/"):
            assert headers["Authorization"].startswith("Bearer access-")
            assert data["gm"] == "6"
            assert "json" in data and "token" not in data
            if self.return_401_once:
                self.return_401_once = False
                return FakeResponse(401, {"Status": -12, "ErrorMessage": "expired"})
            header, body, resp_key = _decrypt_request_jwe(
                data["json"], self.private_key
            )
            assert header == {
                "alg": "RSA-OAEP-256",
                "enc": "A128CBC-HS256",
                "kid": "blackhole-app-body",
            }
            result = {
                "echo": body,
                "path": url.rsplit("/", 2)[-2],
            }
            return FakeResponse(
                200,
                {"Status": 1, "Result": uac.encrypt_response_jwe(result, resp_key)},
            )
        raise AssertionError(f"unexpected POST {url}")

    def get(self, url, *, headers=None, timeout=None):
        self.calls.append(("GET", url, None, None, headers))
        if url == "https://api.emaldo.com/user/password-login-status/app-1":
            return FakeResponse(
                200, {"login_allowed": False, "captcha_required": True}
            )
        return FakeResponse(404, {"error": "not found"})


class UacCryptoTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.private_key = rsa.generate_private_key(
            public_exponent=65537, key_size=2048
        )
        cls.public_b64 = base64.b64encode(
            cls.private_key.public_key().public_bytes(
                serialization.Encoding.DER,
                serialization.PublicFormat.SubjectPublicKeyInfo,
            )
        ).decode()

    def test_request_jwe_roundtrip_contains_resp_key(self):
        pub = uac.load_public_key(self.public_b64)
        payload = {"home_id": "home-1", "offset": 0}
        compact, resp_key = uac.encrypt_request_jwe(payload, pub)
        header, body, got_key = _decrypt_request_jwe(compact, self.private_key)
        self.assertEqual(header["alg"], "RSA-OAEP-256")
        self.assertEqual(header["enc"], "A128CBC-HS256")
        self.assertEqual(header["kid"], "blackhole-app-body")
        self.assertEqual(body, payload)
        self.assertEqual(got_key, resp_key)
        self.assertEqual(len(resp_key), 32)

    def test_response_dir_jwe_roundtrip_and_tamper_rejected(self):
        resp_key = secrets.token_bytes(32)
        result = {"list_homes": [{"home_id": "h1"}]}
        compact = uac.encrypt_response_jwe(result, resp_key)
        self.assertEqual(uac.decrypt_response_jwe(compact, resp_key), result)
        parts = compact.split(".")
        raw_tag = bytearray(_b64url_dec(parts[4]))
        raw_tag[0] ^= 1
        parts[4] = _b64url( bytes(raw_tag) )
        with self.assertRaises(uac.UacError):
            uac.decrypt_response_jwe(".".join(parts), resp_key)

    def test_normalize_requires_access_token_even_on_zero_code(self):
        with self.assertRaises(uac.UacError):
            uac.normalize_uac_token_response(
                {"code": 0, "message": "ok", "data": {"refresh_token": "r"}}
            )
        toks = uac.normalize_uac_token_response(
            {"code": 123, "data": {"access_token": "a", "expires_in": "60"}}
        )
        self.assertEqual((toks["access_token"], toks["expires_in"]), ("a", 60))


class UacClientTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.private_key = rsa.generate_private_key(
            public_exponent=65537, key_size=2048
        )
        cls.public_b64 = base64.b64encode(
            cls.private_key.public_key().public_bytes(
                serialization.Encoding.DER,
                serialization.PublicFormat.SubjectPublicKeyInfo,
            )
        ).decode()

    def _client(self):
        c = EmaldoClient(
            app_id="app-1",
            app_secret="secret",
            uac_public_key=self.public_b64,
        )
        c._http = FakeHttp(self.private_key)
        return c

    def test_login_uac_and_authenticated_resource_request(self):
        c = self._client()
        data = c.login_uac("user@example.com", "pw", turnstile_response="tok")
        self.assertEqual(data["access_token"], "access-1")
        self.assertEqual(data["refresh_token"], "refresh-1")
        self.assertEqual(data["user_id"], "user-1")
        s = c.export_session()
        self.assertEqual(s["auth_mode"], "oauth")
        self.assertEqual(s["access_token"], "access-1")
        self.assertEqual(s["email"], "user@example.com")
        self.assertTrue(c.is_authenticated)

        res = c.api_request("/home/list-homes/", {"home_id": "h1"})
        self.assertEqual(res["Status"], 1)
        self.assertEqual(res["Result"]["echo"]["home_id"], "h1")
        self.assertIn("gmtime", res["Result"]["echo"])
        call = [x for x in c._http.calls if x[1].startswith("https://api.")][0]
        self.assertTrue(call[4]["Authorization"].startswith("Bearer access-1"))

    def test_expired_access_token_refreshes_and_rotates(self):
        c = self._client()
        c.login_uac("user@example.com", "pw")
        s = c.export_session()
        s["access_expires_at"] = time.time() - 5
        c.import_session(s)
        res = c.api_request("/foo/", {"x": 2})
        self.assertEqual(res["Result"]["echo"]["x"], 2)
        s = c.export_session()
        self.assertEqual(s["access_token"], "access-2")
        self.assertEqual(s["refresh_token"], "refresh-2")
        self.assertEqual(c._http.refresh_count, 1)

    def test_401_triggers_single_refresh_retry(self):
        c = self._client()
        c.login_uac("user@example.com", "pw")
        c._http.return_401_once = True
        res = c.api_request("/foo/", {"x": 3})
        self.assertEqual(res["Result"]["echo"]["x"], 3)
        self.assertEqual(c._http.refresh_count, 1)

    def test_logout_clears_oauth_session(self):
        c = self._client()
        c.login_uac("user@example.com", "pw")
        c.logout_uac()
        s = c.export_session()
        self.assertFalse(c.is_authenticated)
        self.assertNotIn("access_token", s)
        self.assertNotIn("refresh_token", s)

    def test_password_login_status_watcher(self):
        c = self._client()
        status = c.password_login_status()
        self.assertEqual(
            status, {"login_allowed": False, "captcha_required": True}
        )

    def test_legacy_login_still_available(self):
        c = self._client()

        class LegacyHttp:
            def post(self, url, *, json=None, data=None, headers=None, timeout=None):
                assert url.startswith("https://api.emaldo.com/user/login/")
                return FakeResponse(200, {"Status": 1, "Result": ""})

        # Drive the legacy branch only as far as the encrypted-response path
        # can be mocked; the important check is that it does not go to UAC.
        c._http = LegacyHttp()
        with self.assertRaises(Exception):
            c.login_uac("x", "y")
        # login() with default mode uses legacy URL, not UAC.
        class Capture:
            def __init__(self):
                self.url = None

            def post(self, url, **kw):
                self.url = url
                return FakeResponse(200, {"Status": 0, "ErrorMessage": "stop"})

        cap = Capture()
        c._http = cap
        with self.assertRaises(Exception):
            c.login("user@example.com", "pw")
        self.assertTrue(cap.url.startswith("https://api.emaldo.com/user/login/"))


if __name__ == "__main__":
    unittest.main()
