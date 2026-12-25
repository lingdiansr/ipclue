use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use zbus::connection::Builder;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, ObjectServer, fdo, interface};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::parser;
use crate::provider::ProviderEngine;
use crate::types::ParsedLocation;

mod agent;
mod identity;

const MANAGER_PATH: &str = "/org/freedesktop/GeoClue2/Manager";
const BUS_NAME: &str = "org.freedesktop.GeoClue2";

struct ServiceInner {
    engine: Arc<ProviderEngine>,
    next_client: AtomicU32,
    next_location: AtomicU64,
    clients: Mutex<Vec<Arc<ClientInner>>>,
    agents: Mutex<HashMap<u32, AgentRegistration>>,
}

#[derive(Clone)]
struct AgentRegistration {
    id: String,
    unique_name: String,
}

struct ClientInner {
    id: u32,
    path: String,
    owner: String,
    owner_uid: u32,
    xdg_id: Option<String>,
    state: Mutex<ClientState>,
    publish_lock: tokio::sync::Mutex<()>,
    engine: Arc<ProviderEngine>,
    service: Arc<ServiceInner>,
    stop: tokio::sync::Notify,
}

struct ClientState {
    desktop_id: String,
    requested_accuracy_level: u32,
    time_threshold: u32,
    distance_threshold: u32,
    active: bool,
    authorizing: bool,
    deleted: bool,
    generation: u64,
    location_path: OwnedObjectPath,
    last_location: Option<ParsedLocation>,
    location_paths: Vec<(u64, OwnedObjectPath)>,
}

fn empty_path() -> OwnedObjectPath {
    OwnedObjectPath::try_from("/").expect("'/' is a valid object path")
}

fn uid_allowed(allowed: &[u32], uid: u32) -> bool {
    allowed.is_empty() || allowed.contains(&uid)
}

struct CallerIdentity {
    unique_name: String,
    uid: u32,
    pid: Option<u32>,
}

async fn resolve_caller(
    conn: &Connection,
    header: &zbus::message::Header<'_>,
) -> fdo::Result<CallerIdentity> {
    let sender: zbus::names::UniqueName<'_> = header
        .sender()
        .ok_or_else(|| fdo::Error::Failed("missing sender".into()))?
        .clone();
    let unique_name = sender.to_string();
    let dbus = zbus::fdo::DBusProxy::new(conn)
        .await
        .map_err(|e| fdo::Error::Failed(format!("open D-Bus proxy: {e}")))?;
    let bus_name = zbus::names::BusName::from(sender.clone());
    let uid = dbus
        .get_connection_unix_user(bus_name)
        .await
        .map_err(|e| fdo::Error::Failed(format!("resolve caller uid: {e}")))?;
    let pid = dbus
        .get_connection_unix_process_id(zbus::names::BusName::from(sender))
        .await
        .ok();
    Ok(CallerIdentity {
        unique_name,
        uid,
        pid,
    })
}

fn ensure_uid_allowed(service: &ServiceInner, uid: u32) -> fdo::Result<()> {
    let allowed_uids = &service.engine.config().service.allowed_uids;
    if uid_allowed(allowed_uids, uid) {
        Ok(())
    } else {
        Err(fdo::Error::AccessDenied(format!(
            "caller UID {uid} is not allowed to use ipclue"
        )))
    }
}

fn ensure_client_owner(client: &ClientInner, caller: &CallerIdentity) -> fdo::Result<()> {
    if caller.unique_name != client.owner {
        return Err(fdo::Error::AccessDenied(
            "client is owned by another D-Bus peer".into(),
        ));
    }
    Ok(())
}

fn effective_desktop_id(client: &ClientInner) -> String {
    client
        .xdg_id
        .clone()
        .unwrap_or_else(|| client.state.lock().unwrap().desktop_id.clone())
}

fn clear_authorizing_if_current(client: &ClientInner, token_generation: u64) {
    let mut state = client.state.lock().unwrap();
    if state.authorizing && state.generation == token_generation {
        state.authorizing = false;
    }
}

