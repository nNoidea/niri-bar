use std::collections::{HashMap, HashSet};
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, Semaphore};
use tokio::task::JoinHandle;
use zbus::fdo::DBusProxy;
use zbus::object_server::SignalEmitter;
use zbus::{interface, Connection};

use crate::dbus::DbusSubscriptions;
use crate::runtime::StopSignal;

use super::item_client::{handle_activate_request, process_and_track_item};
use super::protocol::parse_item_address;
use super::types::{ActivateRequest, TrayEvent, TrayItem, TrayItemMap, TrayItemSnapshot, TrayMenu};

type RegTx = mpsc::Sender<(String, String, String)>;
type RegRx = mpsc::Receiver<(String, String, String)>;

pub struct TrayService {
    subscribers: Arc<Mutex<Vec<async_channel::Sender<TrayEvent>>>>,
    act_tx: mpsc::Sender<ActivateRequest>,
    items: Arc<Mutex<TrayItemMap>>,
    stop: StopSignal,
}

#[derive(Clone)]
struct SessionState {
    items: Arc<Mutex<TrayItemMap>>,
    subs: Arc<Mutex<Vec<async_channel::Sender<TrayEvent>>>>,
    registered_items: Arc<Mutex<HashSet<String>>>,
    item_tasks: Arc<Mutex<HashMap<String, JoinHandle<()>>>>,
    probe_sem: Arc<Semaphore>,
    stop: StopSignal,
}

impl SessionState {
    fn disconnected_keys(&self, name: &str, old_owner: &str) -> Vec<String> {
        let mut keys = std::collections::BTreeSet::new();
        {
            let items = crate::util::lock(&self.items);
            for (k, (item, _)) in items.iter() {
                if belongs_to_disconnected_owner(&item.bus_name, k, name, old_owner) {
                    keys.insert(k.clone());
                }
            }
        }
        {
            let registered_items = crate::util::lock(&self.registered_items);
            for k in registered_items.iter() {
                if belongs_to_disconnected_owner("", k, name, old_owner) {
                    keys.insert(k.clone());
                }
            }
        }
        {
            let item_tasks = crate::util::lock(&self.item_tasks);
            for k in item_tasks.keys() {
                if belongs_to_disconnected_owner("", k, name, old_owner) {
                    keys.insert(k.clone());
                }
            }
        }
        keys.into_iter().collect()
    }

    fn remove_item(&self, key: &str) {
        crate::util::lock(&self.items).remove(key);
        crate::util::lock(&self.registered_items).remove(key);
        if let Some(handle) = crate::util::lock(&self.item_tasks).remove(key) {
            handle.abort();
        }
        TrayService::broadcast(&self.subs, TrayEvent::Remove(key.to_string()));
    }

    fn abort_item_tasks(&self) {
        let mut tasks = crate::util::lock(&self.item_tasks);
        for (_, h) in tasks.drain() {
            h.abort();
        }
    }
}

fn compute_tray_backoff(prev_secs: u64, session_elapsed: Duration) -> (u64, u64) {
    let sleep_secs = if session_elapsed >= Duration::from_secs(10) {
        1
    } else {
        prev_secs
    };
    let next_secs = (sleep_secs * 2).min(30);
    (sleep_secs, next_secs)
}

impl Drop for TrayService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl TrayService {
    /// Single shared instance: spawns its supervisor task on the shared process-wide Tokio runtime.
    pub fn new() -> Self {
        let (act_tx, mut act_rx) = mpsc::channel::<ActivateRequest>(128);
        let items = Arc::new(Mutex::new(HashMap::new()));
        let subscribers: Arc<Mutex<Vec<async_channel::Sender<TrayEvent>>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = StopSignal::new();

        let state = SessionState {
            items: Arc::clone(&items),
            subs: Arc::clone(&subscribers),
            registered_items: Arc::new(Mutex::new(HashSet::new())),
            item_tasks: Arc::new(Mutex::new(HashMap::new())),
            probe_sem: Arc::new(Semaphore::new(8)),
            stop: stop.clone(),
        };

        crate::runtime::spawn(async move {
            let mut backoff_secs: u64 = 1;
            while !state.stop.is_stopped() {
                let session_started = std::time::Instant::now();
                let session_result = run_tray_session(&state, &mut act_rx).await;
                state.abort_item_tasks();
                let Some(reason) = session_result else {
                    break;
                };
                let (sleep_secs, next_secs) = compute_tray_backoff(backoff_secs, session_started.elapsed());
                backoff_secs = next_secs;
                log_warn!("tray", "Tray session lost ({reason}); reconnecting in {sleep_secs}s");
                let sleep = tokio::time::sleep(Duration::from_secs(sleep_secs));
                tokio::pin!(sleep);
                loop {
                    tokio::select! {
                        biased;
                        () = state.stop.wait() => return,
                        () = &mut sleep => break,
                        maybe_req = act_rx.recv() => {
                            if maybe_req.is_none() {
                                return;
                            }
                            log_debug!("tray", "Activation dropped: no live session bus");
                        }
                    }
                }
            }
        });

        Self {
            subscribers,
            act_tx,
            items,
            stop,
        }
    }

    pub fn shutdown(&self) {
        self.stop.stop();
        crate::util::lock(&self.subscribers).clear();
    }

    pub(super) fn broadcast(subscribers: &Arc<Mutex<Vec<async_channel::Sender<TrayEvent>>>>, ev: TrayEvent) {
        let mut subs = crate::util::lock(subscribers);
        subs.retain(|tx| tx.try_send(ev.clone()).is_ok());
    }

