// SPDX-License-Identifier: MIT
//! A tenant session: the proof that a connection is authenticated to one tenant.
//!
//! [`Client::authenticate`] returns a [`Session`]. Every operation that needs an authenticated
//! connection (services, grants, shared files, resizes, tenant administration) is a method on
//! `Session`, so calling one without having authenticated does not compile. A session can still
//! outlive its authentication (the connection drops, the server revokes access); those calls fail
//! at run time with `ConnectionLost` or `PermissionDenied`.
//!
//! The operations are not callable on a [`Client`]:
//!
//! ```compile_fail,E0624
//! # async fn f() -> commy_sdk_rust::Result<()> {
//! let client = commy_sdk_rust::Client::new("wss://localhost:9000");
//! client.create_service("my_tenant", "svc", 4096).await?; // no such public method
//! # Ok(())
//! # }
//! ```
//!
//! and work once there is a session:
//!
//! ```no_run
//! # async fn f() -> commy_sdk_rust::Result<()> {
//! use commy_sdk_rust::{auth, Client};
//! let client = Client::new("wss://localhost:9000");
//! client.connect().await?;
//! let session = client.authenticate("my_tenant", auth::api_key("key".to_string())).await?;
//! session.create_service("svc", 4096).await?;
//! # Ok(())
//! # }
//! ```

use crate::audit::AuditPage;
use crate::auth::AuthContext;
use crate::client::{Client, RotationFill, RotationOutcome, SharedEvent};
use crate::error::Result;
use crate::local_map::NegotiatedFile;
use crate::service::Service;
use std::time::Duration;

/// A [`Client`] connection authenticated to one tenant.
///
/// Cheap to clone: clones share the connection and all state with the [`Client`] it came from.
/// Authenticating to a second tenant on the same client yields a second `Session`.
#[derive(Clone)]
pub struct Session {
    client: Client,
    auth: AuthContext,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("client_id", &self.client.id())
            .field("tenant_id", &self.auth.tenant_id)
            .finish()
    }
}

impl Session {
    pub(crate) fn new(client: Client, auth: AuthContext) -> Self {
        Self { client, auth }
    }

    /// The client this session runs on (connection state, heartbeat, disconnect).
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// The tenant this session was authenticated to.
    pub fn tenant_id(&self) -> &str {
        &self.auth.tenant_id
    }

    /// What the server granted at authentication.
    pub fn auth_context(&self) -> &AuthContext {
        &self.auth
    }

    // ── services ─────────────────────────────────────────────────────────────

    /// Create a service of `size` bytes in this session's tenant; returns its id.
    pub async fn create_service(&self, service_name: &str, size: u64) -> Result<String> {
        self.client
            .create_service(&self.auth.tenant_id, service_name, size)
            .await
    }

    /// Get an existing service of this session's tenant (read-only, no side effects).
    pub async fn get_service(&self, service_name: &str) -> Result<Service> {
        self.client
            .get_service(&self.auth.tenant_id, service_name)
            .await
    }

    /// Delete a service of this session's tenant.
    pub async fn delete_service(&self, service_name: &str) -> Result<()> {
        self.client
            .delete_service(&self.auth.tenant_id, service_name)
            .await
    }

    // ── tenant administration (names the tenant explicitly: it may be another one) ──

    /// Create a new tenant (admin operation)
    ///
    /// Requires admin credentials or special permissions to create tenants.
    /// Returns the tenant ID on success.
    ///
    /// Returns error if:
    /// - Not connected to server
    /// - Tenant already exists
    /// - Insufficient permissions (need admin role)
    pub async fn create_tenant(&self, tenant_id: &str, tenant_name: &str) -> Result<String> {
        self.client.create_tenant(tenant_id, tenant_name).await
    }

