# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Replace unmaintained dependencies flagged by RustSec (2026-12-14)

`cargo audit` now reports no vulnerabilities or unmaintained crates.

#### Changed

- **`dotenv` → `dotenvy`**, pinned to git rev `cf125dd` of
  <https://github.com/allan2/dotenvy>. Two behavior changes when dora loads a
  `.env` file at startup:
  - only `./.env` in the working directory is read. `dotenv` also searched
    parent directories, which could pick up an unrelated `.env`.
  - `$VAR` / `${VAR}` substitution is no longer applied to values; `$` is
    literal. Variables already set in the environment still take precedence.
- **`serde_yaml` 0.8 / `yaml-rust` → `saphyr`.** YAML configs are now parsed by
  the new `config::yaml` module, a serde bridge over saphyr that keeps the
  `serde_yaml` 0.8 data model: externally tagged enums as `{variant: value}`
  (e.g. `match:` reservation rules), 0.8's scalar resolution (lowercase-only
  `true`/`false`/`null`, `0x`/`0o`/`0b` integers, leading-zero numbers like
  `007` stay strings), and string fields accepting any scalar. Every sample and
  test config in the repo parses to the same values as before. Stricter, and
  potentially **breaking** for malformed configs:
  - a mapping with a **duplicate key is now an error** (previously the last
    value silently won for map-typed fields such as `networks`).
  - YAML alias expansion is capped at 100,000 nodes, so "billion laughs"
    documents are rejected instead of exhausting memory.
  - error messages keep the `path.to.field: ... at line L column C` form; some
    wording and column positions differ slightly.
- **`chrono` / `chrono-tz` → `jiff`.** `dora_core` now re-exports `jiff` instead
  of `chrono` and `chrono_tz`, and `MsgContext::time()` returns a
  `jiff::Timestamp` instead of `chrono::DateTime<Utc>` (**breaking** for plugin
  code using either). Log timestamps and the `/v1/leases` `expires_at_utc`
  field are formatted exactly as before. sqlx's unused `chrono` feature was
  dropped; the lease database schema and `.sqlx` query cache are unchanged
  (times were already stored as integer epoch seconds).

#### Fixed - Nix package

- `package.nix` vendors crates with `cargoHash` (fetchCargoVendor) instead of
  `cargoLock.lockFile`: the lockfile now holds two `dotenvy-0.15.7` crates
  (git for dora, crates.io for sqlx-macros), which collide under
  importCargoLock. **`cargoHash` must be updated whenever `Cargo.lock` changes.**
- Added `aws-lc` to `buildInputs`. nixpkgs builds `aws-lc-sys` against the
  system AWS-LC, so `nix build` was already failing without it.

## [0.3.0-unofficial]

### ICMP socket fallback log level (2026-06-16)

#### Changed

- When the unprivileged `SOCK_DGRAM` ICMP socket is unavailable (e.g.
  `net.ipv4.ping_group_range` does not permit it, as in a fresh network
  namespace), `icmp-ping` falls back to a `SOCK_RAW` socket. The IPv4 path logged
  this recoverable fallback at `error!` while the identical IPv6 path used
  `warn!`; aligned IPv4 to `warn!` so the message no longer reads as a failure.
  Behavior is unchanged - RAW is still used whenever DGRAM is denied.

### SQLite write-contention hardening (2026-06-16)