    pub fn subscribe(&self) -> (async_channel::Receiver<TrayEvent>, Vec<TrayItemSnapshot>) {
        let (tx, rx) = async_channel::unbounded();
        // Subscribe before taking the snapshot. Writers store an item and then broadcast it, so
        // the other order loses an item added in between. An item seen twice is replaced.
        crate::util::lock(&self.subscribers).push(tx);
        let current_items = crate::util::lock(&self.items)
            .iter()
            .map(|(k, (item, menu))| (k.clone(), item.clone(), menu.clone()))
            .collect();
        (rx, current_items)
    }

    pub fn send_activate(&self, req: ActivateRequest) {
        if let Err(e) = self.act_tx.try_send(req) {
            log_warn!("tray", "Dropped tray activation (channel full/closed): {e}");
        }
    }

    pub fn get_item(&self, key: &str) -> Option<TrayItem> {
        crate::util::lock(&self.items).get(key).map(|(item, _)| item.clone())
    }

    pub fn get_item_and_menu(&self, key: &str) -> (Option<TrayItem>, Option<TrayMenu>) {
        let guard = crate::util::lock(&self.items);
        if let Some((item, menu)) = guard.get(key) {
            (Some(item.clone()), menu.clone())
        } else {
            (None, None)
        }
    }

    #[cfg(test)]
    pub fn new_for_test() -> Self {
        let (act_tx, _act_rx) = mpsc::channel::<ActivateRequest>(16);
        Self {
            subscribers: Arc::new(Mutex::new(Vec::new())),
            act_tx,
            items: Arc::new(Mutex::new(HashMap::new())),
            stop: StopSignal::new(),
        }
    }

    #[cfg(test)]
    pub fn is_stopped(&self) -> bool {
        self.stop.is_stopped()
    }

    #[cfg(test)]
    pub fn insert_test_item(&self, key: String, item: TrayItem) {
        crate::util::lock(&self.items).insert(key, (item, None));
    }

    #[cfg(test)]
    pub fn subscriber_count(&self) -> usize {
        crate::util::lock(&self.subscribers)
            .iter()
            .filter(|tx| !tx.is_closed())
            .count()
    }
}

/// Record `{bus}{path}` as registered and hand it to the session loop. Returns `false` if it was
/// already known or the session is gone.
///
/// Waits for room in the queue: a dropped registration would hide the app's icon until the app
/// restarts, because the key stays in `registered` and apps register only once.
async fn queue_registration(registered: &Mutex<HashSet<String>>, reg_tx: &RegTx, bus: &str, path: &str) -> bool {
    let key = format!("{bus}{path}");
    if !crate::util::lock(registered).insert(key.clone()) {
        return false;
    }
    if let Err(e) = reg_tx.send((bus.to_string(), path.to_string(), key.clone())).await {
        log_warn!("tray", "Dropped registration for {key}: {e}");
        crate::util::lock(registered).remove(&key);
        return false;
    }
    true
}

/// Unique bus name that owns `name`, or `name` itself when it cannot be resolved.
async fn unique_owner(dbus_proxy: Option<&DBusProxy<'_>>, name: &str) -> String {
    if !name.starts_with(':') {
        if let (Some(proxy), Ok(bus)) = (dbus_proxy, zbus::names::BusName::try_from(name)) {
            if let Ok(Ok(owner)) = tokio::time::timeout(Duration::from_millis(100), proxy.get_name_owner(bus)).await {
                return owner.to_string();
            }
        }
    }
    name.to_string()
}

/// Tracks background tasks following external `StatusNotifierWatcher` instances.
/// Aborts a follower as soon as `niri-bar` takes over that watcher name, and aborts
/// all remaining followers when the tray session ends.
#[derive(Default)]
struct WatcherFollowers {
    handles: HashMap<&'static str, tokio::task::JoinHandle<()>>,
}

impl WatcherFollowers {
    fn insert(&mut self, watcher: &'static str, handle: tokio::task::JoinHandle<()>) {
        if let Some(old) = self.handles.insert(watcher, handle) {
            old.abort();
        }
    }

    fn abort_for(&mut self, watcher: &str) -> bool {
        if let Some(handle) = self.handles.remove(watcher) {
            handle.abort();
            return true;
        }
        false
    }
}

impl Drop for WatcherFollowers {
    fn drop(&mut self) {
        for (_, handle) in self.handles.drain() {
            handle.abort();
        }
    }
}

/// Mirror the items of another tray host's watcher while it owns `watcher`.
///
/// Apps register with that watcher only, so without this their icons would be missing until it
/// exits and our queued name request takes over.
async fn follow_other_watcher(
    conn: &Connection,
    dbus_proxy: Option<&DBusProxy<'_>>,
    watcher: &'static str,
    host_name: &str,
    registered: &Mutex<HashSet<String>>,
    reg_tx: &RegTx,
) {
    use futures_util::StreamExt;
    if let Some(me) = conn.unique_name() {
        if unique_owner(dbus_proxy, watcher).await == me.as_str() {
            return;
        }
    }
    let limit = Duration::from_secs(2);
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(watcher)
        .member("StatusNotifierItemRegistered")
        .path("/StatusNotifierWatcher")
        .build();
    let Ok(rule) = rule else { return };
    // Listen before reading the list, so an app registering in between is not missed.
    let mut signals = match crate::dbus::match_stream(rule, conn, limit).await {
        Ok(s) => s,
        Err(e) => {
            log_warn!("tray", "Could not listen to the existing watcher {watcher}: {e}");
            return;
        }
    };

    let path = "/StatusNotifierWatcher";
    let host_args = (host_name,);
    let host_call = conn.call_method(
        Some(watcher),
        path,
        Some(watcher),
        "RegisterStatusNotifierHost",
        &host_args,
    );
    if !matches!(tokio::time::timeout(limit, host_call).await, Ok(Ok(_))) {
        log_debug!("tray", "Existing watcher {watcher} did not accept our host");
    }

    let list_args = (watcher, "RegisteredStatusNotifierItems");
    let list_call = conn.call_method(
        Some(watcher),
        path,
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &list_args,
    );
    let mut services: Vec<String> = match tokio::time::timeout(limit, list_call).await {
        Ok(Ok(reply)) => reply
            .body()
            .deserialize::<zbus::OwnedVariant>()
            .ok()
            .and_then(|v| Vec::<String>::try_from(v).ok())
            .unwrap_or_default(),
        _ => Vec::new(),
    };

    loop {
        for service in services.drain(..) {
            let (bus, item_path, _) = parse_item_address(&service, None);
            if bus.is_empty() {
                continue;
            }
            let bus = unique_owner(dbus_proxy, &bus).await;
            queue_registration(registered, reg_tx, &bus, &item_path).await;
        }
        match signals.next().await {
            Some(Ok(msg)) => services.extend(msg.body().deserialize::<String>().ok()),
            Some(Err(_)) => {}
            None => return,
        }
    }
}

