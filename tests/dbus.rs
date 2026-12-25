use std::process::Command;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, Proxy};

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
        let client2_path: OwnedObjectPath = manager.call("GetClient", &()).await.unwrap();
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

        let client3_path: OwnedObjectPath = manager.call("GetClient", &()).await.unwrap();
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

async fn wait_for_manager(conn: &Connection) -> Proxy<'static> {
    for _ in 0..50 {
        if let Ok(proxy) = Proxy::new_owned(
            conn.clone(),
            "org.freedesktop.GeoClue2",
            "/org/freedesktop/GeoClue2/Manager".to_string(),
            "org.freedesktop.GeoClue2.Manager",
        )
        .await
            && proxy.get_property::<bool>("InUse").await.is_ok()
        {
            return proxy;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("ipclue D-Bus service did not appear");
}
