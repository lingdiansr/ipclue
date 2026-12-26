mod common;

use std::process::Command;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, Proxy, interface};

use common::{MockServer, start_mock};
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

async fn start_counting_json_server(
    body: &'static str,
    gate_first: bool,
) -> (u16, Arc<AtomicUsize>, Option<Arc<tokio::sync::Semaphore>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(AtomicUsize::new(0));
    let gate = gate_first.then(|| Arc::new(tokio::sync::Semaphore::new(0)));
    let count_clone = count.clone();
    let gate_clone = gate.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let count = count_clone.clone();
            let gate = gate_clone.clone();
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
                let request_number = count.fetch_add(1, Ordering::SeqCst) + 1;
                if request_number == 1
                    && let Some(gate) = gate
                {
                    let _permit = gate.acquire().await;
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
    (port, count, gate)
}

async fn wait_for_request_count(count: &AtomicUsize, n: usize, context: &str) {
    for _ in 0..250 {
        if count.load(Ordering::SeqCst) >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "{context}: mock server saw {} requests, expected at least {n}",
        count.load(Ordering::SeqCst)
    );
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
            r#"{"lat":12.3456,"lng":78.9012,"accuracy":1234,"timestamp":1700000000,"description":"Example City"}"#,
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
        assert_eq!(accuracy, 4);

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
            .set_property("RequestedAccuracyLevel", 8u32)
            .await
            .unwrap();
        for invalid in [2u32, 3, 7] {
            let err = client
                .set_property("RequestedAccuracyLevel", invalid)
                .await
                .unwrap_err();
            assert!(
                invalid_args(&err),
                "unexpected RequestedAccuracyLevel={invalid} error: {err}"
            );
            let current: u32 = client
                .get_property("RequestedAccuracyLevel")
                .await
                .unwrap();
            assert_eq!(current, 8, "invalid accuracy changed the stored value");
        }
        client
            .set_property("RequestedAccuracyLevel", 4u32)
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
        let timestamp: (u64, u64) = location.get_property("Timestamp").await.unwrap();
        let altitude: f64 = location.get_property("Altitude").await.unwrap();
        let speed: f64 = location.get_property("Speed").await.unwrap();
        let heading: f64 = location.get_property("Heading").await.unwrap();
        let description: String = location.get_property("Description").await.unwrap();
        assert!((latitude - 12.3456).abs() < 1e-9);
        assert!((longitude - 78.9012).abs() < 1e-9);
        assert_eq!(loc_accuracy, 1234.0);
        assert_eq!(timestamp, (1700000000, 0));
        assert_eq!(altitude, f64::MIN);
        assert_eq!(speed, -1.0);
        assert_eq!(heading, -1.0);
        assert_eq!(description, "Example City");

        let properties = uncached_proxy(
            &conn,
            "org.freedesktop.GeoClue2",
            new_path.as_str(),
            "org.freedesktop.DBus.Properties",
        )
        .await;
        let all: std::collections::HashMap<String, zbus::zvariant::OwnedValue> = properties
            .call("GetAll", &("org.freedesktop.GeoClue2.Location",))
            .await
            .unwrap();
        let all_timestamp: (u64, u64) = all
            .get("Timestamp")
            .unwrap()
            .try_clone()
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(all_timestamp, (1700000000, 0));
        let all_altitude: f64 = all
            .get("Altitude")
            .unwrap()
            .try_clone()
            .unwrap()
            .try_into()
            .unwrap();
        let all_speed: f64 = all
            .get("Speed")
            .unwrap()
            .try_clone()
            .unwrap()
            .try_into()
            .unwrap();
        let all_heading: f64 = all
            .get("Heading")
            .unwrap()
            .try_clone()
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(all_altitude, f64::MIN);
        assert_eq!(all_speed, -1.0);
        assert_eq!(all_heading, -1.0);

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

        assert_interface_present(
            &client2,
            "org.freedesktop.GeoClue2.Client",
            "client2 before delete",
        )
        .await;
        manager
            .call::<_, _, ()>("DeleteClient", &(client2_path.clone(),))
            .await
            .unwrap();
        wait_for_interface_gone(
            &client2,
            "org.freedesktop.GeoClue2.Client",
            "client2 after delete",
        )
        .await;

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
        let err = client.set_property("DesktopId", "dms").await.unwrap_err();
        assert!(
            access_denied(&err),
            "restricted UID DesktopId write unexpectedly allowed: {err}"
        );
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
        let err = client.get_property::<bool>("Active").await.unwrap_err();
        assert!(
            access_denied(&err),
            "restricted UID Active read unexpectedly allowed: {err}"
        );
        service_task.abort();
    });
}

fn access_denied(err: &impl std::fmt::Display) -> bool {
    let text = err.to_string().to_lowercase();
    text.contains("access denied")
        || text.contains("accessdenied")
        || text.contains("not allowed")
        || text.contains("not permitted")
}

fn unknown_object_or_interface(err: &impl std::fmt::Display) -> bool {
    let text = err.to_string().to_lowercase();
    text.contains("unknownobject") || text.contains("unknowninterface")
}

