// SPDX-License-Identifier: MIT
//! Main Commy client for connecting to servers

use crate::audit::AuditPage;
use crate::auth::{AuthContext, AuthCredentials};
use crate::connection::{Connection, ConnectionState};
use crate::error::{CommyError, Result};
use crate::local_map::{LocalMap, LocalMapOutcome, NegotiatedFile};
use crate::message::{ClientMessage, ServerMessage};
use crate::service::Service;
use crate::session::Session;
use crate::shared_file::SharedFile;
use crate::state::{create_shared_state, SharedState};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use uuid::Uuid;

/// Something that happened to a mapped service, as seen by [`Session::poll_shared_events`].
#[derive(Debug)]
pub enum SharedEvent {
    /// Nothing relevant arrived in time.
    None,
    /// Another writer's changes were applied (ranges re-baselined or frames written).
    Updated,
    /// A resize drain barrier opened: call [`Session::drain_for_rotation`].
    RotationPending(commy_wire::RotationPending),
    /// Requester only: the new file is ready to fill (seen outside [`Session::drain_for_rotation`]).
    RotationPrepared(commy_wire::RotationPrepared),
    /// The new file is live: call [`Session::complete_rotation`].
    RotationCommit(commy_wire::RotationCommit),
    /// The rotation was abandoned: the old file stays live and writers may resume on it.
    RotationAborted(commy_wire::RotationAborted),
    /// Writes were lost. For `ROTATION_STRAGGLER`, `REVOKED` and unknown kinds the mapping has
    /// been dropped; `RESYNC_OVERWROTE` keeps it.
    Loss(commy_wire::Loss),
}

/// How a resize rotation ended for this client (or, for the requester, where it stands).
#[derive(Debug)]
pub enum RotationOutcome {
    /// The new file is live and mapped.
    Committed(commy_wire::RotationCommit),
    /// The rotation was abandoned; the old file is still mapped and writable.
    Aborted(commy_wire::RotationAborted),
    /// Requester only: fill the new file ([`Session::begin_fill`]) and finish or abort.
    Prepared(commy_wire::RotationPrepared),
}

/// The prepared file of a resize, being filled by the requester.
pub struct RotationFill {
    prepared: commy_wire::RotationPrepared,
    fill_ms: u64,
    target: FillTarget,
}

enum FillTarget {
    /// The prepared file mapped on this machine.
    Local(memmap2::MmapMut),
    /// A private buffer sent as range frames at the end.
    Remote(Vec<u8>),
}

impl RotationFill {
    /// Size of the new file in bytes.
    pub fn size(&self) -> u64 {
        self.prepared.size
    }

    /// Write `bytes` at `offset` in the new file (zero filled until written).
    pub fn write(&mut self, offset: u64, bytes: &[u8]) -> Result<()> {
        let out_of_bounds =
            || CommyError::InvalidOffset(format!("write at {offset} is outside the new file"));
        let end = offset
            .checked_add(bytes.len() as u64)
            .filter(|e| *e <= self.prepared.size)
            .ok_or_else(out_of_bounds)?;
        let buf: &mut [u8] = match &mut self.target {
            FillTarget::Local(m) => m,
            FillTarget::Remote(v) => v,
        };
        buf[offset as usize..end as usize].copy_from_slice(bytes);
        Ok(())
    }
}

/// Extra time after `deadline_ms` before a missing `RotationCommit` counts as a failed rotation.
const ROTATION_COMMIT_GRACE: Duration = Duration::from_secs(5);

/// Largest remote mirror accepted from a `Resync` (guards against a hostile or confused size).
const MAX_REMOTE_FILE_BYTES: usize = 1 << 30;

/// Main Commy client for interacting with a Commy server
#[derive(Clone)]
pub struct Client {
    /// Unique client identifier
    client_id: String,

    /// Server URL (WebSocket)
    server_url: String,

    /// Active WebSocket connection
    connection: Arc<RwLock<Option<Connection>>>,

    /// Shared client state
    state: SharedState,

    /// Maximum reconnection attempts
    max_reconnect_attempts: u32,

    /// PEM certificates to trust instead of the system roots (self-signed development servers)
    tls_root_pem: Option<Vec<u8>>,

    /// The TLS client certificate and key this client presents (`AuthCredentials::Mtls`)
    tls_identity: Option<Arc<crate::connection::ClientIdentity>>,

    /// Development servers: authenticate with exactly these scopes instead of administrator
    dev_scopes: Option<Vec<String>>,

    /// Current reconnection attempt
    reconnect_attempts: Arc<AtomicU64>,

    /// Services mapped locally (scan mode), by service id
    shared: Arc<RwLock<std::collections::HashMap<String, SharedFile>>>,

    /// Ids of calls that gave up waiting (newest last, bounded): a late reply that echoes one of
    /// them is not the answer to any later call.
    abandoned: Arc<std::sync::Mutex<std::collections::VecDeque<String>>>,
}

impl Client {
    /// Initialize a fully-configured client in one call
    ///
    /// This is the primary entry point. It:
    /// 1. Creates a new client
    /// 2. Connects to the server
    /// 3. Authenticates to the tenant
    ///
    /// Returns the [`Session`] for the tenant (its [`Session::client`] is the client).
    pub async fn initialize(
        server_url: impl Into<String>,
        tenant_id: impl Into<String>,
        credentials: AuthCredentials,
    ) -> Result<Session> {
        let client = Self::_new(server_url);
        client._connect_impl().await?;
        let auth = client
            ._authenticate_impl(&tenant_id.into(), credentials)
            .await?;
        Ok(Session::new(client, auth))
    }

    /// Create a new client (internal)
    #[inline]
    fn _new(server_url: impl Into<String>) -> Self {
        let client_id = Uuid::new_v4().to_string();

        Self {
            client_id: client_id.clone(),
            server_url: server_url.into(),
            connection: Arc::new(RwLock::new(None)),
            state: create_shared_state(client_id),
            max_reconnect_attempts: 5,
            tls_root_pem: None,
            tls_identity: None,
            dev_scopes: None,
            reconnect_attempts: Arc::new(AtomicU64::new(0)),
            shared: Arc::new(RwLock::new(std::collections::HashMap::new())),
            abandoned: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
        }
    }

    /// Trust exactly the PEM certificate(s) in `pem` instead of the system roots when connecting
    /// (a server with a self-signed certificate). Use it only for servers you control.
    pub fn with_tls_root_pem(mut self, pem: impl Into<Vec<u8>>) -> Self {
        self.tls_root_pem = Some(pem.into());
        self
    }

    /// Present the PEM certificate chain (leaf first) and PEM private key as this client's TLS
    /// client certificate when connecting. A server that asks for client authentication verifies
    /// it, and `AuthCredentials::Mtls` names it as the login. Call it before connecting: set after
    /// `connect()`, the live connection never presents it (reconnects do).
    pub fn with_tls_client_identity(
        mut self,
        cert_chain_pem: impl Into<Vec<u8>>,
        key_pem: impl Into<Vec<u8>>,
    ) -> Self {
        self.tls_identity = Some(Arc::new(crate::connection::ClientIdentity::new(
            cert_chain_pem,
            key_pem,
        )));
        self
    }

    /// Development servers only: authenticate with exactly `scopes` (`&[]` for none) instead of
    /// administrator, so this client holds no grant until an administrator gives it one. A
    /// production server ignores or refuses the request.
    pub fn with_dev_scopes(mut self, scopes: &[&str]) -> Self {
        self.dev_scopes = Some(scopes.iter().map(|s| s.to_string()).collect());
        self
    }

    /// Create a new client (public - for testing/special cases)
    pub fn new(server_url: impl Into<String>) -> Self {
        Self::_new(server_url)
    }

    /// Create a new client with custom ID
    pub fn with_id(server_url: impl Into<String>, client_id: impl Into<String>) -> Self {
        let client_id = client_id.into();

        Self {
            client_id: client_id.clone(),
            server_url: server_url.into(),
            connection: Arc::new(RwLock::new(None)),
            state: create_shared_state(client_id),
            max_reconnect_attempts: 5,
            tls_root_pem: None,
            tls_identity: None,
            dev_scopes: None,
            reconnect_attempts: Arc::new(AtomicU64::new(0)),
            shared: Arc::new(RwLock::new(std::collections::HashMap::new())),
            abandoned: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
        }
    }

    /// Get client ID
    pub fn id(&self) -> &str {
        &self.client_id
    }

    /// Get server URL
    pub fn server_url(&self) -> &str {
        &self.server_url
    }

    /// Connect to server (internal)
    #[inline]
    async fn _connect_impl(&self) -> Result<()> {
        let mut state = self.state.write().await;
        state.connection_state = ConnectionState::Connecting;
        drop(state);

        match Connection::new_with_tls(
            &self.server_url,
            self.tls_root_pem.as_deref(),
            self.tls_identity.as_deref(),
        )
        .await
        {
            Ok(conn) => {
                let mut state = self.state.write().await;
                state.connection_state = ConnectionState::Connected;
                state.session_id = Some(Uuid::new_v4().to_string());
                drop(state);

                let mut conn_guard = self.connection.write().await;
                *conn_guard = Some(conn);

                // Reset reconnection attempts on successful connection
                self.reconnect_attempts.store(0, Ordering::SeqCst);

                // WebSocket connection established - no Connect message needed
                // Authentication will be the first message sent

                Ok(())
            }
            Err(e) => {
                let mut state = self.state.write().await;
                state.connection_state = ConnectionState::Disconnected;
                Err(e)
            }
        }
    }

    /// Connect to server (public - for testing/special cases)
    pub async fn connect(&self) -> Result<()> {
        self._connect_impl().await
    }

    /// Authenticate to a tenant (internal)
    #[inline]
    async fn _authenticate_impl(
        &self,
        tenant_id: &str,
        credentials: AuthCredentials,
    ) -> Result<AuthContext> {
        if matches!(credentials, AuthCredentials::Mtls) && self.tls_identity.is_none() {
            return Err(CommyError::InvalidRequest(
                "Mtls credentials need a client certificate: call with_tls_client_identity before connecting"
                    .to_string(),
            ));
        }
        let request = commy_wire::Authenticate {
            request_id: Uuid::new_v4().to_string(),
            protocol_version: commy_wire::PROTOCOL_VERSION,
            tenant_id: tenant_id.to_string(),
            client_version: Some(env!("CARGO_PKG_VERSION").to_string()),
            client_id: Some(self.client_id.clone()),
            dev_scopes: self.dev_scopes.clone(),
            credentials: (&credentials).into(),
        };
        request
            .validate()
            .map_err(|e| CommyError::InvalidRequest(e.to_string()))?;
        let request_id = request.request_id.clone();
        self.send_message(ClientMessage::Authenticate(request))
            .await?;

        // Wait for the authentication result that names this request
        let guard = self.connection.read().await;
        let Some(conn) = guard.as_ref() else {
            return Err(CommyError::ConnectionLost(
                "Connection not established".to_string(),
            ));
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            match tokio::time::timeout_at(deadline, conn.recv()).await {
                Ok(Ok(Some(ServerMessage::AuthenticationResult(r))))
                    if r.request_id == request_id =>
                {
                    if !r.success {
                        return Err(CommyError::AuthenticationFailed(auth_refusal(
                            &r.message,
                            tenant_id,
                            &credentials,
                        )));
                    }
                    let auth_context =
                        AuthContext::new(tenant_id.to_string(), r.permissions.unwrap_or_default());
                    let mut state = self.state.write().await;
                    state.connection_state = ConnectionState::Authenticated;
                    state.add_auth_context(tenant_id.to_string(), auth_context.clone());
                    return Ok(auth_context);
                }
                Ok(Ok(Some(ServerMessage::Error {
                    code,
                    request_id: erid,
                    ..
                }))) if erid.as_deref().is_none_or(|e| e == request_id) => {
                    return Err(CommyError::from(code))
                }
                Ok(Ok(Some(_))) => continue,
                Ok(Ok(None)) | Ok(Err(_)) => {
                    return Err(CommyError::ConnectionLost(
                        "Connection closed during authenticate".to_string(),
                    ))
                }
                Err(_) => return Err(CommyError::Timeout),
            }
        }
    }

    /// Authenticate to a tenant and return the [`Session`] for it.
    ///
    /// Every operation that needs an authenticated connection is a method on the returned
    /// session. Authenticating again (another tenant, or the same one) returns another session on
    /// the same connection.
    pub async fn authenticate(
        &self,
        tenant_id: impl Into<String>,
        credentials: AuthCredentials,
    ) -> Result<Session> {
        let auth = self.authenticate_context(tenant_id, credentials).await?;
        Ok(Session::new(self.clone(), auth))
    }

    /// Authenticate and return the raw [`AuthContext`] (no session).
    pub(crate) async fn authenticate_context(
        &self,
        tenant_id: impl Into<String>,
        credentials: AuthCredentials,
    ) -> Result<AuthContext> {
        self._authenticate_impl(&tenant_id.into(), credentials)
            .await
    }

    /// Create a new service in a tenant
    ///
    /// Returns the service ID on success. Returns error if:
    /// - Not authenticated to the tenant
    /// - Service already exists
    /// - Insufficient permissions (need create_service permission)
    pub(crate) async fn create_service(
        &self,
        tenant_id: &str,
        service_name: &str,
        size: u64,
    ) -> Result<String> {
        let state = self.state.read().await;
        if !state.is_authenticated_to(tenant_id) {
            return Err(CommyError::PermissionDenied(format!(
                "Not authenticated to tenant: {}",
                tenant_id
            )));
        }
        drop(state);

        let id = Uuid::new_v4().to_string();
        self.send_message(ClientMessage::CreateService {
            tenant_id: tenant_id.to_string(),
            service_name: service_name.to_string(),
            size,
            request_id: Some(id.clone()),
        })
        .await?;

        self.await_reply("create_service", &id, CALL_WAIT, |m| match m {
            ServerMessage::Service {
                service_id,
                service_name: n,
                tenant_id: t,
                request_id: r,
                ..
            } if is_reply(r, &id, || n == service_name && t == tenant_id) => {
                Some(Ok(service_id.clone()))
            }
            ServerMessage::Error {
                code,
                request_id: r,
                ..
            } if is_reply(r, &id, || true) => Some(Err(CommyError::from(*code))),
            _ => None,
        })
        .await
    }

    /// Get an existing service from a tenant (read-only, no side effects)
    ///
    /// Returns error if:
    /// - Not authenticated to the tenant
    /// - Service does not exist (NotFound error)
    /// - Insufficient permissions (need read_service permission)
    pub(crate) async fn get_service(&self, tenant_id: &str, service_name: &str) -> Result<Service> {
        let state = self.state.read().await;
        if !state.is_authenticated_to(tenant_id) {
            return Err(CommyError::PermissionDenied(format!(
                "Not authenticated to tenant: {}",
                tenant_id
            )));
        }
        drop(state);

        let id = Uuid::new_v4().to_string();
        self.send_message(ClientMessage::GetService {
            tenant_id: tenant_id.to_string(),
            service_name: service_name.to_string(),
            request_id: Some(id.clone()),
        })
        .await?;

        self.await_reply("get_service", &id, CALL_WAIT, |m| match m {
            ServerMessage::Service {
                service_id,
                service_name: n,
                tenant_id: t,
                file_path,
                request_id: r,
                ..
            } if is_reply(r, &id, || n == service_name && t == tenant_id) => Some(Ok(
                Service::new(service_id.clone(), n.clone(), t.clone(), file_path.clone()),
            )),
            ServerMessage::Error {
                code,
                request_id: r,
                ..
            } if is_reply(r, &id, || true) => Some(Err(CommyError::from(*code))),
            _ => None,
        })
        .await
    }

    /// Delete a service from a tenant
    ///
    /// Returns error if:
    /// - Not authenticated to the tenant
    /// - Service does not exist
    /// - Insufficient permissions (need delete_service permission, typically admin)
    pub(crate) async fn delete_service(&self, tenant_id: &str, service_name: &str) -> Result<()> {
        let state = self.state.read().await;
        if !state.is_authenticated_to(tenant_id) {
            return Err(CommyError::PermissionDenied(format!(
                "Not authenticated to tenant: {}",
                tenant_id
            )));
        }
        drop(state);

        self.delete_service_waiting(tenant_id, service_name, CALL_WAIT)
            .await
    }

    async fn delete_service_waiting(
        &self,
        tenant_id: &str,
        service_name: &str,
        wait: Duration,
    ) -> Result<()> {
        let id = Uuid::new_v4().to_string();
        self.send_message(ClientMessage::DeleteService {
            tenant_id: tenant_id.to_string(),
            service_name: service_name.to_string(),
            request_id: Some(id.clone()),
        })
        .await?;
        self.await_result("delete_service", &id, wait).await
    }

