# Changelog

All notable changes to this crate. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.0.0/); the
version is one number for the whole project, and while it is below 1.0 the minor number is the breaking one.
`ROADMAP.md` has the longer account of each item.

## 0.23.14 - 2026-12-29 (allocated by pm-assist; docs and CI, not breaking)

- CI: the `test-targets` legs also run the e2e suite, against a host build of the commy server.
- Docs: `PLATFORMS.md` and the `plat-trap-gaps` row in `ROADMAP.md` now record x86_64 musl, aarch64 musl and i686 Linux as tested by the lib, integration, doc and e2e tests.

## 0.23.13 - 2026-12-28 (allocated by pm-assist; docs, tests and CI, not breaking)

- Docs and tests: the README now says a write reaches other members only after `flush_shared`, that a read or write past the end of a service returns `InvalidOffset`, that a member with only `service:read` can read but its flush is refused, and that a `Session` is `Clone + Send + Sync`; each is backed by a new test (`bounds_are_enforced_and_a_write_is_seen_by_others_only_after_the_flush`, `a_read_only_member_reads_but_its_flush_is_refused`, `a_session_is_clone_send_and_sync`). `docs/README-CLAIMS.md` maps each of 47 README sentences to its proof.
- CI: a `test-targets` job builds and tests on x86_64 and aarch64 musl and on 32-bit i686 Linux. There is no i686 Windows leg: `aws-lc-sys` does not build there.
- Dependencies: `Cargo.lock` takes tokio 1.55.1.

## [0.23.12] - 2026-12-27 (allocated by pm-assist; docs and tests, not breaking)

- Docs: the README says how a second member joins an existing service (`Session::get_service(name)`, then its `id`), names `Session::revoke`, and says the member who stays gets the `RotationCommit` from `poll_shared_events`. Compile-checked doctests cover the join line and the grant, revoke and rotation-commit calls. Also stated: the creator may open its service for local mapping, and a member that opens a service later sees earlier flushed bytes at once (new e2e test).
- Tests: a new end-to-end test, `a_removed_member_cannot_use_the_service_afterwards`, covers what a removed member's own later calls return after the member who stays has switched (its read, write and flush find the service gone; `open_remote` is refused with `PermissionDenied`).
- Docs: `ROADMAP.md` rows `mtls-credential` and `drop-chrono` now say which release shipped them (0.22.0, 0.20.0) instead of "on branch".
- Docs: the `plat-trap-gaps` row in `ROADMAP.md` now lists only the open items, with the tested set taken from the dirty-ranges README and its CI run 51471498301 (one job cancelled). The README also names the commy versions CI builds (0.35.0) and the e2e ran against (0.35.5).

## [0.23.11] - 2026-12-26 (allocated by pm-assist; docs and tests, not breaking)

- Docs: the README says that removing a member's access moves the members who stay to a new file and removes the old one on a best-effort basis (a member that had already mapped the old file keeps what it had read), and that a member who stays receives a `RotationCommit` and switches with `Session::complete_rotation`. `API.md` now lists `read_audit`.
- Tests: `docs/README-CLAIMS.md` lists each README claim with the test or reading behind it; new tests pin that `API.md` lists every public `Session` method and that the README install line names this crate's major and minor version; an end-to-end test covers removing a member.

## [0.23.10] - 2026-12-25 (allocated by pm-assist; tests and docs, not breaking)

- Docs: the README now says that your own writes are never sent back to you, so a lone writer's `poll_shared_updates` returns `false`; the new test `your_own_write_is_not_applied_back_to_you` pins it.
- Dependencies: `Cargo.lock` refreshed to the newest compatible versions (64 packages, among them tokio 1.55, rustls 0.23.49, uuid 1.30). rustls 0.23.49 deprecates `ClientConfig::builder()` and the server-side equivalents, so the TLS configs name their crypto provider (the process default if one is installed, otherwise the `aws-lc-rs` one this crate already enabled); behaviour is unchanged.
- Fixed: a refused `authenticate` whose server reason only repeated "Authentication failed" showed the words twice ("Authentication failed: Authentication failed"); it now says which tenant and which kind of credential the server refused. A reason the server does give is passed on unchanged. A heartbeat test now fails if the client does not end its wait on its own reply. `connect` and the heartbeat wait are covered by tests that fail when either does nothing.

## [0.23.9] - 2026-12-24 (allocated by pm-assist; tests and docs, not breaking)