async fn assert_interface_present(proxy: &Proxy<'_>, interface: &str, context: &str) {
    let xml = proxy
        .introspect()
        .await
        .unwrap_or_else(|err| panic!("{context}: introspect failed: {err}"));
    let needle = format!(r#"<interface name="{interface}">"#);
    assert!(
        xml.contains(&needle),
        "{context}: interface {interface} missing before removal: {xml}"
    );
}

async fn wait_for_interface_gone(proxy: &Proxy<'_>, interface: &str, context: &str) {
    let needle = format!(r#"<interface name="{interface}">"#);
    for _ in 0..100 {
        match proxy.introspect().await {
            Ok(xml) if !xml.contains(&needle) => return,
            Ok(_) => {}
            Err(err) if unknown_object_or_interface(&err) => return,
            Err(_) => {}
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{context}: interface {interface} survived object removal");
}

async fn assert_no_message<S>(signals: &mut S, timeout: Duration, context: &str)
where
    S: futures_util::Stream<Item = zbus::Message> + Unpin,
{
    assert!(
        tokio::time::timeout(timeout, signals.next()).await.is_err(),
        "{context}: unexpected signal delivered"
    );
}

fn invalid_args(err: &impl std::fmt::Display) -> bool {
    let text = err.to_string().to_lowercase();
    text.contains("invalidargs") && text.contains("requestedaccuracylevel")
}

async fn assert_start_denied<S>(client: &Proxy<'_>, signals: &mut S, context: &str)
where
    S: futures_util::Stream<Item = zbus::Message> + Unpin,
{
    let err = client.call::<_, _, ()>("Start", &()).await.unwrap_err();
    assert!(
        access_denied(&err),
        "{context}: unexpected Start error: {err}"
    );
    assert!(
        !client.get_property::<bool>("Active").await.unwrap(),
        "{context}: denied Start left the client active"
    );
    let location: OwnedObjectPath = client.get_property("Location").await.unwrap();
    assert_eq!(
        location.as_str(),
        "/",
        "{context}: denied Start assigned a location"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), signals.next())
            .await
            .is_err(),
        "{context}: denied Start emitted LocationUpdated"
    );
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
            authorize_result: Mutex::new((true, 4)),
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

        let concurrent_gets: Vec<OwnedObjectPath> =
            futures_util::future::join_all((0..16).map(|_| async {
                let path: OwnedObjectPath = manager1.call("GetClient", &()).await.unwrap();
                path
            }))
            .await;
        let get1 = concurrent_gets[0].clone();
        assert!(
            concurrent_gets
                .iter()
                .all(|path| path.as_str() == get1.as_str()),
            "concurrent GetClient returned different paths: {concurrent_gets:?}"
        );
        let get2: OwnedObjectPath = manager1.call("GetClient", &()).await.unwrap();
        assert_eq!(get1.as_str(), get2.as_str(), "GetClient must reuse");
        let concurrent_created: Vec<OwnedObjectPath> =
            futures_util::future::join_all((0..16).map(|_| async {
                let path: OwnedObjectPath = manager1.call("CreateClient", &()).await.unwrap();
                path
            }))
            .await;
        for (index, path) in concurrent_created.iter().enumerate() {
            assert_ne!(path.as_str(), get1.as_str());
            for previous in &concurrent_created[..index] {
                assert_ne!(
                    path.as_str(),
                    previous.as_str(),
                    "concurrent CreateClient returned duplicate path"
                );
            }
        }
        let c1: OwnedObjectPath = concurrent_created[0].clone();
        let c2: OwnedObjectPath = concurrent_created[1].clone();

        let get_client = client_proxy(&conn1, &get1).await;
        let created1 = client_proxy(&conn1, &c1).await;
        let created2 = client_proxy(&conn1, &c2).await;
        created1.set_property("DesktopId", "dms").await.unwrap();
        created1.call::<_, _, ()>("Start", &()).await.unwrap();
        assert!(wait_for_bool(&created1, "Active", true).await);
        assert!(!get_client.get_property::<bool>("Active").await.unwrap());
        assert!(!created2.get_property::<bool>("Active").await.unwrap());

        assert_interface_present(
            &created1,
            "org.freedesktop.GeoClue2.Client",
            "created1 before delete",
        )
        .await;
        manager1
            .call::<_, _, ()>("DeleteClient", &(c1.clone(),))
            .await
            .unwrap();
        wait_for_interface_gone(
            &created1,
            "org.freedesktop.GeoClue2.Client",
            "created1 after delete",
        )
        .await;
        assert!(created2.get_property::<bool>("Active").await.is_ok());
        assert!(get_client.get_property::<bool>("Active").await.is_ok());

        let mut created2_signals = created2.receive_signal("LocationUpdated").await.unwrap();
        created2.set_property("DesktopId", "dms").await.unwrap();
        created2.call::<_, _, ()>("Start", &()).await.unwrap();
        assert!(wait_for_bool(&created2, "Active", true).await);
        let (_, created2_location) = next_location_update(
            &mut created2_signals,
            Duration::from_secs(5),
            "created2 location",
        )
        .await;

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
        let err = foreign.get_property::<bool>("Active").await.unwrap_err();
        assert!(
            access_denied(&err),
            "same-UID non-owner Active read unexpectedly allowed: {err}"
        );
        assert!(wait_for_bool(&manager2, "InUse", true).await);

        // Same-UID second connection must not read, write, or receive signals
        // belonging to the owning connection.
        let iso_path: OwnedObjectPath = manager1.call("CreateClient", &()).await.unwrap();
        let iso_owner = client_proxy(&conn1, &iso_path).await;
        let iso_observer = client_proxy(&conn2, &iso_path).await;
        let iso_owner_props = uncached_proxy(
            &conn1,
            "org.freedesktop.GeoClue2",
            iso_path.as_str(),
            "org.freedesktop.DBus.Properties",
        )
        .await;
        let iso_observer_props = uncached_proxy(
            &conn2,
            "org.freedesktop.GeoClue2",
            iso_path.as_str(),
            "org.freedesktop.DBus.Properties",
        )
        .await;
        let mut owner_prop_signals = iso_owner_props
            .receive_signal("PropertiesChanged")
            .await
            .unwrap();
        let mut observer_prop_signals = iso_observer_props
            .receive_signal("PropertiesChanged")
            .await
            .unwrap();
        let mut owner_location_signals = iso_owner.receive_signal("LocationUpdated").await.unwrap();
        let mut observer_location_signals = iso_observer
            .receive_signal("LocationUpdated")
            .await
            .unwrap();
        let owner_unique = conn1.unique_name().unwrap().to_string();

        iso_owner.set_property("DesktopId", "dms").await.unwrap();
        let message = tokio::time::timeout(Duration::from_secs(5), owner_prop_signals.next())
            .await
            .expect("owner PropertiesChanged timed out")
            .expect("owner PropertiesChanged stream ended");
        assert_eq!(
            message.header().destination().map(|name| name.to_string()),
            Some(owner_unique.clone()),
            "owner PropertiesChanged must be unicast to the owner"
        );
        assert_no_message(
            &mut observer_prop_signals,
            Duration::from_millis(200),
            "observer after owner property write",
        )
        .await;

        iso_owner
            .set_property("RequestedAccuracyLevel", 4u32)
            .await
            .unwrap();
        iso_owner
            .set_property("TimeThreshold", 10u32)
            .await
            .unwrap();
        iso_owner
            .set_property("DistanceThreshold", 0u32)
            .await
            .unwrap();

        let err = iso_observer
            .set_property("DesktopId", "evil")
            .await
            .unwrap_err();
        assert!(
            access_denied(&err),
            "non-owner DesktopId write unexpectedly allowed: {err}"
        );
        let err = iso_observer
            .set_property("RequestedAccuracyLevel", 8u32)
            .await
            .unwrap_err();
        assert!(
            access_denied(&err),
            "non-owner RequestedAccuracyLevel write unexpectedly allowed: {err}"
        );
        let err = iso_observer
            .set_property("TimeThreshold", 999u32)
            .await
            .unwrap_err();
        assert!(
            access_denied(&err),
            "non-owner TimeThreshold write unexpectedly allowed: {err}"
        );
        let err = iso_observer
            .set_property("DistanceThreshold", 999u32)
            .await
            .unwrap_err();
        assert!(
            access_denied(&err),
            "non-owner DistanceThreshold write unexpectedly allowed: {err}"
        );

        let owner_desktop: String = iso_owner.get_property("DesktopId").await.unwrap();
        let owner_accuracy: u32 = iso_owner
            .get_property("RequestedAccuracyLevel")
            .await
            .unwrap();
        let owner_time: u32 = iso_owner.get_property("TimeThreshold").await.unwrap();
        let owner_distance: u32 = iso_owner.get_property("DistanceThreshold").await.unwrap();
        assert_eq!(owner_desktop, "dms");
        assert_eq!(owner_accuracy, 4);
        assert_eq!(owner_time, 10);
        assert_eq!(owner_distance, 0);

        iso_owner.call::<_, _, ()>("Start", &()).await.unwrap();
        assert!(wait_for_bool(&iso_owner, "Active", true).await);
        let message = tokio::time::timeout(Duration::from_secs(5), owner_location_signals.next())
            .await
            .expect("owner LocationUpdated timed out")
            .expect("owner LocationUpdated stream ended");
        assert_eq!(
            message.header().destination().map(|name| name.to_string()),
            Some(owner_unique),
            "owner LocationUpdated must be unicast to the owner"
        );
        let (iso_old_location, iso_location_path): (OwnedObjectPath, OwnedObjectPath) =
            message.body().deserialize().unwrap();
        assert_eq!(iso_old_location.as_str(), "/");
        assert_no_message(
            &mut observer_prop_signals,
            Duration::from_millis(200),
            "observer after owner Start properties",
        )
        .await;
        assert_no_message(
            &mut observer_location_signals,
            Duration::from_millis(200),
            "observer after owner Start location",
        )
        .await;

        let iso_observer_location_props = uncached_proxy(
            &conn2,
            "org.freedesktop.GeoClue2",
            iso_location_path.as_str(),
            "org.freedesktop.DBus.Properties",
        )
        .await;
        for property in [
            "DesktopId",
            "RequestedAccuracyLevel",
            "TimeThreshold",
            "DistanceThreshold",
            "Active",
            "Location",
        ] {
            let err = iso_observer_props
                .call::<_, _, zbus::zvariant::OwnedValue>(
                    "Get",
                    &("org.freedesktop.GeoClue2.Client", property),
                )
                .await
                .unwrap_err();
            assert!(
                access_denied(&err),
                "non-owner Client.{property} Get unexpectedly allowed: {err}"
            );
        }
        let all_client: std::collections::HashMap<String, zbus::zvariant::OwnedValue> =
            iso_observer_props
                .call("GetAll", &("org.freedesktop.GeoClue2.Client",))
                .await
                .unwrap();
        assert!(
            all_client.is_empty(),
            "non-owner Client.GetAll must be empty: {all_client:?}"
        );

        for property in [
            "Latitude",
            "Longitude",
            "Accuracy",
            "Timestamp",
            "Description",
            "Altitude",
            "Speed",
            "Heading",
        ] {
            let err = iso_observer_location_props
                .call::<_, _, zbus::zvariant::OwnedValue>(
                    "Get",
                    &("org.freedesktop.GeoClue2.Location", property),
                )
                .await
                .unwrap_err();
            assert!(
                access_denied(&err),
                "non-owner Location.{property} Get unexpectedly allowed: {err}"
            );
        }
        let all_location: std::collections::HashMap<String, zbus::zvariant::OwnedValue> =
            iso_observer_location_props
                .call("GetAll", &("org.freedesktop.GeoClue2.Location",))
                .await
                .unwrap();
        assert!(
            all_location.is_empty(),
            "non-owner Location.GetAll must be empty: {all_location:?}"
        );

        let owner_location = location_proxy(&conn1, &iso_location_path).await;
        let owner_latitude: f64 = owner_location.get_property("Latitude").await.unwrap();
        assert!((owner_latitude - 1.0).abs() < 1e-9);
        iso_owner.call::<_, _, ()>("Stop", &()).await.unwrap();
        assert!(wait_for_bool(&iso_owner, "Active", false).await);

        let observer_get = client_proxy(&conn2, &get1).await;
        let observer_c2 = client_proxy(&conn2, &c2).await;
        let mut concurrent_observers = Vec::new();
        for (index, path) in concurrent_created.iter().enumerate().skip(1) {
            let observer = client_proxy(&conn2, path).await;
            assert_interface_present(
                &observer,
                "org.freedesktop.GeoClue2.Client",
                &format!("concurrent client {index} before disconnect"),
            )
            .await;
            concurrent_observers.push(observer);
        }
        let observer_c2_location = uncached_proxy(
            &conn2,
            "org.freedesktop.GeoClue2",
            created2_location.as_str(),
            "org.freedesktop.GeoClue2.Location",
        )
        .await;
        assert_interface_present(
            &observer_get,
            "org.freedesktop.GeoClue2.Client",
            "GetClient object before disconnect",
        )
        .await;
        assert_interface_present(
            &observer_c2,
            "org.freedesktop.GeoClue2.Client",
            "CreateClient object before disconnect",
        )
        .await;
        assert_interface_present(
            &observer_c2_location,
            "org.freedesktop.GeoClue2.Location",
            "Location object before disconnect",
        )
        .await;

        drop(get_client);
        drop(created1);
        drop(created2);
        drop(iso_owner);
        drop(manager1);
        conn1.close().await.unwrap();

        wait_for_interface_gone(
            &observer_get,
            "org.freedesktop.GeoClue2.Client",
            "GetClient object after disconnect",
        )
        .await;
        wait_for_interface_gone(
            &observer_c2,
            "org.freedesktop.GeoClue2.Client",
            "CreateClient object after disconnect",
        )
        .await;
        wait_for_interface_gone(
            &observer_c2_location,
            "org.freedesktop.GeoClue2.Location",
            "Location object after disconnect",
        )
        .await;
        for (index, observer) in concurrent_observers.iter().enumerate() {
            wait_for_interface_gone(
                observer,
                "org.freedesktop.GeoClue2.Client",
                &format!("concurrent client {} after disconnect", index + 1),
            )
            .await;
        }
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
            .set_property("RequestedAccuracyLevel", 8u32)
            .await
            .unwrap();
        untrusted.call::<_, _, ()>("Start", &()).await.unwrap();
        assert!(wait_for_bool(&untrusted, "Active", true).await);
        assert!(wait_for_bool(&manager, "InUse", true).await);
        assert_eq!(
            agent_state.calls.lock().unwrap().last().cloned(),
            Some(("untrusted".to_string(), 4))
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

        // A requested Country level is denied even while the shared engine cache is hot.
        let country_path: OwnedObjectPath = manager.call("CreateClient", &()).await.unwrap();
        let country = client_proxy(&client_conn, &country_path).await;
        let mut country_signals = country.receive_signal("LocationUpdated").await.unwrap();
        country
            .set_property("DesktopId", "untrusted-country")
            .await
            .unwrap();
        country
            .set_property("RequestedAccuracyLevel", 1u32)
            .await
            .unwrap();
        let calls_before = agent_state.calls.lock().unwrap().len();
        assert_start_denied(&country, &mut country_signals, "country request").await;
        assert_eq!(
            agent_state.calls.lock().unwrap().len(),
            calls_before,
            "Country request must not reach AuthorizeApp"
        );
        // Changing back to City allows the same client to retry against the warm cache.
        country
            .set_property("RequestedAccuracyLevel", 4u32)
            .await
            .unwrap();
        country.call::<_, _, ()>("Start", &()).await.unwrap();
        assert!(wait_for_bool(&country, "Active", true).await);
        assert_eq!(
            agent_state.calls.lock().unwrap().last().cloned(),
            Some(("untrusted-country".to_string(), 4))
        );
        let (country_old, _) = next_location_update(
            &mut country_signals,
            Duration::from_secs(5),
            "country retry",
        )
        .await;
        assert_eq!(country_old.as_str(), "/");

        // 0 means unspecified on read but requests City on Start.
        let unspecified_path: OwnedObjectPath = manager.call("CreateClient", &()).await.unwrap();
        let unspecified = client_proxy(&client_conn, &unspecified_path).await;
        let mut unspecified_signals = unspecified.receive_signal("LocationUpdated").await.unwrap();
        unspecified
            .set_property("DesktopId", "untrusted-unspecified")
            .await
            .unwrap();
        unspecified
            .set_property("RequestedAccuracyLevel", 0u32)
            .await
            .unwrap();
        let stored_accuracy: u32 = unspecified
            .get_property("RequestedAccuracyLevel")
            .await
            .unwrap();
        assert_eq!(stored_accuracy, 0);
        unspecified.call::<_, _, ()>("Start", &()).await.unwrap();
        assert!(wait_for_bool(&unspecified, "Active", true).await);
        assert_eq!(
            agent_state.calls.lock().unwrap().last().cloned(),
            Some(("untrusted-unspecified".to_string(), 4))
        );
        let (unspecified_old, _) = next_location_update(
            &mut unspecified_signals,
            Duration::from_secs(5),
            "unspecified accuracy",
        )
        .await;
        assert_eq!(unspecified_old.as_str(), "/");

        // Agent max levels below City (or unknown) deny even trusted clients.
        let max_path: OwnedObjectPath = manager.call("CreateClient", &()).await.unwrap();
        let max_client = client_proxy(&client_conn, &max_path).await;
        let mut max_signals = max_client.receive_signal("LocationUpdated").await.unwrap();
        max_client.set_property("DesktopId", "dms").await.unwrap();
        for max_level in [0u32, 1, 2, 7] {
            agent_state
                .max_accuracy_level
                .store(max_level, Ordering::SeqCst);
            assert_start_denied(
                &max_client,
                &mut max_signals,
                &format!("max={max_level} trusted"),
            )
            .await;
        }
        agent_state.max_accuracy_level.store(5, Ordering::SeqCst);
        max_client.call::<_, _, ()>("Start", &()).await.unwrap();
        assert!(wait_for_bool(&max_client, "Active", true).await);
        next_location_update(
            &mut max_signals,
            Duration::from_secs(5),
            "max accuracy retry",
        )
        .await;

        // Agent allowed levels below City (or unknown) deny an untrusted client.
        let allowed_path: OwnedObjectPath = manager.call("CreateClient", &()).await.unwrap();
        let allowed_client = client_proxy(&client_conn, &allowed_path).await;
        let mut allowed_signals = allowed_client
            .receive_signal("LocationUpdated")
            .await
            .unwrap();
        allowed_client
            .set_property("DesktopId", "untrusted-allowed")
            .await
            .unwrap();
        allowed_client
            .set_property("RequestedAccuracyLevel", 8u32)
            .await
            .unwrap();
        for allowed_level in [0u32, 1, 2] {
            *agent_state.authorize_result.lock().unwrap() = (true, allowed_level);
            assert_start_denied(
                &allowed_client,
                &mut allowed_signals,
                &format!("allowed={allowed_level}"),
            )
            .await;
            assert_eq!(
                agent_state.calls.lock().unwrap().last().cloned(),
                Some(("untrusted-allowed".to_string(), 4))
            );
        }
        *agent_state.authorize_result.lock().unwrap() = (true, 4);
        allowed_client.call::<_, _, ()>("Start", &()).await.unwrap();
        assert!(wait_for_bool(&allowed_client, "Active", true).await);
        next_location_update(
            &mut allowed_signals,
            Duration::from_secs(5),
            "allowed accuracy retry",
        )
        .await;

        // Agent rejection keeps the client inactive.
        *agent_state.authorize_result.lock().unwrap() = (false, 4);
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
            Some(("untrusted-denied".to_string(), 4))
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
        *agent_state.authorize_result.lock().unwrap() = (true, 4);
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
        assert_interface_present(
            &observer,
            "org.freedesktop.GeoClue2.Client",
            "portal observer before disconnect",
        )
        .await;
        drop(signals);
        drop(client);
        drop(location);
        drop(manager);
        conn.close().await.unwrap();
        wait_for_interface_gone(
            &observer,
            "org.freedesktop.GeoClue2.Client",
            "portal observer after disconnect",
        )
        .await;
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

async fn wait_for_requests_at_least(server: &MockServer, n: usize) {
    for _ in 0..250 {
        if server.requests.lock().unwrap().len() >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let count = server.requests.lock().unwrap().len();
    panic!("mock server saw {count} requests, expected at least {n}");
}

async fn next_location_update<S>(
    signals: &mut S,
    timeout: Duration,
    context: &str,
) -> (OwnedObjectPath, OwnedObjectPath)
where
    S: futures_util::Stream<Item = zbus::Message> + Unpin,
{
    let message = tokio::time::timeout(timeout, signals.next())
        .await
        .unwrap_or_else(|_| panic!("{context}: LocationUpdated timed out"))
        .unwrap_or_else(|| panic!("{context}: signal stream ended"));
    message.body().deserialize().unwrap()
}

async fn location_proxy(conn: &Connection, path: &OwnedObjectPath) -> Proxy<'static> {
    Proxy::new_owned(
        conn.clone(),
        "org.freedesktop.GeoClue2",
        path.as_str().to_string(),
        "org.freedesktop.GeoClue2.Location",
    )
    .await
    .unwrap()
}

#[test]
fn dbus_introspect_flow() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() == Some("1") {
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let status = Command::new("dbus-run-session")
        .arg("--")
        .arg(&exe)
        .arg("--exact")
        .arg("dbus_introspect_child")
        .arg("--nocapture")
        .env("IPCLUE_DBUS_CHILD", "1")
        .status()
        .expect("run dbus-run-session");
    assert!(status.success(), "isolated D-Bus introspect test failed");
}

#[test]
fn dbus_introspect_child() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() != Some("1") {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let server = start_mock(|_req| (200, r#"{"lat":1.0,"lng":2.0}"#.to_string(), None)).await;
        let port = server.port;
        let config = Config::from_toml_str(&format!(
            r#"
            [service]
            allowed_desktop_ids = ["dms"]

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

        let manager_xml = manager.introspect().await.unwrap();
        for needle in [
            r#"<interface name="org.freedesktop.GeoClue2.Manager">"#,
            r#"method name="GetClient""#,
            r#"method name="CreateClient""#,
            r#"method name="AddAgent""#,
            r#"method name="DeleteClient""#,
            r#"<property name="InUse" type="b" access="read"/>"#,
            r#"<property name="AvailableAccuracyLevel" type="u" access="read"/>"#,
        ] {
            assert!(
                manager_xml.contains(needle),
                "manager introspection missing {needle:?}: {manager_xml}"
            );
        }

        let client_path: OwnedObjectPath = manager.call("CreateClient", &()).await.unwrap();
        let client = client_proxy(&conn, &client_path).await;
        let client_xml = client.introspect().await.unwrap();
        for needle in [
            r#"<interface name="org.freedesktop.GeoClue2.Client">"#,
            r#"method name="Start""#,
            r#"method name="Stop""#,
        ] {
            assert!(
                client_xml.contains(needle),
                "client introspection missing {needle:?}: {client_xml}"
            );
        }
        for (name, ty, access) in [
            ("DesktopId", "s", "readwrite"),
            ("RequestedAccuracyLevel", "u", "readwrite"),
            ("TimeThreshold", "u", "readwrite"),
            ("DistanceThreshold", "u", "readwrite"),
            ("Active", "b", "read"),
            ("Location", "o", "read"),
        ] {
            let needle = format!(
                r#"<property name="{name}" type="{ty}" access="{access}""#
            );
            assert!(
                client_xml.contains(&needle),
                "client introspection missing property start {needle:?}: {client_xml}"
            );
        }
        assert_eq!(
            client_xml
                .matches(
                    r#"<annotation name="org.freedesktop.DBus.Property.EmitsChangedSignal" value="false"/>"#
                )
                .count(),
            6,
            "client introspection should mark all six properties non-emitting: {client_xml}"
        );

        let mut signals = client.receive_signal("LocationUpdated").await.unwrap();
        client.set_property("DesktopId", "dms").await.unwrap();
        client.call::<_, _, ()>("Start", &()).await.unwrap();
        let (old_path, new_path) =
            next_location_update(&mut signals, Duration::from_secs(5), "introspect").await;
        assert_eq!(old_path.as_str(), "/");

        let location = location_proxy(&conn, &new_path).await;
        let location_xml = location.introspect().await.unwrap();
        for needle in [
            r#"<interface name="org.freedesktop.GeoClue2.Location">"#,
            r#"<property name="Latitude" type="d" access="read"/>"#,
            r#"<property name="Longitude" type="d" access="read"/>"#,
            r#"<property name="Accuracy" type="d" access="read"/>"#,
            r#"<property name="Altitude" type="d" access="read"/>"#,
            r#"<property name="Speed" type="d" access="read"/>"#,
            r#"<property name="Heading" type="d" access="read"/>"#,
            r#"<property name="Timestamp" type="(tt)" access="read"/>"#,
            r#"<property name="Description" type="s" access="read"/>"#,
        ] {
            assert!(
                location_xml.contains(needle),
                "location introspection missing {needle:?}: {location_xml}"
            );
        }
        let latitude: f64 = location.get_property("Latitude").await.unwrap();
        assert_eq!(latitude, 1.0);
        let default_timestamp: (u64, u64) =
            location.get_property("Timestamp").await.unwrap();
        assert!(default_timestamp.0 > 0);
        assert_eq!(default_timestamp.1, 0);
        client.call::<_, _, ()>("Stop", &()).await.unwrap();
        service_task.abort();
    });
}

#[test]
fn dbus_shared_refresh_flow() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() == Some("1") {
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let status = Command::new("dbus-run-session")
        .arg("--")
        .arg(&exe)
        .arg("--exact")
        .arg("dbus_shared_refresh_child")
        .arg("--nocapture")
        .env("IPCLUE_DBUS_CHILD", "1")
        .status()
        .expect("run dbus-run-session");
    assert!(
        status.success(),
        "isolated D-Bus shared refresh test failed"
    );
}

#[test]
fn dbus_shared_refresh_child() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() != Some("1") {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let server = start_mock(|_req| {
            (
                200,
                r#"{"location":{"lat":1.0,"lng":2.0}}"#.to_string(),
                None,
            )
        })
        .await;
        let port = server.port;
        let config = Config::from_toml_str(&format!(
            r#"
            [service]
            allowed_desktop_ids = ["dms"]
            refetch_interval_secs = 60

            [ip]
            source = "connection"

            [[providers]]
            name = "mock"
            profile = "ichnaea"
            url = "http://127.0.0.1:{port}/"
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

        let a_path: OwnedObjectPath = manager.call("CreateClient", &()).await.unwrap();
        let b_path: OwnedObjectPath = manager.call("CreateClient", &()).await.unwrap();
        let a = client_proxy(&conn, &a_path).await;
        let b = client_proxy(&conn, &b_path).await;
        let mut a_signals = a.receive_signal("LocationUpdated").await.unwrap();
        let mut b_signals = b.receive_signal("LocationUpdated").await.unwrap();
        a.set_property("DesktopId", "dms").await.unwrap();
        b.set_property("DesktopId", "dms").await.unwrap();
        a.call::<_, _, ()>("Start", &()).await.unwrap();
        b.call::<_, _, ()>("Start", &()).await.unwrap();

        let (_, a_new) =
            next_location_update(&mut a_signals, Duration::from_secs(5), "shared A").await;
        let (_, b_new) =
            next_location_update(&mut b_signals, Duration::from_secs(5), "shared B").await;
        let a_loc = location_proxy(&conn, &a_new).await;
        let b_loc = location_proxy(&conn, &b_new).await;
        let a_lat: f64 = a_loc.get_property("Latitude").await.unwrap();
        let a_lng: f64 = a_loc.get_property("Longitude").await.unwrap();
        let b_lat: f64 = b_loc.get_property("Latitude").await.unwrap();
        let b_lng: f64 = b_loc.get_property("Longitude").await.unwrap();
        assert_eq!(a_lat, 1.0);
        assert_eq!(a_lng, 2.0);
        assert_eq!(b_lat, 1.0);
        assert_eq!(b_lng, 2.0);
        assert_eq!(
            server.requests.lock().unwrap().len(),
            1,
            "shared engine must issue one HTTP request"
        );
        a.call::<_, _, ()>("Stop", &()).await.unwrap();
        b.call::<_, _, ()>("Stop", &()).await.unwrap();
        service_task.abort();
    });
}

#[test]
fn dbus_time_threshold_flow() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() == Some("1") {
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let status = Command::new("dbus-run-session")
        .arg("--")
        .arg(&exe)
        .arg("--exact")
        .arg("dbus_time_threshold_child")
        .arg("--nocapture")
        .env("IPCLUE_DBUS_CHILD", "1")
        .status()
        .expect("run dbus-run-session");
    assert!(
        status.success(),
        "isolated D-Bus time threshold test failed"
    );
}

#[test]
fn dbus_time_threshold_child() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() != Some("1") {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let server = start_mock(|_req| {
            (
                200,
                r#"{"location":{"lat":1.0,"lng":2.0},"accuracy":5000}"#.to_string(),
                None,
            )
        })
        .await;
        let port = server.port;
        let config = Config::from_toml_str(&format!(
            r#"
            [service]
            allowed_desktop_ids = ["dms"]
            refetch_interval_secs = 1
            max_stale_secs = 0

            [ip]
            source = "connection"

            [[providers]]
            name = "mock"
            profile = "ichnaea"
            url = "http://127.0.0.1:{port}/"
            timeout_ms = 2000
            cache_ttl_secs = 1
            negative_cache_ttl_secs = 0
            "#
        ))
        .unwrap();
        let service_task = tokio::spawn(async move {
            let _ = ipclue::dbus::run_service(config, true).await;
        });

        let conn = Connection::session().await.unwrap();
        let manager = wait_for_manager(&conn).await;

        let a_path: OwnedObjectPath = manager.call("CreateClient", &()).await.unwrap();
        let a = client_proxy(&conn, &a_path).await;
        let mut a_signals = a.receive_signal("LocationUpdated").await.unwrap();
        a.set_property("DesktopId", "dms").await.unwrap();
        a.set_property("TimeThreshold", 10u32).await.unwrap();
        a.call::<_, _, ()>("Start", &()).await.unwrap();
        let (_, a_new) =
            next_location_update(&mut a_signals, Duration::from_secs(5), "time A").await;
        let a_loc = location_proxy(&conn, &a_new).await;
        let a_lat: f64 = a_loc.get_property("Latitude").await.unwrap();
        assert_eq!(a_lat, 1.0);

        tokio::time::sleep(Duration::from_millis(2300)).await;
        assert_eq!(
            server.requests.lock().unwrap().len(),
            1,
            "10s time threshold must not refetch within 2.3s"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(300), a_signals.next())
                .await
                .is_err(),
            "10s time threshold emitted an extra LocationUpdated"
        );
        a.call::<_, _, ()>("Stop", &()).await.unwrap();
        assert!(wait_for_bool(&a, "Active", false).await);
        drop(a_signals);

        let b_path: OwnedObjectPath = manager.call("CreateClient", &()).await.unwrap();
        let b = client_proxy(&conn, &b_path).await;
        let mut b_signals = b.receive_signal("LocationUpdated").await.unwrap();
        b.set_property("DesktopId", "dms").await.unwrap();
        b.set_property("TimeThreshold", 0u32).await.unwrap();
        b.call::<_, _, ()>("Start", &()).await.unwrap();
        let (_, b_new1) =
            next_location_update(&mut b_signals, Duration::from_secs(5), "time B first").await;
        let b_loc1 = location_proxy(&conn, &b_new1).await;
        let b_lat1: f64 = b_loc1.get_property("Latitude").await.unwrap();
        assert_eq!(b_lat1, 1.0);
        let (_, b_new2) =
            next_location_update(&mut b_signals, Duration::from_secs(4), "time B second").await;
        assert_ne!(b_new2.as_str(), b_new1.as_str());
        wait_for_requests_at_least(&server, 3).await;
        assert!(server.requests.lock().unwrap().len() >= 3);

        b.call::<_, _, ()>("Stop", &()).await.unwrap();
        service_task.abort();
    });
}

#[test]
fn dbus_distance_threshold_flow() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() == Some("1") {
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let status = Command::new("dbus-run-session")
        .arg("--")
        .arg(&exe)
        .arg("--exact")
        .arg("dbus_distance_threshold_child")
        .arg("--nocapture")
        .env("IPCLUE_DBUS_CHILD", "1")
        .status()
        .expect("run dbus-run-session");
    assert!(
        status.success(),
        "isolated D-Bus distance threshold test failed"
    );
}

#[test]
fn dbus_distance_threshold_child() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() != Some("1") {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        let server = start_mock(move |_req| {
            let n = calls_clone.fetch_add(1, AtomicOrdering::SeqCst);
            let (lat, lng) = match n {
                0 => (1.0, 2.0),
                1 => (1.0001, 2.0),
                _ => (1.01, 2.0),
            };
            (
                200,
                format!(r#"{{"location":{{"lat":{lat},"lng":{lng}}},"accuracy":5000}}"#),
                None,
            )
        })
        .await;
        let port = server.port;
        let config = Config::from_toml_str(&format!(
            r#"
            [service]
            allowed_desktop_ids = ["dms"]
            refetch_interval_secs = 1
            max_stale_secs = 0

            [ip]
            source = "connection"

            [[providers]]
            name = "mock"
            profile = "ichnaea"
            url = "http://127.0.0.1:{port}/"
            timeout_ms = 2000
            cache_ttl_secs = 1
            negative_cache_ttl_secs = 0
            "#
        ))
        .unwrap();
        let service_task = tokio::spawn(async move {
            let _ = ipclue::dbus::run_service(config, true).await;
        });

        let conn = Connection::session().await.unwrap();
        let manager = wait_for_manager(&conn).await;

        let client_path: OwnedObjectPath = manager.call("CreateClient", &()).await.unwrap();
        let client = client_proxy(&conn, &client_path).await;
        client.set_property("DesktopId", "dms").await.unwrap();
        client
            .set_property("DistanceThreshold", 1000u32)
            .await
            .unwrap();

        let latitudes = Arc::new(Mutex::new(Vec::new()));
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let collector_conn = conn.clone();
        let collector_path = client_path.clone();
        let collector_latitudes = latitudes.clone();
        let collector = tokio::spawn(async move {
            let proxy = client_proxy(&collector_conn, &collector_path).await;
            let mut signals = proxy.receive_signal("LocationUpdated").await.unwrap();
            let _ = ready_tx.send(());
            while let Some(message) = signals.next().await {
                let Ok((_, new_path)) = message
                    .body()
                    .deserialize::<(OwnedObjectPath, OwnedObjectPath)>()
                else {
                    continue;
                };
                let Ok(location) = Proxy::new_owned(
                    collector_conn.clone(),
                    "org.freedesktop.GeoClue2",
                    new_path.as_str().to_string(),
                    "org.freedesktop.GeoClue2.Location",
                )
                .await
                else {
                    continue;
                };
                if let Ok(latitude) = location.get_property::<f64>("Latitude").await {
                    collector_latitudes.lock().unwrap().push(latitude);
                }
            }
        });
        ready_rx.await.expect("collector subscription failed");

        client.call::<_, _, ()>("Start", &()).await.unwrap();
        wait_for_requests_at_least(&server, 3).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        client.call::<_, _, ()>("Stop", &()).await.unwrap();
        collector.abort();
        let _ = collector.await;

        let collected = latitudes.lock().unwrap().clone();
        assert_eq!(
            collected.len(),
            2,
            "unexpected latitude sequence: {collected:?}"
        );
        assert!(
            (collected[0] - 1.0).abs() < 1e-9,
            "first latitude: {}",
            collected[0]
        );
        assert!(
            (collected[1] - 1.01).abs() < 1e-9,
            "second latitude: {}",
            collected[1]
        );
        assert!(
            collected.iter().all(|lat| (lat - 1.0001).abs() > 1e-9),
            "below-threshold latitude was published: {collected:?}"
        );
        service_task.abort();
    });
}

#[test]
fn dbus_filter_timeout_survives_flow() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() == Some("1") {
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let status = Command::new("dbus-run-session")
        .arg("--")
        .arg(&exe)
        .arg("--exact")
        .arg("dbus_filter_timeout_survives_child")
        .arg("--nocapture")
        .env("IPCLUE_DBUS_CHILD", "1")
        .status()
        .expect("run dbus-run-session");
    assert!(
        status.success(),
        "isolated D-Bus filter timeout test failed"
    );
}

#[test]
fn dbus_filter_timeout_survives_child() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() != Some("1") {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let server = start_mock(|req| match req.path.as_str() {
            "/slow" => (200, "{}".to_string(), None),
            "/fast" => (
                200,
                r#"{"location":{"lat":12.3456,"lng":78.9012},"accuracy":5000}"#.to_string(),
                None,
            ),
            _ => (404, "{}".to_string(), None),
        })
        .await;
        let port = server.port;
        let config = Config::from_toml_str(&format!(
            r#"
            [service]
            allowed_desktop_ids = ["dms"]

            [ip]
            source = "connection"

            [[providers]]
            name = "slow-filter"
            url = "http://127.0.0.1:{port}/slow"
            parser = "jq"
            filter = 'if . == null then {{lat: 0, lng: 0}} else reduce range(0; 1000000000000) as $i (0; .+$i) end'
            timeout_ms = 800
            priority = 0

            [[providers]]
            name = "fast"
            url = "http://127.0.0.1:{port}/fast"
            profile = "ichnaea"
            priority = 1
            "#
        ))
        .unwrap();
        let service_task = tokio::spawn(async move {
            let _ = ipclue::dbus::run_service(config, true).await;
        });

        let conn = Connection::session().await.unwrap();
        let manager = wait_for_manager(&conn).await;

        let client_path: OwnedObjectPath = manager.call("CreateClient", &()).await.unwrap();
        let client = client_proxy(&conn, &client_path).await;
        let mut signals = client.receive_signal("LocationUpdated").await.unwrap();
        client.set_property("DesktopId", "dms").await.unwrap();
        client.call::<_, _, ()>("Start", &()).await.unwrap();

        let mut saw_slow = false;
        for _ in 0..250 {
            if server
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|req| req.path == "/slow")
            {
                saw_slow = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(saw_slow, "slow provider was never requested");

        let conn2 = Connection::session().await.unwrap();
        let manager2 = wait_for_manager(&conn2).await;
        let started = std::time::Instant::now();
        let created: OwnedObjectPath = manager2.call("CreateClient", &()).await.unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(300),
            "CreateClient blocked for {elapsed:?} while jq filter ran"
        );
        assert!(
            created
                .as_str()
                .starts_with("/org/freedesktop/GeoClue2/Client/"),
            "invalid created client path: {}",
            created.as_str()
        );

        let (old_path, new_path) = next_location_update(
            &mut signals,
            Duration::from_secs(4),
            "filter timeout",
        )
        .await;
        assert_eq!(old_path.as_str(), "/");
        let location = location_proxy(&conn, &new_path).await;
        let latitude: f64 = location.get_property("Latitude").await.unwrap();
        let longitude: f64 = location.get_property("Longitude").await.unwrap();
        assert!(
            (latitude - 12.3456).abs() < 1e-9,
            "latitude {latitude}"
        );
        assert!(
            (longitude - 78.9012).abs() < 1e-9,
            "longitude {longitude}"
        );
        assert!(
            server
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|req| req.path == "/fast"),
            "fast provider was not requested after the slow filter timed out"
        );
        client.call::<_, _, ()>("Stop", &()).await.unwrap();
        service_task.abort();
    });
}

