#!/bin/sh
# Installs monitor-agent as a systemd or OpenRC service.
#   curl -fsSL https://hub.example.com/install.sh | sh -s -- --server URL --token TOKEN [options]
#   curl -fsSL https://hub.example.com/install.sh | sh -s -- --server URL --register KEY [options]
#   curl -fsSL https://hub.example.com/install.sh | sh -s -- --upgrade
#   curl -fsSL https://hub.example.com/install.sh | sh -s -- --uninstall
set -eu
# useradd and rc-update reside in sbin, which a root shell entered through `su`
# without `-` lacks on Debian: su keeps the caller's PATH unless ALWAYS_SET_PATH
# is set, and Debian does not set it.
PATH="$PATH:/usr/sbin:/sbin"

# Binary and token in one directory, the same one the hub uses, giving a node a
# single path to inspect and a single path to remove.
ROOT="/opt/monitor"
BIN="$ROOT/monitor-agent"
ENV_FILE="$ROOT/agent.env"
UNIT_FILE="/etc/systemd/system/monitor-agent.service"
RC_FILE="/etc/init.d/monitor-agent"
LOG_FILE="/var/log/monitor-agent.log"
SERVER=""
TOKEN=""
REGISTER=""
NAME=""
IFACE=""
IFACE_SET=""
INTERVAL=""
INSECURE=""
UNINSTALL=""
UPGRADE=""
BINARY=""

while [ $# -gt 0 ]; do
	# A flag with no argument: under set -u, `$2` aborts with the shell's own
	# message rather than the usage below, and `shift 2` cannot proceed.
	case "$1" in
	--server | --token | --register | --name | --iface | --interval | --binary)
		[ $# -ge 2 ] || { echo "$1 needs a value" >&2; exit 2; } ;;
	esac
	case "$1" in
	--server) SERVER="$2"; shift 2 ;;
	--token) TOKEN="$2"; shift 2 ;;
	--register) REGISTER="$2"; shift 2 ;;
	--name) NAME="$2"; shift 2 ;;
	--iface) IFACE="$2"; IFACE_SET=1; shift 2 ;;
	--interval) INTERVAL="$2"; shift 2 ;;
	--binary) BINARY="$2"; shift 2 ;;
	--insecure) INSECURE=1; shift ;;
	--uninstall) UNINSTALL=1; shift ;;
	--upgrade) UPGRADE=1; shift ;;
	*) echo "unknown option: $1" >&2; exit 2 ;;
	esac
done

[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }

# Removes exactly what an install writes and nothing else, for both init
# systems: the one present now need not be the one the install found, and
# systemctl fails outright where systemd is not PID 1 (WSL, containers) although
# the install left its files there. Each step therefore tolerates failure. The
# hub may be installed in $ROOT as well, so the directory is removed only once
# empty.
if [ -n "$UNINSTALL" ]; then
	rc-service monitor-agent stop 2>/dev/null || true
	rc-update del monitor-agent default >/dev/null 2>&1 || true
	systemctl disable --now monitor-agent 2>/dev/null || true
	rm -f "$UNIT_FILE" "$RC_FILE" "$LOG_FILE" "$BIN" "$BIN.old" "$ENV_FILE" \
		"$UNIT_FILE".install-* "$RC_FILE".install-*
	rm -rf "$ROOT"/.install-*
	systemctl daemon-reload 2>/dev/null || true
	userdel monitor-agent 2>/dev/null || deluser monitor-agent 2>/dev/null || true
	rmdir "$ROOT" 2>/dev/null || true
	echo "monitor-agent uninstalled"
	exit 0
fi

# Reinstalls the binary with what this machine already holds. It is the one
# command a whole fleet can be upgraded with, because it carries no credential
# and names no node: the token and the hub address come from the env file, which
# only an install writes. Registering is not reached, so it can neither add a
# node nor spend a key, and a machine with nothing installed is told to use the
# panel's command rather than quietly becoming a new node.
if [ -n "$UPGRADE" ]; then
	[ -z "$TOKEN$REGISTER" ] ||
		{ echo "--upgrade takes no --token or --register; it reuses what this machine holds" >&2; exit 2; }
	TOKEN=$(sed -n 's/^MONITOR_TOKEN=//p' "$ENV_FILE" 2>/dev/null | tail -n 1)
	[ -n "$SERVER" ] || SERVER=$(sed -n 's/^MONITOR_SERVER=//p' "$ENV_FILE" 2>/dev/null | tail -n 1)
	[ -n "$TOKEN" ] && [ -n "$SERVER" ] || {
		echo "no agent is installed here: $ENV_FILE holds no token and hub address." >&2
		echo "install it with the command from the panel instead" >&2
		exit 2
	}