    /// Delete a tenant (admin operation)
    ///
    /// Removes all services and data associated with the tenant.
    /// Requires admin credentials or special permissions.
    ///
    /// Returns error if:
    /// - Not connected to server
    /// - Tenant does not exist
    /// - Insufficient permissions (need admin role)
    /// - Tenant has active clients
    pub async fn delete_tenant(&self, tenant_id: &str) -> Result<()> {
        self.client.delete_tenant(tenant_id).await
    }

    // ── grants ───────────────────────────────────────────────────────────────

    /// Give `client_id` permissions (`tenant:read|write|admin`, `service:read|write|admin|resize`),
    /// tenant-wide or, with `service_id`, on that service. The caller needs admin rights there.
    pub async fn grant(
        &self,
        client_id: &str,
        service_id: Option<&str>,
        permissions: &[&str],
    ) -> Result<()> {
        self.client.grant(client_id, service_id, permissions).await
    }

    /// Take `permissions` from `client_id`. With `service_id` and no permissions, the client is
    /// removed from that service: it gets `Loss{REVOKED}` and the file rotates (see
    /// [`Session::complete_rotation`]).
    pub async fn revoke(
        &self,
        client_id: &str,
        service_id: Option<&str>,
        permissions: &[&str],
    ) -> Result<()> {
        self.client.revoke(client_id, service_id, permissions).await
    }

    /// List grants, optionally only those of one client and/or one service.
    pub async fn list_grants(
        &self,
        client_id: Option<&str>,
        service_id: Option<&str>,
    ) -> Result<Vec<commy_wire::GrantEntry>> {
        self.client.list_grants(client_id, service_id).await
    }

    /// Read one page of this tenant's audit log, oldest first, entries with `seq` greater than
    /// `after` (`None`: from the start). `limit` defaults to 100 and is clamped to 1000 by the
    /// server; `Some(0)` is refused. Needs `tenant:admin`. Each entry is verified against its own hash
    /// for this tenant before the page is returned (see [`AuditPage`]). When `more` is true, ask
    /// again with `after` set to the last entry's `seq`.
    pub async fn read_audit(&self, after: Option<u64>, limit: Option<u32>) -> Result<AuditPage> {
        self.client
            .read_audit(&self.auth.tenant_id, after, limit)
            .await
    }

    /// Open (`true`) or close (`false`) a service to local memory mapping. Closed by default: until
    /// an administrator opens it, [`Session::open_shared`] gets no path and stays on WSS ranges.
    /// Needs `service:admin` on the service. Closing stops future offers; existing mappings end at
    /// the next rotation. Returns the state the server confirms.
    pub async fn set_local_mapping(&self, service_id: &str, enabled: bool) -> Result<bool> {
        self.client.set_local_mapping(service_id, enabled).await
    }

    // ── shared files ─────────────────────────────────────────────────────────

    /// Ask the server whether `service_id` may be mapped locally and, if it is offered and the
    /// nonce checks out, return the confirmed mapping. Any failure after the offer (unopenable
    /// file, bad nonce file, no ack) returns `local: None`: the caller stays on WSS ranges.
    ///
    /// While waiting, messages that do not carry this call's `request_id` are discarded.
    pub async fn negotiate_local(&self, service_id: &str) -> Result<NegotiatedFile> {
        self.client.negotiate_local(service_id).await
    }

    /// Map `service_id` locally when the server offers it (see [`Session::negotiate_local`]) and
    /// start tracking it in scan mode. Returns the file id when local mode is active, `None` when
    /// the service stays on WSS ranges.
    pub async fn open_shared(&self, service_id: &str) -> Result<Option<u32>> {
        self.client.open_shared(service_id).await
    }

    /// Remote mode: fetch the whole file with `Resync` and keep a private copy that range frames
    /// keep current. Use when [`Session::open_shared`] returns `None` (no local mapping offered).
    /// Returns the file id.
    pub async fn open_remote(&self, service_id: &str) -> Result<u32> {
        self.client.open_remote(service_id).await
    }

