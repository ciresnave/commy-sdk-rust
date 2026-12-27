# README claims and what proves them

Taken by hand (no agent) from `README.md` at origin/lane/mutation-misses-5 c2ee3e9 (99 lines). 32 claim sentences:
23 tested by name, 7 read by hand, 1 partly tested, 1 untested. (The first counts sent to the PM, 29 and then 32 with 16 or 19 tested,
are replaced by this list.)

## Tested by name (23)
1. Local-map clients share the file; elsewhere a private mirror -> e2e `local_mode_shares_one_mapping_between_clients_and_with_remote_ones`
2. Remote mirror stays in sync through range messages -> e2e `remote_mode_two_clients_exchange_ranges`
3. `authenticate` returns a `Session` -> e2e `connect_authenticate_and_disconnect`
4. Login-bound methods need a `Session` -> `compile_fail,E0624` doctest in `src/lib.rs`
5. The first example compiles -> README `include_str` doctest (compile only, `no_run`)
6. A self-signed server is refused until its root is trusted -> `connection.rs` `self_signed_server_is_trusted_only_with_its_root`
7. Same, end to end -> e2e `client_without_the_root_certificate_is_refused`
8. `create_service` takes the size in bytes -> `create_service_sends_the_requested_size`
9. `create_service` returns the id -> e2e `service_lifecycle_and_heartbeat`
10. A new service is closed to local mapping -> e2e `local_rig` asserts `open_shared == None`
11. After `set_local_mapping(true)`, `open_shared` returns `Some(file_id)` (both clients get the same id; the `u32` type is compiled by the doctest) -> e2e `local_mode_shares_one_mapping_between_clients_and_with_remote_ones` (`.expect("local mapping")`, `assert_eq!(fa, fb)`)
12. A write sends nothing until flushed -> `a_write_sends_nothing_until_it_is_flushed`
13. Flush sends the changed ranges -> `flush_sends_ranges_only_and_adopts_the_ack_seq`
14. A remote mirror applies other members' bytes -> `inbound_frame_updates_the_mirror_without_echoing`
15. A locally mapped file only re-baselines -> `ranges_updated_during_poll_is_rebaselined_and_not_flushed`
16. `poll_shared_updates` is `false` on timeout (`true` when applied) -> `poll_with_nothing_pending_returns_false`; e2e remote test for `true`
17. Own writes are not applied back (client half) -> `your_own_write_is_not_applied_back_to_you`, `a_locally_mapped_writer_is_not_told_about_its_own_write`
18. `shared_read` returns a `Vec<u8>` -> README doctest + e2e `remote_mode_two_clients_exchange_ranges`
19. The golden vectors run in `tests/wire_vectors.rs` -> `every_valid_wire_control_message_round_trips_through_the_sdk_types`, `invalid_wire_control_messages_are_refused_by_the_sdk_too`, `the_documented_tolerances_are_real_invalid_vectors`, `the_documented_gaps_are_real_wire_message_types`, `every_wire_error_code_spelling_is_read`

20. `API.md` lists every `Session` method -> `tests/readme_claims.rs` `api_md_lists_every_public_session_method` and `the_api_md_check_goes_red_when_a_row_is_removed` (first run: 8 names reported, 1 real: `read_audit` was missing)