fi

[ -n "$SERVER" ] && { [ -n "$TOKEN" ] || [ -n "$REGISTER" ]; } || {
	echo "usage: install.sh --server URL (--token TOKEN | --register KEY) [--interval SECONDS] [--iface LIST] [--binary FILE] [--insecure]" >&2
	echo "       install.sh --upgrade [--iface LIST] [--interval SECONDS] [--binary FILE]" >&2
	echo "       install.sh --uninstall" >&2
	echo "--name NAME names the node --register creates, which is otherwise named after its id. < > \" ' are dropped from it; the panel renames a node freely" >&2
	echo "--binary FILE installs an agent already placed on this machine instead of downloading it from the hub" >&2
	exit 2
}
[ -z "$BINARY" ] || [ -f "$BINARY" ] || { echo "--binary: no file at $BINARY" >&2; exit 2; }
# Names the node a registration creates. A token belongs to a node that already
# has a name, which the panel changes; silently dropping the flag there would
# read as a rename that never happened.
[ -z "$NAME" ] || [ -z "$TOKEN" ] ||
	{ echo "--name applies only with --register; rename an existing node in the panel" >&2; exit 2; }
# A setting of this machine, kept by a rerun without the flag for the reason
# given for --iface below: the batch command carries none at the default. It is
# read back from the service definition the last install wrote; a first install
# takes 1.
if [ -z "$INTERVAL" ]; then
	INTERVAL=$(cat "$UNIT_FILE" "$RC_FILE" 2>/dev/null | sed -n \
		-e 's/^ExecStart=.* --interval \([0-9][0-9]*\).*/\1/p' \
		-e 's/^command_args="--interval \([0-9][0-9]*\).*/\1/p' | tail -n 1)
	if [ -n "$INTERVAL" ]; then echo "keeping --interval $INTERVAL from the previous install"; else INTERVAL=1; fi
fi
case "$INTERVAL" in "" | *[!0-9]*) echo "interval must be an integer from 1 to 3600" >&2; exit 2 ;; esac
[ "$INTERVAL" -ge 1 ] && [ "$INTERVAL" -le 3600 ] || { echo "interval must be from 1 to 3600" >&2; exit 2; }
# Which interfaces carry this machine's traffic is known only on the machine,
# and the batch command a fleet shares cannot carry one value per machine. A
# rerun without --iface, the documented upgrade, therefore keeps the value in
# the env file; --iface '' clears it.
#
# A kept value is written back as found, the last assignment being the one
# systemd and OpenRC apply: root wrote it, both already read it, and a hand edit
# with quotes must not block every later upgrade. A value given here is held to
# what the agent accepts -- full names separated by commas, each optionally led
# by one `-` -- since the agent refuses anything else at startup and would
# restart forever while this script reported success. The character set also
# keeps it inert where OpenRC sources the file as shell.
if [ -z "$IFACE_SET" ]; then
	IFACE=$(sed -n 's/^MONITOR_IFACE=//p' "$ENV_FILE" 2>/dev/null | tail -n 1)
	[ -z "$IFACE" ] || echo "keeping --iface $IFACE from the previous install"
else
	case ",$IFACE," in
	*[!A-Za-z0-9._,-]* | *,-,* | *,--*)
		echo "--iface takes full interface names separated by commas, each optionally led by -, not: $IFACE" >&2
		exit 2
		;;
	esac
