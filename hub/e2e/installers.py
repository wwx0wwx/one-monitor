"""Run private copies with a closed command path and fake service managers."""
import hashlib
import os
import pathlib
import secrets
import shutil
import subprocess
import tempfile

base = pathlib.Path(__file__).resolve().parents[1]


def scenario(kind, fault):
    hub = kind == "hub"
    with tempfile.TemporaryDirectory() as work:
        root = pathlib.Path(work)
        tools = root / "commands"
        tools.mkdir()
        # No machine service, account, network or package tools on PATH.
        for cmd in "cat sed printf tr cut awk sha256sum du mktemp cp mkdir rm chmod head uname grep dirname od".split():
            (tools / cmd).symlink_to(shutil.which(cmd))

        def stub(name, script):
            f = tools / name
            f.write_text("#!/bin/sh\n" + script + "\n")
            f.chmod(0o755)

        stub("id", "echo 0")
        stub("sleep", ":")
        stub("install", """
if [ "$1" = -d ]; then for target do :; done; mkdir -p "$target"; exit; fi
if [ "$FAULT" = write ]; then exit 1; fi
cp "$3" "$4"
""")
        if fault == "wget":
            stub("wget", """
echo download >> calls
out=""
while [ $# -gt 0 ]; do
  case "$1" in
    -O) out="$2"; shift 2 ;;
    *) shift ;;
  esac
done
if [ "$out" = "-" ]; then
  printf '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'
else
  printf NEW >"$out"
fi
""")
        elif fault != "no_http":
            stub("curl", """
case "$*" in
  *api/me*) [ "$FAULT" != health ] || grep -q OLD "$BIN"; exit ;;
esac
echo download >> calls
while [ "$1" != -o ]; do shift; done
case "$2" in
  */sums) printf '%s  monitor-hub-%s-unknown-linux-musl\\n' "$SHA" "$(uname -m)" >"$2" ;;
  *) printf NEW >"$2" ;;
esac
""")
        service = """
echo "$*" >> calls
case "$*" in
  *restart*) [ "$FAULT" != both ] || exit 1
    [ "$FAULT" != restart ] || grep -q OLD "$BIN" || exit 1
    if [ "$FAULT" = schema ] && grep -q NEW "$BIN"; then
      python3 -c 'import sys,sqlite3; c=sqlite3.connect(sys.argv[1]); c.execute("PRAGMA user_version=8"); c.close()' "$DBFILE" 2>/dev/null || \
        printf '\\0\\0\\0\\10' | dd of="$DBFILE" bs=1 seek=60 conv=notrunc 2>/dev/null || true
    fi ;;
  *is-active* | *status*) [ "$FAULT" != health ] && [ "$FAULT" != schema ] || grep -q OLD "$BIN" || exit 1 ;;
  *daemon-reload*) [ "$FAULT" != reload ] || grep -q OLD "$BIN" || exit 1 ;;
esac
exit 0
"""
        if kind == "openrc":
            stub("rc-service", service)
            stub("rc-update", service)
        else:
            stub("systemctl", service)

        name = "monitor-hub" if hub else "monitor-agent"
        binary = root / "opt/monitor" / name
        unit = root / ("etc/init.d/monitor-agent" if kind == "openrc" else "etc/systemd/system/" + name + ".service")
        env = binary.parent / "agent.env"
        old = "bad?site" if fault == "carried" else "old.example.org"
        files = {binary: "OLD", unit: "ExecStart=OLD --listen 127.0.0.1:29080 --site https://" + old + "\n"}
        if not hub:
            files[env] = "OLD ENV"
        for file, content in files.items():
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text(content)
            file.chmod(0o600 if file == env else 0o755)
        dbfile = binary.parent / "data/monitor.db"
        if hub and fault == "schema":
            dbfile.parent.mkdir(parents=True, exist_ok=True)
            # Minimal 100-byte SQLite header carrying big-endian user_version=7 at offset 60..63.
            header = bytearray(100)
            header[:16] = b"SQLite format 3\x00"
            header[60:64] = (7).to_bytes(4, "big")
            dbfile.write_bytes(bytes(header))
            (tools / "dd").symlink_to(shutil.which("dd"))
        script = (base / ("install-hub.sh" if hub else "install.sh")).read_text()
        script = script.replace("/opt/monitor", str(binary.parent)).replace("/etc/", work + "/etc/")
        script = script.replace("PATH=/usr/sbin:/usr/bin:/sbin:/bin", "PATH=" + str(tools))
        assert "PATH=/" + "usr" not in script and 'ROOT="' + str(binary.parent) + '"' in script
        args = ["--version", "v-test", "--port", "29111"] if hub else [
            "--server", "https://new.example.org", "--token", secrets.token_hex(32), "--interval", "5"]
        if hub and fault != "carried":
            args += ["--site", "https://invalid.example.org?a" if fault == "invalid" else "https://new.example.org"]
        proc = subprocess.run(["/bin/sh", "-s", "--", *args], input=script, text=True, cwd=root,
                              capture_output=True, timeout=10, env={"FAULT": fault, "TMPDIR": work,
                              "PATH": str(tools), "BIN": str(binary), "DBFILE": str(dbfile),
                              "SHA": hashlib.sha256(b"NEW").hexdigest()})
        result = proc.stdout + proc.stderr
        if fault in ("success", "wget"):
            assert proc.returncode == 0 and binary.read_text() == "NEW" and "OLD" not in unit.read_text(), result
            if kind == "openrc":
                rc = unit.read_text()
                assert 'command_background="yes"' in rc and 'pidfile="/run/${RC_SVCNAME}.pid"' in rc and "supervise-daemon" not in rc, rc
                assert 'checkpath -f -m 0640 -o monitor-agent "$output_log"' in rc, rc
        elif fault == "no_http":
            assert proc.returncode != 0 and "curl or wget is required" in result and not (root / "calls").exists(), result
        else:
            assert proc.returncode != 0 and all(p.read_text() == v for p, v in files.items()), result
            if fault in ("invalid", "carried"):
                assert not (root / "calls").exists(), result
            elif fault == "both":
                assert ("恢复失败" if hub else "recovery failed") in result, result
            elif fault == "schema":
                assert "数据库结构已从 v7 变更为 v8" in result and "原服务已通过" not in result, result
            else:
                assert ("原服务已通过" if hub else "Previous service is running") in result, result
        if not hub:
            assert env.stat().st_mode & 0o777 == 0o600
        print(kind, fault, "ok")


for manager in ("hub", "systemd", "openrc"):
    for case in ("write", "restart", "health", "both", "success"):
        scenario(manager, case)
    if manager != "openrc":
        scenario(manager, "reload")
for case in ("invalid", "carried", "schema"):
    scenario("hub", case)
scenario("systemd", "wget")
scenario("openrc", "wget")
scenario("systemd", "no_http")
