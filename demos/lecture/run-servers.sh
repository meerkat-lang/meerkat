#!/usr/bin/env bash
# Start every server used in the lecture demos and write their URLs to urls.env.
#
#   demos/lecture/run-servers.sh            # localhost (laptop-only fallback)
#   demos/lecture/run-servers.sh --vm       # on the cloud VM: listen on all interfaces
#   demos/lecture/run-servers.sh --stop     # stop the servers this script started
#
# On the VM, copy the printed urls.env to the laptop, then: source urls.env
# Identity keys in demos/lecture/keys/ keep the Peer IDs stable across restarts,
# so urls.env stays valid as long as the IP does.
set -euo pipefail
cd "$(dirname "$0")/../.."

M=${MEERKAT:-target/release/meerkat}
LOG=${LOGDIR:-/tmp/meerkat-lecture}
KEYS=demos/lecture/keys
D=demos/lecture
mkdir -p "$LOG" "$KEYS"

if [[ "${1:-}" == "--stop" ]]; then
    if [[ -f "$LOG/pids" ]]; then
        xargs -r kill < "$LOG/pids" 2>/dev/null || true
        rm -f "$LOG/pids"
    fi
    echo "stopped; remaining meerkat processes:"; ps -C meerkat -o pid,args || true
    exit 0
fi

LOCAL=--local
if [[ "${1:-}" == "--vm" ]]; then LOCAL=; fi

if [[ ! -x "$M" ]]; then
    echo "building $M ..."; cargo build --release -p meerkat
fi
if ps -C meerkat -o pid= >/dev/null; then
    echo "meerkat processes already running; run '$0 --stop' first:"; ps -C meerkat -o pid,args; exit 1
fi
: > "$LOG/pids"
: > "$LOG/urls.env"
# Until every server is up, a failure or Ctrl+C stops the ones already started
trap 'xargs -r kill < "$LOG/pids" 2>/dev/null || true; rm -f "$LOG/pids" "$LOG/urls.env"' EXIT

# start NAME PORT FILE [extra args...]: start a server, wait for its Service URL lines.
start() {
    local name=$1 port=$2 file=$3; shift 3
    nohup "$M" -s $LOCAL -p "$port" --identity "$KEYS/$name.key" -f "$file" "$@" \
        > "$LOG/$name.log" 2>&1 &
    echo $! >> "$LOG/pids"
    for _ in $(seq 1 60); do
        grep -q "Server running" "$LOG/$name.log" && break
        sleep 0.25
    done
    if ! grep -q "Server running" "$LOG/$name.log"; then
        echo "server $name failed to start:"; cat "$LOG/$name.log"; exit 1
    fi
    grep "Service URL" "$LOG/$name.log" | awk '{print $3}' | while read -r url; do
        local var=${url##*/}; var=${var^^}
        [[ $var == HOME ]] && var=HOMESVC   # never clobber $HOME
        echo "export $var=$url" >> "$LOG/urls.env"
    done
    grep "Browser clients" "$LOG/$name.log" | awk '{print "export " toupper(n) "_WS=" $5}' n="$name" >> "$LOG/urls.env"
}

# D2/D3: bank accounts
start alice 9500 $D/alice.mkt
start bob   9510 $D/bob.mkt
# D4: diamond (left and right import src)
start src   9800 $D/src.mkt   # not 9100: networks often block the printer port
source "$LOG/urls.env"
start left  9200 $D/left.mkt  -i "$SRC"
start right 9300 $D/right.mkt -i "$SRC"
# D6: live updates
start inverter 9600 $D/update/inverter.mkt
source "$LOG/urls.env"
start home  9610 $D/update/home.mkt -i "$INVERTER"
# D8: tables
start board 9700 $D/tables/board.mkt
# D7: web dashboard (inverter/battery/home of demo-2, plus dashboard.mkt for browsers)
start dash  9240 demos/demo-2/server.mkt

# demo-2 defines its own inverter/home; keep them distinct from D6's.
sed -i -E "/9240/ s/export (INVERTER|HOMESVC|BATTERY)=/export DASH_\1=/; s/DASH_HOMESVC/DASH_HOME/" "$LOG/urls.env"
trap - EXIT

echo
echo "URLs written to $LOG/urls.env:"
sed -E 's#/p2p/12D3[A-Za-z0-9]+#/p2p/…#' "$LOG/urls.env"
echo
echo "On the laptop:  source urls.env   (copy it over first if these servers are on the VM)"