fi
# A bare host implies TLS, matching the upgrade the agent's ws_url() performs,
# and the same reversal under --insecure where the hub has no TLS to upgrade to.
# Without this the two diverge: the agent would dial wss:// while curl below
# defaults a scheme-less URL to http://, fetching over plaintext the binary about
# to run as root.
if [ -n "$INSECURE" ]; then SCHEME=http; else SCHEME=https; fi
# The scheme in lowercase, as every check below matches it: a hand-typed
# HTTP:// would otherwise pass the plaintext refusal.
lower_scheme() { printf '%s://%s' "$(printf '%s' "${1%%://*}" | tr 'A-Z' 'a-z')" "${1#*://}"; }
case "$SERVER" in
*://*) SERVER=$(lower_scheme "$SERVER") ;;
*) SERVER="$SCHEME://$SERVER" ;;
esac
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
https://*) ;;
http://*)
	if [ -z "$LOCAL" ]; then
		[ -n "$INSECURE" ] || {
			echo "refusing plaintext http:// to a remote hub; use https://, or --insecure if it has no TLS" >&2
			exit 2
		}
		echo "warning: --insecure over plain HTTP to $SERVER" >&2
		echo "         the token and every report travel in the clear" >&2
		[ -n "$BINARY" ] || echo "         and the binary installed below is fetched over the same unverified channel" >&2
	fi
	;;
# Anything else is refused rather than left to curl: ftp:// or the agent's own
# ws:// would fetch the binary in the clear while escaping the test above.
*)
	echo "server URL must start with https:// or http://, not: $SERVER" >&2
	exit 2
	;;
esac
# systemd by the test sd_booted(3) performs, OpenRC by the runlevel it records
# once booted: either may be installed where it is not the running init (WSL, a
# container), and every service call below would fail there after the key is
# spent. Decided before
# the download and the registration for the same reason.
if [ -d /run/systemd/system ]; then
	INIT=systemd
elif [ -e /run/openrc/softlevel ] && command -v rc-update >/dev/null; then
	INIT=openrc
else
	echo "this installer needs systemd or OpenRC running as the init system" >&2
	if command -v systemctl >/dev/null || command -v rc-update >/dev/null; then
		echo "one is installed but did not boot this machine, as in WSL or a container" >&2
	fi
	exit 1
fi

# Alpine ships BusyBox adduser rather than useradd: -S system, -D no password,
# -H no home.
add_user() {
	if command -v useradd >/dev/null; then
		useradd --system --no-create-home --shell /usr/sbin/nologin monitor-agent
	else
		adduser -S -D -H -s /sbin/nologin monitor-agent
	fi
}

# The service user the agent runs as under either init system, created before
# the download and the registration, so a host where this fails keeps the agent
# it already runs and spends no registration key. One case passes this check
# without a user and is settled after the old agent stops; see there.
id -u monitor-agent >/dev/null 2>&1 || add_user ||
	{ echo "cannot create the system user monitor-agent" >&2; exit 1; }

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

# Everything this install writes is written while the running agent still
# serves, into a directory of this run's own beside the final names, the
# download included and the binary before the registration: a full disk then
# ends the script before a key is spent or the agent is stopped, and what
# follows the stop is renames, which need no space. A run that stops early
# leaves nothing behind, and a concurrent one cannot remove what this one
# staged.
install -d -m 0755 "$ROOT"
# A run killed outright leaves its staging behind: a directory holding a whole
# binary, and a service definition beside the final one. Those untouched for a
# day belong to no live run.
find "$ROOT" -maxdepth 1 -name '.install-*' -mmin +1440 -exec rm -rf {} \; 2>/dev/null || true
find /etc/systemd/system /etc/init.d -maxdepth 1 -name 'monitor-agent*.install-*' -mmin +1440 \
	-exec rm -f {} \; 2>/dev/null || true
STAGE="" SERVICE_NEW=""
# Staged files are removed on any exit before they take their final names, and
# $ROOT once nothing is left in it. Until the stop below a signal is turned into
# an exit, since dash runs no EXIT trap for a signal that kills it; from the
# stop on, signals are ignored (see there).
trap 'rm -f ${SERVICE_NEW:+"$SERVICE_NEW"}; [ -z "$STAGE" ] || rm -rf "$STAGE"; rmdir "$ROOT" 2>/dev/null || true' EXIT
trap 'exit 1' HUP INT TERM
STAGE=$(mktemp -d "$ROOT/.install-XXXXXX")
TMP="$STAGE/monitor-agent"

