use std::process::Command;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, Proxy, interface};

use ipclue::config::Config;

async fn start_json_server(body: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let mut seen = Vec::new();
                loop {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    seen.extend_from_slice(&buf[..n]);
                    if seen.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    port
}

#[test]
fn dbus_geoclue2_flow() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() == Some("1") {
        // This process was spawned by the parent under dbus-run-session with
        // an exact test filter; run the real test body below.
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let status = Command::new("dbus-run-session")
        .arg("--")
        .arg(&exe)
        .arg("--exact")
        .arg("dbus_child")
        .arg("--nocapture")
        .env("IPCLUE_DBUS_CHILD", "1")
        .status()
        .expect("run dbus-run-session");
    assert!(status.success(), "isolated D-Bus test failed");
}

#[test]
fn dbus_child() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() != Some("1") {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let port = start_json_server(
            r#"{"lat":12.3456,"lng":78.9012,"accuracy":1234,"description":"Example City"}"#,
        )
        .await;
        let euid = unsafe { libc::geteuid() };
        let config = Config::from_toml_str(&format!(
            r#"
            [service]
            allowed_desktop_ids = ["dms"]
            allowed_uids = [{euid}]

            [ip]
            source = "connection"

            [[providers]]
            name = "mock"
            url = "http://127.0.0.1:{port}/"
            parser = "jq"
            filter = "."
            timeout_ms = 2000
            cache_ttl_secs = 60
            "#
        ))
        .unwrap();

        let service_task = tokio::spawn(async move {
            let _ = ipclue::dbus::run_service(config, true).await;
        });

        let conn = Connection::session().await.unwrap();
        let manager = wait_for_manager(&conn).await;
        let in_use: bool = manager.get_property("InUse").await.unwrap();
        assert!(!in_use);
        let accuracy: u32 = manager
            .get_property("AvailableAccuracyLevel")
            .await
            .unwrap();
        assert_eq!(accuracy, 2);

        let client_path: OwnedObjectPath = manager.call("GetClient", &()).await.unwrap();
        let client = Proxy::new_owned(
            conn.clone(),
            "org.freedesktop.GeoClue2",
            client_path.as_str().to_string(),
            "org.freedesktop.GeoClue2.Client",
        )
        .await
        .unwrap();
        let mut signals = client.receive_signal("LocationUpdated").await.unwrap();

        client.set_property("DesktopId", "dms").await.unwrap();
        client
            .set_property("RequestedAccuracyLevel", 2u32)
            .await
            .unwrap();
        client.set_property("TimeThreshold", 10u32).await.unwrap();
        client
            .set_property("DistanceThreshold", 0u32)
            .await
            .unwrap();
        let desktop: String = client.get_property("DesktopId").await.unwrap();
        assert_eq!(desktop, "dms");

        client.call::<_, _, ()>("Start", &()).await.unwrap();
        let mut became_active = false;
        for _ in 0..50 {
            if client.get_property::<bool>("Active").await.unwrap() {
                became_active = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(became_active, "Active property never became true");
        let mut manager_in_use = false;
        for _ in 0..50 {
            if manager.get_property::<bool>("InUse").await.unwrap() {
                manager_in_use = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(manager_in_use, "Manager InUse never became true");

        let message = tokio::time::timeout(Duration::from_secs(5), signals.next())
            .await
            .expect("LocationUpdated timed out")
            .expect("signal stream ended");
        let (old_path, new_path): (OwnedObjectPath, OwnedObjectPath) =
            message.body().deserialize().unwrap();
        assert_eq!(old_path.as_str(), "/");

        let location = Proxy::new_owned(
            conn.clone(),
            "org.freedesktop.GeoClue2",
            new_path.as_str().to_string(),
            "org.freedesktop.GeoClue2.Location",
        )
        .await
        .unwrap();
        let latitude: f64 = location.get_property("Latitude").await.unwrap();
        let longitude: f64 = location.get_property("Longitude").await.unwrap();
        let loc_accuracy: f64 = location.get_property("Accuracy").await.unwrap();
        let timestamp: u64 = location.get_property("Timestamp").await.unwrap();
        let description: String = location.get_property("Description").await.unwrap();
        assert!((latitude - 12.3456).abs() < 1e-9);
        assert!((longitude - 78.9012).abs() < 1e-9);
        assert_eq!(loc_accuracy, 1234.0);
        assert!(timestamp > 0);
        assert_eq!(description, "Example City");

        let mut current_location_matches = false;
        for _ in 0..50 {
            let current_location: OwnedObjectPath = client.get_property("Location").await.unwrap();
            if current_location.as_str() == new_path.as_str() {
                current_location_matches = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(current_location_matches, "Location property did not update");

        client.call::<_, _, ()>("Stop", &()).await.unwrap();
        let mut became_inactive = false;
        for _ in 0..50 {
            if !client.get_property::<bool>("Active").await.unwrap() {
                became_inactive = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(became_inactive, "Active property never became false");
        let mut cleared = None;
        for _ in 0..50 {
            let path: OwnedObjectPath = client.get_property("Location").await.unwrap();
            if path.as_str() == "/" {
                cleared = Some(path);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(cleared.is_some(), "Location property was not cleared");

        // Unauthorized DesktopId cannot Start.
        let client2_path: OwnedObjectPath = manager.call("CreateClient", &()).await.unwrap();
        let client2 = Proxy::new_owned(
            conn.clone(),
            "org.freedesktop.GeoClue2",
            client2_path.as_str().to_string(),
            "org.freedesktop.GeoClue2.Client",
        )
        .await
        .unwrap();
        client2.set_property("DesktopId", "evil").await.unwrap();
        let err = client2.call::<_, _, ()>("Start", &()).await.unwrap_err();
        assert!(
            err.to_string().to_lowercase().contains("access denied")
                || err.to_string().to_lowercase().contains("not allowed"),
            "unexpected error: {err}"
        );

        manager
            .call::<_, _, ()>("DeleteClient", &(client2_path.clone(),))
            .await
            .unwrap();
        assert!(
            client2.get_property::<bool>("Active").await.is_err(),
            "deleted client object still responds"
        );

        let client3_path: OwnedObjectPath = manager.call("CreateClient", &()).await.unwrap();
        let client3 = Proxy::new_owned(
            conn.clone(),
            "org.freedesktop.GeoClue2",
            client3_path.as_str().to_string(),
            "org.freedesktop.GeoClue2.Client",
        )
        .await
        .unwrap();
        client3.set_property("DesktopId", "dms").await.unwrap();
        client3.call::<_, _, ()>("Start", &()).await.unwrap();
        let mut client3_active = false;
        for _ in 0..50 {
            if client3.get_property::<bool>("Active").await.unwrap() {
                client3_active = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(client3_active, "client3 never became active");
        let mut in_use_again = false;
        for _ in 0..50 {
            if manager.get_property::<bool>("InUse").await.unwrap() {
                in_use_again = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            in_use_again,
            "Manager InUse did not become true for client3"
        );

        manager
            .call::<_, _, ()>("DeleteClient", &(client3_path.clone(),))
            .await
            .unwrap();
        let mut in_use_cleared = false;
        for _ in 0..50 {
            if !manager.get_property::<bool>("InUse").await.unwrap() {
                in_use_cleared = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            in_use_cleared,
            "Manager InUse stayed true after DeleteClient"
        );

        service_task.abort();
    });
}

#[test]
fn dbus_uid_denied_flow() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() == Some("1") {
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let status = Command::new("dbus-run-session")
        .arg("--")
        .arg(&exe)
        .arg("--exact")
        .arg("dbus_uid_denied_child")
        .arg("--nocapture")
        .env("IPCLUE_DBUS_CHILD", "1")
        .status()
        .expect("run dbus-run-session");
    assert!(status.success(), "isolated D-Bus UID test failed");
}

#[test]
fn dbus_uid_denied_child() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() != Some("1") {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let port = start_json_server(r#"{"lat":1.0,"lng":2.0}"#).await;
        let euid = unsafe { libc::geteuid() };
        let denied = euid + 1;
        let config = Config::from_toml_str(&format!(
            r#"
            [service]
            allowed_desktop_ids = ["dms"]
            allowed_uids = [{denied}]

            [ip]
            source = "connection"

            [[providers]]
            name = "mock"
            url = "http://127.0.0.1:{port}/"
            parser = "jq"
            filter = "."
            timeout_ms = 2000
            "#
        ))
        .unwrap();

        let service_task = tokio::spawn(async move {
            let _ = ipclue::dbus::run_service(config, true).await;
        });
        let conn = Connection::session().await.unwrap();
        let manager = wait_for_manager(&conn).await;
        let client_path: OwnedObjectPath = manager.call("GetClient", &()).await.unwrap();
        let client = Proxy::new_owned(
            conn.clone(),
            "org.freedesktop.GeoClue2",
            client_path.as_str().to_string(),
            "org.freedesktop.GeoClue2.Client",
        )
        .await
        .unwrap();
        client.set_property("DesktopId", "dms").await.unwrap();
        let err = client.call::<_, _, ()>("Start", &()).await.unwrap_err();
        let text = err.to_string().to_lowercase();
        assert!(
            text.contains("uid") || text.contains("not allowed"),
            "unexpected error: {err}"
        );
        let err = client.call::<_, _, ()>("Stop", &()).await.unwrap_err();
        let text = err.to_string().to_lowercase();
        assert!(
            text.contains("uid") || text.contains("not allowed"),
            "unexpected Stop error: {err}"
        );
        let err = manager
            .call::<_, _, ()>("DeleteClient", &(client_path.clone(),))
            .await
            .unwrap_err();
        let text = err.to_string().to_lowercase();
        assert!(
            text.contains("uid") || text.contains("not allowed"),
            "unexpected DeleteClient error: {err}"
        );
        assert!(client.get_property::<bool>("Active").await.is_ok());
        service_task.abort();
    });
}

fn access_denied(err: &zbus::Error) -> bool {
    let text = err.to_string().to_lowercase();
    text.contains("access denied")
        || text.contains("accessdenied")
        || text.contains("not allowed")
        || text.contains("not permitted")
}

async fn wait_for_bool(proxy: &Proxy<'_>, property: &str, expected: bool) -> bool {
    for _ in 0..100 {
        if let Ok(value) = proxy.get_property::<bool>(property).await
            && value == expected
        {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

async fn uncached_proxy(
    conn: &Connection,
    destination: &str,
    path: &str,
    interface: &str,
) -> Proxy<'static> {
    zbus::proxy::Builder::<Proxy<'static>>::new(conn)
        .destination(destination.to_string())
        .unwrap()
        .path(path.to_string())
        .unwrap()
        .interface(interface.to_string())
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap()
}

async fn client_proxy(conn: &Connection, path: &OwnedObjectPath) -> Proxy<'static> {
    uncached_proxy(
        conn,
        "org.freedesktop.GeoClue2",
        path.as_str(),
        "org.freedesktop.GeoClue2.Client",
    )
    .await
}

struct MockAgentState {
    max_accuracy_level: AtomicU32,
    authorize_result: Mutex<(bool, u32)>,
    authorize_delay_ms: AtomicU64,
    calls: Mutex<Vec<(String, u32)>>,
}

impl MockAgentState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            max_accuracy_level: AtomicU32::new(5),
            authorize_result: Mutex::new((true, 2)),
            authorize_delay_ms: AtomicU64::new(0),
            calls: Mutex::new(Vec::new()),
        })
    }
}

struct MockAgent {
    state: Arc<MockAgentState>,
}

#[interface(name = "org.freedesktop.GeoClue2.Agent")]
impl MockAgent {
    #[zbus(name = "AuthorizeApp")]
    async fn authorize_app(
        &self,
        desktop_id: String,
        requested_accuracy_level: u32,
    ) -> (bool, u32) {
        self.state
            .calls
            .lock()
            .unwrap()
            .push((desktop_id, requested_accuracy_level));
        let delay = self.state.authorize_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        *self.state.authorize_result.lock().unwrap()
    }

    #[zbus(property, name = "MaxAccuracyLevel")]
    fn max_accuracy_level(&self) -> u32 {
        self.state.max_accuracy_level.load(Ordering::SeqCst)
    }
}

#[test]
fn dbus_create_client_flow() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() == Some("1") {
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let status = Command::new("dbus-run-session")
        .arg("--")
        .arg(&exe)
        .arg("--exact")
        .arg("dbus_create_client_child")
        .arg("--nocapture")
        .env("IPCLUE_DBUS_CHILD", "1")
        .status()
        .expect("run dbus-run-session");
    assert!(status.success(), "isolated D-Bus create-client test failed");
}

#[test]
fn dbus_create_client_child() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() != Some("1") {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let port = start_json_server(r#"{"lat":1.0,"lng":2.0}"#).await;
        let euid = unsafe { libc::geteuid() };
        let config = Config::from_toml_str(&format!(
            r#"
            [service]
            allowed_desktop_ids = ["dms"]
            allowed_uids = [{euid}]

            [ip]
            source = "connection"

            [[providers]]
            name = "mock"
            url = "http://127.0.0.1:{port}/"
            parser = "jq"
            filter = "."
            timeout_ms = 2000
            cache_ttl_secs = 60
            "#
        ))
        .unwrap();
        let service_task = tokio::spawn(async move {
            let _ = ipclue::dbus::run_service(config, true).await;
        });

        let conn1 = Connection::session().await.unwrap();
        let manager1 = wait_for_manager(&conn1).await;

        let get1: OwnedObjectPath = manager1.call("GetClient", &()).await.unwrap();
        let get2: OwnedObjectPath = manager1.call("GetClient", &()).await.unwrap();
        assert_eq!(get1.as_str(), get2.as_str(), "GetClient must reuse");
        let c1: OwnedObjectPath = manager1.call("CreateClient", &()).await.unwrap();
        let c2: OwnedObjectPath = manager1.call("CreateClient", &()).await.unwrap();
        assert_ne!(c1.as_str(), c2.as_str());
        assert_ne!(c1.as_str(), get1.as_str());
        assert_ne!(c2.as_str(), get1.as_str());

        let get_client = client_proxy(&conn1, &get1).await;
        let created1 = client_proxy(&conn1, &c1).await;
        let created2 = client_proxy(&conn1, &c2).await;
        created1.set_property("DesktopId", "dms").await.unwrap();
        created1.call::<_, _, ()>("Start", &()).await.unwrap();
        assert!(wait_for_bool(&created1, "Active", true).await);
        assert!(!get_client.get_property::<bool>("Active").await.unwrap());
        assert!(!created2.get_property::<bool>("Active").await.unwrap());

        manager1
            .call::<_, _, ()>("DeleteClient", &(c1.clone(),))
            .await
            .unwrap();
        assert!(created1.get_property::<bool>("Active").await.is_err());
        assert!(created2.get_property::<bool>("Active").await.is_ok());
        assert!(get_client.get_property::<bool>("Active").await.is_ok());

        created2.set_property("DesktopId", "dms").await.unwrap();
        created2.call::<_, _, ()>("Start", &()).await.unwrap();
        assert!(wait_for_bool(&created2, "Active", true).await);

        let conn2 = Connection::session().await.unwrap();
        let manager2 = wait_for_manager(&conn2).await;
        let foreign = client_proxy(&conn2, &get1).await;
        let err = foreign.call::<_, _, ()>("Start", &()).await.unwrap_err();
        assert!(access_denied(&err), "unexpected foreign Start error: {err}");
        let err = foreign.call::<_, _, ()>("Stop", &()).await.unwrap_err();
        assert!(access_denied(&err), "unexpected foreign Stop error: {err}");
        let err = manager2
            .call::<_, _, ()>("DeleteClient", &(get1.clone(),))
            .await
            .unwrap_err();
        assert!(
            access_denied(&err),
            "unexpected foreign DeleteClient error: {err}"
        );
        assert!(foreign.get_property::<bool>("Active").await.is_ok());
        assert!(wait_for_bool(&manager2, "InUse", true).await);

        drop(get_client);
        drop(created1);
        drop(created2);
        drop(manager1);
        conn1.close().await.unwrap();

        let observer_get = client_proxy(&conn2, &get1).await;
        let mut get_gone = false;
        for _ in 0..100 {
            if observer_get.get_property::<bool>("Active").await.is_err() {
                get_gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(get_gone, "GetClient client object survived peer disconnect");
        let observer_c2 = client_proxy(&conn2, &c2).await;
        let mut c2_gone = false;
        for _ in 0..100 {
            if observer_c2.get_property::<bool>("Active").await.is_err() {
                c2_gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            c2_gone,
            "CreateClient client object survived peer disconnect"
        );
        assert!(
            wait_for_bool(&manager2, "InUse", false).await,
            "Manager InUse stayed true after peer disconnect"
        );
        service_task.abort();
    });
}

#[test]
fn dbus_agent_auth_flow() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() == Some("1") {
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let status = Command::new("dbus-run-session")
        .arg("--")
        .arg(&exe)
        .arg("--exact")
        .arg("dbus_agent_auth_child")
        .arg("--nocapture")
        .env("IPCLUE_DBUS_CHILD", "1")
        .status()
        .expect("run dbus-run-session");
    assert!(status.success(), "isolated D-Bus agent test failed");
}

#[test]
fn dbus_agent_auth_child() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() != Some("1") {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let port = start_json_server(r#"{"lat":1.0,"lng":2.0}"#).await;
        let config = Config::from_toml_str(&format!(
            r#"
            [service]
            allowed_desktop_ids = ["dms"]

            [agent]
            allowed_ids = ["geoclue-demo-agent"]
            authorize_timeout_secs = 1

            [ip]
            source = "connection"

            [[providers]]
            name = "mock"
            url = "http://127.0.0.1:{port}/"
            parser = "jq"
            filter = "."
            timeout_ms = 2000
            cache_ttl_secs = 60
            "#
        ))
        .unwrap();
        let service_task = tokio::spawn(async move {
            let _ = ipclue::dbus::run_service(config, true).await;
        });

        let client_conn = Connection::session().await.unwrap();
        let manager = wait_for_manager(&client_conn).await;
        let agent_conn = Connection::session().await.unwrap();
        let agent_manager = wait_for_manager(&agent_conn).await;

        let agent_state = MockAgentState::new();
        agent_conn
            .object_server()
            .at(
                "/org/freedesktop/GeoClue2/Agent",
                MockAgent {
                    state: agent_state.clone(),
                },
            )
            .await
            .unwrap();
        agent_manager
            .call::<_, _, ()>("AddAgent", &("geoclue-demo-agent".to_string(),))
            .await
            .unwrap();

        // Untrusted client: AuthorizeApp is called with the clamped requested level.
        let untrusted_path: OwnedObjectPath = manager.call("CreateClient", &()).await.unwrap();
        let untrusted = client_proxy(&client_conn, &untrusted_path).await;
        let mut signals = untrusted.receive_signal("LocationUpdated").await.unwrap();
        untrusted
            .set_property("DesktopId", "untrusted")
            .await
            .unwrap();
        untrusted
            .set_property("RequestedAccuracyLevel", 5u32)
            .await
            .unwrap();
        untrusted.call::<_, _, ()>("Start", &()).await.unwrap();
        assert!(wait_for_bool(&untrusted, "Active", true).await);
        assert!(wait_for_bool(&manager, "InUse", true).await);
        assert_eq!(
            agent_state.calls.lock().unwrap().last().cloned(),
            Some(("untrusted".to_string(), 2))
        );
        let message = tokio::time::timeout(Duration::from_secs(5), signals.next())
            .await
            .expect("LocationUpdated timed out")
            .expect("signal stream ended");
        let (old_path, new_path): (OwnedObjectPath, OwnedObjectPath) =
            message.body().deserialize().unwrap();
        assert_eq!(old_path.as_str(), "/");
        let location = Proxy::new_owned(
            client_conn.clone(),
            "org.freedesktop.GeoClue2",
            new_path.as_str().to_string(),
            "org.freedesktop.GeoClue2.Location",
        )
        .await
        .unwrap();
        let latitude: f64 = location.get_property("Latitude").await.unwrap();
        let longitude: f64 = location.get_property("Longitude").await.unwrap();
        assert!((latitude - 1.0).abs() < 1e-9);
        assert!((longitude - 2.0).abs() < 1e-9);

        // Agent rejection keeps the client inactive.
        *agent_state.authorize_result.lock().unwrap() = (false, 2);
        let rejected_path: OwnedObjectPath = manager.call("CreateClient", &()).await.unwrap();
        let rejected = client_proxy(&client_conn, &rejected_path).await;
        rejected
            .set_property("DesktopId", "untrusted-denied")
            .await
            .unwrap();
        rejected
            .set_property("RequestedAccuracyLevel", 5u32)
            .await
            .unwrap();
        let err = rejected.call::<_, _, ()>("Start", &()).await.unwrap_err();
        assert!(
            access_denied(&err),
            "unexpected rejected Start error: {err}"
        );
        assert!(!rejected.get_property::<bool>("Active").await.unwrap());
        assert_eq!(
            agent_state.calls.lock().unwrap().last().cloned(),
            Some(("untrusted-denied".to_string(), 2))
        );

        // MaxAccuracyLevel = 0 disables geolocation even for a trusted desktop id.
        agent_state.max_accuracy_level.store(0, Ordering::SeqCst);
        let dms_path: OwnedObjectPath = manager.call("CreateClient", &()).await.unwrap();
        let dms_client = client_proxy(&client_conn, &dms_path).await;
        dms_client.set_property("DesktopId", "dms").await.unwrap();
        let err = dms_client.call::<_, _, ()>("Start", &()).await.unwrap_err();
        assert!(access_denied(&err), "unexpected max=0 Start error: {err}");
        assert!(!dms_client.get_property::<bool>("Active").await.unwrap());
        agent_state.max_accuracy_level.store(5, Ordering::SeqCst);

        let err = agent_manager
            .call::<_, _, ()>("AddAgent", &("evil".to_string(),))
            .await
            .unwrap_err();
        assert!(access_denied(&err), "unexpected evil AddAgent error: {err}");

        // Agent authorization timeout clears the pending flag for a retry.
        *agent_state.authorize_result.lock().unwrap() = (true, 2);
        agent_state.authorize_delay_ms.store(1500, Ordering::SeqCst);
        let timeout_path: OwnedObjectPath = manager.call("CreateClient", &()).await.unwrap();
        let timeout_client = client_proxy(&client_conn, &timeout_path).await;
        timeout_client
            .set_property("DesktopId", "untrusted-slow")
            .await
            .unwrap();
        timeout_client
            .set_property("RequestedAccuracyLevel", 5u32)
            .await
            .unwrap();
        let err = timeout_client
            .call::<_, _, ()>("Start", &())
            .await
            .unwrap_err();
        assert!(
            err.to_string().to_lowercase().contains("timed out"),
            "unexpected timeout error: {err}"
        );
        assert!(!timeout_client.get_property::<bool>("Active").await.unwrap());
        tokio::time::sleep(Duration::from_millis(700)).await;
        agent_state.authorize_delay_ms.store(0, Ordering::SeqCst);
        timeout_client.call::<_, _, ()>("Start", &()).await.unwrap();
        assert!(wait_for_bool(&timeout_client, "Active", true).await);

        // Disconnecting the mock agent removes its registration.
        drop(agent_manager);
        agent_conn.close().await.unwrap();
        let after_path: OwnedObjectPath = manager.call("CreateClient", &()).await.unwrap();
        let after_untrusted = client_proxy(&client_conn, &after_path).await;
        after_untrusted
            .set_property("DesktopId", "untrusted-after")
            .await
            .unwrap();
        let mut denied = false;
        let mut last_err = String::new();
        for _ in 0..100 {
            match after_untrusted.call::<_, _, ()>("Start", &()).await {
                Ok(()) => break,
                Err(err) => {
                    last_err = err.to_string();
                    if access_denied(&err) && last_err.to_lowercase().contains("not allowed") {
                        denied = true;
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            denied,
            "untrusted Start did not return AccessDenied after agent disconnect: {last_err}"
        );
        let dms_after_path: OwnedObjectPath = manager.call("CreateClient", &()).await.unwrap();
        let dms_after = client_proxy(&client_conn, &dms_after_path).await;
        dms_after.set_property("DesktopId", "dms").await.unwrap();
        dms_after.call::<_, _, ()>("Start", &()).await.unwrap();
        assert!(wait_for_bool(&dms_after, "Active", true).await);
        service_task.abort();
    });
}

#[test]
fn dbus_portal_flow() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() == Some("1") {
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let status = Command::new("dbus-run-session")
        .arg("--")
        .arg(&exe)
        .arg("--exact")
        .arg("dbus_portal_child")
        .arg("--nocapture")
        .env("IPCLUE_DBUS_CHILD", "1")
        .status()
        .expect("run dbus-run-session");
    assert!(status.success(), "isolated D-Bus portal test failed");
}

#[test]
fn dbus_portal_child() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() != Some("1") {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let port = start_json_server(r#"{"lat":1.0,"lng":2.0}"#).await;
        let config = Config::from_toml_str(&format!(
            r#"
            [service]
            allowed_desktop_ids = ["xdg-desktop-portal"]

            [ip]
            source = "connection"

            [[providers]]
            name = "mock"
            url = "http://127.0.0.1:{port}/"
            parser = "jq"
            filter = "."
            timeout_ms = 2000
            cache_ttl_secs = 60
            "#
        ))
        .unwrap();
        let service_task = tokio::spawn(async move {
            let _ = ipclue::dbus::run_service(config, true).await;
        });

        let conn = Connection::session().await.unwrap();
        let manager = wait_for_manager(&conn).await;
        let observer_conn = Connection::session().await.unwrap();
        let observer_manager = wait_for_manager(&observer_conn).await;

        let client_path: OwnedObjectPath = manager.call("GetClient", &()).await.unwrap();
        let client = client_proxy(&conn, &client_path).await;
        let mut signals = client.receive_signal("LocationUpdated").await.unwrap();
        client
            .set_property("DesktopId", "xdg-desktop-portal")
            .await
            .unwrap();
        client
            .set_property("RequestedAccuracyLevel", 5u32)
            .await
            .unwrap();
        client.set_property("TimeThreshold", 0u32).await.unwrap();
        client
            .set_property("DistanceThreshold", 0u32)
            .await
            .unwrap();
        client.call::<_, _, ()>("Start", &()).await.unwrap();
        assert!(wait_for_bool(&client, "Active", true).await);
        assert!(wait_for_bool(&manager, "InUse", true).await);
        let message = tokio::time::timeout(Duration::from_secs(5), signals.next())
            .await
            .expect("LocationUpdated timed out")
            .expect("signal stream ended");
        let (old_path, new_path): (OwnedObjectPath, OwnedObjectPath) =
            message.body().deserialize().unwrap();
        assert_eq!(old_path.as_str(), "/");
        let location = Proxy::new_owned(
            conn.clone(),
            "org.freedesktop.GeoClue2",
            new_path.as_str().to_string(),
            "org.freedesktop.GeoClue2.Location",
        )
        .await
        .unwrap();
        let latitude: f64 = location.get_property("Latitude").await.unwrap();
        let longitude: f64 = location.get_property("Longitude").await.unwrap();
        assert!((latitude - 1.0).abs() < 1e-9);
        assert!((longitude - 2.0).abs() < 1e-9);

        // A second portal session reuses the same client and Start is idempotent.
        let again: OwnedObjectPath = manager.call("GetClient", &()).await.unwrap();
        assert_eq!(again.as_str(), client_path.as_str());
        client.call::<_, _, ()>("Start", &()).await.unwrap();
        let after_restart: OwnedObjectPath = manager.call("GetClient", &()).await.unwrap();
        assert_eq!(after_restart.as_str(), client_path.as_str());
        assert!(client.get_property::<bool>("Active").await.unwrap());

        client.call::<_, _, ()>("Stop", &()).await.unwrap();
        assert!(wait_for_bool(&client, "Active", false).await);
        assert!(wait_for_bool(&observer_manager, "InUse", false).await);

        let observer = client_proxy(&observer_conn, &client_path).await;
        drop(signals);
        drop(client);
        drop(location);
        drop(manager);
        conn.close().await.unwrap();
        let mut gone = false;
        for _ in 0..100 {
            if observer.get_property::<bool>("Active").await.is_err() {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(gone, "portal client object survived portal disconnect");
        service_task.abort();
    });
}

async fn wait_for_manager(conn: &Connection) -> Proxy<'static> {
    for _ in 0..50 {
        let proxy = uncached_proxy(
            conn,
            "org.freedesktop.GeoClue2",
            "/org/freedesktop/GeoClue2/Manager",
            "org.freedesktop.GeoClue2.Manager",
        )
        .await;
        if proxy.get_property::<bool>("InUse").await.is_ok() {
            return proxy;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("ipclue D-Bus service did not appear");
}
