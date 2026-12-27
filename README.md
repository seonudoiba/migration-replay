# Migration Replay

Prove a database migration is safe before it reaches production: replay real production traffic against the old
and the migrated copy of the database and report every difference.

## Status

Milestones **M0** (capture and the traffic file format, log sources only), **M1** (snapshots, Docker shadows,
the migration step), **M2** (replay and comparison) and **M3** (grouping, expected changes, reports, the migration
corpus):

| Crate | What it does |
|---|---|
| `crates/sql-rewrite` | Statement fingerprints (`select * from t where id = ?`) and statement kinds. Lexer-based, never fails. Meant to be shared with Tenant Guard. |
| `crates/mr-traffic` | The `.mrt` traffic file: records, block-compressed writer, indexed reader with seek by time, statistics. |
| `crates/mr-capture` | Importers for the MySQL/MariaDB general log and slow log; filters and whole-session sampling. |
| `crates/mr-shadow` | Snapshots (`mysqldump` with GTID / binlog position and server variables), Docker shadows (restore once, clone the volume for the rest), the migration step (general log + schema diff). |
| `crates/mr-replay` | The replayer: one connection per captured session per shadow, prepared statements, `SET TIMESTAMP` to the captured time, volatile-function and ordering analysis, result hashing (ordered and multiset, and without the columns the migration added), divergence classes grouped by fingerprint and linked to the divergent write that caused them, the snapshot cut (GTID or time). |
| `crates/mr-report` | Expected changes (`[[expect]]`), redaction of samples, and the HTML, JSON, JUnit and Markdown reports. |
| `bins/mreplay` | The CLI: `import`, `inspect`, `export`, `snapshot`, `shadow up/down/reset/list`, `migrate`, `run`, `report`. |
| `corpus/` | Known-bad and known-good migrations with a traffic log that must catch, or pass, each of them. |

Not built yet: the Tenant Guard tap and pcap capture, performance, plan and lock analysis (M4), CI integration (M5),
PostgreSQL. Divergences are grouped by fingerprint and class; a read that differs after an earlier divergent write to
the same table is linked to that write.

M1 drives the `docker` CLI rather than the Docker API (`bollard`), and runs the MySQL client tools inside the
server image, so the host needs only Docker and the client always matches the server.

## Use

```sh
cargo build --release
mreplay import --from general-log /var/log/mysql/general.log -o traffic.mrt \
    --exclude-user repl --exclude-user monitor --duration 1h
mreplay import --from slow-log /var/log/mysql/slow.log -o traffic.mrt   # long_query_time = 0
mreplay inspect traffic.mrt --top 20
mreplay export traffic.mrt --jsonl -o traffic.jsonl
```

Snapshots, shadows and the migration (needs Docker):

```sh
MYSQL_PWD=… mreplay snapshot --dsn mysql://capture@prod-db:3306/app -o snap/
mreplay shadow up --snapshot snap/ --name a --name b      # restore into a, clone a's volume into b
mreplay shadow up --snapshot snap/ --pristine             # also keep a clean copy, then:
mreplay shadow reset                                      # put a and b back to the snapshot (no restore)
mreplay migrate --shadow b                                # runs [migration] from mreplay.toml
mreplay migrate --shadow b --sql-file migrations/add_status.sql
mreplay shadow list
mreplay shadow down
```

```toml
# mreplay.toml
[migration]
command = "php artisan migrate --force"
workdir = "../app"
env = { DB_HOST = "{{shadow.host}}", DB_PORT = "{{shadow.port}}", DB_DATABASE = "{{shadow.db}}",
        DB_USERNAME = "{{shadow.user}}", DB_PASSWORD = "{{shadow.password}}" }
timeout = "2h"
# or: sql_files = ["migrations/add_status.sql"]

[shadows]
cpus = 4
memory = "8g"
```