# A machine whose link to the hub cannot carry the binary in time installs one
# uploaded beforehand: registration and the service then need only a few small
# requests. It is copied, so the file given is left as it was and may be $BIN
# itself.
if [ -n "$BINARY" ]; then
	echo "installing $BINARY instead of downloading"
	cp "$BINARY" "$TMP"
else
	echo "downloading monitor-agent ($ARCH)"
	# The hub relays four downloads at once and queues the rest for 30 seconds. A
	# batch run on more machines than drain in that time is turned away with 503,
	# which is retried here rather than failing the machine. Any other refusal is
	# final and shown with the hub's own reason, which --fail would discard.
	#
	# A connection cut before any byte arrived is retried too: some networks
	# reset a share of TLS handshakes to a CDN, which a second attempt usually
	# gets through, and such a cut costs about a second. Exit codes 16, 18, 35,
	# 52, 55, 56 and 92 are those cuts, 16 and 92 being their HTTP/2 form. One
	# that breaks off mid-transfer means a link too slow for the binary, where
	# each retry would wait minutes for the same end, so it stops at once; it and
	# cuts that outlast the retries both end with a pointer to --binary. A
	# refused connection, an unresolved name, a bad certificate or the 300 s
	# limit before any reply stop at once as well. The download precedes the
	# registration, so a retry spends nothing.
	TRIES=0
	while :; do
		RC=0 WHY=""
		OUT=$(curl -sSL --max-time 300 -w '%{http_code} %{size_download}' "$URL" -o "$TMP") || RC=$?
		CODE=${OUT% *} GOT=${OUT#* }
		case "$RC:$CODE:$GOT" in
		0:503:*) WHY="the hub is busy relaying to other machines" ;;
		16:*:0 | 18:*:0 | 35:*:0 | 52:*:0 | 55:*:0 | 56:*:0 | 92:*:0) WHY="the connection to the hub was cut" ;;
		*) break ;;
		esac
		[ "$TRIES" -lt 5 ] || break
		TRIES=$((TRIES + 1))
		echo "$WHY; retrying in 5 seconds"
		sleep 5
	done
	if [ "$RC" != 0 ]; then
		# Cut on every try, or broken off after the body began.
		case "$RC:$CODE:${WHY:+cut}" in
		*:cut | 16:200: | 18:200: | 28:200: | 56:200: | 92:200:)
			echo "the link to the hub did not carry the download; upload monitor-agent-$ARCH-unknown-linux-musl from the agent's latest release to this machine and rerun with --binary FILE" >&2 ;;
		esac
		exit 1
	fi
	[ "$CODE" = 200 ] ||
		{ printf 'download failed (HTTP %s): %s\n' "$CODE" "$(head -n 1 "$TMP" | cut -c1-500)" >&2; exit 1; }
fi
# A relay can answer 200 with something other than the program, such as a
# mirror's error page. Checked before the running agent is stopped, so a batch
# run through such a relay leaves each machine on the agent it had, rather than
# on bytes that cannot start while this script reports success.
[ "$(head -c 4 "$TMP")" = "$(printf '\177ELF')" ] ||
	{ echo "${BINARY:-the download} is not a Linux executable: $(head -n 1 "$TMP" | tr -cd '[:print:]' | cut -c1-200)" >&2; exit 1; }
# e_machine, as the hub checks what it relays: a file uploaded for the other
# architecture is refused here, before a key is spent or the old agent stops.
case "$ARCH:$(od -An -tu2 -j18 -N2 "$TMP" | tr -d ' ')" in
x86_64:62 | aarch64:183) ;;
*) echo "${BINARY:-the download} is not built for $ARCH; use monitor-agent-$ARCH-unknown-linux-musl" >&2; exit 1 ;;
esac

# Kept until the new binary has proved it starts; see not_started. Never over
# an existing copy: a run that died before that check left an unproven binary
# in $BIN, and the copy is the one that ran before it. A hard link: $BIN is
# replaced by a rename, which leaves this inode as it was, and a link takes no
# space.
if [ -f "$BIN" ] && [ ! -f "$BIN.old" ]; then
	ln "$BIN" "$STAGE/old" 2>/dev/null || cp "$BIN" "$STAGE/old"
