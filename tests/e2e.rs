// SPDX-License-Identifier: MIT
//! End-to-end: the SDK against a real Commy server over WSS with a real self-signed certificate.
//!
//! Built only with `--features e2e`; `COMMY_BIN` must name a built `commy` binary (CI builds one from
//! ciresnave/commy). The server runs in a temporary directory, on a free loopback port, with
//! development authentication on (the only way to authenticate today).

use commy_sdk_rust::client::{RotationOutcome, SharedEvent};
use commy_sdk_rust::{auth, Client, Session};
use commy_wire::RotateReason;
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

struct Server {
    child: Child,
    bin: String,
    port: u16,
    extra_env: Vec<(String, String)>,
    _dir: tempfile::TempDir,
    url: String,
    cert_pem: String,
}

/// Start the server binary in `dir` (its working directory, so its `commy_state` and tenant
/// directories live there) on `port`, appending to the same logs.
fn spawn_server(
    bin: &str,
    dir: &std::path::Path,
    port: u16,
    extra_env: &[(String, String)],
) -> Child {
    let log = |n: &str| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(n))
            .unwrap()
    };
    Command::new(bin)
        .current_dir(dir)
        .env("COMMY_LISTEN_ADDR", "127.0.0.1")
        .env("COMMY_LISTEN_PORT", port.to_string())
        .env("COMMY_TLS_CERT_PATH", dir.join("cert.pem"))
        .env("COMMY_TLS_KEY_PATH", dir.join("key.pem"))
        .env("COMMY_ALLOW_DEV_AUTH", "1")
        // Anything not starting with postgresql:// or mysql:// selects in-memory auth storage.
        .env("DATABASE_URL", "memory")
        .envs(extra_env.iter().map(|(k, v)| (k, v)))
        .stdout(log("out.log"))
        .stderr(log("err.log"))
        .stdin(Stdio::null())
        .spawn()
        .expect("start the commy server")
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    async fn start() -> Self {
        Self::start_with(&[]).await
    }

    /// Start with extra environment variables for the server (limits and timeouts).
    async fn start_with(extra_env: &[(&str, &str)]) -> Self {
        let extra_env: Vec<(String, String)> = extra_env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let bin = std::env::var("COMMY_BIN")
            .expect("COMMY_BIN must name a built commy server binary for the e2e tests");
        let dir = tempfile::tempdir().unwrap();
        let cert =
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string(), "localhost".into()])
                .unwrap();
        let cert_pem = cert.cert.pem();
        std::fs::write(dir.path().join("cert.pem"), &cert_pem).unwrap();
        std::fs::write(dir.path().join("key.pem"), cert.signing_key.serialize_pem()).unwrap();
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let child = spawn_server(&bin, dir.path(), port, &extra_env);
        let mut server = Server {
            child,
            bin,
            port,
            extra_env,
            _dir: dir,
            url: format!("wss://127.0.0.1:{port}"),
            cert_pem,
        };
        server.wait_ready().await;
        server
    }

    /// Ready when a client can connect.
    async fn wait_ready(&mut self) {
        for _ in 0..100 {
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("server exited early ({status}): {}", self.logs());
            }
            let probe = self.client();
            if probe.connect().await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("server never accepted a connection: {}", self.logs());
    }

    /// Kill the server and start it again on the same port and state directory. Sessions, nonces and
    /// rotations in flight are gone; the service registry and the grants are what must survive.
    async fn restart(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.child = spawn_server(&self.bin, self._dir.path(), self.port, &self.extra_env);
        self.wait_ready().await;
    }

    fn logs(&self) -> String {
        let read = |n: &str| std::fs::read_to_string(self._dir.path().join(n)).unwrap_or_default();
        format!("stdout:\n{}\nstderr:\n{}", read("out.log"), read("err.log"))
    }

    fn client(&self) -> Client {
        Client::new(self.url.clone()).with_tls_root_pem(self.cert_pem.clone())
    }

    /// A connected client authenticated to `tenant`.
    async fn session(&self, tenant: &str) -> Session {
        let c = self.client();
        c.connect().await.expect("connect");
        c.authenticate(tenant, auth::api_key("dev".to_string()))
            .await
            .expect("authenticate")
    }
}

const WAIT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn client_without_the_root_certificate_is_refused() {
    let s = Server::start().await;
    let untrusting = Client::new(s.url.clone());
    assert!(
        untrusting.connect().await.is_err(),
        "a self-signed certificate must not be trusted by default"
    );
}

// Local mode (a shared mapping) needs the server to trust the client as local, which the binary cannot
// yet be told to do (commy C10); only remote mode runs against the binary.

#[tokio::test]
async fn remote_mode_two_clients_exchange_ranges() {
    let s = Server::start().await;
    let a = s.session("t_remote").await;
    let b = s.session("t_remote").await;
    let svc = a.create_service("svc", 65536).await.unwrap();
    let fa = a.open_remote(&svc).await.unwrap();
    let fb = b.open_remote(&svc).await.unwrap();
    assert_eq!(fa, fb, "one service, one file id");

    a.shared_write(&svc, 8, b"remote!").await.unwrap();
    a.flush_shared(&svc).await.unwrap();
    assert!(b.poll_shared_updates(WAIT).await.unwrap(), "B must hear A");
    assert_eq!(b.shared_read(&svc, 8, 7).await.unwrap(), b"remote!");

    b.shared_write(&svc, 64, b"back").await.unwrap();
    b.flush_shared(&svc).await.unwrap();
    assert!(a.poll_shared_updates(WAIT).await.unwrap(), "A must hear B");
    assert_eq!(a.shared_read(&svc, 64, 4).await.unwrap(), b"back");
    // What A applied from B must not echo back as A's own change.
    assert!(matches!(
        b.poll_shared_events(Duration::from_millis(500))
            .await
            .unwrap(),
        SharedEvent::None
    ));
}

/// Poll until the drain barrier opens for this client.
async fn next_pending(c: &Session) -> commy_wire::RotationPending {
    for _ in 0..20 {
        if let SharedEvent::RotationPending(p) = c.poll_shared_events(WAIT).await.unwrap() {
            return p;
        }
    }
    panic!("no RotationPending arrived");
}

