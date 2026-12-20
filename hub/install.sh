#!/bin/sh
# Installs monitor-agent as a systemd or OpenRC service.
#   curl -fsSL https://hub.example.com/install.sh | sh -s -- --server URL --token TOKEN [options]
#   curl -fsSL https://hub.example.com/install.sh | sh -s -- --server URL --register KEY [options]
set -eu
# Reset rather than extend: this script runs as root from `curl | sh`, and the
# caller's PATH is caller-controlled terrain -- an inherited directory ahead of
# the system ones would decide which `curl`, `install` and `systemctl` run
# below. The system directories carry everything used here, including the
# sbin binaries a root shell entered through `su` without `-` lacks on Debian.
PATH=/usr/sbin:/usr/bin:/sbin:/bin

# Binary and token in one directory, the same one the hub uses, giving a node a
# single path to inspect and a single path to remove.
ROOT="/opt/monitor"
BIN="$ROOT/monitor-agent"
ENV_FILE="$ROOT/agent.env"
SERVER=""
TOKEN=""
REGISTER=""
INTERVAL=1
INSECURE=""

while [ $# -gt 0 ]; do
	# A flag with no argument: under set -u, `$2` aborts with the shell's own
	# message rather than the usage below, and `shift 2` cannot proceed.
	case "$1" in
	--server | --token | --register | --interval)
		[ $# -ge 2 ] || { echo "$1 needs a value" >&2; exit 2; } ;;
	esac
	case "$1" in
	--server) SERVER="$2"; shift 2 ;;
	--token) TOKEN="$2"; shift 2 ;;
	--register) REGISTER="$2"; shift 2 ;;
	--interval) INTERVAL="$2"; shift 2 ;;
	--insecure) INSECURE=1; shift ;;
	*) echo "unknown option: $1" >&2; exit 2 ;;
	esac
done

