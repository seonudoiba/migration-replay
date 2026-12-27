#!/usr/bin/env bash
# Known-bad / known-good migration corpus (milestone M3): each migration in bad/ must be caught (exit 1 with the
# divergence classes its header names), each in good/ must pass (exit 0).
#
#   corpus/run.sh setup              start a production container from seed.sql, snapshot it, shadows a and b
#   corpus/run.sh [case ...]         run cases (default: all), e.g. bad/drop_column good/additive
#   corpus/run.sh down               remove the shadows
#
# Environment:
#   MREPLAY    the mreplay binary (default: target/debug/mreplay, then mreplay on PATH)
#   WORK       working directory (default: corpus/.work)
#   SNAPSHOT   use an existing snapshot of seed.sql instead of creating one in `setup`
#   IMAGE      MySQL image for the production container (default mysql:8.0.40)
#   PYTHON     Python 3 interpreter for the checks (default: python3, then python)
#
# Each case resets both shadows from the pristine copy, runs the migration on b, replays traffic.log on a and b, and
# checks report.json. Header lines in a case's .sql file say what to expect:
#   -- expect-exit: 1
#   -- expect-class: error_new        a reported (not expected) divergence of this class
#   -- expect-expected: error_new     an expected divergence of this class
#   -- locks: on                      also run the lock analysis: shadow a is reset and migrated while the traffic
#                                     plays against it (slowed down to last about a minute), and the report is rebuilt
#                                     with the result; `expect-lock-class` lines are then checked against that report
# A case's .toml file, if present, is passed as the config (for [[expect]] entries).
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(dirname "$here")"
work="${WORK:-$here/.work}"
image="${IMAGE:-mysql:8.0.40}"
state="$work/state"
prod="mreplay-corpus-prod"
if [[ -z "${MREPLAY:-}" ]]; then
  for c in "$root/target/debug/mreplay" "$root/target/debug/mreplay.exe" "$root/target/release/mreplay" "$root/target/release/mreplay.exe"; do
    [[ -x "$c" ]] && MREPLAY="$c" && break
  done
  MREPLAY="${MREPLAY:-mreplay}"
fi
if [[ -z "${PYTHON:-}" ]]; then
  PYTHON="$(command -v python3 || command -v python)"
fi
mkdir -p "$work"
mr() { "$MREPLAY" "$@" </dev/null; }

setup() {
  local snap="${SNAPSHOT:-}"
  if [[ -z "$snap" ]]; then
    snap="$work/snap"
    echo "== starting $prod ($image) and loading seed.sql"
    docker rm -f -v "$prod" >/dev/null 2>&1 </dev/null || true
    docker run -d --name "$prod" -e MYSQL_ROOT_PASSWORD=corpus -p 127.0.0.1::3306 "$image" \
      --log-bin=binlog --gtid-mode=ON --enforce-gtid-consistency=ON >/dev/null </dev/null
    until docker exec "$prod" mysqladmin ping -h127.0.0.1 -uroot -pcorpus --silent >/dev/null 2>&1 </dev/null; do sleep 3; done
    docker exec -i "$prod" mysql -h127.0.0.1 -uroot -pcorpus <"$here/seed.sql"
    local port
    port="$(docker port "$prod" 3306 </dev/null | head -1 | sed 's/.*://')"
    MYSQL_PWD=corpus mr snapshot --dsn "mysql://root@127.0.0.1:$port/shop" -o "$snap"
    docker rm -f -v "$prod" >/dev/null </dev/null
  fi
  mr shadow up --snapshot "$snap" --name a --name b --pristine --state "$state"
}

traffic() {
  if [[ ! -f "$work/traffic.mrt" ]]; then
    mr import --from general-log "$here/traffic.log" -o "$work/traffic.mrt" >/dev/null
  fi
}