/// Two remote clients on one service holding `b"old layout"` at offset 10.
async fn rotation_rig(s: &Server, tenant: &str) -> (Arc<Session>, Arc<Session>, String) {
    let a = Arc::new(s.session(tenant).await);
    let b = Arc::new(s.session(tenant).await);
    let svc = a.create_service("svc", 8192).await.unwrap();
    a.open_remote(&svc).await.unwrap();
    b.open_remote(&svc).await.unwrap();
    a.shared_write(&svc, 10, b"old layout").await.unwrap();
    a.flush_shared(&svc).await.unwrap();
    assert!(b.poll_shared_updates(WAIT).await.unwrap());
    (a, b, svc)
}

#[tokio::test]
async fn resize_rotation_requester_fills_the_new_file_and_everyone_switches() {
    let s = Server::start().await;
    let (a, b, svc) = rotation_rig(&s, "t_resize").await;
    a.request_rotation(&svc, RotateReason::Resize, Some(16384), None)
        .await
        .unwrap();

    let requester = async {
        let p = next_pending(&a).await;
        let RotationOutcome::Prepared(r) = a.drain_for_rotation(&p).await.unwrap() else {
            panic!("the requester must be asked to fill");
        };
        let mut fill = a.begin_fill(&p, &r).unwrap();
        assert_eq!(fill.size(), 16384);
        // The service migrates its own layout: old offset 10 moves to 4096.
        let old = a.shared_read(&svc, 10, 10).await.unwrap();
        fill.write(4096, &old).unwrap();
        a.finish_fill(fill).await.unwrap()
    };
    let member = async {
        let p = next_pending(&b).await;
        b.drain_for_rotation(&p).await.unwrap()
    };
    let (ra, rb) = tokio::join!(requester, member);
    let (RotationOutcome::Committed(ca), RotationOutcome::Committed(cb)) = (ra, rb) else {
        panic!("both must commit");
    };
    assert_eq!(ca.size, 16384);
    assert_eq!(ca.new_file_id, cb.new_file_id);
    assert_ne!(ca.new_file_id, ca.old_file_id);
    for c in [&a, &b] {
        assert_eq!(c.shared_read(&svc, 4096, 10).await.unwrap(), b"old layout");
        assert!(c.shared_read(&svc, 16380, 4).await.is_ok(), "new size");
        assert!(c.shared_read(&svc, 16384, 1).await.is_err());
        // Old-offset bytes are not replayed into the new layout.
        assert_eq!(c.shared_read(&svc, 10, 10).await.unwrap(), vec![0u8; 10]);
    }
    // Writers resume on the new file.
    b.shared_write(&svc, 12000, b"after").await.unwrap();
    b.flush_shared(&svc).await.unwrap();
    assert!(a.poll_shared_updates(WAIT).await.unwrap());
    assert_eq!(a.shared_read(&svc, 12000, 5).await.unwrap(), b"after");
}

#[tokio::test]
async fn resize_rotation_abort_keeps_the_old_file_and_writers_resume() {
    let s = Server::start().await;
    let (a, b, svc) = rotation_rig(&s, "t_abort").await;
    a.request_rotation(&svc, RotateReason::Resize, Some(16384), None)
        .await
        .unwrap();

    let requester = async {
        let p = next_pending(&a).await;
        let RotationOutcome::Prepared(r) = a.drain_for_rotation(&p).await.unwrap() else {
            panic!("the requester must be asked to fill");
        };
        let fill = a.begin_fill(&p, &r).unwrap();
        a.abort_fill(fill).await.unwrap()
    };
    let member = async {
        let p = next_pending(&b).await;
        b.drain_for_rotation(&p).await.unwrap()
    };
    let (ra, rb) = tokio::join!(requester, member);
    assert!(matches!(ra, RotationOutcome::Aborted(_)));
    assert!(matches!(rb, RotationOutcome::Aborted(_)));
    // Still the old file, nothing lost, writes allowed again.
    assert_eq!(a.shared_read(&svc, 10, 10).await.unwrap(), b"old layout");
    assert!(b.shared_read(&svc, 8192, 1).await.is_err(), "old size");
    b.shared_write(&svc, 100, b"resumed").await.unwrap();
    b.flush_shared(&svc).await.unwrap();
    assert!(a.poll_shared_updates(WAIT).await.unwrap());
    assert_eq!(a.shared_read(&svc, 100, 7).await.unwrap(), b"resumed");
}