[ -n "$SERVER" ] && { [ -n "$TOKEN" ] || [ -n "$REGISTER" ]; } || {
	echo "usage: install.sh --server URL (--token TOKEN | --register KEY) [--interval SECONDS] [--insecure]" >&2
	exit 2
}
case "$INTERVAL" in "" | *[!0-9]*) echo "interval must be an integer from 1 to 3600" >&2; exit 2 ;; esac
[ "$INTERVAL" -ge 1 ] && [ "$INTERVAL" -le 3600 ] || { echo "interval must be from 1 to 3600" >&2; exit 2; }
# A bare host implies TLS, matching the upgrade the agent's ws_url() performs,
# and the same reversal under --insecure where the hub has no TLS to upgrade to.
# Without this the two diverge: the agent would dial wss:// while curl below
# defaults a scheme-less URL to http://, fetching over plaintext the binary about
# to run as root.
if [ -n "$INSECURE" ]; then SCHEME=http; else SCHEME=https; fi
case "$SERVER" in *://*) ;; *) SERVER="$SCHEME://$SERVER" ;; esac
# The scheme is now present; only http and https are schemes curl can be
# asked to fetch the root-run binary over, and the case-insensitive match
# keeps HTTPs:// -- which the plaintext check below would otherwise read as
# neither -- from slipping through as an unknown scheme curl might still
# recognise.
GIVEN="${SERVER%%://*}"
REST="${SERVER#*://}"
GIVEN=$(printf '%s' "$GIVEN" | tr 'A-Z' 'a-z')
case "$GIVEN" in
http | https) ;;
*) echo "server URL must begin with http:// or https://" >&2; exit 2 ;;
esac
REST="${REST%/}"
case "$REST" in
"" | */* | :*) echo "server must be a host and optional port" >&2; exit 2 ;;
esac
case "$REST" in
"["*"]") ;;
"["*"]:"* | *:*)
	port="${REST##*:}"
	case "$port" in "" | *[!0-9]*) echo "invalid port" >&2; exit 2 ;; esac
	[ "$port" -ge 1 ] && [ "$port" -le 65535 ] || { echo "invalid port" >&2; exit 2; }
	;;
esac
SERVER="$GIVEN://$REST"
# The agent already refuses plaintext ws:// to a remote hub, since the token
# would travel in the clear. The same address fetches the binary about to run as
# root here, so the same rule applies: over plain HTTP anyone on the path can
# substitute a binary of their own.
#
# --insecure overrides both halves for a hub reached at ip:port with no TLS in
# front, and says so explicitly: this is the one step of the install that cannot
# be corrected afterwards, because a substituted binary is already running as
# root by then.
#
# The test applies to the host alone, with scheme, port and path removed, and
# matches an address rather than a prefix: `127.evil.com` is a registered name
# resolving wherever its owner points it, and reading it as loopback would hand
# this plaintext channel to that owner.
# Reject whitespace, quotes, newlines and shell metacharacters before $SERVER is
# written into $ENV_FILE (which OpenRC's root start_pre sources with `.`).
case "$SERVER" in
"" | *[!A-Za-z0-9._:/\[\]-]*)
	echo "server URL contains unsupported characters; refusing to write $ENV_FILE" >&2
	exit 2
	;;
esac
HOST="${SERVER#*://}"
HOST="${HOST%%/*}"
# RFC 3986 places userinfo before the host, so `127.0.0.1:28080@evil.example.com`
# leaves a loopback address where the test below looks while curl, which parses
# the URL correctly, fetches from the owner of that name -- over plain HTTP, with
# the bytes installed 0755 and started as root a few lines below. A hub address
# never requires userinfo; the agent's own ws_url rejects it as well.
case "$HOST" in
*@*) echo "server URL must not contain '@': the host is whatever follows it" >&2; exit 2 ;;
esac
case "$HOST" in
"["*) HOST="${HOST#\[}"; HOST="${HOST%%]*}" ;;
*) HOST="${HOST%%:*}" ;;
esac
# A full dotted quad in 127/8 and nothing shorter, matching what the agent's
# is_loopback() accepts, since Rust's IpAddr parser accepts nothing shorter
# either -- `127.1` is a name to it, not an address. The two must agree, or this
# installs over plaintext against a hub the agent then refuses to dial: the unit
# is written, the service started, and it crash-loops on RestartSec while this
# script has reported success.
#
# The first arm excludes anything containing a letter, which is a registered name
# however it begins, and anything with more than four components, which is not an
# address.
case "$HOST" in
localhost | ::1) LOCAL=1 ;;
*[!0-9.]* | *.*.*.*.*) LOCAL="" ;;
127.[0-9]*.[0-9]*.[0-9]*) LOCAL=1 ;;
*) LOCAL="" ;;
esac
case "$SERVER" in
http://*)
	if [ -z "$LOCAL" ]; then
		[ -n "$INSECURE" ] || {
			echo "refusing plaintext http:// to a remote hub; use https://, or --insecure if it has no TLS" >&2
			exit 2
		}
		echo "warning: --insecure over plain HTTP to $SERVER" >&2
		echo "         the token and every report travel in the clear, and the binary" >&2
		echo "         installed below is fetched over the same unverified channel" >&2
	fi
	;;
esac
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }
if command -v systemctl >/dev/null; then
	INIT=systemd
elif command -v rc-update >/dev/null; then
	INIT=openrc
else
	echo "this installer needs systemd or OpenRC" >&2
	exit 1
fi

if command -v curl >/dev/null 2>&1; then
	HTTP_CLIENT=curl
elif command -v wget >/dev/null 2>&1; then
	HTTP_CLIENT=wget
else
	echo "curl or wget is required; install curl or wget and try again" >&2
	exit 1
fi

http_download() {
	if [ "$HTTP_CLIENT" = curl ]; then
		curl -fsSL --connect-timeout 15 --max-time 180 "$1" -o "$2"
	else
		wget -q -T 30 -O "$2" "$1"
	fi
}

http_register() {
	if [ "$HTTP_CLIENT" = curl ]; then
		curl -fsS --max-time 30 -H "Authorization: Bearer $1" --data-binary "$2" "$3"
	else
		wget -q -T 30 -O - --header="Authorization: Bearer $1" --post-data="$2" "$3"
	fi
}

# The service user the unit below runs as, created before the download and the
# registration, so a host where this fails keeps the agent it already runs and
# spends no registration key. The agent needs no privilege it would lose: it
# reads /proc and /sys, opens outbound sockets and nothing else. Alpine ships
# no useradd, but its busybox adduser answers the same question (-S system,
# -D no password, -H no home directory), so the OpenRC branch drops privileges
# the same way the systemd one does.
if [ "$INIT" = systemd ]; then
	id -u monitor-agent >/dev/null 2>&1 ||
		useradd --system --no-create-home --shell /usr/sbin/nologin monitor-agent ||
		{ echo "cannot create the system user monitor-agent" >&2; exit 1; }
else
	id -u monitor-agent >/dev/null 2>&1 ||
		adduser -S -D -H -h /nonexistent -s /sbin/nologin monitor-agent ||
		{ echo "cannot create the system user monitor-agent" >&2; exit 1; }
fi

case "$(uname -m)" in
x86_64 | amd64) ARCH=x86_64 ;;
aarch64 | arm64) ARCH=aarch64 ;;
*) echo "unsupported architecture: $(uname -m)" >&2; exit 1 ;;
esac

# The hub relays the binary, so a node need only reach the hub it already talks
# to: an IPv6-only or blocked machine cannot resolve github.com. A hub unable to
# fetch releases itself is configured with a GitHub proxy in its own settings,
# which is why none is requested here.
URL="${SERVER%/}/agent/$ARCH"
TMP="$(mktemp)"
trap 'rm -f "$TMP"' EXIT

echo "downloading monitor-agent ($ARCH)"
http_download "$URL" "$TMP"

# Downloaded before the registration below, because that step spends a node: the
# key returns a token and the panel gains a row, while the env file recording it
# is only written once the binary is in place. A download that fails after
# registering therefore leaves an unusable node behind, and the rerun -- the
# documented way to recover -- registers a second one.
#
# --register exchanges a key for this node's own token, which is what allows one
# command to provision a batch of machines. The key is valid only within the
# window the panel opened and never becomes the credential the agent runs with.
if [ -z "$TOKEN" ]; then
	# Re-running the same command must not add a second node. This machine's
	# token is already present and outlives the window that issued it, so the env
	# file answers before the hub is consulted.
	#
	# Only for the same hub: a token issued by hub A means nothing to hub B, and
	# retaining it would leave the agent authenticating indefinitely against a
	# node that was never created, with this installer reporting success.
	CACHED=$(sed -n 's/^MONITOR_SERVER=//p' "$ENV_FILE" 2>/dev/null | tr -d "'" || true)
	if [ "${CACHED%/}" = "${SERVER%/}" ]; then
		TOKEN=$(sed -n 's/^MONITOR_TOKEN=//p' "$ENV_FILE" 2>/dev/null | tr -d "'" || true)
		if [ -n "$TOKEN" ]; then
			echo "this machine is already registered; keeping its token"
		fi
	fi
fi
if [ -z "$TOKEN" ]; then
	# The hub trims and bounds this as well; here it is restricted to characters
	# a hostname may contain, so nothing unexpected travels in the body.
	NAME=$(hostname 2>/dev/null | tr -cd 'A-Za-z0-9._-' | cut -c1-64)
	echo "registering $NAME with the hub"
	TOKEN=$(http_register "$REGISTER" "$NAME" "${SERVER%/}/api/agent/register") || {
		echo "the hub refused the registration key: the window may have closed," >&2
		echo "the key may be wrong, or it has registered enough nodes already." >&2
		echo "open a new one from the panel's node list." >&2
		exit 1
	}
fi

# The hub answers a registration with a bare hex token; anything else -- an
# error page from a middlebox, a body with newlines -- would become extra
# KEY=value lines in the environment file below, read by the root-run service.
# The same shape check covers a token typed into the command line.
case "$TOKEN" in
"" | *[!A-Za-z0-9]*)
	echo "the credential is not a bare token; refusing to write it to $ENV_FILE" >&2
	exit 1
	;;
esac

agent_service() {
	if [ "$INIT" = openrc ]; then rc-service monitor-agent "$1"
	else systemctl "$1" monitor-agent
	fi
}
agent_active() {
	if [ "$INIT" = openrc ]; then rc-service monitor-agent status >/dev/null 2>&1
	else systemctl is-active --quiet monitor-agent
	fi
}
agent_enable() {
	if [ "$INIT" = openrc ]; then rc-update add monitor-agent default >/dev/null
	else systemctl enable monitor-agent >/dev/null
	fi
}
finish_agent() {
	code=$?
	trap - EXIT HUP INT TERM
	set +e
	rm -f "$TMP"
	if [ "$pending" = yes ]; then
		code=1
		files=yes
		agent_service stop >/dev/null 2>&1
		if [ "$enabled" = no ]; then
			if [ "$INIT" = openrc ]; then rc-update del monitor-agent default >/dev/null 2>&1
			else systemctl disable monitor-agent >/dev/null 2>&1
			fi
		fi
		for target in "$BIN" "$ENV_FILE" "$UNIT"; do
			saved="$rollback/${target##*/}"
			case "$target" in "$UNIT") saved="$rollback/unit" ;; esac
			if [ -f "$saved" ]; then cp -p "$saved" "$target" || files=no
			else rm -f "$target" || files=no
			fi
		done
		if [ "$INIT" = systemd ]; then systemctl daemon-reload || files=no; fi
		if [ "$enabled" = yes ]; then agent_enable || files=no; fi
		if [ "$files" = yes ]; then
			echo "Installation failed. Previous files restored." >&2
			if [ "$running" = yes ]; then
				if agent_service restart && sleep 3 && agent_active; then
					echo "Previous service is running. Verify reports at the hub." >&2
				else
					echo "Previous service recovery failed. Check $rollback" >&2
					files=no
				fi
			else echo "Previous service was inactive." >&2; fi
		else echo "File or service configuration recovery incomplete. Check $rollback" >&2; fi
		if [ "$files" = yes ]; then rm -rf "$rollback"; fi
	elif [ "$owned" = yes ]; then rm -rf "$rollback"; fi
	exit "$code"
}
install -d -m 0755 "$ROOT"
rollback="$ROOT/.agent-rollback"
pending=no
owned=no
trap finish_agent EXIT
trap 'exit 1' HUP INT TERM
mkdir -m 700 "$rollback" || { echo "Check previous installation at $rollback" >&2; exit 1; }
owned=yes
enabled=no
running=no
if [ "$INIT" = openrc ]; then
	UNIT=/etc/init.d/monitor-agent
	if [ -e /etc/runlevels/default/monitor-agent ]; then enabled=yes; fi
