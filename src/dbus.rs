use std::sync::OnceLock;
use std::time::Duration;

use crate::modules::ModuleCore;

pub(crate) fn is_dbus_conn_alive(conn: &zbus::Connection) -> bool {
    !conn.is_closed()
}

/// Shared lazily-connected system D-Bus connection (`zbus`).
///
/// Reuses a single connection across `battery`, `bluetooth`, `network`, and
/// `monitor` sleep/wake listeners, reconnecting automatically if the system
/// bus restarts.
pub async fn system_bus() -> Option<zbus::Connection> {
    static SYSTEM_BUS: OnceLock<tokio::sync::Mutex<Option<zbus::Connection>>> = OnceLock::new();
    let cell = SYSTEM_BUS.get_or_init(|| tokio::sync::Mutex::new(None));
    let mut guard = cell.lock().await;
    if let Some(ref conn) = *guard {
        if is_dbus_conn_alive(conn) {
            return Some(conn.clone());
        }
    }
    match tokio::time::timeout(Duration::from_millis(500), zbus::Connection::system()).await {
        Ok(Ok(conn)) => {
            *guard = Some(conn.clone());
            Some(conn)
        }
        Ok(Err(e)) => {
            log_debug!("dbus", "System bus connect failed: {e}");
            *guard = None;
            None
        }
        Err(_) => {
            log_debug!("dbus", "System bus connect timed out");
            *guard = None;
            None
        }
    }
}

/// RAII guard for `zbus` signal listener tasks.
///
/// Aborting the task drops its `zbus::MessageStream`, which automatically
/// deregisters the D-Bus `MatchRule` from the bus.
pub struct DbusSubscriptions(Vec<tokio::task::JoinHandle<()>>);

impl DbusSubscriptions {
    pub fn new(handles: Vec<tokio::task::JoinHandle<()>>) -> Self {
        Self(handles)
    }

    pub fn push(&mut self, handle: tokio::task::JoinHandle<()>) {
        self.0.push(handle);
    }

    pub fn prune_finished(&mut self) {
        self.0.retain(|h| !h.is_finished());
    }
}

impl Drop for DbusSubscriptions {
    fn drop(&mut self) {
        for h in self.0.drain(..) {
            h.abort();
        }
    }
}

/// Spawn a lightweight `zbus` signal listener on the system bus that calls
/// `core.notify()` whenever a matching signal arrives.
pub fn spawn_dbus_trigger(
    core: &ModuleCore,
    sender: &'static str,
    interface: &'static str,
    member: Option<&'static str>,
) -> tokio::task::JoinHandle<()> {
    let core = core.clone();
    crate::runtime::spawn(async move {
        use futures_util::StreamExt;
        let Some(conn) = system_bus().await else { return };
        let mut builder = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(sender)
            .interface(interface);
        if let Some(m) = member {
            builder = builder.member(m);
        }
        let rule = match builder.build() {
            Ok(r) => r,
            Err(e) => {
                log_debug!(
                    "dbus",
                    "Failed to build MatchRule for {sender}/{interface}.{member:?}: {e}"
                );
                return;
            }
        };
        let mut stream = match match_stream(rule, &conn, SUBSCRIBE_TIMEOUT).await {
            Ok(s) => s,
            Err(e) => {
                log_debug!(
                    "dbus",
                    "Failed to subscribe D-Bus trigger {sender}/{interface}.{member:?}: {e}"
                );
                return;
            }
        };
        while let Some(msg_res) = stream.next().await {
            if core.is_stopped() {
                break;
            }
            if let Err(e) = msg_res {
                log_debug!("dbus", "D-Bus trigger stream error for {sender}/{interface}: {e}");
                break;
            }
            core.notify();
        }
    })
}

pub const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Subscribe to `rule`, giving up after `limit` so a stuck bus cannot hang the caller forever.
pub async fn match_stream(
    rule: zbus::MatchRule<'_>,
    conn: &zbus::Connection,
    limit: Duration,
) -> Result<zbus::MessageStream, String> {
    match tokio::time::timeout(limit, zbus::MessageStream::for_match_rule(rule, conn, None)).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("timed out".to_string()),
    }
}