fi
chmod 0755 "$TMP"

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
	# Re-running the same command must not add a second node, so the token this
	# machine already holds travels with the key. The hub returns it unchanged
	# while it still opens a node, also after the window has closed; otherwise
	# the request is a new registration, which needs an open window. The env file
	# alone cannot tell a node deleted from the panel, and trusting it would keep
	# a revoked token while this installer reported success.
	#
	# Only for the same hub: a token issued by hub A means nothing to hub B.
	HELD=""
	# An env file written before the scheme was lowercased may hold HTTP://.
	CACHED=$(sed -n 's/^MONITOR_SERVER=//p' "$ENV_FILE" 2>/dev/null || true)
	if [ "$(lower_scheme "${CACHED%/}")" = "${SERVER%/}" ]; then
		HELD=$(sed -n 's/^MONITOR_TOKEN=//p' "$ENV_FILE" 2>/dev/null || true)
	fi
	# --name as given, which the hub trims and bounds. The hostname is not sent
	# in its place: it often carries the machine's address or the provider's
	# label, and the name reaches the public page. Without one the hub names
	# the node after its id.
	echo "registering ${NAME:-this machine} with the hub"
	# curl sends no header at all for an empty $HELD. The status follows the body
	# on a line of its own, so a refusal shows the hub's own reason: a closed
	# window, a lockout and a database error share one exit status under --fail.
	# A request that got no response stops here, with curl's own message. The
	# name travels on stdin: as an
	# argument, one beginning with @ would be read as a file to send.
	REPLY=$(printf '%s' "$NAME" | curl -sS --max-time 30 -w '\n%{http_code}' -H "Authorization: Bearer $REGISTER" \
		-H "X-Node-Token: $HELD" --data-binary @- "${SERVER%/}/api/agent/register") || exit 1
	CODE=$(printf '%s\n' "$REPLY" | tail -n 1)
	TOKEN=$(printf '%s\n' "$REPLY" | sed '$d')
	if [ "$CODE" != 200 ]; then
		# The hub answers in one line of text. A proxy or CDN in front may answer
		# with a page of HTML instead, of which the first line is enough.
		printf 'registration failed (HTTP %s): %s\n' "$CODE" "$(printf '%s\n' "$TOKEN" | head -n 1 | cut -c1-500)" >&2
		[ -z "$HELD" ] || echo "if this machine's node was deleted or its token reissued, the token it holds no longer counts." >&2
		exit 1
	fi
	[ -n "$TOKEN" ] || { echo "the hub answered without a token" >&2; exit 1; }
	if [ "$TOKEN" = "$HELD" ]; then
		echo "this machine is already registered; keeping its token and the name the panel shows"
	elif [ -n "$HELD" ]; then
		echo "the token this machine held no longer opens a node; registered as a new node."
		echo "if that token was reissued rather than its node deleted, delete the old node in the panel."
	fi
fi

# The token lives in a root-only environment file rather than the unit, keeping
# it out of `systemctl cat` and the world-readable journal. 0600 root is what
# keeps it private, since $ROOT itself is readable and holds the binaries. Set in
# a subshell, because the unit file written below is read by anyone debugging
# with `systemctl cat` and need not be 0600.
(
	umask 077
	cat >"$STAGE/agent.env" <<ENV
MONITOR_SERVER=$SERVER
MONITOR_TOKEN=$TOKEN
ENV
	[ -z "$IFACE" ] || printf 'MONITOR_IFACE=%s\n' "$IFACE" >>"$STAGE/agent.env"
)

