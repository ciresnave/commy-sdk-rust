# Mutation record

`cargo mutants` over the library, run 2026-12-17 on `origin/main` 2406e1b (0.23.4) with
`cargo mutants --no-shuffle -j1 -E 'examples_gui|examples_support' --timeout 120 -- --lib`, so **only the unit tests (`cargo test --lib`) judged each mutant**;
the integration tests and the real-server e2e did not. Many "missed" mutants below are code that only `tests/e2e.rs` exercises.

| outcome | count |
|---|---|
| mutants tested | 543 |
| caught | 273 |
| missed | 102 (two of them now have a test, below) |
| timeout | 75 |
| unviable (did not compile) | 93 |

Missed by file: `src/client.rs` 48, `src/session.rs` 26, `src/shared_file.rs` 13, `src/local_map.rs` 7, `src/connection.rs` 6, `src/state.rs` 1, `src/message.rs` 1.

A timeout is a mutant that made the unit tests hang (typically a mutated loop or wait); it is not counted as caught here, because a hang shows the test
suite noticed but also that no assertion did. Two misses were closed by new unit tests in this change: `ClientState::get_auth_context -> None` (state.rs:70)
and `ServerMessage::is_push -> true` (message.rs:245). The rest are open: most need either a test against a fake WSS peer (`client.rs`, `session.rs`)
or the e2e suite measured as a second judge (re-run with `-- --lib --test e2e` once the e2e can run in a mutant copy).

## Missed

