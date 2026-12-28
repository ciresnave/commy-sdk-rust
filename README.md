# commy-sdk-rust

Rust client for [Commy](https://github.com/ciresnave/commy), a server that coordinates byte ranges of shared files between processes.
A client connects over WSS, authenticates to a **tenant**, and gets a **service**: a fixed-size file of bytes. Clients on the server's
machine map that file directly; clients elsewhere keep a private mirror that stays in sync through range messages.

**Status: pre-1.0.** The first coordinated release with Commy (which freezes the `commy-wire` message layout) has not happened, so any
minor version may break the API (see [CHANGELOG.md](CHANGELOG.md)). What has been run, and on which platform, is in
[PLATFORMS.md](PLATFORMS.md); the open work is in [ROADMAP.md](ROADMAP.md).

## Install

```toml
[dependencies]
commy-sdk-rust = "0.23"
tokio = { version = "1", features = ["full"] }
```

The library is `commy_sdk_rust`. The minimum supported Rust version is in `Cargo.toml` (`rust-version`).

## Connect, authenticate, create a service

`Client::authenticate` returns a `Session`: the proof that this connection is authenticated to one tenant. Everything that needs a
login is a method on `Session`, so calling it without having authenticated does not compile.

```rust,no_run
use commy_sdk_rust::{auth, Client};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::new("wss://localhost:9000");
    client.connect().await?;
    let session = client
        .authenticate("my_tenant", auth::api_key("api_key_value".to_string()))
        .await?;

    let service_id = session.create_service("counters", 65_536).await?;
    println!("created {service_id}");
    Ok(())
}
```

A server with a self-signed certificate (a default dev server) is refused until you trust its certificate:
`Client::new(url).with_tls_root_pem(cert_pem)`, before `connect()`; `cert_pem` is the certificate's PEM text (a `String` or bytes,
not a path). `create_service(name, size)` takes the size in bytes and returns the new service's id as a `String`. Every call returns `commy_sdk_rust::Result<T>`, whose error is `commy_sdk_rust::CommyError`. The member that creates a service can read, write and grant on it (the e2e below shows the creator granting another member).
The server issues no keys: the tenant's database, its users and their API keys are created with `auth-framework`, one user and key per member (a tenant must already have its database; a login never creates one, though a dev server started with development authentication accepts any tenant and key (start it with the environment `COMMY_ALLOW_DEV_AUTH=1 DATABASE_URL=memory COMMY_TLS_CERT_PATH=cert.pem COMMY_TLS_KEY_PATH=key.pem` and then run `commy`; it logs `development authentication ACCEPTS ANY CREDENTIALS` and, without `COMMY_LISTEN_PORT`, listens on port 8443, so the examples' `wss://localhost:9000` needs `COMMY_LISTEN_PORT=9000`; the e2e suite starts it the same way); e2e `a_removed_locally_mapped_member_loses_its_mapping_and_the_dev_server_takes_any_tenant`). The Commy server's [AUTHENTICATION.md](https://github.com/ciresnave/commy/blob/main/docs/AUTHENTICATION.md) ("Provisioning a tenant") and its `examples/provision_tenant.rs` show how.

Another member of the tenant joins an existing service by name; the service's `id` is what the share calls below take:

```rust,no_run
# async fn f(session: commy_sdk_rust::Session) -> commy_sdk_rust::Result<()> {
let service_id = session.get_service("counters").await?.id;
# let _ = service_id;
# Ok(())
# }
```

## Share bytes

Open the service locally when the server offers a mapping, otherwise as a remote mirror; write, flush, and apply what others flushed.

```rust,no_run
# use std::time::Duration;
# async fn f(session: commy_sdk_rust::Session, service_id: String) -> commy_sdk_rust::Result<()> {
// A new service is closed to local mapping, so `open_shared` returns `None` and you get a remote mirror
// (changes travel as WSS ranges). After an administrator calls `session.set_local_mapping(&service_id, true)`
// it returns `Some(file_id)` (a `u32`, the file's id on the server) and the file is mapped straight from the server's machine.
if session.open_shared(&service_id).await?.is_none() {
    session.open_remote(&service_id).await?; // no local mapping offered: WSS ranges only
}
session.shared_write(&service_id, 8, b"hello").await?; // offsets and lengths are `u64`; nothing is sent yet; a write past the end of the service returns `CommyError::InvalidOffset`
session.flush_shared(&service_id).await?; // reports the changed ranges to the server

// Other members' writes arrive as range updates. A remote mirror applies the bytes; a locally mapped file already
// holds them, so only its record of changed ranges is updated. Either way they are not sent back to the writer. A member that opens the service after others flushed sees their bytes at once, before any poll; `poll_shared_updates` reports later changes only.
// `poll_shared_updates` waits at most the given `Duration` for one server message (call it in a loop to keep following the others) and returns `true` when it applied something; it discards every other message, a `RotationCommit` included, so a member that has to follow rotations polls with `poll_shared_events` only (a range update from another writer comes back from it as `SharedEvent::Updated`)
// (`false`: no other member's change was applied before the timeout). Your own writes are never sent back to you,
// so for the only writer it times out and returns `false`. `shared_read` returns a `Vec<u8>`.
if session.poll_shared_updates(Duration::from_secs(1)).await? {
    let bytes = session.shared_read(&service_id, 8, 5).await?;
    println!("{bytes:?}");
}
# Ok(())
# }
```