/// DBus Watcher Object exporting `org.kde.StatusNotifierWatcher`
struct StatusNotifierWatcher {
    registered_items: Arc<Mutex<HashSet<String>>>,
    item_registered_tx: RegTx,
}

#[interface(name = "org.kde.StatusNotifierWatcher")]
impl StatusNotifierWatcher {
    async fn register_status_notifier_item(
        &mut self,
        service: &str,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let sender = hdr.sender().map(|s| s.as_str()).unwrap_or("");
        let (bus, path, _) = parse_item_address(service, Some(sender));
        let effective_bus = if !sender.is_empty() { sender } else { &bus };
        let key = format!("{effective_bus}{path}");

        log_info!(
            "tray",
            "Watcher: RegisterStatusNotifierItem requested: {} (resolved key: {})",
            service,
            key
        );

        if !queue_registration(&self.registered_items, &self.item_registered_tx, effective_bus, &path).await {
            return Ok(());
        }
        // Signal emissions have no listeners when nobody watches — silent by convention.
        let _ = Self::status_notifier_item_registered(&emitter, &key).await;
        let _ = self.registered_status_notifier_items_changed(&emitter).await;
        Ok(())
    }

    async fn register_status_notifier_host(
        &mut self,
        service: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        log_info!("tray", "Watcher: RegisterStatusNotifierHost requested: {}", service);
        let _ = Self::status_notifier_host_registered(&emitter).await;
        let _ = self.is_status_notifier_host_registered_changed(&emitter).await;
        Ok(())
    }

    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        crate::util::lock(&self.registered_items).iter().cloned().collect()
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }

    #[zbus(signal)]
    async fn status_notifier_item_registered(emitter: &SignalEmitter<'_>, service: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_registered(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// One live session-bus connection: watcher, probes, NameOwnerChanged.
/// Returns `None` on clean shutdown or `Some(reason)` when the session was lost.
async fn run_tray_session(state: &SessionState, act_rx: &mut mpsc::Receiver<ActivateRequest>) -> Option<String> {
    if state.stop.is_stopped() {
        return None;
    }

    let conn = match zbus::connection::Builder::session().build().await {
        Ok(c) => c,
        Err(e) => {
            log_warn!("tray", "Failed to connect to DBus session: {}", e);
            return Some(format!("connect failed: {e}"));
        }
    };

    crate::util::lock(&state.registered_items).clear();
    let (reg_item_tx, mut reg_item_rx): (RegTx, RegRx) = mpsc::channel(128);

    let watcher = StatusNotifierWatcher {
        registered_items: Arc::clone(&state.registered_items),
        item_registered_tx: reg_item_tx.clone(),
    };

    if let Err(e) = conn.object_server().at("/StatusNotifierWatcher", watcher).await {
        log_warn!("tray", "Failed to register /StatusNotifierWatcher object: {}", e);
    }

    // Use empty flags so we neither steal an existing watcher nor allow
    // replacement, and instead queue politely to take over if it exits.
    let mut other_watchers = Vec::new();
    for name in ["org.kde.StatusNotifierWatcher", "org.freedesktop.StatusNotifierWatcher"] {
        match conn
            .request_name_with_flags(name, zbus::fdo::RequestNameFlags::empty())
            .await
        {
            Ok(zbus::fdo::RequestNameReply::InQueue) => {
                log_info!("tray", "Queued behind existing watcher for {name}");
                other_watchers.push(name);
            }
            Ok(_) => {}
            Err(e) => {
                log_warn!("tray", "Could not request {name}: {e}");
            }
        }
    }

    let host_name = format!("org.freedesktop.StatusNotifierHost-{}-1", std::process::id());
    if let Err(e) = conn.request_name(host_name.as_str()).await {
        log_warn!("tray", "Could not register host {host_name}: {e}");
    }

    let dbus_proxy = match DBusProxy::new(&conn).await {
        Ok(p) => Arc::new(p),
        Err(e) => {
            log_warn!("tray", "Failed to create DBusProxy: {}", e);
            return Some(format!("DBusProxy failed: {e}"));
        }
    };

    let mut name_owner_changed_stream = match dbus_proxy.receive_name_owner_changed().await {
        Ok(s) => s,
        Err(e) => {
            log_warn!("tray", "Failed to receive name owner changed signals: {}", e);
            return Some(format!("NameOwnerChanged subscribe failed: {e}"));
        }
    };

    let my_unique_name = conn.unique_name().map(|n| n.as_str().to_string());
    let mut session_tasks = DbusSubscriptions::new(Vec::new());
    let mut watcher_followers = WatcherFollowers::default();

    for watcher in other_watchers {
        let conn_w = conn.clone();
        let proxy_w = Arc::clone(&dbus_proxy);
        let host_w = host_name.clone();
        let registered_w = Arc::clone(&state.registered_items);
        let reg_tx_w = reg_item_tx.clone();
        watcher_followers.insert(
            watcher,
            tokio::spawn(async move {
                follow_other_watcher(
                    &conn_w,
                    Some(proxy_w.as_ref()),
                    watcher,
                    &host_w,
                    &registered_w,
                    &reg_tx_w,
                )
                .await;
            }),
        );
    }

    // Proactive discovery: Probe all already-running applications on DBus concurrently
    {
        let conn_p = conn.clone();
        let proxy_p = Arc::clone(&dbus_proxy);
        let reg_tx_p = reg_item_tx.clone();
        let state_p = state.clone();
        session_tasks.push(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            probe_and_register_all(&conn_p, &proxy_p, &reg_tx_p, &state_p).await;
        }));
    }

    // Reconcile after discovery settles: drop entries whose bus has no owner
    // (apps that died during an outage leave no NameOwnerChanged behind).
    {
        let proxy_r = Arc::clone(&dbus_proxy);
        let state_r = state.clone();
        session_tasks.push(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            reconcile_item_owners(&proxy_r, &state_r).await;
        }));
    }

    use futures_util::StreamExt;
    loop {
        tokio::select! {
            biased;
            () = state.stop.wait() => {
                return None;
            }
            Some((bus_name, object_path, key)) = reg_item_rx.recv() => {
                if bus_name.is_empty() || object_path.is_empty() {
                    continue;
                }
                if !crate::util::lock(&state.registered_items).contains(&key) {
                    continue;
                }
                if let Some(old) = crate::util::lock(&state.item_tasks).remove(&key) {
                    old.abort();
                }
                let conn_c = conn.clone();
                let items_c = Arc::clone(&state.items);
                let subs_c = Arc::clone(&state.subs);
                let reg_items_c = Arc::clone(&state.registered_items);
                let k_task = key.clone();
                let handle = tokio::spawn(async move {
                    process_and_track_item(conn_c, bus_name, object_path, k_task, items_c, subs_c, reg_items_c).await;
                });
                crate::util::lock(&state.item_tasks).insert(key, handle);
            }
            maybe_req = act_rx.recv() => {
                let req = maybe_req?;
                let conn_c = conn.clone();
                tokio::spawn(async move {
                    handle_activate_request(&conn_c, req).await;
                });
            }
            signal_opt = name_owner_changed_stream.next() => {
                let Some(signal) = signal_opt else {
                    break;
                };
                let Ok(args) = signal.args() else {
                    continue;
                };
                let name = args.name.as_str();
                let old_owner = args.old_owner.as_deref().unwrap_or("");
                let new_owner = args.new_owner.as_deref().unwrap_or("");

                if !new_owner.is_empty()
                    && my_unique_name.as_deref() == Some(new_owner)
                    && watcher_followers.abort_for(name)
                {
                    log_info!("tray", "Acquired {name}; stopped following previous watcher");
                }

                if !old_owner.is_empty() && new_owner.is_empty() {
                    for k in state.disconnected_keys(name, old_owner) {
                        log_info!("tray", "Process terminated, removing tray item: {}", k);
                        state.remove_item(&k);
                    }
                } else if old_owner.is_empty() && !new_owner.is_empty() && is_live_probe_candidate(name) {
                    let conn_new = conn.clone();
                    let proxy_new = Arc::clone(&dbus_proxy);
                    let reg_tx_new = reg_item_tx.clone();
                    let reg_items_new = Arc::clone(&state.registered_items);
                    let sem_new = Arc::clone(&state.probe_sem);
                    let n = name.to_string();
                    let owner = new_owner.to_string();
                    session_tasks.prune_finished();
                    session_tasks.push(tokio::spawn(async move {
                        let Ok(_permit) = sem_new.acquire_owned().await else {
                            return;
                        };
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        probe_single_service(
                            &conn_new,
                            Some(proxy_new.as_ref()),
                            &n,
                            Some(owner.as_str()),
                            &reg_tx_new,
                            &reg_items_new,
                        )
                        .await;
                    }));
                }
            }
        }
    }

    Some("NameOwnerChanged stream ended (bus restart?)".to_string())
}

