use gtk::Orientation;
use std::fs;
use std::ops::Deref;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::config::{resolve_mode, AppConfig, NetworkConfig};
use crate::dbus::{dbus_get_property, dbus_variant_str_or_path, spawn_dbus_trigger, system_bus};
use crate::modules::{spawn_dbus_poller, BarModule, DbusPollSpec, ModuleCore, ModuleState};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetworkType {
    Wifi,
    Ethernet,
    Disconnected,
}

type NetworkSnapshot = (NetworkType, Option<String>);

pub struct NetworkModule {
    config: NetworkConfig,
    /// Last known raw state (`None` until first reading arrives so startup
    /// never fabricates a "Disconnected" flash). Updated by the background
    /// worker; `current_state` formats this cache without D-Bus I/O.
    last: Arc<Mutex<Option<NetworkSnapshot>>>,
    core: ModuleCore,
}

/// Extract a string or object path from a `Properties.Get` reply variant.
pub(crate) fn variant_to_string(v: &zbus::OwnedVariant) -> Option<String> {
    dbus_variant_str_or_path(v.deref())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(crate) fn variant_to_objpath_list(v: &zbus::OwnedVariant) -> Option<Vec<String>> {
    fn inner_arr(val: &zbus::Variant<'_>) -> Option<Vec<String>> {
        match val {
            zbus::Variant::Array(arr) => {
                let mut list = Vec::new();
                for item in arr.iter() {
                    if let Some(s) = dbus_variant_str_or_path(item) {
                        // Skip the null path "/" used by NM for "no primary connection".
                        if s != "/" && !s.is_empty() {
                            list.push(s.to_string());
                        }
                    }
                }
                Some(list)
            }
            zbus::Variant::Variant(inner) => inner_arr(inner),
            _ => None,
        }
    }
    inner_arr(v.deref())
}

async fn get_dbus_property_string(
    conn: &zbus::Connection,
    dest: &str,
    path: &str,
    interface: &str,
    prop: &str,
) -> Option<String> {
    let inner = dbus_get_property(conn, dest, path, interface, prop).await?;
    variant_to_string(&inner)
}

async fn get_dbus_property_objpath_list(
    conn: &zbus::Connection,
    dest: &str,
    path: &str,
    interface: &str,
    prop: &str,
) -> Option<Vec<String>> {
    let inner = dbus_get_property(conn, dest, path, interface, prop).await?;
    variant_to_objpath_list(&inner)
}

/// Virtual / container interfaces that must never count as physical Ethernet.
fn is_virtual_interface(name: &str) -> bool {
    name == "lo"
        || name.starts_with("veth")
        || name.starts_with("docker")
        || name.starts_with("br-")
        || name.starts_with("virbr")
        || name.starts_with("vmnet")
        || name.starts_with("tun")
        || name.starts_with("tap")
        || name.starts_with("wg")
}

impl NetworkModule {
    pub fn new(config: NetworkConfig) -> Self {
        Self::new_with_worker(config, true)
    }

    fn new_with_worker(config: NetworkConfig, start_worker: bool) -> Self {
        let core = ModuleCore::new();
        let cfg = config.clone();
        let last: Arc<Mutex<Option<NetworkSnapshot>>> = Arc::new(Mutex::new(None));

        if start_worker {
            spawn_dbus_poller(
                core.clone(),
                Arc::clone(&last),
                DbusPollSpec {
                    tag: "network",
                    base_interval: Duration::from_secs(10),
                    max_interval: Duration::from_secs(30),
                    fast_poll: None,
                    degraded_msg: "No usable source (NM down, /sys unreadable); backing off",
                    degraded_is_warn: true,
                    is_transitional: |_| false,
                },
                Self::subscribe_triggers,
                || async {
                    let (state, healthy) = Self::read_network_state_full().await;
                    (Some(state), healthy)
                },
                move |opt, orient| match opt {
                    Some((net_type, ssid)) => Self::format_state_with_config(&cfg, net_type, ssid.as_deref(), orient),
                    None => ModuleState::default(),
                },
            );
        }

        Self { config, last, core }
    }

    /// Subscribe to NetworkManager signals. Worker-owned: renewed periodically
    /// and unsubscribed automatically when `DbusSubscriptions` is dropped.
    fn subscribe_triggers(core: &ModuleCore) -> Vec<tokio::task::JoinHandle<()>> {
        vec![
            spawn_dbus_trigger(
                core,
                "org.freedesktop.NetworkManager",
                "org.freedesktop.DBus.Properties",
                Some("PropertiesChanged"),
            ),
            spawn_dbus_trigger(
                core,
                "org.freedesktop.NetworkManager",
                "org.freedesktop.NetworkManager.Connection.Active",
                Some("StateChanged"),
            ),
        ]
    }

    pub fn parse_nm_connection_type_and_id(conn_type: &str, id: &str) -> (NetworkType, Option<String>) {
        if conn_type == "802-11-wireless" || conn_type == "gsm" || conn_type == "cdma" {
            let label = (!id.is_empty()).then(|| id.to_string());
            (NetworkType::Wifi, label)
        } else if conn_type == "802-3-ethernet" {
            (NetworkType::Ethernet, None)
        } else {
            (NetworkType::Disconnected, None)
        }
    }

    async fn resolve_nm_connections_with<Fp, Fa, Ft, FutP, FutA, FutT>(
        mut get_primary: Fp,
        mut get_actives: Fa,
        mut get_type_and_id: Ft,
    ) -> Option<(NetworkType, Option<String>)>
    where
        Fp: FnMut() -> FutP,
        Fa: FnMut() -> FutA,
        Ft: FnMut(String) -> FutT,
        FutP: std::future::Future<Output = Option<Option<String>>>,
        FutA: std::future::Future<Output = Option<Vec<String>>>,
        FutT: std::future::Future<Output = (String, String)>,
    {
        // `None` means the D-Bus call itself failed/timed out (NM down): abort immediately
        // instead of executing a second failing `ActiveConnections` round-trip.
        let primary = get_primary().await?.filter(|p| !p.is_empty() && p != "/");
        if let Some(ref path) = primary {
            let (conn_type, id) = get_type_and_id(path.clone()).await;
            let (ntype, ssid) = Self::parse_nm_connection_type_and_id(&conn_type, &id);
            if ntype != NetworkType::Disconnected {
                return Some((ntype, ssid));
            }
        }

        if let Some(active_list) = get_actives().await {
            for path in active_list {
                if primary.as_deref() == Some(path.as_str()) {
                    continue;
                }
                let (conn_type, id) = get_type_and_id(path).await;
                let (ntype, ssid) = Self::parse_nm_connection_type_and_id(&conn_type, &id);
                if ntype != NetworkType::Disconnected {
                    return Some((ntype, ssid));
                }
            }
        }

        None
    }

    async fn read_network_state_dbus() -> Option<(NetworkType, Option<String>)> {
        let conn = system_bus().await?;
        Self::resolve_nm_connections_with(
            || async {
                let inner = dbus_get_property(
                    &conn,
                    "org.freedesktop.NetworkManager",
                    "/org/freedesktop/NetworkManager",
                    "org.freedesktop.NetworkManager",
                    "PrimaryConnection",
                )
                .await?;
                let val = variant_to_string(&inner).filter(|p| p != "/");
                Some(val)
            },
            || {
                get_dbus_property_objpath_list(
                    &conn,
                    "org.freedesktop.NetworkManager",
                    "/org/freedesktop/NetworkManager",
                    "org.freedesktop.NetworkManager",
                    "ActiveConnections",
                )
            },
            |path| {
                let conn_ref = &conn;
                async move {
                    let (conn_type, id) = tokio::join!(
                        get_dbus_property_string(
                            conn_ref,
                            "org.freedesktop.NetworkManager",
                            &path,
                            "org.freedesktop.NetworkManager.Connection.Active",
                            "Type",
                        ),
                        get_dbus_property_string(
                            conn_ref,
                            "org.freedesktop.NetworkManager",
                            &path,
                            "org.freedesktop.NetworkManager.Connection.Active",
                            "Id",
                        ),
                    );
                    (conn_type.unwrap_or_default(), id.unwrap_or_default())
                }
            },
        )
        .await
    }

    fn update_best_route(best: &mut Option<(String, u32)>, iface: &str, flags: u32, metric: u32) {
        const RTF_UP: u32 = 0x1;
        if flags & RTF_UP != 0 && !is_virtual_interface(iface) && best.as_ref().is_none_or(|(_, m)| metric < *m) {
            *best = Some((iface.to_string(), metric));
        }
    }

    pub(crate) fn parse_proc_net_route_v4(content: &str, best: &mut Option<(String, u32)>) {
        for line in content.lines().skip(1) {
            let mut cols = line.split_whitespace();
            let (Some(iface), Some(dest), _, Some(flags_s), _, _, Some(metric_s)) = (
                cols.next(),
                cols.next(),
                cols.next(),
                cols.next(),
                cols.next(),
                cols.next(),
                cols.next(),
            ) else {
                continue;
            };
            if dest == "00000000" {
                if let (Ok(flags), Ok(metric)) = (u32::from_str_radix(flags_s, 16), metric_s.parse::<u32>()) {
                    Self::update_best_route(best, iface, flags, metric);
                }
            }
        }
    }

    pub(crate) fn parse_proc_net_route_v6(content: &str, best: &mut Option<(String, u32)>) {
        for line in content.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 10 && parts[0].chars().all(|c| c == '0') && parts[1] == "00" && parts[9] != "lo" {
                if let (Ok(flags), Ok(metric)) = (u32::from_str_radix(parts[8], 16), u32::from_str_radix(parts[5], 16))
                {
                    Self::update_best_route(best, parts[9], flags, metric);
                }
            }
        }
    }

    fn get_active_default_interface(readable: &mut bool) -> Option<String> {
        let mut best_iface: Option<(String, u32)> = None;

        if let Ok(content) = fs::read_to_string("/proc/net/route") {
            *readable = true;
            Self::parse_proc_net_route_v4(&content, &mut best_iface);
        }

        if let Some((iface, _)) = best_iface {
            return Some(iface);
        }

        if let Ok(content) = fs::read_to_string("/proc/net/ipv6_route") {
            *readable = true;
            Self::parse_proc_net_route_v6(&content, &mut best_iface);
        }

        best_iface.map(|(iface, _)| iface)
    }

    /// State plus source health. Healthy when NetworkManager answers *or*
    /// any `/sys`/`/proc` source is readable — a legitimately offline machine
    /// (cable pulled, NM fine, files fine) stays healthy so cable events
    /// keep their normal polling responsiveness. Only "everything unreadable" backs off.
    async fn read_network_state_full() -> ((NetworkType, Option<String>), bool) {
        if let Some(state) = Self::read_network_state_dbus().await {
            return (state, true);
        }

        crate::runtime::spawn_blocking(Self::read_network_state_sysfs)
            .await
            .unwrap_or(((NetworkType::Disconnected, None), false))
    }

    fn read_network_state_sysfs() -> ((NetworkType, Option<String>), bool) {
        // D-Bus path failed; sysfs/procfs fallbacks read each source once while tracking health.
        let mut sys_readable = false;

        // 1. Fallback: Determine the interface actively being used by the system for default routing
        if let Some(iface) = Self::get_active_default_interface(&mut sys_readable) {
            if !is_virtual_interface(&iface) {
                if iface.starts_with("wl")
                    || iface.starts_with("ww")
                    || fs::metadata(format!("/sys/class/net/{iface}/wireless")).is_ok()
                {
                    return ((NetworkType::Wifi, None), true);
                } else if iface.starts_with("en")
                    || iface.starts_with("eth")
                    || fs::metadata(format!("/sys/class/net/{iface}/device")).is_ok()
                {
                    return ((NetworkType::Ethernet, None), true);
                }
            }
        }

        // 2. Fallback: If no default route is found, check interfaces with operstate "up"
        if let Ok(entries) = fs::read_dir("/sys/class/net") {
            sys_readable = true;
            let mut eth_up = false;
            let mut wifi_up = false;

            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();

                if is_virtual_interface(&name_str) {
                    continue;
                }

                let operstate = fs::read_to_string(entry.path().join("operstate")).unwrap_or_default();
                if operstate.trim() == "up" {
                    if name_str.starts_with("en") || name_str.starts_with("eth") {
                        eth_up = true;
                    } else if name_str.starts_with("wl") || name_str.starts_with("ww") {
                        wifi_up = true;
                    }
                }
            }

            if eth_up {
                return ((NetworkType::Ethernet, None), true);
            }
            if wifi_up {
                return ((NetworkType::Wifi, None), true);
            }
        }

        ((NetworkType::Disconnected, None), sys_readable)
    }

    fn format_state_with_config(
        config: &NetworkConfig,
        net_type: &NetworkType,
        ssid_opt: Option<&str>,
        _orientation: Orientation,
    ) -> ModuleState {
        let mut css_classes = Vec::new();

        let (mode_key, default_tooltip, placeholders) = match net_type {
            NetworkType::Wifi => {
                css_classes.push("wifi".into());
                let ssid = ssid_opt.unwrap_or("Wi-Fi");
                ("wifi", ssid.to_string(), vec![("%s", ssid.to_string())])
            }
            NetworkType::Ethernet => {
                css_classes.push("ethernet".into());
                ("lan", "Ethernet".to_string(), vec![("%s", "Ethernet".into())])
            }
            NetworkType::Disconnected => {
                css_classes.push("disconnected".into());
                ("disconnected", "Disconnected".to_string(), vec![("%s", "Off".into())])
            }
        };

        let placeholder_refs: Vec<(&str, &str)> = placeholders.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let formatted = resolve_mode(&config.modes, mode_key, &placeholder_refs);

        ModuleState {
            text: Some(formatted),
            tooltip: Some(default_tooltip),
            css_classes,
        }
    }
}

