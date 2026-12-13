#!/bin/sh
# mailrust: one-command install on a Linux server with systemd.
#
#   curl -fsSL https://mailrust.com/install.sh | sh
#   curl -fsSL https://mailrust.com/install.sh | sh -s -- --domain mail.example.com
#
# What it does:
#   - puts the program in /usr/local/bin/mailrust (one static file, any Linux);
#   - creates the system user "mailrust", the data folder /var/lib/mailrust,
#     the settings file /etc/mailrust/mailrust.env and the systemd service;
#   - starts the service and prints the first-run link.
#
# With --domain, mailrust serves HTTPS itself on ports 443 and 80 and gets a
# Let's Encrypt certificate on its own: point the domain's A/AAAA records at
# this server first. Without it, mailrust listens on 127.0.0.1:8420 and your
# web server (nginx, Caddy, a hosting panel) proxies to it.
#
# Running it again updates the program and keeps data and settings.
#
# Options:
#   --domain NAME     serve HTTPS for NAME (Let's Encrypt)
#   --email ADDRESS   contact for Let's Encrypt notices (optional)
#   --listen ADDR     address for proxy mode (default 127.0.0.1:8420)
#   --version VER     install this version instead of the latest
#   --no-start        install, but do not start the service
#   --uninstall       remove the program and the service; keep data and settings
#   --purge           with --uninstall: also delete data and settings (cannot be undone)
#
# This file is part of mailrust (Copyright mailrust.com). Source of truth:
# scripts/install.sh in the mailrust repository.
set -eu

BASE="${MAILRUST_BASE:-https://mailrust.com}"
PREFIX=/usr/local/bin
DATA=/var/lib/mailrust
CONF=/etc/mailrust
UNIT=/etc/systemd/system/mailrust.service
USER_NAME=mailrust

DOMAIN=""
EMAIL=""
LISTEN=""
VERSION=""
START=1
UNINSTALL=0
PURGE=0

say() { printf '%s\n' "mailrust: $*"; }
fail() { printf '%s\n' "mailrust: $*" >&2; exit 1; }
usage() {
    cat <<USAGE
mailrust installer

  curl -fsSL $BASE/install.sh | sh
  curl -fsSL $BASE/install.sh | sh -s -- --domain mail.example.com

  --domain NAME     serve HTTPS for NAME (Let's Encrypt); point its DNS here first
  --email ADDRESS   contact for Let's Encrypt notices (optional)
  --listen ADDR     address for proxy mode (default 127.0.0.1:8420)
  --version VER     install this version instead of the latest
  --no-start        install, but do not start the service
  --uninstall       remove the program and the service; keep data and settings
  --purge           with --uninstall: also delete data and settings (cannot be undone)
USAGE
}

while [ $# -gt 0 ]; do
    case "$1" in
        --domain) DOMAIN="${2:-}"; shift 2 ;;
        --email) EMAIL="${2:-}"; shift 2 ;;
        --listen) LISTEN="${2:-}"; shift 2 ;;
        --version) VERSION="${2:-}"; shift 2 ;;
        --no-start) START=0; shift ;;
        --uninstall) UNINSTALL=1; shift ;;
        --purge) PURGE=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) fail "unknown option: $1 (see --help)" ;;
    esac
done

[ "$(id -u)" = 0 ] || fail "run as root (for example: curl -fsSL $BASE/install.sh | sudo sh)"
[ "$(uname -s)" = Linux ] || fail "mailrust runs on Linux"
command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ] || fail "this installer needs systemd; without it, use Docker (see $BASE/docs)"

case "$(uname -m)" in
    x86_64|amd64) TARGET=linux-x86_64 ;;
    aarch64|arm64) TARGET=linux-aarch64 ;;
    *) fail "this machine ($(uname -m)) is not supported: mailrust runs on x86_64 and ARM (aarch64)" ;;
esac