`migrate` writes `run/migrate/<shadow>/`: `migration.json` (outcome, every statement the migration ran with an
approximate duration), `schema-diff.txt`, the schema before and after, and the command's output. It exits 1 if the
migration fails and 2 on a tool or environment error. Shadow passwords are kept in `.mreplay/shadows.json`; shadows
listen on 127.0.0.1 only.

Replay and compare (A is the baseline, B the migrated shadow):

```sh
mreplay run --traffic traffic.mrt --a a --b b             # lockstep: capture order, deterministic
mreplay run --traffic traffic.mrt --mode sessions --speed 2
mreplay run --traffic traffic.mrt --reads-only --max-statements 100000
```

`run` writes to `run/replay/`: `summary.json` (counts, fidelity, divergence groups with samples),
`divergences.jsonl` (one line per divergent statement), `run.json`, and the reports: `report.html` (self-contained),
`report.json` (versioned schema), `junit.xml` (a test case per fingerprint; blocking divergences fail) and
`summary.md` (for a pull-request comment). Exit codes: 0 no blocking divergences, 1 blocking divergences (`error_new`,
`result_mismatch`, `columns_changed`, `rows_affected_mismatch`, `prepare_failed`) or a failed migration, 2 tool or
environment error, 3 inconclusive (nothing replayed, or fewer than `fidelity_min`, default 99%, of statements replayed
without replayer errors).

`run` reads `run/migrate/<B>/migration.json` when it exists (or `--migration`): a `SELECT *` that only gains columns
the migration added is reported as `columns_added` (info) when the other columns are equal. Sample values in reports
are redacted to their kind and length unless `--no-redact` or `[report] redact_samples = false`. Rebuild the reports
after changing expectations, without replaying again:

```sh
mreplay report --run run/replay                           # all four formats into the run directory
mreplay report --run run/replay --markdown pr.md --link https://ci.example/artifacts/report.html
```

Expected changes are declared in `mreplay.toml`; they are listed in their own report section and do not fail the run.
Divergences that follow from an expected one (a read that differs because an expected write failed) are expected too.

```toml
[[expect]]
kind = "column_renamed"           # also: column_dropped { table, column }
table = "orders"
from = "customer_ref"
to = "customer_id"
reason = "the app switched to customer_id in 4.2"

[[expect]]
kind = "fingerprint_errors"       # or kind = "fingerprint" with classes = ["result_mismatch"]
fingerprint = "SELECT legacy_flag FROM accounts WHERE id = ?"

[[expect]]
kind = "columns_added"
table = "invoices"
columns = ["status"]

[[expect]]
kind = "ignore_table"
table = "audit_events"

[compare]
fidelity_min = 0.99

[report]
redact_samples = true
``` Traffic the snapshot already contains is skipped: by GTID when the capture recorded commits, otherwise by the
snapshot's start time (`--cut`). In lockstep, a statement still running after `--stall` (default 500 ms, raised
automatically to a few round trips on slow links) is taken to wait for another session's lock, and the replay moves
on, as production did.

Log timestamps without a zone (MariaDB, MySQL 5.6) are read as UTC; pass `--utc-offset +01:00` otherwise.
For the slow log, `--slow-time end` (default) treats `# Time:` as the statement's end; use `start` if your server
writes the start time.

## Develop

```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
cargo run --release -p sql-rewrite --example fp_bench   # fingerprint throughput
MREPLAY_DOCKER_TESTS=1 cargo test -p mreplay --test docker -- --nocapture   # M1 and M2 end to end, needs Docker
```

The migration corpus (needs Docker; each case resets the shadows, migrates b and replays `corpus/traffic.log`):

```sh
corpus/run.sh setup                   # production container from corpus/seed.sql, snapshot, shadows with a pristine copy
corpus/run.sh                         # every case in corpus/bad (must exit 1) and corpus/good (must exit 0)
corpus/run.sh bad/drop_column         # one case
corpus/run.sh down
```
