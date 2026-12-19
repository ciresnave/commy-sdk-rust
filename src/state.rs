// SPDX-License-Identifier: MIT
//! Client state management

use crate::auth::AuthContext;
use crate::connection::ConnectionState;
use crate::service::ServiceManager;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Represents the complete client state
#[derive(Debug)]
pub struct ClientState {
    /// Current connection state
    pub connection_state: ConnectionState,

    /// Active authentication contexts per tenant
    pub auth_contexts: HashMap<String, AuthContext>,

    /// Service manager
    pub services: ServiceManager,

    /// Session ID
    pub session_id: Option<String>,

    /// Client ID
    pub client_id: String,

    /// Server version
    pub server_version: Option<String>,

    /// Last activity timestamp
    pub last_activity: jiff::Timestamp,
}

impl ClientState {
    /// Create a new client state
    pub fn new(client_id: String) -> Self {
        Self {
            connection_state: ConnectionState::Disconnected,
            auth_contexts: HashMap::new(),
            services: ServiceManager::new(),
            session_id: None,
            client_id,
            server_version: None,
            last_activity: jiff::Timestamp::now(),
        }
    }

    /// Update last activity time
    pub fn touch(&mut self) {
        self.last_activity = jiff::Timestamp::now();
    }

    /// Get idle duration in seconds
    pub fn idle_seconds(&self) -> u64 {
        jiff::Timestamp::now()
            .duration_since(self.last_activity)
            .as_secs()
            .max(0) as u64
    }

    /// Add authentication context
    pub fn add_auth_context(&mut self, tenant_id: String, context: AuthContext) {
        self.auth_contexts.insert(tenant_id, context);
    }

    /// Get authentication context for a tenant
    pub fn get_auth_context(&self, tenant_id: &str) -> Option<&AuthContext> {
        self.auth_contexts.get(tenant_id)
    }

    /// Check if authenticated to a tenant
    pub fn is_authenticated_to(&self, tenant_id: &str) -> bool {
        self.auth_contexts.contains_key(tenant_id)
    }

    /// List authenticated tenants
    pub fn authenticated_tenants(&self) -> Vec<&str> {
        self.auth_contexts.keys().map(|s| s.as_str()).collect()
    }

    /// Clear authentication for a tenant
    pub fn clear_auth(&mut self, tenant_id: &str) {
        self.auth_contexts.remove(tenant_id);
    }

    /// Clear all authentication
    pub fn clear_all_auth(&mut self) {
        self.auth_contexts.clear();
    }

    /// Reset to disconnected state
    pub fn reset(&mut self) {
        self.connection_state = ConnectionState::Disconnected;
        self.session_id = None;
        self.auth_contexts.clear();
        self.services.clear();
        self.last_activity = jiff::Timestamp::now();
    }
}

/// Thread-safe shared client state
pub type SharedState = Arc<RwLock<ClientState>>;