    /// Write into a locally mapped service. Nothing is sent until [`Session::flush_shared`].
    pub async fn shared_write(&self, service_id: &str, offset: u64, bytes: &[u8]) -> Result<()> {
        self.client.shared_write(service_id, offset, bytes).await
    }

    /// Copy `len` bytes at `offset` out of a mapped or remote-mirrored service.
    pub async fn shared_read(&self, service_id: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.client.shared_read(service_id, offset, len).await
    }

    /// Report what changed in a locally mapped service to the server, one `RangesChanged` per
    /// batch of up to 1024 ranges, each answered by a `FlushAck`. Returns the highest `seq` seen.
    pub async fn flush_shared(&self, service_id: &str) -> Result<u64> {
        self.client.flush_shared(service_id).await
    }

    /// Wait up to `wait` for one server message and, if it is a `RangesUpdated` or range frame for
    /// a mapped service, apply it so it is not reported as a local change. Returns `true` when an
    /// update was applied. Other messages are discarded; use [`Session::poll_shared_events`] to see
    /// rotation and loss events.
    pub async fn poll_shared_updates(&self, wait: Duration) -> Result<bool> {
        self.client.poll_shared_updates(wait).await
    }

    /// Like [`Session::poll_shared_updates`], but also reports rotation and loss events.
    pub async fn poll_shared_events(&self, wait: Duration) -> Result<SharedEvent> {
        self.client.poll_shared_events(wait).await
    }

    /// Trap writes to a locally mapped service instead of scanning every page at flush
    /// ([`SharedFile::arm_trap`](crate::shared_file::SharedFile::arm_trap)); `pool_pages / 2` pages
    /// are trapped. Opt-in.
    ///
    /// # Safety
    /// While armed, no thread may block `SIGSEGV`/`SIGBUS` while writing the mapping (Unix), and
    /// nothing may read from the OS into it.
    pub async unsafe fn arm_shared_trap(&self, service_id: &str, pool_pages: usize) -> Result<()> {
        unsafe { self.client.arm_shared_trap(service_id, pool_pages) }.await
    }

    // ── resize (rotation) ────────────────────────────────────────────────────

    /// Ask the server to replace a service's file. Returns the rotation id. A resize also needs
    /// the other SDKs to drain; this client then sees `RotationPending` / `RotationCommit` like the
    /// others.
    pub async fn request_rotation(
        &self,
        service_id: &str,
        reason: commy_wire::RotateReason,
        new_size: Option<u64>,
        revoke_client_id: Option<String>,
    ) -> Result<String> {
        self.client
            .request_rotation(service_id, reason, new_size, revoke_client_id)
            .await
    }

    /// Answer a resize `RotationPending`: refuse new writes, flush into the old file, send
    /// `RotationDrained`, then wait for the end of the rotation (at most `deadline_ms + fill_ms`
    /// plus a grace period). Returns `Committed` (switched to the new file), `Aborted` (writes
    /// resume on the old file), or, for the requester only, `Prepared`: fill the new file with
    /// [`Session::begin_fill`] and finish with [`Session::finish_fill`]. Writers get an error until the
    /// end; old-offset writes are never replayed into the new layout.
    pub async fn drain_for_rotation(
        &self,
        pending: &commy_wire::RotationPending,
    ) -> Result<RotationOutcome> {
        self.client.drain_for_rotation(pending).await
    }

    /// Requester: get the prepared file ready to fill. With a `path` (same machine) the file is
    /// mapped directly; without one the new bytes are buffered and sent as range frames by
    /// [`Session::finish_fill`]. Read the old layout with [`Session::shared_read`].
    pub fn begin_fill(
        &self,
        pending: &commy_wire::RotationPending,
        prepared: &commy_wire::RotationPrepared,
    ) -> Result<RotationFill> {
        self.client.begin_fill(pending, prepared)
    }