#[test]
fn dbus_provider_http_flow() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() == Some("1") {
        return;
    }
    let exe = std::env::current_exe().unwrap();
    for case in ["ipinfo", "ichnaea", "gmaps"] {
        let status = Command::new("dbus-run-session")
            .arg("--")
            .arg(&exe)
            .arg("--exact")
            .arg("dbus_provider_http_child")
            .arg("--nocapture")
            .env("IPCLUE_DBUS_CHILD", "1")
            .env("IPCLUE_PROVIDER_CASE", case)
            .status()
            .expect("run dbus-run-session");
        assert!(status.success(), "provider http case {case} failed");
    }
}

#[test]
fn dbus_provider_http_child() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() != Some("1") {
        return;
    }
    let case = std::env::var("IPCLUE_PROVIDER_CASE").unwrap_or_else(|_| "ipinfo".to_string());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let server = match case.as_str() {
            "ipinfo" => {
                start_mock(|_req| {
                    (
                        200,
                        r#"{"loc":"12.3456,78.9012"}"#.to_string(),
                        None,
                    )
                })
                .await
            }
            "ichnaea" => {
                start_mock(|_req| {
                    (
                        200,
                        r#"{"location":{"lat":1.0,"lng":2.0},"accuracy":5000}"#.to_string(),
                        None,
                    )
                })
                .await
            }
            "gmaps" => {
                start_mock(|_req| {
                    (
                        200,
                        r#"{"location":{"lat":3.0,"lng":4.0},"accuracy":1200}"#.to_string(),
                        None,
                    )
                })
                .await
            }
            other => panic!("unknown provider case: {other}"),
        };
        let port = server.port;
        let config = match case.as_str() {
            "ipinfo" => Config::from_toml_str(&format!(
                r#"
                [service]
                allowed_desktop_ids = ["dms"]

                [ip]
                source = "connection"

                [[providers]]
                name = "ipinfo"
                url = "http://127.0.0.1:{port}/ipinfo"
                parser = "jq"
                filter = '{{lat: (.loc|split(",")[0]|tonumber), lng: (.loc|split(",")[1]|tonumber)}}'
                method = "GET"
                timeout_ms = 2000
                "#
            ))
            .unwrap(),
            "ichnaea" => Config::from_toml_str(&format!(
                r#"
                [service]
                allowed_desktop_ids = ["dms"]

                [ip]
                source = "connection"

                [[providers]]
                name = "ichnaea"
                profile = "ichnaea"
                url = "http://127.0.0.1:{port}/ichnaea"
                timeout_ms = 2000
                "#
            ))
            .unwrap(),
            "gmaps" => Config::from_toml_str(&format!(
                r#"
                [service]
                allowed_desktop_ids = ["dms"]

                [ip]
                source = "connection"

                [secrets]
                gmaps = "test-key"

                [[providers]]
                name = "gmaps"
                profile = "gmaps"
                url = "http://127.0.0.1:{port}/gmaps?key={{gmaps}}"
                timeout_ms = 2000
                "#
            ))
            .unwrap(),
            other => panic!("unknown provider case: {other}"),
        };
        let service_task = tokio::spawn(async move {
            let _ = ipclue::dbus::run_service(config, true).await;
        });

        let conn = Connection::session().await.unwrap();
        let manager = wait_for_manager(&conn).await;
        let client_path: OwnedObjectPath = manager.call("GetClient", &()).await.unwrap();
        let client = client_proxy(&conn, &client_path).await;
        let mut signals = client.receive_signal("LocationUpdated").await.unwrap();
        client.set_property("DesktopId", "dms").await.unwrap();
        client.call::<_, _, ()>("Start", &()).await.unwrap();

        let (old_path, new_path) =
            next_location_update(&mut signals, Duration::from_secs(5), "provider http").await;
        assert_eq!(old_path.as_str(), "/");
        let location = location_proxy(&conn, &new_path).await;
        let latitude: f64 = location.get_property("Latitude").await.unwrap();
        let longitude: f64 = location.get_property("Longitude").await.unwrap();
        let accuracy: f64 = location.get_property("Accuracy").await.unwrap();

        let recorded = server.requests.lock().unwrap().clone();
        assert_eq!(
            recorded.len(),
            1,
            "expected exactly one provider request: {recorded:?}"
        );
        let request = &recorded[0];
        match case.as_str() {
            "ipinfo" => {
                assert_eq!(request.method, "GET");
                assert_eq!(request.path, "/ipinfo");
                assert_eq!(request.content_type, None);
                assert_eq!(request.body, "");
                assert!((latitude - 12.3456).abs() < 1e-9, "latitude {latitude}");
                assert!((longitude - 78.9012).abs() < 1e-9, "longitude {longitude}");
            }
            "ichnaea" => {
                assert_eq!(request.method, "POST");
                assert_eq!(request.path, "/ichnaea");
                assert_eq!(request.content_type.as_deref(), Some("application/json"));
                assert_eq!(request.body, r#"{"considerIp":true}"#);
                assert!((latitude - 1.0).abs() < 1e-9);
                assert!((longitude - 2.0).abs() < 1e-9);
                assert_eq!(accuracy, 5000.0);
            }
            "gmaps" => {
                assert_eq!(request.method, "POST");
                assert_eq!(request.path, "/gmaps?key=test-key");
                assert_eq!(request.content_type.as_deref(), Some("application/json"));
                assert_eq!(request.body, r#"{"considerIp":true}"#);
                assert!((latitude - 3.0).abs() < 1e-9);
                assert!((longitude - 4.0).abs() < 1e-9);
                assert_eq!(accuracy, 1200.0);
            }
            other => panic!("unknown provider case: {other}"),
        }
        client.call::<_, _, ()>("Stop", &()).await.unwrap();
        service_task.abort();
    });
}