```
src/client.rs:242:9: replace Client::_connect_impl -> Result<()> with Ok(())
src/client.rs:280:9: replace Client::connect -> Result<()> with Ok(())
src/client.rs:323:24: replace match guard r.request_id == request_id with true in Client::_authenticate_impl
src/client.rs:339:25: replace match guard erid.as_deref().is_none_or(|e| e == request_id) with true in Client::_authenticate_impl
src/client.rs:339:58: replace == with != in Client::_authenticate_impl
src/client.rs:421:18: replace match guard is_reply(r, &id, || true) with true in Client::create_service
src/client.rs:466:18: replace match guard is_reply(r, &id, || true) with true in Client::get_service
src/client.rs:543:18: replace match guard is_reply(r, &id, || true) with true in Client::create_tenant
src/client.rs:584:67: replace match guard is_reply(r, &id, || true) with false in Client::heartbeat
src/client.rs:656:9: replace Client::idle_seconds -> u64 with 0
src/client.rs:656:9: replace Client::idle_seconds -> u64 with 1
src/client.rs:708:24: replace >= with < in Client::abandon
src/client.rs:731:33: replace < with == in Client::send_message
src/client.rs:731:33: replace < with > in Client::send_message
src/client.rs:731:33: replace < with <= in Client::send_message
src/client.rs:814:25: replace match guard erid.as_deref().is_none_or(|e| e == request_id) with true in Client::negotiate_local_with_timeout
src/client.rs:814:58: replace == with != in Client::negotiate_local_with_timeout
src/client.rs:858:68: replace match guard a.request_id == confirm_id with true in Client::negotiate_local_with_timeout
src/client.rs:867:25: replace match guard erid.as_deref().is_none_or(|e| e == confirm_id) with true in Client::negotiate_local_with_timeout
src/client.rs:867:25: replace match guard erid.as_deref().is_none_or(|e| e == confirm_id) with false in Client::negotiate_local_with_timeout
src/client.rs:867:58: replace == with != in Client::negotiate_local_with_timeout
src/client.rs:1039:25: replace match guard erid.as_deref().is_none_or(|e| e == request_id) with true in Client::await_flush_ack
src/client.rs:1039:25: replace match guard erid.as_deref().is_none_or(|e| e == request_id) with false in Client::await_flush_ack
src/client.rs:1039:58: replace == with != in Client::await_flush_ack
src/client.rs:1104:58: replace match guard f.file_id == file_id with true in Client::open_remote_with_timeout
src/client.rs:1105:63: replace match guard d.request_id == request_id with true in Client::open_remote_with_timeout
src/client.rs:1112:25: replace match guard erid.as_deref().is_none_or(|e| e == request_id) with true in Client::open_remote_with_timeout
src/client.rs:1112:25: replace match guard erid.as_deref().is_none_or(|e| e == request_id) with false in Client::open_remote_with_timeout
src/client.rs:1112:58: replace == with != in Client::open_remote_with_timeout
src/client.rs:1213:13: delete match arm ServerMessage::RotationPrepared(p) in Client::apply_event
src/client.rs:1215:13: delete match arm ServerMessage::RotationAborted(a) in Client::apply_event
src/client.rs:1195:22: replace > with >= in Client::apply_event
src/client.rs:1354:69: replace match guard matches!(&reply, ServerMessage::GrantAck(a) if a.request_id == request_id) with true in Client::grant_round_trip
src/client.rs:1357:67: replace match guard matches!(&reply, ServerMessage::Grants(g) if g.request_id == request_id) with true in Client::grant_round_trip
src/client.rs:1420:69: replace match guard a.request_id == request_id with true in Client::request_rotation
src/client.rs:1427:25: replace match guard erid.as_deref().is_none_or(|e| e == request_id) with true in Client::request_rotation
src/client.rs:1427:25: replace match guard erid.as_deref().is_none_or(|e| e == request_id) with false in Client::request_rotation
src/client.rs:1427:58: replace == with != in Client::request_rotation
src/client.rs:1461:13: replace + with - in Client::drain_for_rotation
src/client.rs:1460:13: replace + with - in Client::drain_for_rotation
src/client.rs:1548:28: replace match guard c.rotation_id == rotation_id with true in Client::await_rotation_end
src/client.rs:1558:28: replace match guard stop_on_prepared && r.rotation_id == rotation_id with true in Client::await_rotation_end
src/client.rs:1562:61: replace match guard l.service_id == service_id with true in Client::await_rotation_end
src/client.rs:1562:61: replace match guard l.service_id == service_id with false in Client::await_rotation_end
src/client.rs:1558:45: replace && with || in Client::await_rotation_end
src/client.rs:1562:74: replace == with != in Client::await_rotation_end
src/client.rs:1633:49: replace + with - in Client::finish_fill
src/client.rs:1686:13: replace + with - in Client::abort_fill
src/connection.rs:36:9: delete match arm Message::Text(text) in decode_inbound
src/connection.rs:112:34: replace && with || in client_config
src/connection.rs:112:16: delete ! in client_config
src/connection.rs:112:37: delete ! in client_config
src/connection.rs:120:33: replace && with || in client_config
src/connection.rs:120:36: delete ! in client_config
src/local_map.rs:59:18: replace match guard m.len() == size && size > 0 with true in open_fill_target
src/local_map.rs:59:34: replace && with || in open_fill_target
src/local_map.rs:59:42: replace > with >= in open_fill_target
src/local_map.rs:184:9: replace LocalMap::is_empty -> bool with true
src/local_map.rs:184:9: replace LocalMap::is_empty -> bool with false
src/local_map.rs:223:16: replace > with >= in LocalMap::apply_inbound
src/local_map.rs:238:9: replace <impl std::fmt::Debug for LocalMap>::fmt -> std::fmt::Result with Ok(Default::default())
src/message.rs:245:9: replace ServerMessage::is_push -> bool with true
src/session.rs:53:9: replace <impl std::fmt::Debug for Session>::fmt -> std::fmt::Result with Ok(Default::default())
src/session.rs:98:9: replace Session::delete_service -> Result<()> with Ok(())
src/session.rs:115:9: replace Session::create_tenant -> Result<String> with Ok(String::new())
src/session.rs:115:9: replace Session::create_tenant -> Result<String> with Ok("xyzzy".into())
src/session.rs:129:9: replace Session::delete_tenant -> Result<()> with Ok(())
src/session.rs:142:9: replace Session::grant -> Result<()> with Ok(())
src/session.rs:154:9: replace Session::revoke -> Result<()> with Ok(())
src/session.rs:163:9: replace Session::list_grants -> Result<Vec<commy_wire::GrantEntry>> with Ok(vec![])
src/session.rs:182:9: replace Session::set_local_mapping -> Result<bool> with Ok(true)
src/session.rs:182:9: replace Session::set_local_mapping -> Result<bool> with Ok(false)
src/session.rs:200:9: replace Session::open_shared -> Result<Option<u32>> with Ok(None)
src/session.rs:200:9: replace Session::open_shared -> Result<Option<u32>> with Ok(Some(0))
src/session.rs:200:9: replace Session::open_shared -> Result<Option<u32>> with Ok(Some(1))
src/session.rs:207:9: replace Session::open_remote -> Result<u32> with Ok(0)
src/session.rs:207:9: replace Session::open_remote -> Result<u32> with Ok(1)
src/session.rs:212:9: replace Session::shared_write -> Result<()> with Ok(())
src/session.rs:217:9: replace Session::shared_read -> Result<Vec<u8>> with Ok(vec![])
src/session.rs:217:9: replace Session::shared_read -> Result<Vec<u8>> with Ok(vec![0])
src/session.rs:217:9: replace Session::shared_read -> Result<Vec<u8>> with Ok(vec![1])
src/session.rs:223:9: replace Session::flush_shared -> Result<u64> with Ok(0)
src/session.rs:223:9: replace Session::flush_shared -> Result<u64> with Ok(1)
src/session.rs:231:9: replace Session::poll_shared_updates -> Result<bool> with Ok(true)
src/session.rs:231:9: replace Session::poll_shared_updates -> Result<bool> with Ok(false)
src/session.rs:262:9: replace Session::request_rotation -> Result<String> with Ok(String::new())
src/session.rs:262:9: replace Session::request_rotation -> Result<String> with Ok("xyzzy".into())
src/session.rs:307:9: replace Session::complete_rotation -> Result<()> with Ok(())
src/shared_file.rs:78:12: replace > with == in write_into
src/shared_file.rs:78:12: replace > with >= in write_into
src/shared_file.rs:234:9: replace SharedFile::is_draining -> bool with false
src/shared_file.rs:249:64: replace + with * in SharedFile::take_pending_writes
src/shared_file.rs:333:20: replace > with >= in SharedFile::on_ranges_updated
src/shared_file.rs:341:65: replace < with <= in SharedFile::on_ranges_updated
src/shared_file.rs:342:20: replace &= with |= in SharedFile::on_ranges_updated
src/shared_file.rs:344:60: replace - with + in SharedFile::on_ranges_updated
src/shared_file.rs:348:21: replace < with <= in SharedFile::on_ranges_updated
src/shared_file.rs:350:20: replace &= with |= in SharedFile::on_ranges_updated
src/shared_file.rs:352:40: replace - with + in SharedFile::on_ranges_updated
src/shared_file.rs:378:61: replace > with >= in SharedFile::apply_bytes
src/shared_file.rs:384:18: replace < with <= in SharedFile::apply_bytes
src/state.rs:70:9: replace ClientState::get_auth_context -> Option<&AuthContext> with None
```

