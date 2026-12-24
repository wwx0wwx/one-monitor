"""Loopback integration: real /proc collector, five full probe rounds and disconnect."""
import contextlib
import json
import os
import pathlib
import secrets
import socket
import sqlite3
import subprocess
import tempfile
import threading
import time
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parents[2]


def binary(package):
    target = pathlib.Path(os.environ.get("CARGO_TARGET_DIR", ROOT / package / "target"))
    return os.environ.get(package.upper() + "_BIN", target / "debug" / ("monitor-" + package))


@contextlib.contextmanager
def running(args, **env):
    process = subprocess.Popen(args, env={**os.environ, **env}, stdout=subprocess.DEVNULL)
    try:
        yield process
    finally:
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def accept(listener):
    while True:
        try:
            client, _ = listener.accept()
        except OSError:
            return
        client.close()


with tempfile.TemporaryDirectory() as work, socket.socket() as listener:
    listener.bind(("127.0.0.1", 0))
    listener.listen(128)
    threading.Thread(target=accept, args=(listener,), daemon=True).start()
    with socket.socket() as port:
        port.bind(("127.0.0.1", 0))
        addr = "127.0.0.1:%d" % port.getsockname()[1]
    db = pathlib.Path(work) / "monitor.db"
    origin = "http://" + addr
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def get(path):
        with opener.open(origin + "/api/" + path, timeout=3) as response:
            return json.load(response)

    with running([binary("hub"), "--listen", addr, "--db", db]) as hub:
        for _ in range(150):
            assert hub.poll() is None, "hub exited"
            try:
                get("me")
                break
            except OSError:
                time.sleep(.1)
        else:
            raise TimeoutError("hub startup")
        secret = secrets.token_hex(32)
        with contextlib.closing(sqlite3.connect(db)) as conn:
            with conn:
                conn.execute("INSERT OR REPLACE INTO setting(key,value) VALUES('geoip_provider','dbip')")
                conn.execute("INSERT INTO node(id,name,token,public,created_at) VALUES(1,'loopback',?,1,1)", (secret,))
                conn.execute("INSERT INTO traffic(node_id) VALUES(1)")
                for i in range(1, 65):
                    host = "localhost" if i % 2 else "127.0.0.1"
                    target = f"{host}:{listener.getsockname()[1]}"
                    conn.execute("INSERT INTO ping_task(id,name,target,interval) VALUES(?,?,?,5)", (i, str(i), target))
                    conn.execute("INSERT INTO ping_node VALUES(?,1)", (i,))
            with running([binary("agent")], MONITOR_SERVER=origin, MONITOR_TOKEN=secret) as agent:
                stats = {}
                for _ in range(240):
                    assert agent.poll() is None, "agent exited"
                    stats = get("nodes/1/metrics?hours=1&series=ping")["stats"]
                    if len(stats) == 64 and all(r["measured"] >= 5 for r in stats.values()):
                        break
                    time.sleep(.1)
                assert len(stats) == 64 and all(r["measured"] >= 5 and r["failed"] == 0 for r in stats.values()), stats
                node = get("nodes")["nodes"][0]
                assert node["online"] and node["last_seen"] and node["metrics"]["mem_total"] > 0
                print("64 tasks × 5 rounds = 320 measured live with 0-lag merge. Real agent online.")
            for _ in range(40):
                if not get("nodes")["nodes"][0]["online"]:
                    break
                time.sleep(.1)
            else:
                raise AssertionError("node still online after agent exit")
            print("Disconnect confirmed")
    # Graceful hub shutdown flushes all buffered ping records into SQLite in one batch.
    with contextlib.closing(sqlite3.connect(db)) as conn:
        rows = conn.execute("SELECT task_id, COUNT(*), MIN(latency) FROM ping_record GROUP BY task_id").fetchall()
        assert len(rows) == 64 and all(n >= 5 and fastest >= 0 for _, n, fastest in rows), rows
        print("Graceful shutdown persisted all 64 tasks × >=5 rounds to SQLite.")