/// Shared systemd-logind `PrepareForSleep(bool)` broadcast subscription.
///
/// Maintains one renewing D-Bus signal listener across both `monitor` and
/// `clock` instead of opening duplicate logind subscriptions.
pub fn subscribe_prepare_for_sleep() -> tokio::sync::broadcast::Receiver<bool> {
    static SLEEP_HUB: OnceLock<tokio::sync::broadcast::Sender<bool>> = OnceLock::new();
    SLEEP_HUB
        .get_or_init(|| {
            let (tx, _rx) = tokio::sync::broadcast::channel(16);
            let tx_worker = tx.clone();
            crate::runtime::spawn(async move {
                use futures_util::StreamExt;
                loop {
                    let Some(conn) = system_bus().await else {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        continue;
                    };
                    let rule = match zbus::MatchRule::builder()
                        .msg_type(zbus::message::Type::Signal)
                        .sender("org.freedesktop.login1")
                        .interface("org.freedesktop.login1.Manager")
                        .member("PrepareForSleep")
                        .path("/org/freedesktop/login1")
                        .build()
                    {
                        Ok(r) => r,
                        Err(e) => {
                            log_debug!("dbus", "PrepareForSleep MatchRule error: {e}");
                            return;
                        }
                    };
                    let mut stream = match match_stream(rule, &conn, SUBSCRIBE_TIMEOUT).await {
                        Ok(s) => s,
                        Err(e) => {
                            log_debug!("dbus", "PrepareForSleep subscription failed: {e}");
                            tokio::time::sleep(Duration::from_secs(5)).await;
                            continue;
                        }
                    };
                    while let Some(item) = stream.next().await {
                        match item {
                            Ok(msg) => {
                                if let Ok(entering_sleep) = msg.body().deserialize::<bool>() {
                                    let _ = tx_worker.send(entering_sleep);
                                }
                            }
                            Err(e) => {
                                log_debug!("dbus", "PrepareForSleep stream error: {e}");
                                break;
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            });
            tx
        })
        .subscribe()
}

/// Fetch a single `org.freedesktop.DBus.Properties.Get` property variant with a 500ms timeout.
pub async fn dbus_get_property(
    conn: &zbus::Connection,
    dest: &str,
    path: &str,
    interface: &str,
    prop: &str,
) -> Option<zbus::OwnedVariant> {
    let res = tokio::time::timeout(
        Duration::from_millis(500),
        conn.call_method(
            Some(dest),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(interface, prop),
        ),
    )
    .await;
    match res {
        Ok(Ok(msg)) => msg.body().deserialize::<zbus::OwnedVariant>().ok(),
        Ok(Err(e)) => {
            log_debug!("dbus", "D-Bus Get failed {dest} {path} {interface}.{prop}: {e}");
            None
        }
        Err(_) => {
            log_debug!("dbus", "D-Bus Get timed out {dest} {path} {interface}.{prop}");
            None
        }
    }
}

pub(crate) fn dbus_variant_str<'a>(val: &'a zbus::Variant<'a>) -> Option<&'a str> {
    match val {
        zbus::Variant::Str(s) => Some(s.as_str()),
        zbus::Variant::Variant(inner) => dbus_variant_str(inner),
        _ => None,
    }
}

pub(crate) fn dbus_variant_str_or_path<'a>(val: &'a zbus::Variant<'a>) -> Option<&'a str> {
    match val {
        zbus::Variant::Str(s) => Some(s.as_str()),
        zbus::Variant::ObjectPath(p) => Some(p.as_str()),
        zbus::Variant::Variant(inner) => dbus_variant_str_or_path(inner),
        _ => None,
    }
}

pub(crate) fn dbus_variant_bool(val: &zbus::Variant<'_>) -> Option<bool> {
    match val {
        zbus::Variant::Bool(b) => Some(*b),
        zbus::Variant::I32(i) => Some(*i != 0),
        zbus::Variant::U32(u) => Some(*u != 0),
        zbus::Variant::Variant(inner) => dbus_variant_bool(inner),
        _ => None,
    }
}

pub(crate) fn dbus_variant_i32(val: &zbus::Variant<'_>) -> Option<i32> {
    match val {
        zbus::Variant::I32(i) => Some(*i),
        zbus::Variant::U32(u) => Some(*u as i32),
        zbus::Variant::Bool(b) => Some(i32::from(*b)),
        zbus::Variant::Variant(inner) => dbus_variant_i32(inner),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_subscribing_on_a_silent_bus_times_out() {
        crate::runtime::handle().block_on(async {
            let (client_stream, _silent_server) = tokio::net::UnixStream::pair().unwrap();
            let conn = zbus::connection::Builder::authenticated_socket(
                crate::modules::tray::test_socket::TestUnixSocket::new(client_stream),
                "0123456789abcdef0123456789abcdef",
            )
            .build()
            .await
            .unwrap();
            let rule = zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .build()
                .unwrap();
            let result = match_stream(rule, &conn, Duration::from_millis(30)).await;
            assert_eq!(result.err().as_deref(), Some("timed out"));
        });
    }

    #[test]
    fn test_is_dbus_conn_alive_detects_closed_connection() {
        crate::runtime::handle().block_on(async {
            let (client_stream, server_stream) = tokio::net::UnixStream::pair().unwrap();
            let _server_conn = zbus::connection::Builder::authenticated_socket(
                crate::modules::tray::test_socket::TestUnixSocket::new(server_stream),
                "0123456789abcdef0123456789abcdef",
            )
            .build()
            .await
            .unwrap();
            let conn = zbus::connection::Builder::authenticated_socket(
                crate::modules::tray::test_socket::TestUnixSocket::new(client_stream),
                "0123456789abcdef0123456789abcdef",
            )
            .build()
            .await
            .unwrap();
            assert!(is_dbus_conn_alive(&conn));
            conn.clone().close().await.unwrap();
            assert!(
                !is_dbus_conn_alive(&conn),
                "Closed D-Bus connection must report not alive so system_bus reconnects"
            );
        });
    }
}
