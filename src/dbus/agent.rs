use std::fmt;
use std::time::Duration;

use zbus::{Connection, Proxy};

pub(crate) const AGENT_PATH: &str = "/org/freedesktop/GeoClue2/Agent";
pub(crate) const AGENT_INTERFACE: &str = "org.freedesktop.GeoClue2.Agent";
pub(crate) const AGENT_PROPERTY_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) async fn get_max_accuracy_level(
    conn: &Connection,
    destination: &str,
) -> zbus::Result<u32> {
    match tokio::time::timeout(AGENT_PROPERTY_TIMEOUT, async {
        let proxy = Proxy::new(conn, destination, AGENT_PATH, AGENT_INTERFACE).await?;
        proxy.get_property::<u32>("MaxAccuracyLevel").await
    })
    .await
    {
        Ok(result) => result,
        Err(_) => Err(zbus::Error::Failure(
            "agent MaxAccuracyLevel query timed out".into(),
        )),
    }
}

#[derive(Debug)]
pub(crate) enum AgentCallError {
    Timeout,
    Dbus(zbus::Error),
}

impl fmt::Display for AgentCallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("timed out"),
            Self::Dbus(err) => write!(f, "{err}"),
        }
    }
}

pub(crate) async fn authorize_app(
    conn: &Connection,
    destination: &str,
    desktop_id: &str,
    requested_level: u32,
    timeout: Duration,
) -> Result<(bool, u32), AgentCallError> {
    let future = async {
        let proxy = Proxy::new(conn, destination, AGENT_PATH, AGENT_INTERFACE)
            .await
            .map_err(AgentCallError::Dbus)?;
        proxy
            .call::<_, _, (bool, u32)>("AuthorizeApp", &(desktop_id, requested_level))
            .await
            .map_err(AgentCallError::Dbus)
    };
    match tokio::time::timeout(timeout, future).await {
        Ok(result) => result,
        Err(_) => Err(AgentCallError::Timeout),
    }
}