#[tokio::test]
async fn connect_authenticate_and_disconnect() {
    let s = Server::start().await;
    let c = s.client();
    c.connect().await.expect("connect");
    let ctx = c
        .authenticate("t_auth", auth::api_key("demo_key".to_string()))
        .await
        .expect("dev authentication accepts any credential");
    assert_eq!(ctx.tenant_id(), "t_auth");
    assert_eq!(c.authenticated_tenants().await, vec!["t_auth".to_string()]);
    c.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn service_lifecycle_and_heartbeat() {
    let s = Server::start().await;
    let c = s.session("t_life").await;
    let id = c.create_service("config", 4096).await.unwrap();
    let svc = c.get_service("config").await.unwrap();
    assert_eq!(svc.id, id);
    assert!(
        matches!(
            c.get_service("missing").await,
            Err(commy_sdk_rust::CommyError::NotFound(_))
        ),
        "get_service must not create, and the legacy handler's CamelCase code must read as NotFound"
    );
    c.client().heartbeat().await.unwrap();
    c.client().disconnect().await.unwrap();
}

#[tokio::test]
async fn several_clients_work_at_once() {
    let s = Server::start().await;
    let mut tasks = Vec::new();
    for i in 0..3 {
        let c = s.client();
        tasks.push(tokio::spawn(async move {
            c.connect().await.expect("connect");
            let c = c
                .authenticate(
                    format!("t_multi_{i}"),
                    auth::api_key("demo_key".to_string()),
                )
                .await
                .expect("authenticate");
            c.create_service("svc", 4096).await.expect("create_service");
            c.client().disconnect().await.expect("disconnect");
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
}

#[tokio::test]
async fn grants_can_be_made_listed_and_revoked() {
    let s = Server::start().await;
    let admin = s.session("t_grants").await;
    let svc = admin.create_service("svc", 4096).await.unwrap();

    admin
        .grant("bob", Some(&svc), &["service:read", "service:write"])
        .await
        .unwrap();
    let mine = admin.list_grants(Some("bob"), None).await.unwrap();
    assert_eq!(mine.len(), 1, "{mine:?}");
    assert_eq!(mine[0].service_id.as_deref(), Some(svc.as_str()));
    let mut perms = mine[0].permissions.clone();
    perms.sort();
    assert_eq!(perms, ["service:read", "service:write"]);

    admin
        .revoke("bob", Some(&svc), &["service:write"])
        .await
        .unwrap();
    let after = admin.list_grants(Some("bob"), None).await.unwrap();
    assert_eq!(after[0].permissions, ["service:read"]);

    // A bad request is refused by the SDK, an unknown service by the server.
    assert!(admin
        .grant("bob", Some(&svc), &["service:delete"])
        .await
        .is_err());
    assert!(admin
        .grant("bob", Some("no-such-service"), &["service:read"])
        .await
        .is_err());
}

#[tokio::test]
async fn a_client_without_a_grant_is_denied_until_granted_and_again_after_revocation() {
    use commy_sdk_rust::CommyError;
    let s = Server::start().await;
    let admin = s.session("t_denied").await;
    let svc = admin.create_service("svc", 4096).await.unwrap();

    // `bob` authenticates with no scopes: he holds nothing until an administrator grants it.
    let bob = s.client().with_dev_scopes(&[]);
    bob.connect().await.unwrap();
    let bob = bob
        .authenticate("t_denied", auth::api_key("x".to_string()))
        .await
        .unwrap();
    // Looking the service up by name is refused too, until a grant.
    assert!(matches!(
        bob.get_service("svc").await,
        Err(CommyError::PermissionDenied(_))
    ));
    let denied = bob.open_remote(&svc).await.unwrap_err();
    assert!(
        matches!(denied, CommyError::PermissionDenied(_)),
        "{denied:?}"
    );

    admin
        .grant(bob.client().id(), Some(&svc), &["service:write"])
        .await
        .unwrap();
    bob.open_remote(&svc).await.expect("allowed once granted");
    bob.shared_write(&svc, 0, b"hi").await.unwrap();
    bob.flush_shared(&svc).await.unwrap();

    // Removing him from the service drops his mapping and moves the file.
    admin
        .revoke(bob.client().id(), Some(&svc), &[])
        .await
        .unwrap();
    let mut lost = false;
    for _ in 0..20 {
        if let SharedEvent::Loss(l) = bob.poll_shared_events(WAIT).await.unwrap() {
            assert_eq!(l.kind, commy_wire::LossKind::Revoked);
            lost = true;
            break;
        }
    }
    assert!(lost, "bob must be told he lost access");
    assert!(matches!(
        bob.shared_read(&svc, 0, 2).await,
        Err(CommyError::NotFound(_))
    ));
    let again = bob.open_remote(&svc).await.unwrap_err();
    assert!(
        matches!(again, CommyError::PermissionDenied(_)),
        "{again:?}"
    );
}

/// A tenant whose service `svc` is open to local mapping, and two admin sessions on it.
async fn local_rig(s: &Server, tenant: &str) -> (Arc<Session>, Arc<Session>, String) {
    local_rig_sized(s, tenant, 8192).await
}

/// [`local_rig`] with a chosen service size. The write trap needs at least one whole OS page, and a page is
/// 16 KiB on Apple Silicon (64 KiB on some Linux), so the trap test asks for more than the default.
async fn local_rig_sized(
    s: &Server,
    tenant: &str,
    size: u64,
) -> (Arc<Session>, Arc<Session>, String) {
    let a = Arc::new(s.session(tenant).await);
    let b = Arc::new(s.session(tenant).await);
    let svc = a.create_service("svc", size).await.unwrap();
    assert_eq!(
        a.open_shared(&svc).await.unwrap(),
        None,
        "local mapping is closed until an administrator opens it"
    );
    assert!(a.set_local_mapping(&svc, true).await.unwrap());
    (a, b, svc)
}

#[tokio::test]
async fn local_mode_shares_one_mapping_between_clients_and_with_remote_ones() {
    let s = Server::start().await;
    let (a, b, svc) = local_rig(&s, "t_local").await;
    let fa = a.open_shared(&svc).await.unwrap().expect("local mapping");
    let fb = b.open_shared(&svc).await.unwrap().expect("local mapping");
    assert_eq!(fa, fb);
    let r = Arc::new(s.session("t_local").await);
    r.open_remote(&svc).await.unwrap();

    a.shared_write(&svc, 10, b"local").await.unwrap();
    a.flush_shared(&svc).await.unwrap();
    assert!(b.poll_shared_updates(WAIT).await.unwrap(), "B must hear A");
    assert_eq!(b.shared_read(&svc, 10, 5).await.unwrap(), b"local");
    assert!(r.poll_shared_updates(WAIT).await.unwrap(), "R must hear A");
    assert_eq!(r.shared_read(&svc, 10, 5).await.unwrap(), b"local");

    // The remote writer's bytes land in the mapping both local clients share.
    r.shared_write(&svc, 100, b"remote").await.unwrap();
    r.flush_shared(&svc).await.unwrap();
    assert!(a.poll_shared_updates(WAIT).await.unwrap());
    assert_eq!(a.shared_read(&svc, 100, 6).await.unwrap(), b"remote");
    assert_eq!(b.shared_read(&svc, 100, 6).await.unwrap(), b"remote");

    // Closing the mapping stops future offers.
    assert!(!a.set_local_mapping(&svc, false).await.unwrap());
    let late = s.session("t_local").await;
    assert_eq!(late.open_shared(&svc).await.unwrap(), None);
}

#[tokio::test]
async fn local_mode_with_the_write_trap_reports_trapped_writes() {
    let s = Server::start().await;
    let (a, b, svc) = local_rig_sized(&s, "t_trap", 65536).await;
    a.open_shared(&svc).await.unwrap().expect("local mapping");
    b.open_shared(&svc).await.unwrap().expect("local mapping");
    // SAFETY: only this test thread writes the mapping, through `shared_write`.
    unsafe { a.arm_shared_trap(&svc, 64) }.await.unwrap();

    a.shared_write(&svc, 5000, b"trapped").await.unwrap();
    a.flush_shared(&svc).await.unwrap();
    assert!(b.poll_shared_updates(WAIT).await.unwrap());
    assert_eq!(b.shared_read(&svc, 5000, 7).await.unwrap(), b"trapped");

    // A write by B reaches A, which must not echo it back as its own change.
    b.shared_write(&svc, 6000, b"from b").await.unwrap();
    b.flush_shared(&svc).await.unwrap();
    assert!(a.poll_shared_updates(WAIT).await.unwrap());
    assert_eq!(a.shared_read(&svc, 6000, 6).await.unwrap(), b"from b");
    a.flush_shared(&svc).await.unwrap();
    assert!(matches!(
        b.poll_shared_events(Duration::from_millis(500))
            .await
            .unwrap(),
        SharedEvent::None
    ));
}

#[tokio::test]
async fn local_mode_resize_is_filled_through_the_prepared_file() {
    let s = Server::start().await;
    let (a, b, svc) = local_rig(&s, "t_lresize").await;
    a.open_shared(&svc).await.unwrap().expect("local mapping");
    b.open_shared(&svc).await.unwrap().expect("local mapping");
    a.shared_write(&svc, 10, b"old layout").await.unwrap();
    a.flush_shared(&svc).await.unwrap();
    assert!(b.poll_shared_updates(WAIT).await.unwrap());
    a.request_rotation(&svc, RotateReason::Resize, Some(16384), None)
        .await
        .unwrap();

    let requester = async {
        let p = next_pending(&a).await;
        let RotationOutcome::Prepared(r) = a.drain_for_rotation(&p).await.unwrap() else {
            panic!("the requester must be asked to fill");
        };
        assert!(r.path.is_some(), "a local requester gets the file path");
        let mut fill = a.begin_fill(&p, &r).unwrap();
        let old = a.shared_read(&svc, 10, 10).await.unwrap();
        fill.write(4096, &old).unwrap();
        a.finish_fill(fill).await.unwrap()
    };
    let member = async {
        let p = next_pending(&b).await;
        b.drain_for_rotation(&p).await.unwrap()
    };
    let (ra, rb) = tokio::join!(requester, member);
    assert!(matches!(ra, RotationOutcome::Committed(_)));
    assert!(matches!(rb, RotationOutcome::Committed(_)));
    for c in [&a, &b] {
        assert_eq!(c.shared_read(&svc, 4096, 10).await.unwrap(), b"old layout");
        assert!(c.shared_read(&svc, 16380, 4).await.is_ok(), "new size");
    }
    // Both are still on local mappings of the NEW file.
    b.shared_write(&svc, 12000, b"after").await.unwrap();
    b.flush_shared(&svc).await.unwrap();
    assert!(a.poll_shared_updates(WAIT).await.unwrap());
    assert_eq!(a.shared_read(&svc, 12000, 5).await.unwrap(), b"after");
}

#[tokio::test]
async fn services_and_grants_survive_a_server_restart_and_so_does_a_revoke() {
    use commy_sdk_rust::CommyError;
    let mut s = Server::start().await;
    let admin = s.session("t_restart").await;
    let svc = admin.create_service("svc", 4096).await.unwrap();
    admin
        .grant(
            "bob-restart",
            Some(&svc),
            &["service:read", "service:write"],
        )
        .await
        .unwrap();
    let bob_client = |s: &Server| {
        Client::with_id(s.url.clone(), "bob-restart")
            .with_tls_root_pem(s.cert_pem.clone())
            .with_dev_scopes(&[])
    };
    let bob = bob_client(&s);
    bob.connect().await.unwrap();
    let bob = bob
        .authenticate("t_restart", auth::api_key("x".to_string()))
        .await
        .unwrap();
    bob.open_remote(&svc).await.expect("allowed by the grant");
    drop((admin, bob));

    s.restart().await;

    // The same service id, and bob's grant is still there with no administrator acting.
    let admin = s.session("t_restart").await;
    assert_eq!(
        admin.get_service("svc").await.unwrap().id,
        svc,
        "the registry is durable"
    );
    let entries = admin.list_grants(Some("bob-restart"), None).await.unwrap();
    assert_eq!(entries.len(), 1, "{entries:?}");
    let bob = bob_client(&s);
    bob.connect().await.unwrap();
    let bob = bob
        .authenticate("t_restart", auth::api_key("x".to_string()))
        .await
        .unwrap();
    bob.open_remote(&svc)
        .await
        .expect("the grant survived the restart");

    // A revoke is durable too: a restart must not give the access back.
    admin
        .revoke(
            "bob-restart",
            Some(&svc),
            &["service:read", "service:write"],
        )
        .await
        .unwrap();
    drop((admin, bob));
    s.restart().await;
    let bob = bob_client(&s);
    bob.connect().await.unwrap();
    let bob = bob
        .authenticate("t_restart", auth::api_key("x".to_string()))
        .await
        .unwrap();
    let denied = bob.open_remote(&svc).await.unwrap_err();
    assert!(
        matches!(denied, CommyError::PermissionDenied(_)),
        "a revoked grant must stay revoked: {denied:?}"
    );
}

#[tokio::test]
async fn a_member_that_never_drains_is_dropped_as_a_straggler_and_the_resize_goes_on() {
    use commy_sdk_rust::CommyError;
    // A short drain barrier so the test does not wait the default 5 s.
    let s = Server::start_with(&[("COMMY_DRAIN_TIMEOUT_MS", "500")]).await;
    let (a, silent, svc) = rotation_rig(&s, "t_straggler").await;
    a.request_rotation(&svc, RotateReason::Resize, Some(16384), None)
        .await
        .unwrap();

    let requester = async {
        let p = next_pending(&a).await;
        let RotationOutcome::Prepared(r) = a.drain_for_rotation(&p).await.unwrap() else {
            panic!("the requester must be asked to fill");
        };
        let mut fill = a.begin_fill(&p, &r).unwrap();
        let old = a.shared_read(&svc, 10, 10).await.unwrap();
        fill.write(4096, &old).unwrap();
        a.finish_fill(fill).await.unwrap()
    };
    // The straggler sees the barrier open and then does nothing: it never calls drain_for_rotation.
    let straggler = async {
        let _pending = next_pending(&silent).await;
        for _ in 0..20 {
            if let SharedEvent::Loss(l) = silent.poll_shared_events(WAIT).await.unwrap() {
                return l;
            }
        }
        panic!("the straggler was never told it lost the service");
    };
    let (outcome, loss) = tokio::join!(requester, straggler);
    assert!(
        matches!(outcome, RotationOutcome::Committed(_)),
        "the resize must not wait for a member that does not answer"
    );
    assert_eq!(loss.kind, commy_wire::LossKind::RotationStraggler);
    // Its mapping is gone, and it cannot get back into the service's new file without a new join.
    assert!(matches!(
        silent.shared_read(&svc, 10, 10).await,
        Err(CommyError::NotFound(_))
    ));
    // Everyone who drained is on the new file and writes resume there.
    assert_eq!(a.shared_read(&svc, 4096, 10).await.unwrap(), b"old layout");
    a.shared_write(&svc, 12000, b"after").await.unwrap();
    a.flush_shared(&svc).await.unwrap();
}

/// README: "removing a member's access replaces the file". The member who stays is moved to a new file and its
/// writes resume there; the removed member is told it lost the service.
#[tokio::test]
async fn removing_a_member_moves_the_member_who_stays_to_a_new_file() {
    let s = Server::start().await;
    let (a, b, svc) = rotation_rig(&s, "t_revoke_rotates").await;
    a.revoke(b.client().id(), Some(&svc), &[]).await.unwrap();

    // What the member who stays is told: on commy 0.35.5 it is a `RotationCommit` (no `RotationPending` to drain;
    // the first run of this test, which waited for a pending rotation, saw none). Every event is printed.
    let mut seen = Vec::new();
    let mut committed = None;
    for _ in 0..20 {
        match a.poll_shared_events(WAIT).await.unwrap() {
            SharedEvent::None => {}
            SharedEvent::RotationCommit(c) => {
                seen.push(format!("RotationCommit {c:?}"));
                committed = Some(c);
                break;
            }
            other => seen.push(format!("{other:?}")),
        }
    }
    eprintln!("events seen by the member who stays: {seen:?}");
    let committed = committed
        .unwrap_or_else(|| panic!("the member who stays got no RotationCommit; it saw {seen:?}"));
    // The commit names the new file; the member switches to it with `complete_rotation`.
    a.complete_rotation(&committed).await.unwrap();
    assert_ne!(committed.new_file_id, committed.old_file_id);

    let mut told = false;
    for _ in 0..20 {
        if let SharedEvent::Loss(l) = b.poll_shared_events(WAIT).await.unwrap() {
            assert_eq!(l.kind, commy_wire::LossKind::Revoked);
            told = true;
            break;
        }
    }
    assert!(told, "the removed member must be told it lost the service");

    // Writers who stay resume on the new file.
    a.shared_write(&svc, 12, b"after").await.unwrap();
    a.flush_shared(&svc).await.unwrap();
    assert_eq!(a.shared_read(&svc, 12, 5).await.unwrap(), b"after");
}

/// What the removed member's own later calls return after the member who stays has switched to the new file: its
/// local read, write and flush find the service gone, and a new `open_remote` is refused by the server. (Its write
/// is refused by the SDK before anything is sent, so this does not show what the server would do with one.)
#[tokio::test]
async fn a_removed_member_cannot_use_the_service_afterwards() {
    use commy_sdk_rust::CommyError;
    let s = Server::start().await;
    let (a, b, svc) = rotation_rig(&s, "t_removed_after").await;
    a.revoke(b.client().id(), Some(&svc), &[]).await.unwrap();
    let mut committed = None;
    for _ in 0..20 {
        if let SharedEvent::RotationCommit(c) = a.poll_shared_events(WAIT).await.unwrap() {
            committed = Some(c);
            break;
        }
    }
    a.complete_rotation(&committed.expect("the member who stays gets a RotationCommit"))
        .await
        .unwrap();
    for _ in 0..20 {
        if let SharedEvent::Loss(_) = b.poll_shared_events(WAIT).await.unwrap() {
            break;
        }
    }
    a.shared_write(&svc, 12, b"after").await.unwrap();
    a.flush_shared(&svc).await.unwrap();
    assert!(matches!(
        b.shared_read(&svc, 12, 5).await,
        Err(CommyError::NotFound(_))
    ));
    assert!(matches!(
        b.shared_write(&svc, 20, b"evil!").await,
        Err(CommyError::NotFound(_))
    ));
    assert!(matches!(
        b.flush_shared(&svc).await,
        Err(CommyError::NotFound(_))
    ));
    assert!(matches!(
        b.open_remote(&svc).await,
        Err(CommyError::PermissionDenied(_))
    ));
    // Nothing the removed member tried reached the file the member who stays reads.
    assert_eq!(a.shared_read(&svc, 20, 5).await.unwrap(), vec![0u8; 5]);
}

/// README: a read or write past the end of the service is refused; a write reaches other members only once its
/// writer has flushed.
#[tokio::test]
async fn bounds_are_enforced_and_a_write_is_seen_by_others_only_after_the_flush() {
    use commy_sdk_rust::CommyError;
    let s = Server::start().await;
    let a = s.session("t_edges").await;
    let b = s.session("t_edges").await;
    let svc = a.create_service("svc", 8192).await.unwrap();
    a.open_remote(&svc).await.unwrap();
    b.open_remote(&svc).await.unwrap();
    assert!(matches!(
        a.shared_write(&svc, 8190, b"hello").await,
        Err(CommyError::InvalidOffset(_))
    ));
    assert!(matches!(
        a.shared_write(&svc, 8192, b"x").await,
        Err(CommyError::InvalidOffset(_))
    ));
    assert!(matches!(
        a.shared_read(&svc, 8190, 5).await,
        Err(CommyError::InvalidOffset(_))
    ));
    // Control: the last byte is inside the file.
    a.shared_write(&svc, 8191, b"x").await.unwrap();
    a.shared_write(&svc, 8, b"hi").await.unwrap();
    assert!(!b
        .poll_shared_updates(std::time::Duration::from_millis(500))
        .await
        .unwrap());
    a.flush_shared(&svc).await.unwrap();
    assert!(b.poll_shared_updates(WAIT).await.unwrap());
    assert_eq!(b.shared_read(&svc, 8, 2).await.unwrap(), b"hi");
}

/// README: a member holding only `service:read` can open and read; its flush is refused and nothing it wrote reaches
/// the others. (Its write stays in its own mirror.)
#[tokio::test]
async fn a_read_only_member_reads_but_its_flush_is_refused() {
    use commy_sdk_rust::CommyError;
    let s = Server::start().await;
    let a = s.session("t_ro").await;
    let svc = a.create_service("svc", 8192).await.unwrap();
    a.open_remote(&svc).await.unwrap();
    a.shared_write(&svc, 8, b"hi").await.unwrap();
    a.flush_shared(&svc).await.unwrap();
    let c = {
        let cl = s.client().with_dev_scopes(&["service:read"]);
        cl.connect().await.unwrap();
        cl.authenticate("t_ro", auth::api_key("x".to_string()))
            .await
            .unwrap()
    };
    a.grant(c.client().id(), Some(&svc), &["service:read"])
        .await
        .unwrap();
    c.open_remote(&svc).await.unwrap();
    assert_eq!(c.shared_read(&svc, 8, 2).await.unwrap(), b"hi");
    c.shared_write(&svc, 20, b"zz").await.unwrap();
    assert!(matches!(
        c.flush_shared(&svc).await,
        Err(CommyError::PermissionDenied(_))
    ));
    assert!(!a.poll_shared_updates(WAIT).await.unwrap());
    assert_eq!(a.shared_read(&svc, 20, 2).await.unwrap(), vec![0u8; 2]);
}

/// README: every member who stays gets the `RotationCommit`; the removed member gets only a `Loss`. Until a member has
/// called `complete_rotation`, its flush is refused (its write stays in its own mirror).
#[tokio::test]
async fn with_three_members_both_who_stay_get_the_same_commit_and_the_removed_one_a_loss() {
    use commy_sdk_rust::CommyError;
    let s = Server::start().await;
    let a = Arc::new(s.session("t_three").await);
    let b = Arc::new(s.session("t_three").await);
    let c = Arc::new(s.session("t_three").await);
    let svc = a.create_service("svc", 8192).await.unwrap();
    for m in [&a, &b, &c] {
        m.open_remote(&svc).await.unwrap();
    }
    a.shared_write(&svc, 10, b"old layout").await.unwrap();
    a.flush_shared(&svc).await.unwrap();
    assert!(b.poll_shared_updates(WAIT).await.unwrap());
    assert!(c.poll_shared_updates(WAIT).await.unwrap());
    a.revoke(b.client().id(), Some(&svc), &[]).await.unwrap();

    async fn events(m: &Session) -> Vec<SharedEvent> {
        let mut seen = Vec::new();
        for _ in 0..6 {
            match m.poll_shared_events(Duration::from_secs(1)).await.unwrap() {
                SharedEvent::None => {}
                e => seen.push(e),
            }
        }
        seen
    }
    let (ea, eb, ec) = (events(&a).await, events(&b).await, events(&c).await);
    let commit = |v: &[SharedEvent]| match v {
        [SharedEvent::RotationCommit(c)] => c.clone(),
        other => panic!("a member who stays must get exactly one RotationCommit, got {other:?}"),
    };
    let (ca, cc) = (commit(&ea), commit(&ec));
    assert_eq!(ca.rotation_id, cc.rotation_id);
    assert_eq!(ca.new_file_id, cc.new_file_id);
    assert!(matches!(&eb[..], [SharedEvent::Loss(l)] if l.kind == commy_wire::LossKind::Revoked));

    // Before it has switched, a stayer's flush is refused; after `complete_rotation` it goes through.
    c.shared_write(&svc, 30, b"c").await.unwrap();
    assert!(matches!(
        c.flush_shared(&svc).await,
        Err(CommyError::InvalidRequest(_))
    ));
    c.complete_rotation(&cc).await.unwrap();
    a.complete_rotation(&ca).await.unwrap();
    a.shared_write(&svc, 31, b"a").await.unwrap();
    a.flush_shared(&svc).await.unwrap();
}

/// README: a locally mapped member that is removed is told `Loss` and the SDK drops its mapping, so its reads then
/// fail; and the dev server accepts a login to a tenant it has never seen.
#[tokio::test]
async fn a_removed_locally_mapped_member_loses_its_mapping_and_the_dev_server_takes_any_tenant() {
    use commy_sdk_rust::CommyError;
    let s = Server::start().await;
    let (a, b, svc) = local_rig(&s, "t_lk").await;
    a.open_shared(&svc).await.unwrap().unwrap();
    b.open_shared(&svc).await.unwrap().unwrap();
    a.shared_write(&svc, 10, b"local").await.unwrap();
    a.flush_shared(&svc).await.unwrap();
    assert!(b.poll_shared_updates(WAIT).await.unwrap());
    assert_eq!(b.shared_read(&svc, 10, 5).await.unwrap(), b"local");
    a.revoke(b.client().id(), Some(&svc), &[]).await.unwrap();
    let mut told = false;
    for _ in 0..8 {
        if let SharedEvent::Loss(l) = b.poll_shared_events(Duration::from_secs(1)).await.unwrap() {
            assert_eq!(l.kind, commy_wire::LossKind::Revoked);
            told = true;
            break;
        }
    }
    assert!(told, "the removed member must be told it lost the service");
    assert!(matches!(
        b.shared_read(&svc, 10, 5).await,
        Err(CommyError::NotFound(_))
    ));
    // A dev server (development authentication on) accepts a tenant it has never seen.
    let fresh = s.client();
    fresh.connect().await.unwrap();
    fresh
        .authenticate("t_never_seen_before", auth::api_key("x".to_string()))
        .await
        .unwrap();
}

#[tokio::test]
async fn the_creator_may_open_its_service_for_local_mapping_and_a_late_joiner_reads_earlier_bytes()
{
    let s = Server::start().await;
    let scoped = |tenant: &'static str| {
        let s = &s;
        async move {
            let c =
                s.client()
                    .with_dev_scopes(&["service:create", "service:read", "service:write"]);
            c.connect().await.unwrap();
            c.authenticate(tenant, auth::api_key("x".to_string()))
                .await
                .unwrap()
        }
    };
    // The creator holds no `service:admin` scope of its own, yet may open its service for local mapping (README: "the creator").
    let creator = scoped("t_obs").await;
    let svc = creator.create_service("obs", 4096).await.unwrap();
    assert!(creator.set_local_mapping(&svc, true).await.unwrap());
    // Control: another member with the same scopes, granted write on the service, is refused the same call.
    let other = scoped("t_obs").await;
    creator
        .grant(other.client().id(), Some(&svc), &["service:write"])
        .await
        .unwrap();
    assert!(
        other.set_local_mapping(&svc, false).await.is_err(),
        "a member that is not the creator and holds no service:admin is refused"
    );

    // A member that opens a mirror after another member flushed sees those bytes at once, before any poll.
    let a = s.session("t_obs2").await;
    let svc = a.create_service("late", 4096).await.unwrap();
    a.open_remote(&svc).await.unwrap();
    a.shared_write(&svc, 8, b"hello").await.unwrap();
    a.flush_shared(&svc).await.unwrap();
    let b = s.session("t_obs2").await;
    b.open_remote(&svc).await.unwrap();
    assert_eq!(b.shared_read(&svc, 8, 5).await.unwrap(), b"hello");
    // Nothing is pending afterwards: the earlier bytes arrived with the open, not as an update.
    assert!(!b.poll_shared_updates(Duration::from_secs(1)).await.unwrap());
}

// ---- mTLS (commy 0.29.0: a client certificate naming `commy://<tenant>/<client_id>` is the login) ----

struct MtlsPki {
    client_ca: rcgen::CertificateParams,
    client_ca_key: rcgen::KeyPair,
    client_ca_pem: String,
}

impl MtlsPki {
    fn new() -> Self {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().unwrap();
        let pem = params.self_signed(&key).unwrap().pem();
        MtlsPki {
            client_ca: params,
            client_ca_key: key,
            client_ca_pem: pem,
        }
    }

    /// A client certificate with the single SAN URI `uri`, signed by the client CA: (cert, key) PEM.
    fn identity(&self, uri: &str) -> (String, String) {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.subject_alt_names = vec![rcgen::SanType::URI(uri.try_into().unwrap())];
        let key = rcgen::KeyPair::generate().unwrap();
        let issuer = rcgen::Issuer::from_params(&self.client_ca, &self.client_ca_key);
        let cert = params.signed_by(&key, &issuer).unwrap();
        (cert.pem(), key.serialize_pem())
    }
}

impl Server {
    /// A server with development authentication OFF, client certificates optional (so the readiness
    /// probe, which presents none, connects) and `mtls` accepted. The tenants exist as empty
    /// `<tenant>.sqlite` files, which the server migrates on first use.
    async fn start_mtls(pki: &MtlsPki, tenants: &[&str]) -> Self {
        let bin = std::env::var("COMMY_BIN")
            .expect("COMMY_BIN must name a built commy server binary for the e2e tests");
        let dir = tempfile::tempdir().unwrap();
        let cert =
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string(), "localhost".into()])
                .unwrap();
        let cert_pem = cert.cert.pem();
        std::fs::write(dir.path().join("cert.pem"), &cert_pem).unwrap();
        std::fs::write(dir.path().join("key.pem"), cert.signing_key.serialize_pem()).unwrap();
        std::fs::write(dir.path().join("clients.pem"), &pki.client_ca_pem).unwrap();
        std::fs::create_dir(dir.path().join("auth")).unwrap();
        for t in tenants {
            std::fs::write(dir.path().join("auth").join(format!("{t}.sqlite")), b"").unwrap();
        }
        let path = |n: &str| dir.path().join(n).to_string_lossy().into_owned();
        let extra_env: Vec<(String, String)> = vec![
            ("COMMY_ALLOW_DEV_AUTH".into(), "0".into()),
            (
                "COMMY_AUTH_MASTER_SECRET".into(),
                "0123456789abcdef0123456789abcdef-e2e".into(),
            ),
            ("COMMY_AUTH_DIR".into(), path("auth")),
            ("COMMY_TLS_CLIENT_CA_PATH".into(), path("clients.pem")),
            ("COMMY_TLS_CLIENT_AUTH".into(), "optional".into()),
            ("COMMY_AUTH_METHODS".into(), "api_key,jwt,mtls".into()),
        ];
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let child = spawn_server(&bin, dir.path(), port, &extra_env);
        let mut server = Server {
            child,
            bin,
            port,
            extra_env,
            _dir: dir,
            url: format!("wss://127.0.0.1:{port}"),
            cert_pem,
        };
        server.wait_ready().await;
        server
    }

    fn mtls_client(&self, cert_pem: &str, key_pem: &str) -> Client {
        self.client()
            .with_tls_client_identity(cert_pem.as_bytes(), key_pem.as_bytes())
    }
}

#[tokio::test]
async fn a_client_certificate_naming_the_tenant_logs_in_and_holds_no_tenant_scope() {
    let pki = MtlsPki::new();
    let s = Server::start_mtls(&pki, &["acme", "globex"]).await;
    let (cert, key) = pki.identity("commy://acme/robot-1");

    let c = s.mtls_client(&cert, &key);
    c.connect().await.expect("connect with the certificate");
    let session = c
        .authenticate("acme", auth::mtls())
        .await
        .unwrap_or_else(|e| panic!("mtls login: {e}\n{}", s.logs()));
    assert_eq!(session.tenant_id(), "acme");
    // The identity holds grants only, no `service:create` scope.
    assert!(
        session.create_service("svc", 4096).await.is_err(),
        "an mtls identity has no tenant-level scope"
    );
    c.disconnect().await.unwrap();
}

#[tokio::test]
async fn a_certificate_for_another_tenant_or_none_at_all_is_refused() {
    let pki = MtlsPki::new();
    let s = Server::start_mtls(&pki, &["acme", "globex"]).await;

    // Certificate names globex, login asks for acme.
    let (cert, key) = pki.identity("commy://globex/robot-1");
    let c = s.mtls_client(&cert, &key);
    c.connect().await.unwrap();
    assert!(c.authenticate("acme", auth::mtls()).await.is_err());

    // No client identity at all: the mtls login cannot succeed.
    let c = s.client();
    let refused = match c.connect().await {
        Err(_) => true,
        Ok(()) => c.authenticate("acme", auth::mtls()).await.is_err(),
    };
    assert!(
        refused,
        "a login with no client certificate must not succeed"
    );

    // A certificate from a CA the server does not trust never completes the login.
    let other = MtlsPki::new();
    let (cert, key) = other.identity("commy://acme/robot-1");
    let c = s.mtls_client(&cert, &key);
    let refused = match c.connect().await {
        Err(_) => true,
        Ok(()) => c.authenticate("acme", auth::mtls()).await.is_err(),
    };
    assert!(refused, "an untrusted client certificate must not log in");
}

#[tokio::test]
async fn a_tenant_admin_reads_its_own_verified_audit_log_and_others_cannot() {
    let s = Server::start().await;
    let admin = s.session("t_audit").await;
    let svc = admin.create_service("svc", 4096).await.unwrap();
    admin
        .grant("bob", Some(&svc), &["service:read"])
        .await
        .unwrap();
    admin.revoke("bob", Some(&svc), &[]).await.unwrap();

    // Every entry was recomputed against its own hash before the page came back.
    let page = admin
        .read_audit(None, None)
        .await
        .unwrap_or_else(|e| panic!("read_audit: {e}\n{}", s.logs()));
    assert!(
        page.entries.len() >= 2,
        "grant and revoke are audited for this tenant: {page:?}"
    );
    assert!(!page.more);
    let seqs: Vec<u64> = page.entries.iter().map(|e| e.seq).collect();
    assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "oldest first: {seqs:?}"
    );

    // Paging: one entry at a time, then from after the first one.
    let first = admin.read_audit(None, Some(1)).await.unwrap();
    assert_eq!(first.entries.len(), 1);
    assert!(first.more);
    assert_eq!(first.entries[0], page.entries[0]);
    let rest = admin
        .read_audit(Some(first.entries[0].seq), None)
        .await
        .unwrap();
    assert_eq!(rest.entries, page.entries[1..]);

    // Another tenant sees none of it.
    // The other tenant does something auditable first, so the isolation check is not vacuous:
    // it must see its own events and still none of `t_audit`'s.
    let other = s.session("t_other").await;
    let osvc = other.create_service("osvc", 4096).await.unwrap();
    other
        .grant("carol", Some(&osvc), &["service:read"])
        .await
        .unwrap();
    let theirs = other.read_audit(None, None).await.unwrap();
    assert!(
        !theirs.entries.is_empty(),
        "the other tenant's own grant is audited for it: {theirs:?}"
    );
    assert!(
        theirs.entries.iter().all(|e| page
            .entries
            .iter()
            .all(|p| p.seq != e.seq && p.hash != e.hash)),
        "a tenant never sees another tenant's events: {theirs:?}"
    );

    // A client holding no tenant scope is refused.
    let c = s.client().with_dev_scopes(&[]);
    c.connect().await.unwrap();
    let nobody = c
        .authenticate("t_audit", auth::api_key("dev".to_string()))
        .await
        .unwrap();
    assert!(matches!(
        nobody.read_audit(None, None).await,
        Err(commy_sdk_rust::CommyError::PermissionDenied(_))
    ));
}

#[tokio::test]
async fn get_service_needs_the_credential_scope_service_read_and_no_grant_replaces_it() {
    use commy_sdk_rust::CommyError;
    let s = Server::start().await;
    let admin = s.session("t_lookup").await;
    let svc = admin.create_service("svc", 4096).await.unwrap();

    // No credential scopes: refused whatever the service grants.
    let bob = s.client().with_dev_scopes(&[]);
    bob.connect().await.unwrap();
    let bob = bob
        .authenticate("t_lookup", auth::api_key("k0".to_string()))
        .await
        .unwrap();
    admin
        .grant(
            bob.client().id(),
            Some(&svc),
            &["service:read", "service:write", "service:admin"],
        )
        .await
        .unwrap();
    assert!(matches!(
        bob.get_service("svc").await,
        Err(CommyError::PermissionDenied(_))
    ));

    // Only `service:create` as a credential scope: refused too.
    let carol = s.client().with_dev_scopes(&["service:create"]);
    carol.connect().await.unwrap();
    let carol = carol
        .authenticate("t_lookup", auth::api_key("k1".to_string()))
        .await
        .unwrap();
    assert!(matches!(
        carol.get_service("svc").await,
        Err(CommyError::PermissionDenied(_))
    ));

    // The credential scope `service:read` finds it, with no grant at all.
    let dave = s.client().with_dev_scopes(&["service:read"]);
    dave.connect().await.unwrap();
    let dave = dave
        .authenticate("t_lookup", auth::api_key("k2".to_string()))
        .await
        .unwrap();
    assert_eq!(dave.get_service("svc").await.unwrap().id, svc);
}

/// README: a stayer that does not poll for a while still gets the commit when it does (the server sends it
/// once to each member connected at the switch; it waits in the connection until it is read).
#[tokio::test]
async fn a_stayer_that_polls_late_still_gets_the_commit() {
    let s = Server::start().await;
    let a = s.session("t_late").await;
    let b = s.session("t_late").await;
    let c = s.session("t_late").await;
    let svc = a.create_service("svc", 4096).await.unwrap();
    for m in [&a, &b, &c] {
        m.open_remote(&svc).await.unwrap();
    }
    a.revoke(c.client().id(), Some(&svc), &[]).await.unwrap();
    // `b` does nothing for a while; the commit waits for it.
    tokio::time::sleep(Duration::from_secs(4)).await;
    let mut commit = None;
    for _ in 0..6 {
        if let SharedEvent::RotationCommit(x) =
            b.poll_shared_events(Duration::from_secs(1)).await.unwrap()
        {
            commit = Some(x);
            break;
        }
    }
    let commit = commit.expect("a late poll still gets the commit");
    b.complete_rotation(&commit).await.unwrap();
    b.shared_write(&svc, 0, b"after").await.unwrap();
    b.flush_shared(&svc).await.unwrap();
}

/// README: `service:admin` is a grant string, and a member that holds it can grant others on that service.
#[tokio::test]
async fn a_service_admin_grant_lets_a_member_grant_others_and_a_plain_member_cannot() {
    let s = Server::start().await;
    let admin = s.session("t_adm").await;
    let svc = admin.create_service("svc", 4096).await.unwrap();
    let mut ms = Vec::new();
    for i in 0..2 {
        let c = s.client().with_dev_scopes(&[]);
        c.connect().await.unwrap();
        ms.push(
            c.authenticate("t_adm", auth::api_key(format!("k{i}")))
                .await
                .unwrap(),
        );
    }
    let (bob, carol) = (&ms[0], &ms[1]);
    admin
        .grant(bob.client().id(), Some(&svc), &["service:admin"])
        .await
        .unwrap();
    // Control: carol holds nothing, so her grant is refused.
    assert!(carol
        .grant(bob.client().id(), Some(&svc), &["service:read"])
        .await
        .is_err());
    bob.grant(carol.client().id(), Some(&svc), &["service:read"])
        .await
        .expect("a service admin may grant");
    let got = admin
        .list_grants(Some(carol.client().id()), None)
        .await
        .unwrap();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].permissions, ["service:read"]);
}