    /// Create a new tenant (admin operation)
    ///
    /// Requires admin credentials or special permissions to create tenants.
    /// Returns the tenant ID on success.
    ///
    /// Returns error if:
    /// - Not connected to server
    /// - Tenant already exists
    /// - Insufficient permissions (need admin role)
    pub(crate) async fn create_tenant(&self, tenant_id: &str, tenant_name: &str) -> Result<String> {
        self.require_session().await?;

        let id = Uuid::new_v4().to_string();
        self.send_message(ClientMessage::CreateTenant {
            tenant_id: tenant_id.to_string(),
            tenant_name: tenant_name.to_string(),
            request_id: Some(id.clone()),
        })
        .await?;

        self.await_reply("create_tenant", &id, CALL_WAIT, |m| match m {
            ServerMessage::TenantResult {
                success,
                tenant_id: returned_id,
                message,
                request_id: r,
            } if is_reply(r, &id, || returned_id == tenant_id) => Some(if *success {
                Ok(returned_id.clone())
            } else {
                Err(CommyError::PermissionDenied(message.clone()))
            }),
            ServerMessage::Error {
                code,
                request_id: r,
                ..
            } if is_reply(r, &id, || true) => Some(Err(CommyError::from(*code))),
            _ => None,
        })
        .await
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
    pub(crate) async fn delete_tenant(&self, tenant_id: &str) -> Result<()> {
        self.require_session().await?;

        let id = Uuid::new_v4().to_string();
        self.send_message(ClientMessage::DeleteTenant {
            tenant_id: tenant_id.to_string(),
            request_id: Some(id.clone()),
        })
        .await?;
        self.await_result("delete_tenant", &id, CALL_WAIT).await
    }

    /// Send heartbeat to server
    pub async fn heartbeat(&self) -> Result<()> {
        let id = Uuid::new_v4().to_string();
        self.send_message(ClientMessage::Heartbeat {
            client_id: self.client_id.clone(),
            request_id: Some(id.clone()),
        })
        .await?;

        // Wait for this heartbeat's answer; not receiving one is not a failure.
        let conn = self.connection.read().await;
        if let Some(conn) = &*conn {
            let _ = recv_matching(conn, CALL_WAIT, |m| match m {
                ServerMessage::Heartbeat { request_id: r, .. } if is_reply(r, &id, || true) => {
                    Some(Ok(()))
                }
                _ => None,
            })
            .await;
        }
        drop(conn);

        let mut state = self.state.write().await;
        state.touch();

        Ok(())
    }

    /// Disconnect from server
    pub async fn disconnect(&self) -> Result<()> {
        self.send_message(ClientMessage::Disconnect {
            client_id: self.client_id.clone(),
        })
        .await?;

        let mut conn_guard = self.connection.write().await;
        *conn_guard = None;

        let mut state = self.state.write().await;
        state.reset();

        Ok(())
    }

    /// Check if connected
    pub async fn is_connected(&self) -> bool {
        self.connection.read().await.is_some()
    }

    /// Get current connection state
    pub async fn connection_state(&self) -> ConnectionState {
        let state = self.state.read().await;
        state.connection_state
    }

    /// Refuse an operation that needs a session when no tenant is authenticated, before anything
    /// is sent. (The server answers `UNAUTHENTICATED` to these too; this saves the round trip and
    /// the reply-queue slot.) `heartbeat` is exempt, as it is on the server.
    async fn require_session(&self) -> Result<()> {
        if self.state.read().await.authenticated_tenants().is_empty() {
            return Err(CommyError::PermissionDenied(
                "Not authenticated: call authenticate first".to_string(),
            ));
        }
        Ok(())
    }

    /// Get authenticated tenants
    pub async fn authenticated_tenants(&self) -> Vec<String> {
        let state = self.state.read().await;
        state
            .authenticated_tenants()
            .into_iter()
            .map(|s| s.to_string())
            .collect()
    }

    /// Check if authenticated to tenant
    pub async fn is_authenticated_to(&self, tenant_id: &str) -> bool {
        let state = self.state.read().await;
        state.is_authenticated_to(tenant_id)
    }

    /// Get idle time in seconds
    pub async fn idle_seconds(&self) -> u64 {
        let state = self.state.read().await;
        state.idle_seconds()
    }

    /// Wait for the reply `pick` accepts to the call `id`; on a timeout the id is remembered as
    /// abandoned, so a late reply that echoes it is not taken for the answer to a later call.
    async fn await_reply<T>(
        &self,
        call: &str,
        id: &str,
        wait: Duration,
        pick: impl FnMut(&ServerMessage) -> Option<Result<T>>,
    ) -> Result<T> {
        let conn = self.connection.read().await;
        let Some(conn) = &*conn else {
            return Err(CommyError::ConnectionLost(format!(
                "Connection lost during {call}"
            )));
        };
        let r = recv_matching(conn, wait, pick).await;
        if matches!(r, Err(CommyError::Timeout)) {
            self.abandon(id);
        }
        r
    }

    /// Wait for the `Result` of call `id`. A `Result` that echoes another id is skipped when that
    /// id is one of this client's abandoned calls; any other id is taken as the answer, because a
    /// server older than commy 0.27.14 puts a random id there.
    async fn await_result(&self, call: &str, id: &str, wait: Duration) -> Result<()> {
        self.await_reply(call, id, wait, |m| match m {
            ServerMessage::Result {
                request_id: r,
                success,
                message,
            } if r == id || !self.is_abandoned(r) => Some(if *success {
                Ok(())
            } else {
                Err(CommyError::PermissionDenied(message.clone()))
            }),
            ServerMessage::Error {
                code,
                request_id: r,
                ..
            } if is_reply(r, id, || true) => Some(Err(CommyError::from(*code))),
            _ => None,
        })
        .await
    }

    fn abandon(&self, id: &str) {
        if let Ok(mut q) = self.abandoned.lock() {
            if q.len() >= 64 {
                q.pop_front();
            }
            q.push_back(id.to_string());
        }
    }

    fn is_abandoned(&self, id: &str) -> bool {
        self.abandoned
            .lock()
            .map(|q| q.iter().any(|a| a == id))
            .unwrap_or(false)
    }

    /// Send a message to server with automatic reconnection
    async fn send_message(&self, msg: ClientMessage) -> Result<()> {
        // Try sending the message
        let result = self.send_message_once(msg.clone()).await;

        // If connection was lost, attempt reconnection
        if let Err(CommyError::ConnectionLost(_)) = result {
            let current_attempts = self.reconnect_attempts.fetch_add(1, Ordering::SeqCst);

            if current_attempts < self.max_reconnect_attempts as u64 {
                // Exponential backoff: 1s, 2s, 4s, 8s, 16s
                let delay = Duration::from_secs(2_u64.pow(current_attempts as u32).min(16));
                tokio::time::sleep(delay).await;

                // Attempt to reconnect
                if let Ok(()) = self._connect_impl().await {
                    // Retry the message after reconnection
                    return self.send_message_once(msg).await;
                }
            }

            return Err(CommyError::ConnectionLost(format!(
                "Connection lost after {} reconnection attempts",
                current_attempts + 1
            )));
        }

        result
    }

    /// Send a message without reconnection logic (internal)
    async fn send_message_once(&self, msg: ClientMessage) -> Result<()> {
        let conn_guard = self.connection.read().await;
        if let Some(conn) = conn_guard.as_ref() {
            conn.send(msg).await?;

            let mut state = self.state.write().await;
            state.touch();

            Ok(())
        } else {
            Err(CommyError::ConnectionLost(
                "Connection not established".to_string(),
            ))
        }
    }

    /// Ask the server whether `service_id` may be mapped locally and, if it is offered and the
    /// nonce checks out, return the confirmed mapping. Any failure after the offer (unopenable
    /// file, bad nonce file, no ack) returns `local: None`: the caller stays on WSS ranges.
    ///
    /// While waiting, messages that do not carry this call's `request_id` are discarded.
    pub(crate) async fn negotiate_local(&self, service_id: &str) -> Result<NegotiatedFile> {
        self.negotiate_local_with_timeout(service_id, Duration::from_secs(10), true)
            .await
    }

    /// `confirm`: take up a local mapping if one is offered. A caller that only wants the file id
    /// (a remote mirror) passes `false`: confirming would make the server treat it as a local
    /// mapper, which sends `RangesChanged` and has its range frames refused.
    async fn negotiate_local_with_timeout(
        &self,
        service_id: &str,
        wait: Duration,
        confirm: bool,
    ) -> Result<NegotiatedFile> {
        let guard = self.connection.read().await;
        let Some(conn) = guard.as_ref() else {
            return Err(CommyError::ConnectionLost(
                "Connection lost during negotiate_local".to_string(),
            ));
        };

        let request_id = Uuid::new_v4().to_string();
        conn.send(ClientMessage::GetServiceFilePath(
            commy_wire::GetServiceFilePath {
                request_id: request_id.clone(),
                service_id: service_id.to_string(),
            },
        ))
        .await?;

        let deadline = tokio::time::Instant::now() + wait;
        let offer = loop {
            match tokio::time::timeout_at(deadline, conn.recv()).await {
                Ok(Ok(Some(ServerMessage::ServiceFilePath(o)))) if o.request_id == request_id => {
                    break o
                }
                Ok(Ok(Some(ServerMessage::Error {
                    code,
                    request_id: erid,
                    ..
                }))) if erid.as_deref().is_none_or(|e| e == request_id) => {
                    return Err(CommyError::from(code))
                }
                Ok(Ok(Some(m))) => {
                    // Not this call's reply: a push is kept for `poll_shared_events`.
                    if m.is_push() {
                        conn.keep(m);
                    }
                    continue;
                }
                Ok(Ok(None)) | Ok(Err(_)) => {
                    return Err(CommyError::ConnectionLost(
                        "Connection closed during negotiate_local".to_string(),
                    ))
                }
                Err(_) => return Err(CommyError::Timeout),
            }
        };

        let stay_on_wss = NegotiatedFile {
            file_id: offer.file_id,
            local: None,
        };
        if !confirm {
            return Ok(stay_on_wss);
        }
        let map = match LocalMap::from_offer(
            offer.path.as_deref().map(std::path::Path::new),
            offer.nonce_path.as_deref().map(std::path::Path::new),
        ) {
            LocalMapOutcome::Local(m) => *m,
            LocalMapOutcome::Fallback(_) => return Ok(stay_on_wss),
        };

        let confirm_id = Uuid::new_v4().to_string();
        conn.send(ClientMessage::ConfirmLocal(commy_wire::ConfirmLocal {
            request_id: confirm_id.clone(),
            file_id: offer.file_id,
            nonce: map.nonce().expose().clone(),
        }))
        .await?;

        loop {
            match tokio::time::timeout_at(deadline, conn.recv()).await {
                Ok(Ok(Some(ServerMessage::ConfirmLocalAck(a)))) if a.request_id == confirm_id => {
                    return Ok(NegotiatedFile {
                        file_id: offer.file_id,
                        local: Some(map),
                    })
                }
                // A refusal (wrong nonce, rate limit) or silence: stay on WSS ranges.
                Ok(Ok(Some(ServerMessage::Error {
                    request_id: erid, ..
                }))) if erid.as_deref().is_none_or(|e| e == confirm_id) => return Ok(stay_on_wss),
                Err(_) => return Ok(stay_on_wss),
                Ok(Ok(Some(m))) => {
                    // Not this call's reply: a push is kept for `poll_shared_events`.
                    if m.is_push() {
                        conn.keep(m);
                    }
                    continue;
                }
                Ok(Ok(None)) | Ok(Err(_)) => {
                    return Err(CommyError::ConnectionLost(
                        "Connection closed during negotiate_local".to_string(),
                    ))
                }
            }
        }
    }

    /// Map `service_id` locally when the server offers it (see [`Client::negotiate_local`]) and
    /// start tracking it in scan mode. Returns the file id when local mode is active, `None` when
    /// the service stays on WSS ranges.
    pub(crate) async fn open_shared(&self, service_id: &str) -> Result<Option<u32>> {
        let negotiated = self.negotiate_local(service_id).await?;
        let Some(map) = negotiated.local else {
            return Ok(None);
        };
        let file_id = negotiated.file_id;
        self.shared
            .write()
            .await
            .insert(service_id.to_string(), SharedFile::new(map, file_id));
        Ok(Some(file_id))
    }

    /// Trap writes to a locally mapped service instead of scanning every page at flush
    /// ([`SharedFile::arm_trap`]); `pool_pages / 2` pages are trapped. Opt-in.
    ///
    /// # Safety
    /// While armed, no thread may block `SIGSEGV`/`SIGBUS` while writing the mapping (Unix), and
    /// nothing may read from the OS into it.
    pub(crate) async unsafe fn arm_shared_trap(
        &self,
        service_id: &str,
        pool_pages: usize,
    ) -> Result<()> {
        let mut shared = self.shared.write().await;
        let file = shared.get_mut(service_id).ok_or_else(|| {
            CommyError::NotFound(format!("service {service_id} is not mapped locally"))
        })?;
        // SAFETY: the caller upholds the contract above.
        unsafe { file.arm_trap(pool_pages) }
            .map_err(|e| CommyError::InvalidState(format!("write trap not armed: {e:?}")))
    }

    /// Write into a locally mapped service. Nothing is sent until [`Client::flush_shared`].
    pub(crate) async fn shared_write(
        &self,
        service_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<()> {
        let mut shared = self.shared.write().await;
        let file = shared.get_mut(service_id).ok_or_else(|| {
            CommyError::NotFound(format!("service {service_id} is not mapped locally"))
        })?;
        file.write_range(offset, bytes).map_err(|e| match e {
            crate::shared_file::WriteError::Draining => {
                CommyError::InvalidState("a rotation is draining this service".to_string())
            }
            crate::shared_file::WriteError::OutOfBounds => {
                CommyError::InvalidOffset(format!("write at {offset} is outside the file"))
            }
        })
    }

    /// Copy `len` bytes at `offset` out of a mapped or remote-mirrored service.
    pub(crate) async fn shared_read(
        &self,
        service_id: &str,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>> {
        let shared = self.shared.read().await;
        let file = shared
            .get(service_id)
            .ok_or_else(|| CommyError::NotFound(format!("service {service_id} is not open")))?;
        let out_of_bounds =
            || CommyError::InvalidOffset(format!("read at {offset}+{len} is outside the file"));
        let end = offset.checked_add(len).ok_or_else(out_of_bounds)?;
        file.view()
            .get(offset as usize..end as usize)
            .map(<[u8]>::to_vec)
            .ok_or_else(out_of_bounds)
    }

    /// Report what changed in a locally mapped service to the server, one `RangesChanged` per
    /// batch of up to 1024 ranges, each answered by a `FlushAck`. Returns the highest `seq` seen.
    pub(crate) async fn flush_shared(&self, service_id: &str) -> Result<u64> {
        self.flush_shared_with_timeout(service_id, Duration::from_secs(10))
            .await
    }

    async fn flush_shared_with_timeout(&self, service_id: &str, wait: Duration) -> Result<u64> {
        // Local mode sends ranges only; remote mode sends the changed bytes as range frames
        // followed by a FlushEnd.
        let (file_id, batches, frames) = {
            let mut shared = self.shared.write().await;
            let file = shared.get_mut(service_id).ok_or_else(|| {
                CommyError::NotFound(format!("service {service_id} is not mapped locally"))
            })?;
            if file.is_local() {
                (file.file_id(), file.commit_local(), Vec::new())
            } else {
                (file.file_id(), Vec::new(), file.commit())
            }
        };
        let guard = self.connection.read().await;
        let Some(conn) = guard.as_ref() else {
            return Err(CommyError::ConnectionLost(
                "Connection lost during flush_shared".to_string(),
            ));
        };
        let mut seq = 0;
        for ranges in batches {
            let request_id = Uuid::new_v4().to_string();
            conn.send(ClientMessage::RangesChanged(commy_wire::RangesChanged {
                request_id: request_id.clone(),
                file_id,
                ranges,
            }))
            .await?;
            seq = seq.max(
                self.await_flush_ack(conn, service_id, &request_id, wait)
                    .await?,
            );
        }
        if !frames.is_empty() {
            for frame in frames {
                conn.send(ClientMessage::Range(frame)).await?;
            }
            let request_id = Uuid::new_v4().to_string();
            conn.send(ClientMessage::FlushEnd(commy_wire::FlushEnd {
                request_id: request_id.clone(),
                file_id,
            }))
            .await?;
            seq = seq.max(
                self.await_flush_ack(conn, service_id, &request_id, wait)
                    .await?,
            );
        }
        Ok(seq)
    }

    /// Wait for the `FlushAck` of `request_id`, applying any update that arrives meanwhile.
    async fn await_flush_ack(
        &self,
        conn: &Connection,
        service_id: &str,
        request_id: &str,
        wait: Duration,
    ) -> Result<u64> {
        let deadline = tokio::time::Instant::now() + wait;
        let acked = loop {
            match tokio::time::timeout_at(deadline, conn.recv()).await {
                Ok(Ok(Some(ServerMessage::FlushAck(a)))) if a.request_id == request_id => {
                    break a.seq
                }
                Ok(Ok(Some(ServerMessage::Error {
                    code,
                    request_id: erid,
                    ..
                }))) if erid.as_deref().is_none_or(|e| e == request_id) => {
                    return Err(CommyError::from(code))
                }
                Ok(Ok(Some(ServerMessage::RangesUpdated(u)))) => {
                    if let Some(f) = self.shared.write().await.get_mut(service_id) {
                        // The count of re-baselined ranges is not needed while a call waits.
                        let _ = f.on_ranges_updated(&u);
                    }
                }
                Ok(Ok(Some(ServerMessage::Range(frame)))) => {
                    if let Some(f) = self.shared.write().await.get_mut(service_id) {
                        let _ = f.apply_inbound(&frame);
                    }
                }
                Ok(Ok(Some(m))) => {
                    // Not this call's reply: a push is kept for `poll_shared_events`.
                    if m.is_push() {
                        conn.keep(m);
                    }
                    continue;
                }
                Ok(Ok(None)) | Ok(Err(_)) => {
                    return Err(CommyError::ConnectionLost(
                        "Connection closed during flush_shared".to_string(),
                    ))
                }
                Err(_) => return Err(CommyError::Timeout),
            }
        };
        if let Some(f) = self.shared.write().await.get_mut(service_id) {
            f.on_flush_ack(acked);
        }
        Ok(acked)
    }

    /// Remote mode: fetch the whole file with `Resync` and keep a private copy that range frames
    /// keep current. Use when [`Client::open_shared`] returns `None` (no local mapping offered).
    /// Returns the file id.
    pub(crate) async fn open_remote(&self, service_id: &str) -> Result<u32> {
        self.open_remote_with_timeout(service_id, Duration::from_secs(10))
            .await
    }

    async fn open_remote_with_timeout(&self, service_id: &str, wait: Duration) -> Result<u32> {
        // The offer carries the file id; a local mapping offered is neither opened nor confirmed.
        let file_id = self
            .negotiate_local_with_timeout(service_id, wait, false)
            .await?
            .file_id;
        let guard = self.connection.read().await;
        let Some(conn) = guard.as_ref() else {
            return Err(CommyError::ConnectionLost(
                "Connection lost during open_remote".to_string(),
            ));
        };
        let request_id = Uuid::new_v4().to_string();
        conn.send(ClientMessage::Resync(commy_wire::Resync {
            request_id: request_id.clone(),
            file_id,
        }))
        .await?;
        let deadline = tokio::time::Instant::now() + wait;
        let mut frames = Vec::new();
        let done = loop {
            match tokio::time::timeout_at(deadline, conn.recv()).await {
                Ok(Ok(Some(ServerMessage::Range(f)))) if f.file_id == file_id => frames.push(f),
                Ok(Ok(Some(ServerMessage::ResyncDone(d)))) if d.request_id == request_id => {
                    break d
                }
                Ok(Ok(Some(ServerMessage::Error {
                    code,
                    request_id: erid,
                    ..
                }))) if erid.as_deref().is_none_or(|e| e == request_id) => {
                    return Err(CommyError::from(code))
                }
                Ok(Ok(Some(m))) => {
                    // Not this call's reply: a push is kept for `poll_shared_events`.
                    if m.is_push() {
                        conn.keep(m);
                    }
                    continue;
                }
                Ok(Ok(None)) | Ok(Err(_)) => {
                    return Err(CommyError::ConnectionLost(
                        "Connection closed during open_remote".to_string(),
                    ))
                }
                Err(_) => return Err(CommyError::Timeout),
            }
        };
        let size = usize::try_from(done.size)
            .ok()
            .filter(|n| *n <= MAX_REMOTE_FILE_BYTES)
            .ok_or_else(|| {
                CommyError::InvalidMessage(format!("resync size {} is not acceptable", done.size))
            })?;
        let mut bytes = vec![0u8; size];
        for f in &frames {
            let end = usize::try_from(f.offset)
                .ok()
                .and_then(|o| o.checked_add(f.data.len()).map(|e| (o, e)))
                .filter(|(_, e)| *e <= size)
                .ok_or_else(|| {
                    CommyError::InvalidMessage("resync frame outside the file".to_string())
                })?;
            bytes[end.0..end.1].copy_from_slice(&f.data);
        }
        self.shared.write().await.insert(
            service_id.to_string(),
            SharedFile::from_snapshot(bytes, file_id, done.seq),
        );
        Ok(file_id)
    }

    /// Wait up to `wait` for one server message and, if it is a `RangesUpdated` or range frame for
    /// a mapped service, apply it so it is not reported as a local change. Returns `true` when an
    /// update was applied. Other messages are discarded; use [`Client::poll_shared_events`] to see
    /// rotation and loss events.
    pub(crate) async fn poll_shared_updates(&self, wait: Duration) -> Result<bool> {
        Ok(matches!(
            self.poll_shared_events(wait).await?,
            SharedEvent::Updated
        ))
    }

    /// Like [`Client::poll_shared_updates`], but also reports rotation and loss events.
    pub(crate) async fn poll_shared_events(&self, wait: Duration) -> Result<SharedEvent> {
        let guard = self.connection.read().await;
        let Some(conn) = guard.as_ref() else {
            return Err(CommyError::ConnectionLost(
                "Connection lost during poll_shared_events".to_string(),
            ));
        };
        // Pushes a call kept while it waited are older than anything still in the queue.
        let msg = match conn.take_kept() {
            Some(m) => m,
            None => match tokio::time::timeout(wait, conn.recv()).await {
                Ok(Ok(Some(m))) => m,
                Ok(Ok(None)) | Ok(Err(_)) => {
                    return Err(CommyError::ConnectionLost(
                        "Connection closed during poll_shared_events".to_string(),
                    ))
                }
                Err(_) => return Ok(SharedEvent::None),
            },
        };
        drop(guard);
        Ok(self.apply_event(msg).await)
    }

    async fn apply_event(&self, msg: ServerMessage) -> SharedEvent {
        match msg {
            ServerMessage::RangesUpdated(u) => {
                let mut shared = self.shared.write().await;
                let n: usize = shared.values_mut().map(|f| f.on_ranges_updated(&u)).sum();
                if n > 0 {
                    SharedEvent::Updated
                } else {
                    SharedEvent::None
                }
            }
            ServerMessage::Range(frame) => {
                let mut shared = self.shared.write().await;
                let applied = shared
                    .values_mut()
                    .any(|f| f.apply_inbound(&frame) == Ok(crate::shared_file::Applied::Applied));
                if applied {
                    SharedEvent::Updated
                } else {
                    SharedEvent::None
                }
            }
            ServerMessage::RotationPending(p) => SharedEvent::RotationPending(p),
            ServerMessage::RotationPrepared(p) => SharedEvent::RotationPrepared(p),
            ServerMessage::RotationCommit(c) => SharedEvent::RotationCommit(c),
            ServerMessage::RotationAborted(a) => SharedEvent::RotationAborted(a),
            ServerMessage::Loss(l) => {
                if l.kind != commy_wire::LossKind::ResyncOverwrote {
                    let mut shared = self.shared.write().await;
                    if shared.get(&l.service_id).map(SharedFile::file_id) == Some(l.file_id) {
                        shared.remove(&l.service_id);
                    }
                }
                SharedEvent::Loss(l)
            }
            _ => SharedEvent::None,
        }
    }

    /// Give `client_id` permissions (`tenant:read|write|admin`, `service:read|write|admin|resize`),
    /// tenant-wide or, with `service_id`, on that service. The caller needs admin rights there.
    pub(crate) async fn grant(
        &self,
        client_id: &str,
        service_id: Option<&str>,
        permissions: &[&str],
    ) -> Result<()> {
        let req = commy_wire::Grant {
            request_id: Uuid::new_v4().to_string(),
            client_id: client_id.to_string(),
            service_id: service_id.map(str::to_string),
            permissions: permissions.iter().map(|p| p.to_string()).collect(),
        };
        req.validate()
            .map_err(|e| CommyError::InvalidRequest(e.to_string()))?;
        let id = req.request_id.clone();
        self.grant_round_trip(ClientMessage::Grant(req), &id)
            .await
            .map(|_| ())
    }

    /// Take `permissions` from `client_id`. With `service_id` and no permissions, the client is
    /// removed from that service: it gets `Loss{REVOKED}` and the file rotates (see
    /// [`Client::complete_rotation`]).
    pub(crate) async fn revoke(
        &self,
        client_id: &str,
        service_id: Option<&str>,
        permissions: &[&str],
    ) -> Result<()> {
        let req = commy_wire::Revoke {
            request_id: Uuid::new_v4().to_string(),
            client_id: client_id.to_string(),
            service_id: service_id.map(str::to_string),
            permissions: permissions.iter().map(|p| p.to_string()).collect(),
        };
        req.validate()
            .map_err(|e| CommyError::InvalidRequest(e.to_string()))?;
        let id = req.request_id.clone();
        self.grant_round_trip(ClientMessage::Revoke(req), &id)
            .await
            .map(|_| ())
    }

    /// List grants, optionally only those of one client and/or one service.
    pub(crate) async fn list_grants(
        &self,
        client_id: Option<&str>,
        service_id: Option<&str>,
    ) -> Result<Vec<commy_wire::GrantEntry>> {
        let id = Uuid::new_v4().to_string();
        let msg = ClientMessage::ListGrants(commy_wire::ListGrants {
            request_id: id.clone(),
            client_id: client_id.map(str::to_string),
            service_id: service_id.map(str::to_string),
        });
        match self.grant_round_trip(msg, &id).await? {
            ServerMessage::Grants(g) => Ok(g.entries),
            _ => unreachable!("grant_round_trip returns only GrantAck or Grants"),
        }
    }

    /// Read one page of the tenant's audit events (`ReadAudit`), oldest first, with `seq` greater
    /// than `after`. Every entry is recomputed with `commy_wire::verify_audit_entry` for `tenant_id`
    /// before it is returned; an entry that does not verify, or names a hash formula this library
    /// does not know, fails the whole page rather than being skipped.
    pub(crate) async fn read_audit(
        &self,
        tenant_id: &str,
        after: Option<u64>,
        limit: Option<u32>,
    ) -> Result<AuditPage> {
        let req = commy_wire::ReadAudit {
            request_id: Uuid::new_v4().to_string(),
            after,
            limit,
        };
        req.validate()
            .map_err(|e| CommyError::InvalidRequest(e.to_string()))?;
        let id = req.request_id.clone();
        match self
            .grant_round_trip(ClientMessage::ReadAudit(req), &id)
            .await?
        {
            ServerMessage::AuditEvents(a) => AuditPage::from_reply(a, tenant_id, after),
            other => Err(CommyError::InvalidMessage(format!(
                "the server answered ReadAudit with a different reply type: {other:?}"
            ))),
        }
    }

    /// Open (`true`) or close (`false`) a service to local memory mapping. Closed by default: until
    /// an administrator opens it, [`Client::open_shared`] gets no path and stays on WSS ranges.
    /// Needs `service:admin` on the service. Closing stops future offers; existing mappings end at
    /// the next rotation. Returns the state the server confirms.
    pub(crate) async fn set_local_mapping(&self, service_id: &str, enabled: bool) -> Result<bool> {
        let id = Uuid::new_v4().to_string();
        let msg = ClientMessage::SetLocalMapping(commy_wire::SetLocalMapping {
            request_id: id.clone(),
            service_id: service_id.to_string(),
            enabled,
        });
        match self.grant_round_trip(msg, &id).await? {
            ServerMessage::LocalMappingAck(a) => Ok(a.enabled),
            _ => unreachable!("grant_round_trip returns only the acks it waits for"),
        }
    }

    /// Send a grant-family request and wait for the reply carrying its `request_id`.
    async fn grant_round_trip(
        &self,
        msg: ClientMessage,
        request_id: &str,
    ) -> Result<ServerMessage> {
        let guard = self.connection.read().await;
        let Some(conn) = guard.as_ref() else {
            return Err(CommyError::ConnectionLost(
                "Connection lost during a grant request".to_string(),
            ));
        };
        conn.send(msg).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            match tokio::time::timeout_at(deadline, conn.recv()).await {
                Ok(Ok(Some(reply @ ServerMessage::GrantAck(_)))) if matches!(&reply, ServerMessage::GrantAck(a) if a.request_id == request_id) => {
                    return Ok(reply)
                }
                Ok(Ok(Some(reply @ ServerMessage::Grants(_)))) if matches!(&reply, ServerMessage::Grants(g) if g.request_id == request_id) => {
                    return Ok(reply)
                }
                Ok(Ok(Some(reply @ ServerMessage::AuditEvents(_)))) if matches!(&reply, ServerMessage::AuditEvents(a) if a.request_id == request_id) => {
                    return Ok(reply)
                }
                Ok(Ok(Some(reply @ ServerMessage::LocalMappingAck(_)))) if matches!(&reply, ServerMessage::LocalMappingAck(a) if a.request_id == request_id) => {
                    return Ok(reply)
                }
                Ok(Ok(Some(ServerMessage::Error {
                    code,
                    request_id: erid,
                    ..
                }))) if erid.as_deref().is_none_or(|e| e == request_id) => {
                    return Err(CommyError::from(code))
                }
                Ok(Ok(Some(m))) => {
                    // Not this call's reply: a push is kept for `poll_shared_events`.
                    if m.is_push() {
                        conn.keep(m);
                    }
                    continue;
                }
                Ok(Ok(None)) | Ok(Err(_)) => {
                    return Err(CommyError::ConnectionLost(
                        "Connection closed during a grant request".to_string(),
                    ))
                }
                Err(_) => return Err(CommyError::Timeout),
            }
        }
    }

    /// Ask the server to replace a service's file. Returns the rotation id. A resize also needs
    /// the other SDKs to drain; this client then sees `RotationPending` / `RotationCommit` like the
    /// others.
    pub(crate) async fn request_rotation(
        &self,
        service_id: &str,
        reason: commy_wire::RotateReason,
        new_size: Option<u64>,
        revoke_client_id: Option<String>,
    ) -> Result<String> {
        let req = commy_wire::RotateRequest {
            request_id: Uuid::new_v4().to_string(),
            service_id: service_id.to_string(),
            reason,
            new_size,
            revoke_client_id,
        };
        req.validate()
            .map_err(|e| CommyError::InvalidRequest(e.to_string()))?;
        let request_id = req.request_id.clone();
        let guard = self.connection.read().await;
        let Some(conn) = guard.as_ref() else {
            return Err(CommyError::ConnectionLost(
                "Connection lost during request_rotation".to_string(),
            ));
        };
        conn.send(ClientMessage::RotateRequest(req)).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            match tokio::time::timeout_at(deadline, conn.recv()).await {
                Ok(Ok(Some(ServerMessage::RotationAccepted(a)))) if a.request_id == request_id => {
                    return Ok(a.rotation_id)
                }
                Ok(Ok(Some(ServerMessage::Error {
                    code,
                    request_id: erid,
                    ..
                }))) if erid.as_deref().is_none_or(|e| e == request_id) => {
                    return Err(CommyError::from(code))
                }
                Ok(Ok(Some(m))) => {
                    // Not this call's reply: a push is kept for `poll_shared_events`.
                    if m.is_push() {
                        conn.keep(m);
                    }
                    continue;
                }
                Ok(Ok(None)) | Ok(Err(_)) => {
                    return Err(CommyError::ConnectionLost(
                        "Connection closed during request_rotation".to_string(),
                    ))
                }
                Err(_) => return Err(CommyError::Timeout),
            }
        }
    }

    /// Answer a resize `RotationPending`: refuse new writes, flush into the old file, send
    /// `RotationDrained`, then wait for the end of the rotation (at most `deadline_ms + fill_ms`
    /// plus a grace period). Returns `Committed` (switched to the new file), `Aborted` (writes
    /// resume on the old file), or, for the requester only, `Prepared`: fill the new file with
    /// [`Client::begin_fill`] and finish with [`Client::finish_fill`]. Writers get an error until the
    /// end; old-offset writes are never replayed into the new layout.
    pub(crate) async fn drain_for_rotation(
        &self,
        p: &commy_wire::RotationPending,
    ) -> Result<RotationOutcome> {
        let start = tokio::time::Instant::now();
        let flush_wait = Duration::from_millis(p.deadline_ms);
        let bound = start
            + Duration::from_millis(p.deadline_ms)
            + Duration::from_millis(p.fill_ms)
            + ROTATION_COMMIT_GRACE;
        {
            let mut shared = self.shared.write().await;
            let file = shared.get_mut(&p.service_id).ok_or_else(|| {
                CommyError::NotFound(format!("service {} is not mapped", p.service_id))
            })?;
            if file.file_id() != p.file_id {
                return Err(CommyError::InvalidState(format!(
                    "pending names file {} but {} is mapped",
                    p.file_id,
                    file.file_id()
                )));
            }
            file.set_draining(true);
        }
        let result = self.drain_inner(p, flush_wait, bound).await;
        if result.is_err() {
            if let Some(f) = self.shared.write().await.get_mut(&p.service_id) {
                f.set_draining(false);
            }
        }
        result
    }

    async fn drain_inner(
        &self,
        p: &commy_wire::RotationPending,
        flush_wait: Duration,
        bound: tokio::time::Instant,
    ) -> Result<RotationOutcome> {
        self.flush_shared_with_timeout(&p.service_id, flush_wait)
            .await?;
        let seq = self
            .shared
            .read()
            .await
            .get(&p.service_id)
            .map(SharedFile::last_seq)
            .unwrap_or(0);
        {
            let guard = self.connection.read().await;
            let Some(conn) = guard.as_ref() else {
                return Err(CommyError::ConnectionLost(
                    "Connection lost during drain_for_rotation".to_string(),
                ));
            };
            conn.send(ClientMessage::RotationDrained(
                commy_wire::RotationDrained {
                    request_id: Uuid::new_v4().to_string(),
                    rotation_id: p.rotation_id.clone(),
                    file_id: p.file_id,
                    seq,
                },
            ))
            .await?;
        }
        self.await_rotation_end(&p.service_id, &p.rotation_id, bound, true)
            .await
    }

    /// Wait for the first of `RotationCommit` / `RotationAborted` for `rotation_id` (and, when
    /// `stop_on_prepared`, `RotationPrepared`). The first terminal message wins; later ones for the
    /// same id are never read as this rotation's end. A commit switches the mapping; an abort
    /// reopens writes on the old file.
    async fn await_rotation_end(
        &self,
        service_id: &str,
        rotation_id: &str,
        bound: tokio::time::Instant,
        stop_on_prepared: bool,
    ) -> Result<RotationOutcome> {
        enum End {
            Commit(commy_wire::RotationCommit),
            Aborted(commy_wire::RotationAborted),
            Prepared(commy_wire::RotationPrepared),
        }
        let end = {
            let guard = self.connection.read().await;
            let Some(conn) = guard.as_ref() else {
                return Err(CommyError::ConnectionLost(
                    "Connection lost during rotation".to_string(),
                ));
            };
            loop {
                match tokio::time::timeout_at(bound, conn.recv()).await {
                    Ok(Ok(Some(ServerMessage::RotationCommit(c))))
                        if c.rotation_id == rotation_id =>
                    {
                        break End::Commit(c)
                    }
                    Ok(Ok(Some(ServerMessage::RotationAborted(a))))
                        if a.rotation_id == rotation_id =>
                    {
                        break End::Aborted(a)
                    }
                    Ok(Ok(Some(ServerMessage::RotationPrepared(r))))
                        if stop_on_prepared && r.rotation_id == rotation_id =>
                    {
                        break End::Prepared(r)
                    }
                    Ok(Ok(Some(ServerMessage::Loss(l)))) if l.service_id == service_id => {
                        self.shared.write().await.remove(service_id);
                        return Err(CommyError::InvalidState(format!(
                            "dropped from the service: {:?}",
                            l.kind
                        )));
                    }
                    Ok(Ok(Some(other))) => {
                        self.apply_event(other).await;
                    }
                    Ok(Ok(None)) | Ok(Err(_)) => {
                        return Err(CommyError::ConnectionLost(
                            "Connection closed during rotation".to_string(),
                        ))
                    }
                    Err(_) => return Err(CommyError::Timeout),
                }
            }
        };
        match end {
            End::Commit(c) => {
                self.complete_rotation(&c).await?;
                Ok(RotationOutcome::Committed(c))
            }
            End::Aborted(a) => {
                if let Some(f) = self.shared.write().await.get_mut(service_id) {
                    f.set_draining(false);
                }
                Ok(RotationOutcome::Aborted(a))
            }
            End::Prepared(r) => Ok(RotationOutcome::Prepared(r)),
        }
    }

    /// Requester: get the prepared file ready to fill. With a `path` (same machine) the file is
    /// mapped directly; without one the new bytes are buffered and sent as range frames by
    /// [`Client::finish_fill`]. Read the old layout with [`Client::shared_read`].
    pub(crate) fn begin_fill(
        &self,
        pending: &commy_wire::RotationPending,
        prepared: &commy_wire::RotationPrepared,
    ) -> Result<RotationFill> {
        let target = match &prepared.path {
            Some(path) => FillTarget::Local(
                crate::local_map::open_fill_target(std::path::Path::new(path), prepared.size)
                    .map_err(|r| CommyError::InvalidState(format!("cannot fill {path}: {r:?}")))?,
            ),
            None => {
                let size = usize::try_from(prepared.size)
                    .ok()
                    .filter(|n| *n > 0 && *n <= MAX_REMOTE_FILE_BYTES)
                    .ok_or_else(|| {
                        CommyError::InvalidMessage(format!(
                            "prepared size {} is not acceptable",
                            prepared.size
                        ))
                    })?;
                FillTarget::Remote(vec![0; size])
            }
        };
        Ok(RotationFill {
            prepared: prepared.clone(),
            fill_ms: pending.fill_ms,
            target,
        })
    }

    /// Requester: the new file is filled. Send it (remote), say `RotationFilled`, and wait for the
    /// end of the rotation: `Committed` (switched) or `Aborted` (the old file stays).
    pub(crate) async fn finish_fill(&self, fill: RotationFill) -> Result<RotationOutcome> {
        let fill_wait = Duration::from_millis(fill.fill_ms);
        let bound = tokio::time::Instant::now() + fill_wait + ROTATION_COMMIT_GRACE;
        let RotationFill {
            prepared, target, ..
        } = fill;
        {
            let guard = self.connection.read().await;
            let Some(conn) = guard.as_ref() else {
                return Err(CommyError::ConnectionLost(
                    "Connection lost during finish_fill".to_string(),
                ));
            };
            match target {
                FillTarget::Local(map) => map
                    .flush()
                    .map_err(|e| CommyError::InvalidState(format!("flushing the new file: {e}")))?,
                FillTarget::Remote(data) => {
                    // The server's file is zero filled: only non-zero runs need to travel.
                    let changed = dirty_ranges::Scanner::new(&vec![0u8; data.len()])
                        .scan(&data)
                        .expect("same length");
                    for r in changed {
                        for frame in commy_wire::RangeFrame::split(
                            prepared.new_file_id,
                            0,
                            r.offset as u64,
                            &data[r.offset..r.offset + r.len],
                        ) {
                            conn.send(ClientMessage::Range(frame)).await?;
                        }
                    }
                    let request_id = Uuid::new_v4().to_string();
                    conn.send(ClientMessage::FlushEnd(commy_wire::FlushEnd {
                        request_id: request_id.clone(),
                        file_id: prepared.new_file_id,
                    }))
                    .await?;
                    self.await_flush_ack(conn, &prepared.service_id, &request_id, fill_wait)
                        .await?;
                }
            }
            conn.send(ClientMessage::RotationFilled(commy_wire::RotationFilled {
                request_id: Uuid::new_v4().to_string(),
                rotation_id: prepared.rotation_id.clone(),
            }))
            .await?;
        }
        self.await_rotation_end(&prepared.service_id, &prepared.rotation_id, bound, false)
            .await
    }

    /// Requester: give up. The server keeps the old file and sends `RotationAborted` to everyone.
    pub(crate) async fn abort_fill(&self, fill: RotationFill) -> Result<RotationOutcome> {
        let bound = tokio::time::Instant::now()
            + Duration::from_millis(fill.fill_ms)
            + ROTATION_COMMIT_GRACE;
        {
            let guard = self.connection.read().await;
            let Some(conn) = guard.as_ref() else {
                return Err(CommyError::ConnectionLost(
                    "Connection lost during abort_fill".to_string(),
                ));
            };
            conn.send(ClientMessage::RotationAbort(commy_wire::RotationAbort {
                request_id: Uuid::new_v4().to_string(),
                rotation_id: fill.prepared.rotation_id.clone(),
            }))
            .await?;
        }
        self.await_rotation_end(
            &fill.prepared.service_id,
            &fill.prepared.rotation_id,
            bound,
            false,
        )
        .await
    }

    /// Switch a service to the file named by a `RotationCommit`: re-run the local handshake (or
    /// `Resync` when no mapping is offered). After a revocation, unflushed local writes are
    /// written into the new file and flushed; after a resize they are never replayed. A commit
    /// that names the already-mapped file as its new file is a duplicate and ignored.
    pub(crate) async fn complete_rotation(&self, c: &commy_wire::RotationCommit) -> Result<()> {
        let (was_local, pending) = {
            let mut shared = self.shared.write().await;
            let Some(file) = shared.get_mut(&c.service_id) else {
                return Err(CommyError::NotFound(format!(
                    "service {} is not mapped",
                    c.service_id
                )));
            };
            if file.file_id() == c.new_file_id {
                return Ok(());
            }
            if file.file_id() != c.old_file_id {
                return Err(CommyError::InvalidState(format!(
                    "commit replaces file {} but {} is mapped",
                    c.old_file_id,
                    file.file_id()
                )));
            }
            let pending = if c.reason == commy_wire::RotateReason::Revocation {
                file.take_pending_writes()
            } else {
                Vec::new()
            };
            let was_local = file.is_local();
            shared.remove(&c.service_id);
            (was_local, pending)
        };
        let new_id = if was_local {
            match self.open_shared(&c.service_id).await? {
                Some(id) => id,
                None => self.open_remote(&c.service_id).await?,
            }
        } else {
            self.open_remote(&c.service_id).await?
        };
        if new_id != c.new_file_id {
            self.shared.write().await.remove(&c.service_id);
            return Err(CommyError::InvalidMessage(format!(
                "server offered file {new_id}, commit named {}",
                c.new_file_id
            )));
        }
        if !pending.is_empty() {
            for (offset, bytes) in &pending {
                // A write that no longer fits the new layout is dropped, never truncated.
                let _ = self.shared_write(&c.service_id, *offset, bytes).await;
            }
            self.flush_shared(&c.service_id).await?;
        }
        Ok(())
    }

    /// Inject a pre-built `Connection` into the client (for unit testing without a real server).
    ///
    /// Sets the connection field **and** advances `connection_state` to `Connected` so
    /// subsequent permission guards behave correctly.
    #[cfg(test)]
    pub async fn inject_connection_for_test(&self, conn: Connection) {
        let mut c = self.connection.write().await;
        *c = Some(conn);
        let mut state = self.state.write().await;
        state.connection_state = ConnectionState::Connected;
    }

    /// Inject an authenticated tenant context (no real server auth required).
    #[cfg(test)]
    pub async fn inject_auth_for_test(&self, tenant_id: &str) {
        let mut state = self.state.write().await;
        state.add_auth_context(
            tenant_id.to_string(),
            AuthContext::new(
                tenant_id.to_string(),
                vec!["read".to_string(), "write".to_string()],
            ),
        );
    }
}

/// How long a call waits for its reply.
/// The text of a refused authentication. `AuthenticationFailed`'s own Display already starts with
/// "Authentication failed: ", so a server reason that only repeats those words (or is empty) is
/// replaced by what this client knows: the tenant and the kind of credential it presented.
fn auth_refusal(message: &str, tenant_id: &str, credentials: &AuthCredentials) -> String {
    let text = message.trim().trim_end_matches(['.', '!']).trim();
    if !text.is_empty() && !text.eq_ignore_ascii_case("authentication failed") {
        return message.to_string();
    }
    let kind = match credentials {
        AuthCredentials::ApiKey { .. } => "API key",
        AuthCredentials::Jwt { .. } => "JWT",
        AuthCredentials::Basic { .. } => "username and password",
        AuthCredentials::Custom { .. } => "custom",
        AuthCredentials::Mtls => "client certificate",
    };
    format!("the server refused the {kind} credentials for tenant {tenant_id} and gave no reason")
}

const CALL_WAIT: Duration = Duration::from_secs(10);

/// Is a reply that echoes `echoed` the answer to call `id`? An echo decides; with none (a server
/// older than commy 0.27.14) `fallback` decides, which compares what the reply names.
fn is_reply(echoed: &Option<String>, id: &str, fallback: impl FnOnce() -> bool) -> bool {
    match echoed {
        Some(e) => e == id,
        None => fallback(),
    }
}

/// Receive until `pick` accepts a message, discarding the ones it does not (a late reply to an
/// earlier call that timed out, or a push that is not for this call). `None` from `pick` means
/// "not mine"; the whole wait is bounded by `wait` and ends in `Timeout`.
async fn recv_matching<T>(
    conn: &Connection,
    wait: Duration,
    mut pick: impl FnMut(&ServerMessage) -> Option<Result<T>>,
) -> Result<T> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match tokio::time::timeout_at(deadline, conn.recv()).await {
            Ok(Ok(Some(msg))) => {
                if let Some(r) = pick(&msg) {
                    return r;
                }
                // Not this call's reply. A push is for `poll_shared_events`: keep it. A reply to
                // another call is dropped.
                if msg.is_push() {
                    conn.keep(msg);
                }
            }
            _ => return Err(CommyError::Timeout),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_client_creation() {
        let client = Client::new("wss://localhost:9000");
        assert!(!client.id().is_empty());
        assert_eq!(client.server_url(), "wss://localhost:9000");
    }

    #[test]
    fn test_client_with_custom_id() {
        let client = Client::with_id("wss://localhost:9000", "my_client");
        assert_eq!(client.id(), "my_client");
    }

    #[tokio::test]
    async fn mtls_login_without_a_client_identity_is_refused_before_sending() {
        let client = Client::new("wss://127.0.0.1:1");
        let e = client
            ._authenticate_impl("acme", AuthCredentials::Mtls)
            .await
            .unwrap_err();
        assert!(
            matches!(&e, CommyError::InvalidRequest(m) if m.contains("with_tls_client_identity")),
            "{e:?}"
        );
    }

    #[tokio::test]
    async fn test_is_connected_initially_false() {
        let client = Client::new("wss://localhost:9000");
        assert!(!client.is_connected().await);
    }

    #[tokio::test]
    async fn test_idle_seconds() {
        let client = Client::new("wss://localhost:9000");
        let idle = client.idle_seconds().await;
        assert!(idle < 2);
    }

    #[tokio::test]
    async fn test_connection_state_initially_disconnected() {
        let client = Client::new("wss://localhost:9000");
        assert_eq!(
            client.connection_state().await,
            ConnectionState::Disconnected
        );
    }

    #[tokio::test]
    async fn test_authenticated_tenants_initially_empty() {
        let client = Client::new("wss://localhost:9000");
        let tenants = client.authenticated_tenants().await;
        assert!(tenants.is_empty());
    }

    #[tokio::test]
    async fn test_is_authenticated_to_false() {
        let client = Client::new("wss://localhost:9000");
        assert!(!client.is_authenticated_to("any_tenant").await);
    }

    #[test]
    fn test_client_server_url() {
        let client = Client::new("wss://example.com:9000");
        assert_eq!(client.server_url(), "wss://example.com:9000");
    }

    // ─────────────────────────────────────────────────────────────
    // Auth pre-check guard tests
    // ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_create_service_not_authenticated_returns_permission_denied() {
        let client = Client::new("wss://localhost:9999");
        // No authentication → must fail immediately with PermissionDenied
        let result = client.create_service("tenant_a", "my_service", 65536).await;
        assert!(
            result.is_err(),
            "create_service must fail when not authenticated"
        );
        match result.unwrap_err() {
            crate::error::CommyError::PermissionDenied(_) => {}
            e => panic!("Expected PermissionDenied, got {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_get_service_not_authenticated_returns_permission_denied() {
        let client = Client::new("wss://localhost:9999");
        let result = client.get_service("tenant_a", "my_service").await;
        assert!(
            result.is_err(),
            "get_service must fail when not authenticated"
        );
        match result.unwrap_err() {
            crate::error::CommyError::PermissionDenied(_) => {}
            e => panic!("Expected PermissionDenied, got {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_delete_service_not_authenticated_returns_permission_denied() {
        let client = Client::new("wss://localhost:9999");
        let result = client.delete_service("tenant_a", "my_service").await;
        assert!(
            result.is_err(),
            "delete_service must fail when not authenticated"
        );
        match result.unwrap_err() {
            crate::error::CommyError::PermissionDenied(_) => {}
            e => panic!("Expected PermissionDenied, got {:?}", e),
        }
    }

    // ─────────────────────────────────────────────────────────────────────────
    // audit-2: every operation that needs a session refuses before sending
    // ─────────────────────────────────────────────────────────────────────────

    /// An unauthenticated client with a live connection must not put the request on the wire.
    async fn unauthenticated_client_with_connection() -> (
        Client,
        tokio::sync::mpsc::UnboundedReceiver<crate::message::ClientMessage>,
        tokio::sync::mpsc::UnboundedSender<crate::message::ServerMessage>,
    ) {
        let client = Client::new("wss://test");
        let (conn, server_tx, client_rx) = crate::connection::Connection::new_for_test();
        client.inject_connection_for_test(conn).await;
        (client, client_rx, server_tx)
    }

    #[tokio::test]
    async fn test_unauthenticated_tenant_operations_are_refused_and_send_nothing() {
        let (client, mut sent, _server_tx) = unauthenticated_client_with_connection().await;

        let results: Vec<(&str, Result<()>)> = vec![
            (
                "create_tenant",
                client.create_tenant("t", "T").await.map(|_| ()),
            ),
            ("delete_tenant", client.delete_tenant("t").await),
        ];
        for (name, result) in results {
            match result {
                Err(CommyError::PermissionDenied(_)) => {}
                other => panic!(
                    "{name} without authentication: expected PermissionDenied, got {other:?}"
                ),
            }
        }
        assert!(
            sent.try_recv().is_err(),
            "an unauthenticated client put a message on the wire"
        );
    }

    /// Positive control for the test above: once a tenant is authenticated the call is sent.
    #[tokio::test]
    async fn test_authenticated_create_tenant_is_sent() {
        let (client, mut sent, _server_tx) = unauthenticated_client_with_connection().await;
        client.inject_auth_for_test("t").await;

        // No reply is queued, so the call times out waiting; what matters is that it was sent.
        let _ =
            tokio::time::timeout(Duration::from_millis(200), client.create_tenant("t", "T")).await;
        assert!(
            matches!(
                sent.try_recv(),
                Ok(crate::message::ClientMessage::CreateTenant { .. })
            ),
            "create_tenant was not sent"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Bug #14 regression tests: server Error response must NOT be silently
    // converted to Timeout.  These verify the match-based response handlers.
    // ─────────────────────────────────────────────────────────────────────────

    /// Helper: creates a Client with injected mock connection that immediately
    /// returns `response` when the next recv() is called.
    /// Returns `(client, _client_rx)` — the caller MUST keep `_client_rx` alive
    /// for the duration of the test, otherwise the sender channel closes and
    /// `send_message` will fail with `ChannelError`.
    async fn setup_client_with_mock_response(
        tenant_id: &str,
        response: crate::message::ServerMessage,
    ) -> (
        Client,
        tokio::sync::mpsc::UnboundedReceiver<crate::message::ClientMessage>,
    ) {
        let client = Client::new("wss://test");
        let (conn, server_tx, client_rx) = crate::connection::Connection::new_for_test();
        // Pre-load the server-side response channel BEFORE injecting
        server_tx.send(response).expect("pre-send failed");
        client.inject_auth_for_test(tenant_id).await;
        client.inject_connection_for_test(conn).await;
        (client, client_rx)
    }

    /// #14: create_service receiving Error{NotFound} must return Err(NotFound),
    /// NOT Err(Timeout) as was the bug.
    #[tokio::test]
    async fn test_create_service_server_error_returns_not_found_not_timeout() {
        let err_response = crate::message::ServerMessage::Error {
            code: crate::message::ErrorCode::NotFound,
            message: "service creation failed: not found".to_string(),
            request_id: None,
        };
        let (client, _client_rx) = setup_client_with_mock_response("tenant_a", err_response).await;
        let result = client
            .create_service("tenant_a", "missing_svc", 65536)
            .await;
        assert!(
            result.is_err(),
            "create_service must fail on Error response"
        );
        match result.unwrap_err() {
            CommyError::NotFound(_) => {} // Correct: server error is properly translated
            CommyError::Timeout => panic!(
                "Bug #14 regressed: server Error{{NotFound}} was silently converted to Timeout"
            ),
            e => panic!("Unexpected error: {:?}", e),
        }
    }

    /// #14: get_service receiving Error{PermissionDenied} must return Err(PermissionDenied).
    #[tokio::test]
    async fn test_get_service_server_error_returns_permission_denied_not_timeout() {
        let err_response = crate::message::ServerMessage::Error {
            code: crate::message::ErrorCode::PermissionDenied,
            message: "insufficient permissions".to_string(),
            request_id: None,
        };
        let (client, _client_rx) = setup_client_with_mock_response("tenant_b", err_response).await;
        let result = client.get_service("tenant_b", "svc").await;
        assert!(result.is_err());
        match result.unwrap_err() {
            CommyError::PermissionDenied(_) => {}
            CommyError::Timeout => panic!(
                "Bug #14 regressed: server Error{{PermissionDenied}} was silently converted to Timeout"
            ),
            e => panic!("Unexpected error variant: {:?}", e),
        }
    }

    /// #14: delete_service receiving Error{AlreadyExists} (a non-success error)
    /// must return Err(AlreadyExists), NOT Err(Timeout).
    #[tokio::test]
    async fn test_delete_service_server_error_returns_proper_error_not_timeout() {
        let err_response = crate::message::ServerMessage::Error {
            code: crate::message::ErrorCode::AlreadyExists,
            message: "unexpected".to_string(),
            request_id: None,
        };
        let (client, _client_rx) = setup_client_with_mock_response("tenant_c", err_response).await;
        let result = client.delete_service("tenant_c", "svc").await;
        assert!(result.is_err());
        match result.unwrap_err() {
            CommyError::AlreadyExists(_) => {}
            CommyError::Timeout => panic!(
                "Bug #14 regressed: server Error{{AlreadyExists}} was silently converted to Timeout"
            ),
            e => panic!("Unexpected error variant: {:?}", e),
        }
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Authentication edge-case tests
    // ─────────────────────────────────────────────────────────────────────────

    /// `connect` really connects: a refused address is an error that leaves the client
    /// disconnected, and a listening server leaves it connected with a connection to use.
    #[tokio::test]
    async fn connect_fails_on_a_refused_address_and_succeeds_on_a_listening_server() {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = free.local_addr().unwrap();
        drop(free);
        let client = Client::new(format!("ws://{dead}"));
        assert!(client.connect().await.is_err(), "nothing listens there");
        assert!(!client.is_connected().await);
        assert!(matches!(
            client.connection_state().await,
            ConnectionState::Disconnected
        ));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            tokio::time::sleep(Duration::from_secs(3)).await;
            drop(ws);
        });
        let client = Client::new(format!("ws://{addr}"));
        client.connect().await.expect("a listening server accepts");
        assert!(client.is_connected().await);
        assert!(client.connection.read().await.is_some());
        server.abort();
    }

    /// End to end: the server's refusal "Authentication failed" reaches the caller as text that
    /// names the tenant and credential kind, not as a doubled prefix.
    #[tokio::test]
    async fn authenticate_shows_what_was_refused_when_the_server_gives_no_reason() {
        let client = Client::new("wss://test");
        let (conn, server_tx, mut client_rx) = crate::connection::Connection::new_for_test();
        tokio::spawn(async move {
            let Some(crate::message::ClientMessage::Authenticate(a)) = client_rx.recv().await
            else {
                panic!("expected Authenticate");
            };
            server_tx
                .send(crate::message::ServerMessage::AuthenticationResult(
                    commy_wire::AuthenticationResult {
                        request_id: a.request_id,
                        success: false,
                        message: "Authentication failed".to_string(),
                        server_version: "0.1.0".to_string(),
                        client_id: None,
                        permissions: None,
                        expires_in_seconds: None,
                    },
                ))
                .expect("reply");
        });
        client.inject_connection_for_test(conn).await;
        let creds = crate::message::AuthCredentials::ApiKey {
            key: "bad_key".into(),
        };
        let err = client.authenticate("tenant_a", creds).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Authentication failed: the server refused the API key credentials for tenant tenant_a and gave no reason"
        );
    }

    /// A refusal that only repeats "Authentication failed" says nothing; the shown text names the
    /// tenant and the credential kind instead. A real reason from the server is passed on as is.
    #[test]
    fn a_refusal_that_repeats_the_prefix_is_replaced_by_what_the_client_knows() {
        let key = AuthCredentials::ApiKey {
            key: "k".to_string().into(),
        };
        for repeated in ["Authentication failed", "authentication failed.", " ", ""] {
            let shown =
                CommyError::AuthenticationFailed(auth_refusal(repeated, "acme", &key)).to_string();
            assert_eq!(
                shown,
                "Authentication failed: the server refused the API key credentials for tenant acme and gave no reason",
                "for {repeated:?}"
            );
        }
        let shown = CommyError::AuthenticationFailed(auth_refusal(
            "token expired",
            "acme",
            &AuthCredentials::Mtls,
        ))
        .to_string();
        assert_eq!(shown, "Authentication failed: token expired");
        let mtls = auth_refusal("", "t1", &AuthCredentials::Mtls);
        assert!(
            mtls.contains("client certificate credentials for tenant t1"),
            "{mtls}"
        );
    }

    /// #2 (SDK): authenticate where server responds with success=false must
    /// return Err(AuthenticationFailed), not Err(Timeout).
    #[tokio::test]
    async fn test_authenticate_success_false_returns_auth_failed() {
        let client = Client::new("wss://test");
        let (conn, server_tx, mut client_rx) = crate::connection::Connection::new_for_test();
        // Answer the Authenticate that arrives, naming its request.
        tokio::spawn(async move {
            let Some(crate::message::ClientMessage::Authenticate(a)) = client_rx.recv().await
            else {
                panic!("expected Authenticate");
            };
            server_tx
                .send(crate::message::ServerMessage::AuthenticationResult(
                    commy_wire::AuthenticationResult {
                        request_id: a.request_id,
                        success: false,
                        message: "invalid credentials".to_string(),
                        server_version: "0.1.0".to_string(),
                        client_id: None,
                        permissions: None,
                        expires_in_seconds: None,
                    },
                ))
                .expect("reply");
        });
        client.inject_connection_for_test(conn).await;

        let creds = crate::message::AuthCredentials::ApiKey {
            key: "bad_key".into(),
        };
        let result = client.authenticate("tenant_a", creds).await;

        assert!(result.is_err(), "authenticate must fail when success=false");
        match result.unwrap_err() {
            CommyError::AuthenticationFailed(msg) => {
                assert!(
                    msg.contains("invalid credentials"),
                    "Error message should propagate: {}",
                    msg
                );
            }
            CommyError::Timeout => {
                panic!("authenticate success=false was silently converted to Timeout")
            }
            e => panic!("Unexpected error: {:?}", e),
        }
    }

    /// authenticate receiving Error{Unauthorized} returns Err(Unauthorized).
    #[tokio::test]
    async fn test_authenticate_error_response_returns_unauthorized() {
        let client = Client::new("wss://test");
        let (conn, server_tx, _client_rx) = crate::connection::Connection::new_for_test();
        server_tx
            .send(crate::message::ServerMessage::Error {
                code: crate::message::ErrorCode::Unauthorized,
                message: "bad token".to_string(),
                request_id: None,
            })
            .expect("pre-send failed");
        client.inject_connection_for_test(conn).await;

        let creds = crate::message::AuthCredentials::Jwt {
            token: "expired-token".into(),
        };
        let result = client.authenticate("tenant_a", creds).await;
        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), CommyError::Unauthorized(_)),
            "Expected Unauthorized"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Connection lifecycle tests
    // ─────────────────────────────────────────────────────────────────────────

    /// #5: disconnect() must clear both the connection and all auth contexts.
    #[tokio::test]
    async fn test_disconnect_clears_connection_and_auth() {
        let client = Client::new("wss://test");
        let (conn, _server_tx, _client_rx) = crate::connection::Connection::new_for_test();
        client.inject_auth_for_test("tenant_a").await;
        client.inject_connection_for_test(conn).await;

        // Preconditions
        assert!(
            client.is_connected().await,
            "must be connected before disconnect"
        );
        assert!(
            client.is_authenticated_to("tenant_a").await,
            "must be authenticated before disconnect"
        );

        let result = client.disconnect().await;
        assert!(result.is_ok(), "disconnect should succeed: {:?}", result);

        // Post-conditions
        assert!(
            !client.is_connected().await,
            "connection must be cleared after disconnect"
        );
        assert!(
            !client.is_authenticated_to("tenant_a").await,
            "auth must be cleared after disconnect"
        );
        assert!(
            client.authenticated_tenants().await.is_empty(),
            "all auth contexts must be removed after disconnect"
        );
        assert_eq!(
            client.connection_state().await,
            crate::connection::ConnectionState::Disconnected,
            "state must be Disconnected after disconnect"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Bug #15 documentation test: concurrent CRUD methods share a single
    // receiver, so interleaved responses can be mismatched.
    // ─────────────────────────────────────────────────────────────────────────

    /// #15: Demonstrates the concurrent receiver race: if two tasks call
    /// create_service simultaneously on the SAME client instance, both share
    /// the same Arc<RwLock<Receiver>>.  The first recv() winner gets the only
    /// response; the loser sees Timeout or a mis-attributed response.
    ///
    /// This test documents the KNOWN limitation — it is NOT asserting correct
    /// behaviour but that the race DOES produce observable mis-routing.
    #[tokio::test]
    async fn test_concurrent_create_service_receiver_race_documented() {
        use std::sync::Arc;

        let client = Arc::new(Client::new("wss://test"));
        let (conn, server_tx, _client_rx) = crate::connection::Connection::new_for_test();

        // Only one Service response in the channel — two tasks will race for it
        server_tx
            .send(crate::message::ServerMessage::Service {
                service_id: "svc-1".to_string(),
                service_name: "svc_name".to_string(),
                tenant_id: "t1".to_string(),
                file_path: None,
                request_id: None,
                size: None,
            })
            .expect("pre-send one response");

        client.inject_auth_for_test("t1").await;
        client.inject_connection_for_test(conn).await;

        let c1 = Arc::clone(&client);
        let c2 = Arc::clone(&client);

        // Spawn both concurrently — only one can win the recv()
        let (r1, r2) = tokio::join!(
            tokio::spawn(async move { c1.create_service("t1", "svc_a", 65536).await }),
            tokio::spawn(async move { c2.create_service("t1", "svc_b", 65536).await }),
        );

        let r1 = r1.expect("task 1 panicked");
        let r2 = r2.expect("task 2 panicked");

        // Exactly ONE task should get the single response; the other times out
        // or gets an error.  Both succeeding simultaneously would indicate a
        // bug (response duplication).
        let successes = [r1.is_ok(), r2.is_ok()].iter().filter(|&&b| b).count();
        assert!(
            successes <= 1,
            "Both concurrent create_service calls succeeded with a single server response — \
             this indicates response duplication which is a serious protocol bug. \
             Expected at most 1 success."
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // "Not connected" early-return tests
    // Uses start_paused = true so the 1-second reconnect delay is instant.
    // ─────────────────────────────────────────────────────────────────────────

    #[tokio::test(start_paused = true)]
    async fn test_heartbeat_when_disconnected_returns_connection_lost() {
        let client = Client::new("wss://localhost:9999");
        let result = client.heartbeat().await;
        assert!(result.is_err(), "heartbeat with no connection must fail");
        assert!(
            matches!(result.unwrap_err(), CommyError::ConnectionLost(_)),
            "Expected ConnectionLost"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // create_tenant / delete_tenant error response paths
    // ─────────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_create_tenant_success_false_returns_permission_denied() {
        let (client, _client_rx) = setup_client_with_mock_response(
            "tenant_x",
            crate::message::ServerMessage::TenantResult {
                success: false,
                tenant_id: "t1".to_string(),
                message: "not allowed".to_string(),
                request_id: None,
            },
        )
        .await;
        let result = client.create_tenant("t1", "Tenant One").await;
        assert!(result.is_err());
        match result.unwrap_err() {
            CommyError::PermissionDenied(_) => {}
            e => panic!("Expected PermissionDenied, got {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_create_tenant_error_response_returns_unauthorized() {
        let (client, _client_rx) = setup_client_with_mock_response(
            "tenant_x",
            crate::message::ServerMessage::Error {
                code: crate::message::ErrorCode::Unauthorized,
                message: "invalid credentials".to_string(),
                request_id: None,
            },
        )
        .await;
        let result = client.create_tenant("t1", "Tenant One").await;
        assert!(result.is_err());
        match result.unwrap_err() {
            CommyError::Unauthorized(_) => {}
            CommyError::Timeout => {
                panic!("Bug: Error{{Unauthorized}} was silently converted to Timeout")
            }
            e => panic!("Expected Unauthorized, got {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_delete_tenant_success_false_returns_permission_denied() {
        let (client, _client_rx) = setup_client_with_mock_response(
            "tenant_x",
            crate::message::ServerMessage::Result {
                request_id: "r1".to_string(),
                success: false,
                message: "not allowed to delete".to_string(),
            },
        )
        .await;
        let result = client.delete_tenant("t1").await;
        assert!(result.is_err());
        match result.unwrap_err() {
            CommyError::PermissionDenied(_) => {}
            e => panic!("Expected PermissionDenied, got {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_delete_tenant_error_not_found_returns_not_found() {
        let (client, _client_rx) = setup_client_with_mock_response(
            "tenant_x",
            crate::message::ServerMessage::Error {
                code: crate::message::ErrorCode::NotFound,
                message: "tenant does not exist".to_string(),
                request_id: None,
            },
        )
        .await;
        let result = client.delete_tenant("t1").await;
        assert!(result.is_err());
        match result.unwrap_err() {
            CommyError::NotFound(_) => {}
            CommyError::Timeout => panic!("Bug: Error{{NotFound}} converted to Timeout"),
            e => panic!("Expected NotFound, got {:?}", e),
        }
    }

    // ─────────────────────────────────────────────────────────────────────────
    // authenticate success \u2192 state transitions
    // ─────────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_authenticate_success_transitions_to_authenticated_state() {
        let client = Client::new("wss://test");
        let (conn, server_tx, mut client_rx) = crate::connection::Connection::new_for_test();
        // Pre-load a successful AuthenticationResult
        // Answer the Authenticate that arrives, naming its request.
        tokio::spawn(async move {
            let Some(crate::message::ClientMessage::Authenticate(a)) = client_rx.recv().await
            else {
                panic!("expected Authenticate");
            };
            server_tx
                .send(crate::message::ServerMessage::AuthenticationResult(
                    commy_wire::AuthenticationResult {
                        request_id: a.request_id,
                        success: true,
                        message: "Welcome".to_string(),
                        server_version: "1.0.0".to_string(),
                        client_id: None,
                        permissions: Some(vec!["read".to_string(), "write".to_string()]),
                        expires_in_seconds: None,
                    },
                ))
                .expect("reply");
        });
        client.inject_connection_for_test(conn).await;

        let creds = crate::message::AuthCredentials::ApiKey {
            key: "test-key".into(),
        };
        let result = client.authenticate("tenant_a", creds).await;
        assert!(result.is_ok(), "authenticate must succeed: {:?}", result);

        // State must be Authenticated
        assert_eq!(
            client.connection_state().await,
            crate::connection::ConnectionState::Authenticated,
            "connection_state must be Authenticated after successful authenticate()"
        );

        // Tenant must be in the list
        assert!(
            client.is_authenticated_to("tenant_a").await,
            "is_authenticated_to must return true for the authenticated tenant"
        );
        assert!(
            client
                .authenticated_tenants()
                .await
                .contains(&"tenant_a".to_string()),
            "authenticated_tenants() must list the tenant"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Helper: inject a connection with no pre-loaded response.
    // Useful for write_variable / subscribe / unsubscribe / heartbeat, which
    // either don't wait for a response or handle a missing response gracefully.
    // ─────────────────────────────────────────────────────────────────────────
    async fn client_with_injected_connection() -> (
        Client,
        tokio::sync::mpsc::UnboundedReceiver<crate::message::ClientMessage>,
    ) {
        let client = Client::new("wss://test");
        let (conn, _server_tx, client_rx) = crate::connection::Connection::new_for_test();
        // _server_tx dropped intentionally: these tests never pre-load a response.
        // conn.recv() returns None (channel closed), which heartbeat handles gracefully.
        client.inject_auth_for_test("tenant_a").await;
        client.inject_connection_for_test(conn).await;
        (client, client_rx)
    }

    // ── write_variable / subscribe / unsubscribe success ─────────────────────

    // ── heartbeat success ─────────────────────────────────────────────────────

    #[tokio::test(start_paused = true)]
    async fn test_heartbeat_with_connection_returns_ok() {
        // heartbeat() calls send_message then waits up to 10 s for a reply.
        // The mock channel has no response pre-loaded, so conn.recv() returns
        // None (closed channel). heartbeat() handles this gracefully and still
        // returns Ok(()).  start_paused makes the 10-s timeout instant.
        let (client, _rx) = client_with_injected_connection().await;
        let result = client.heartbeat().await;
        assert!(
            result.is_ok(),
            "heartbeat with connection must return Ok: {:?}",
            result
        );
    }

    // ── success paths for methods that wait for a server response ─────────────

    #[tokio::test]
    async fn test_create_service_success_returns_id() {
        let (client, _rx) = setup_client_with_mock_response(
            "tenant_x",
            crate::message::ServerMessage::Service {
                service_id: "svc-abc-123".to_string(),
                service_name: "my_service".to_string(),
                tenant_id: "tenant_x".to_string(),
                file_path: None,
                request_id: None,
                size: None,
            },
        )
        .await;
        let result = client.create_service("tenant_x", "my_service", 65536).await;
        assert!(result.is_ok(), "create_service must succeed: {:?}", result);
        assert_eq!(result.unwrap(), "svc-abc-123");
    }

    #[tokio::test]
    async fn test_get_service_success_returns_service() {
        let (client, _rx) = setup_client_with_mock_response(
            "tenant_x",
            crate::message::ServerMessage::Service {
                service_id: "svc-xyz".to_string(),
                service_name: "config".to_string(),
                tenant_id: "tenant_x".to_string(),
                file_path: Some("/data/svc.mem".to_string()),
                request_id: None,
                size: None,
            },
        )
        .await;
        let result = client.get_service("tenant_x", "config").await;
        assert!(result.is_ok(), "get_service must succeed: {:?}", result);
        let svc = result.unwrap();
        assert_eq!(svc.id, "svc-xyz");
        assert_eq!(svc.name, "config");
        assert_eq!(svc.tenant_id, "tenant_x");
        assert_eq!(svc.file_path(), Some("/data/svc.mem"));
    }

    #[tokio::test]
    async fn test_delete_service_success_returns_ok() {
        let (client, _rx) = setup_client_with_mock_response(
            "tenant_x",
            crate::message::ServerMessage::Result {
                request_id: "r1".to_string(),
                success: true,
                message: "deleted".to_string(),
            },
        )
        .await;
        let result = client.delete_service("tenant_x", "old_svc").await;
        assert!(result.is_ok(), "delete_service must succeed: {:?}", result);
    }

    #[tokio::test]
    async fn test_create_tenant_success_returns_tenant_id() {
        let (client, _rx) = setup_client_with_mock_response(
            "tenant_x",
            crate::message::ServerMessage::TenantResult {
                success: true,
                tenant_id: "new_tenant".to_string(),
                message: "created".to_string(),
                request_id: None,
            },
        )
        .await;
        let result = client.create_tenant("new_tenant", "New Tenant").await;
        assert!(result.is_ok(), "create_tenant must succeed: {:?}", result);
        assert_eq!(result.unwrap(), "new_tenant");
    }

    #[tokio::test]
    async fn test_delete_tenant_success_returns_ok() {
        let (client, _rx) = setup_client_with_mock_response(
            "tenant_x",
            crate::message::ServerMessage::Result {
                request_id: "r1".to_string(),
                success: true,
                message: "tenant deleted".to_string(),
            },
        )
        .await;
        let result = client.delete_tenant("old_tenant").await;
        assert!(result.is_ok(), "delete_tenant must succeed: {:?}", result);
    }

    // ── outgoing message field verification ───────────────────────────────────
}

/// The next message a test client sent, or a failure after 3 s. The scripted peers of the tests
/// run beside the call under test (`tokio::join!`); a call that fails early must fail its test at
/// once, not leave the peer waiting for a message that never comes (a stalled test binary).
#[cfg(test)]
async fn recv_or_fail(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ClientMessage>,
) -> ClientMessage {
    tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("the call under test sent nothing within 3 s")
        .expect("the connection closed")
}

#[cfg(test)]
mod negotiate_tests {
    use super::*;
    use crate::message::{ClientMessage, ServerMessage};
    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

    struct Rig {
        client: Client,
        to_client: UnboundedSender<ServerMessage>,
        from_client: UnboundedReceiver<ClientMessage>,
    }

    async fn rig() -> Rig {
        let (conn, to_client, from_client) = Connection::new_for_test();
        let client = Client::new("wss://localhost:9000");
        client.inject_connection_for_test(conn).await;
        Rig {
            client,
            to_client,
            from_client,
        }
    }

    fn offer(rid: &str, path: Option<&str>, nonce_path: Option<&str>) -> ServerMessage {
        ServerMessage::ServiceFilePath(commy_wire::ServiceFilePath {
            request_id: rid.to_string(),
            service_id: "svc".to_string(),
            file_id: 9,
            path: path.map(str::to_string),
            nonce_path: nonce_path.map(str::to_string),
        })
    }

    fn files(dir: &std::path::Path) -> (String, String) {
        let svc = dir.join("svc.bin");
        let non = dir.join("nonce");
        std::fs::write(&svc, [0u8; 4096]).unwrap();
        std::fs::write(&non, "n0nce-value\n").unwrap();
        (
            svc.to_string_lossy().into_owned(),
            non.to_string_lossy().into_owned(),
        )
    }

    async fn first_request_id(rx: &mut UnboundedReceiver<ClientMessage>) -> String {
        match recv_or_fail(rx).await {
            ClientMessage::GetServiceFilePath(g) => {
                assert_eq!(g.service_id, "svc");
                g.request_id
            }
            other => panic!("expected GetServiceFilePath, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn no_offer_means_wss_with_file_id_and_no_confirm_sent() {
        let Rig {
            client,
            to_client,
            mut from_client,
        } = rig().await;
        let fut = client.negotiate_local("svc");
        let drive = async {
            let rid = first_request_id(&mut from_client).await;
            to_client.send(offer(&rid, None, None)).unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        let n = res.unwrap();
        assert_eq!(n.file_id, 9);
        assert!(n.local.is_none());
        assert!(from_client.try_recv().is_err(), "no ConfirmLocal expected");
    }

    fn flush_ack(rid: &str, seq: u64) -> ServerMessage {
        ServerMessage::FlushAck(commy_wire::FlushAck {
            request_id: rid.to_string(),
            file_id: 5,
            seq,
        })
    }

    fn foreign_error() -> ServerMessage {
        ServerMessage::Error {
            code: crate::message::ErrorCode::PermissionDenied,
            message: "not yours".into(),
            request_id: Some("another-request".into()),
        }
    }

    /// Mutation misses at the `erid` guard of the offer wait in `negotiate_local_with_timeout`: another
    /// request's refusal is skipped, one naming this request (or none) is this call's error.
    #[tokio::test]
    async fn the_offer_wait_skips_a_foreign_error_and_stops_on_its_own() {
        let Rig {
            client,
            to_client,
            mut from_client,
        } = rig().await;
        let fut = client.negotiate_local("svc");
        let drive = async {
            let rid = first_request_id(&mut from_client).await;
            to_client.send(foreign_error()).unwrap();
            to_client.send(offer(&rid, None, None)).unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert_eq!(res.unwrap().file_id, 9);

        let fut = client.negotiate_local("svc");
        let drive = async {
            let rid = first_request_id(&mut from_client).await;
            to_client
                .send(ServerMessage::Error {
                    code: crate::message::ErrorCode::NotFound,
                    message: "no such service".into(),
                    request_id: Some(rid),
                })
                .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(matches!(res, Err(CommyError::NotFound(_))), "{res:?}");
    }

    /// Mutation misses in `await_flush_ack`: an ack or an error for another request is not this flush's answer.
    #[tokio::test]
    async fn await_flush_ack_skips_other_requests_and_reports_its_own_error() {
        let Rig {
            client, to_client, ..
        } = rig().await;
        let guard = client.connection.read().await;
        let conn = guard.as_ref().unwrap();

        to_client.send(foreign_error()).unwrap();
        to_client.send(flush_ack("another-request", 1)).unwrap();
        to_client.send(flush_ack("mine", 7)).unwrap();
        let seq = client
            .await_flush_ack(conn, "svc", "mine", Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(seq, 7);

        to_client
            .send(ServerMessage::Error {
                code: crate::message::ErrorCode::NotFound,
                message: "gone".into(),
                request_id: Some("mine".into()),
            })
            .unwrap();
        let res = client
            .await_flush_ack(conn, "svc", "mine", Duration::from_secs(2))
            .await;
        assert!(matches!(res, Err(CommyError::NotFound(_))), "{res:?}");
    }

    #[tokio::test]
    async fn open_remote_never_confirms_a_local_mapping_it_was_offered() {
        // Confirming would make the server treat this client as a local mapper and refuse its range
        // frames, so a remote mirror must go straight to Resync.
        let d = tempfile::tempdir().unwrap();
        let (svc, non) = files(d.path());
        let Rig {
            client,
            to_client,
            mut from_client,
        } = rig().await;
        let fut = client.open_remote_with_timeout("svc", Duration::from_millis(300));
        let drive = async {
            let rid = first_request_id(&mut from_client).await;
            to_client.send(offer(&rid, Some(&svc), Some(&non))).unwrap();
            assert!(
                matches!(
                    recv_or_fail(&mut from_client).await,
                    ClientMessage::Resync(_)
                ),
                "open_remote must not send ConfirmLocal"
            );
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(res.is_err(), "no ResyncDone was served");
    }

    #[tokio::test]
    async fn offer_with_matching_nonce_and_ack_enters_local_mode() {
        let d = tempfile::tempdir().unwrap();
        let (svc, non) = files(d.path());
        let Rig {
            client,
            to_client,
            mut from_client,
        } = rig().await;
        let fut = client.negotiate_local("svc");
        let drive = async {
            let rid = first_request_id(&mut from_client).await;
            to_client.send(offer(&rid, Some(&svc), Some(&non))).unwrap();
            match recv_or_fail(&mut from_client).await {
                ClientMessage::ConfirmLocal(c) => {
                    assert_eq!(c.file_id, 9);
                    assert_eq!(c.nonce, "n0nce-value");
                    to_client
                        .send(ServerMessage::ConfirmLocalAck(
                            commy_wire::ConfirmLocalAck {
                                request_id: c.request_id,
                                file_id: 9,
                            },
                        ))
                        .unwrap();
                }
                other => panic!("expected ConfirmLocal, got {other:?}"),
            }
        };
        let (res, ()) = tokio::join!(fut, drive);
        let n = res.unwrap();
        assert_eq!(n.file_id, 9);
        assert_eq!(n.local.expect("local mode").len(), 4096);
    }

    #[tokio::test]
    async fn error_reply_to_confirm_falls_back_to_wss() {
        let d = tempfile::tempdir().unwrap();
        let (svc, non) = files(d.path());
        let Rig {
            client,
            to_client,
            mut from_client,
        } = rig().await;
        let fut = client.negotiate_local("svc");
        let drive = async {
            let rid = first_request_id(&mut from_client).await;
            to_client.send(offer(&rid, Some(&svc), Some(&non))).unwrap();
            let _confirm = recv_or_fail(&mut from_client).await;
            to_client
                .send(ServerMessage::Error {
                    code: crate::message::ErrorCode::PermissionDenied,
                    message: "bad nonce".to_string(),
                    request_id: None,
                })
                .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        let n = res.unwrap();
        assert_eq!(n.file_id, 9);
        assert!(n.local.is_none());
    }

    /// Mutation misses at the confirm wait of `negotiate_local_with_timeout`: an ack or a refusal
    /// for another request is skipped, and the first answer naming this confirm ends the wait.
    #[tokio::test]
    async fn the_confirm_wait_only_listens_to_its_own_request() {
        // 0: a foreign ack and a foreign refusal are skipped, then our ack enters local mode.
        // 1: a foreign ack is skipped, then our refusal means WSS.
        // 2: our refusal ends the wait; the ack after it is never read.
        // 3: a refusal naming no request is this confirm's refusal.
        // 4: a push that arrives during the wait is kept for the next poll.
        for case in 0..5 {
            let d = tempfile::tempdir().unwrap();
            let (svc, non) = files(d.path());
            let Rig {
                client,
                to_client,
                mut from_client,
            } = rig().await;
            let fut = client.negotiate_local("svc");
            let drive = async {
                let rid = first_request_id(&mut from_client).await;
                to_client.send(offer(&rid, Some(&svc), Some(&non))).unwrap();
                let ClientMessage::ConfirmLocal(c) = recv_or_fail(&mut from_client).await else {
                    panic!("expected ConfirmLocal");
                };
                let ack = |id: String| {
                    ServerMessage::ConfirmLocalAck(commy_wire::ConfirmLocalAck {
                        request_id: id,
                        file_id: 9,
                    })
                };
                let refusal = |id: &str| ServerMessage::Error {
                    code: crate::message::ErrorCode::PermissionDenied,
                    message: "bad nonce".to_string(),
                    request_id: Some(id.to_string()),
                };
                match case {
                    0 => {
                        to_client.send(ack("another-request".into())).unwrap();
                        to_client.send(refusal("another-request")).unwrap();
                        to_client.send(ack(c.request_id)).unwrap();
                    }
                    1 => {
                        to_client.send(ack("another-request".into())).unwrap();
                        to_client.send(refusal(&c.request_id)).unwrap();
                    }
                    2 => {
                        to_client.send(refusal(&c.request_id)).unwrap();
                        to_client.send(ack(c.request_id)).unwrap();
                    }
                    3 => {
                        to_client
                            .send(ServerMessage::Error {
                                code: crate::message::ErrorCode::PermissionDenied,
                                message: "bad nonce".to_string(),
                                request_id: None,
                            })
                            .unwrap();
                        to_client.send(ack(c.request_id)).unwrap();
                    }
                    _ => {
                        to_client
                            .send(ServerMessage::RotationPending(
                                commy_wire::RotationPending {
                                    rotation_id: "pushed".to_string(),
                                    service_id: "svc".to_string(),
                                    file_id: 9,
                                    deadline_ms: 400,
                                    fill_ms: 400,
                                },
                            ))
                            .unwrap();
                        to_client.send(ack(c.request_id)).unwrap();
                    }
                }
            };
            let (res, ()) = tokio::join!(fut, drive);
            let n = res.unwrap();
            assert_eq!(n.local.is_some(), matches!(case, 0 | 4), "case {case}");
            if case == 4 {
                let e = client
                    .poll_shared_events(Duration::from_millis(200))
                    .await
                    .unwrap();
                assert!(
                    matches!(&e, SharedEvent::RotationPending(p) if p.rotation_id == "pushed"),
                    "the push seen during the wait must still be delivered: {e:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn unopenable_file_falls_back_without_sending_confirm() {
        let d = tempfile::tempdir().unwrap();
        let (_svc, non) = files(d.path());
        let absent = d.path().join("absent.bin").to_string_lossy().into_owned();
        let Rig {
            client,
            to_client,
            mut from_client,
        } = rig().await;
        let fut = client.negotiate_local("svc");
        let drive = async {
            let rid = first_request_id(&mut from_client).await;
            to_client
                .send(offer(&rid, Some(&absent), Some(&non)))
                .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(res.unwrap().local.is_none());
        assert!(from_client.try_recv().is_err(), "no ConfirmLocal expected");
    }

    #[tokio::test]
    async fn path_without_nonce_path_is_wss() {
        let d = tempfile::tempdir().unwrap();
        let (svc, _non) = files(d.path());
        let Rig {
            client,
            to_client,
            mut from_client,
        } = rig().await;
        let fut = client.negotiate_local("svc");
        let drive = async {
            let rid = first_request_id(&mut from_client).await;
            to_client.send(offer(&rid, Some(&svc), None)).unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(res.unwrap().local.is_none());
        assert!(from_client.try_recv().is_err());
    }

    #[tokio::test]
    async fn reply_with_another_request_id_is_not_accepted() {
        let Rig {
            client,
            to_client,
            mut from_client,
        } = rig().await;
        let fut = client.negotiate_local_with_timeout("svc", Duration::from_millis(200), true);
        let drive = async {
            let _rid = first_request_id(&mut from_client).await;
            to_client.send(offer("someone-else", None, None)).unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(matches!(res, Err(CommyError::Timeout)), "{res:?}");
    }

    #[tokio::test]
    async fn error_reply_to_the_request_is_an_error() {
        let Rig {
            client,
            to_client,
            mut from_client,
        } = rig().await;
        let fut = client.negotiate_local("svc");
        let drive = async {
            let _rid = first_request_id(&mut from_client).await;
            to_client
                .send(ServerMessage::Error {
                    code: crate::message::ErrorCode::NotFound,
                    message: "no such service".to_string(),
                    request_id: None,
                })
                .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(matches!(res, Err(CommyError::NotFound(_))), "{res:?}");
    }

    #[tokio::test]
    async fn not_connected_is_connection_lost() {
        let client = Client::new("wss://localhost:9000");
        let res = client.negotiate_local("svc").await;
        assert!(matches!(res, Err(CommyError::ConnectionLost(_))), "{res:?}");
    }
}

#[cfg(test)]
mod shared_tests {
    use super::*;
    use crate::local_map::LocalMap;
    use crate::message::{ClientMessage, ServerMessage};
    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

    async fn rig() -> (
        Client,
        UnboundedSender<ServerMessage>,
        UnboundedReceiver<ClientMessage>,
        tempfile::TempDir,
    ) {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("svc.bin");
        let n = d.path().join("n");
        std::fs::write(&f, vec![0u8; 8192]).unwrap();
        std::fs::write(&n, "x").unwrap();
        let LocalMapOutcome::Local(m) = LocalMap::open(&f, &n) else {
            panic!("local mode expected");
        };
        let (conn, to_client, from_client) = Connection::new_for_test();
        let client = Client::new("wss://localhost:9000");
        client.inject_connection_for_test(conn).await;
        client
            .shared
            .write()
            .await
            .insert("svc".to_string(), SharedFile::new(*m, 5));
        (client, to_client, from_client, d)
    }

    fn ack(rid: &str, seq: u64) -> ServerMessage {
        ServerMessage::FlushAck(commy_wire::FlushAck {
            request_id: rid.to_string(),
            file_id: 5,
            seq,
        })
    }

    #[tokio::test]
    async fn shared_read_returns_what_was_written_and_refuses_outside_the_file() {
        let (client, _to, _from, _d) = rig().await;
        client.shared_write("svc", 10, b"abc").await.unwrap();
        assert_eq!(
            client.shared_read("svc", 9, 5).await.unwrap(),
            [0, b'a', b'b', b'c', 0]
        );
        assert!(matches!(
            client.shared_read("svc", 8190, 4).await,
            Err(CommyError::InvalidOffset(_))
        ));
        assert!(matches!(
            client.shared_read("svc", u64::MAX, 2).await,
            Err(CommyError::InvalidOffset(_))
        ));
        assert!(matches!(
            client.shared_read("nope", 0, 1).await,
            Err(CommyError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn create_service_sends_the_requested_size() {
        let (client, _to, mut from, _d) = rig().await;
        client.inject_auth_for_test("t").await;
        // No reply is queued, so the call times out; the request is what matters.
        let _ = tokio::time::timeout(
            Duration::from_millis(200),
            client.create_service("t", "svc2", 12345),
        )
        .await;
        match from.recv().await {
            Some(ClientMessage::CreateService { size, .. }) => assert_eq!(size, 12345),
            other => panic!("expected CreateService, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn flush_sends_ranges_only_and_adopts_the_ack_seq() {
        let (client, to_client, mut from_client, _d) = rig().await;
        client.shared_write("svc", 100, &[1, 2, 3]).await.unwrap();
        let fut = client.flush_shared("svc");
        let drive = async {
            let ClientMessage::RangesChanged(r) = recv_or_fail(&mut from_client).await else {
                panic!("expected RangesChanged");
            };
            assert_eq!(r.file_id, 5);
            assert_eq!(
                r.ranges,
                vec![commy_wire::ByteRange {
                    offset: 100,
                    len: 3
                }]
            );
            to_client.send(ack(&r.request_id, 12)).unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert_eq!(res.unwrap(), 12);
        // Nothing changed since: a second flush sends nothing and does not wait.
        assert_eq!(client.flush_shared("svc").await.unwrap(), 0);
        assert!(from_client.try_recv().is_err());
    }

    #[tokio::test]
    async fn flush_without_an_ack_times_out() {
        let (client, _to_client, mut from_client, _d) = rig().await;
        client.shared_write("svc", 0, &[1]).await.unwrap();
        let res = client
            .flush_shared_with_timeout("svc", Duration::from_millis(100))
            .await;
        assert!(matches!(res, Err(CommyError::Timeout)), "{res:?}");
        assert!(from_client.try_recv().is_ok(), "RangesChanged was sent");
    }

    #[tokio::test]
    async fn ack_for_another_request_is_not_accepted() {
        let (client, to_client, mut from_client, _d) = rig().await;
        client.shared_write("svc", 0, &[1]).await.unwrap();
        let fut = client.flush_shared_with_timeout("svc", Duration::from_millis(150));
        let drive = async {
            let _ = recv_or_fail(&mut from_client).await;
            to_client.send(ack("someone-else", 9)).unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(matches!(res, Err(CommyError::Timeout)), "{res:?}");
    }

    #[tokio::test]
    async fn ranges_updated_during_poll_is_rebaselined_and_not_flushed() {
        let (client, to_client, mut from_client, _d) = rig().await;
        // A foreign process wrote bytes 50..52 of the shared file.
        {
            let mut shared = client.shared.write().await;
            assert!(shared
                .get_mut("svc")
                .unwrap()
                .foreign_write_for_test(50, &[8, 8]));
        }
        to_client
            .send(ServerMessage::RangesUpdated(commy_wire::RangesUpdated {
                file_id: 5,
                seq: 3,
                ranges: vec![commy_wire::ByteRange { offset: 50, len: 2 }],
            }))
            .unwrap();
        assert!(client
            .poll_shared_updates(Duration::from_millis(200))
            .await
            .unwrap());
        assert_eq!(client.flush_shared("svc").await.unwrap(), 0);
        assert!(from_client.try_recv().is_err(), "foreign write echoed back");
    }

    #[tokio::test]
    async fn poll_with_nothing_pending_returns_false() {
        let (client, _to_client, _from_client, _d) = rig().await;
        assert!(!client
            .poll_shared_updates(Duration::from_millis(50))
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn a_locally_mapped_writer_is_not_told_about_its_own_write() {
        let (client, to_client, mut from_client, _d) = rig().await;
        client.shared_write("svc", 100, b"hi").await.unwrap();
        let fut = client.flush_shared("svc");
        let drive = async {
            let ClientMessage::RangesChanged(r) = recv_or_fail(&mut from_client).await else {
                panic!("expected RangesChanged");
            };
            to_client.send(ack(&r.request_id, 4)).unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert_eq!(res.unwrap(), 4);
        // The server sends the writer nothing for its own flush: the poll reports nothing applied.
        assert!(!client
            .poll_shared_updates(Duration::from_millis(150))
            .await
            .unwrap());
        assert_eq!(&client.shared_read("svc", 100, 2).await.unwrap()[..], b"hi");
        assert_eq!(client.flush_shared("svc").await.unwrap(), 0);
        assert!(
            from_client.try_recv().is_err(),
            "a second flush sent something"
        );
    }

    #[tokio::test]
    async fn unknown_service_is_not_found_and_out_of_bounds_is_invalid_offset() {
        let (client, _t, _f, _d) = rig().await;
        assert!(matches!(
            client.shared_write("nope", 0, &[1]).await,
            Err(CommyError::NotFound(_))
        ));
        assert!(matches!(
            client.flush_shared("nope").await,
            Err(CommyError::NotFound(_))
        ));
        assert!(matches!(
            client.shared_write("svc", 8191, &[1, 2]).await,
            Err(CommyError::InvalidOffset(_))
        ));
    }
}

#[cfg(test)]
mod remote_tests {
    use super::*;
    use crate::message::{ClientMessage, ServerMessage};
    use commy_wire::{RangeFrame, ResyncDone};
    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

    async fn rig() -> (
        Client,
        UnboundedSender<ServerMessage>,
        UnboundedReceiver<ClientMessage>,
    ) {
        let (conn, to_client, from_client) = Connection::new_for_test();
        let client = Client::new("wss://localhost:9000");
        client.inject_connection_for_test(conn).await;
        (client, to_client, from_client)
    }

    fn offer(rid: &str) -> ServerMessage {
        ServerMessage::ServiceFilePath(commy_wire::ServiceFilePath {
            request_id: rid.to_string(),
            service_id: "svc".to_string(),
            file_id: 4,
            path: None,
            nonce_path: None,
        })
    }

    fn frame(offset: u64, data: &[u8]) -> ServerMessage {
        ServerMessage::Range(RangeFrame {
            file_id: 4,
            seq: 6,
            offset,
            data: data.to_vec(),
        })
    }

    async fn open(
        client: &Client,
        to_client: &UnboundedSender<ServerMessage>,
        from_client: &mut UnboundedReceiver<ClientMessage>,
    ) -> Result<u32> {
        let fut = client.open_remote("svc");
        let drive = async {
            let ClientMessage::GetServiceFilePath(g) = recv_or_fail(from_client).await else {
                panic!("expected GetServiceFilePath");
            };
            to_client.send(offer(&g.request_id)).unwrap();
            let ClientMessage::Resync(r) = recv_or_fail(from_client).await else {
                panic!("expected Resync");
            };
            assert_eq!(r.file_id, 4);
            // The snapshot arrives in two frames, then ResyncDone.
            to_client.send(frame(0, &[1, 2, 3, 4])).unwrap();
            to_client.send(frame(4, &[5, 6, 7, 8])).unwrap();
            to_client
                .send(ServerMessage::ResyncDone(ResyncDone {
                    request_id: r.request_id,
                    file_id: 4,
                    seq: 6,
                    size: 8,
                }))
                .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        res
    }

    #[tokio::test]
    async fn open_remote_builds_the_mirror_from_the_resync_frames() {
        let (client, to_client, mut from_client) = rig().await;
        assert_eq!(
            open(&client, &to_client, &mut from_client).await.unwrap(),
            4
        );
        let shared = client.shared.read().await;
        let f = shared.get("svc").unwrap();
        assert!(!f.is_local());
        assert_eq!(f.view(), &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(f.seq(), 6);
    }

    /// Mutation misses in `open_remote_with_timeout`: a frame for another file, a `ResyncDone` or an error for
    /// another request are not part of this resync; an error naming this resync ends it.
    #[tokio::test]
    async fn open_remote_ignores_noise_for_other_files_and_requests() {
        let (client, to_client, mut from_client) = rig().await;
        let fut = client.open_remote("svc");
        let drive = async {
            let ClientMessage::GetServiceFilePath(g) = recv_or_fail(&mut from_client).await else {
                panic!("expected GetServiceFilePath");
            };
            to_client.send(offer(&g.request_id)).unwrap();
            let ClientMessage::Resync(r) = recv_or_fail(&mut from_client).await else {
                panic!("expected Resync");
            };
            // Noise first: another file's frame, another request's refusal and completion.
            to_client
                .send(ServerMessage::Range(RangeFrame {
                    file_id: 99,
                    seq: 1,
                    offset: 0,
                    data: vec![0xEE; 8],
                }))
                .unwrap();
            to_client
                .send(ServerMessage::Error {
                    code: crate::message::ErrorCode::PermissionDenied,
                    message: "not yours".into(),
                    request_id: Some("another-request".into()),
                })
                .unwrap();
            to_client
                .send(ServerMessage::ResyncDone(ResyncDone {
                    request_id: "another-request".into(),
                    file_id: 4,
                    seq: 1,
                    size: 2,
                }))
                .unwrap();
            to_client.send(frame(0, &[1, 2, 3, 4])).unwrap();
            to_client
                .send(ServerMessage::ResyncDone(ResyncDone {
                    request_id: r.request_id,
                    file_id: 4,
                    seq: 6,
                    size: 4,
                }))
                .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert_eq!(res.unwrap(), 4);
        let shared = client.shared.read().await;
        let f = shared.get("svc").unwrap();
        assert_eq!(
            f.view(),
            &[1, 2, 3, 4],
            "only this file's frames, sized by this resync"
        );
        drop(shared);

        let fut = client.open_remote("svc");
        let drive = async {
            let ClientMessage::GetServiceFilePath(g) = recv_or_fail(&mut from_client).await else {
                panic!("expected GetServiceFilePath");
            };
            to_client.send(offer(&g.request_id)).unwrap();
            let ClientMessage::Resync(r) = recv_or_fail(&mut from_client).await else {
                panic!("expected Resync");
            };
            to_client
                .send(ServerMessage::Error {
                    code: crate::message::ErrorCode::NotFound,
                    message: "gone".into(),
                    request_id: Some(r.request_id),
                })
                .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(matches!(res, Err(CommyError::NotFound(_))), "{res:?}");
    }

    #[tokio::test]
    async fn flush_remote_sends_frames_then_flush_end_with_base_seq_and_adopts_ack() {
        let (client, to_client, mut from_client) = rig().await;
        open(&client, &to_client, &mut from_client).await.unwrap();
        client.shared_write("svc", 2, &[9, 9]).await.unwrap();
        let fut = client.flush_shared("svc");
        let drive = async {
            let ClientMessage::Range(f) = recv_or_fail(&mut from_client).await else {
                panic!("expected a range frame first");
            };
            assert_eq!((f.file_id, f.seq, f.offset), (4, 6, 2));
            assert_eq!(f.data, vec![9, 9]);
            let ClientMessage::FlushEnd(e) = recv_or_fail(&mut from_client).await else {
                panic!("expected FlushEnd after the frames");
            };
            to_client
                .send(ServerMessage::FlushAck(commy_wire::FlushAck {
                    request_id: e.request_id,
                    file_id: 4,
                    seq: 7,
                }))
                .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert_eq!(res.unwrap(), 7);
        assert_eq!(client.flush_shared("svc").await.unwrap(), 0);
        assert!(from_client.try_recv().is_err(), "nothing left to flush");
    }

    /// README: `shared_write` sends nothing; `flush_shared` reports the changed range.
    #[tokio::test]
    async fn a_write_sends_nothing_until_it_is_flushed() {
        let (client, to_client, mut from_client) = rig().await;
        open(&client, &to_client, &mut from_client).await.unwrap();
        client.shared_write("svc", 2, b"hi").await.unwrap();
        assert!(from_client.try_recv().is_err(), "a write sent something");
        let fut = client.flush_shared("svc");
        let drive = async {
            let ClientMessage::Range(r) = recv_or_fail(&mut from_client).await else {
                panic!("expected the changed range");
            };
            assert_eq!((r.offset, r.data.as_slice()), (2, &b"hi"[..]));
            let ClientMessage::FlushEnd(e) = recv_or_fail(&mut from_client).await else {
                panic!("expected FlushEnd");
            };
            to_client
                .send(ServerMessage::FlushAck(commy_wire::FlushAck {
                    request_id: e.request_id,
                    file_id: e.file_id,
                    seq: 9,
                }))
                .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert_eq!(res.unwrap(), 9);
    }

    /// README: "your own writes are not applied back to you". After a write and its flush, a poll
    /// reports nothing (only other members' updates are `true`), the bytes stay as written and a
    /// second flush has nothing left to send.
    #[tokio::test]
    async fn your_own_write_is_not_applied_back_to_you() {
        let (client, to_client, mut from_client) = rig().await;
        open(&client, &to_client, &mut from_client).await.unwrap();
        client.shared_write("svc", 2, b"hi").await.unwrap();
        let fut = client.flush_shared("svc");
        let drive = async {
            let ClientMessage::Range(_) = recv_or_fail(&mut from_client).await else {
                panic!("expected the changed range");
            };
            let ClientMessage::FlushEnd(e) = recv_or_fail(&mut from_client).await else {
                panic!("expected FlushEnd");
            };
            to_client
                .send(ServerMessage::FlushAck(commy_wire::FlushAck {
                    request_id: e.request_id,
                    file_id: e.file_id,
                    seq: 3,
                }))
                .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        res.unwrap();
        assert!(
            !client
                .poll_shared_updates(Duration::from_millis(150))
                .await
                .unwrap(),
            "the writer was told about its own write"
        );
        assert_eq!(&client.shared_read("svc", 2, 2).await.unwrap()[..], b"hi");
        assert_eq!(client.flush_shared("svc").await.unwrap(), 0);
        assert!(
            from_client.try_recv().is_err(),
            "a second flush sent something"
        );
    }

    #[tokio::test]
    async fn inbound_frame_updates_the_mirror_without_echoing() {
        let (client, to_client, mut from_client) = rig().await;
        open(&client, &to_client, &mut from_client).await.unwrap();
        to_client.send(frame(0, &[42])).unwrap();
        assert!(client
            .poll_shared_updates(Duration::from_millis(200))
            .await
            .unwrap());
        assert_eq!(client.shared.read().await.get("svc").unwrap().view()[0], 42);
        assert_eq!(client.flush_shared("svc").await.unwrap(), 0);
        assert!(from_client.try_recv().is_err(), "inbound bytes echoed back");
    }

    #[tokio::test]
    async fn resync_frame_outside_the_file_is_rejected() {
        let (client, to_client, mut from_client) = rig().await;
        let fut = client.open_remote("svc");
        let drive = async {
            let ClientMessage::GetServiceFilePath(g) = recv_or_fail(&mut from_client).await else {
                panic!("expected GetServiceFilePath");
            };
            to_client.send(offer(&g.request_id)).unwrap();
            let ClientMessage::Resync(r) = recv_or_fail(&mut from_client).await else {
                panic!("expected Resync");
            };
            to_client.send(frame(6, &[1, 2, 3, 4])).unwrap();
            to_client
                .send(ServerMessage::ResyncDone(ResyncDone {
                    request_id: r.request_id,
                    file_id: 4,
                    seq: 1,
                    size: 8,
                }))
                .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(matches!(res, Err(CommyError::InvalidMessage(_))), "{res:?}");
        assert!(client.shared.read().await.get("svc").is_none());
    }

    #[tokio::test]
    async fn resync_without_done_times_out() {
        let (client, to_client, mut from_client) = rig().await;
        let fut = client.open_remote_with_timeout("svc", Duration::from_millis(150));
        let drive = async {
            let ClientMessage::GetServiceFilePath(g) = recv_or_fail(&mut from_client).await else {
                panic!("expected GetServiceFilePath");
            };
            to_client.send(offer(&g.request_id)).unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(matches!(res, Err(CommyError::Timeout)), "{res:?}");
    }
}

#[cfg(test)]
mod rotation_tests {
    use super::*;
    use crate::local_map::LocalMap;
    use crate::message::{ClientMessage, ServerMessage};
    use commy_wire::{
        ByteRange, FlushAck, Loss, LossKind, RotateReason, RotationAccepted, RotationCommit,
        RotationPending,
    };
    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

    struct Rig {
        client: Client,
        to_client: UnboundedSender<ServerMessage>,
        from_client: UnboundedReceiver<ClientMessage>,
        dir: tempfile::TempDir,
    }

    /// A client with `svc` mapped locally (file id 5, 8 KiB).
    async fn rig() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("old.bin");
        let n = dir.path().join("n");
        std::fs::write(&f, vec![0u8; 8192]).unwrap();
        std::fs::write(&n, "x").unwrap();
        let LocalMapOutcome::Local(m) = LocalMap::open(&f, &n) else {
            panic!("local mode expected");
        };
        let (conn, to_client, from_client) = Connection::new_for_test();
        let client = Client::new("wss://localhost:9000");
        client.inject_connection_for_test(conn).await;
        client
            .shared
            .write()
            .await
            .insert("svc".to_string(), SharedFile::new(*m, 5));
        Rig {
            client,
            to_client,
            from_client,
            dir,
        }
    }

    fn pending(rid: &str) -> RotationPending {
        RotationPending {
            rotation_id: rid.to_string(),
            service_id: "svc".to_string(),
            file_id: 5,
            deadline_ms: 400,
            fill_ms: 400,
        }
    }

    fn commit(rid: &str, reason: RotateReason) -> RotationCommit {
        RotationCommit {
            rotation_id: rid.to_string(),
            service_id: "svc".to_string(),
            reason,
            old_file_id: 5,
            new_file_id: 6,
            size: 16384,
        }
    }

    /// Server side of the local handshake for the new file (id 6).
    async fn serve_new_local_file(
        to_client: &UnboundedSender<ServerMessage>,
        from_client: &mut UnboundedReceiver<ClientMessage>,
        dir: &std::path::Path,
        size: usize,
    ) {
        let svc = dir.join("new.bin");
        let non = dir.join("new.nonce");
        std::fs::write(&svc, vec![0u8; size]).unwrap();
        std::fs::write(&non, "fresh-nonce").unwrap();
        let ClientMessage::GetServiceFilePath(g) = recv_or_fail(from_client).await else {
            panic!("expected GetServiceFilePath");
        };
        to_client
            .send(ServerMessage::ServiceFilePath(
                commy_wire::ServiceFilePath {
                    request_id: g.request_id,
                    service_id: "svc".to_string(),
                    file_id: 6,
                    path: Some(svc.to_string_lossy().into_owned()),
                    nonce_path: Some(non.to_string_lossy().into_owned()),
                },
            ))
            .unwrap();
        let ClientMessage::ConfirmLocal(c) = recv_or_fail(from_client).await else {
            panic!("expected ConfirmLocal");
        };
        assert_eq!(c.file_id, 6);
        assert_eq!(c.nonce, "fresh-nonce", "a fresh nonce, not the old one");
        to_client
            .send(ServerMessage::ConfirmLocalAck(
                commy_wire::ConfirmLocalAck {
                    request_id: c.request_id,
                    file_id: 6,
                },
            ))
            .unwrap();
    }

    #[tokio::test]
    async fn resize_drain_flushes_then_drains_then_switches_to_the_new_file() {
        let Rig {
            client,
            to_client,
            mut from_client,
            dir,
        } = rig().await;
        client.shared_write("svc", 100, &[1, 2, 3]).await.unwrap();
        let p = pending("rot1");
        let fut = client.drain_for_rotation(&p);
        let drive = async {
            // 1. flush into the OLD file
            let ClientMessage::RangesChanged(r) = recv_or_fail(&mut from_client).await else {
                panic!("expected the flush first");
            };
            assert_eq!(r.file_id, 5);
            to_client
                .send(ServerMessage::FlushAck(FlushAck {
                    request_id: r.request_id,
                    file_id: 5,
                    seq: 9,
                }))
                .unwrap();
            // 2. drained, with the last flushed seq
            let ClientMessage::RotationDrained(d) = recv_or_fail(&mut from_client).await else {
                panic!("expected RotationDrained");
            };
            assert_eq!((d.rotation_id.as_str(), d.file_id, d.seq), ("rot1", 5, 9));
            // 3. commit, then the handshake for the new file
            to_client
                .send(ServerMessage::RotationCommit(commit(
                    "rot1",
                    RotateReason::Resize,
                )))
                .unwrap();
            serve_new_local_file(&to_client, &mut from_client, dir.path(), 16384).await;
        };
        let (res, ()) = tokio::join!(fut, drive);
        let RotationOutcome::Committed(c) = res.unwrap() else {
            panic!("expected Committed");
        };
        assert_eq!(c.new_file_id, 6);
        let shared = client.shared.read().await;
        let f = shared.get("svc").unwrap();
        assert_eq!(f.file_id(), 6);
        assert!(!f.is_draining());
        assert!(
            f.view().iter().all(|b| *b == 0),
            "old-offset writes must not be replayed after a resize"
        );
        assert_eq!(f.view().len(), 16384);
    }

    async fn expect_drained(
        to_client: &UnboundedSender<ServerMessage>,
        from_client: &mut UnboundedReceiver<ClientMessage>,
    ) {
        // Nothing unflushed: straight to RotationDrained.
        let ClientMessage::RotationDrained(d) = recv_or_fail(from_client).await else {
            panic!("expected RotationDrained");
        };
        assert_eq!(d.file_id, 5);
        let _ = to_client;
    }

    fn aborted(rid: &str) -> commy_wire::RotationAborted {
        commy_wire::RotationAborted {
            rotation_id: rid.to_string(),
            service_id: "svc".to_string(),
            file_id: 5,
            reason: commy_wire::AbortReason::FillTimeout,
        }
    }

    fn prepared(rid: &str, path: Option<String>, size: u64) -> commy_wire::RotationPrepared {
        commy_wire::RotationPrepared {
            rotation_id: rid.to_string(),
            service_id: "svc".to_string(),
            old_file_id: 5,
            new_file_id: 6,
            size,
            path,
        }
    }

    #[tokio::test]
    async fn abort_after_drain_reopens_writes_on_the_old_file_and_ignores_other_rotations() {
        let Rig {
            client,
            to_client,
            mut from_client,
            ..
        } = rig().await;
        let p = pending("rotA");
        let fut = client.drain_for_rotation(&p);
        let drive = async {
            expect_drained(&to_client, &mut from_client).await;
            // Another rotation's abort is not ours.
            to_client
                .send(ServerMessage::RotationAborted(aborted("other")))
                .unwrap();
            assert!(client.shared_write("svc", 0, &[1]).await.is_err());
            to_client
                .send(ServerMessage::RotationAborted(aborted("rotA")))
                .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(matches!(res.unwrap(), RotationOutcome::Aborted(a) if a.rotation_id == "rotA"));
        let shared = client.shared.read().await;
        let f = shared.get("svc").unwrap();
        assert_eq!(f.file_id(), 5, "still on the old file");
        assert!(!f.is_draining());
        drop(shared);
        client.shared_write("svc", 0, &[1]).await.unwrap();
    }

    #[tokio::test]
    async fn first_terminal_message_wins_a_later_commit_is_not_read() {
        let Rig {
            client,
            to_client,
            mut from_client,
            ..
        } = rig().await;
        let p = pending("rotB");
        let fut = client.drain_for_rotation(&p);
        let drive = async {
            expect_drained(&to_client, &mut from_client).await;
            to_client
                .send(ServerMessage::RotationAborted(aborted("rotB")))
                .unwrap();
            to_client
                .send(ServerMessage::RotationCommit(commit(
                    "rotB",
                    RotateReason::Resize,
                )))
                .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(matches!(res.unwrap(), RotationOutcome::Aborted(_)));
        assert_eq!(
            client.shared.read().await.get("svc").unwrap().file_id(),
            5,
            "the late commit must not switch the mapping"
        );
    }

    #[tokio::test]
    async fn requester_fills_a_local_prepared_file_then_commits() {
        let Rig {
            client,
            to_client,
            mut from_client,
            dir,
        } = rig().await;
        let prep_path = dir.path().join("prep.bin");
        std::fs::write(&prep_path, vec![0u8; 16384]).unwrap();
        let p = pending("rotC");
        let fut = async {
            let RotationOutcome::Prepared(r) = client.drain_for_rotation(&p).await.unwrap() else {
                panic!("requester must get Prepared");
            };
            let mut fill = client.begin_fill(&p, &r).unwrap();
            assert_eq!(fill.size(), 16384);
            assert!(fill.write(16383, &[1, 2]).is_err(), "past the end");
            fill.write(100, b"new shape").unwrap();
            client.finish_fill(fill).await.unwrap()
        };
        let drive = async {
            expect_drained(&to_client, &mut from_client).await;
            to_client
                .send(ServerMessage::RotationPrepared(prepared(
                    "rotC",
                    Some(prep_path.to_string_lossy().into_owned()),
                    16384,
                )))
                .unwrap();
            let ClientMessage::RotationFilled(f) = recv_or_fail(&mut from_client).await else {
                panic!("expected RotationFilled");
            };
            assert_eq!(f.rotation_id, "rotC");
            assert_eq!(&std::fs::read(&prep_path).unwrap()[100..109], b"new shape");
            to_client
                .send(ServerMessage::RotationCommit(commit(
                    "rotC",
                    RotateReason::Resize,
                )))
                .unwrap();
            serve_new_local_file(&to_client, &mut from_client, dir.path(), 16384).await;
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(matches!(res, RotationOutcome::Committed(_)));
        assert_eq!(client.shared.read().await.get("svc").unwrap().file_id(), 6);
    }

    #[tokio::test]
    async fn requester_fills_a_remote_prepared_file_as_frames_then_sees_the_abort() {
        let Rig {
            client,
            to_client,
            mut from_client,
            ..
        } = rig().await;
        let p = pending("rotD");
        let fut = async {
            let RotationOutcome::Prepared(r) = client.drain_for_rotation(&p).await.unwrap() else {
                panic!("requester must get Prepared");
            };
            let mut fill = client.begin_fill(&p, &r).unwrap();
            fill.write(8, b"remote").unwrap();
            client.finish_fill(fill).await.unwrap()
        };
        let drive = async {
            expect_drained(&to_client, &mut from_client).await;
            to_client
                .send(ServerMessage::RotationPrepared(prepared(
                    "rotD", None, 4096,
                )))
                .unwrap();
            // Only the non-zero run travels, for the NEW file id, seq 0, absolute offsets.
            let ClientMessage::Range(frame) = recv_or_fail(&mut from_client).await else {
                panic!("expected a range frame");
            };
            assert_eq!(
                (
                    frame.file_id,
                    frame.seq,
                    frame.offset,
                    frame.data.as_slice()
                ),
                (6, 0, 8, &b"remote"[..])
            );
            let ClientMessage::FlushEnd(e) = recv_or_fail(&mut from_client).await else {
                panic!("expected FlushEnd");
            };
            assert_eq!(e.file_id, 6);
            to_client
                .send(ServerMessage::FlushAck(FlushAck {
                    request_id: e.request_id,
                    file_id: 6,
                    seq: 0,
                }))
                .unwrap();
            let ClientMessage::RotationFilled(_) = recv_or_fail(&mut from_client).await else {
                panic!("expected RotationFilled");
            };
            to_client
                .send(ServerMessage::RotationAborted(aborted("rotD")))
                .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(matches!(res, RotationOutcome::Aborted(_)));
        assert!(!client.shared.read().await.get("svc").unwrap().is_draining());
    }

    #[tokio::test]
    async fn requester_can_abort_the_fill() {
        let Rig {
            client,
            to_client,
            mut from_client,
            ..
        } = rig().await;
        let p = pending("rotE");
        let fut = async {
            let RotationOutcome::Prepared(r) = client.drain_for_rotation(&p).await.unwrap() else {
                panic!("requester must get Prepared");
            };
            let fill = client.begin_fill(&p, &r).unwrap();
            client.abort_fill(fill).await.unwrap()
        };
        let drive = async {
            expect_drained(&to_client, &mut from_client).await;
            to_client
                .send(ServerMessage::RotationPrepared(prepared(
                    "rotE", None, 4096,
                )))
                .unwrap();
            let ClientMessage::RotationAbort(a) = recv_or_fail(&mut from_client).await else {
                panic!("expected RotationAbort");
            };
            assert_eq!(a.rotation_id, "rotE");
            to_client
                .send(ServerMessage::RotationAborted(
                    commy_wire::RotationAborted {
                        reason: commy_wire::AbortReason::RequesterAbort,
                        ..aborted("rotE")
                    },
                ))
                .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(matches!(res, RotationOutcome::Aborted(a)
            if a.reason == commy_wire::AbortReason::RequesterAbort));
    }

    #[test]
    fn begin_fill_refuses_a_bad_size_or_path() {
        let c = Client::new("wss://localhost:9000");
        let p = pending("x");
        assert!(c.begin_fill(&p, &prepared("x", None, 0)).is_err());
        assert!(c
            .begin_fill(&p, &prepared("x", Some("/no/such/file".into()), 4096))
            .is_err());
    }

    #[tokio::test]
    async fn writes_are_refused_while_draining() {
        let Rig { client, .. } = rig().await;
        client
            .shared
            .write()
            .await
            .get_mut("svc")
            .unwrap()
            .set_draining(true);
        assert!(matches!(
            client.shared_write("svc", 0, &[1]).await,
            Err(CommyError::InvalidState(_))
        ));
    }

    #[tokio::test]
    async fn drain_sends_drained_then_keeps_waiting_for_the_commit() {
        let Rig {
            client,
            to_client: _keep,
            mut from_client,
            ..
        } = rig().await;
        let mut p = pending("rot2");
        p.deadline_ms = 10;
        // No data to flush, so the drain goes straight to RotationDrained; the commit never comes.
        // The grace period is 5 s, so shorten the wait by racing a timeout around the call.
        let res =
            tokio::time::timeout(Duration::from_millis(300), client.drain_for_rotation(&p)).await;
        assert!(res.is_err(), "still waiting for the commit");
        assert!(matches!(
            recv_or_fail(&mut from_client).await,
            ClientMessage::RotationDrained(_)
        ));
    }

    #[tokio::test]
    async fn revocation_carries_unflushed_writes_into_the_new_file() {
        let Rig {
            client,
            to_client,
            mut from_client,
            dir,
        } = rig().await;
        client.shared_write("svc", 100, &[7, 7]).await.unwrap();
        let c = commit("rot3", RotateReason::Revocation);
        let fut = client.complete_rotation(&c);
        let drive = async {
            serve_new_local_file(&to_client, &mut from_client, dir.path(), 16384).await;
            // The carried write is flushed to the NEW file id.
            let ClientMessage::RangesChanged(r) = recv_or_fail(&mut from_client).await else {
                panic!("expected the carried write to be flushed");
            };
            assert_eq!(r.file_id, 6);
            assert_eq!(
                r.ranges,
                vec![ByteRange {
                    offset: 100,
                    len: 2
                }]
            );
            to_client
                .send(ServerMessage::FlushAck(FlushAck {
                    request_id: r.request_id,
                    file_id: 6,
                    seq: 1,
                }))
                .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        res.unwrap();
        let shared = client.shared.read().await;
        assert_eq!(&shared.get("svc").unwrap().view()[100..102], &[7, 7]);
    }

    #[tokio::test]
    async fn duplicate_commit_is_ignored() {
        let Rig {
            client,
            mut from_client,
            ..
        } = rig().await;
        let mut c = commit("old", RotateReason::Resize);
        c.new_file_id = 5;
        client.complete_rotation(&c).await.unwrap();
        assert!(
            from_client.try_recv().is_err(),
            "no handshake for a duplicate"
        );
        assert_eq!(client.shared.read().await.get("svc").unwrap().file_id(), 5);
    }

    #[tokio::test]
    async fn commit_naming_the_wrong_old_file_is_refused() {
        let Rig { client, .. } = rig().await;
        let mut c = commit("r", RotateReason::Resize);
        c.old_file_id = 99;
        assert!(matches!(
            client.complete_rotation(&c).await,
            Err(CommyError::InvalidState(_))
        ));
        assert_eq!(client.shared.read().await.get("svc").unwrap().file_id(), 5);
    }

    #[tokio::test]
    async fn loss_revoked_drops_the_mapping_but_resync_overwrote_keeps_it() {
        let Rig {
            client, to_client, ..
        } = rig().await;
        let loss = |kind| {
            ServerMessage::Loss(Loss {
                service_id: "svc".to_string(),
                file_id: 5,
                kind,
                ranges: vec![],
            })
        };
        to_client.send(loss(LossKind::ResyncOverwrote)).unwrap();
        assert!(matches!(
            client.poll_shared_events(Duration::from_millis(200)).await,
            Ok(SharedEvent::Loss(_))
        ));
        assert!(client.shared.read().await.contains_key("svc"));
        to_client.send(loss(LossKind::Revoked)).unwrap();
        assert!(matches!(
            client.poll_shared_events(Duration::from_millis(200)).await,
            Ok(SharedEvent::Loss(_))
        ));
        assert!(!client.shared.read().await.contains_key("svc"));
    }

    #[tokio::test]
    async fn pending_and_commit_are_reported_as_events() {
        let Rig {
            client, to_client, ..
        } = rig().await;
        to_client
            .send(ServerMessage::RotationPending(pending("a")))
            .unwrap();
        assert!(matches!(
            client.poll_shared_events(Duration::from_millis(200)).await,
            Ok(SharedEvent::RotationPending(_))
        ));
        to_client
            .send(ServerMessage::RotationCommit(commit(
                "a",
                RotateReason::Resize,
            )))
            .unwrap();
        assert!(matches!(
            client.poll_shared_events(Duration::from_millis(200)).await,
            Ok(SharedEvent::RotationCommit(_))
        ));
    }

    #[tokio::test]
    async fn request_rotation_validates_then_returns_the_rotation_id() {
        let Rig {
            client,
            to_client,
            mut from_client,
            ..
        } = rig().await;
        // RESIZE without new_size never leaves the client.
        let bad = client
            .request_rotation("svc", RotateReason::Resize, None, None)
            .await;
        assert!(matches!(bad, Err(CommyError::InvalidRequest(_))), "{bad:?}");
        assert!(from_client.try_recv().is_err());
        let fut = client.request_rotation("svc", RotateReason::Resize, Some(16384), None);
        let drive = async {
            let ClientMessage::RotateRequest(r) = recv_or_fail(&mut from_client).await else {
                panic!("expected RotateRequest");
            };
            assert_eq!(r.new_size, Some(16384));
            to_client
                .send(ServerMessage::RotationAccepted(RotationAccepted {
                    request_id: r.request_id,
                    rotation_id: "rot-9".to_string(),
                }))
                .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert_eq!(res.unwrap(), "rot-9");
    }

    /// Mutation misses at the reply guards of `request_rotation`: an acceptance or a refusal for
    /// another request is skipped; a refusal naming this request is this call's error.
    #[tokio::test]
    async fn request_rotation_skips_replies_for_other_requests() {
        let Rig {
            client,
            to_client,
            mut from_client,
            ..
        } = rig().await;
        let fut = client.request_rotation("svc", RotateReason::Resize, Some(16384), None);
        let drive = async {
            let ClientMessage::RotateRequest(r) = recv_or_fail(&mut from_client).await else {
                panic!("expected RotateRequest");
            };
            to_client
                .send(ServerMessage::RotationAccepted(RotationAccepted {
                    request_id: "someone-else".into(),
                    rotation_id: "rot-other".into(),
                }))
                .unwrap();
            to_client
                .send(ServerMessage::Error {
                    code: crate::message::ErrorCode::PermissionDenied,
                    message: "not yours".into(),
                    request_id: Some("someone-else".into()),
                })
                .unwrap();
            to_client
                .send(ServerMessage::Error {
                    code: crate::message::ErrorCode::PermissionDenied,
                    message: "mine".into(),
                    request_id: Some(r.request_id),
                })
                .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(
            matches!(res, Err(CommyError::PermissionDenied(_))),
            "{res:?}"
        );
    }

    /// Mutation misses at the guards of `await_rotation_end`: a commit or an abort for another
    /// rotation is not this rotation's end.
    #[tokio::test]
    async fn await_rotation_end_ignores_other_rotations() {
        let Rig {
            client, to_client, ..
        } = rig().await;
        to_client
            .send(ServerMessage::RotationCommit(commit(
                "other",
                RotateReason::Resize,
            )))
            .unwrap();
        to_client
            .send(ServerMessage::RotationAborted(aborted("other")))
            .unwrap();
        to_client
            .send(ServerMessage::RotationAborted(aborted("mine")))
            .unwrap();
        let bound = tokio::time::Instant::now() + Duration::from_secs(2);
        let out = client
            .await_rotation_end("svc", "mine", bound, false)
            .await
            .unwrap();
        match out {
            RotationOutcome::Aborted(a) => assert_eq!(a.rotation_id, "mine"),
            other => panic!("expected Aborted for this rotation, got {other:?}"),
        }
    }

    fn loss_for(service: &str) -> ServerMessage {
        ServerMessage::Loss(Loss {
            service_id: service.to_string(),
            file_id: 5,
            kind: LossKind::Revoked,
            ranges: vec![],
        })
    }

    /// Mutation misses at the loss guard of `await_rotation_end`: another service's loss is not
    /// ours; this service's loss ends the wait with the mapping dropped.
    #[tokio::test]
    async fn await_rotation_end_drops_only_its_own_service_on_a_loss() {
        let Rig {
            client, to_client, ..
        } = rig().await;
        to_client.send(loss_for("another-service")).unwrap();
        to_client
            .send(ServerMessage::RotationAborted(aborted("mine")))
            .unwrap();
        let bound = tokio::time::Instant::now() + Duration::from_secs(2);
        let out = client
            .await_rotation_end("svc", "mine", bound, false)
            .await
            .unwrap();
        assert!(matches!(out, RotationOutcome::Aborted(_)), "{out:?}");
        assert!(client.shared.read().await.contains_key("svc"));

        to_client.send(loss_for("svc")).unwrap();
        let bound = tokio::time::Instant::now() + Duration::from_secs(2);
        let res = client.await_rotation_end("svc", "mine", bound, false).await;
        assert!(matches!(res, Err(CommyError::InvalidState(_))), "{res:?}");
        assert!(!client.shared.read().await.contains_key("svc"));
    }

    /// Mutation misses at the prepared guard of `await_rotation_end`: only a requester that asked
    /// to stop on `RotationPrepared` stops, and only for its own rotation.
    #[tokio::test]
    async fn await_rotation_end_stops_on_prepared_only_when_asked_and_for_its_rotation() {
        let Rig {
            client, to_client, ..
        } = rig().await;
        // Not asked: a prepared notice is passed over and the abort ends the wait.
        to_client
            .send(ServerMessage::RotationPrepared(prepared(
                "mine", None, 4096,
            )))
            .unwrap();
        to_client
            .send(ServerMessage::RotationAborted(aborted("mine")))
            .unwrap();
        let bound = tokio::time::Instant::now() + Duration::from_secs(2);
        let out = client
            .await_rotation_end("svc", "mine", bound, false)
            .await
            .unwrap();
        assert!(matches!(out, RotationOutcome::Aborted(_)), "{out:?}");

        // Asked: another rotation's prepared notice is skipped, ours stops the wait.
        to_client
            .send(ServerMessage::RotationPrepared(prepared("other", None, 1)))
            .unwrap();
        to_client
            .send(ServerMessage::RotationPrepared(prepared(
                "mine", None, 4096,
            )))
            .unwrap();
        let bound = tokio::time::Instant::now() + Duration::from_secs(2);
        let out = client
            .await_rotation_end("svc", "mine", bound, true)
            .await
            .unwrap();
        match out {
            RotationOutcome::Prepared(r) => {
                assert_eq!((r.rotation_id.as_str(), r.size), ("mine", 4096))
            }
            other => panic!("expected Prepared for this rotation, got {other:?}"),
        }
    }

    /// Mutation misses in the rotation deadlines: without an end of the rotation, `drain_for_rotation`
    /// gives up after `deadline_ms + fill_ms + 5 s`, and `finish_fill` / `abort_fill` after
    /// `fill_ms + 5 s` (5.8 s and 5.4 s here; a `+` turned into `-` lands at 5.0 s or 4.6 s).
    #[tokio::test]
    async fn the_rotation_waits_give_up_after_their_full_bound() {
        let p = pending("rotT");
        let long_enough = Duration::from_millis(5_300)..Duration::from_millis(9_000);

        // drain_for_rotation: the requester path would stop at Prepared; here nothing ends it.
        // Keep the whole rig: dropping its receiving end would fail the sends.
        let rig_a = rig().await;
        let t = std::time::Instant::now();
        let res = rig_a.client.drain_for_rotation(&p).await;
        assert!(matches!(res, Err(CommyError::Timeout)), "{res:?}");
        assert!(
            long_enough.contains(&t.elapsed()),
            "drain: {:?}",
            t.elapsed()
        );

        // finish_fill and abort_fill: get a fill from a Prepared notice, then let the end never come.
        for abort in [false, true] {
            let Rig {
                client,
                to_client,
                mut from_client,
                ..
            } = rig().await;
            to_client
                .send(ServerMessage::RotationPrepared(prepared(
                    "rotT", None, 4096,
                )))
                .unwrap();
            let RotationOutcome::Prepared(r) = client.drain_for_rotation(&p).await.unwrap() else {
                panic!("requester must get Prepared");
            };
            let fill = client.begin_fill(&p, &r).unwrap();
            let t = std::time::Instant::now();
            let res = if abort {
                client.abort_fill(fill).await
            } else {
                // finish_fill first waits for the flush ack of the filled file: answer it, and
                // leave the end of the rotation unanswered.
                let drive = async {
                    loop {
                        if let ClientMessage::FlushEnd(e) = recv_or_fail(&mut from_client).await {
                            to_client
                                .send(ServerMessage::FlushAck(FlushAck {
                                    request_id: e.request_id,
                                    file_id: e.file_id,
                                    seq: 1,
                                }))
                                .unwrap();
                            break;
                        }
                    }
                };
                let (res, ()) = tokio::join!(client.finish_fill(fill), drive);
                res
            };
            assert!(
                matches!(res, Err(CommyError::Timeout)),
                "abort={abort}: {res:?}"
            );
            assert!(
                long_enough.contains(&t.elapsed()),
                "abort={abort}: {:?}",
                t.elapsed()
            );
        }
    }

    /// Mutation misses in `apply_event`: prepared and aborted notices are reported as events, and
    /// a range update that changes nothing is not reported as an update.
    #[tokio::test]
    async fn prepared_and_aborted_are_events_and_an_update_for_no_mapped_file_is_none() {
        let Rig {
            client, to_client, ..
        } = rig().await;
        to_client
            .send(ServerMessage::RotationPrepared(prepared("p", None, 4096)))
            .unwrap();
        assert!(matches!(
            client.poll_shared_events(Duration::from_millis(200)).await,
            Ok(SharedEvent::RotationPrepared(p)) if p.rotation_id == "p"
        ));
        to_client
            .send(ServerMessage::RotationAborted(aborted("a")))
            .unwrap();
        assert!(matches!(
            client.poll_shared_events(Duration::from_millis(200)).await,
            Ok(SharedEvent::RotationAborted(a)) if a.rotation_id == "a"
        ));
        to_client
            .send(ServerMessage::RangesUpdated(commy_wire::RangesUpdated {
                file_id: 77,
                seq: 1,
                ranges: vec![ByteRange { offset: 0, len: 1 }],
            }))
            .unwrap();
        assert!(matches!(
            client.poll_shared_events(Duration::from_millis(200)).await,
            Ok(SharedEvent::None)
        ));
    }
}

#[cfg(test)]
mod grant_tests {
    use super::*;
    use crate::connection::Connection;
    use crate::message::{ClientMessage, ServerMessage};

    async fn client() -> (
        Client,
        tokio::sync::mpsc::UnboundedSender<ServerMessage>,
        tokio::sync::mpsc::UnboundedReceiver<ClientMessage>,
    ) {
        let (conn, to_client, from_client) = Connection::new_for_test();
        let client = Client::new("wss://localhost:9000");
        client.inject_connection_for_test(conn).await;
        (client, to_client, from_client)
    }

    #[tokio::test]
    async fn grant_sends_the_request_and_waits_for_its_ack() {
        let (c, to, mut from) = client().await;
        let fut = c.grant("bob", Some("svc"), &["service:read", "service:write"]);
        let drive = async {
            let ClientMessage::Grant(g) = recv_or_fail(&mut from).await else {
                panic!("expected Grant");
            };
            assert_eq!(g.client_id, "bob");
            assert_eq!(g.service_id.as_deref(), Some("svc"));
            assert_eq!(g.permissions, ["service:read", "service:write"]);
            // An ack for another request is not ours.
            to.send(ServerMessage::GrantAck(commy_wire::GrantAck {
                request_id: "other".into(),
            }))
            .unwrap();
            to.send(ServerMessage::GrantAck(commy_wire::GrantAck {
                request_id: g.request_id,
            }))
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        res.unwrap();
    }

    #[tokio::test]
    async fn revoke_and_list_grants_round_trip() {
        let (c, to, mut from) = client().await;
        let fut = c.revoke("bob", Some("svc"), &[]);
        let drive = async {
            let ClientMessage::Revoke(r) = recv_or_fail(&mut from).await else {
                panic!("expected Revoke");
            };
            assert!(r.permissions.is_empty());
            to.send(ServerMessage::GrantAck(commy_wire::GrantAck {
                request_id: r.request_id,
            }))
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        res.unwrap();

        let fut = c.list_grants(Some("bob"), None);
        let drive = async {
            let ClientMessage::ListGrants(l) = recv_or_fail(&mut from).await else {
                panic!("expected ListGrants");
            };
            assert_eq!((l.client_id.as_deref(), l.service_id), (Some("bob"), None));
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
        let entries = res.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].permissions, ["service:read"]);
    }

    #[tokio::test]
    async fn read_audit_sends_the_request_matches_its_reply_and_verifies() {
        let (c, to, mut from) = client().await;
        let fut = c.read_audit("acme", Some(4), Some(10));
        let drive = async {
            let ClientMessage::ReadAudit(r) = recv_or_fail(&mut from).await else {
                panic!("expected ReadAudit");
            };
            assert_eq!((r.after, r.limit), (Some(4), Some(10)));
            let entry = |seq: u64| commy_wire::AuditEntry {
                seq,
                ts_ms: 1,
                line: "l".into(),
                prev: String::new(),
                hash: commy_wire::audit_hash_v2(seq, 1, "", Some("acme"), "l"),
            };
            // Another request's reply is not ours.
            to.send(ServerMessage::AuditEvents(commy_wire::AuditEvents {
                request_id: "other".into(),
                entries: vec![],
                head: None,
                more: false,
            }))
            .unwrap();
            to.send(ServerMessage::AuditEvents(commy_wire::AuditEvents {
                request_id: r.request_id,
                entries: vec![entry(5)],
                head: None,
                more: true,
            }))
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        let page = res.unwrap();
        assert_eq!(page.entries.len(), 1);
        assert!(page.more);
    }

    #[tokio::test]
    async fn read_audit_refuses_a_tampered_entry_and_a_wrong_reply_type() {
        let (c, to, mut from) = client().await;
        let fut = c.read_audit("acme", None, None);
        let drive = async {
            let ClientMessage::ReadAudit(r) = recv_or_fail(&mut from).await else {
                panic!("expected ReadAudit");
            };
            let mut e = commy_wire::AuditEntry {
                seq: 5,
                ts_ms: 1,
                line: "l".into(),
                prev: String::new(),
                hash: commy_wire::audit_hash_v2(5, 1, "", Some("acme"), "l"),
            };
            e.line = "tampered".into();
            to.send(ServerMessage::AuditEvents(commy_wire::AuditEvents {
                request_id: r.request_id,
                entries: vec![e],
                head: None,
                more: false,
            }))
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(matches!(res, Err(CommyError::InvalidMessage(_))), "{res:?}");

        // The same request id answered with another reply type is an error, not a panic.
        let fut = c.read_audit("acme", None, None);
        let drive = async {
            let ClientMessage::ReadAudit(r) = recv_or_fail(&mut from).await else {
                panic!("expected ReadAudit");
            };
            to.send(ServerMessage::Grants(commy_wire::Grants {
                request_id: r.request_id,
                entries: vec![],
            }))
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(matches!(res, Err(CommyError::InvalidMessage(_))), "{res:?}");
    }

    #[tokio::test]
    async fn read_audit_refuses_limit_zero_before_sending_and_surfaces_server_errors() {
        let (c, to, mut from) = client().await;
        assert!(matches!(
            c.read_audit("acme", None, Some(0)).await,
            Err(CommyError::InvalidRequest(_))
        ));
        assert!(from.try_recv().is_err(), "nothing was sent");
        let fut = c.read_audit("acme", None, None);
        let drive = async {
            let ClientMessage::ReadAudit(r) = recv_or_fail(&mut from).await else {
                panic!("expected ReadAudit");
            };
            to.send(ServerMessage::Error {
                code: crate::message::ErrorCode::PermissionDenied,
                message: "no".into(),
                request_id: Some(r.request_id),
            })
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(
            matches!(res, Err(CommyError::PermissionDenied(_))),
            "{res:?}"
        );
    }

    #[tokio::test]
    async fn set_local_mapping_returns_the_confirmed_state() {
        let (c, to, mut from) = client().await;
        let fut = c.set_local_mapping("svc", true);
        let drive = async {
            let ClientMessage::SetLocalMapping(m) = recv_or_fail(&mut from).await else {
                panic!("expected SetLocalMapping");
            };
            assert_eq!((m.service_id.as_str(), m.enabled), ("svc", true));
            to.send(ServerMessage::LocalMappingAck(
                commy_wire::LocalMappingAck {
                    request_id: "other".into(),
                    service_id: "svc".into(),
                    enabled: false,
                },
            ))
            .unwrap();
            to.send(ServerMessage::LocalMappingAck(
                commy_wire::LocalMappingAck {
                    request_id: m.request_id,
                    service_id: "svc".into(),
                    enabled: true,
                },
            ))
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(res.unwrap(), "the ack for another request must be ignored");
    }

    #[tokio::test]
    async fn set_local_mapping_surfaces_a_refusal() {
        let (c, to, _from) = client().await;
        to.send(ServerMessage::Error {
            code: crate::message::ErrorCode::PermissionDenied,
            message: "not an admin".into(),
            request_id: None,
        })
        .unwrap();
        assert!(matches!(
            c.set_local_mapping("svc", true).await,
            Err(CommyError::PermissionDenied(_))
        ));
    }

    #[tokio::test]
    async fn an_error_naming_another_request_is_not_this_requests_reply() {
        let (c, to, mut from) = client().await;
        let fut = c.grant("bob", None, &["tenant:read"]);
        let drive = async {
            let ClientMessage::Grant(g) = recv_or_fail(&mut from).await else {
                panic!("expected Grant");
            };
            // Someone else's refusal arrives first; it must not become this grant's result.
            to.send(ServerMessage::Error {
                code: crate::message::ErrorCode::PermissionDenied,
                message: "not yours".into(),
                request_id: Some("another-request".into()),
            })
            .unwrap();
            to.send(ServerMessage::GrantAck(commy_wire::GrantAck {
                request_id: g.request_id,
            }))
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        res.unwrap();
    }

    /// Another request's refusal must not become this call's result (mutation misses: the `is_reply(.., || true)` guards).
    #[tokio::test]
    async fn create_service_and_create_tenant_ignore_an_error_naming_another_request() {
        let (c, to, mut from) = client().await;
        c.inject_auth_for_test("t").await;

        let fut = c.create_service("t", "svc", 64);
        let drive = async {
            let ClientMessage::CreateService { request_id, .. } = recv_or_fail(&mut from).await
            else {
                panic!("expected CreateService");
            };
            to.send(ServerMessage::Error {
                code: crate::message::ErrorCode::PermissionDenied,
                message: "not yours".into(),
                request_id: Some("another-request".into()),
            })
            .unwrap();
            to.send(ServerMessage::Service {
                service_id: "sid".into(),
                service_name: "svc".into(),
                tenant_id: "t".into(),
                size: None,
                file_path: None,
                request_id,
            })
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert_eq!(res.unwrap(), "sid");

        let fut = c.create_tenant("t2", "Tenant Two");
        let drive = async {
            let ClientMessage::CreateTenant { request_id, .. } = recv_or_fail(&mut from).await
            else {
                panic!("expected CreateTenant");
            };
            to.send(ServerMessage::Error {
                code: crate::message::ErrorCode::PermissionDenied,
                message: "not yours".into(),
                request_id: Some("another-request".into()),
            })
            .unwrap();
            to.send(ServerMessage::TenantResult {
                success: true,
                tenant_id: "t2".into(),
                message: String::new(),
                request_id,
            })
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert_eq!(res.unwrap(), "t2");
    }

    /// A stale authentication result and another request's refusal must not decide this login
    /// (mutation misses at the `r.request_id == request_id` and `erid` guards of `_authenticate_impl`).
    #[tokio::test]
    async fn authenticate_ignores_a_result_and_an_error_naming_another_request() {
        let (c, to, mut from) = client().await;
        let fut = c.authenticate(
            "tenant_a",
            crate::message::AuthCredentials::ApiKey { key: "k".into() },
        );
        let drive = async {
            let ClientMessage::Authenticate(a) = recv_or_fail(&mut from).await else {
                panic!("expected Authenticate");
            };
            let result = |request_id: String, success: bool| {
                ServerMessage::AuthenticationResult(commy_wire::AuthenticationResult {
                    request_id,
                    success,
                    message: "m".to_string(),
                    server_version: "0.1.0".to_string(),
                    client_id: None,
                    permissions: None,
                    expires_in_seconds: None,
                })
            };
            to.send(result("another-request".into(), false)).unwrap();
            to.send(ServerMessage::Error {
                code: crate::message::ErrorCode::PermissionDenied,
                message: "not yours".into(),
                request_id: Some("another-request".into()),
            })
            .unwrap();
            to.send(result(a.request_id, true)).unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(res.is_ok(), "{res:?}");
    }

    #[tokio::test]
    async fn get_service_ignores_an_error_naming_another_request() {
        let (c, to, mut from) = client().await;
        c.inject_auth_for_test("t").await;
        let fut = c.get_service("t", "svc");
        let drive = async {
            let ClientMessage::GetService { request_id, .. } = recv_or_fail(&mut from).await else {
                panic!("expected GetService");
            };
            to.send(ServerMessage::Error {
                code: crate::message::ErrorCode::NotFound,
                message: "not yours".into(),
                request_id: Some("another-request".into()),
            })
            .unwrap();
            to.send(ServerMessage::Service {
                service_id: "sid".into(),
                service_name: "svc".into(),
                tenant_id: "t".into(),
                size: None,
                file_path: Some("/f".into()),
                request_id,
            })
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert_eq!(res.unwrap().id, "sid");
    }

    #[tokio::test]
    async fn an_error_naming_this_request_and_new_wire_codes_reach_the_caller() {
        let (c, to, mut from) = client().await;
        let fut = c.grant("bob", None, &["tenant:read"]);
        let drive = async {
            let ClientMessage::Grant(g) = recv_or_fail(&mut from).await else {
                panic!("expected Grant");
            };
            to.send(ServerMessage::Error {
                code: crate::message::ErrorCode::RateLimited,
                message: "slow down".into(),
                request_id: Some(g.request_id),
            })
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(matches!(res, Err(CommyError::Other(m)) if m.contains("Rate limited")));
        assert!(matches!(
            CommyError::from(crate::message::ErrorCode::Unauthenticated),
            CommyError::Unauthorized(_)
        ));
    }

    #[tokio::test]
    async fn invalid_grants_are_refused_before_sending_and_server_errors_surface() {
        let (c, to, mut from) = client().await;
        assert!(matches!(
            c.grant("", None, &["tenant:read"]).await,
            Err(CommyError::InvalidRequest(_))
        ));
        assert!(matches!(
            c.grant("bob", None, &[]).await,
            Err(CommyError::InvalidRequest(_))
        ));
        assert!(from.try_recv().is_err(), "nothing may have been sent");
        to.send(ServerMessage::Error {
            code: crate::message::ErrorCode::PermissionDenied,
            message: "no".into(),
            request_id: None,
        })
        .unwrap();
        assert!(matches!(
            c.grant("bob", None, &["tenant:read"]).await,
            Err(CommyError::PermissionDenied(_))
        ));
    }

    fn service_reply(name: &str) -> crate::message::ServerMessage {
        crate::message::ServerMessage::Service {
            service_id: format!("id-{name}"),
            service_name: name.to_string(),
            tenant_id: "tenant_a".to_string(),
            file_path: None,
            request_id: None,
            size: None,
        }
    }

    /// audit-3: the replies carry no request id, so a late reply to an earlier call (queued ahead
    /// of the real one) must not be returned as the answer to the next call.
    #[tokio::test]
    async fn test_get_service_skips_a_stale_reply_for_another_service() {
        let (conn, server_tx, _client_rx) = crate::connection::Connection::new_for_test();
        server_tx.send(service_reply("old")).unwrap();
        server_tx.send(service_reply("new")).unwrap();
        let client = Client::new("wss://test");
        client.inject_auth_for_test("tenant_a").await;
        client.inject_connection_for_test(conn).await;
        let svc = client.get_service("tenant_a", "new").await.unwrap();
        assert_eq!(svc.id, "id-new", "got the stale reply meant for 'old'");
    }

    /// audit-3: `create_service` used to return whichever `Service` came first.
    #[tokio::test]
    async fn test_create_service_skips_a_stale_reply_for_another_service() {
        let (conn, server_tx, _client_rx) = crate::connection::Connection::new_for_test();
        server_tx.send(service_reply("old")).unwrap();
        server_tx.send(service_reply("new")).unwrap();
        let client = Client::new("wss://test");
        client.inject_auth_for_test("tenant_a").await;
        client.inject_connection_for_test(conn).await;
        let id = client
            .create_service("tenant_a", "new", 4096)
            .await
            .unwrap();
        assert_eq!(id, "id-new");
    }

    /// audit-3: `create_tenant` used to take a stale refusal for another tenant as its own.
    #[tokio::test]
    async fn test_create_tenant_skips_a_stale_reply_for_another_tenant() {
        let (conn, server_tx, _client_rx) = crate::connection::Connection::new_for_test();
        server_tx
            .send(crate::message::ServerMessage::TenantResult {
                success: false,
                tenant_id: "old".to_string(),
                message: "denied".to_string(),
                request_id: None,
            })
            .unwrap();
        server_tx
            .send(crate::message::ServerMessage::TenantResult {
                success: true,
                tenant_id: "new".to_string(),
                message: "created".to_string(),
                request_id: None,
            })
            .unwrap();
        let client = Client::new("wss://test");
        client.inject_auth_for_test("admin").await;
        client.inject_connection_for_test(conn).await;
        assert_eq!(client.create_tenant("new", "New").await.unwrap(), "new");
    }

    // ── request_id matching (the server echoes it from commy 0.27.14) ─────────────────────────

    /// A client wired to a mock connection; returns the sender of server messages and the
    /// receiver of what the client sent.
    async fn echo_rig() -> (
        std::sync::Arc<Client>,
        tokio::sync::mpsc::UnboundedSender<crate::message::ServerMessage>,
        tokio::sync::mpsc::UnboundedReceiver<crate::message::ClientMessage>,
    ) {
        let (conn, server_tx, client_rx) = crate::connection::Connection::new_for_test();
        let client = std::sync::Arc::new(Client::new("wss://test"));
        client.inject_auth_for_test("tenant_a").await;
        client.inject_connection_for_test(conn).await;
        (client, server_tx, client_rx)
    }

    /// The next message the client sent, or `None` if it sent nothing within 3 s: a mutated call that
    /// sends nothing must fail the test, not leave it waiting.
    async fn next_sent(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::message::ClientMessage>,
    ) -> Option<crate::message::ClientMessage> {
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .ok()
            .flatten()
    }

    fn sent_id(m: Option<crate::message::ClientMessage>) -> String {
        use crate::message::ClientMessage as C;
        match m.expect("the call sent nothing") {
            C::CreateTenant { request_id, .. }
            | C::DeleteTenant { request_id, .. }
            | C::GetService { request_id, .. }
            | C::DeleteService { request_id, .. }
            | C::Heartbeat { request_id, .. } => request_id.expect("no request_id was sent"),
            other => panic!("unexpected message {other:?}"),
        }
    }

    fn result_reply(id: &str, success: bool) -> crate::message::ServerMessage {
        crate::message::ServerMessage::Result {
            request_id: id.to_string(),
            success,
            message: "m".to_string(),
        }
    }

    /// Names cannot tell two calls for the same service apart; the echoed id can.
    #[tokio::test]
    async fn test_get_service_takes_the_reply_that_echoes_its_request_id() {
        let (client, server_tx, mut client_rx) = echo_rig().await;
        let c = client.clone();
        let h = tokio::spawn(async move { c.get_service("tenant_a", "svc").await });
        let id = sent_id(next_sent(&mut client_rx).await);
        let reply = |sid: &str, echo: &str| crate::message::ServerMessage::Service {
            service_id: sid.to_string(),
            service_name: "svc".to_string(),
            tenant_id: "tenant_a".to_string(),
            file_path: None,
            request_id: Some(echo.to_string()),
            size: None,
        };
        server_tx.send(reply("id-stale", "someone-else")).unwrap();
        server_tx.send(reply("id-mine", &id)).unwrap();
        assert_eq!(h.await.unwrap().unwrap().id, "id-mine");
    }

    #[tokio::test]
    async fn test_create_tenant_takes_the_reply_that_echoes_its_request_id() {
        let (client, server_tx, mut client_rx) = echo_rig().await;
        let c = client.clone();
        let h = tokio::spawn(async move { c.create_tenant("new", "New").await });
        let id = sent_id(next_sent(&mut client_rx).await);
        let reply = |ok: bool, echo: &str| crate::message::ServerMessage::TenantResult {
            success: ok,
            tenant_id: "new".to_string(),
            message: "m".to_string(),
            request_id: Some(echo.to_string()),
        };
        server_tx.send(reply(false, "someone-else")).unwrap();
        server_tx.send(reply(true, &id)).unwrap();
        assert_eq!(h.await.unwrap().unwrap(), "new");
    }

    /// An error that echoes another request is not this call's error.
    #[tokio::test]
    async fn test_delete_tenant_skips_an_error_echoing_another_request() {
        let (client, server_tx, mut client_rx) = echo_rig().await;
        let c = client.clone();
        let h = tokio::spawn(async move { c.delete_tenant("tenant_a").await });
        let id = sent_id(next_sent(&mut client_rx).await);
        server_tx
            .send(crate::message::ServerMessage::Error {
                code: crate::message::ErrorCode::NotFound,
                message: "m".to_string(),
                request_id: Some("someone-else".to_string()),
            })
            .unwrap();
        server_tx.send(result_reply(&id, true)).unwrap();
        h.await.unwrap().unwrap();
    }

    /// The bug itself: a delete times out, its late `Result` arrives while the next delete waits.
    #[tokio::test]
    async fn test_delete_service_skips_the_late_result_of_a_call_that_timed_out() {
        let (client, server_tx, mut client_rx) = echo_rig().await;
        let first = client
            .delete_service_waiting("tenant_a", "a", Duration::from_millis(30))
            .await;
        assert!(matches!(first, Err(CommyError::Timeout)));
        let stale_id = sent_id(next_sent(&mut client_rx).await);
        let c = client.clone();
        let h = tokio::spawn(async move { c.delete_service("tenant_a", "b").await });
        let id = sent_id(next_sent(&mut client_rx).await);
        server_tx.send(result_reply(&stale_id, false)).unwrap();
        server_tx.send(result_reply(&id, true)).unwrap();
        h.await.unwrap().unwrap();
    }

    /// A server older than commy 0.27.14 puts a random id in `Result`: still the answer.
    #[tokio::test]
    async fn test_delete_service_accepts_a_result_with_a_random_id_from_an_older_server() {
        let (client, server_tx, mut client_rx) = echo_rig().await;
        let c = client.clone();
        let h = tokio::spawn(async move { c.delete_service("tenant_a", "a").await });
        let _ = sent_id(next_sent(&mut client_rx).await);
        server_tx.send(result_reply("a-random-uuid", true)).unwrap();
        h.await.unwrap().unwrap();
    }

    /// A heartbeat takes its own reply only; the other one is not eaten.
    #[tokio::test]
    async fn test_heartbeat_takes_the_reply_that_echoes_its_request_id() {
        let (client, server_tx, mut client_rx) = echo_rig().await;
        let c = client.clone();
        let h = tokio::spawn(async move { c.heartbeat().await });
        let id = sent_id(next_sent(&mut client_rx).await);
        let reply = |echo: &str| crate::message::ServerMessage::Heartbeat {
            timestamp: "t".to_string(),
            request_id: Some(echo.to_string()),
        };
        server_tx.send(reply("someone-else")).unwrap();
        server_tx.send(reply(&id)).unwrap();
        // The answer ends the wait at once; a heartbeat that never recognised it would sit out
        // the whole `CALL_WAIT` and still return Ok.
        tokio::time::timeout(Duration::from_secs(3), h)
            .await
            .expect("the heartbeat must end on its own reply")
            .unwrap()
            .unwrap();
        // Both were read: the first skipped, the second taken. Nothing is left queued.
        let guard = client.connection.read().await;
        let left =
            tokio::time::timeout(Duration::from_millis(30), guard.as_ref().unwrap().recv()).await;
        assert!(left.is_err(), "a reply was left behind: {left:?}");
    }

    #[test]
    fn test_request_id_is_on_the_wire_only_when_set() {
        let with = serde_json::to_value(crate::message::ClientMessage::DeleteTenant {
            tenant_id: "t".to_string(),
            request_id: Some("r".to_string()),
        })
        .unwrap();
        assert_eq!(with["data"]["request_id"], "r");
        let without = serde_json::to_value(crate::message::ClientMessage::DeleteTenant {
            tenant_id: "t".to_string(),
            request_id: None,
        })
        .unwrap();
        assert!(without["data"].get("request_id").is_none());
        // An older server's reply has no request_id at all.
        let old: crate::message::ServerMessage = serde_json::from_value(serde_json::json!(
            {"type":"Heartbeat","data":{"timestamp":"t"}}
        ))
        .unwrap();
        assert!(matches!(
            old,
            crate::message::ServerMessage::Heartbeat {
                request_id: None,
                ..
            }
        ));
    }

    // ── issue #60: a push that arrives while a call waits is kept, not discarded ──────────────

    fn push_pending(rid: &str) -> crate::message::ServerMessage {
        crate::message::ServerMessage::RotationPending(commy_wire::RotationPending {
            rotation_id: rid.to_string(),
            service_id: "svc".to_string(),
            file_id: 5,
            deadline_ms: 400,
            fill_ms: 400,
        })
    }

    /// A push that arrives between a call and its reply is still there for the next poll.
    #[tokio::test]
    async fn test_a_push_arriving_during_a_heartbeat_wait_is_still_delivered() {
        let (client, server_tx, mut client_rx) = echo_rig().await;
        let c = client.clone();
        let h = tokio::spawn(async move { c.heartbeat().await });
        let id = sent_id(next_sent(&mut client_rx).await);
        server_tx.send(push_pending("r1")).unwrap();
        server_tx
            .send(crate::message::ServerMessage::Heartbeat {
                timestamp: "t".to_string(),
                request_id: Some(id),
            })
            .unwrap();
        h.await.unwrap().unwrap();
        match client
            .poll_shared_events(Duration::from_millis(50))
            .await
            .unwrap()
        {
            SharedEvent::RotationPending(p) => assert_eq!(p.rotation_id, "r1"),
            other => panic!("the push was lost: {other:?}"),
        }
    }

    /// Several pushes kept across a wait come back in the order they arrived, before anything newer.
    #[tokio::test]
    async fn test_kept_pushes_are_delivered_in_arrival_order_before_newer_ones() {
        let (client, server_tx, mut client_rx) = echo_rig().await;
        let c = client.clone();
        let h = tokio::spawn(async move { c.delete_tenant("tenant_a").await });
        let id = sent_id(next_sent(&mut client_rx).await);
        server_tx.send(push_pending("r1")).unwrap();
        server_tx.send(push_pending("r2")).unwrap();
        server_tx.send(result_reply(&id, true)).unwrap();
        h.await.unwrap().unwrap();
        server_tx.send(push_pending("r3")).unwrap();
        let mut seen = Vec::new();
        for _ in 0..3 {
            if let SharedEvent::RotationPending(p) = client
                .poll_shared_events(Duration::from_millis(50))
                .await
                .unwrap()
            {
                seen.push(p.rotation_id);
            }
        }
        assert_eq!(seen, ["r1", "r2", "r3"]);
    }

    /// A reply that echoes another request is still dropped, not kept as if it were a push.
    #[tokio::test]
    async fn test_a_stale_reply_is_not_kept_as_a_push() {
        let (client, server_tx, mut client_rx) = echo_rig().await;
        let c = client.clone();
        let h = tokio::spawn(async move { c.delete_tenant("tenant_a").await });
        let id = sent_id(next_sent(&mut client_rx).await);
        server_tx
            .send(crate::message::ServerMessage::Error {
                code: crate::message::ErrorCode::NotFound,
                message: "m".to_string(),
                request_id: Some("someone-else".to_string()),
            })
            .unwrap();
        server_tx.send(result_reply(&id, true)).unwrap();
        h.await.unwrap().unwrap();
        let e = client
            .poll_shared_events(Duration::from_millis(30))
            .await
            .unwrap();
        assert!(matches!(e, SharedEvent::None), "kept a stale reply: {e:?}");
    }

    /// The older waits keep pushes too (here `grant`).
    #[tokio::test]
    async fn test_a_push_arriving_during_a_grant_wait_is_still_delivered() {
        let (client, server_tx, mut client_rx) = echo_rig().await;
        let c = client.clone();
        let h = tokio::spawn(async move { c.grant("bob", None, &["tenant:read"]).await });
        let id = match client_rx.recv().await {
            Some(crate::message::ClientMessage::Grant(g)) => g.request_id,
            other => panic!("unexpected {other:?}"),
        };
        server_tx.send(push_pending("r1")).unwrap();
        server_tx
            .send(crate::message::ServerMessage::GrantAck(
                commy_wire::GrantAck { request_id: id },
            ))
            .unwrap();
        h.await.unwrap().unwrap();
        let e = client
            .poll_shared_events(Duration::from_millis(50))
            .await
            .unwrap();
        assert!(matches!(e, SharedEvent::RotationPending(_)), "lost: {e:?}");
    }

    /// Mutation misses at the reply guards of `grant_round_trip`: an ack or a list for another
    /// request is not this call's answer.
    #[tokio::test]
    async fn grant_replies_for_other_requests_are_not_taken_for_the_answer() {
        let (c, to, mut from) = client().await;
        let fut = c.grant("bob", None, &["tenant:read"]);
        let drive = async {
            let ClientMessage::Grant(g) = recv_or_fail(&mut from).await else {
                panic!("expected Grant");
            };
            to.send(ServerMessage::GrantAck(commy_wire::GrantAck {
                request_id: "another-request".into(),
            }))
            .unwrap();
            to.send(ServerMessage::Error {
                code: crate::message::ErrorCode::PermissionDenied,
                message: "no".into(),
                request_id: Some(g.request_id),
            })
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        assert!(res.is_err(), "the refusal is this call's answer: {res:?}");

        let fut = c.list_grants(Some("bob"), None);
        let drive = async {
            let ClientMessage::ListGrants(l) = recv_or_fail(&mut from).await else {
                panic!("expected ListGrants");
            };
            let entry = |id: &str| commy_wire::GrantEntry {
                client_id: id.into(),
                service_id: None,
                permissions: vec!["tenant:read".into()],
            };
            to.send(ServerMessage::Grants(commy_wire::Grants {
                request_id: "another-request".into(),
                entries: vec![entry("stranger")],
            }))
            .unwrap();
            to.send(ServerMessage::Grants(commy_wire::Grants {
                request_id: l.request_id,
                entries: vec![entry("bob"), entry("bob2")],
            }))
            .unwrap();
        };
        let (res, ()) = tokio::join!(fut, drive);
        let entries = res.unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|e| e.client_id.as_str())
                .collect::<Vec<_>>(),
            ["bob", "bob2"]
        );
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    /// Mutation misses: `idle_seconds` reports the time since the last activity.
    #[tokio::test]
    async fn idle_seconds_reports_the_time_since_the_last_activity() {
        let client = Client::new("wss://localhost:9000");
        client.state.write().await.last_activity =
            jiff::Timestamp::now() - jiff::SignedDuration::from_secs(100);
        let idle = client.idle_seconds().await;
        assert!((99..=102).contains(&idle), "{idle}");
    }

    /// Mutation miss at `abandon`: the list of abandoned ids keeps the newest 64 and drops the oldest.
    #[test]
    fn the_abandoned_list_keeps_the_newest_64() {
        let client = Client::new("wss://localhost:9000");
        for i in 0..100 {
            client.abandon(&format!("id-{i}"));
        }
        assert!(!client.is_abandoned("id-0"));
        assert!(!client.is_abandoned("id-35"));
        assert!(client.is_abandoned("id-36"));
        assert!(client.is_abandoned("id-99"));
    }

    /// Mutation misses at the retry bound of `send_message`: with no attempts allowed it fails at
    /// once; with one allowed it waits out the 1 s backoff and then fails after trying again.
    #[tokio::test]
    async fn a_lost_connection_is_retried_only_within_the_attempt_bound() {
        let mut client = Client::new("wss://127.0.0.1:1");
        client.max_reconnect_attempts = 0;
        let t = std::time::Instant::now();
        let res = client
            .send_message(ClientMessage::Heartbeat {
                client_id: "c".into(),
                request_id: None,
            })
            .await;
        assert!(
            matches!(res, Err(CommyError::ConnectionLost(m)) if m.contains("after 1 reconnection"))
        );
        assert!(
            t.elapsed() < Duration::from_millis(500),
            "no retry allowed: {:?}",
            t.elapsed()
        );

        client.reconnect_attempts.store(0, Ordering::SeqCst);
        client.max_reconnect_attempts = 1;
        let t = std::time::Instant::now();
        let res = client
            .send_message(ClientMessage::Heartbeat {
                client_id: "c".into(),
                request_id: None,
            })
            .await;
        assert!(matches!(res, Err(CommyError::ConnectionLost(_))), "{res:?}");
        assert!(
            t.elapsed() >= Duration::from_millis(900),
            "one retry is allowed, after a 1 s backoff: {:?}",
            t.elapsed()
        );
    }
}