check() { # case report.json exit
  "$PYTHON" - "$@" <<'PY'
import json, re, sys
sql, report, code = sys.argv[1], sys.argv[2], int(sys.argv[3])
head = open(sql, encoding="utf-8").read()
want_exit = int(re.search(r"--\s*expect-exit:\s*(\d+)", head).group(1))
want_classes = re.findall(r"--\s*expect-class:\s*(\w+)", head)
want_expected = re.findall(r"--\s*expect-expected:\s*(\w+)", head)
if len(sys.argv) > 4 and sys.argv[4] == "locks":
    want_classes = re.findall(r"--\s*expect-lock-class:\s*(\w+)", head)
    want_expected = []
r = json.load(open(report, encoding="utf-8"))
reported = {i["class"] for k in ("blocking", "warnings", "infos") for i in r[k]}
expected = {i["class"] for i in r["expected"]}
problems = []
if code != want_exit:
    problems.append(f"exit {code}, wanted {want_exit} ({r['verdict']['reason']})")
problems += [f"no {c} divergence reported" for c in want_classes if c not in reported]
problems += [f"no expected {c} divergence" for c in want_expected if c not in expected]
summary = ", ".join(f"{i['class']}×{i['count']}" for k in ("blocking", "warnings", "infos", "expected") for i in r[k])
print(f"   reported: {summary or 'nothing'}")
if problems:
    print("   FAIL: " + "; ".join(problems))
    sys.exit(1)
print("   ok")
PY
}

run_case() {
  local name="$1" sql="$here/$1.sql" out="$work/runs/$1"
  [[ -f "$sql" ]] || { echo "no case $sql" >&2; return 2; }
  echo "== $name"
  rm -rf "$out" && mkdir -p "$out"
  mr shadow reset --state "$state" >"$out/reset.log" 2>&1 || { echo "   FAIL: shadow reset failed; see $out/reset.log"; return 1; }
  mr migrate --shadow b --sql-file "$sql" -o "$out/migrate" --state "$state" -c "$work/none.toml" >"$out/migrate.log" 2>&1 \
    || { echo "   (the migration failed; see $out/migrate.log)"; }
  local config="$here/$1.toml" code=0
  [[ -f "$config" ]] || config="$work/none.toml"
  mr run --traffic "$work/traffic.mrt" --cut none --state "$state" -c "$config" \
    --migration "$out/migrate/b/migration.json" -o "$out/replay" >"$out/run.log" 2>&1 || code=$?
  if [[ ! -f "$out/replay/report.json" ]]; then
    echo "   FAIL: no report (exit $code); see $out/run.log"
    return 1
  fi
  check "$sql" "$out/replay/report.json" "$code" || return 1
  grep -q -- "-- locks: on" "$sql" || return 0
  echo "   lock analysis on shadow a"
  mr shadow reset --name a --state "$state" >"$out/reset-locks.log" 2>&1 \
    || { echo "   FAIL: shadow reset failed; see $out/reset-locks.log"; return 1; }
  local lcode=0
  mr locks --traffic "$work/traffic.mrt" --shadow a --sql-file "$sql" --cut none --speed 0.004 --warmup 15s \
    --cooldown 5s -c "$config" -o "$out/locks" --state "$state" >"$out/locks.log" 2>&1 || lcode=$?
  [[ -f "$out/locks/locks.json" ]] || { echo "   FAIL: no lock analysis (exit $lcode); see $out/locks.log"; return 1; }
  grep -E "^  (locks|latency|ddl)" "$out/locks.log" | sed 's/^/   /' || true
  code=0
  mr report --run "$out/replay" --locks "$out/locks/locks.json" -c "$config" \
    --migration "$out/migrate/b/migration.json" >"$out/report-locks.log" 2>&1 || code=$?
  check "$sql" "$out/replay/report.json" "$code" locks
}

: >"$work/none.toml"
case "${1:-}" in
  setup) setup; traffic ;;
  down) mr shadow down --state "$state" ;;
  *)
    traffic
    cases=("$@")
    if [[ ${#cases[@]} -eq 0 ]]; then
      for f in "$here"/bad/*.sql "$here"/good/*.sql; do
        f="${f#"$here"/}"
        cases+=("${f%.sql}")
      done
    fi
    failed=0
    for c in "${cases[@]}"; do
      run_case "${c%.sql}" || failed=$((failed + 1))
    done
    echo "== ${#cases[@]} cases, $failed failed"
    [[ $failed -eq 0 ]]
    ;;
esac