- Tests and docs only: fake-peer tests for the `local_map` bounds and offers, the rotation wait deadlines, the reconnect and abandoned-id bounds and more `Session` arguments; every scripted-peer receive in the client tests now fails after 3 s instead of stalling a mutated run. `docs/MUTATION.md` records the reruns.
- README: the Share bytes block says which branch a new service takes and that `set_local_mapping(true)` switches it; the self-signed-certificate note says where the PEM goes and what it is; sizes and return types stated. Checked with two README trials against the registry commy 0.35.5 server (remote mirror and local mapping) and two fresh readers.
- Internal: the system-root handling of the TLS client config is a private function that takes the platform's load result, so its partial-load and no-roots cases are tested; behaviour and the warning text are unchanged. Tests for `local_map` bounds, view, offer and fill-target guards and the text-frame decode.

## [0.23.8] - 2026-12-23 (allocated by pm-assist; tests and docs only, not breaking)

- Tests and docs only: fake-peer tests that `Session` passes each call through (tenant and grant calls, shared-service calls, rotation request), that the local-file confirm wait ignores other requests, and `shared_file` bounds and range-rebaseline cases; the mutation record names the seven timeouts of a scoped run.

## [0.23.7] - 2026-12-21 (allocated by pm-assist; tests and docs only, not breaking)

- Tests and docs only: fake-peer tests that frames and replies for other files, requests or rotations are ignored by `open_remote`, the local-file offer wait, the flush-ack wait, `request_rotation` and the rotation-end wait; README notes how to trust a self-signed server certificate. Checked live against the registry commy 0.35.5 server.

## 0.23.6 - 2026-12-20 (allocated by pm-assist; tests only, not breaking)

- Tests only: fake-peer tests that a reply naming another request is ignored by `create_service`, `create_tenant`, `authenticate` and `get_service` (closes mutation misses; `docs/MUTATION.md`).

## [0.23.5] - 2026-12-19 (allocated by pm-assist; docs and tests, not breaking)

- Docs only: `MIGRATION_GUIDE.md` now covers 0.17 to 0.23 (one section per breaking release). `docs/MUTATION.md`: the cargo-mutants record (543 mutants; 273 caught, 102 missed, 75 timeouts, 93 unviable), with two new unit tests for the misses `get_auth_context` and `is_push`. CI: the e2e jobs build commy 0.35.0 (was 0.34.0); 17/17 e2e green locally against it.

## [0.23.3] - 2026-12-17

- Docs only: a private file was removed from the repository.

## [0.23.4] - 2026-12-17

- Dependency: `dirty-ranges` `=0.1.2` to `=0.1.41` (additive upstream; suite 322/322). CI: the e2e jobs build commy 0.34.0 (was 0.29.0); 17/17 e2e green locally against it.

## [0.23.2] - 2026-12-17

- CI: the `deny` job runs cargo-deny from the checksummed release binary of CodeRipper's composite action (no Docker Hub pull).

## [0.23.1] - 2026-11-28

### Changed

- tests only: `tests/e2e.rs` (+11 lines), the audit-isolation e2e check; no API or behaviour change. Allocated by pm-assist.

## [0.23.0] - 2026-11-27 - Breaking

**Breaking (allocated by pm-assist):** `ClientMessage` and `ServerMessage` are public enums without `#[non_exhaustive]` and gain `ReadAudit` / `AuditEvents` variants, so a downstream exhaustive `match` on either stops compiling: add an arm or a wildcard.

### Added

- `Session::read_audit(after, limit)` (commy-wire `ReadAudit` / `AuditEvents`, server commy 0.28+): one page of the tenant's audit events, oldest first, needs `tenant:admin`. Every entry is recomputed with `commy_wire::verify_audit_entry` for the session's tenant; an entry that does not match, names an unknown hash formula, or has no hash fails the whole page (`CommyError::InvalidMessage`), never skipped. New `AuditPage { entries, head, more }`; `limit` 0 is refused before sending.

## [0.22.1] - 2026-11-27

- mTLS end-to-end test against commy 0.29.0 (`tests/e2e.rs`, 16/16 per the lane), a CI job for it, and client and connection changes in `src/client.rs` and `src/connection.rs`. No public API item changed; not breaking.

## [0.22.0] - 2026-11-26 - Breaking

### Added