# Whether this machine holds CAP_SYS_ADMIN, without which systemd cannot apply
# the unit's seccomp filters under a User=. Installing a seccomp filter after
# changing uid needs PR_SET_KEEPCAPS and capset(); systemd sets both up, and
# capset() fails with EPERM when the container left the capability out of its
# bounding set -- rootless Podman, or LXC without CAP_SYS_ADMIN -- leaving the
# unit dead at step USER with status 217/USER and "Failed to keep CAP_SYS_ADMIN".
#
# Both sets are checked: CapBnd is the ceiling systemd can work within, CapEff
# is what root holds here now. A unit written without the capability cannot
# start, while one written without the filters starts with less sandboxing, so
# anything short of both is treated as absent.
#
# CAP_SYS_ADMIN is bit 21, 0x200000: the third hex digit from the left of the
# low 32 bits, which is all that is read, since POSIX shell arithmetic need not
# hold a 64-bit mask. The argument is the status file to read: /proc/self/status
# at install time, a fixture in tests. A missing file or line counts as absent,
# so a machine whose capabilities cannot be read gets the portable unit.
has_cap_sys_admin() {
	cap_status=$1
	for cap_set in CapBnd CapEff; do
		cap_bits=$(sed -n "s/^$cap_set:[[:space:]]*//p" "$cap_status" 2>/dev/null | tr -d '[:space:]')
		[ -n "$cap_bits" ] || return 1
		# Anything but 1-16 hex digits is not a capability mask.
		case "$cap_bits" in
		*[!0-9a-fA-F]* | ?????????????????*) return 1 ;;
		esac
		# Put back leading zeros, so a short value is tested by the same digit.
		while [ ${#cap_bits} -lt 8 ]; do cap_bits=0$cap_bits; done
		# Bit 21 is 0x2 of that digit; hex digits with it set are 2367abef.
		case "${cap_bits#"${cap_bits%????????}"}" in
		??[2367abefABEF]?????) ;;
		*) return 1 ;;
		esac
	done
}

# The service definition is staged beside its final name for the reason the
# files above are: /etc commonly shares a disk with $ROOT.
if [ "$INIT" = openrc ]; then
	SERVICE_FILE="$RC_FILE"
	SERVICE_NEW=$(mktemp "$RC_FILE.install-XXXXXX")
	cat >"$SERVICE_NEW" <<RC
#!/sbin/openrc-run
description="monitor agent"
command="$BIN"
command_args="--interval $INTERVAL${INSECURE:+ --insecure}"
supervisor="supervise-daemon"
command_user="monitor-agent"
respawn_delay=5
output_log="$LOG_FILE"
error_log="$LOG_FILE"

depend() {
	need net
}

# The token stays in the root-only env file rather than the service script;
# this runs as root, and the agent inherits what it exports. supervise-daemon
# opens the log only after dropping to command_user, so the file must be the
# agent's, including one an earlier install left to root.
start_pre() {
	checkpath --file --owner monitor-agent --mode 0600 $LOG_FILE
	set -a
	. $ENV_FILE
	set +a
}
RC
else
	SERVICE_FILE="$UNIT_FILE"
	SERVICE_NEW=$(mktemp "$UNIT_FILE.install-XXXXXX")
	{
		cat <<UNIT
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
# RestrictSUIDSGID=, which is therefore stated below where systemd can keep it.
#
# RestrictSUIDSGID=, PrivateDevices= and RestrictAddressFamilies= install
# seccomp filters after User=, which systemd can do only with CAP_SYS_ADMIN:
# it sets PR_SET_KEEPCAPS, changes uid, then capset()s the capability back. In
# an unprivileged container the capability is not in the bounding set, that
# capset() fails with EPERM, and the unit dies at step USER with status 217/USER
# and "Failed to keep CAP_SYS_ADMIN". Those directives are written only when it
# is present. The mount sandboxing below needs none: systemd reports a failed
# unshare() as ENOANO and runs the unit without it.
User=monitor-agent
NoNewPrivileges=yes
UNIT
		if has_cap_sys_admin /proc/self/status; then
			cat <<'UNIT'
RestrictSUIDSGID=yes
PrivateDevices=yes
# AF_NETLINK is how getifaddrs(3) obtains this host's own addresses from the
# kernel; without it the agent reports none. AF_UNIX is what if_nametoindex(3)
# opens to read a nameserver such as fe80::1%wlan0 in resolv.conf; without it
# musl skips that nameserver, and when it is the only one every lookup fails
# with "Try again".
RestrictAddressFamilies=AF_INET AF_INET6 AF_NETLINK AF_UNIX
UNIT
		fi
		cat <<'UNIT'
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
MemoryMax=64M

[Install]
WantedBy=multi-user.target
UNIT
	} >"$SERVICE_NEW"
	chmod 0644 "$SERVICE_NEW"
