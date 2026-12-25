# README claims and what proves them

Taken by hand (no agent) from `README.md` at origin/lane/mutation-misses-5 c2ee3e9 (99 lines). 32 claim sentences:
20 tested by name, 7 read by hand, 3 partly tested, 2 untested. (The first counts sent to the PM, 29 and then 32 with 16 or 19 tested,
are replaced by this list.)

## Tested by name (20)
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

## Read by hand, no test (7)
`PLATFORMS.md`, `ARCHITECTURE.md`, `ROADMAP.md` exist; `with_tls_root_pem` takes `impl Into<Vec<u8>>` (a `String` or bytes, not a path);
the MSRV is `rust-version` in `Cargo.toml`; "CI does this on six platforms" (workflow: one ubuntu e2e job plus five e2e-platform legs);
LICENSE is MIT, Eric Evans; the install line `0.23` (also pinned by `tests/readme_claims.rs`, which fails when the README says `0.22`); the e2e feature and `COMMY_BIN`
(`Cargo.toml` `required-features`, `tests/e2e.rs`).

## Partly tested (3)
- "`MIGRATION_GUIDE.md` has one section per breaking release, 0.14 and later": `every_breaking_release_in_the_changelog_has_a_migration_section` pins it for the releases the changelog marks Breaking (0.19 to 0.23); the 0.14 to 0.18 sections are not derivable from the changelog and are read by hand.
- "Needs `service:admin`": the SDK passing a refusal on is tested (`set_local_mapping_surfaces_a_refusal`); the server's rule is not.
- "Removing a member's access moves the members who stay to a new file": e2e `removing_a_member_moves_the_member_who_stays_to_a_new_file` (the member who stays gets a `RotationCommit`, switches with `complete_rotation` and writes on the new file) and `a_client_without_a_grant_is_denied_until_granted_and_again_after_revocation` (the removed member gets `Loss{Revoked}`); the best-effort removal of the old file and that a member who already mapped it keeps what it read are stated, not tested.

## Untested (2)
- The pre-1.0 status sentence (policy)
- Line 3, what the Commy server does (about the server, not this crate)

Also unpinned: that the server never sends a writer its own write (the SDK tests fake the server).

## Red-first plan for `tests/readme_claims.rs` (run: the install test failed by name with README "0.22"; the API.md and MIGRATION_GUIDE checks carry their known-bad inside the suite)
- `api_md_lists_every_public_session_method` breaks when a public `Session` method has no `` `name( `` entry in `API.md`: known-bad = delete the `set_local_mapping` row from `API.md` (expect: fails naming `set_local_mapping`); positive control inside the test: the scan must find `create_service`, `poll_shared_updates`, `set_local_mapping`.
- `the_install_line_names_this_crates_major_and_minor` breaks when the README install line is not `commy-sdk-rust = "<major>.<minor>"` of `CARGO_PKG_VERSION`: known-bad = change the README line to `"0.22"` (expect: fails with "README install line does not say 0.23").

## Result of the first run of readme_claims (729dc0f)
- `the_install_line_names_this_crates_major_and_minor`: passed. `api_md_lists_every_public_session_method`: FAILED naming 8 methods: `client`, `request_rotation`, `drain_for_rotation`, `begin_fill`, `finish_fill`, `abort_fill`, `complete_rotation` are listed in API.md but not in the `` `name( `` form the test required (test too strict, fixed to also accept `.name(` and `` `name` ``); `read_audit` was missing from API.md entirely, so the claim "API.md lists every `Session` method" was false until the `read_audit` row was added.

## Revoke (e2e removing_a_member_moves_the_member_who_stays_to_a_new_file, commy 0.35.5)
- First run: no `RotationPending` reached the member who stays. Second run: the member who stays gets a `RotationCommit`; writing before `complete_rotation` fails with `InvalidRequest`; the test now calls `complete_rotation` and the README says so. Result of the third run is in the PR.