- Client-certificate login (commy-wire 0.6 `Credentials::Mtls`). `AuthCredentials::Mtls` (and `auth::mtls()`) names the TLS client certificate
  of the connection as the identity; `Client::with_tls_client_identity(cert_chain_pem, key_pem)` makes the connection present it
  (`Connection::new_with_tls`, `ClientIdentity`; the key is never shown by `Debug`). Authenticating with `Mtls` on a client that has no identity
  is refused before anything is sent (`InvalidRequest`). With no `with_tls_root_pem` the system roots are used, as before.

### Changed (Breaking)

- `AuthCredentials` gains the `Mtls` variant: an exhaustive `match` on it needs a new arm. `rustls-native-certs` 0.8 is now a direct dependency.

## [0.21.0] - 2026-11-20 - Breaking

### Changed (Breaking)

- `commy-wire` 0.5 -> 0.6. Its types are part of this crate's API (`ClientMessage::Authenticate` holds a `commy_wire::Authenticate`), so a
  consumer that names `commy_wire` must move to 0.6 too. 0.6 adds `Credentials::Mtls` (this crate has no mTLS credential yet; nothing here
  builds one) and refuses an `Authenticate` that names two methods or carries a field its method does not define; the SDK's own credentials
  each send one method with its own fields, so they are unaffected.

## [0.20.0] - 2026-11-19 - Breaking

### Changed (Breaking)

- `chrono` is replaced by `jiff` (RUSTSEC-2026-0543: `chrono` is unmaintained). **Migration:** `AuthContext::authenticated_at`,
  `VariableMetadata::created_at` and `ClientState::last_activity` are now `jiff::Timestamp` instead of `chrono::DateTime<chrono::Utc>`;
  build one with `jiff::Timestamp::now()` or `"2026-11-19T01:02:03Z".parse()`. The serde form is unchanged: an RFC 3339 UTC string.
  `cargo deny` no longer needs the `RUSTSEC-2026-0543` ignore, which is removed from `deny.toml`.
- `ServerMessage::Service` gains `size: Option<u64>` (the file size a create reply reports, commy-wire 0.5.1). A literal needs `size: None`.

### Fixed

- `commy-wire` is locked at 0.5.2. Its 0.5.1 vectors name legacy replies the SDK did not round-trip: a `Service` reply with `size`, a `Result` with
  no `request_id`, and a `Heartbeat` or `Disconnect` with no fields. `ServerMessage::Result::request_id` and the `client_id` of
  `ClientMessage::Heartbeat` / `Disconnect` now default to empty and are left out of the JSON when empty. `ReadAudit` / `AuditEvents` are listed as not carried.

## [0.19.2] - 2026-11-19

### Fixed

- The demo-server helper (`examples_support`) no longer writes placeholder text shaped like a PEM private key and certificate when none
  exist; it fails with the two paths it expects. Nothing that looks like a key is written any more.
- Test literals that looked like secrets are renamed, and two discarded return values are now explicit (`let _`). No behaviour change.

## [0.19.1] - 2026-11-18

### Fixed