    /// Requester: the new file is filled. Send it (remote), say `RotationFilled`, and wait for the
    /// end of the rotation: `Committed` (switched) or `Aborted` (the old file stays).
    pub async fn finish_fill(&self, fill: RotationFill) -> Result<RotationOutcome> {
        self.client.finish_fill(fill).await
    }

    /// Requester: give up. The server keeps the old file and sends `RotationAborted` to everyone.
    pub async fn abort_fill(&self, fill: RotationFill) -> Result<RotationOutcome> {
        self.client.abort_fill(fill).await
    }

    /// Switch a service to the file named by a `RotationCommit`: re-run the local handshake (or
    /// `Resync` when no mapping is offered). After a revocation, unflushed local writes are
    /// written into the new file and flushed; after a resize they are never replayed. A commit
    /// that names the already-mapped file as its new file is a duplicate and ignored.
    pub async fn complete_rotation(&self, commit: &commy_wire::RotationCommit) -> Result<()> {
        self.client.complete_rotation(commit).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{ClientMessage, ServerMessage};

    /// A session on a mock connection whose next reply is `reply`.
    async fn session_with_reply(
        tenant: &str,
        reply: ServerMessage,
    ) -> (Session, tokio::sync::mpsc::UnboundedReceiver<ClientMessage>) {
        let client = Client::new("wss://test");
        let (conn, server_tx, client_rx) = crate::connection::Connection::new_for_test();
        server_tx.send(reply).expect("pre-send failed");
        client.inject_connection_for_test(conn).await;
        client.inject_auth_for_test(tenant).await;
        let session = Session::new(client, AuthContext::new(tenant.to_string(), vec![]));
        (session, client_rx)
    }

    #[tokio::test]
    async fn session_operations_use_the_sessions_tenant() {
        let (session, mut sent) = session_with_reply(
            "tenant_x",
            ServerMessage::Service {
                service_id: "svc-1".to_string(),
                service_name: "cfg".to_string(),
                tenant_id: "tenant_x".to_string(),
                file_path: None,
                request_id: None,
                size: None,
            },
        )
        .await;
        assert_eq!(session.tenant_id(), "tenant_x");

        let id = session.create_service("cfg", 4096).await.unwrap();
        assert_eq!(id, "svc-1");
        match sent.try_recv().expect("create_service must send") {
            ClientMessage::CreateService {
                tenant_id,
                service_name,
                size,
                request_id: _,
            } => {
                assert_eq!(tenant_id, "tenant_x");
                assert_eq!(service_name, "cfg");
                assert_eq!(size, 4096);
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[tokio::test]
    async fn clones_share_the_connection_and_tenant() {
        let (session, _sent) = session_with_reply(
            "tenant_x",
            ServerMessage::Result {
                request_id: String::new(),
                success: true,
                message: String::new(),
            },
        )
        .await;
        let copy = session.clone();
        assert_eq!(copy.tenant_id(), "tenant_x");
        assert_eq!(copy.client().id(), session.client().id());
        assert!(copy.client().is_authenticated_to("tenant_x").await);
    }

    /// The next message the session sent, or a failure after 2 s: a call that sends nothing must
    /// fail its test at once, not hang it until a mutation run's timeout.
    async fn sent(from: &mut tokio::sync::mpsc::UnboundedReceiver<ClientMessage>) -> ClientMessage {
        tokio::time::timeout(Duration::from_secs(2), from.recv())
            .await
            .expect("the call sent nothing")
            .expect("the connection closed")
    }

    type Peer = (
        Session,
        tokio::sync::mpsc::UnboundedSender<ServerMessage>,
        tokio::sync::mpsc::UnboundedReceiver<ClientMessage>,
    );

    /// A session authenticated to `t` on a mock connection with nothing queued.
    async fn peer() -> Peer {
        let client = Client::new("wss://test");
        let (conn, to, from) = crate::connection::Connection::new_for_test();
        client.inject_connection_for_test(conn).await;
        client.inject_auth_for_test("t").await;
        (
            Session::new(client, AuthContext::new("t".to_string(), vec![])),
            to,
            from,
        )
    }

    /// Mutation misses: each of these methods only delegates, so a body that returns a constant
    /// never sends the request. The fake peer answers the one request it sees.
    #[tokio::test]
    async fn delete_service_sends_the_delete_and_reports_the_refusal() {
        let (s, to, mut from) = peer().await;
        let fut = s.delete_service("cfg");
        let drive = async {
            let ClientMessage::DeleteService {
                tenant_id,
                service_name,
                request_id,
            } = sent(&mut from).await
            else {
                panic!("expected DeleteService");
            };
            assert_eq!((tenant_id.as_str(), service_name.as_str()), ("t", "cfg"));
            to.send(ServerMessage::Result {
                request_id: request_id.unwrap(),
                success: false,
                message: "no".into(),
            })
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(
            res.is_err(),
            "a refused delete must not read as Ok: {res:?}"
        );
    }

    #[tokio::test]
    async fn tenant_administration_sends_the_request_and_returns_the_reply() {
        let (s, to, mut from) = peer().await;
        let fut = s.create_tenant("acme", "Acme");
        let drive = async {
            let ClientMessage::CreateTenant {
                tenant_id,
                tenant_name,
                request_id,
            } = sent(&mut from).await
            else {
                panic!("expected CreateTenant");
            };
            assert_eq!((tenant_id.as_str(), tenant_name.as_str()), ("acme", "Acme"));
            to.send(ServerMessage::TenantResult {
                success: true,
                tenant_id: "acme".into(),
                message: String::new(),
                request_id,
            })
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert_eq!(res.unwrap(), "acme");

        let fut = s.delete_tenant("acme");
        let drive = async {
            let ClientMessage::DeleteTenant {
                tenant_id,
                request_id,
            } = sent(&mut from).await
            else {
                panic!("expected DeleteTenant");
            };
            assert_eq!(tenant_id, "acme");
            to.send(ServerMessage::Result {
                request_id: request_id.unwrap(),
                success: false,
                message: "no".into(),
            })
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(
            res.is_err(),
            "a refused delete must not read as Ok: {res:?}"
        );
    }

    #[tokio::test]
    async fn grants_are_sent_and_listed_through_the_session() {
        let (s, to, mut from) = peer().await;
        let fut = s.grant("bob", Some("svc"), &["service:read"]);
        let drive = async {
            let ClientMessage::Grant(g) = sent(&mut from).await else {
                panic!("expected Grant");
            };
            assert_eq!(g.client_id, "bob");
            assert_eq!(g.service_id.as_deref(), Some("svc"));
            assert_eq!(g.permissions, ["service:read"]);
            to.send(ServerMessage::Error {
                code: crate::message::ErrorCode::PermissionDenied,
                message: "no".into(),
                request_id: Some(g.request_id),
            })
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(res.is_err(), "a refused grant must not read as Ok: {res:?}");

        let fut = s.revoke("bob", Some("svc"), &[]);
        let drive = async {
            let ClientMessage::Revoke(r) = sent(&mut from).await else {
                panic!("expected Revoke");
            };
            assert_eq!(r.client_id, "bob");
            assert_eq!(r.service_id.as_deref(), Some("svc"));
            assert!(r.permissions.is_empty());
            to.send(ServerMessage::Error {
                code: crate::message::ErrorCode::PermissionDenied,
                message: "no".into(),
                request_id: Some(r.request_id),
            })
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(
            res.is_err(),
            "a refused revoke must not read as Ok: {res:?}"
        );

        let fut = s.list_grants(Some("bob"), None);
        let drive = async {
            let ClientMessage::ListGrants(l) = sent(&mut from).await else {
                panic!("expected ListGrants");
            };
            assert_eq!(
                (l.client_id.as_deref(), l.service_id.as_deref()),
                (Some("bob"), None)
            );
            to.send(ServerMessage::Grants(commy_wire::Grants {
                request_id: l.request_id,
                entries: vec![commy_wire::GrantEntry {
                    client_id: "bob".into(),
                    service_id: Some("svc".into()),
                    permissions: vec!["service:read".into()],
                }],
            }))
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert_eq!(res.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn set_local_mapping_returns_the_servers_confirmed_state_either_way() {
        for confirmed in [true, false] {
            let (s, to, mut from) = peer().await;
            let fut = s.set_local_mapping("svc", !confirmed);
            let drive = async {
                let ClientMessage::SetLocalMapping(m) = sent(&mut from).await else {
                    panic!("expected SetLocalMapping");
                };
                assert_eq!(
                    (m.service_id.as_str(), m.enabled),
                    ("svc", !confirmed),
                    "the request carries what was asked for, not what is confirmed"
                );
                to.send(ServerMessage::LocalMappingAck(
                    commy_wire::LocalMappingAck {
                        request_id: m.request_id,
                        service_id: "svc".into(),
                        enabled: confirmed,
                    },
                ))
                .unwrap();
            };
            let (res, ()) = tokio::join!(fut, drive);
            assert_eq!(res.unwrap(), confirmed);
        }
    }

    fn offer(rid: &str, file_id: u32, files: Option<(&str, &str)>) -> ServerMessage {
        ServerMessage::ServiceFilePath(commy_wire::ServiceFilePath {
            request_id: rid.to_string(),
            service_id: "svc".to_string(),
            file_id,
            path: files.map(|f| f.0.to_string()),
            nonce_path: files.map(|f| f.1.to_string()),
        })
    }

    fn range(offset: u64, data: &[u8]) -> ServerMessage {
        ServerMessage::Range(commy_wire::RangeFrame {
            file_id: 4,
            seq: 6,
            offset,
            data: data.to_vec(),
        })
    }

    /// Mutation misses: `open_remote`, `shared_write`, `shared_read`, `flush_shared` and
    /// `poll_shared_updates` only delegate, so a constant body skips the peer or changes the answer.
    #[tokio::test]
    async fn a_remote_service_opens_is_written_read_flushed_and_polled_through_the_session() {
        let (s, to, mut from) = peer().await;
        let fut = s.open_remote("svc");
        let drive = async {
            let ClientMessage::GetServiceFilePath(g) = sent(&mut from).await else {
                panic!("expected GetServiceFilePath");
            };
            to.send(offer(&g.request_id, 4, None)).unwrap();
            let ClientMessage::Resync(r) = sent(&mut from).await else {
                panic!("expected Resync");
            };
            to.send(range(0, &[1, 2, 3, 4])).unwrap();
            to.send(ServerMessage::ResyncDone(commy_wire::ResyncDone {
                request_id: r.request_id,
                file_id: 4,
                seq: 6,
                size: 4,
            }))
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert_eq!(res.unwrap(), 4);

        assert_eq!(s.shared_read("svc", 0, 4).await.unwrap(), [1, 2, 3, 4]);
        s.shared_write("svc", 1, &[9, 9]).await.unwrap();
        assert_eq!(s.shared_read("svc", 0, 4).await.unwrap(), [1, 9, 9, 4]);
        assert!(s.shared_write("svc", 3, &[1, 1]).await.is_err());

        let fut = s.flush_shared("svc");
        let drive = async {
            let ClientMessage::Range(f) = sent(&mut from).await else {
                panic!("expected a Range frame");
            };
            assert_eq!((f.file_id, f.offset, f.data), (4, 1, vec![9, 9]));
            let ClientMessage::FlushEnd(e) = sent(&mut from).await else {
                panic!("expected FlushEnd");
            };
            to.send(ServerMessage::FlushAck(commy_wire::FlushAck {
                request_id: e.request_id,
                file_id: 4,
                seq: 11,
            }))
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert_eq!(res.unwrap(), 11);

        assert!(
            !s.poll_shared_updates(Duration::from_millis(20))
                .await
                .unwrap(),
            "nothing arrived"
        );
        // Newer than the flush ack's seq (11), so it is applied, not dropped as stale.
        to.send(ServerMessage::Range(commy_wire::RangeFrame {
            file_id: 4,
            seq: 12,
            offset: 0,
            data: vec![5],
        }))
        .unwrap();
        assert!(s
            .poll_shared_updates(Duration::from_millis(200))
            .await
            .unwrap());
        assert_eq!(s.shared_read("svc", 0, 1).await.unwrap(), [5]);
    }

    #[tokio::test]
    async fn open_shared_maps_the_offered_file_and_returns_its_id() {
        let d = tempfile::tempdir().unwrap();
        let svc = d.path().join("svc.bin");
        let non = d.path().join("nonce");
        std::fs::write(&svc, [0u8; 4096]).unwrap();
        std::fs::write(&non, "n0nce\n").unwrap();
        let (svc, non) = (
            svc.to_string_lossy().into_owned(),
            non.to_string_lossy().into_owned(),
        );
        let (s, to, mut from) = peer().await;
        let fut = s.open_shared("svc");
        let drive = async {
            let ClientMessage::GetServiceFilePath(g) = sent(&mut from).await else {
                panic!("expected GetServiceFilePath");
            };
            to.send(offer(&g.request_id, 9, Some((&svc, &non))))
                .unwrap();
            let ClientMessage::ConfirmLocal(c) = sent(&mut from).await else {
                panic!("expected ConfirmLocal");
            };
            to.send(ServerMessage::ConfirmLocalAck(
                commy_wire::ConfirmLocalAck {
                    request_id: c.request_id,
                    file_id: 9,
                },
            ))
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert_eq!(res.unwrap(), Some(9));
        s.shared_write("svc", 0, &[1]).await.unwrap();
        assert_eq!(s.shared_read("svc", 0, 1).await.unwrap(), [1]);
    }

    #[tokio::test]
    async fn request_rotation_returns_the_rotation_id_through_the_session() {
        let (s, to, mut from) = peer().await;
        let fut = s.request_rotation("svc", commy_wire::RotateReason::Resize, Some(16384), None);
        let drive = async {
            let ClientMessage::RotateRequest(r) = sent(&mut from).await else {
                panic!("expected RotateRequest");
            };
            assert_eq!(r.service_id, "svc");
            assert_eq!(r.reason, commy_wire::RotateReason::Resize);
            assert_eq!((r.new_size, r.revoke_client_id), (Some(16384), None));
            to.send(ServerMessage::RotationAccepted(
                commy_wire::RotationAccepted {
                    request_id: r.request_id,
                    rotation_id: "rot-3".into(),
                },
            ))
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert_eq!(res.unwrap(), "rot-3");
    }

    #[tokio::test]
    async fn complete_rotation_for_a_service_that_is_not_mapped_is_refused() {
        let (s, _to, _from) = peer().await;
        let res = s
            .complete_rotation(&commy_wire::RotationCommit {
                rotation_id: "rot".into(),
                service_id: "nowhere".into(),
                reason: commy_wire::RotateReason::Resize,
                old_file_id: 5,
                new_file_id: 6,
                size: 4096,
            })
            .await;
        assert!(
            matches!(res, Err(crate::error::CommyError::NotFound(_))),
            "{res:?}"
        );
    }

    #[test]
    fn debug_names_the_tenant_and_client_id_and_not_the_url() {
        let client = Client::new("wss://test");
        let client_id = client.id().to_string();
        let s = Session::new(client, AuthContext::new("t_dbg".to_string(), vec![]));
        let text = format!("{s:?}");
        assert!(text.contains("t_dbg"), "{text}");
        assert!(text.contains(&client_id), "{text}");
        assert!(!text.contains("wss://test"), "the URL is not shown: {text}");
    }
}