#[test]
fn dbus_restart_refresh_flow() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() == Some("1") {
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let status = Command::new("dbus-run-session")
        .arg("--")
        .arg(&exe)
        .arg("--exact")
        .arg("dbus_restart_refresh_child")
        .arg("--nocapture")
        .env("IPCLUE_DBUS_CHILD", "1")
        .status()
        .expect("run dbus-run-session");
    assert!(
        status.success(),
        "isolated D-Bus restart refresh test failed"
    );
}

#[test]
fn dbus_restart_refresh_child() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() != Some("1") {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (port, requests, gate) = start_counting_json_server(
            r#"{"location":{"lat":1.0,"lng":2.0},"accuracy":5000}"#,
            true,
        )
        .await;
        let gate = gate.expect("gated server must expose a gate");
        let config = Config::from_toml_str(&format!(
            r#"
            [service]
            allowed_desktop_ids = ["dms"]
            refetch_interval_secs = 1
            max_stale_secs = 0

            [ip]
            source = "connection"

            [[providers]]
            name = "mock"
            profile = "ichnaea"
            url = "http://127.0.0.1:{port}/"
            timeout_ms = 5000
            cache_ttl_secs = 0
            negative_cache_ttl_secs = 0
            "#
        ))
        .unwrap();
        let service_task = tokio::spawn(async move {
            let _ = ipclue::dbus::run_service(config, true).await;
        });

        let conn = Connection::session().await.unwrap();
        let manager = wait_for_manager(&conn).await;
        let client_path: OwnedObjectPath = manager.call("GetClient", &()).await.unwrap();
        let client = client_proxy(&conn, &client_path).await;
        let mut signals = client.receive_signal("LocationUpdated").await.unwrap();
        client.set_property("DesktopId", "dms").await.unwrap();
        client.set_property("TimeThreshold", 3u32).await.unwrap();
        client
            .set_property("DistanceThreshold", 0u32)
            .await
            .unwrap();

        // Restart while the first fetch is blocked in flight.
        client.call::<_, _, ()>("Start", &()).await.unwrap();
        assert!(wait_for_bool(&client, "Active", true).await);
        wait_for_request_count(&requests, 1, "blocked first request").await;
        client.call::<_, _, ()>("Stop", &()).await.unwrap();
        assert!(wait_for_bool(&client, "Active", false).await);
        client.call::<_, _, ()>("Start", &()).await.unwrap();
        assert!(wait_for_bool(&client, "Active", true).await);
        gate.add_permits(1);
        let (old_first, first_path) = next_location_update(
            &mut signals,
            Duration::from_secs(5),
            "restart after blocked fetch",
        )
        .await;
        assert_eq!(old_first.as_str(), "/");
        let count_after_first = requests.load(Ordering::SeqCst);
        assert_no_message(
            &mut signals,
            Duration::from_millis(500),
            "after restart first update",
        )
        .await;
        assert_eq!(
            requests.load(Ordering::SeqCst),
            count_after_first,
            "restart must not issue an extra request within TimeThreshold"
        );
        let (old_normal, normal_path) = next_location_update(
            &mut signals,
            Duration::from_secs(4),
            "normal refresh after restart",
        )
        .await;
        assert_eq!(old_normal.as_str(), first_path.as_str());
        assert_ne!(normal_path.as_str(), first_path.as_str());
        assert!(
            requests.load(Ordering::SeqCst) > count_after_first,
            "normal refresh after TimeThreshold did not issue a request"
        );
        client.call::<_, _, ()>("Stop", &()).await.unwrap();
        assert!(wait_for_bool(&client, "Active", false).await);

        // Restart after a successful update while the loop is sleeping.
        let count_before_start = requests.load(Ordering::SeqCst);
        client.call::<_, _, ()>("Start", &()).await.unwrap();
        assert!(wait_for_bool(&client, "Active", true).await);
        let (old_initial, initial_path) = next_location_update(
            &mut signals,
            Duration::from_secs(5),
            "sleeping restart initial update",
        )
        .await;
        assert_eq!(old_initial.as_str(), "/");
        assert!(requests.load(Ordering::SeqCst) > count_before_start);
        tokio::time::sleep(Duration::from_millis(100)).await;
        client.call::<_, _, ()>("Stop", &()).await.unwrap();
        assert!(wait_for_bool(&client, "Active", false).await);
        client.call::<_, _, ()>("Start", &()).await.unwrap();
        assert!(wait_for_bool(&client, "Active", true).await);
        let (old_restarted, restarted_path) = next_location_update(
            &mut signals,
            Duration::from_secs(5),
            "sleeping restart update",
        )
        .await;
        assert_eq!(old_restarted.as_str(), "/");
        assert_ne!(restarted_path.as_str(), initial_path.as_str());
        let count_after_restart = requests.load(Ordering::SeqCst);
        assert_no_message(
            &mut signals,
            Duration::from_millis(500),
            "after sleeping restart update",
        )
        .await;
        assert_eq!(
            requests.load(Ordering::SeqCst),
            count_after_restart,
            "restart after sleep must not issue an extra request within TimeThreshold"
        );
        let (old_next, next_path) = next_location_update(
            &mut signals,
            Duration::from_secs(4),
            "sleeping restart normal refresh",
        )
        .await;
        assert_eq!(old_next.as_str(), restarted_path.as_str());
        assert_ne!(next_path.as_str(), restarted_path.as_str());
        assert!(
            requests.load(Ordering::SeqCst) > count_after_restart,
            "refresh after TimeThreshold did not issue a request"
        );
        client.call::<_, _, ()>("Stop", &()).await.unwrap();
        assert!(wait_for_bool(&client, "Active", false).await);
        service_task.abort();
    });
}

