# localreel-host-manage

DB-free host management for LocalReel plugins: package staging/install/enable/
disable/restart/uninstall, publisher trust, the host grant ledger
(`<data_dir>/user/grants.json` + `grants.meta.json`), capability inspection, the
one-time read-only legacy `plugin_grants` import, and the unified
`kernel -> media -> plugin` migration plan.

It never opens `localreel.db` for management commands (`import-legacy-grants`
opens it read-only; `migrate` explicitly creates/migrates it), never needs an
account or HTTP server, and never listens on a socket. `enable`/`disable`/
`restart`/`uninstall` run an in-process DB-free `PluginHost` when live
supervision is needed.

## Commands

Global: `--data-dir <dir>` (required except `contracts`/`harness`), `--config`,
`--install-root`, `--profile legacy|candidate|alt` (harness only; default
`legacy`).

```
list | status <id> | inspect <path> [--publisher --signature]
stage <path> [--publisher --signature --sha256]
install <id> <version> [--publisher-key id=hex]...
enable <id> [--live] | disable <id> [--live] | restart <id> | uninstall <id>
grant <plugin> <version> <capability> [--scope|--scope-file] [--expires-at] [--granted-by]
revoke <plugin> <capability>
grant-service <subject> <capability> <provider>
revoke-service <subject> <capability> <provider>
check-access <subject> <capability> <provider> [--active-provider id:cap,...]
grants [plugin] | capabilities <id>
import-legacy-grants [--db] | migrate [--db] | contracts | harness
```

All commands print JSON on stdout (`{"ok":...,"command":...,"profile":...,"result":...}`);
errors print `{"ok":false,"error":{"code":...,"message":...}}` on stderr and exit 1.

## Safety and fixed behaviour (18ar)

* **Path safety (F1).** Plugin ids and versions used as file names must be
  single `safe_artifact_segment`s: ASCII letters/digits plus `. _ + -`, starting
  alphanumeric, no `..`, no trailing `.`, no reserved Windows device names, no
  separators or drive prefixes. `Manifest::validate` enforces this for every
  `inspect`/`pack`; `stage` re-checks both segments before creating directories;
  `install` re-checks the request, the staged sidecar `id`/`version` and the
  staged package manifest, and rejects mismatches. Unsafe versions are rejected,
  not remapped; safe semver versions such as `0.1.0+build.7` keep their original
  name (`packages/<id>/<version>.lrplug`). `uninstall` rejects unsafe ids and
  only deletes under `<install_root>/packages/<id>` and `<install_root>/<id>`;
  external packages are kept.
* **Stage signatures (F8).** `--publisher` and `--signature` go together or not
  at all. Both omitted → the package is staged as unsigned
  (`signature_verified=false`); `install` rejects unsigned packages with
  `unsigned_package`. One side only, unknown/revoked/expired publisher or bad
  signature → error and nothing is written.
* **Install without config.** Fixed: unsigned → `unsigned_package`; signed
  without config and without `--publisher-key` → `config_unavailable` (nothing
  written); with `--publisher-key id=hex` the signature is verified against that
  key first, then a minimal `[data]` + `[[publishers]]` config is created with
  `create_new` (existing configs are never overwritten) and the install
  proceeds. The trust gate is re-verified at install time.
* **Install liveliness (F4).** `restarted` is true only when a live replacement
  published a new generation that reached `Running`; `state`/`error` report the
  observed outcome. A committed replace of a failing package is
  `restarted=false`, `restart_required=true`.
* **Uninstall/revoke.** Uninstall preserves user data and the grant ledger.
  Revocations are durable tombstones: reinstalling or rolling back never
  revives them; only an explicit re-grant of the *same original version* clears
  that version's tombstone. The ledger rejects granting a different original
  version that maps to the same T17 token (e.g. `0.1.0_build` after
  `0.1.0+build` was revoked), and `active()`/`is_active()` require the exact
  original version (F2).
* **Missing package (F5).** `list`/`status`/`uninstall` can still resolve the
  configured id from the install layout (`packages/<id>/<version>.lrplug` or
  `<id>/<version>/...`) when the package file is missing or unreadable, instead
  of falling back to a file-stem id.
* **Migration status (F6).** `migrate::status(path)` reads `sys_migrations`
  through a read-only connection; a missing database is reported as
  `database_unavailable` and never created.

## Concurrent ledger access

`HostGrantLedger` serializes access with an in-process mutex and an exclusive
file lock on `grants.json.lock`. Writers acquire the lock before reading the
current state, including on first use. A journal protects updates to both
ledger files. Use the ledger API for external tools so that all writers follow
the same locking and recovery protocol.

## Profiles and harness

`--profile legacy|candidate|alt` is an explicit harness assembly switch only
(default `legacy`); it never writes production config/server state and does not
hot-switch a running host. `harness` is an **in-process, synchronous** proof:
single-active provider is enforced by the harness control flow (stop → assert →
start) and is *not* a concurrency-safety proof; concurrent workers/supervision
are covered by the existing jobs/runtime tests. `db_opens=1` counts the
`switching` scenario's single `Database` handle; the `ledger` scenario also
opens the legacy DB read-only for its import check.

## Tests

`cargo test -p localreel-host-manage` (lib + `j14_18a`, `cli_smoke`,
`security_paths`) and `cargo test -p localreel-plugin --lib --test host_ledger`.
Use an isolated `--target-dir` for these tests.