async fn reconcile_item_owners(dbus_proxy: &DBusProxy<'_>, state: &SessionState) {
    let candidates: Vec<(String, String)> = {
        let mut seen = HashSet::new();
        let mut list = Vec::new();
        let items = crate::util::lock(&state.items);
        for (k, (item, _)) in items.iter() {
            if seen.insert(k.clone()) {
                list.push((k.clone(), item.bus_name.clone()));
            }
        }
        let reg = crate::util::lock(&state.registered_items);
        for k in reg.iter() {
            if seen.insert(k.clone()) {
                let bus = k.split_once('/').map_or(k.as_str(), |(b, _)| b).to_string();
                list.push((k.clone(), bus));
            }
        }
        list
    };
    let mut removed = 0u32;
    for (key, bus_name) in candidates {
        let Ok(name) = zbus::names::BusName::try_from(bus_name.as_str()) else {
            continue;
        };
        if dbus_proxy.get_name_owner(name).await.is_err() {
            state.remove_item(&key);
            removed += 1;
        }
    }
    if removed > 0 {
        log_info!("tray", "Owner reconcile removed {removed} stale item(s)");
    }
}

async fn probe_and_register_all(
    conn: &Connection,
    dbus_proxy: &Arc<DBusProxy<'static>>,
    reg_tx: &RegTx,
    state: &SessionState,
) {
    let Ok(names) = dbus_proxy.list_names().await else {
        log_debug!("tray", "Probe skipped: list_names failed");
        return;
    };
    let mut probes = tokio::task::JoinSet::new();
    for name in names {
        let s = name.to_string();
        if !s.starts_with(':') {
            continue;
        }
        let conn_c = conn.clone();
        let proxy_c = Arc::clone(dbus_proxy);
        let reg_tx_c = reg_tx.clone();
        let reg_set_c = Arc::clone(&state.registered_items);
        let sem_c = Arc::clone(&state.probe_sem);
        probes.spawn(async move {
            // Bound login-storm fan-out; excess probes wait.
            let Ok(_permit) = sem_c.acquire_owned().await else {
                return;
            };
            probe_single_service(
                &conn_c,
                Some(proxy_c.as_ref()),
                &s,
                Some(s.as_str()),
                &reg_tx_c,
                &reg_set_c,
            )
            .await;
        });
    }
    while probes.join_next().await.is_some() {}
}