else
	UNIT=/etc/systemd/system/monitor-agent.service
	if systemctl is-enabled --quiet monitor-agent; then enabled=yes; fi
fi
for target in "$BIN" "$ENV_FILE" "$UNIT"; do
	[ ! -L "$target" ] || { echo "Check symlink $target" >&2; exit 1; }
	if [ -f "$target" ]; then
		if [ "$target" = "$UNIT" ]; then cp -p "$target" "$rollback/unit"
		else cp -p "$target" "$rollback/"
		fi
	fi
done
if agent_active; then running=yes; fi
pending=yes
if [ "$running" = yes ]; then agent_service stop; fi
install -m 0755 "$TMP" "$BIN"

# The token lives in a root-only environment file rather than the unit, keeping
# it out of `systemctl cat` and the world-readable journal. 0600 root is what
# keeps it private, since $ROOT itself is readable and holds the binaries. Set in
# a subshell, because the unit file written below is read by anyone debugging
# with `systemctl cat` and need not be 0600.
(
	umask 077
	cat >"$ENV_FILE" <<ENV
MONITOR_SERVER='$SERVER'
MONITOR_TOKEN='$TOKEN'
ENV
	chmod 0600 "$ENV_FILE"
)

if [ "$INIT" = openrc ]; then
	cat >"$UNIT" <<RC
