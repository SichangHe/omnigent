#!/bin/bash
# Move a systemd user install of Omnigent between two virtual environments. (authored by agents)
#   switch_install.sh to   OLD_VENV NEW_VENV   back up the database and units, then run NEW_VENV
#   switch_install.sh back OLD_VENV NEW_VENV   restore both; what NEW_VENV wrote is kept as chat.db.after
# Environment: SERVER_UNIT, HOST_UNIT, OMNIGENT_DB, OMNIGENT_URL; see the defaults below.
set -euo pipefail
[ $# = 3 ] || { sed -n '2,5p' "$0" >&2; exit 2; }
action=$1 old=$(realpath "$2") new=$(realpath "$3")
server=${SERVER_UNIT:-omnigent-server} host=${HOST_UNIT:-omnigent-host}
db=${OMNIGENT_DB:-$HOME/.omnigent/chat.db} url=${OMNIGENT_URL:-http://127.0.0.1:6767}
units=$HOME/.config/systemd/user keep=$(dirname "$db")/before-$(basename "$new")

unit_files() {
    find "$units/$server.service" "$units/$host.service" "$units/$server.service.d" "$units/$host.service.d" \
        -type f 2>/dev/null || true
}
say() { echo "$(date -u +%T) $*"; }
stop() { say "stopping"; systemctl --user stop "$host" "$server"; }
start() {
    systemctl --user daemon-reload
    systemctl --user start "$server"
    # The first start of a new version migrates the database before it answers.
    for _ in $(seq 300); do curl -fsS -m 5 -o /dev/null "$url/v1/agents" 2>/dev/null && break; sleep 1; done
    curl -fsS -m 5 -o /dev/null "$url/v1/agents"
    say "server answers"
    systemctl --user start "$host"
    sleep 5 # the host's old "online" status may outlive the restart
    for _ in $(seq 60); do
        curl -fsS -m 5 "$url/v1/hosts" | grep -qE '"status": ?"online"' && { say "host online"; return; }
        sleep 1
    done
    say "host is not online" >&2; return 1
}

case $action in
to)
    [ ! -e "$keep" ] || { echo "$keep exists: already switched?" >&2; exit 1; }
    mapfile -t files < <(unit_files | xargs grep -lF "$old/")
    [ ${#files[@]} -ge 2 ] || { echo "the units do not run $old" >&2; exit 1; }
    "$new/bin/python" -c 'import omnigent'
    room=$(df --output=avail -B1 "$(dirname "$db")" | tail -1)
    [ "$room" -gt $((3 * $(stat -c %s "$db"))) ] || { echo "too little disk space" >&2; exit 1; }
    stop
    mkdir -m 700 "$keep.part"
    "$old/bin/python" - "$db" "$keep.part/chat.db" <<'PY'
import sqlite3, sys
source, copy = (sqlite3.connect(path) for path in sys.argv[1:])
source.backup(copy)
assert copy.execute("pragma quick_check").fetchone() == ("ok",)
PY
    tar -C "$units" -cf "$keep.part/units.tar" "${files[@]#"$units"/}"
    mv "$keep.part" "$keep"
    say "backed up to $keep"
    sed -i "s|$old/|$new/|g" "${files[@]}"
    start ;;
back)
    [ -e "$keep/chat.db" ] || { echo "no backup in $keep" >&2; exit 1; }
    stop
    tar -C "$units" -xf "$keep/units.tar"
    for suffix in "" -wal -shm; do [ ! -e "$db$suffix" ] || mv "$db$suffix" "$db.after$suffix"; done
    cp "$keep/chat.db" "$db.part" && mv "$db.part" "$db"
    mv "$keep" "$keep.used-$(date -u +%Y%m%dT%H%M%S)"
    start ;;
*) sed -n '2,5p' "$0" >&2; exit 2 ;;
esac