21. "`MIGRATION_GUIDE.md` has one section per breaking release, 0.14 and later" -> `every_breaking_release_in_the_changelog_has_a_migration_section` (0.19 to 0.23, from the changelog's Breaking marks) and `the_migration_guide_has_a_section_for_every_minor_from_0_15_to_0_23` (the earlier releases, which the changelog does not mark; known-bad inside: renaming the 0.16 heading reports 16 only)
22. "Status: pre-1.0, any minor version may break" -> `the_pre_1_0_status_matches_the_crate_version` (fails when Cargo.toml says 1.0.0: run, `README says pre-1.0 but Cargo.toml has version 1.0.0`)
23. Line 3, a server that coordinates byte ranges of shared files; WSS; a service is a fixed-size file; local clients map it, remote ones mirror it through range messages -> e2e `remote_mode_two_clients_exchange_ranges`, `local_mode_shares_one_mapping_between_clients_and_with_remote_ones`, `service_lifecycle_and_heartbeat` (18 passed against commy 0.35.5 at b3d3578)

## Read by hand, no test (7)
`PLATFORMS.md`, `ARCHITECTURE.md`, `ROADMAP.md` exist; `with_tls_root_pem` takes `impl Into<Vec<u8>>` (a `String` or bytes, not a path);
the MSRV is `rust-version` in `Cargo.toml`; "CI does this on six platforms" (workflow: one ubuntu e2e job plus five e2e-platform legs);
LICENSE is MIT, Eric Evans; the install line `0.23` (also pinned by `tests/readme_claims.rs`, which fails when the README says `0.22`); the e2e feature and `COMMY_BIN`
(`Cargo.toml` `required-features`, `tests/e2e.rs`).

## Partly tested (1)
- "Needs `service:admin`": the SDK passing a refusal on is tested (`set_local_mapping_surfaces_a_refusal`); the server's rule is the server's to test.

## Untested (1)
- Line 3, what the Commy server does is mapped to the e2e run against commy 0.35.5 below (23), but the sentence describes the server, so only what the SDK sees of it is shown.

Also unpinned: that the server never sends a writer its own write (the SDK tests fake the server).

## Red-first plan for `tests/readme_claims.rs` (run: the install test failed by name with README "0.22"; the API.md and MIGRATION_GUIDE checks carry their known-bad inside the suite)
- `api_md_lists_every_public_session_method` breaks when a public `Session` method has no `` `name( `` entry in `API.md`: known-bad = delete the `set_local_mapping` row from `API.md` (expect: fails naming `set_local_mapping`); positive control inside the test: the scan must find `create_service`, `poll_shared_updates`, `set_local_mapping`.
- `the_install_line_names_this_crates_major_and_minor` breaks when the README install line is not `commy-sdk-rust = "<major>.<minor>"` of `CARGO_PKG_VERSION`: known-bad = change the README line to `"0.22"` (expect: fails with "README install line does not say 0.23").

## Result of the first run of readme_claims (729dc0f)
- `the_install_line_names_this_crates_major_and_minor`: passed. `api_md_lists_every_public_session_method`: FAILED naming 8 methods: `client`, `request_rotation`, `drain_for_rotation`, `begin_fill`, `finish_fill`, `abort_fill`, `complete_rotation` are listed in API.md but not in the `` `name( `` form the test required (test too strict, fixed to also accept `.name(` and `` `name` ``); `read_audit` was missing from API.md entirely, so the claim "API.md lists every `Session` method" was false until the `read_audit` row was added.

## Revoke (e2e removing_a_member_moves_the_member_who_stays_to_a_new_file, commy 0.35.5)
- First run: no `RotationPending` reached the member who stays. Second run: the member who stays gets a `RotationCommit`; writing before `complete_rotation` fails with `InvalidRequest`; the test now calls `complete_rotation` and the README says so. Result of the third run is in the PR.

## Sentence map (README at 1d3ba80, 47 sentences that state behaviour; one reader's numbering, round 6)
The 32 claims above group several sentences; this maps each sentence. Result: 36 tested by name, 2 partly tested, 5 read by hand, 4 untested; 0 sentences without a row. Numbers are the reader's.
- Tested by name (36): 1 (claim 3 e2e `connect_authenticate_and_disconnect`), 2-3 (claim 1), 4-6 (claims 3-4), 7 (6-7), 8 (8), 11 (doctest compile; e2e `get_service` by name), 12-19 (claims 10-15), 21-23 (e2e `the_creator_may_open_its_service_for_local_mapping_and_a_late_joiner_reads_earlier_bytes`; claim 16), 25-26, 27-31 (same e2e; resize e2e; `removing_a_member_moves_the_member_who_stays_to_a_new_file`), 33-37 (`a_client_without_a_grant_is_denied_until_granted_and_again_after_revocation`, revoke e2e), 39 (poll timeout returns `SharedEvent::None`: e2e `local_mode_shares_one_mapping_between_clients_and_with_remote_ones`, `remote_mode_two_clients_exchange_ranges`), 41 (the service id is used unchanged after `complete_rotation` in the revoke e2e), 43-44 (revoke e2e; `a_removed_member_cannot_use_the_service_afterwards`).
- Partly tested (2): 20 and 24 (own writes are not sent back: the SDK half is tested, the server half is the server's rule; the SDK tests use a fake server).
- Read by hand (5): 38 (one event per call: `poll_shared_events` returns one), 42 (no directory: `API.md` lists every `Session` method and none is one), 45, 46 (six platforms), 47 (CI builds commy 0.35.0 at `ci.yml:63`).
- After the three-member rig (e2e `with_three_members_both_who_stay_get_the_same_commit_and_the_removed_one_a_loss`, `a_removed_locally_mapped_member_loses_its_mapping_and_the_dev_server_takes_any_tenant`): sentence 40 is now tested (and corrected: it is `flush_shared`, not the write, that is refused with `InvalidRequest` before `complete_rotation`), 32 is tested for the SDK side (the mapping is dropped on `Loss`, reads return `NotFound`; the old file's removal on the server is best-effort and untested), 10 is qualified (a dev server accepts any tenant; production provisioning is the server's rule), so the counts above become 38 tested, 2 partly, 5 by hand, 2 untested (9: the server issues no keys; 10 for a production server). The README also says every member who stays gets the same commit (the reader's 'what do the other stayers do' gap).
- Untested (4): 9 and 10 (the server issues no keys; a login never creates a database: server facts, from the commy lane's answer and its AUTHENTICATION.md), 32 (a member that had already mapped the old file keeps what it had read), 40 (a write on the old file is refused until `complete_rotation`: seen once as `InvalidRequest` in an earlier run, no test asserts it).
- Server-side pointers for the two server-fact sentences (from the commy lane, read not run, commy origin/main e742421): 9 "the server issues no keys" is stated at `docs/AUTHENTICATION.md:42` and pinned by no test (a negative over the whole protocol): untested. 10 "a login never creates a tenant database": `src/server/framework_verifier.rs:771` `an_unknown_tenant_is_rejected_and_never_creates_a_database_file` and `:937` `a_tenant_with_no_store_file_is_rejected_under_persistant_sqlite_and_no_file_is_created` (code at `:242`) test the verifier directly, not a wire login to a running non-dev server; a non-dev server with no verifier refuses every login (`ws_handler.rs:333`, `:1905`); the dev side (any tenant accepted) is the `DevVerifier` doc at `src/server/verify.rs:84` plus this repository's e2e. So 10 is tested at the verifier, not at the wire.
- Added after round 6 (the 8 minor gaps): offset bounds (`InvalidOffset`) and flush-before-poll order -> e2e `bounds_are_enforced_and_a_write_is_seen_by_others_only_after_the_flush`; read-only member -> e2e `a_read_only_member_reads_but_its_flush_is_refused`; `Session` is `Clone + Send + Sync` -> `a_session_is_clone_send_and_sync`; import path now shown in the README example; "other calls are not tested" replaced by `a_removed_member_cannot_use_the_service_afterwards`. Not answered: where a server's PEM comes from (the server's to say), advice for a poll loop that times out (application policy), what the other members who stay do on rotation (needs a three-member rig, not built).
- Added after round 12 (README edits not re-read by a reader): tested by name: `get_service` needs the credential scope `service:read` (`get_service_needs_the_credential_scope_service_read_and_no_grant_replaces_it`), a late-polling stayer still gets the commit (`a_stayer_that_polls_late_still_gets_the_commit`), `service:admin` as a grant string (`a_service_admin_grant_lets_a_member_grant_others_and_a_plain_member_cannot`). **Untested (gap rows):** `RotationAborted` reaches every member and the requester (commy `src/server/ws_handler.rs` `abort_rotation` at e742421, read not run; no test triggers an abort); `service:resize` and the `tenant:` grant strings (named in the `grant` doc comment only). **Measured absence, not a test:** "the server does not resend a missed commit": at commy e742421, `git grep -n -E "commit_message\(|ControlMessage::RotationCommit\(" -- src/server` finds only `ws_handler.rs:1352` (each member at the switch) and `:1359` (the requester if not a member), and `git grep -n -i -E "replay.*(commit|rotation)|resend.*(commit|rotation)|missed.*commit" -- src/server` prints nothing; control: the same style of query finds the abort sender at `ws_handler.rs:1407`, and `git grep -i replay -- src/server` does match other lines, so the pattern is not empty. This is the server lane's code read, not run.