if [ "$UNINSTALL" = 1 ]; then
    systemctl disable --now mailrust >/dev/null 2>&1 || true
    rm -f "$UNIT" "$PREFIX/mailrust" "$PREFIX/mailrust.previous" "$PREFIX/mailrust.new"
    systemctl daemon-reload
    if [ "$PURGE" = 1 ]; then
        rm -r "$DATA" "$CONF" 2>/dev/null || true
        userdel "$USER_NAME" >/dev/null 2>&1 || true
        say "removed the program, the service, data and settings"
    else
        say "removed the program and the service; data in $DATA and settings in $CONF are kept"
    fi
    exit 0
fi

fetch() { curl -fsSL --proto '=https,http' --retry 3 "$1"; }
command -v curl >/dev/null 2>&1 || fail "curl is needed"
command -v sha256sum >/dev/null 2>&1 || fail "sha256sum is needed (coreutils)"
command -v gzip >/dev/null 2>&1 || fail "gzip is needed"

# Ask for a domain when someone is at the keyboard and did not name one.
# /dev/tty exists even without a terminal (ssh host 'curl … | sh', cloud-init,
# CI), but opening it then fails: try to open it instead of trusting the file.
can_ask() { (: < /dev/tty) 2>/dev/null && (: > /dev/tty) 2>/dev/null; }
if [ -z "$DOMAIN" ] && [ -z "$LISTEN" ] && [ ! -f "$CONF/mailrust.env" ] && can_ask; then
    printf '%s' "mailrust: domain for HTTPS (mail.example.com), or empty to run behind your own web server: " > /dev/tty
    read -r DOMAIN < /dev/tty || DOMAIN=""
fi

if [ -n "$DOMAIN" ]; then
    case "$DOMAIN" in
        *.*) ;;
        *) fail "\"$DOMAIN\" is not a domain name" ;;
    esac
    # Ports 443 and 80 must be free: mailrust takes them itself.
    if command -v ss >/dev/null 2>&1; then
        for port in 443 80; do
            if ss -ltnH "sport = :$port" 2>/dev/null | grep -q . && ! ss -ltnpH "sport = :$port" 2>/dev/null | grep -q '"mailrust"'; then
                fail "port $port is taken by another program; stop it, or install without --domain and proxy to 127.0.0.1:8420"
            fi
        done
    fi
fi

# ── the program ──────────────────────────────────────────────────────────
if [ -z "$VERSION" ]; then
    VERSION="$(fetch "$BASE/download/latest.txt" | tr -d ' \r\n')" || fail "cannot reach $BASE"
fi
FILE="mailrust-$VERSION-$TARGET.gz"
TMP="$(mktemp -d)"
trap 'rm -r "$TMP" 2>/dev/null || true' EXIT
say "downloading mailrust $VERSION"
fetch "$BASE/download/$VERSION/$FILE" > "$TMP/$FILE" || fail "cannot download $FILE"
fetch "$BASE/download/$VERSION/$FILE.sha256" > "$TMP/$FILE.sha256" || fail "cannot download the checksum"
( cd "$TMP" && sha256sum -c "$FILE.sha256" >/dev/null 2>&1 ) || fail "checksum mismatch: the download is damaged"
gzip -dc "$TMP/$FILE" > "$TMP/mailrust"
chmod 755 "$TMP/mailrust"
"$TMP/mailrust" version >/dev/null 2>&1 || fail "the downloaded program does not run on this machine"
if [ -x "$PREFIX/mailrust" ]; then
    cp -p "$PREFIX/mailrust" "$PREFIX/mailrust.previous"
fi
mv -f "$TMP/mailrust" "$PREFIX/mailrust"
say "installed $("$PREFIX/mailrust" version)"

# ── user, folders, settings ──────────────────────────────────────────────
if ! id "$USER_NAME" >/dev/null 2>&1; then
    NOLOGIN="$(command -v nologin || echo /bin/false)"
    useradd --system --home-dir "$DATA" --no-create-home --shell "$NOLOGIN" "$USER_NAME"