impl Drop for NetworkModule {
    fn drop(&mut self) {
        self.core.shutdown();
    }
}

impl BarModule for NetworkModule {
    fn name(&self) -> &'static str {
        "network"
    }

    fn config_matches(&self, cfg: &AppConfig) -> bool {
        self.config == cfg.network
    }

    fn current_state(&self, orientation: Orientation) -> ModuleState {
        // Lock-only: background worker owns D-Bus freshness (see `new`).
        let guard = crate::util::lock(&self.last);
        match guard.as_ref() {
            Some((state, ssid)) => Self::format_state_with_config(&self.config, state, ssid.as_deref(), orientation),
            None => ModuleState::default(),
        }
    }

    fn core(&self) -> &ModuleCore {
        &self.core
    }

    fn click_commands(&self) -> (Option<&str>, Option<&str>, Option<&str>) {
        self.config.click.commands()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_network_format_states() {
        let config = NetworkConfig::default();

        let wifi_state = NetworkModule::format_state_with_config(
            &config,
            &NetworkType::Wifi,
            Some("MyHomeNetwork"),
            Orientation::Vertical,
        );
        assert_eq!(wifi_state.text.as_deref(), Some("󰤨\nWiFi"));
        assert_eq!(wifi_state.tooltip.as_deref(), Some("MyHomeNetwork"));
        assert!(wifi_state.css_classes.contains(&"wifi".to_string()));

        let eth_state =
            NetworkModule::format_state_with_config(&config, &NetworkType::Ethernet, None, Orientation::Vertical);
        assert_eq!(eth_state.text.as_deref(), Some("󰈀\nLAN"));
        assert_eq!(eth_state.tooltip.as_deref(), Some("Ethernet"));
        assert!(eth_state.css_classes.contains(&"ethernet".to_string()));

        let off_state =
            NetworkModule::format_state_with_config(&config, &NetworkType::Disconnected, None, Orientation::Vertical);
        assert_eq!(off_state.text.as_deref(), Some("󰤮\nOff"));
        assert_eq!(off_state.tooltip.as_deref(), Some("Disconnected"));
        assert!(off_state.css_classes.contains(&"disconnected".to_string()));
    }

    #[test]
    fn test_network_clickability() {
        let unclickable = NetworkModule::new(NetworkConfig::default());
        assert!(!unclickable.is_clickable());

        let clickable = NetworkModule::new(NetworkConfig {
            click: crate::config::ClickActions {
                on_click_left: Some("nm-connection-editor".to_string()),
                ..Default::default()
            },
            ..Default::default()
        });
        assert!(clickable.is_clickable());
    }

    #[test]
    fn test_parse_nm_connection_type_and_id() {
        let (wifi_type, ssid) = NetworkModule::parse_nm_connection_type_and_id("802-11-wireless", "MyWiFiNetwork");
        assert_eq!(wifi_type, NetworkType::Wifi);
        assert_eq!(ssid.as_deref(), Some("MyWiFiNetwork"));

        let (eth_type, no_ssid) =
            NetworkModule::parse_nm_connection_type_and_id("802-3-ethernet", "Wired connection 1");
        assert_eq!(eth_type, NetworkType::Ethernet);
        assert_eq!(no_ssid, None);

        let (gsm_type, gsm_id) = NetworkModule::parse_nm_connection_type_and_id("gsm", "MobileData");
        assert_eq!(gsm_type, NetworkType::Wifi);
        assert_eq!(gsm_id.as_deref(), Some("MobileData"));

        let (disc_type, _) = NetworkModule::parse_nm_connection_type_and_id("unknown", "none");
        assert_eq!(disc_type, NetworkType::Disconnected);
    }

    #[test]
    fn test_network_initial_state_before_fetch_is_hidden() {
        let m = NetworkModule::new_with_worker(NetworkConfig::default(), false);
        assert!(
            m.current_state(Orientation::Vertical).text.is_none(),
            "Network module must stay hidden until first reading arrives"
        );
    }

    #[test]
    fn test_current_state_uses_cached_last() {
        // `current_state` must be lock-only (no D-Bus on GTK thread).
        let m = NetworkModule::new_with_worker(NetworkConfig::default(), false);
        *crate::util::lock(&m.last) = Some((NetworkType::Wifi, Some("TestNet".to_string())));
        let expected = NetworkModule::format_state_with_config(
            &m.config,
            &NetworkType::Wifi,
            Some("TestNet"),
            Orientation::Vertical,
        );
        let got = m.current_state(Orientation::Vertical);
        assert_eq!(got.text, expected.text);
        assert_eq!(got.tooltip, expected.tooltip);
    }

    #[test]
    fn test_update_best_route() {
        let mut best = None;
        NetworkModule::update_best_route(&mut best, "eth0", 0x3, 100);
        assert_eq!(best, Some(("eth0".to_string(), 100)));

        // Lower metric wins
        NetworkModule::update_best_route(&mut best, "wlan0", 0x3, 50);
        assert_eq!(best, Some(("wlan0".to_string(), 50)));

        // Higher metric ignored
        NetworkModule::update_best_route(&mut best, "eth1", 0x3, 200);
        assert_eq!(best, Some(("wlan0".to_string(), 50)));

        // Route not UP (flags & 0x1 == 0) ignored even with lower metric
        NetworkModule::update_best_route(&mut best, "eth2", 0x2, 10);
        assert_eq!(best, Some(("wlan0".to_string(), 50)));

        // Virtual/container/VPN interfaces ignored even with metric 0
        for virt in ["wg0", "tun0", "docker0"] {
            NetworkModule::update_best_route(&mut best, virt, 0x3, 0);
            assert_eq!(best, Some(("wlan0".to_string(), 50)));
        }
    }

    #[test]
    fn test_extract_zbus_variant_strings_and_paths() {
        let str_v = zbus::OwnedVariant::try_from(zbus::Variant::from("MyWiFi")).unwrap();
        assert_eq!(variant_to_string(&str_v).as_deref(), Some("MyWiFi"));

        let path_v = zbus::OwnedVariant::try_from(zbus::Variant::from(
            zbus::ObjectPath::try_from("/org/freedesktop/NetworkManager/ActiveConnection/1").unwrap(),
        ))
        .unwrap();
        assert_eq!(
            variant_to_string(&path_v).as_deref(),
            Some("/org/freedesktop/NetworkManager/ActiveConnection/1")
        );

        let paths_arr = zbus::OwnedVariant::try_from(zbus::Variant::from(vec![
            zbus::ObjectPath::try_from("/").unwrap(),
            zbus::ObjectPath::try_from("/org/freedesktop/NetworkManager/ActiveConnection/2").unwrap(),
        ]))
        .unwrap();
        assert_eq!(
            variant_to_objpath_list(&paths_arr),
            Some(vec!["/org/freedesktop/NetworkManager/ActiveConnection/2".to_string()])
        );
    }

    #[test]
    fn test_resolve_nm_candidates_falls_through_vpn_primary_to_wifi() {
        use std::cell::Cell;
        crate::runtime::handle().block_on(async {
            // Case 1: PrimaryConnection is a VPN ("wireguard"), ActiveConnections has VPN + WiFi -> falls through to WiFi
            let queried_actives = Cell::new(false);
            let res = NetworkModule::resolve_nm_connections_with(
                || async { Some(Some("/org/freedesktop/NM/Active/vpn1".to_string())) },
                || {
                    queried_actives.set(true);
                    async {
                        Some(vec![
                            "/org/freedesktop/NM/Active/vpn1".to_string(),
                            "/org/freedesktop/NM/Active/wifi1".to_string(),
                        ])
                    }
                },
                |path| async move {
                    if path.ends_with("vpn1") {
                        ("wireguard".to_string(), "wg0".to_string())
                    } else if path.ends_with("wifi1") {
                        ("802-11-wireless".to_string(), "HomeNet".to_string())
                    } else {
                        ("unknown".to_string(), "".to_string())
                    }
                },
            )
            .await;
            assert!(
                queried_actives.get(),
                "must query ActiveConnections when PrimaryConnection is VPN"
            );
            assert_eq!(res, Some((NetworkType::Wifi, Some("HomeNet".to_string()))));

            // Case 2: PrimaryConnection is already WiFi -> ActiveConnections not queried
            let queried_actives2 = Cell::new(false);
            let res2 = NetworkModule::resolve_nm_connections_with(
                || async { Some(Some("/org/freedesktop/NM/Active/wifi2".to_string())) },
                || {
                    queried_actives2.set(true);
                    async { None }
                },
                |_path| async move { ("802-11-wireless".to_string(), "WorkNet".to_string()) },
            )
            .await;
            assert!(
                !queried_actives2.get(),
                "should skip ActiveConnections when PrimaryConnection resolved"
            );
            assert_eq!(res2, Some((NetworkType::Wifi, Some("WorkNet".to_string()))));

            // Case 3: PrimaryConnection D-Bus call fails (None) -> skip ActiveConnections immediately
            let queried_actives3 = Cell::new(false);
            let res3 = NetworkModule::resolve_nm_connections_with(
                || async { None },
                || {
                    queried_actives3.set(true);
                    async { None }
                },
                |_| async move { (String::new(), String::new()) },
            )
            .await;
            assert!(
                !queried_actives3.get(),
                "must skip ActiveConnections when NM D-Bus fails"
            );
            assert_eq!(res3, None);
        });
    }

    #[test]
    fn test_parse_proc_net_route_v4_and_v6() {
        let v4 = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask
docker0\t00000000\t010011AC\t0003\t0\t0\t0\t00000000
enp3s0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000
wlan0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000
";
        let mut best_v4 = None;
        NetworkModule::parse_proc_net_route_v4(v4, &mut best_v4);
        assert_eq!(best_v4, Some(("enp3s0".to_string(), 100)));

        let v6 = "\
00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000064 00000000 00000000 00000003 wlan0
";
        let mut best_v6 = None;
        NetworkModule::parse_proc_net_route_v6(v6, &mut best_v6);
        assert_eq!(best_v6, Some(("wlan0".to_string(), 100)));
    }
}