A write reaches other members only once its writer calls `flush_shared`. `open_remote` and `shared_read` work with a `service:read` grant and `flush_shared` needs `service:write` (`shared_write` itself only changes your own copy). A member with only `service:read` can open the service and read it; its `flush_shared` returns `PermissionDenied` and nothing it wrote reaches the others (e2e `a_read_only_member_reads_but_its_flush_is_refused`; its own write stays in its own mirror). A `Session` is `Clone` (clones share the connection) and `Send + Sync`, so one can be used from several tasks (checked in `tests/readme_claims.rs`).

A service is closed to local mapping until a member holding `service:admin` on it, or the member that created it, opens it with `Session::set_local_mapping(&service_id, true)`
(e2e `the_creator_may_open_its_service_for_local_mapping_and_a_late_joiner_reads_earlier_bytes`: a creator with only `service:create`, `service:read` and `service:write` may; a granted member without `service:admin` is refused).
Resizing a service and removing a member's access replace the file ("rotation"); [ARCHITECTURE.md](ARCHITECTURE.md) explains how
the SDK drains, fills and switches, and [API.md](API.md) lists every `Session` method.
Removing a member's access moves the members who stay to a new file and removes the old one on a best-effort basis; a member that had
already mapped the old file keeps what it had read (the SDK drops the removed member's mapping when it receives `Loss`, so its later reads return `NotFound`; e2e `a_removed_locally_mapped_member_loses_its_mapping_and_the_dev_server_takes_any_tenant`). A member's client id is `session.client().id()`. A member that authenticated with no scopes holds nothing on a service until an administrator grants it
(`grant(client_id, Some(&service_id), &["service:write"])`); until then its `open_remote` fails with `CommyError::PermissionDenied` (e2e `a_client_without_a_grant_is_denied_until_granted_and_again_after_revocation`). `get_service` is a different gate: it needs the *credential's* scope `service:read`, and no grant on the service replaces it. Against commy 0.35.5 a member whose credential has no scopes, or only `service:create`, is refused with `PermissionDenied` even with read, write and admin grants on the service, while a credential with `service:read` finds the service with no grant at all (e2e `get_service_needs_the_credential_scope_service_read_and_no_grant_replaces_it`; the test sets credential scopes with `with_dev_scopes`, which only a dev server honours); `revoke(client_id, Some(&service_id), &[])` removes it again. Every member who stays
(the administrator who revokes is one) receives the same `RotationCommit` from `poll_shared_events` and each switches for itself with `Session::complete_rotation`, which returns `Result<()>` and, after a revocation, writes the stayer's unflushed local writes into the new file and flushes them; a stayer that is not the revoker runs the same `poll_shared_events` loop and the same call. `SharedEvent` has the variants `None`, `Updated` (no payload), `RotationPending`, `RotationPrepared`, `RotationCommit`, `RotationAborted` and `Loss` (`src/client.rs`; each carries the `commy_wire` struct of the same name, and `Loss` has `service_id`, `file_id: u32`, `kind` and `ranges`). A stayer that never polls `poll_shared_events` never sees the commit and its `flush_shared` stays refused with `InvalidRequest`; a stayer that polls late still gets it, because the server sends the commit once to each member connected at the switch and it waits in the connection until read (e2e `a_stayer_that_polls_late_still_gets_the_commit`). I found no resend for a member that was not connected at the switch, so a missed commit has no recovery documented here. `RotationAborted` means the old file stays live and writers may resume on it (`src/client.rs`; the server sends it to every member and the requester, and nobody is dropped; commy `src/server/ws_handler.rs`, `abort_rotation`, read at e742421, not triggered by a test here), and a resize is asked for with `Session::request_rotation(service_id, commy_wire::RotateReason::Resize, Some(new_size), None)`, which returns the rotation id, after which every member drains on `RotationPending` (`src/session.rs`); a revocation sent a stayer only the commit in my runs; the example below handles `RotationCommit` and ignores the rest (e2e `with_three_members_both_who_stay_get_the_same_commit_and_the_removed_one_a_loss`):

```rust,no_run
# use std::time::Duration;
use commy_sdk_rust::client::SharedEvent;
# async fn f(admin: commy_sdk_rust::Session, member: commy_sdk_rust::Session, service_id: String) -> commy_sdk_rust::Result<()> {
let member_id = member.client().id().to_string();
admin.grant(&member_id, Some(&service_id), &["service:write"]).await?;
admin.revoke(&member_id, Some(&service_id), &[]).await?; // a service and no scopes: remove the member from the service
for _ in 0..20 {
    // 20 one-second polls is an arbitrary bound; keep polling until the commit arrives. One event per call; others (such as `Loss`) can arrive first, and a timeout returns `SharedEvent::None`, so poll until the commit.
    if let SharedEvent::RotationCommit(commit) = admin.poll_shared_events(Duration::from_secs(1)).await? {
        admin.complete_rotation(&commit).await?; // until this returns, your `flush_shared` is refused (`InvalidRequest`; a write only changes your own copy); the service id stays the same
        break;
    }
}
# Ok(())
# }
```

## What this README does not cover

Questions a first reader asks that this crate cannot answer, and where to read them:

- **How members learn each other's client ids.** The SDK has no directory; `session.client().id()` is the id, and how your programs pass it to an administrator is your design.
- **Who the administrator is, and how a second member gets a grant when nobody else holds `service:admin`.** The member that created the service can grant on it (e2e `the_creator_may_open_its_service_for_local_mapping_and_a_late_joiner_reads_earlier_bytes`); any other administrator's scopes are the server's rule, in the same "What a credential grants" section; `get_service` returns the service's record, of which this README uses only `id`.
- **Scope names, the administrator's scopes, and what a read-only member needs.** Tenant-level scopes come from the credential (for an API key, the server's table is: role `admin` gets `admin` and `service:create`, role `user` gets `service:create`, role `api_user` gets none; a JWT carries them in its `scope` claim) and per-service read, write and admin from grants: see "What a credential grants" in the Commy server's [AUTHENTICATION.md](https://github.com/ciresnave/commy/blob/main/docs/AUTHENTICATION.md). `service:read`, `service:write` and `service:admin` are grant strings shown by tests here (a member holding `service:admin` on a service can grant others on it, a member holding nothing cannot: e2e `a_service_admin_grant_lets_a_member_grant_others_and_a_plain_member_cannot`); `service:resize` and the `tenant:` strings are listed in the `grant` doc comment only. How a credential comes to carry `service:read` (needed by `get_service`) is the server's rule: for an API key the table above has no such role, and a JWT's `scope` claim can carry it.
- **What a member that holds no grant sees, beyond `PermissionDenied` on `open_remote`.** Not tested here for the other calls.
- **Whether a remote mirror (no local mapping) rotates the same way as a locally mapped file.** The revoke example above is the remote-mirror path in the test; the locally mapped path is covered by `local_mode_resize_is_filled_through_the_prepared_file` for a resize only.
- **What a removed member's later calls return.** It receives `Loss` (kind revoked) and is refused when it opens the service again; once the member who stays has switched, its own read, write and flush return `NotFound` and `open_remote` returns `PermissionDenied` (e2e `a_removed_member_cannot_use_the_service_afterwards`; the write is refused by the SDK before anything is sent).

## Where to read next

| file | what it is |
|---|---|
| [ARCHITECTURE.md](ARCHITECTURE.md) | local mapping, remote mirror, change detection, rotation |
| [API.md](API.md) | the `Session` and `Client` methods, errors and permissions |
| [MIGRATION_GUIDE.md](MIGRATION_GUIDE.md) | moving between versions, one section per breaking release (0.14 and later) |
| [PLATFORMS.md](PLATFORMS.md) | which OS and architecture each claim was run on |
| [examples/README.md](examples/README.md) | the runnable examples |
| [CHANGELOG.md](CHANGELOG.md) | what changed in each version |

## Tests

`cargo test` runs the unit and integration tests, including the `commy-wire` golden vectors
(`tests/wire_vectors.rs`). `tests/e2e.rs` (feature `e2e`, `COMMY_BIN` naming a built `commy` binary) runs the SDK against the real
server; CI does this on six platforms.
CI builds that server from commy 0.35.0 (commit `38203f0`); the e2e run in this repository's last README check also ran against commy 0.35.5.

## Licence

MIT, copyright Eric Evans. See [LICENSE](LICENSE).
