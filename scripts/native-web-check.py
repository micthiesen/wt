#!/usr/bin/env python3
"""Exercise the phone page (`[web]`) over HTTPS against an isolated service.

What it proves is what a stranger on the network, another web site and a
flaky connection can and cannot do. The manager's Claude is a stub that never
starts a session, so every message stays with wt; `claude_conversation` and
the wt-web unit tests cover what a real one records.
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
from pathlib import Path
import re
import socket
import ssl
import subprocess
import tempfile
import time
import uuid

from native_service import stop_services

TLS = ssl._create_unverified_context()


class Page:
    def __init__(self, port: int):
        self.port = port

    def ask(self, method: str, path: str, body=None, cookie=None, headers=None, page=True):
        connection = http.client.HTTPSConnection("127.0.0.1", self.port, context=TLS, timeout=10)
        sent = {"x-wt": "1"} if page else {}
        if cookie:
            sent["cookie"] = cookie
        sent.update(headers or {})
        connection.request(method, path, None if body is None else json.dumps(body), sent)
        return connection.getresponse()

    def status(self, *args, **kwargs) -> int:
        response = self.ask(*args, **kwargs)
        response.read()
        return response.status

    def answers(self) -> bool:
        try:
            return self.status("GET", "/") == 200
        except OSError:
            return False

    def frame(self, cookie: str) -> dict:
        """The first line of a new stream: everything the page shows."""
        line = self.ask("GET", "/api/stream", cookie=cookie).readline()
        return json.loads(line)


def wait_for(what: str, holds, seconds: float = 15):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if holds():
            return
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for {what}")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, required=True, help="built native wt executable")
    binary = parser.parse_args().binary.resolve()
    with tempfile.TemporaryDirectory(prefix="wt-native-web-") as scratch:
        root = Path(scratch).resolve()
        home, repo, bin_dir, state = root / "home", root / "repo", root / "bin", root / "state"
        for directory in (home, bin_dir, state, root / "worktrees"):
            directory.mkdir()
        subprocess.run(["git", "init", "--quiet", "-b", "main", str(repo)], check=True, timeout=10)
        stub = bin_dir / "claude"
        stub.write_text("#!/bin/sh\nexit 1\n")
        stub.chmod(0o755)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        config = root / "config.toml"

        def configure(web: str) -> None:
            config.write_text(
                f'[paths]\nmain_clone = "{repo}"\nworktree_root = "{root / "worktrees"}"\n'
                f'cache_db = "{root / "cache" / "query.sqlite"}"\nstate_db = "{state / "wt.sqlite"}"\n'
                f'[branch]\nprefix = "test"\nbase = "main"\n[skills]\nstartup_check = false\n{web}')

        env = {**os.environ, "HOME": str(home), "WT_CONFIG": str(config), "WT_REPO_CONFIG": str(config),
               "PATH": f"{bin_dir}:{os.environ['PATH']}", "WT_TMUX_SOCKET": f"wt-web-{os.getpid()}",
               "WT_GITHUB": "off", "WT_AUTOMATIONS": "off", "WT_UPDATE": "off", "WT_SKILLS": "off"}

        def wt(*argv: str, ok: bool = True) -> str:
            done = subprocess.run([str(binary), *argv], cwd=repo, env=env, text=True, capture_output=True, timeout=90)
            assert (done.returncode == 0) == ok, f"wt {argv}: {done.returncode}\n{done.stdout}{done.stderr}"
            return done.stdout + done.stderr

        page = Page(port)
        try:
            configure(f"[web]\nport = {port}\n")
            wt("service", "start")
            assert "The phone page is off" in wt("web")
            assert "is off" in wt("web", "pair", ok=False)
            assert not page.answers(), "the page listens without being switched on"
            stop_services(binary, env, repo, home)
            print("PASS off unless switched on")

            configure(f'[web]\nenabled = true\nhost = "127.0.0.1"\nport = {port}\n')
            wt("service", "start")
            wait_for("the page", page.answers)
            key = state / "web-key.pem"
            assert key.stat().st_mode & 0o777 == 0o600, "the certificate's key is readable by others"
            with socket.create_connection(("127.0.0.1", port), timeout=5) as plain:
                plain.sendall(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
                assert not plain.recv(100).startswith(b"HTTP/"), "the page answers without TLS"

            files = {path: page.ask("GET", path).read().decode()
                     for path in ("/", "/app.js", "/md.js", "/app.css", "/sw.js")}
            assert not any("__BUILD__" in text for text in files.values())
            build = re.search(r"BUILD = '(\w{16})'", files["/sw.js"]).group(1)
            # A proxy that caches scripts must not mix the files of two builds.
            linked = re.findall(r"/(?:app|md)\.(?:js|css)[^'\"]*", files["/"] + files["/app.js"])
            assert len(linked) == 3 and all(link.endswith(f"?v={build}") for link in linked), linked
            assert page.ask("GET", linked[0]).status == 200

            private = [("GET", "/api/stream"), ("GET", "/api/older?epoch=x&before=y"), ("POST", "/api/messages"),
                       ("POST", f"/api/messages/{uuid.uuid4()}/cancel"), ("POST", "/api/sign-out"),
                       ("POST", f"/api/messages/{uuid.uuid4()}/dismiss")]
            for method, path in private:
                assert page.status(method, path, {}) == 401, path
                assert page.status(method, path, {}, cookie=f"__Host-wt={'0' * 64}") == 401, path
            print("PASS nothing without a sign-in")

            assert page.status("POST", "/api/pair", {"code": "AAAA-AAAA"}) == 403
            code = re.search(r"^    (\w{4}-\w{4})$", wt("web", "pair"), re.M).group(1)
            for _ in range(5):
                assert page.status("POST", "/api/pair", {"code": "AAAA-AAAA"}) == 403
            assert page.status("POST", "/api/pair", {"code": code}) == 403, "a code outlives five wrong tries"
            code = re.search(r"^    (\w{4}-\w{4})$", wt("web", "pair"), re.M).group(1)
            evil = {"origin": "https://evil.example"}
            assert page.status("POST", "/api/pair", {"code": code}, headers=evil) == 403
            assert page.status("POST", "/api/pair", {"code": code}, page=False) == 403
            response = page.ask("POST", "/api/pair", {"code": code.lower().replace("-", " "), "name": "iPhone"})
            assert response.status == 204, response.status
            whole = response.getheader("set-cookie")
            for part in ("__Host-wt=", "; Secure", "; HttpOnly", "; SameSite=Strict", "; Path=/"):
                assert part in whole, whole
            cookie = whole.split(";")[0]
            assert page.status("POST", "/api/pair", {"code": code}) == 403, "a code works twice"
            assert page.frame(cookie)["build"] == build, "an open page would not notice another wt"
            # Using the page keeps a phone signed in: each stream renews the cookie.
            assert page.ask("GET", "/api/stream", cookie=cookie).getheader("set-cookie") == whole
            print("PASS a code signs in one phone, once")

            message = {"id": str(uuid.uuid4()), "text": "first <b>words</b>", "steer": False}
            for bad in (evil, {"origin": "null"}, {"sec-fetch-site": "cross-site"}):
                assert page.status("POST", "/api/messages", message, cookie, bad) == 403, bad
            assert page.status("POST", "/api/messages", message, cookie, page=False) == 403
            assert page.frame(cookie)["messages"] == [], "a refused message was stored"
            print("PASS another site can send nothing")

            for _ in range(3):
                assert page.status("POST", "/api/messages", message, cookie) == 200
            assert page.status("POST", "/api/messages", {**message, "text": "other"}, cookie) == 409
            second = {"id": str(uuid.uuid4()), "text": "second"}
            assert page.status("POST", "/api/messages", second, cookie) == 200
            assert page.status("POST", f"/api/messages/{second['id']}/cancel", {}, cookie) == 200
            assert page.status("POST", "/api/messages", {"id": "x", "text": "y"}, cookie) == 400
            assert page.status("POST", "/api/messages", {"id": str(uuid.uuid4()), "text": "x" * 100_001}, cookie) == 413

            # Nothing is uncertain here, so a copy sent in place of one is not sent.
            copy = {"id": str(uuid.uuid4()), "text": message["text"], "replaces": message["id"]}
            answer = json.loads(page.ask("POST", "/api/messages", copy, cookie).read())["message"]
            assert answer["state"] == "cancelled" and answer["detail"], answer

            def held() -> list[tuple[str, str]]:
                shown = page.frame(cookie)["messages"]
                return [(one["text"], one["state"]) for one in shown if "text" in one]

            wt("service", "restart")
            wait_for("the page after a restart", page.answers)
            assert [text for text, _ in held()] == [message["text"]], held()
            assert held()[0][1] in ("accepted", "delivering"), held()
            print("PASS one copy of a message, kept across a restart")

            stream = page.ask("GET", "/api/stream", cookie=cookie)
            assert stream.status == 200
            device = re.search(r"^(\w+)  iPhone  signed in", wt("web"), re.M).group(1)
            wt("web", "revoke", device)
            started = time.monotonic()
            while stream.readline():
                assert time.monotonic() - started < 10, "a signed-out phone still listens"
            assert page.status("GET", "/api/stream", cookie=cookie) == 401
            assert page.status("POST", "/api/messages", {**second, "id": str(uuid.uuid4())}, cookie) == 401
            assert "No phone is signed in" in wt("web")
            print("PASS a signed-out phone is out at once")
        finally:
            stop_services(binary, env, repo, home)
            subprocess.run(["tmux", "-L", env["WT_TMUX_SOCKET"], "kill-server"], capture_output=True, timeout=10)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