#!/sbin/openrc-run
description="monitor agent"
command="$BIN"
command_args="--interval $INTERVAL${INSECURE:+ --insecure}"
command_user="monitor-agent"
command_background="yes"
pidfile="/run/\${RC_SVCNAME}.pid"
output_log="/var/log/monitor-agent.log"
error_log="/var/log/monitor-agent.log"

depend() {
	need net
}

# Pre-create the log file owned by monitor-agent before start-stop-daemon drops
# privileges (Alpine OpenRC opens output_log/error_log after setuid), and load
# the root-only env file so the token never lives in this world-readable script.
start_pre() {
	if command -v checkpath >/dev/null 2>&1; then
		checkpath -f -m 0640 -o monitor-agent "\$output_log"
	elif [ ! -L "\$output_log" ]; then
		: >>"\$output_log"
		chown monitor-agent "\$output_log"
		chmod 0640 "\$output_log"
	fi
	set -a
	. $ENV_FILE
	set +a
}
RC
	chmod 0755 "$UNIT"
	rc-update add monitor-agent default >/dev/null
	# Not left to set -e: a service that cannot start is what the check below
	# exists to catch and roll back, not a reason to abandon the script midway
	# with the node down.
	rc-service monitor-agent restart
else
	cat >"$UNIT" <<UNIT
