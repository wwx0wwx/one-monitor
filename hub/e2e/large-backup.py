"""Optional slow test. Uses a fresh hub and ~2 GiB of scratch space, loopback only."""
import contextlib
import hashlib
import http.cookiejar
import json
import os
import pathlib
import secrets
import shutil
import socket
import sqlite3
import subprocess
import tempfile
import time
import urllib.request

binary = os.environ.get("HUB_BIN") or os.environ["CARGO_TARGET_DIR"] + "/debug/monitor-hub"
with tempfile.TemporaryDirectory() as work:
    root = pathlib.Path(work)
    assert shutil.disk_usage(root).free > 4 << 30
    db, export, offline = (root / n for n in ("live.db", "backup.db", "offline.db"))
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        addr = "127.0.0.1:%d" % sock.getsockname()[1]
    origin = "http://" + addr
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()))

    def request(path, data=None, **headers):
        if isinstance(data, dict):
            data = json.dumps(data).encode()
            headers["Content-Type"] = "application/json"
        return opener.open(urllib.request.Request(origin + "/api/" + path, data, {"Origin": origin, **headers}), timeout=900)

    def verify(path):
        with contextlib.closing(sqlite3.connect(path)) as conn:
            assert conn.execute("PRAGMA integrity_check").fetchone()[0] == "ok"
            assert conn.execute("SELECT COUNT(*) FROM metric").fetchone()[0] == 64 * 88 * 1440
            sessions = set(conn.execute("SELECT token_hash FROM session"))
            assert not sessions.intersection(original)
            assert len(sessions) == (1 if path == db else 0)

    hub = subprocess.Popen([binary, "--listen", addr, "--db", db], cwd=root)
    try:
        for _ in range(200):
            assert hub.poll() is None
            try:
                request("me").close()
                break
            except OSError:
                time.sleep(.1)
        password = (root / "initial-password").read_text().strip()
        request("auth/login", {"password": password}).close()
        with contextlib.closing(sqlite3.connect(db)) as conn, conn:
            original = set(conn.execute("SELECT token_hash FROM session"))
            assert len(original) == 1
            conn.execute("INSERT OR REPLACE INTO setting VALUES('retention_metrics_days','90')")
            for i in range(1, 65):
                conn.execute("INSERT INTO node(id,name,token,created_at) VALUES(?,?,?,1)", (i, str(i), secrets.token_hex(32)))
                conn.execute("INSERT INTO traffic(node_id) VALUES(?)", (i,))
                conn.execute("""WITH RECURSIVE r(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM r WHERE n<88*1440)
                    INSERT INTO metric SELECT ?,?-n*60,42.3,2545321088,2097152,8123467766,174103,15230,100,18,230 FROM r""", (i, int(time.time())))
        print("seeded")
        ticket = json.load(request("auth/confirm", {"scope": "backup", "current_password": password}))["ticket"]
        with request("db/backup", **{"X-Confirmation": ticket}) as response, export.open("wb") as out:
            shutil.copyfileobj(response, out)
        total = export.stat().st_size
        assert total > 256 << 20
        print("snapshot bytes", total)
        upload = secrets.token_hex(16)
        with export.open("rb") as source:
            while (offset := source.tell()) < total:
                piece = source.read(4 << 20)
                request(f"db/restore?offset={offset}&total={total}", piece, **{
                    "Content-Type": "application/octet-stream", "X-Upload-Id": upload,
                    "X-Chunk-SHA256": hashlib.sha256(piece).hexdigest()
                }).close()
        verify(db)
        print("online recovery verified")
    finally:
        if hub.poll() is None:
            hub.terminate()
            hub.wait(10)
    subprocess.run([binary, "--restore-to-new", export, "--db", offline], check=True, cwd=root)
    verify(offline)
    print("offline recovery verified")