- A push about a shared file (`RangesUpdated`, range frames, `Loss`, the rotation messages) that arrived while a call waited for its reply was
  discarded: a mirror or a rotation could miss an update with nothing reported (#60). The waiting call now keeps the push and
  `poll_shared_events` / `poll_shared_updates` deliver it first, in arrival order. A reply to another call is still dropped.

## [0.19.0] - 2026-11-17 - Breaking

### Fixed (Breaking)

- **Migration:** `ClientMessage` and `ServerMessage` are public and not `#[non_exhaustive]`, so the new `request_id` fields break code
  that builds or matches these variants. Add `request_id: None` where you construct `ClientMessage::{CreateTenant, DeleteTenant,
  CreateService, GetService, DeleteService, Heartbeat}` or `ServerMessage::{Service, TenantResult, Heartbeat}`, and `..` where you
  match them without `..`. Code that only calls `Client` and `Session` methods is unaffected.
- `delete_service`, `delete_tenant` and `heartbeat` (and, with `create_service`, `get_service` and `create_tenant`) now send a
  `request_id` and take the reply that echoes it (commy 0.27.14 and later echo it for `Result`, `Service`, `TenantResult`,
  `Heartbeat` and `Error`). A late reply to a call that timed out is no longer taken for the answer to the next call
  (ROADMAP `audit-3`). Against a server that does not echo, the name matching of 0.18.1 still applies, and a `Result` whose id
  is not one of this client's abandoned calls is accepted. The `ClientMessage` variants and the `ServerMessage::Service`,
  `TenantResult` and `Heartbeat` variants gained a `request_id: Option<String>` field.
- CI only: the e2e job builds commy 0.27.14 (`a5dce76e`; was 0.22.3).

## [0.18.1] - 2026-11-16

### Fixed

- `create_service`, `get_service` and `create_tenant` took the next reply that arrived as their own, so a late reply to an earlier
  call (one that timed out) was returned as the answer to the next one (ROADMAP `audit-3`). The server's replies to these calls carry
  no request id, so each now waits for the reply that names its service or tenant and discards the others. `delete_service`,
  `delete_tenant` and `heartbeat` are unchanged: their replies name nothing to match on.

## [0.18.0]

### Removed (Breaking)

- The `logging` feature, and the `tracing` and `tracing-subscriber` dependencies behind it: nothing in the crate used them.
- `CommyError::MemoryMappingError`: nothing constructed it.

## [0.17.1]

### Changed

- Docs only: the eight "hybrid" guides, which described the layer removed in 0.17.0 (and the removed named variables), are replaced
  by `README.md` (new; also `readme` in `Cargo.toml`, and its code blocks run as doctests), `ARCHITECTURE.md`, `API.md` and the
  rewritten `MIGRATION_GUIDE.md`. `QUICK_START.md` and `CRUD_API_REFERENCE.md` named the crate `commy_client` with a path
  dependency and used an undefined `auth_ctx`; they are folded into the README and `API.md`. `examples/README.md` lists the two
  examples that exist.

## [0.17.0]

### Breaking

- **The virtual-file layer is removed.** It never reached the server: `commy-wire` has no such messages, and the server answers
  them with an "unknown message type" error (commy's test `the_named_variable_messages_are_gone`). Nothing outside this crate
  used it (crates.io dependents: 0; no hit in 128 portfolio repos at `origin/main`). Share bytes with `Session::open_shared`,
  `shared_write`, `flush_shared` and `open_remote` instead. Removed:
  - modules `virtual_file` (`VirtualVariableFile`, `virtual_file::VariableMetadata`), `watcher` (`VariableFileWatcher`,
    `FileChangeEvent`) and `file_accessor` (`FileAccessor`, `LocalFileAccessor`, `RemoteFileAccessor`);
  - `Session::init_file_watcher`, `get_virtual_service_file`, `start_file_monitoring`, `wait_for_file_change`,
    `try_get_file_change`, `stop_file_monitoring`, and the `Client` internals behind them (`Client::initialize` no longer
    starts a watcher);
  - `ClientMessage::ReportVariableChanges` and `ServerMessage::VariableChangesAcknowledged`;
  - `CommyError::WatcherError`, `VariableNotFound`, `SimdError`;
  - `examples/hybrid_client.rs`, and the dependencies `notify`, `dirs` and `async-trait`.
- Each removed item is pinned by a `compile_fail` doctest in the crate docs, so the public surface cannot quietly grow back.

## [0.16.11]

### Changed

- Docs only: `README_HYBRID.md` and `HYBRID_IMPLEMENTATION_SUMMARY.md` no longer say the SDK was never run against a real server or that the server handler is missing; the unmeasured benchmark table is deleted.

## [0.16.10]

### Changed

- Test fix: `local_mode_with_the_write_trap_reports_trapped_writes` creates a 64 KiB service; with the default 8 KiB the trap has no whole page on macOS Apple Silicon (16 KiB pages) and `arm_trap` correctly returned `TooSmall`.
- CI only: the e2e suite also runs, as non-required `e2e-platforms` legs, on `ubuntu-24.04-arm`, `windows-latest`, `windows-11-arm`, `macos-latest` and `macos-15-intel`.

## [0.16.9]

### Changed

- `LICENSE` copyright holder and `Cargo.toml` `authors` are now Eric Evans (were "Commy Contributors"); the C FFI to-do is dropped from `HYBRID_IMPLEMENTATION_SUMMARY.md`. Docs and licence text only.

## [0.16.8]

### Changed

- Docs only: `ROADMAP.md` gains the rows a spec-to-roadmap audit found missing (stale hybrid docs, benchmark claims, NEON idea, C FFI, platform gaps) and its 0.15.0 section is marked built.

## [0.16.7]

### Removed

- The never-started background heartbeat task and its two private fields (`heartbeat_interval`, `heartbeat_task`). The server answers `Heartbeat` but evicts no idle session, and a background `recv()` would race request replies. `Client::heartbeat()` is unchanged.

## [0.16.6]

### Changed

- CI only: the `test` job also runs on `ubuntu-24.04-arm`, `windows-11-arm` and `macos-15-intel` (commy R2), so `PLATFORMS.md` can name those platforms TESTED from a green leg. The new legs are not required checks.
- CI only: the advisory CodeRipper `portfolio` job is repinned to `ee9c3950` (0.9.24).

## [0.16.5]

### Changed

- CI only: the e2e job builds commy 0.22.3 (`a79f20d9`; was 0.21.0), so the 14 e2e tests run against the current server.

## [0.16.4]

### Changed

- CI only: the advisory CodeRipper `portfolio` job is pinned to coderipper `d14a22b6` (0.9.14; was `30e012b7`).

## [0.16.3]

### Changed

- CodeRipper only: `.coderipper.toml` declares the six kept `reachability` items (`has_permission`, `is_admin`, `with_port`, `VERSION`, `into_inner`, `with_persistent`) as public API, each with its reason. No code change.

## [0.16.2]

### Changed

- CI only: the advisory CodeRipper `portfolio` job is pinned to coderipper `30e012b7` (was `a48fc6cc`).

## [0.16.1]

### Changed

- CI only: the advisory CodeRipper `portfolio` job is pinned to coderipper `a48fc6cc` (was `789b0122`).

## [0.16.0]

### Removed

- **Breaking** (items CodeRipper's `reachability` rule found with no caller; see the `cr-reachability` row in `ROADMAP.md`):
  `auth::validate_token_format`, `Connection::set_state`, `Connection::is_connected`, `watcher::create_temp_service_file`,
  `message::ServiceMetadata`, `message::Permission`, `LocalFileAccessor::as_slice`, `RemoteFileAccessor::update_buffer` and
  `RemoteFileAccessor::get_buffer`.

## [0.15.3]

### Added

- `LICENSE` (MIT, as declared in `Cargo.toml`) and this changelog.
- `SPDX-License-Identifier: MIT` header on every Rust source file.

### Changed

- `#[allow(dead_code)]` on the three heartbeat items now says why (`reason = ...`).

## [0.15.2]

### Changed

- CI: the e2e job builds commy 0.21.0 (`2f69f802`); an advisory CodeRipper `portfolio` job was added (not a required check).

## [0.15.1]

One release with 0.15.0, which was never published.

### Changed

- **Breaking:** `Client::authenticate` returns a `Session`. Services, tenant administration, grants, shared files, resizes
  and virtual files are methods on it, with the tenant implicit; calling one without authenticating does not compile.
  `Client::initialize` returns a `Session`. See `MIGRATION_GUIDE.md` for the 0.14 to 0.15.1 table.

## [0.15.0] (not published)

### Removed

- **Breaking:** `Client::read_variable`, `write_variable`, `subscribe`, `unsubscribe` and the `ReadVariable`,
  `WriteVariable`, `AllocateVariable`, `DeallocateVariable`, `Subscribe`, `Unsubscribe` client messages and
  `VariableData`, `VariableChanged` server messages. The commy server removed named variables (its Plan C6) and answers
  them with an unknown-message-type error.

## [0.14.2]

### Changed

- Docs only: the 0.15 design in `ROADMAP.md`.

## [0.14.1]

### Fixed

- `create_tenant`, `delete_tenant`, `read_variable`, `write_variable`, `subscribe` and `unsubscribe` refuse with
  `PermissionDenied`, before sending, when no tenant is authenticated (`heartbeat` is exempt, as on the server).

## [0.14.0]

### Removed

- **Breaking:** `SharedFile::generation` / `set_generation`; `complete_rotation` treats a commit whose `new_file_id` is the
  already-mapped file as a duplicate (commy-wire 0.5.0).

## [0.13.1]

### Changed

- CI hygiene: `.github/CODEOWNERS`, and `--locked` on every cargo call in CI.

## [0.13.0]

### Changed

- **Breaking:** an `AuthenticationResult` without a `request_id` is refused, so `authenticate` times out against servers
  older than commy 0.15.0 (commy-wire 0.4.0).

## [0.12.0]

### Changed

- **Breaking:** `ClientMessage::Authenticate` and `ServerMessage::AuthenticationResult` are the `commy-wire` 0.4.0 types
  (request id, protocol version, `method` plus credential fields).

## Earlier

0.11.x and before (shared-memory byte sharing S1-S8, rotation, grants, the e2e job, conformance vectors, platform
status) are recorded in the `S1-S8` and `audit-*` rows of `ROADMAP.md`.