## Timeouts

```
src/client.rs:389:9: replace Client::create_service -> Result<String> with Ok(String::new())
src/client.rs:389:9: replace Client::create_service -> Result<String> with Ok("xyzzy".into())
src/client.rs:390:12: delete ! in Client::create_service
src/client.rs:435:12: delete ! in Client::get_service
src/client.rs:479:9: replace Client::delete_service -> Result<()> with Ok(())
src/client.rs:480:12: delete ! in Client::delete_service
src/client.rs:498:9: replace Client::delete_service_waiting -> Result<()> with Ok(())
src/client.rs:518:9: replace Client::create_tenant -> Result<String> with Ok(String::new())
src/client.rs:518:9: replace Client::create_tenant -> Result<String> with Ok("xyzzy".into())
src/client.rs:560:9: replace Client::delete_tenant -> Result<()> with Ok(())
src/client.rs:573:9: replace Client::heartbeat -> Result<()> with Ok(())
src/client.rs:725:9: replace Client::send_message -> Result<()> with Ok(())
src/client.rs:754:9: replace Client::send_message_once -> Result<()> with Ok(())
src/client.rs:804:52: replace + with - in Client::negotiate_local_with_timeout
src/client.rs:807:68: replace match guard o.request_id == request_id with false in Client::negotiate_local_with_timeout
src/client.rs:807:81: replace == with != in Client::negotiate_local_with_timeout
src/client.rs:837:12: delete ! in Client::negotiate_local_with_timeout
src/client.rs:889:9: replace Client::open_shared -> Result<Option<u32>> with Ok(Some(0))
src/client.rs:889:9: replace Client::open_shared -> Result<Option<u32>> with Ok(Some(1))
src/client.rs:928:9: replace Client::shared_write -> Result<()> with Ok(())
src/client.rs:965:9: replace Client::flush_shared -> Result<u64> with Ok(0)
src/client.rs:965:9: replace Client::flush_shared -> Result<u64> with Ok(1)
src/client.rs:972:9: replace Client::flush_shared_with_timeout -> Result<u64> with Ok(0)
src/client.rs:972:9: replace Client::flush_shared_with_timeout -> Result<u64> with Ok(1)
src/client.rs:1003:12: delete ! in Client::flush_shared_with_timeout
src/client.rs:1029:52: replace + with - in Client::await_flush_ack
src/client.rs:1032:61: replace match guard a.request_id == request_id with false in Client::await_flush_ack
src/client.rs:1032:74: replace == with != in Client::await_flush_ack
src/client.rs:1078:9: replace Client::open_remote -> Result<u32> with Ok(0)
src/client.rs:1078:9: replace Client::open_remote -> Result<u32> with Ok(1)
src/client.rs:1084:9: replace Client::open_remote_with_timeout -> Result<u32> with Ok(0)
src/client.rs:1084:9: replace Client::open_remote_with_timeout -> Result<u32> with Ok(1)
src/client.rs:1237:9: replace Client::grant -> Result<()> with Ok(())
src/client.rs:1260:9: replace Client::revoke -> Result<()> with Ok(())
src/client.rs:1280:9: replace Client::list_grants -> Result<Vec<commy_wire::GrantEntry>> with Ok(vec![])
src/client.rs:1326:9: replace Client::set_local_mapping -> Result<bool> with Ok(true)
src/client.rs:1326:9: replace Client::set_local_mapping -> Result<bool> with Ok(false)
src/client.rs:1462:13: replace + with - in Client::drain_for_rotation
src/client.rs:1468:31: replace != with == in Client::drain_for_rotation
src/client.rs:1548:28: replace match guard c.rotation_id == rotation_id with false in Client::await_rotation_end
src/client.rs:1548:42: replace == with != in Client::await_rotation_end
src/client.rs:1715:9: replace Client::complete_rotation -> Result<()> with Ok(())
src/client.rs:1723:31: replace == with != in Client::complete_rotation
src/client.rs:1726:31: replace != with == in Client::complete_rotation
src/client.rs:1733:39: replace == with != in Client::complete_rotation
src/client.rs:1750:19: replace != with == in Client::complete_rotation
src/client.rs:1757:12: delete ! in Client::complete_rotation
src/connection.rs:230:9: replace Connection::send -> Result<()> with Ok(())
src/connection.rs:238:9: replace Connection::recv -> Result<Option<ServerMessage>> with Ok(None)
src/local_map.rs:21:18: replace match guard m.file_type().is_file() with false in require_regular
src/local_map.rs:85:5: replace read_nonce -> Result<String, FallbackReason> with Ok(String::new())
src/local_map.rs:132:22: replace match guard m.len() == 0 with true in LocalMap::open
src/local_map.rs:132:30: replace == with != in LocalMap::open
src/local_map.rs:167:13: delete match arm (Some(p), Some(n)) in LocalMap::from_offer
src/local_map.rs:193:9: replace LocalMap::view -> &[u8] with Vec::leak(Vec::new())
src/local_map.rs:193:9: replace LocalMap::view -> &[u8] with Vec::leak(vec![0])
src/local_map.rs:193:9: replace LocalMap::view -> &[u8] with Vec::leak(vec![1])
src/local_map.rs:208:9: replace LocalMap::write_view -> bool with true
src/shared_file.rs:60:9: replace Backing::write_view -> bool with true
src/shared_file.rs:75:5: replace write_into -> bool with true
src/shared_file.rs:207:9: replace SharedFile::changed -> Vec<Range> with vec![]
src/shared_file.rs:217:30: replace + with * in SharedFile::changed
src/shared_file.rs:245:9: replace SharedFile::take_pending_writes -> Vec<(u64, Vec<u8>)> with vec![]
src/shared_file.rs:245:9: replace SharedFile::take_pending_writes -> Vec<(u64, Vec<u8>)> with vec![(0, vec![])]
src/shared_file.rs:245:9: replace SharedFile::take_pending_writes -> Vec<(u64, Vec<u8>)> with vec![(0, vec![0])]
src/shared_file.rs:245:9: replace SharedFile::take_pending_writes -> Vec<(u64, Vec<u8>)> with vec![(1, vec![])]
src/shared_file.rs:245:9: replace SharedFile::take_pending_writes -> Vec<(u64, Vec<u8>)> with vec![(1, vec![0])]
src/shared_file.rs:254:9: replace SharedFile::file_id -> u32 with 0
src/shared_file.rs:254:9: replace SharedFile::file_id -> u32 with 1
src/shared_file.rs:273:9: replace SharedFile::write_range -> Result<(), WriteError> with Ok(())
src/shared_file.rs:287:9: replace SharedFile::commit -> Vec<RangeFrame> with vec![]
src/shared_file.rs:305:9: replace SharedFile::commit_local -> Vec<Vec<ByteRange>> with vec![]
src/state.rs:65:9: replace ClientState::add_auth_context with ()
src/state.rs:75:9: replace ClientState::is_authenticated_to -> bool with false
src/state.rs:80:9: replace ClientState::authenticated_tenants -> Vec<&str> with vec![]
```