fi
install -d -m 750 -o "$USER_NAME" -g "$USER_NAME" "$DATA"
install -d -m 750 -o root -g "$USER_NAME" "$CONF"
if [ ! -f "$CONF/mailrust.env" ]; then
    {
        echo "# mailrust settings. Restart after a change: systemctl restart mailrust"
        echo "MAILRUST_DATA_DIR=$DATA"
        if [ -n "$DOMAIN" ]; then
            echo "MAILRUST_DOMAIN=$DOMAIN"
            [ -n "$EMAIL" ] && echo "MAILRUST_ACME_EMAIL=$EMAIL"
        else
            echo "MAILRUST_LISTEN=${LISTEN:-127.0.0.1:8420}"
            echo "# The address people open; set it when the first-run page cannot guess it:"
            echo "# MAILRUST_PUBLIC_URL=https://mail.example.com"
        fi
        echo "MAILRUST_LOG=info"
    } > "$CONF/mailrust.env"
    chown root:"$USER_NAME" "$CONF/mailrust.env"
    chmod 640 "$CONF/mailrust.env"
fi

cat > "$UNIT" <<UNIT
[Unit]
Description=mailrust: mail, newsletters and outreach
Documentation=$BASE/docs
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=$USER_NAME
Group=$USER_NAME
EnvironmentFile=$CONF/mailrust.env
WorkingDirectory=$DATA
ExecStart=$PREFIX/mailrust
Restart=always
RestartSec=3
# Ports 443 and 80 for built-in HTTPS, without running as root.
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
NoNewPrivileges=yes
ProtectSystem=strict
ReadWritePaths=$DATA
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectControlGroups=yes
RestrictNamespaces=yes
RestrictSUIDSGID=yes
LockPersonality=yes
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload

if [ "$START" = 0 ]; then
    say "installed; start it with: systemctl enable --now mailrust"
    exit 0
fi

if systemctl is-active --quiet mailrust; then
    systemctl restart mailrust
else
    systemctl enable --now mailrust >/dev/null 2>&1
fi

# Wait until it answers: with its own HTTPS, until the certificate is there.
set -a
. "$CONF/mailrust.env"
set +a
NAME="$(printf '%s' "${MAILRUST_DOMAIN:-}" | cut -d, -f1)"
up=0
i=0
limit=30
[ -n "$NAME" ] && limit=120 && say "getting a Let's Encrypt certificate for $NAME"
while [ $i -lt $limit ]; do
    if [ -n "$NAME" ]; then
        curl -fsS -o /dev/null --resolve "$NAME:443:127.0.0.1" "https://$NAME/t/ping" 2>/dev/null && up=1
    else
        curl -fsS -o /dev/null "http://${MAILRUST_LISTEN:-127.0.0.1:8420}/t/ping" 2>/dev/null && up=1
    fi
    [ $up = 1 ] && break
    systemctl is-active --quiet mailrust || break
    i=$((i + 1))
    sleep 1
done
if [ $up != 1 ]; then
    systemctl is-active --quiet mailrust || fail "the service did not start; see: journalctl -u mailrust -n 100"
    [ -n "$NAME" ] && fail "the service runs, but HTTPS is not up yet: check that $NAME points to this server and ports 80/443 are open; see: journalctl -u mailrust -n 100"
    fail "the service runs, but does not answer; see: journalctl -u mailrust -n 100"
fi

LINK="$(runuser -u "$USER_NAME" -- "$PREFIX/mailrust" setup-link 2>/dev/null | tail -n 1 || true)"
say "running"
case "$LINK" in
    *setup\?token=*)
        if [ -n "$NAME" ]; then
            say "open this link to create the administrator: $LINK"
        else
            TOKEN="${LINK##*token=}"
            say "it listens on ${MAILRUST_LISTEN:-127.0.0.1:8420}: point your web server there (docs: $BASE/docs),"
            say "then open https://YOUR-DOMAIN/setup?token=$TOKEN to create the administrator"
        fi
        ;;
    *) say "$LINK" ;;
esac
say "update later with: mailrust update"