Reworked the `ip-manager` SQLite storage layer to remove the long-standing
single-writer contention that the `reserve_first` retry loop papers over
(originally commented as the connection being *"unreliable under high
contention"*).

#### Changed - `SqliteDb` connection pools

- **Split the single `SqlitePool` into two pools.** All writes now go through a
  dedicated **write pool capped at one connection**, and all reads go through a
  separate multi-connection **read pool**. SQLite allows only one writer at a
  time; serializing writers in-process means a deferred transaction can never
  race another writer while upgrading its read lock to a write lock - the exact
  situation that produced sporadic `SQLITE_BUSY` errors under concurrent
  DISCOVER/REQUEST load. Each `Storage` method is routed to the appropriate pool.
- **Enabled WAL explicitly.** sqlx 0.9 sets *no* journal mode by default, so
  file-backed databases now opt into `journal_mode=WAL`, which lets the read pool
  run concurrently with the single writer. `busy_timeout` is also set explicitly
  (it already defaults to 5s) to document intent.
- **In-memory databases share one pool.** Each connection to `:memory:` is a
  separate database, so for in-memory URIs the read and write handles are clones
  of a single one-connection pool (kept alive via `min_connections(1)`). This is
  the path used by the test suites.

#### Rationale - why not `BEGIN IMMEDIATE`

The classic fix for SQLite's read-then-write lock-upgrade race is `BEGIN
IMMEDIATE`. sqlx 0.9 has no drop-safe way to issue it: a manual `BEGIN IMMEDIATE`
on a pooled connection leaks an open transaction if the future is cancelled
mid-write, which on a one-connection write pool would wedge every subsequent
write. The single-writer pool delivers the same guarantee (no competing writer
for the duration of the transaction) without that hazard.

#### Notes

- The `reserve_first` retry loop is intentionally **left in place** for now. It is
  annotated with the stress-test objective and the criteria for removing it (no
  retry ever fires under sustained high concurrency) or narrowing it (retry only
  on transient `SQLITE_BUSY` / "database is locked", surface all other errors
  immediately). Validate under load before changing it.
- All `ip-manager`, `leases`, and `external-api` library tests pass, and
  `clippy` is clean. The file-backed two-pool path (writer writes, reader sees the
  row, WAL sidecar created) was verified separately.

### Dependency modernization (2026-06-16)

Brought the whole workspace's dependencies up to date. Every available upgrade
was applied except two that are intentionally held back (see *Held back* below).
The workspace builds with zero warnings, `clippy --all-targets` is clean, and all
library/unit tests pass (live and `SQLX_OFFLINE=true`).

#### Changed - global allocator

- Replaced the abandoned **`jemallocator`** with **`mimalloc` 0.1.52** as the
  `#[global_allocator]`. mimalloc builds on musl, so the allocator is no longer
  gated behind `cfg(not(target_env = "musl"))` and now applies to every target.

#### Changed - major (breaking) dependency upgrades

- **sqlx 0.5 -> 0.9.** Features split into `runtime-tokio` + `tls-rustls`; the
  `offline` feature is gone (offline metadata now lives in `.sqlx/`). Updated
  transaction executors to `&mut *tx` and `ConnectOptions::log_statements` to the
  builder form.
- **hickory-proto / hickory-resolver 0.25 -> 0.26**, and added the new
  **`hickory-net` 0.26** crate (the DNS client networking - `runtime`, `udp`,
  `xfer` - moved out of `hickory-proto`). Reworked the DDNS update client for the
  new `Message`/`Record`/`Metadata`/`UpdateMessage` API, ported DHCID canonical
  name encoding to `NameEncoding::UncompressedLowercase`, and rewrote DNS service
  discovery for the new resolver-builder/`Lookup` API.
- **dhcproto 0.14 -> 0.15.**
- **jsonschema 0.16 -> 0.46.** Validation now uses `options().build()` +
  `iter_errors` (the old `compile`/`validate` were removed).
- **axum 0.7 -> 0.8**, **tower-http 0.6 -> 0.7** (`TimeoutLayer::with_status_code`),
  **reqwest 0.12 -> 0.13** (`rustls-tls` feature renamed to `rustls`).
- **rand 0.8 -> 0.10.** `thread_rng()` -> `rng()`, `gen()` -> `random()` (now on the
  `RngExt` trait), `RngCore` -> `Rng` for `fill_bytes`.
- **syn 1 -> 2** in the `register_derive` proc-macro (path-accessor and
  `parse_terminated` signature changes; removed the now-sealed manual `Spanned`
  impls).
- **thiserror 1 -> 2**, **chrono-tz 0.6 -> 0.10**, **phf 0.11 -> 0.13**,
  **pnet 0.34 -> 0.35**, **prometheus 0.13 -> 0.14**, **dashmap 5 -> 6**,
  **governor 0.5 -> 0.10**, **moka 0.10 -> 0.12**, **ring 0.16 -> 0.17**,
  **criterion 0.4 -> 0.8**, **derive_builder 0.12 -> 0.20** - upgraded with no (or
  trivial) source changes.
- Applied all remaining **compatible** upgrades (tokio, clap, bytes, tracing,
  ipnet, base64, etc.) via `cargo upgrade`.
- Bumped the pinned toolchain in `rust-toolchain.toml` from **1.91 -> 1.96**. This
  is required: sqlx 0.9 declares an MSRV of 1.94.

#### Added

- `hickory-net` dependency for the DDNS update client.
- A direct `tracing` dependency for the `ddns`, `leases`, `message-type`, and
  `static-addr` crates. Newer `tracing-attributes` makes `#[instrument]` emit an
  absolute `::tracing::` path, which the `dora_core::tracing` re-export no longer
  satisfies.
- Unit tests for the migrated `jsonschema` validation path in `dora-cfg` (which
  previously had no tests).
- `.sqlx/` directory holding the regenerated sqlx offline query metadata
  (`cargo sqlx prepare --workspace`). Commit this to keep offline/CI builds working.

#### Removed

- `jemallocator` dependency (replaced by mimalloc).
- `libs/ip-manager/sqlx-data.json` - the sqlx <=0.6 offline format, superseded by
  the `.sqlx/` directory.

#### Held back (intentionally not upgraded)

- **serde_yaml** stays at **0.8.** It is deprecated in every published version,
  and 0.9 changes the representation of externally-tagged enums to YAML
  `!Variant` tags - which would silently break every existing dora config file
  (e.g. `match:` reservation rules). Pinned with an explanatory comment until a
  maintained YAML crate with a compatible format is adopted.
- **socket2** stays at **0.5.** `unix-udp-sock` 0.8 (the latest release) still
  requires socket2 0.5. This is the pre-existing `TODO` in the workspace manifest.