## Follow-up runs

- 2026-12-20: `-F "Client::create_service|Client::create_tenant"` after fake-peer tests for create_service, create_tenant, authenticate and get_service ignoring replies that name another request: 17 mutants, 12 caught, 5 timeouts, 0 missed (the misses at client.rs:421 and :543 are closed). The 5 timeouts are whole-function replacements that never talk to the peer, so the test waits and the run kills it.

- 2026-12-20: `-F "negotiate_local_with_timeout|await_flush_ack"` (`--lib`, 60 s timeout) after the offer-wait and flush-ack tests: 26 mutants, 12 caught, 4 missed, 3 unviable, 7 timeouts. The 4 misses were all in the confirm-ack wait (client.rs:858 guard `true`; :867 guard `true`, `false`, and `==` to `!=`); `the_confirm_wait_only_listens_to_its_own_request` covers them and has not been re-measured. Baseline for that run: 63 s build and 10 s for the whole `--lib` test run, unmutated (so 60 s is six times the baseline). The 7 timeouts, each **unconfirmed** (a timeout is not a catch: the mutant may hang the suite, or may be caught by a test that a longer limit would show failing):
  `client.rs:804:52` `+` with `-` and `:837:12` delete `!` (negotiate_local_with_timeout, deadline arithmetic and the confirm flag); `:807:68` guard `o.request_id == request_id` with `false` and `:807:81` `==` with `!=` (the offer wait skips its own reply and waits for the deadline); `client.rs:1029:52` `+` with `-`, `:1032:61` guard with `false` and `:1032:74` `==` with `!=` (await_flush_ack, same shape). All seven change a wait or its deadline, which is why they run long, but none was seen failing a test. **Rerun, 2026-12-21** (same two functions, `--timeout 300`, head a6826b6, baseline 148 s build + 17 s test): 26 mutants, 16 caught, 3 unviable, 7 timeouts, 0 missed. The 4 confirm-wait misses are caught by `the_confirm_wait_only_listens_to_its_own_request`. The same 7 mutants time out at 300 s, so 60 s was not the cause: the run's log shows 11 tests (negotiate, remote and rotation tests, not only the two functions' own) "running for over 60 seconds" together under `client.rs:804:52`, i.e. the mutated build stalls the whole test binary (a wait the test harness never leaves), which cargo-mutants reports as a timeout, not a failing assertion. Still **unconfirmed** as catches; a deadline or guard that stalls a test run would fail CI by its own timeout, but no assertion names it. Not investigated further.

