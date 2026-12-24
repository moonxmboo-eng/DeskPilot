"""DeskPilot Streamable HTTP MCP bridge for remote clients such as Gemini.

Serves MCP over HTTP and forwards every tool call to the Medium-integrity local
daemon (start_daemon.cmd) through the authenticated loopback BridgeClient.
"""
import argparse
import contextlib

import uvicorn
from mcp.server.streamable_http_manager import StreamableHTTPSessionManager
from mcp.server.transport_security import TransportSecuritySettings
from starlette.applications import Starlette
from starlette.responses import JSONResponse
from starlette.routing import Route

from daemon import discover_daemon
from server import _detect_integrity, build_bridge_server


class _MCPApp:
    def __init__(self, manager):
        self.manager = manager

    async def __call__(self, scope, receive, send):
        await self.manager.handle_request(scope, receive, send)


def build_app(server, *, stateless=False):
    manager = StreamableHTTPSessionManager(
        app=server,
        stateless=stateless,
        security_settings=TransportSecuritySettings(enable_dns_rebinding_protection=False),
    )

    @contextlib.asynccontextmanager
    async def lifespan(app):
        async with manager.run():
            yield

    async def health(request):
        daemon = discover_daemon(timeout=0.5)
        return JSONResponse({"ok": True, "server": "DeskPilot", "daemon": bool(daemon)})

    return Starlette(
        routes=[
            Route("/health", health, methods=["GET"]),
            Route("/mcp", endpoint=_MCPApp(manager)),
        ],
        lifespan=lifespan,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--vision", action="store_true", help="Advertise the optional single-frame model tool")
    parser.add_argument("--voice", action="store_true", help="Advertise on-demand speech input")
    parser.add_argument("--host", default="127.0.0.1", help="Bind address (default 127.0.0.1)")
    parser.add_argument("--port", type=int, default=8787, help="Bind port (default 8787)")
    parser.add_argument("--stateless", action="store_true", help="Do not keep MCP sessions between requests")
    args = parser.parse_args()
    _, self_name = _detect_integrity()
    server = build_bridge_server(voice=args.voice, vision=args.vision, self_integrity=self_name)
    app = build_app(server, stateless=args.stateless)
    uvicorn.run(app, host=args.host, port=args.port)


if __name__ == "__main__":
    main()
