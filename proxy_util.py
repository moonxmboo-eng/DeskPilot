"""Runtime proxy auto-detection for DeskPilot Python LLM/vision clients.

Policy:
  - Loopback hosts (127.0.0.1, localhost, ::1), DeepSeek (api.deepseek.com / deepseek*),
    and Basalt (*qwen4*) always connect directly (returns None).
  - All other providers resolve proxy at runtime (no hardcoded ports, no global cache):
      1) Environment variables (case-insensitive): HTTPS_PROXY > HTTP_PROXY > ALL_PROXY
         (honoring NO_PROXY / no_proxy).
      2) Windows WinINET registry (HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings):
         ProxyEnable == 1 and ProxyServer (single "host:port" or protocol-split
         "http=...;https=...;socks=..."), honoring ProxyOverride.
      3) Graceful fallback to direct (None) if no proxy is detected.
"""
from __future__ import annotations

import os
import sys
from typing import Mapping
from urllib.parse import urlparse

_WININET_REG_PATH = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings"


def is_loopback_host(host: str) -> bool:
    h = (host or "").strip().lower().strip("[]")
    if not h:
        return False
    return h in ("127.0.0.1", "localhost", "::1") or h.startswith("127.")


def is_direct_target(target_url: str, model: str = "") -> bool:
    """Return True for loopback, DeepSeek, or Basalt/Qwen4 targets that must bypass proxy."""
    m = (model or "").strip().lower()
    if m.startswith("deepseek") or "qwen4" in m:
        return True
    try:
        parsed = urlparse(target_url or "")
        host = (parsed.hostname or "").strip().lower()
    except ValueError:
        host = ""
    if is_loopback_host(host):
        return True
    if host == "deepseek.com" or host.endswith(".deepseek.com"):
        return True
    return False


def normalize_proxy_url(raw: str | None, default_scheme: str = "http") -> str | None:
    s = (raw or "").strip()
    if not s:
        return None
    if "://" in s:
        scheme, _, rest = s.partition("://")
        if not scheme.strip() or not rest.strip():
            return None
        return s
    return f"{default_scheme}://{s}"


def parse_proxy_server(proxy_server: str | None, target_scheme: str = "https") -> str | None:
    """Parse WinINET ProxyServer value (single or protocol-split) into a proxy URL with scheme."""
    raw = (proxy_server or "").strip()
    if not raw:
        return None
    if "=" not in raw:
        return normalize_proxy_url(raw, default_scheme="http")

    entries: dict[str, str] = {}
    for part in raw.split(";"):
        part = part.strip()
        if not part or "=" not in part:
            continue
        proto, _, addr = part.partition("=")
        proto = proto.strip().lower()
        addr = addr.strip()
        if proto and addr:
            entries[proto] = addr

    if not entries:
        return None

    scheme = (target_scheme or "https").strip().lower()
    order = ("https", "http", "socks") if scheme == "https" else ("http", "https", "socks")
    for proto in order:
        if proto in entries:
            default_scheme = "socks5" if proto == "socks" else "http"
            url = normalize_proxy_url(entries[proto], default_scheme=default_scheme)
            if url:
                return url
    return None


def host_matches_bypass_rules(host: str, rules: str | None) -> bool:
    """Match a target hostname against NO_PROXY (comma) or WinINET ProxyOverride (semicolon)."""
    h = (host or "").strip().lower().strip("[]")
    if not h or not rules:
        return False

    for raw_rule in rules.replace(";", ",").split(","):
        rule = raw_rule.strip().lower()
        if not rule:
            continue
        if rule == "*":
            return True
        if rule == "<local>":
            if "." not in h or h == "localhost":
                return True
            continue
        # Strip optional :port suffix (not IPv6 bracketed literals)
        if not rule.startswith("[") and rule.count(":") == 1:
            rule = rule.split(":", 1)[0].strip()
        if not rule:
            continue
        if rule == h:
            return True
        if rule.startswith("*."):
            suffix = rule[1:]  # ".example.com"
            if h.endswith(suffix) or h == suffix[1:]:
                return True
        elif rule.startswith("."):
            if h.endswith(rule) or h == rule[1:]:
                return True
        elif rule.endswith("*"):
            prefix = rule[:-1]
            if prefix and h.startswith(prefix):
                return True
    return False


def resolve_wininet_proxy(
    proxy_enable: int | None,
    proxy_server: str | None,
    proxy_override: str | None = None,
    *,
    target_host: str = "",
    target_scheme: str = "https",
) -> str | None:
    """Pure resolution helper for WinINET registry values (unit-testable without touching registry)."""
    if proxy_enable != 1:
        return None
    if target_host and host_matches_bypass_rules(target_host, proxy_override):
        return None
    return parse_proxy_server(proxy_server, target_scheme=target_scheme)


def _read_wininet_proxy_from_registry(target_host: str, target_scheme: str) -> str | None:
    if sys.platform != "win32":
        return None
    try:
        import winreg

        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, _WININET_REG_PATH) as key:
            try:
                enable, _ = winreg.QueryValueEx(key, "ProxyEnable")
            except OSError:
                return None
            if int(enable) != 1:
                return None
            try:
                server, _ = winreg.QueryValueEx(key, "ProxyServer")
            except OSError:
                return None
            try:
                override, _ = winreg.QueryValueEx(key, "ProxyOverride")
            except OSError:
                override = None
        return resolve_wininet_proxy(
            int(enable),
            str(server) if server is not None else None,
            str(override) if override is not None else None,
            target_host=target_host,
            target_scheme=target_scheme,
        )
    except Exception:
        return None


def detect_proxy_for_url(
    target_url: str,
    *,
    model: str = "",
    environ: Mapping[str, str] | None = None,
) -> str | None:
    """Detect runtime proxy URL for target_url. Returns None for direct connection."""
    if is_direct_target(target_url, model=model):
        return None

    try:
        parsed = urlparse(target_url or "")
        target_host = (parsed.hostname or "").strip().lower()
        target_scheme = (parsed.scheme or "https").strip().lower()
    except ValueError:
        target_host = ""
        target_scheme = "https"

    env = os.environ if environ is None else environ
    no_proxy = env.get("NO_PROXY") or env.get("no_proxy") or ""
    if target_host and host_matches_bypass_rules(target_host, no_proxy):
        return None

    for key in ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"):
        val = env.get(key)
        if val and val.strip():
            url = normalize_proxy_url(val, default_scheme="http")
            if url:
                return url

    return _read_wininet_proxy_from_registry(target_host, target_scheme)
