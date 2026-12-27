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
not a path). `create_service(name, size)` takes the size in bytes and returns the new service's id as a `String`.
The server issues no keys: the tenant's database, its users and their API keys are created with `auth-framework`, one user and key per member (a tenant must already have its database; a login never creates one). The Commy server's [AUTHENTICATION.md](https://github.com/ciresnave/commy/blob/main/docs/AUTHENTICATION.md) ("Provisioning a tenant") and its `examples/provision_tenant.rs` show how.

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
session.shared_write(&service_id, 8, b"hello").await?; // nothing is sent yet
session.flush_shared(&service_id).await?; // reports the changed ranges to the server

// Other members' writes arrive as range updates. A remote mirror applies the bytes; a locally mapped file already
// holds them, so only its record of changed ranges is updated. Either way they are not sent back to the writer. A member that opens the service after others flushed sees their bytes at once, before any poll; `poll_shared_updates` reports later changes only.
// `poll_shared_updates` waits at most the given `Duration` and returns `true` when it applied something
// (`false`: no other member's change was applied before the timeout). Your own writes are never sent back to you,
// so for the only writer it times out and returns `false`. `shared_read` returns a `Vec<u8>`.
if session.poll_shared_updates(Duration::from_secs(1)).await? {
    let bytes = session.shared_read(&service_id, 8, 5).await?;
    println!("{bytes:?}");
}
# Ok(())
# }
```

A service is closed to local mapping until a member holding `service:admin` on it, or the member that created it, opens it with `Session::set_local_mapping(&service_id, true)`
(e2e `the_creator_may_open_its_service_for_local_mapping_and_a_late_joiner_reads_earlier_bytes`: a creator with only `service:create`, `service:read` and `service:write` may; a granted member without `service:admin` is refused).
Resizing a service and removing a member's access replace the file ("rotation"); [ARCHITECTURE.md](ARCHITECTURE.md) explains how
the SDK drains, fills and switches, and [API.md](API.md) lists every `Session` method.
Removing a member's access moves the members who stay to a new file and removes the old one on a best-effort basis; a member that had
already mapped the old file keeps what it had read. A member's client id is `session.client().id()`. A member that authenticated with no scopes holds nothing on a service until an administrator grants it
(`grant(client_id, Some(&service_id), &["service:write"])`); until then its `open_remote` fails with `CommyError::PermissionDenied` (e2e `a_client_without_a_grant_is_denied_until_granted_and_again_after_revocation`); `revoke(client_id, Some(&service_id), &[])` removes it again. A member who stays
(the administrator who revokes is one) receives a `RotationCommit` from `poll_shared_events` and switches with `Session::complete_rotation`:

```rust,no_run
# use std::time::Duration;
# use commy_sdk_rust::client::SharedEvent;
# async fn f(admin: commy_sdk_rust::Session, member: commy_sdk_rust::Session, service_id: String) -> commy_sdk_rust::Result<()> {
let member_id = member.client().id().to_string();
admin.grant(&member_id, Some(&service_id), &["service:write"]).await?;
admin.revoke(&member_id, Some(&service_id), &[]).await?;
for _ in 0..20 {
    // One event per call; others (such as `Loss`) can arrive first, and a timeout returns `SharedEvent::None`, so poll until the commit.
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
- **Scope names, the administrator's scopes, and what a read-only member needs.** Tenant-level scopes come from the credential and per-service read, write and admin from grants: see "What a credential grants" in the Commy server's [AUTHENTICATION.md](https://github.com/ciresnave/commy/blob/main/docs/AUTHENTICATION.md). Only `service:write` as a grant is shown by a test here.
- **What a member that holds no grant sees, beyond `PermissionDenied` on `open_remote`.** Not tested here for the other calls.
- **Whether a remote mirror (no local mapping) rotates the same way as a locally mapped file.** The revoke example above is the remote-mirror path in the test; the locally mapped path is covered by `local_mode_resize_is_filled_through_the_prepared_file` for a resize only.
- **What a removed member's later calls return.** The test shows it receives `Loss` (kind revoked) and is refused when it opens the service again; other calls are not tested.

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