impl ClientInner {
    fn new(
        id: u32,
        path: String,
        owner: String,
        owner_uid: u32,
        xdg_id: Option<String>,
        engine: Arc<ProviderEngine>,
        service: Arc<ServiceInner>,
    ) -> Self {
        Self {
            id,
            path,
            owner,
            owner_uid,
            xdg_id,
            state: Mutex::new(ClientState {
                desktop_id: String::new(),
                requested_accuracy_level: 2,
                time_threshold: 0,
                distance_threshold: 0,
                active: false,
                authorizing: false,
                deleted: false,
                generation: 0,
                location_path: empty_path(),
                last_location: None,
                location_paths: Vec::new(),
            }),
            publish_lock: tokio::sync::Mutex::new(()),
            engine,
            service,
            stop: tokio::sync::Notify::new(),
        }
    }

    fn is_current(&self, generation: u64) -> bool {
        let state = self.state.lock().unwrap();
        state.active && state.generation == generation
    }

    fn time_threshold(&self) -> u32 {
        self.state.lock().unwrap().time_threshold
    }

    async fn shutdown(self: &Arc<Self>, conn: &Connection, deleted: bool) -> zbus::Result<bool> {
        let _publish_guard = self.publish_lock.lock().await;
        let paths = {
            let mut state = self.state.lock().unwrap();
            if state.deleted {
                return Ok(false);
            }
            state.deleted |= deleted;
            state.active = false;
            state.authorizing = false;
            state.generation += 1;
            state.location_path = empty_path();
            state.last_location = None;
            std::mem::take(&mut state.location_paths)
        };
        self.stop.notify_waiters();
        self.stop.notify_one();
        for (_, path) in paths {
            let _ = conn
                .object_server()
                .remove::<LocationIface, _>(path.as_str())
                .await;
        }
        let emitter = SignalEmitter::new(conn, self.path.as_str())?;
        let client_iface = ClientIface {
            inner: self.clone(),
        };
        client_iface.active_changed(&emitter).await?;
        client_iface.location_changed(&emitter).await?;
        emit_manager_in_use_changed(&self.service, conn).await;
        Ok(true)
    }
}

async fn create_client_object(
    service: &Arc<ServiceInner>,
    caller: CallerIdentity,
    object_server: &ObjectServer,
) -> fdo::Result<OwnedObjectPath> {
    let id = service.next_client.fetch_add(1, Ordering::SeqCst);
    let path = format!("/org/freedesktop/GeoClue2/Client/{id}");
    let xdg_id = caller.pid.and_then(identity::read_process_xdg_id);
    let inner = Arc::new(ClientInner::new(
        id,
        path.clone(),
        caller.unique_name,
        caller.uid,
        xdg_id,
        service.engine.clone(),
        service.clone(),
    ));
    object_server
        .at(
            path.as_str(),
            ClientIface {
                inner: inner.clone(),
            },
        )
        .await
        .map_err(|e| fdo::Error::Failed(format!("register client: {e}")))?;
    service.clients.lock().unwrap().push(inner);
    OwnedObjectPath::try_from(path.as_str()).map_err(|e| fdo::Error::Failed(e.to_string()))
}

#[derive(Clone)]
struct ManagerIface {
    service: Arc<ServiceInner>,
}

#[interface(name = "org.freedesktop.GeoClue2.Manager")]
impl ManagerIface {
    #[zbus(name = "GetClient")]
    async fn get_client(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &Connection,
        #[zbus(object_server)] object_server: &ObjectServer,
    ) -> fdo::Result<OwnedObjectPath> {
        let caller = resolve_caller(conn, &header).await?;
        {
            let clients = self.service.clients.lock().unwrap();
            if let Some(client) = clients
                .iter()
                .find(|client| client.owner == caller.unique_name)
            {
                return OwnedObjectPath::try_from(client.path.as_str())
                    .map_err(|e| fdo::Error::Failed(e.to_string()));
            }
        }
        create_client_object(&self.service, caller, object_server).await
    }