- 2026-12-21: `--file src/session.rs` (`--lib`, 60 s, `-j1`) at head 5167970, which has only the first six Session tests: 41 mutants, 5 caught, 16 missed, 11 unviable, 9 timeouts. Caught: `Debug::fmt`, `tenant_id` (2), `create_service` (2). Timeouts (unconfirmed: the test waits for a request the mutant never sends, so the 60 s kill, not a failing assertion): `delete_service`, `create_tenant` (2), `delete_tenant`, `grant`, `revoke`, `list_grants`, `set_local_mapping` (2). Missed (written after that head, or not yet covered): `open_shared` (`Ok(None)`, `Ok(Some(0))`, `Ok(Some(1))`), `open_remote` (`Ok(0)`, `Ok(1)`), `shared_write`, `shared_read` (`vec![]`, `vec![0]`, `vec![1]`), `flush_shared` (`Ok(0)`, `Ok(1)`), `poll_shared_updates` (`Ok(true)`, `Ok(false)`), `request_rotation` (2), `complete_rotation`. Since then: tests for the shared-service group, `request_rotation` and `complete_rotation`; the Session tests fail within 2 s when a call sends nothing (so the timeouts become catches); none of this has been re-measured.

- 2026-12-21: `--file src/session.rs` (`--lib`, 60 s, `-j1`) at head db52295 (all Session tests, the fail-fast `sent` helper, forwarded-argument assertions): 41 mutants, 30 caught, 11 unviable, 0 missed, 0 timeouts. The 16 misses and 9 timeouts of the 5167970 run above are all caught. `src/session.rs` has no open miss at that head.