fi

# Stop an agent already running here before replacing its binary. The service
# name is fixed, so a reinstall could never start a second copy, but without this
# the new binary lands beneath a live process and only the restart at the end
# picks it up. Placed after every write above, so a node that cannot fetch or
# store the new files keeps running.
#
# From here to the health check the agent is down or unproven, and an
# interrupted run would leave it so. Signals that would end or pause the run are
# ignored until it ends, and a failed command no longer ends it: the health
# check settles every step, reporting a running agent or rolling back. Output
# can fail too, once the terminal has gone or a pipe reader has died.
trap '' HUP INT QUIT TERM TSTP PIPE
set +e
if [ "$INIT" = openrc ]; then
	rc-service monitor-agent stop 2>/dev/null || true
else
	systemctl stop monitor-agent 2>/dev/null || true
	# An agent installed before the fixed user ran under DynamicUser=, and while
	# it runs nss-systemd resolves its transient user of the same name: the check
	# above passes, and useradd refuses the name as taken. Stopping the unit
	# releases that user, so the fixed one is created here. Should that fail, the
	# old binary and unit are still in place and are started again.
	id -u monitor-agent >/dev/null 2>&1 || add_user || {
		systemctl start monitor-agent 2>/dev/null || true
		echo "cannot create the system user monitor-agent" >&2
		exit 1
	}
fi
# The new agent is not running. The binary it replaced is put back and started
# again before anything is reported, so a failed upgrade leaves the machine
# reporting as before; the unit and env file just written suit that binary as
# well, since an upgrade keeps the token and the settings. A first install has
# nothing to put back.
not_started() {
	if [ -f "$BIN.old" ]; then
		mv -f "$BIN.old" "$BIN"
		if [ "$INIT" = openrc ]; then
			rc-service monitor-agent restart >/dev/null 2>&1
		else
			systemctl restart monitor-agent
		fi
		echo "monitor-agent did not start; see: $1" >&2
		echo "the previous monitor-agent binary is back in place and was restarted" >&2
	else
		echo "monitor-agent did not start; see: $1" >&2
	fi
	exit 1
}

if ! { { [ ! -f "$STAGE/old" ] || mv -f "$STAGE/old" "$BIN.old"; } &&
	mv -f "$STAGE/monitor-agent" "$BIN" &&
	mv -f "$STAGE/agent.env" "$ENV_FILE" &&
	mv -f "$SERVICE_NEW" "$SERVICE_FILE"; }; then
	echo "the new files could not be renamed into place" >&2
	not_started "the message above"
fi

if [ "$INIT" = openrc ]; then
	# Executable only under its final name, so a staged copy left by a killed
	# run is never taken for a service.
	chmod 0755 "$RC_FILE"
	rc-update add monitor-agent default >/dev/null
	rc-service monitor-agent restart
	# supervise-daemon reports the service started while it respawns an agent
	# that exits at once, so the process itself is what is looked for, inside
	# the respawn delay. pidof rather than pgrep -x, which BusyBox matches
	# against the full path.
	sleep 3
	pidof monitor-agent >/dev/null || not_started "$LOG_FILE"
	rm -f "$BIN.old"
	echo "monitor-agent installed; follow it with: tail -f $LOG_FILE"
	exit 0
fi

systemctl daemon-reload
systemctl enable monitor-agent >/dev/null
# restart rather than `enable --now`: --now leaves an already-running service
# untouched, so reinstalling over a live agent would keep the old binary
# running.
systemctl restart monitor-agent
# Type=simple counts the service started once it is forked, so `restart` above
# succeeds also for one that fails at once -- a user it cannot resolve
# (217/USER), a binary that exits -- and is then restarted every RestartSec.
# Checked inside that window, so a batch run shows the failure on the machine
# where it happened rather than a line reading "installed".
sleep 3
systemctl is-active --quiet monitor-agent || not_started "journalctl -u monitor-agent -n 20"
rm -f "$BIN.old"
echo "monitor-agent installed; follow it with: journalctl -u monitor-agent -f"
