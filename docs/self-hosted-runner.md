# Running Migration Replay in CI

Migration Replay needs a full copy of production and a window of its real traffic. Both are production data, so the
job runs on a **self-hosted runner inside your network**, never on a shared or GitHub-hosted runner. This guide sets
one up.

## What the job does

On a pull request that changes a migration:

1. `mreplay all` puts shadows A and B back to the latest snapshot (or creates them the first time).
2. It runs the pull request's migration on B and records what it ran, how long each statement took and which
   `ALTER` algorithm MySQL needed (`INSTANT`, `INPLACE` or a table `COPY`).
3. It replays the traffic on A and B, compares every answer, the latency per statement and the `EXPLAIN` plans.
4. With `locks: true`, it also runs the migration on a third shadow while the traffic plays, and records who waited
   for locks.
5. The job uploads the redacted HTML report, posts the Markdown summary on the pull request and fails the check on
   blocking findings.

## The runner machine

| Need | Why |
|---|---|
| Linux, Docker | shadows are MySQL containers |
| Disk: 3× the database (4× with `locks`) on fast SSD | the restored copy, a pristine copy for quick resets, and each shadow |
| RAM: the shadows' buffer pools plus 2 GB | set `[shadows] memory` to cap each one |
| Network: production (for the nightly snapshot) or a replica | `mreplay snapshot` reads with `mysqldump` |
| No inbound access from the internet | the shadows listen on 127.0.0.1 only, but the data is still production data |

Install Docker and `mreplay` (`cargo install --locked --git https://github.com/seonudoiba/migration-replay mreplay`),
then register the machine as a runner with a label the workflow targets, for example `mreplay`:

* GitHub: *Settings → Actions → Runners → New self-hosted runner*, and add the label `mreplay`.
* GitLab: register a runner with the tag `mreplay` and the `shell` executor.

The runner's user must be able to run `docker`.

## Fresh data every night

A scheduled job takes a snapshot and a traffic window at a representative time, so pull requests are checked
against yesterday's data. See [`examples/github/nightly-snapshot.yml`](../examples/github/nightly-snapshot.yml).

* **Traffic**: an hour of the general log (`SET GLOBAL general_log = ON` for the hour, then copy the file), the slow
  log with `long_query_time = 0`, or a Tenant Guard capture. Capture at a busy hour: the lock analysis is only as
  good as the load it replays.
* **Snapshot**: `mreplay snapshot --dsn mysql://user@host/db -o snap/`. The account needs `SELECT`, `SHOW VIEW`,
  `TRIGGER`, `EVENT`, and `RELOAD` plus `REPLICATION CLIENT` for a consistent position (or use `--no-position` and
  the replay cuts by time). Take it from a replica if the dump would load the primary.
* After a new snapshot, remove the old shadows (`mreplay shadow down`); the next run creates them from the new one.

## The pull-request job

Copy [`examples/github/migration-replay.yml`](../examples/github/migration-replay.yml) into `.github/workflows/`
and adjust the paths. The action's inputs:

| Input | Default | |
|---|---|---|
| `traffic` | (required) | the `.mrt` file |
| `snapshot` | | used when the runner has no shadows yet |
| `config` | `mreplay.toml` | the migration command, expectations and thresholds |
| `sql-files` | | migration SQL files, one per line, instead of `[migration]` |
| `locks` | `false` | also run the lock analysis on a third shadow |
| `state` | `$RUNNER_TEMP/mreplay-state` | put it on a persistent disk so shadows are reset, not rebuilt |
| `comment` | `true` | post the summary on the pull request |
| `fail-on-inconclusive` | `true` | fail when too few statements could be replayed |

For GitLab, include [`ci/gitlab/mreplay.gitlab-ci.yml`](../ci/gitlab/mreplay.gitlab-ci.yml) and extend `.mreplay`;
the JUnit report shows each finding as a test.

Run one job at a time per runner (`concurrency: mreplay` on GitHub, `resource_group` on GitLab): the shadows are
shared.

## The migration command

The `[migration]` section runs your framework's migration against shadow B, so the check covers what the framework
really generates:

```toml
[migration]
command = "php artisan migrate --force"   # or "bin/rails db:migrate", "alembic upgrade head", "flyway migrate"
workdir = "."
env = { DB_HOST = "{{shadow.host}}", DB_PORT = "{{shadow.port}}", DB_DATABASE = "{{shadow.db}}",
        DB_USERNAME = "{{shadow.user}}", DB_PASSWORD = "{{shadow.password}}" }
timeout = "2h"
```

The runner needs the application's language runtime for that command.

## What leaves the runner

Only the redacted reports: values are replaced by their kind and length, and statements are shown as fingerprints.
The traffic file, the shadows, the divergence log (`divergences.jsonl`) and the raw plans (`plans/`) stay on the
runner; the action does not upload them. Set `[report] redact_samples = false` only if the reports stay inside your
network.

## Thresholds

| Setting | Default | Fails the check when |
|---|---|---|
| `[ddl] block_writes_s` | 10 | a migration statement blocks writes (table copy or shared lock) this long or longer |
| `[locks] mdl_wait_block_s` | 5 | a replayed session waited this long for a lock during the migration |
| `[perf] p95_ratio_block` | 5 | a statement's p95 grew this much and it takes over 1 % (`block_share`) of the time |
| `[perf] full_scan_block_rows` | 100000 | a statement newly scans a table this large in full |

Below these, the findings are warnings. A finding you accept goes in `[[expect]]`, for example
`kind = "fingerprint"` with `classes = ["ddl_blocks_writes"]` for a copy you have scheduled for a quiet hour.