- 2026-12-21/22: three reruns after the fail-fast helpers. (a) mut6, `-F "roots_from_native|decode_inbound"` at head 107eaba: 7 mutants, 3 caught, 4 unviable, 0 missed. (b) mut9, `-F "negotiate_local_with_timeout|await_flush_ack"` at head f1c137a (`--timeout 120`): 26 mutants, 23 caught, 3 unviable, 0 missed, 0 timeouts: the 7 timeouts of the earlier run are all caught. They stalled because the scripted peer of each test waited for a message the failed call never sent; every such receive now fails after 3 s (`recv_or_fail`), and applying `client.rs:804:52` by hand made 9 of 12 negotiate tests fail in 3.02 s. (c) mut8, `-F "await_rotation_end|apply_event|grant_round_trip|drain_for_rotation|finish_fill|abort_fill"` at head e97bdd5: 65 mutants, 40 caught, 17 unviable, 4 missed, 4 timeouts. Missed: `drain_for_rotation` 1460:13 and 1461:13 (`+` with `-`), `finish_fill` 1633:49, `abort_fill` 1686:13 (the same, in the wait bounds). Timeouts: `drain_for_rotation` 1462:13 and 1468:31, `await_rotation_end` 1548:28 (guard with `false`) and 1548:42 (`==` with `!=`). Since then: `the_rotation_waits_give_up_after_their_full_bound` (the three bounds, 5.8 s and 5.4 s) for the misses and 1462; not re-measured. 1468 and 1548 have no test of their own yet.
- 2026-12-23: mut10, `-F "await_rotation_end|drain_for_rotation|finish_fill|abort_fill"` at head ef15d2a (`--timeout 120`, `-j1`): 37 mutants, 23 caught, 14 unviable, 0 missed, 0 timeouts. The 4 misses and 4 timeouts of the e97bdd5 run are all caught; no separate test for `await_rotation_end` 1548 was needed.
- 2026-12-24: mut12, `-F "Client::heartbeat|Client::connect|_connect_impl|auth_refusal|Client::_authenticate_impl"` at head 8f23175 (`--timeout 120`, `-j1`): 22 mutants, 19 caught, 3 unviable, 0 missed, 0 timeouts. The three misses and the timeout of the 59f6edb run (`connect`, `_connect_impl`, `heartbeat` to `Ok(())`, and the heartbeat reply guard) are all caught; the `heartbeat` timeout is confirmed closed. Whole-crate rerun (613 mutants listed) queued, not yet measured.
