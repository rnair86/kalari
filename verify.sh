#!/usr/bin/env bash
# Usage: verify.sh <kalari binary>. Runs doctor in disposable Windows profiles.
set -u
BIN=$(cygpath -wa "$1"); W=$(mktemp -d); WW=$(cygpath -w "$W"); failures=0
CANARY=canary-secret-51c0de
clean=(env -u KALARI_DB_PATH -u HOME -u USERPROFILE -u LOCALAPPDATA -u XDG_DATA_HOME -u XDG_CONFIG_HOME DEMO_API_KEY=$CANARY)
new() { F="$W/$1"; FW="$WW\\$1"; mkdir -p "$F/home" "$F/project" "$F/data"; prof=("USERPROFILE=$FW\\home" "LOCALAPPDATA=$FW\\data"); }
state() { (cd "$F" && find . | sort; find . -type f -exec sha256sum {} + | sort) ; }
doctor() { # env assignments, then --, then args
  local e=(); while [ "$1" != -- ]; do e+=("$1"); shift; done; shift
  local before; before=$(state)
  OUT=$(cd "$F" && "${clean[@]}" "${e[@]}" "$BIN" doctor --project project "$@" 2>&1); RC=$?
  echo "\$ kalari doctor $* [exit $RC]" | sed "s|${WW//\\/\\\\}|<fixture>|g"
  printf '%s\n' "$OUT" | sed "s|${WW//\\/\\\\}|<fixture>|g; s/^/    /"
  [ "$before" = "$(state)" ]; check "files unchanged" $?
}
check() { if [ "$2" = 0 ]; then echo "PASS $1"; else echo "FAIL $1"; failures=$((failures+1)); fi; }
has() { grep -qF -- "$2" <<<"$OUT"; check "$1" $?; }
hasnt() { ! grep -qF -- "$2" <<<"$OUT"; check "$1" $?; }
db() { "${clean[@]}" "$BIN" history --db "$1" >/dev/null 2>&1; mkdir -p "$(dirname "$(cygpath -u "$1")")"; [ -f "$(cygpath -u "$1")" ] || (cd "$F" && "${clean[@]}" "$BIN" connect claude-code --project project --yes --db "$1" >/dev/null 2>&1); [ -f "$(cygpath -u "$1")" ] || { echo "FAIL fixture $1"; failures=$((failures+1)); }; }

echo "== AC1 legacy only"; new ac1; db "$FW\\data\\kalari\\kalari.db"; doctor "${prof[@]}" --
has "legacy path and origin" "Database: '$FW\\data\\kalari\\kalari.db' (legacy location from an earlier release)"
echo "== AC2 two installations"; new ac2; db "$FW\\data\\kalari\\kalari.db"; db "$FW\\home\\.kalari\\kalari.db"; doctor "${prof[@]}" --
[ $RC -ne 0 ]; check "unsuccessful exit" $?; has "home path" "$FW\\home\\.kalari\\kalari.db"; has "legacy path" "$FW\\data\\kalari\\kalari.db"; has "hint" "pass --db <path>"
echo "== AC3 explicit path, no home variables"; new ac3; db "$FW\\custom\\kalari.db"; printf 'version = 1\n[servers.demo]\nenv = { KEY = "%s" \n' $CANARY > "$F/custom/config.toml"; doctor -- --db "$FW\\custom\\kalari.db"
has "custom path" "Database: '$FW\\custom\\kalari.db' (from --db)"; hasnt "no secret in output" $CANARY
echo "== Mismatch: environment override hides an installation"; new mm; db "$FW\\work.db"; db "$FW\\home\\.kalari\\kalari.db"; doctor "${prof[@]}" "KALARI_DB_PATH=$FW\\work.db" --
has "environment origin" "'$FW\\work.db' (from KALARI_DB_PATH)"; has "hidden default" "Note: without KALARI_DB_PATH, Kalari would use '$FW\\home\\.kalari\\kalari.db' (default home location)"
echo "== Mismatch: connected agent starts another database"; new agent; db "$FW\\agent\\kalari.db"; mkdir -p "$F/home/.kalari"; cp "$F/agent/kalari.db" "$F/home/.kalari/"; doctor "${prof[@]}" --
has "names the agent's database" "starts 'kalari' with database '$FW\\agent\\kalari.db', not the one above"; [ $RC -ne 0 ]; check "unsuccessful exit" $?
echo "== Mismatch: data directory moved, agent left on the old path"; new moved; db "$FW\\old\\kalari.db"; mv "$F/old" "$F/new"; doctor "${prof[@]}" -- --db "$FW\\new\\kalari.db"
has "names the old database" "with database '$FW\\old\\kalari.db'"; [ $RC -ne 0 ]; check "unsuccessful exit" $?
echo "== Fresh profile"; new fresh; doctor "${prof[@]}" --
has "not created yet" "'$FW\\home\\.kalari\\kalari.db' (default home location, not created yet)"
echo "failures=$failures"; echo "fixtures: disposable"; exit $((failures>0))