#[test]
fn dbus_location_history_flow() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() == Some("1") {
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let status = Command::new("dbus-run-session")
        .arg("--")
        .arg(&exe)
        .arg("--exact")
        .arg("dbus_location_history_child")
        .arg("--nocapture")
        .env("IPCLUE_DBUS_CHILD", "1")
        .status()
        .expect("run dbus-run-session");
    assert!(
        status.success(),
        "isolated D-Bus location history test failed"
    );
}

#[test]
fn dbus_location_history_child() {
    if std::env::var("IPCLUE_DBUS_CHILD").ok().as_deref() != Some("1") {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (port, _requests, _gate) = start_counting_json_server(
            r#"{"location":{"lat":1.0,"lng":2.0},"accuracy":5000}"#,
            false,
        )
        .await;
        let config = Config::from_toml_str(&format!(
            r#"
            [service]
            allowed_desktop_ids = ["dms"]
            refetch_interval_secs = 1
            max_stale_secs = 0

            [ip]
            source = "connection"

            [[providers]]
            name = "mock"
            profile = "ichnaea"
            url = "http://127.0.0.1:{port}/"
            timeout_ms = 2000
            cache_ttl_secs = 0
            negative_cache_ttl_secs = 0
            "#
        ))
        .unwrap();
        let service_task = tokio::spawn(async move {
            let _ = ipclue::dbus::run_service(config, true).await;
        });

        let conn = Connection::session().await.unwrap();
        let manager = wait_for_manager(&conn).await;
        let client_path: OwnedObjectPath = manager.call("GetClient", &()).await.unwrap();
        let client = client_proxy(&conn, &client_path).await;
        let mut signals = client.receive_signal("LocationUpdated").await.unwrap();
        client.set_property("DesktopId", "dms").await.unwrap();
        client.set_property("TimeThreshold", 0u32).await.unwrap();
        client
            .set_property("DistanceThreshold", 0u32)
            .await
            .unwrap();
        client.call::<_, _, ()>("Start", &()).await.unwrap();
        assert!(wait_for_bool(&client, "Active", true).await);

        let (old_a, a_path) =
            next_location_update(&mut signals, Duration::from_secs(5), "history A").await;
        assert_eq!(old_a.as_str(), "/");
        let (old_b, b_path) =
            next_location_update(&mut signals, Duration::from_secs(5), "history B").await;
        assert_eq!(old_b.as_str(), a_path.as_str());
        let (old_c, c_path) =
            next_location_update(&mut signals, Duration::from_secs(5), "history C").await;
        assert_eq!(old_c.as_str(), b_path.as_str());
        assert_ne!(c_path.as_str(), b_path.as_str());

        let b_location = location_proxy(&conn, &b_path).await;
        let c_location = location_proxy(&conn, &c_path).await;
        let b_latitude: f64 = b_location.get_property("Latitude").await.unwrap();
        let c_latitude: f64 = c_location.get_property("Latitude").await.unwrap();
        assert_eq!(b_latitude, 1.0);
        assert_eq!(c_latitude, 1.0);

        let a_location = location_proxy(&conn, &a_path).await;
        match a_location.introspect().await {
            Ok(xml) => assert!(
                !xml.contains(r#"<interface name="org.freedesktop.GeoClue2.Location">"#),
                "evicted location A still exposes Location interface: {xml}"
            ),
            Err(err) if unknown_object_or_interface(&err) => {}
            Err(err) => panic!("evicted location A introspection failed unexpectedly: {err}"),
        }

        let (old_d, d_path) =
            next_location_update(&mut signals, Duration::from_secs(5), "history D").await;
        assert_eq!(old_d.as_str(), c_path.as_str());
        assert_ne!(d_path.as_str(), c_path.as_str());
        assert_ne!(d_path.as_str(), b_path.as_str());
        assert_ne!(d_path.as_str(), a_path.as_str());

        wait_for_interface_gone(
            &b_location,
            "org.freedesktop.GeoClue2.Location",
            "location B after D eviction",
        )
        .await;
        let c_uncached = uncached_proxy(
            &conn,
            "org.freedesktop.GeoClue2",
            c_path.as_str(),
            "org.freedesktop.GeoClue2.Location",
        )
        .await;
        let d_uncached = uncached_proxy(
            &conn,
            "org.freedesktop.GeoClue2",
            d_path.as_str(),
            "org.freedesktop.GeoClue2.Location",
        )
        .await;
        let c_retry_latitude: f64 = c_uncached.get_property("Latitude").await.unwrap();
        let d_latitude: f64 = d_uncached.get_property("Latitude").await.unwrap();
        assert_eq!(c_retry_latitude, 1.0);
        assert_eq!(d_latitude, 1.0);

        client.call::<_, _, ()>("Stop", &()).await.unwrap();
        assert!(wait_for_bool(&client, "Active", false).await);
        wait_for_interface_gone(
            &c_uncached,
            "org.freedesktop.GeoClue2.Location",
            "location C after Stop",
        )
        .await;
        wait_for_interface_gone(
            &d_uncached,
            "org.freedesktop.GeoClue2.Location",
            "location D after Stop",
        )
        .await;
        service_task.abort();
    });
}