async fn probe_prop(conn: &Connection, service: &str, path: &str, iface: &str, prop: &str) -> bool {
    tokio::time::timeout(
        Duration::from_millis(150),
        conn.call_method(
            Some(service),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(iface, prop),
        ),
    )
    .await
    .is_ok_and(|r| r.is_ok())
}

async fn probe_single_service(
    conn: &Connection,
    dbus_proxy: Option<&DBusProxy<'_>>,
    service: &str,
    owner_hint: Option<&str>,
    reg_tx: &RegTx,
    reg_items_set: &Arc<Mutex<HashSet<String>>>,
) {
    // Resolve well-known names to unique bus name to prevent duplicate registration
    let unique_bus = if let Some(owner) = owner_hint.filter(|o| !o.is_empty()) {
        owner.to_string()
    } else {
        unique_owner(dbus_proxy, service).await
    };

    if conn
        .unique_name()
        .is_some_and(|u| u.as_str() == unique_bus || u.as_str() == service)
    {
        return;
    }

    if has_registered_item_for_bus(&crate::util::lock(reg_items_set), service, &unique_bus) {
        return;
    }

    let mut candidate_paths = candidate_sni_paths(&[]);

    if let Ok(Ok(res)) = tokio::time::timeout(
        Duration::from_millis(100),
        conn.call_method(
            Some(service),
            "/org/ayatana/NotificationItem",
            Some("org.freedesktop.DBus.Introspectable"),
            "Introspect",
            &(),
        ),
    )
    .await
    {
        if let Ok(xml) = res.body().deserialize::<String>() {
            candidate_paths.extend(parse_ayatana_children(&xml));
        }
    }

    for path in candidate_paths {
        let is_sni = probe_prop(conn, service, path.as_str(), "org.kde.StatusNotifierItem", "Id").await
            || probe_prop(conn, service, path.as_str(), "org.freedesktop.StatusNotifierItem", "Id").await
            || probe_prop(conn, service, path.as_str(), "org.kde.StatusNotifierItem", "Status").await;

        if is_sni {
            if queue_registration(reg_items_set, reg_tx, &unique_bus, &path).await {
                log_info!("tray", "Proactively discovered SNI service: {unique_bus}{path}");
            }
            return;
        }
    }
}

/// Well-known buses that can never be tray items (hosts/watchers themselves).
pub fn is_probe_candidate(name: &str) -> bool {
    !(name.starts_with("org.freedesktop.")
        || name.starts_with("org.kde.")
        || name.starts_with("org.gnome.")
        || name.starts_with("org.gtk.")
        || name.starts_with("org.a11y.")
        || name.starts_with("ca.desrt."))
}

/// Live `NameOwnerChanged` probing only targets non-infrastructure well-known
/// names; bare `:1.xxx` unique connections trigger on every process connecting
/// to the session bus and are covered by `RegisterStatusNotifierItem`.
pub fn is_live_probe_candidate(name: &str) -> bool {
    !name.is_empty() && !name.starts_with(':') && is_probe_candidate(name)
}

/// True when `reg_items` already holds an SNI path for `service` or `unique_bus`.
pub fn has_registered_item_for_bus(reg_items: &HashSet<String>, service: &str, unique_bus: &str) -> bool {
    reg_items
        .iter()
        .any(|k| belongs_to_disconnected_owner("", k, service, unique_bus))
}

/// Collect all keys across `items`, in-flight `registered_items`, and
/// `item_task_keys` owned by a disconnected D-Bus client (`name` / `old_owner`).
#[cfg(test)]
pub fn collect_disconnected_keys(
    items: &TrayItemMap,
    registered_items: &HashSet<String>,
    item_task_keys: &[String],
    name: &str,
    old_owner: &str,
) -> Vec<String> {
    let mut keys = HashSet::new();
    for (k, (item, _)) in items {
        if belongs_to_disconnected_owner(&item.bus_name, k, name, old_owner) {
            keys.insert(k.clone());
        }
    }
    for k in registered_items {
        if belongs_to_disconnected_owner("", k, name, old_owner) {
            keys.insert(k.clone());
        }
    }
    for k in item_task_keys {
        if belongs_to_disconnected_owner("", k, name, old_owner) {
            keys.insert(k.clone());
        }
    }
    let mut sorted: Vec<String> = keys.into_iter().collect();
    sorted.sort();
    sorted
}

/// Whether a tray item belongs to a disconnected D-Bus owner from a
/// `NameOwnerChanged` signal (`name` = well-known name, `old_owner` = unique
/// name that vanished). Pure so the cleanup matching is unit-testable.
pub fn belongs_to_disconnected_owner(item_bus: &str, key: &str, name: &str, old_owner: &str) -> bool {
    let key_bus = key.split_once('/').map_or(key, |(b, _)| b);
    (!name.is_empty() && (item_bus == name || key_bus == name))
        || (!old_owner.is_empty() && (item_bus == old_owner || key_bus == old_owner))
}

