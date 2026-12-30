#!/usr/bin/env bash
# Usage: verify.sh <kalari.exe> ; Windows, disposable profiles only.
BIN=$(cygpath -wa "$1"); fails=0
redact(){ sed -E "s#[A-Za-z]:[^' ]*[\\/]tmp\.[A-Za-z0-9]+#<fixture>#g"; }
new(){ F=$(mktemp -d); mkdir "$F/home" "$F/data" "$F/project"; NEWR="$F/home/.kalari"; OLDR="$F/data/kalari"; echo; echo "=== $1"; }
k(){ echo "\$ kalari $*" | redact
  (cd "$F/project"; env -u KALARI_DB_PATH -u HOME USERPROFILE="$(cygpath -w "$F/home")" LOCALAPPDATA="$(cygpath -w "$F/data")" "${X[@]}" "$BIN" "$@" </dev/null) >"$F/out" 2>&1; RC=$?
  redact <"$F/out"; echo "exit=$RC"; }
ok(){ if eval "$2"; then echo "PASS $1"; else echo "FAIL $1"; fails=$((fails+1)); fi; }
hash(){ (cd "$1"; find . -type f ! -name '*-shm' ! -name '*-wal' -exec sha256sum {} + | sort); }
X=()
new "AC1 fresh profile"; k connect claude-code --project . --yes
ok "catalog created in home/.kalari" '[ $RC = 0 ] && [ -f "$NEWR/kalari.db" ]'
ok "no legacy directory created" '[ ! -e "$OLDR" ]'
k history; ok "next command reuses it" '[ $RC = 0 ]'

new "Legacy-only profile keeps its installation"; mkdir "$OLDR"; k connect claude-code --project . --yes --db "$(cygpath -w "$OLDR/kalari.db")"
k doctor --project .; ok "doctor trusts the managed legacy entry" 'grep -q "Bypass check: ok" "$F/out"'
k skill list; ok "legacy used, no home catalog" '[ $RC = 0 ] && [ ! -e "$NEWR" ]'

new "AC2 two installations"; mkdir "$OLDR"; k connect claude-code --project . --yes --db "$(cygpath -w "$OLDR/kalari.db")"; cp -r "$OLDR" "$NEWR"; H=$(hash "$F")
k skill list; ok "refused with both paths and --db advice" '[ $RC != 0 ] && grep -q "both .*and.*--db <path>" "$F/out"'

new "AC2 partial legacy state"; mkdir "$OLDR"; echo > "$OLDR/config.toml"
k connect claude-code --project . --yes; ok "refused" '[ $RC != 0 ] && grep -q "contains config.toml but no kalari.db" "$F/out"'
ok "nothing created" '[ ! -e "$NEWR" ] && [ "$(ls "$OLDR")" = config.toml ] && [ ! -e "$F/project/.mcp.json" ]'

new "AC2 unreadable legacy root (ACL deny)"; mkdir "$OLDR"; echo > "$OLDR/kalari.db"
W=$(cygpath -w "$OLDR"); MSYS_NO_PATHCONV=1 icacls "$W" /deny "$USERNAME:(OI)(CI)(RX)" >/dev/null
k skill list; ok "refused, no home catalog" '[ $RC != 0 ] && grep -q "cannot inspect" "$F/out" && [ ! -e "$NEWR" ]'
MSYS_NO_PATHCONV=1 icacls "$W" /remove:d "$USERNAME" >/dev/null

new "AC2 unresolved home"; X=(-u USERPROFILE); (cd "$F/project"; env -u KALARI_DB_PATH -u HOME -u USERPROFILE LOCALAPPDATA="$(cygpath -w "$F/data")" "$BIN" skill list) >"$F/out" 2>&1; RC=$?; redact <"$F/out"; X=()
ok "refused naming USERPROFILE" '[ $RC != 0 ] && grep -q "USERPROFILE is not set" "$F/out" && [ -z "$(ls "$F/data")" ]'

new "AC3 overrides beat legacy"; mkdir "$OLDR"; k connect claude-code --project . --yes --db "$(cygpath -w "$OLDR/kalari.db")"; H=$(hash "$OLDR")
k skill list --db "$(cygpath -w "$F/flag/kalari.db")"; ok "--db used" '[ $RC = 0 ] && [ -f "$F/flag/kalari.db" ]'
X=(KALARI_DB_PATH="$(cygpath -w "$F/env/kalari.db")"); k skill list; X=(); ok "KALARI_DB_PATH used" '[ $RC = 0 ] && [ -f "$F/env/kalari.db" ]'
ok "legacy files byte-identical, no home catalog" '[ "$H" = "$(hash "$OLDR")" ] && [ ! -e "$NEWR" ]'
echo; echo "failures=$fails"; exit $fails
