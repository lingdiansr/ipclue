#!/usr/bin/env python3
"""Minimal local mock provider for the portal/Flatpak E2E probe."""

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--bind", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=18080)
    parser.add_argument(
        "--file",
        type=Path,
        default=Path(__file__).with_name("geolocate.json"),
    )
    args = parser.parse_args()
    payload = args.file.read_bytes()

    class Handler(BaseHTTPRequestHandler):
        def _serve(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            if length:
                self.rfile.read(length)
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        do_GET = _serve
        do_POST = _serve

    server = ThreadingHTTPServer((args.bind, args.port), Handler)
    print(
        f"mock provider listening on http://{args.bind}:{args.port}/geolocate.json",
        flush=True,
    )
    server.serve_forever()


if __name__ == "__main__":
    main()