/// Parse Ayatana `/org/ayatana/NotificationItem` introspection XML into full
/// child item paths. Pure so the string scraping is unit-testable.
pub fn parse_ayatana_children(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in xml.lines() {
        if let Some(pos) = line.find("<node name=\"") {
            let rest = &line[pos + 12..];
            if let Some(end) = rest.find('"') {
                let child_name = &rest[..end];
                if !child_name.is_empty() {
                    out.push(format!("/org/ayatana/NotificationItem/{child_name}"));
                }
            }
        }
    }
    out
}

/// Object paths worth probing for StatusNotifierItem properties.
pub fn candidate_sni_paths(ayatana_children: &[String]) -> Vec<String> {
    let mut paths = vec![
        "/StatusNotifierItem".to_string(),
        "/org/ayatana/NotificationItem/steam".to_string(),
        "/MenuBar".to_string(),
    ];
    paths.extend(ayatana_children.iter().cloned());
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tray_service_get_item_and_shutdown() {
        let svc = TrayService::new_for_test();
        let item = TrayItem {
            bus_name: "org.example.App".into(),
            object_path: "/StatusNotifierItem".into(),
            id: "org.example.App".into(),
            title: Some("Example".into()),
            icon_name: None,
            icon_theme_path: None,
            icon_pixmap: None,
            tool_tip: None,
            item_is_menu: false,
            menu_path: None,
        };
        svc.insert_test_item("org.example.App/StatusNotifierItem".into(), item);
        let fetched = svc
            .get_item("org.example.App/StatusNotifierItem")
            .expect("item present");
        assert_eq!(fetched.id, "org.example.App");
        assert!(svc.get_item("missing").is_none());
        assert!(!svc.is_stopped());
        svc.shutdown();
        assert!(svc.is_stopped());
    }

    #[test]
    fn test_is_probe_candidate() {
        assert!(!is_probe_candidate("org.freedesktop.StatusNotifierWatcher"));
        assert!(!is_probe_candidate("org.kde.StatusNotifierItem-123-1"));
        assert!(is_probe_candidate(":1.6300"));
        assert!(is_probe_candidate("org.example.Browser"));
    }

    #[test]
    fn test_parse_ayatana_children() {
        let xml = "<node>\n<node name=\"gameapp\"/>\n<node name=\"\"/>\n<node name=\"player\"/>\n</node>";
        assert_eq!(
            parse_ayatana_children(xml),
            vec![
                "/org/ayatana/NotificationItem/gameapp".to_string(),
                "/org/ayatana/NotificationItem/player".to_string(),
            ]
        );
        assert!(parse_ayatana_children("<node></node>").is_empty());
    }

    #[test]
    fn test_candidate_sni_paths() {
        let base = candidate_sni_paths(&[]);
        assert_eq!(base.len(), 3);
        assert_eq!(base[0], "/StatusNotifierItem");
        let extended = candidate_sni_paths(&["/org/ayatana/NotificationItem/player".to_string()]);
        assert_eq!(extended.len(), 4);
        assert_eq!(extended[3], "/org/ayatana/NotificationItem/player");
    }

    #[test]
    fn test_belongs_to_disconnected_owner() {
        // Well-known name match.
        assert!(belongs_to_disconnected_owner(
            "musicapp",
            "musicapp/StatusNotifierItem",
            "musicapp",
            ":1.50"
        ));
        // Unique (old owner) match.
        assert!(belongs_to_disconnected_owner(
            ":1.50",
            ":1.50/StatusNotifierItem",
            "musicapp",
            ":1.50"
        ));
        // Key prefix match (registered under the unique name).
        assert!(belongs_to_disconnected_owner(
            ":1.99",
            ":1.50/MenuBar",
            "musicapp",
            ":1.50"
        ));
        // Unrelated item survives.
        assert!(!belongs_to_disconnected_owner(
            "player",
            "player/StatusNotifierItem",
            "musicapp",
            ":1.50"
        ));
        assert!(!belongs_to_disconnected_owner(
            ":1.60",
            ":1.60/StatusNotifierItem",
            "musicapp",
            ":1.50"
        ));
        // Numeric suffix collision (e.g. `:1.6` or `:1.61` disconnecting
        // when `:1.616/org/ayatana/NotificationItem/gameapp` or `:1.636/StatusNotifierItem`
        // is registered) must NOT match!
        assert!(!belongs_to_disconnected_owner(
            ":1.616",
            ":1.616/org/ayatana/NotificationItem/gameapp",
            ":1.6",
            ":1.6"
        ));
        assert!(!belongs_to_disconnected_owner(
            ":1.616",
            ":1.616/org/ayatana/NotificationItem/gameapp",
            ":1.61",
            ":1.61"
        ));
        assert!(!belongs_to_disconnected_owner(
            ":1.636",
            ":1.636/StatusNotifierItem",
            ":1.63",
            ":1.63"
        ));
    }

    #[test]
    fn test_collect_disconnected_keys_includes_in_flight_registered_and_tasks() {
        let mut items: TrayItemMap = HashMap::new();
        items.insert(
            ":1.50/StatusNotifierItem".to_string(),
            (
                TrayItem {
                    bus_name: ":1.50".to_string(),
                    object_path: "/StatusNotifierItem".to_string(),
                    id: "org.example.Discovered".to_string(),
                    title: None,
                    icon_name: None,
                    icon_theme_path: None,
                    icon_pixmap: None,
                    tool_tip: None,
                    item_is_menu: false,
                    menu_path: None,
                },
                None,
            ),
        );
        items.insert(
            ":1.99/StatusNotifierItem".to_string(),
            (
                TrayItem {
                    bus_name: ":1.99".to_string(),
                    object_path: "/StatusNotifierItem".to_string(),
                    id: "org.example.Other".to_string(),
                    title: None,
                    icon_name: None,
                    icon_theme_path: None,
                    icon_pixmap: None,
                    tool_tip: None,
                    item_is_menu: false,
                    menu_path: None,
                },
                None,
            ),
        );

        let registered_items = HashSet::from([
            ":1.50/StatusNotifierItem".to_string(),
            ":1.50/org/ayatana/NotificationItem/in_flight".to_string(),
            ":1.99/StatusNotifierItem".to_string(),
        ]);
        let item_task_keys = vec![
            ":1.50/MenuBar".to_string(),
            "org.example.App/StatusNotifierItem".to_string(),
            ":1.99/StatusNotifierItem".to_string(),
        ];

        let mut disconnected =
            collect_disconnected_keys(&items, &registered_items, &item_task_keys, "org.example.App", ":1.50");
        disconnected.sort();

        assert_eq!(
            disconnected,
            vec![
                ":1.50/MenuBar".to_string(),
                ":1.50/StatusNotifierItem".to_string(),
                ":1.50/org/ayatana/NotificationItem/in_flight".to_string(),
                "org.example.App/StatusNotifierItem".to_string(),
            ]
        );
    }

    #[test]
    fn test_is_live_probe_candidate_rejects_unique_and_infra_names() {
        assert!(!is_live_probe_candidate(""));
        assert!(!is_live_probe_candidate(":1.169"));
        assert!(!is_live_probe_candidate("org.freedesktop.Notifications"));
        assert!(!is_live_probe_candidate("org.kde.StatusNotifierWatcher"));
        assert!(!is_live_probe_candidate("org.gnome.SettingsDaemon"));
        assert!(!is_live_probe_candidate("org.gtk.vfs.Daemon"));
        assert!(!is_live_probe_candidate("org.a11y.Bus"));
        assert!(!is_live_probe_candidate("ca.desrt.dconf"));
        assert!(is_live_probe_candidate("org.example.TrayApp"));
    }

    #[test]
    fn test_has_registered_item_for_bus() {
        let reg_items = HashSet::from([
            ":1.42/StatusNotifierItem".to_string(),
            ":1.77/org/ayatana/NotificationItem/app".to_string(),
        ]);
        assert!(has_registered_item_for_bus(&reg_items, "org.example.TrayApp", ":1.42"));
        assert!(has_registered_item_for_bus(&reg_items, ":1.77", ":1.77"));
        assert!(!has_registered_item_for_bus(&reg_items, "org.example.Other", ":1.88"));
        assert!(!has_registered_item_for_bus(&reg_items, ":1.4", ":1.4"));
    }

    use super::super::test_socket::TestUnixSocket;

    struct CountingSniItem {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[interface(name = "org.kde.StatusNotifierItem")]
    impl CountingSniItem {
        #[zbus(property)]
        fn id(&self) -> String {
            self.calls.fetch_add(1, Ordering::Relaxed);
            "org.example.TrayApp".to_string()
        }

        #[zbus(property)]
        fn status(&self) -> String {
            self.calls.fetch_add(1, Ordering::Relaxed);
            "Active".to_string()
        }
    }

    #[test]
    fn test_full_registration_queue_delays_items_instead_of_losing_them() {
        crate::runtime::handle().block_on(async {
            let registered = Arc::new(Mutex::new(HashSet::new()));
            let (reg_tx, mut reg_rx) = mpsc::channel(1);
            let set = Arc::clone(&registered);
            let producer = tokio::spawn(async move {
                for i in 0..5 {
                    assert!(queue_registration(&set, &reg_tx, &format!(":1.{i}"), "/StatusNotifierItem").await);
                }
                assert!(!queue_registration(&set, &reg_tx, ":1.0", "/StatusNotifierItem").await);
            });
            let mut got = Vec::new();
            while let Some((bus, _, _)) = reg_rx.recv().await {
                got.push(bus);
            }
            producer.await.unwrap();
            assert_eq!(got, [":1.0", ":1.1", ":1.2", ":1.3", ":1.4"]);

            // With the session gone the key must not stay behind and block a later retry.
            let (closed_tx, closed_rx) = mpsc::channel(1);
            drop(closed_rx);
            assert!(!queue_registration(&registered, &closed_tx, ":1.9", "/StatusNotifierItem").await);
            assert!(!crate::util::lock(&registered).contains(":1.9/StatusNotifierItem"));
        });
    }

    #[test]
    fn test_subscriber_is_added_before_the_snapshot_is_taken() {
        let svc = Arc::new(TrayService::new_for_test());
        // While the items are locked the snapshot cannot be taken, so the subscriber showing up
        // now proves that an item added around `subscribe` is at least broadcast to it.
        let items = crate::util::lock(&svc.items);
        let svc_c = Arc::clone(&svc);
        let subscriber = std::thread::spawn(move || svc_c.subscribe());
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while svc.subscriber_count() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        let count = svc.subscriber_count();
        drop(items);
        let _subscription = subscriber.join().unwrap();
        assert_eq!(
            count, 1,
            "snapshot was taken before subscribing; items in between are lost"
        );
    }

    /// Accepts match rules, which a bus connection needs before it can listen to signals.
    struct FakeBus;

    #[interface(name = "org.freedesktop.DBus")]
    impl FakeBus {
        fn add_match(&self, _rule: &str) {}
        fn remove_match(&self, _rule: &str) {}
    }

    struct OtherWatcher {
        host: Arc<Mutex<Option<String>>>,
    }

    #[interface(name = "org.kde.StatusNotifierWatcher")]
    impl OtherWatcher {
        fn register_status_notifier_host(&mut self, service: &str) {
            *crate::util::lock(&self.host) = Some(service.to_string());
        }

        #[zbus(property)]
        fn registered_status_notifier_items(&self) -> Vec<String> {
            vec![
                ":1.7/StatusNotifierItem".into(),
                ":1.8/org/ayatana/NotificationItem/x".into(),
            ]
        }

        #[zbus(signal)]
        async fn status_notifier_item_registered(emitter: &SignalEmitter<'_>, service: &str) -> zbus::Result<()>;
    }

    #[test]
    fn test_items_of_another_watcher_are_followed() {
        crate::runtime::handle().block_on(async {
            let (client_stream, server_stream) = tokio::net::UnixStream::pair().unwrap();
            let guid = "0123456789abcdef0123456789abcdef";
            let socket = |s| TestUnixSocket::with_counter(s, Arc::new(std::sync::atomic::AtomicUsize::new(0)));
            let client = zbus::connection::Builder::authenticated_socket(socket(client_stream), guid)
                .build()
                .await
                .unwrap();
            let host = Arc::new(Mutex::new(None));
            let server = zbus::connection::Builder::authenticated_socket(socket(server_stream), guid)
                .serve_at("/org/freedesktop/DBus", FakeBus)
                .serve_at(
                    "/StatusNotifierWatcher",
                    OtherWatcher {
                        host: Arc::clone(&host),
                    },
                )
                .build()
                .await
                .unwrap();

            let registered = Arc::new(Mutex::new(HashSet::new()));
            let (reg_tx, mut reg_rx) = mpsc::channel(8);
            let set = Arc::clone(&registered);
            let follower = tokio::spawn(async move {
                let name = "org.kde.StatusNotifierWatcher";
                follow_other_watcher(&client, None, name, "host-1", &set, &reg_tx).await;
            });
            let wait = Duration::from_secs(5);
            let mut next = async || tokio::time::timeout(wait, reg_rx.recv()).await.unwrap().unwrap().2;
            assert_eq!(next().await, ":1.7/StatusNotifierItem");
            assert_eq!(next().await, ":1.8/org/ayatana/NotificationItem/x");
            assert_eq!(crate::util::lock(&host).as_deref(), Some("host-1"));

            let emitter = SignalEmitter::new(&server, "/StatusNotifierWatcher").unwrap();
            OtherWatcher::status_notifier_item_registered(&emitter, ":1.9/StatusNotifierItem")
                .await
                .unwrap();
            assert_eq!(next().await, ":1.9/StatusNotifierItem");
            follower.abort();
        });
    }

    #[test]
    fn test_watcher_followers_abort_on_takeover_and_drop() {
        crate::runtime::handle().block_on(async {
            let mut followers = WatcherFollowers::default();
            let (tx1, rx1) = tokio::sync::oneshot::channel::<()>();
            let (tx2, rx2) = tokio::sync::oneshot::channel::<()>();
            followers.insert(
                "org.kde.StatusNotifierWatcher",
                tokio::spawn(async move {
                    let _guard = tx1;
                    std::future::pending::<()>().await;
                }),
            );
            followers.insert(
                "org.freedesktop.StatusNotifierWatcher",
                tokio::spawn(async move {
                    let _guard = tx2;
                    std::future::pending::<()>().await;
                }),
            );

            assert!(!followers.abort_for("org.example.Unrelated"));
            assert!(followers.abort_for("org.kde.StatusNotifierWatcher"));
            assert!(!followers.abort_for("org.kde.StatusNotifierWatcher"));
            assert!(
                tokio::time::timeout(Duration::from_secs(2), rx1).await.is_ok(),
                "acquired watcher follower must be aborted immediately"
            );

            drop(followers);
            assert!(
                tokio::time::timeout(Duration::from_secs(2), rx2).await.is_ok(),
                "remaining followers must be aborted when the session ends"
            );
        });
    }

    #[test]
    fn test_probe_single_service_skips_already_registered_bus_without_dbus_calls() {
        crate::runtime::handle().block_on(async {
            let (client_stream, server_stream) = tokio::net::UnixStream::pair().unwrap();
            let client_bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let server_bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let prop_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));

            let client_conn = zbus::connection::Builder::authenticated_socket(
                TestUnixSocket::with_counter(client_stream, client_bytes),
                "0123456789abcdef0123456789abcdef",
            )
            .build()
            .await
            .unwrap();

            let server_conn = zbus::connection::Builder::authenticated_socket(
                TestUnixSocket::with_counter(server_stream, Arc::clone(&server_bytes)),
                "0123456789abcdef0123456789abcdef",
            )
            .serve_at(
                "/StatusNotifierItem",
                CountingSniItem {
                    calls: Arc::clone(&prop_calls),
                },
            )
            .build()
            .await
            .unwrap();

            let (reg_tx, mut reg_rx) = mpsc::channel(8);
            let reg_items = Arc::new(Mutex::new(HashSet::from([":1.42/StatusNotifierItem".to_string()])));

            probe_single_service(
                &client_conn,
                None,
                "org.example.TrayApp",
                Some(":1.42"),
                &reg_tx,
                &reg_items,
            )
            .await;

            assert_eq!(
                server_bytes.load(Ordering::Relaxed),
                0,
                "Already-registered bus must not receive any D-Bus calls"
            );
            assert_eq!(prop_calls.load(Ordering::Relaxed), 0);
            assert!(reg_rx.try_recv().is_err());
            drop(server_conn);
        });
    }

    #[test]
    fn test_compute_tray_backoff_resets_after_healthy_session() {
        // Short sessions back off exponentially, capped at 30s.
        assert_eq!(compute_tray_backoff(1, Duration::from_secs(0)), (1, 2));
        assert_eq!(compute_tray_backoff(2, Duration::from_secs(2)), (2, 4));
        assert_eq!(compute_tray_backoff(16, Duration::from_secs(9)), (16, 30));

        // Healthy session (>= 10s) resets backoff back to 1s.
        assert_eq!(compute_tray_backoff(30, Duration::from_secs(10)), (1, 2));
        assert_eq!(compute_tray_backoff(30, Duration::from_secs(120)), (1, 2));
    }
}