    #[zbus(name = "CreateClient")]
    async fn create_client(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &Connection,
        #[zbus(object_server)] object_server: &ObjectServer,
    ) -> fdo::Result<OwnedObjectPath> {
        let caller = resolve_caller(conn, &header).await?;
        create_client_object(&self.service, caller, object_server).await
    }

    #[zbus(name = "AddAgent")]
    async fn add_agent(
        &self,
        id: String,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<()> {
        let caller = resolve_caller(conn, &header).await?;
        ensure_uid_allowed(&self.service, caller.uid)?;
        let allowed_ids = &self.service.engine.config().agent.allowed_ids;
        if !allowed_ids.iter().any(|allowed| allowed == &id) {
            return Err(fdo::Error::AccessDenied(format!(
                "agent id {id:?} is not allowed"
            )));
        }
        if caller.pid.and_then(identity::read_process_xdg_id).is_some() {
            return Err(fdo::Error::AccessDenied(
                "flatpak applications cannot register as agents".into(),
            ));
        }
        agent::get_max_accuracy_level(conn, &caller.unique_name)
            .await
            .map_err(|err| fdo::Error::Failed(format!("agent {id:?} unavailable: {err}")))?;
        self.service.agents.lock().unwrap().insert(
            caller.uid,
            AgentRegistration {
                id,
                unique_name: caller.unique_name,
            },
        );
        Ok(())
    }

    #[zbus(name = "DeleteClient")]
    async fn delete_client(
        &self,
        path: OwnedObjectPath,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<()> {
        let caller = resolve_caller(conn, &header).await?;
        ensure_uid_allowed(&self.service, caller.uid)?;
        let client = {
            let clients = self.service.clients.lock().unwrap();
            clients
                .iter()
                .find(|client| client.path == path.as_str())
                .cloned()
                .ok_or_else(|| fdo::Error::InvalidArgs("unknown client".into()))?
        };
        ensure_client_owner(&client, &caller)?;
        client
            .shutdown(conn, true)
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?;
        conn.object_server()
            .remove::<ClientIface, _>(path.as_str())
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?;
        {
            let mut clients = self.service.clients.lock().unwrap();
            if let Some(index) = clients
                .iter()
                .position(|client| client.path == path.as_str())
            {
                clients.remove(index);
            }
        }
        emit_manager_in_use_changed(&self.service, conn).await;
        Ok(())
    }

    #[zbus(property, name = "AvailableAccuracyLevel")]
    fn available_accuracy_level(&self) -> u32 {
        2
    }

    #[zbus(property, name = "InUse")]
    fn in_use(&self) -> bool {
        self.service
            .clients
            .lock()
            .unwrap()
            .iter()
            .any(|client| client.state.lock().unwrap().active)
    }
}

#[derive(Clone)]
struct ClientIface {
    inner: Arc<ClientInner>,
}

#[interface(name = "org.freedesktop.GeoClue2.Client")]
impl ClientIface {
    #[zbus(property, name = "DesktopId")]
    fn desktop_id(&self) -> String {
        self.inner.state.lock().unwrap().desktop_id.clone()
    }

    #[zbus(property, name = "DesktopId")]
    fn set_desktop_id(&self, value: String) -> fdo::Result<()> {
        self.inner.state.lock().unwrap().desktop_id = value;
        Ok(())
    }

    #[zbus(property, name = "RequestedAccuracyLevel")]
    fn requested_accuracy_level(&self) -> u32 {
        self.inner.state.lock().unwrap().requested_accuracy_level
    }

    #[zbus(property, name = "RequestedAccuracyLevel")]
    fn set_requested_accuracy_level(&self, value: u32) -> fdo::Result<()> {
        self.inner.state.lock().unwrap().requested_accuracy_level = value;
        Ok(())
    }

    #[zbus(property, name = "TimeThreshold")]
    fn time_threshold(&self) -> u32 {
        self.inner.state.lock().unwrap().time_threshold
    }

    #[zbus(property, name = "TimeThreshold")]
    fn set_time_threshold(&self, value: u32) -> fdo::Result<()> {
        self.inner.state.lock().unwrap().time_threshold = value;
        Ok(())
    }

    #[zbus(property, name = "DistanceThreshold")]
    fn distance_threshold(&self) -> u32 {
        self.inner.state.lock().unwrap().distance_threshold
    }

    #[zbus(property, name = "DistanceThreshold")]
    fn set_distance_threshold(&self, value: u32) -> fdo::Result<()> {
        self.inner.state.lock().unwrap().distance_threshold = value;
        Ok(())
    }

    #[zbus(property, name = "Active")]
    fn active(&self) -> bool {
        self.inner.state.lock().unwrap().active
    }

    #[zbus(property, name = "Location")]
    fn location(&self) -> OwnedObjectPath {
        self.inner.state.lock().unwrap().location_path.clone()
    }

    #[zbus(name = "Start")]
    async fn start(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<()> {
        let caller = resolve_caller(conn, &header).await?;
        ensure_uid_allowed(&self.inner.service, caller.uid)?;
        ensure_client_owner(&self.inner, &caller)?;
        let desktop_id = effective_desktop_id(&self.inner);
        if desktop_id.is_empty() {
            return Err(fdo::Error::AccessDenied(
                "'DesktopId' property must be set".into(),
            ));
        }
        let config = self.inner.engine.config();
        let registration;
        let requested_accuracy_level;
        let token_generation;
        let trusted;
        {
            let mut state = self.inner.state.lock().unwrap();
            if state.deleted {
                return Err(fdo::Error::AccessDenied("client has been deleted".into()));
            }
            if state.active {
                return Ok(());
            }
            if state.authorizing {
                return Err(fdo::Error::AccessDenied(
                    "an authorization request is already pending".into(),
                ));
            }
            state.authorizing = true;
            token_generation = state.generation;
            requested_accuracy_level = state.requested_accuracy_level;
            registration = self
                .inner
                .service
                .agents
                .lock()
                .unwrap()
                .get(&caller.uid)
                .cloned();
            trusted = config.service.allow_all_desktop_ids
                || config
                    .service
                    .allowed_desktop_ids
                    .iter()
                    .any(|allowed| allowed == &desktop_id);
        }

        if let Some(reg) = registration {
            let max_raw = match agent::get_max_accuracy_level(conn, &reg.unique_name).await {
                Ok(level) => level,
                Err(err) => {
                    clear_authorizing_if_current(&self.inner, token_generation);
                    return Err(fdo::Error::Failed(format!(
                        "query agent MaxAccuracyLevel: {err}"
                    )));
                }
            };
            let max = max_raw.min(5);
            if max == 0 {
                clear_authorizing_if_current(&self.inner, token_generation);
                return Err(fdo::Error::AccessDenied(format!(
                    "geolocation disabled by agent for UID {}",
                    self.inner.owner_uid
                )));
            }
            let cap = max.clamp(1, 2);
            let requested = requested_accuracy_level.clamp(1, cap);
            if !trusted {
                let timeout = Duration::from_secs(config.agent.authorize_timeout_secs);
                let (authorized, allowed_raw) = match agent::authorize_app(
                    conn,
                    &reg.unique_name,
                    &desktop_id,
                    requested,
                    timeout,
                )
                .await
                {
                    Ok(result) => result,
                    Err(agent::AgentCallError::Timeout) => {
                        clear_authorizing_if_current(&self.inner, token_generation);
                        return Err(fdo::Error::Failed("agent authorization timed out".into()));
                    }
                    Err(agent::AgentCallError::Dbus(err)) => {
                        clear_authorizing_if_current(&self.inner, token_generation);
                        return Err(fdo::Error::Failed(format!(
                            "agent authorization failed: {err}"
                        )));
                    }
                };
                if !authorized {
                    clear_authorizing_if_current(&self.inner, token_generation);
                    return Err(fdo::Error::AccessDenied(format!(
                        "agent rejected desktop_id {desktop_id:?} for UID {}",
                        self.inner.owner_uid
                    )));
                }
                let allowed = allowed_raw.min(max).min(2);
                if allowed == 0 {
                    clear_authorizing_if_current(&self.inner, token_generation);
                    return Err(fdo::Error::AccessDenied(format!(
                        "agent rejected desktop_id {desktop_id:?} for UID {} (allowed accuracy level 0)",
                        self.inner.owner_uid
                    )));
                }
            }
        } else if !trusted {
            clear_authorizing_if_current(&self.inner, token_generation);
            return Err(fdo::Error::AccessDenied(format!(
                "desktop_id {desktop_id:?} is not allowed to use ipclue"
            )));
        }

        let generation = {
            let _publish_guard = self.inner.publish_lock.lock().await;
            let generation = {
                let mut state = self.inner.state.lock().unwrap();
                if state.deleted || !state.authorizing || state.generation != token_generation {
                    if state.authorizing && state.generation == token_generation {
                        state.authorizing = false;
                    }
                    return Err(fdo::Error::AccessDenied(
                        "authorization cancelled by Stop or DeleteClient".into(),
                    ));
                }
                state.authorizing = false;
                state.active = true;
                state.generation += 1;
                state.generation
            };
            // Cancel any previous task for this client and wake Stop waiters.
            self.inner.stop.notify_waiters();
            let emitter = SignalEmitter::new(conn, self.inner.path.as_str())
                .map_err(|e| fdo::Error::Failed(format!("create client signal emitter: {e}")))?;
            self.active_changed(&emitter)
                .await
                .map_err(|e| fdo::Error::Failed(format!("emit Active change: {e}")))?;
            emit_manager_in_use_changed(&self.inner.service, conn).await;
            generation
        };
        let inner = self.inner.clone();
        let engine = self.inner.engine.clone();
        let conn = conn.clone();
        let path = self.inner.path.clone();
        tokio::spawn(async move {
            client_loop(inner.clone(), engine, conn.clone(), path, generation).await;
        });
        Ok(())
    }

    #[zbus(name = "Stop")]
    async fn stop(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<()> {
        let caller = resolve_caller(conn, &header).await?;
        ensure_uid_allowed(&self.inner.service, caller.uid)?;
        ensure_client_owner(&self.inner, &caller)?;
        self.inner
            .shutdown(conn, false)
            .await
            .map(|_| ())
            .map_err(|e| fdo::Error::Failed(e.to_string()))
    }

    #[zbus(signal)]
    async fn location_updated(
        emitter: &SignalEmitter<'_>,
        old_location: OwnedObjectPath,
        new_location: OwnedObjectPath,
    ) -> zbus::Result<()>;
}

struct LocationIface {
    latitude: f64,
    longitude: f64,
    accuracy: f64,
    timestamp: u64,
    description: String,
}

impl From<&ParsedLocation> for LocationIface {
    fn from(location: &ParsedLocation) -> Self {
        Self {
            latitude: location.latitude,
            longitude: location.longitude,
            accuracy: location.accuracy,
            timestamp: location.timestamp,
            description: location.description.clone(),
        }
    }
}

#[interface(name = "org.freedesktop.GeoClue2.Location")]
impl LocationIface {
    #[zbus(property, name = "Latitude")]
    fn latitude(&self) -> f64 {
        self.latitude
    }

    #[zbus(property, name = "Longitude")]
    fn longitude(&self) -> f64 {
        self.longitude
    }

    #[zbus(property, name = "Accuracy")]
    fn accuracy(&self) -> f64 {
        self.accuracy
    }

    #[zbus(property, name = "Timestamp")]
    fn timestamp(&self) -> u64 {
        self.timestamp
    }

    #[zbus(property, name = "Description")]
    fn description(&self) -> String {
        self.description.clone()
    }

    #[zbus(property, name = "Altitude")]
    fn altitude(&self) -> f64 {
        0.0
    }

    #[zbus(property, name = "Speed")]
    fn speed(&self) -> f64 {
        0.0
    }

    #[zbus(property, name = "Heading")]
    fn heading(&self) -> f64 {
        0.0
    }
}

async fn emit_manager_in_use_changed(service: &Arc<ServiceInner>, conn: &Connection) {
    let manager = ManagerIface {
        service: service.clone(),
    };
    if let Ok(emitter) = SignalEmitter::new(conn, MANAGER_PATH) {
        let _ = manager.in_use_changed(&emitter).await;
    }
}

async fn client_loop(
    inner: Arc<ClientInner>,
    engine: Arc<ProviderEngine>,
    conn: Connection,
    path: String,
    generation: u64,
) {
    loop {
        if !inner.is_current(generation) {
            break;
        }
        let interval = match engine.fetch().await {
            Ok(outcome) => {
                if !inner.is_current(generation) {
                    break;
                }
                let fresh = outcome.fresh;
                if let Err(err) =
                    publish_location(&inner, &conn, &path, generation, outcome.location, fresh)
                        .await
                {
                    eprintln!("ipclue: client {} publish location failed: {err}", inner.id);
                }
                if fresh {
                    engine.refresh_interval(inner.time_threshold())
                } else {
                    engine.retry_interval()
                }
            }
            Err(err) => {
                eprintln!(
                    "ipclue: client {} location refresh failed: {}",
                    inner.id,
                    crate::provider::sanitize_error(&err)
                );
                engine.retry_interval()
            }
        };
        if !inner.is_current(generation) {
            break;
        }
        let sleep = tokio::time::sleep(interval);
        tokio::pin!(sleep);
        tokio::select! {
            _ = &mut sleep => {}
            _ = inner.stop.notified() => {}
        }
    }
}

async fn publish_location(
    inner: &Arc<ClientInner>,
    conn: &Connection,
    client_path: &str,
    generation: u64,
    location: ParsedLocation,
    fresh: bool,
) -> zbus::Result<()> {
    let _publish_guard = inner.publish_lock.lock().await;
    let (distance_threshold, previous) = {
        let state = inner.state.lock().unwrap();
        if !state.active || state.generation != generation {
            return Ok(());
        }
        if !fresh && state.location_path.as_str() != "/" {
            return Ok(());
        }
        (state.distance_threshold, state.last_location.clone())
    };
    if let Some(previous) = &previous
        && distance_threshold > 0
        && previous.distance_m(&location) < distance_threshold as f64
    {
        return Ok(());
    }

    let sequence = inner.service.next_location.fetch_add(1, Ordering::SeqCst);
    let location_path_text = format!("{client_path}/Location/{sequence}");
    conn.object_server()
        .at(location_path_text.as_str(), LocationIface::from(&location))
        .await?;
    let new_path = match OwnedObjectPath::try_from(location_path_text.as_str()) {
        Ok(path) => path,
        Err(e) => {
            let _ = conn
                .object_server()
                .remove::<LocationIface, _>(location_path_text.as_str())
                .await;
            return Err(zbus::Error::Failure(format!("invalid location path: {e}")));
        }
    };
    let old_path = {
        let mut state = inner.state.lock().unwrap();
        if !state.active || state.generation != generation {
            None
        } else {
            let old = state.location_path.clone();
            state.location_path = new_path.clone();
            state.last_location = Some(location);
            state.location_paths.push((generation, new_path.clone()));
            Some(old)
        }
    };
    let Some(old_path) = old_path else {
        let _ = conn
            .object_server()
            .remove::<LocationIface, _>(location_path_text.as_str())
            .await;
        return Ok(());
    };
    let emitter = SignalEmitter::new(conn, client_path)?;
    let client_iface = ClientIface {
        inner: inner.clone(),
    };
    client_iface.location_changed(&emitter).await?;
    ClientIface::location_updated(&emitter, old_path, new_path).await?;
    Ok(())
}

async fn cleanup_vanished_peer(service: &Arc<ServiceInner>, conn: &Connection, unique_name: &str) {
    let owned: Vec<Arc<ClientInner>> = {
        let clients = service.clients.lock().unwrap();
        clients
            .iter()
            .filter(|client| client.owner == unique_name)
            .cloned()
            .collect()
    };
    for client in owned {
        let _ = client.shutdown(conn, true).await;
        let _ = conn
            .object_server()
            .remove::<ClientIface, _>(client.path.as_str())
            .await;
        let mut clients = service.clients.lock().unwrap();
        if let Some(index) = clients.iter().position(|c| c.path == client.path) {
            clients.remove(index);
        }
    }
    {
        let mut agents = service.agents.lock().unwrap();
        let removed_ids: Vec<String> = agents
            .iter()
            .filter(|(_, reg)| reg.unique_name == unique_name)
            .map(|(_, reg)| reg.id.clone())
            .collect();
        if !removed_ids.is_empty() {
            agents.retain(|_, reg| reg.unique_name != unique_name);
            eprintln!(
                "ipclue: unregistered agent(s) {removed_ids:?} for vanished peer {unique_name}"
            );
        }
    }
    emit_manager_in_use_changed(service, conn).await;
}

async fn watch_peer_vanished(conn: Connection, service: Arc<ServiceInner>) {
    let dbus = match zbus::fdo::DBusProxy::new(&conn).await {
        Ok(proxy) => proxy,
        Err(err) => {
            eprintln!("ipclue: peer watcher failed to open D-Bus proxy: {err}");
            return;
        }
    };
    let mut stream = match dbus.receive_name_owner_changed().await {
        Ok(stream) => stream,
        Err(err) => {
            eprintln!("ipclue: peer watcher failed to subscribe NameOwnerChanged: {err}");
            return;
        }
    };
    while let Some(message) = stream.next().await {
        let Ok(args) = message.args() else {
            continue;
        };
        let Some(old_owner) = args.old_owner().as_ref() else {
            continue;
        };
        if args.new_owner().as_ref().is_some() {
            continue;
        }
        let name = args.name().to_string();
        let old_owner = old_owner.to_string();
        if name != old_owner {
            continue;
        }
        cleanup_vanished_peer(&service, &conn, &old_owner).await;
    }
    eprintln!("ipclue: peer watcher stopped: NameOwnerChanged stream ended");
}

pub async fn run_service(config: Config, use_session_bus: bool) -> Result<()> {
    parser::validate_runtime(&config).await?;
    let engine = Arc::new(ProviderEngine::new(config));
    let service = Arc::new(ServiceInner {
        engine,
        next_client: AtomicU32::new(0),
        next_location: AtomicU64::new(0),
        clients: Mutex::new(Vec::new()),
        agents: Mutex::new(HashMap::new()),
    });

    let builder = if use_session_bus {
        Builder::session().map_err(|e| Error::Io(format!("connect session bus: {e}")))?
    } else {
        Builder::system().map_err(|e| Error::Io(format!("connect system bus: {e}")))?
    };
    let connection = builder
        .name(BUS_NAME)
        .map_err(|e| Error::Io(format!("claim {BUS_NAME}: {e}")))?
        .serve_at(
            MANAGER_PATH,
            ManagerIface {
                service: service.clone(),
            },
        )
        .map_err(|e| Error::Io(format!("serve manager: {e}")))?
        .build()
        .await
        .map_err(|e| Error::Io(format!("start D-Bus service: {e}")))?;
    tokio::spawn(watch_peer_vanished(connection.clone(), service.clone()));

    wait_for_shutdown().await
}

async fn wait_for_shutdown() -> Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| Error::Io(format!("install SIGTERM handler: {e}")))?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
    Ok(())
}
