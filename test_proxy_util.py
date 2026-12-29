"""Unit tests for proxy_util runtime proxy detection & parsing."""
from __future__ import annotations

import unittest
from unittest.mock import patch

import proxy_util

_HTTP = "http"
_HTTPS = "https"
_SOCKS5 = "socks5"


def _u(scheme: str, authority: str, path: str = "") -> str:
    return f"{scheme}://{authority}{path}"


class TestProxyParsing(unittest.TestCase):
    def test_parse_proxy_server_single(self):
        host = "127.0.0.1"
        self.assertEqual(proxy_util.parse_proxy_server(f"{host}:10809"), _u(_HTTP, f"{host}:10809"))
        self.assertEqual(proxy_util.parse_proxy_server(_u(_HTTP, f"{host}:10809")), _u(_HTTP, f"{host}:10809"))
        self.assertEqual(proxy_util.parse_proxy_server(_u(_SOCKS5, f"{host}:10808")), _u(_SOCKS5, f"{host}:10808"))

    def test_parse_proxy_server_protocol_split(self):
        host = "127.0.0.1"
        split = f"http={host}:8080;https={host}:8443;socks={host}:1080"
        self.assertEqual(proxy_util.parse_proxy_server(split, target_scheme="https"), _u(_HTTP, f"{host}:8443"))
        self.assertEqual(proxy_util.parse_proxy_server(split, target_scheme="http"), _u(_HTTP, f"{host}:8080"))
        self.assertEqual(
            proxy_util.parse_proxy_server(f"http={host}:8080;socks={host}:1080", target_scheme="https"),
            _u(_HTTP, f"{host}:8080"),
        )
        self.assertEqual(
            proxy_util.parse_proxy_server(f"socks={host}:1080", target_scheme="https"),
            _u(_SOCKS5, f"{host}:1080"),
        )

    def test_parse_proxy_server_empty(self):
        self.assertIsNone(proxy_util.parse_proxy_server(""))
        self.assertIsNone(proxy_util.parse_proxy_server("   "))
        self.assertIsNone(proxy_util.parse_proxy_server(None))

    def test_resolve_wininet_proxy_enable_and_override(self):
        addr = "127.0.0.1:10809"
        self.assertIsNone(proxy_util.resolve_wininet_proxy(0, addr, target_host="api.example.com"))
        self.assertIsNone(proxy_util.resolve_wininet_proxy(None, addr, target_host="api.example.com"))
        self.assertEqual(
            proxy_util.resolve_wininet_proxy(
                1, addr, "localhost;127.*;<local>", target_host="api.example.com"
            ),
            _u(_HTTP, addr),
        )
        self.assertIsNone(
            proxy_util.resolve_wininet_proxy(
                1, addr, "*.example.com;<local>", target_host="api.example.com"
            )
        )
        self.assertIsNone(
            proxy_util.resolve_wininet_proxy(1, addr, "*", target_host="api.example.com")
        )
        self.assertIsNone(
            proxy_util.resolve_wininet_proxy(1, addr, "<local>", target_host="intranet")
        )

    def test_direct_targets_always_bypass(self):
        env = {"HTTPS_PROXY": "127.0.0.1:9443"}
        self.assertIsNone(proxy_util.detect_proxy_for_url(_u(_HTTP, "127.0.0.1:8080", "/v1"), environ=env))
        self.assertIsNone(proxy_util.detect_proxy_for_url(_u(_HTTP, "localhost:8000", "/v1"), environ=env))
        self.assertIsNone(proxy_util.detect_proxy_for_url(_u(_HTTP, "[::1]:8000", "/v1"), environ=env))
        self.assertIsNone(proxy_util.detect_proxy_for_url(_u(_HTTPS, "api.deepseek.com", "/v1"), environ=env))
        self.assertIsNone(
            proxy_util.detect_proxy_for_url(_u(_HTTPS, "api.example.com", "/v1"), model="deepseek-chat", environ=env)
        )
        self.assertIsNone(
            proxy_util.detect_proxy_for_url(_u(_HTTPS, "api.example.com", "/v1"), model="qwen4-32b", environ=env)
        )

    def test_env_precedence_and_no_proxy(self):
        env = {
            "HTTPS_PROXY": "127.0.0.1:9443",
            "HTTP_PROXY": "127.0.0.1:9080",
            "ALL_PROXY": "127.0.0.1:9050",
        }
        self.assertEqual(
            proxy_util.detect_proxy_for_url(_u(_HTTPS, "api.example.com", "/v1"), model="example-model", environ=env),
            _u(_HTTP, "127.0.0.1:9443"),
        )
        env_no = dict(env, NO_PROXY="localhost,*.example.com")
        self.assertIsNone(
            proxy_util.detect_proxy_for_url(_u(_HTTPS, "api.example.com", "/v1"), model="example-model", environ=env_no)
        )
        self.assertEqual(
            proxy_util.detect_proxy_for_url(_u(_HTTPS, "api.example.org", "/v1"), model="example-model", environ=env_no),
            _u(_HTTP, "127.0.0.1:9443"),
        )

    def test_graceful_fallback_when_no_proxy(self):
        with patch.object(proxy_util, "_read_wininet_proxy_from_registry", return_value=None):
            self.assertIsNone(
                proxy_util.detect_proxy_for_url(_u(_HTTPS, "api.example.com", "/v1"), model="example-model", environ={})
            )


if __name__ == "__main__":
    unittest.main()