[Unit]
Description=monitor agent
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
EnvironmentFile=$ENV_FILE
ExecStart=$BIN --interval $INTERVAL${INSECURE:+ --insecure}
Restart=always
RestartSec=5
# A fixed user rather than DynamicUser=: when the mount namespace cannot be
# created, as in an LXC container without nesting, systemd skips ProtectSystem=
# and the other mount sandboxing for a unit with a static User=, but refuses to
# start one with DynamicUser= and exits 226/NAMESPACE. DynamicUser= also implied
# RestrictSUIDSGID=, which is therefore stated below.
User=monitor-agent
NoNewPrivileges=yes
RestrictSUIDSGID=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
# AF_NETLINK is how getifaddrs(3) obtains this host's own addresses from the
# kernel; without it the agent reports none. AF_UNIX is named outright for the
# logger's /dev/log and any libc helper that consults a local socket, rather
# than left to whatever the filter lets through implicitly.
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK
MemoryMax=64M

[Install]
WantedBy=multi-user.target
UNIT

	systemctl daemon-reload
	systemctl enable monitor-agent >/dev/null
	# restart rather than `enable --now`: --now leaves an already-running service
	# untouched, so reinstalling over a live agent would keep the old binary
	# running. Unguarded, a unit that cannot start would exit the script here
	# with a raw systemd error -- exactly the case the check below rolls back.
	systemctl restart monitor-agent
fi

# The service's own word for whether it is running, asked once it has had a
# moment to fail: a unit whose exec fails reports active first, and the agent
# opens no port an outer probe could ask instead. rc-service status answers 0
# for a started service whatever supervises it.
sleep 3
agent_active || { echo "Agent startup failed" >&2; exit 1; }
pending=no
echo "Service is running. Confirm the first report on the hub."
if [ "$INIT" = openrc ]; then
	echo "monitor-agent installed; follow it with: tail -f /var/log/monitor-agent.log"
else
	echo "monitor-agent installed; follow it with: journalctl -u monitor-agent -f"
fi