/// Create shared state
pub fn create_shared_state(client_id: String) -> SharedState {
    Arc::new(RwLock::new(ClientState::new(client_id)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_client_state_creation() {
        let state = ClientState::new("client_1".to_string());
        assert_eq!(state.client_id, "client_1");
        assert!(state.session_id.is_none());
    }

    #[test]
    fn test_idle_calculation() {
        let mut state = ClientState::new("client_1".to_string());
        state.last_activity = jiff::Timestamp::now() - jiff::SignedDuration::from_secs(10);
        assert!(state.idle_seconds() >= 10);
    }

    #[test]
    fn test_auth_context_management() {
        let mut state = ClientState::new("client_1".to_string());
        let ctx = AuthContext::new("tenant_1".to_string(), vec!["read".to_string()]);

        state.add_auth_context("tenant_1".to_string(), ctx);
        assert!(state.is_authenticated_to("tenant_1"));
        assert_eq!(state.authenticated_tenants().len(), 1);
    }

    #[test]
    fn get_auth_context_returns_the_stored_context_and_none_for_others() {
        let mut state = ClientState::new("client_1".to_string());
        state.add_auth_context(
            "tenant_1".to_string(),
            AuthContext::new("tenant_1".to_string(), vec!["read".to_string()]),
        );
        assert!(state.get_auth_context("tenant_1").is_some());
        assert!(state.get_auth_context("tenant_2").is_none());
    }

    #[test]
    fn test_touch_updates_activity() {
        let mut state = ClientState::new("client_1".to_string());
        state.last_activity = jiff::Timestamp::now() - jiff::SignedDuration::from_secs(60);
        assert!(state.idle_seconds() >= 60);
        state.touch();
        assert!(state.idle_seconds() < 5);
    }

    #[test]
    fn test_is_authenticated_to_false_for_unknown() {
        let state = ClientState::new("client_1".to_string());
        assert!(!state.is_authenticated_to("unknown_tenant"));
    }

    #[test]
    fn test_authenticated_tenants_list_multiple() {
        let mut state = ClientState::new("c".to_string());
        state.add_auth_context("t1".to_string(), AuthContext::new("t1".to_string(), vec![]));
        state.add_auth_context("t2".to_string(), AuthContext::new("t2".to_string(), vec![]));
        let tenants = state.authenticated_tenants();
        assert_eq!(tenants.len(), 2);
    }

    #[test]
    fn test_clear_auth_removes_single_tenant() {
        let mut state = ClientState::new("c".to_string());
        state.add_auth_context("t1".to_string(), AuthContext::new("t1".to_string(), vec![]));
        state.add_auth_context("t2".to_string(), AuthContext::new("t2".to_string(), vec![]));

        state.clear_auth("t1");
        assert!(!state.is_authenticated_to("t1"));
        assert!(state.is_authenticated_to("t2"));
    }

    #[test]
    fn test_clear_all_auth() {
        let mut state = ClientState::new("c".to_string());
        state.add_auth_context("t1".to_string(), AuthContext::new("t1".to_string(), vec![]));
        state.clear_all_auth();
        assert!(state.authenticated_tenants().is_empty());
    }

    #[test]
    fn test_reset_clears_state() {
        let mut state = ClientState::new("c".to_string());
        state.connection_state = crate::connection::ConnectionState::Connected;
        state.session_id = Some("ses123".to_string());
        state.add_auth_context("t1".to_string(), AuthContext::new("t1".to_string(), vec![]));

        state.reset();

        assert_eq!(
            state.connection_state,
            crate::connection::ConnectionState::Disconnected
        );
        assert!(state.session_id.is_none());
        assert!(state.authenticated_tenants().is_empty());
    }

    #[test]
    fn test_create_shared_state() {
        let shared = create_shared_state("my_client".to_string());
        // Just verify it's created and can be locked
        let state = shared.try_read().unwrap();
        assert_eq!(state.client_id, "my_client");
    }

    #[test]
    fn test_reset_clears_services() {
        let mut state = ClientState::new("cli".to_string());
        let svc = crate::service::Service::new(
            "svc_1".to_string(),
            "my_svc".to_string(),
            "tenant_a".to_string(),
            None,
        );
        state.services.register(svc);
        assert_eq!(
            state.services.len(),
            1,
            "precondition: service must be registered"
        );

        state.reset();
        assert_eq!(
            state.services.len(),
            0,
            "reset() must clear the service registry"
        );
    }

    #[test]
    fn test_server_version_persists_after_reset() {
        // server_version is currently NOT cleared by reset() — this test documents
        // that (intentional or not) so any future change is caught.
        let mut state = ClientState::new("cli".to_string());
        state.server_version = Some("1.2.3".to_string());
        state.reset();
        // server_version is not cleared by reset; document current behavior:
        assert_eq!(
            state.server_version,
            Some("1.2.3".to_string()),
            "reset() does not clear server_version (current behavior)"
        );
    }
}
