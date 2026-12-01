//! WiFi driver replacement (ESP-IDF 4.4 API).
//!
//! The binary WiFi/PHY libraries are bypassed: every `esp_wifi_*` blob entry
//! point is hooked. The IDF glue (esp_netif, default event handlers) and lwIP
//! run for real. Connectivity is provided by `vnet`: frames lwIP transmits via
//! `esp_wifi_internal_tx` go to a user-mode router/NAT, and frames coming back
//! are injected through the rx callback lwIP registered, from a guest task the
//! HLE creates and drives ("sim_wifi"), just like the real driver's task would.

use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr};

use vnet::{ApClient, NetConfig, NetFaults, VirtualNet};

use super::{Flow, HleCtx, Hooks, MAGIC_BASE};
use crate::firmware::Symbols;

const ESP_OK: u32 = 0;
const ESP_ERR_WIFI_NOT_INIT: u32 = 0x3000 + 1;
const ESP_ERR_WIFI_NOT_STARTED: u32 = 0x3000 + 2;
const ESP_ERR_WIFI_NOT_STOPPED: u32 = 0x3000 + 4;
const ESP_ERR_WIFI_NOT_CONNECT: u32 = 0x3000 + 15;
const ESP_ERR_WIFI_MODE: u32 = 0x3000 + 5;
const ESP_ERR_INVALID_ARG: u32 = 0x102;

/// Entry point of the HLE-driven guest task.
pub const TASK_LOOP: u32 = MAGIC_BASE + 0x100;

// wifi_event_t
const EV_SCAN_DONE: u32 = 1;
const EV_STA_START: u32 = 2;
const EV_STA_STOP: u32 = 3;
const EV_STA_CONNECTED: u32 = 4;
const EV_STA_DISCONNECTED: u32 = 5;
const EV_AP_START: u32 = 12;
const EV_AP_STOP: u32 = 13;
const EV_AP_STACONNECTED: u32 = 14;
const EV_AP_STADISCONNECTED: u32 = 15;

// wifi_err_reason_t
const REASON_ASSOC_LEAVE: u8 = 8;
const REASON_HANDSHAKE_TIMEOUT: u8 = 15;
/// The 802.11 reason an AP deauthenticates with when its RADIUS server rejects the EAP
/// exchange (wifi_err_reason_t WIFI_REASON_802_1X_AUTH_FAILED, the same in IDF 4.4 and 5).
const REASON_802_1X_AUTH_FAILED: u8 = 23;
const REASON_BEACON_TIMEOUT: u8 = 200;
const REASON_NO_AP_FOUND: u8 = 201;

/// Struct layouts of the ESP-IDF WiFi API, which change between IDF releases.
#[derive(Clone, Copy, Debug)]
pub struct WifiAbi {
    pub config_size: usize,
    pub ap_record_size: usize,
    pub connected_event_size: usize,
    /// wifi_sta_list_t: entries of 12 bytes, then `num`.
    pub sta_list_entries: usize,
}

impl WifiAbi {
    pub const IDF_4_4: WifiAbi =
        WifiAbi { config_size: 140, ap_record_size: 80, connected_event_size: 44, sta_list_entries: 10 };
    pub const IDF_5_5: WifiAbi =
        WifiAbi { config_size: 184, ap_record_size: 92, connected_event_size: 48, sta_list_entries: 15 };
    /// IDF 5.5 on the dual-band ESP32-C5: wifi_country_t gains `wifi_5g_channel_mask`
    /// (wifi_ap_record_t is 96 bytes) and ESP_WIFI_MAX_CONN_NUM is 10.
    pub const IDF_5_5_DUAL_BAND: WifiAbi =
        WifiAbi { config_size: 184, ap_record_size: 96, connected_event_size: 48, sta_list_entries: 10 };

    /// Pick the layout for an app's ESP-IDF version string (e.g. "v4.4.7", "5.5.2").
    pub fn for_idf(version: &str) -> WifiAbi {
        let major = version.trim_start_matches('v').split('.').next().and_then(|m| m.parse::<u32>().ok());
        if major.is_some_and(|m| m >= 5) { Self::IDF_5_5 } else { Self::IDF_4_4 }
    }
}
const MS: u64 = 1_000_000;

/// Light sleep, with no beacon heard, that costs the station its AP (WIFI_REASON_BEACON_TIMEOUT).
/// Not the IDF's awake beacon timeout (esp_wifi_set_inactive_time, 6 s): a TRMNL BWRY keeps its
/// AP through a 16 s refresh. Longer than any one busy wait in bb_epaper (35 s for color panels),
/// well short of the TRMNL OG's 60-refresh screen wipe (~150 s), which loses it.
const LIGHT_SLEEP_LOSES_AP_NS: u64 = 36_000 * MS;
/// Awake this long, the radio hears a beacon (sent every 100 TU = 102.4 ms).
const HEARS_BEACON_NS: u64 = 103 * MS;

/// An access point visible to the simulated device.
#[derive(Clone, Debug)]
pub struct SimAp {
    pub ssid: String,
    /// None: any password is accepted (but sim_api::FAIL_PASSWORD).
    pub password: Option<String>,
    pub rssi: i8,
    pub channel: u8,
    /// wifi_auth_mode_t (0 open, 3 WPA2-PSK, 5 WPA2-Enterprise)
    pub authmode: u32,
    /// Whether associating actually gets you online.
    pub internet: bool,
    /// The EAP credentials a WPA2-Enterprise AP's server accepts (`password` is unused).
    pub enterprise: Option<sim_api::Enterprise>,
}

/// wifi_auth_mode_t WIFI_AUTH_WPA2_ENTERPRISE (WIFI_AUTH_ENTERPRISE in IDF 5; same value).
const AUTH_WPA2_ENTERPRISE: u32 = 5;

/// The station's WPA2-Enterprise configuration, set through `esp_wifi_sta_wpa2_ent_*`
/// (IDF 4.4) or `esp_eap_client_*` / `esp_wifi_sta_enterprise_*` (IDF 5). In the real
/// driver it lives in the supplicant, apart from `wifi_config_t`, until cleared.
#[derive(Clone, Debug, Default)]
struct Eap {
    enabled: bool,
    /// Outer (phase 1) identity; may be anonymous.
    identity: Option<String>,
    /// Inner (phase 2) username; the supplicant falls back to the identity.
    username: Option<String>,
    password: Option<String>,
}

struct PendingEvent {
    at_ns: u64,
    id: u32,
    data: Vec<u8>,
}

pub struct WifiState {
    pub available: bool,
    pub networks: Vec<SimAp>,
    /// The radio also does 5 GHz (ESP32-C5); otherwise APs on channels 36+ are invisible.
    pub dual_band: bool,
    pub base_mac: [u8; 6],
    pub portal_forward: SocketAddr,
    pub net_config: NetConfig,
    /// Injected network faults (survive chip resets, like the rest of the "air").
    net_faults: NetFaults,

    task_created: bool,
    /// Between esp_wifi_init and esp_wifi_deinit (the driver's API fails outside).
    initialized: bool,
    mode: u32,
    started: bool,
    pub abi: WifiAbi,
    sta_config: Vec<u8>,
    ap_config: Vec<u8>,
    /// Index into `networks` of the AP we're associated with.
    connected: Option<usize>,
    connecting: bool,
    rxcb: [u32; 2],
    events: Vec<PendingEvent>,
    rx: VecDeque<(usize, Vec<u8>)>,
    net: VirtualNet,
    ap_client: Option<ApClient>,
    /// The host client's join is scheduled (AP_STACONNECTED posted)...
    ap_client_joined: bool,
    /// ...and delivered: only then does it send frames.
    ap_client_associated: bool,
    /// The host "browser client" stays off the soft-AP (`set_portal_client(false)`), so an
    /// unattended portal can run ahead of wall-clock time in turbo mode.
    portal_client_away: bool,
    scan_results: Vec<SimAp>,
    /// Light sleep turns the radio off: when the current one began...
    asleep_since: Option<u64>,
    /// ...when the last one ended...
    awake_since: u64,
    /// ...and the light sleep since the last beacon the station heard.
    deaf_ns: u64,
    eap: Eap,
    pub stats: WifiStats,
}

#[derive(Default, Clone, Debug)]
pub struct WifiStats {
    pub tx_frames: u64,
    pub rx_frames: u64,
}

impl WifiState {
    pub fn new(base_mac: [u8; 6]) -> Self {
        WifiState {
            available: true,
            networks: vec![
                SimAp {
                    ssid: "TRMNL-Sim".into(),
                    password: None,
                    rssi: -54,
                    channel: 6,
                    authmode: 3,
                    internet: true,
                    enterprise: None,
                },
                SimAp {
                    ssid: "Neighbors WiFi".into(),
                    password: Some("hunter2hunter2".into()),
                    rssi: -81,
                    channel: 11,
                    authmode: 3,
                    internet: true,
                    enterprise: None,
                },
            ],
            dual_band: false,
            base_mac,
            portal_forward: "127.0.0.1:8080".parse().unwrap(),
            net_config: NetConfig::default(),
            net_faults: NetFaults::default(),
            task_created: false,
            initialized: false,
            mode: 0,
            started: false,
            abi: WifiAbi::IDF_4_4,
            sta_config: vec![0; WifiAbi::IDF_4_4.config_size],
            ap_config: vec![0; WifiAbi::IDF_4_4.config_size],
            connected: None,
            connecting: false,
            rxcb: [0; 2],
            events: Vec::new(),
            rx: VecDeque::new(),
            net: VirtualNet::new(NetConfig::default()),
            ap_client: None,
            ap_client_joined: false,
            ap_client_associated: false,
            portal_client_away: false,
            scan_results: Vec::new(),
            asleep_since: None,
            awake_since: 0,
            deaf_ns: 0,
            eap: Eap::default(),
            stats: WifiStats::default(),
        }
    }

    /// The chip reset: the driver state is gone (the "air" is not).
    pub fn reset(&mut self) {
        let keep = (self.available, self.networks.clone(), self.base_mac, self.portal_forward, self.net_config.clone());
        let (abi, faults, away, dual) = (self.abi, self.net_faults.clone(), self.portal_client_away, self.dual_band);
        *self = WifiState::new(keep.2);
        self.dual_band = dual;
        self.set_abi(abi);
        self.portal_client_away = away;
        self.available = keep.0;
        self.networks = keep.1;
        self.portal_forward = keep.3;
        self.net_faults = faults;
        self.set_net_config(keep.4);
    }

    /// A dual-band radio (ESP32-C5): 5 GHz access points become visible, and the default
    /// environment gains **TRMNL-Sim-5G** (channel 36, any password).
    pub fn set_dual_band(&mut self) {
        self.dual_band = true;
        if !self.networks.iter().any(|a| a.channel >= 36) {
            self.networks.push(SimAp {
                ssid: "TRMNL-Sim-5G".into(),
                password: None,
                rssi: -48,
                channel: 36,
                authmode: 3,
                internet: true,
                enterprise: None,
            });
        }
    }

    /// Whether the radio can see `ap` (5 GHz needs a dual-band chip).
    fn visible(&self, ap: &SimAp) -> bool {
        self.dual_band || ap.channel < 36
    }

    pub fn set_abi(&mut self, abi: WifiAbi) {
        self.abi = abi;
        self.sta_config = vec![0; abi.config_size];
        self.ap_config = vec![0; abi.config_size];
    }

    pub fn set_net_config(&mut self, cfg: NetConfig) {
        self.net = VirtualNet::new(cfg.clone());
        self.net.set_faults(self.net_faults.clone());
        self.net_config = cfg;
    }

    pub fn set_net_faults(&mut self, faults: NetFaults) {
        self.net.set_faults(faults.clone());
        self.net_faults = faults;
    }

    pub fn net_faults(&self) -> &NetFaults {
        &self.net_faults
    }

    /// Guest time must track wall time: host-side network activity is in flight (the device's
    /// connections, or a browser's to the setup portal).
    pub fn net_busy(&self) -> bool {
        (self.connected.is_some() && self.net.busy()) || self.ap_client.as_ref().is_some_and(|c| c.busy())
    }

    /// The setup portal is up: the device is waiting for a person/browser, who goes by
    /// wall-clock time.
    pub fn portal_up(&self) -> bool {
        self.ap_client.is_some() && !self.portal_client_away
    }

    /// The host's portal client joins the soft-AP whenever it runs (true, the default) or
    /// stays away (false; leaving now if it had joined).
    pub fn set_portal_client(&mut self, on: bool, now: u64) {
        self.portal_client_away = !on;
        if !on && self.ap_client_joined {
            self.ap_client_joined = false;
            let mut d = vec![0u8; 12]; // mac, aid (IDF 5: is_mesh_child, reason)
            d[..6].copy_from_slice(&[0x02, 0, 0, 0, 0, 0x99]);
            d[6] = 1;
            self.post(now + 100 * MS, EV_AP_STADISCONNECTED, d);
        }
    }

    pub fn is_connected(&self) -> bool {
        self.connected.is_some()
    }

    pub fn ip(&self) -> Option<Ipv4Addr> {
        self.connected.and(self.net.guest_lease())
    }

    /// Host URL of the captive portal, once the host "client" has joined the AP and has a lease.
    pub fn portal_url(&self) -> Option<String> {
        self.ap_client.as_ref().filter(|c| !self.portal_client_away && c.client_ip().is_some()).map(|c| {
            let addr = c.listen_addrs().first().copied().unwrap_or(self.portal_forward);
            format!("http://{addr}/")
        })
    }

    fn sta_mac(&self) -> [u8; 6] {
        self.base_mac
    }

    fn ap_mac(&self) -> [u8; 6] {
        let mut m = self.base_mac;
        m[5] = m[5].wrapping_add(1);
        m
    }

    fn post(&mut self, at_ns: u64, id: u32, data: Vec<u8>) {
        self.events.push(PendingEvent { at_ns, id, data });
    }

    fn sta_ssid(&self) -> String {
        let s = &self.sta_config[..32];
        let n = s.iter().position(|&b| b == 0).unwrap_or(32);
        String::from_utf8_lossy(&s[..n]).into_owned()
    }

    fn sta_password(&self) -> String {
        let s = &self.sta_config[32..96];
        let n = s.iter().position(|&b| b == 0).unwrap_or(64);
        String::from_utf8_lossy(&s[..n]).into_owned()
    }

    fn bssid(i: usize) -> [u8; 6] {
        [0x02, 0x5e, 0x51, 0x00, 0x00, i as u8 + 1]
    }

    fn disconnected_event(&self, ap: Option<&SimAp>, reason: u8) -> Vec<u8> {
        let mut d = vec![0u8; 41];
        let ssid = ap.map(|a| a.ssid.clone()).unwrap_or_else(|| self.sta_ssid());
        let n = ssid.len().min(32);
        d[..n].copy_from_slice(&ssid.as_bytes()[..n]);
        d[32] = n as u8;
        d[39] = reason;
        d[40] = ap.map(|a| a.rssi as u8).unwrap_or(0);
        d
    }

    fn connected_event(&self, ap: &SimAp, i: usize) -> Vec<u8> {
        let mut d = vec![0u8; self.abi.connected_event_size];
        let n = ap.ssid.len().min(32);
        d[..n].copy_from_slice(&ap.ssid.as_bytes()[..n]);
        d[32] = n as u8;
        d[33..39].copy_from_slice(&Self::bssid(i));
        d[39] = ap.channel;
        d[40..44].copy_from_slice(&ap.authmode.to_le_bytes());
        d
    }

    fn ap_record(&self, ap: &SimAp, i: usize) -> Vec<u8> {
        let mut r = vec![0u8; self.abi.ap_record_size];
        r[..6].copy_from_slice(&Self::bssid(i));
        let n = ap.ssid.len().min(32);
        r[6..6 + n].copy_from_slice(&ap.ssid.as_bytes()[..n]);
        r[39] = ap.channel;
        r[44] = ap.rssi as u8;
        r[48..52].copy_from_slice(&ap.authmode.to_le_bytes());
        r[52..56].copy_from_slice(&4u32.to_le_bytes()); // CCMP
        r[56..60].copy_from_slice(&4u32.to_le_bytes());
        // 11b/g/n on 2.4 GHz; 11a/n/ac/ax on 5 GHz
        let phy: u32 = if ap.channel >= 36 { 1 << 2 | 1 << 4 | 1 << 5 | 1 << 6 } else { 0b111 };
        r[64..68].copy_from_slice(&phy.to_le_bytes());
        r[68..70].copy_from_slice(b"01");
        r[71] = 1;
        r[72] = 13;
        r[73] = 20;
        r
    }

    fn start_connect(&mut self, now: u64) {
        let ssid = self.sta_ssid();
        let pw = self.sta_password();
        let found =
            if self.available { self.networks.iter().position(|a| a.ssid == ssid && self.visible(a)) } else { None };
        self.connecting = true;
        match found {
            Some(i) if self.networks[i].enterprise.is_some() => {
                let ap = self.networks[i].clone();
                match self.eap_outcome(&ap) {
                    // EAP (PEAP/TTLS through the AP to its RADIUS server) takes a few round trips
                    // more than a PSK handshake.
                    Ok(()) => self.post(now + 900 * MS, EV_STA_CONNECTED, self.connected_event(&ap, i)),
                    Err(reason) => {
                        let d = self.disconnected_event(Some(&ap), reason);
                        self.post(now + 2500 * MS, EV_STA_DISCONNECTED, d);
                    }
                }
            }
            Some(_) if self.eap.enabled => {
                // An 802.1X station finds no AP offering its key management (PSK or open
                // only): the firmware disables WPA2-Enterprise before every other join.
                let d = self.disconnected_event(None, REASON_NO_AP_FOUND);
                self.post(now + 2500 * MS, EV_STA_DISCONNECTED, d);
            }
            Some(i) => {
                let ap = self.networks[i].clone();
                if !sim_api::password_accepted(ap.password.as_deref(), &pw) {
                    let d = self.disconnected_event(Some(&ap), REASON_HANDSHAKE_TIMEOUT);
                    self.post(now + 1500 * MS, EV_STA_DISCONNECTED, d);
                } else {
                    self.post(now + 400 * MS, EV_STA_CONNECTED, self.connected_event(&ap, i));
                }
            }
            None => {
                let d = self.disconnected_event(None, REASON_NO_AP_FOUND);
                self.post(now + 2500 * MS, EV_STA_DISCONNECTED, d);
            }
        }
    }

    /// Whether joining WPA2-Enterprise `ap` succeeds with the station's EAP configuration;
    /// otherwise the disconnect reason.
    fn eap_outcome(&self, ap: &SimAp) -> Result<(), u8> {
        let Some(server) = &ap.enterprise else { return Ok(()) };
        if !self.eap.enabled {
            // A WPA2-PSK station finds no AP offering its key management (802.1X only).
            return Err(REASON_NO_AP_FOUND);
        }
        let Some(identity) = self.eap.identity.as_deref() else {
            // No EAP-Response/Identity: the authenticator gives up.
            return Err(REASON_802_1X_AUTH_FAILED);
        };
        let username = self.eap.username.as_deref().unwrap_or(identity);
        let password = self.eap.password.as_deref().unwrap_or("");
        if server.accepts(username, password) { Ok(()) } else { Err(REASON_802_1X_AUTH_FAILED) }
    }

    /// Called when the front-end toggles the access point.
    pub fn set_available(&mut self, on: bool, now: u64) {
        self.available = on;
        if !on && let Some(i) = self.connected.take() {
            self.beacon_lost(self.networks[i].clone(), now);
        }
    }

    /// The station stops hearing its AP: it drops the association as the driver does
    /// when the beacons stop.
    fn beacon_lost(&mut self, ap: SimAp, now: u64) {
        let d = self.disconnected_event(Some(&ap), REASON_BEACON_TIMEOUT);
        self.post(now + 100 * MS, EV_STA_DISCONNECTED, d);
        self.net.reset();
    }

    /// esp_light_sleep_start powers the radio down until the chip wakes.
    pub fn light_sleep_begins(&mut self, now: u64) {
        if now.saturating_sub(self.awake_since) >= HEARS_BEACON_NS {
            self.deaf_ns = 0;
        }
        self.asleep_since = Some(now);
    }

    /// A station asleep for too long, with no awake window long enough to hear a beacon in
    /// between (bb_epaper's busy wait wakes for microseconds every 20 ms), has lost its AP.
    pub fn light_sleep_ends(&mut self, now: u64) {
        let Some(since) = self.asleep_since.take() else { return };
        self.deaf_ns += now.saturating_sub(since);
        self.awake_since = now;
        if self.deaf_ns > LIGHT_SLEEP_LOSES_AP_NS
            && let Some(i) = self.connected.take()
        {
            self.beacon_lost(self.networks[i].clone(), now);
        }
    }

    /// Replace the access points in range. An association with an AP that is gone (or
    /// whose password changed) drops, as when it goes out of range.
    pub fn set_networks(&mut self, networks: &[sim_api::WifiNetwork], now: u64) {
        let current = self.connected.map(|i| self.networks[i].clone());
        self.networks = networks
            .iter()
            .map(|n| SimAp {
                ssid: n.ssid.clone(),
                password: n.password.clone(),
                rssi: n.rssi,
                channel: n.channel,
                authmode: match (n.open, &n.enterprise) {
                    (_, Some(_)) => AUTH_WPA2_ENTERPRISE,
                    (true, None) => 0,
                    (false, None) => 3,
                },
                internet: n.internet,
                enterprise: n.enterprise.clone(),
            })
            .collect();
        if let Some(ap) = current {
            let same = |a: &SimAp| {
                a.ssid == ap.ssid
                    && a.password == ap.password
                    && a.authmode == ap.authmode
                    && a.enterprise == ap.enterprise
            };
            self.connected = self.networks.iter().position(same);
            if self.connected.is_none() {
                self.beacon_lost(ap, now);
            }
        }
    }

    /// Frames lwIP sent on an interface.
    fn tx(&mut self, ifx: usize, frame: &[u8]) {
        self.stats.tx_frames += 1;
        log::trace!(target: "wifi", "tx if{ifx} {} bytes", frame.len());
        match ifx {
            0 if self.connected.is_some_and(|i| self.networks[i].internet) => {
                self.net.from_guest(frame);
                self.pump();
            }
            1 => {
                if let Some(c) = &mut self.ap_client {
                    c.from_guest(frame);
                }
                self.pump();
            }
            _ => {}
        }
    }

    /// Move frames from the network simulators to the rx queue.
    fn pump(&mut self) {
        if self.connected.is_some() {
            for f in self.net.poll() {
                self.rx.push_back((0, f));
            }
        }
        // A station sends nothing before it has associated (AP_STACONNECTED): frames the
        // host client queued meanwhile wait until it (re)joins the soft-AP.
        if let Some(c) = self.ap_client.as_mut().filter(|_| self.ap_client_associated) {
            for f in c.poll() {
                self.rx.push_back((1, f));
            }
        }
    }

    fn take_due_event(&mut self, now: u64) -> Option<PendingEvent> {
        // Earliest due event; ties keep posting order.
        let i = self.events.iter().enumerate().filter(|(_, e)| e.at_ns <= now).min_by_key(|(i, e)| (e.at_ns, *i))?.0;
        let e = self.events.remove(i);
        // Driver state follows the events as they are delivered.
        match e.id {
            EV_STA_CONNECTED => {
                let ssid_len = e.data[32] as usize;
                let ssid = String::from_utf8_lossy(&e.data[..ssid_len]).into_owned();
                self.connected = self.networks.iter().position(|a| a.ssid == ssid);
                self.connecting = false;
                self.net.reset();
                self.deaf_ns = 0;
            }
            EV_STA_DISCONNECTED => {
                self.connected = None;
                self.connecting = false;
            }
            EV_AP_START => {
                match ApClient::new([0x02, 0, 0, 0, 0, 0x99], vec![(self.portal_forward, 80)])
                    .or_else(|_| ApClient::new([0x02, 0, 0, 0, 0, 0x99], vec![("127.0.0.1:0".parse().unwrap(), 80)]))
                {
                    Ok(c) => self.ap_client = Some(c),
                    Err(err) => log::error!("captive portal forward: {err}"),
                }
                self.ap_client_joined = false;
                self.ap_client_associated = false;
            }
            EV_AP_STACONNECTED => self.ap_client_associated = self.ap_client_joined,
            EV_AP_STADISCONNECTED => self.ap_client_associated = false,
            EV_AP_STOP => {
                self.ap_client = None;
                self.ap_client_joined = false;
                self.ap_client_associated = false;
                self.rx.retain(|(ifx, _)| *ifx != 1);
                self.events.retain(|e| e.id != EV_AP_STACONNECTED);
            }
            _ => {}
        }
        Some(e)
    }
}

// ---- installation ------------------------------------------------------------------------------

/// IDF-source glue that must run for real (it wires esp_netif to the driver).
const GLUE: &[&str] = &[
    "esp_wifi_set_default_wifi_sta_handlers",
    "esp_wifi_set_default_wifi_ap_handlers",
    "esp_wifi_create_if_driver",
    "esp_wifi_destroy_if_driver",
    "esp_wifi_register_if_rxcb",
    "esp_wifi_get_if_mac",
    "esp_wifi_is_if_ready_when_started",
    "esp_wifi_power_domain_on",
    "esp_wifi_power_domain_off",
];

pub fn install(hooks: &mut Hooks, syms: &Symbols) {
    // Everything else with the esp_wifi_ prefix becomes a no-op returning ESP_OK...
    for name in syms.names_with_prefix("esp_wifi_") {
        if !GLUE.contains(&name.as_str()) {
            let leaked: &'static str = Box::leak(name.into_boxed_str());
            hooks.install(syms, leaked, stub_ok);
        }
    }
    // ...unless it has real behaviour here.
    let real: &[(&'static str, super::HookFn)] = &[
        ("esp_wifi_init", wifi_init),
        ("esp_wifi_deinit", wifi_deinit),
        ("esp_wifi_set_mode", set_mode),
        ("esp_wifi_get_mode", get_mode),
        ("esp_wifi_start", start),
        ("esp_wifi_stop", stop),
        ("esp_wifi_set_config", set_config),
        ("esp_wifi_get_config", get_config),
        ("esp_wifi_connect", connect),
        ("esp_wifi_disconnect", disconnect),
        ("esp_wifi_scan_start", scan_start),
        ("esp_wifi_scan_get_ap_num", scan_get_ap_num),
        ("esp_wifi_scan_get_ap_records", scan_get_ap_records),
        ("esp_wifi_sta_get_ap_info", sta_get_ap_info),
        ("esp_wifi_ap_get_sta_list", ap_get_sta_list),
        ("esp_wifi_get_mac", get_mac),
        ("esp_wifi_get_channel", get_channel),
        ("esp_wifi_internal_reg_rxcb", reg_rxcb),
        ("esp_wifi_internal_tx", internal_tx),
        // Zero-copy variant (Arduino's prebuilt IDF 4.4 for the S3): the extra netstack
        // buffer only needs a reference when the driver queues the frame; we copy it now.
        ("esp_wifi_internal_tx_by_ref", internal_tx),
        ("esp_wifi_internal_free_rx_buffer", free_rx_buffer),
        // WPA2-Enterprise: IDF 4.4's API, and IDF 5's (whose esp_wifi_sta_wpa2_ent_* are
        // wrappers around esp_eap_client_*, so a call reaches only one hook).
        ("esp_wifi_sta_wpa2_ent_enable", eap_enable),
        ("esp_wifi_sta_enterprise_enable", eap_enable),
        ("esp_wifi_sta_wpa2_ent_disable", eap_disable),
        ("esp_wifi_sta_enterprise_disable", eap_disable),
        ("esp_wifi_sta_wpa2_ent_set_identity", eap_set_identity),
        ("esp_eap_client_set_identity", eap_set_identity),
        ("esp_wifi_sta_wpa2_ent_clear_identity", eap_clear_identity),
        ("esp_eap_client_clear_identity", eap_clear_identity),
        ("esp_wifi_sta_wpa2_ent_set_username", eap_set_username),
        ("esp_eap_client_set_username", eap_set_username),
        ("esp_wifi_sta_wpa2_ent_clear_username", eap_clear_username),
        ("esp_eap_client_clear_username", eap_clear_username),
        ("esp_wifi_sta_wpa2_ent_set_password", eap_set_password),
        ("esp_eap_client_set_password", eap_set_password),
        ("esp_wifi_sta_wpa2_ent_clear_password", eap_clear_password),
        ("esp_eap_client_clear_password", eap_clear_password),
    ];
    for (name, f) in real {
        hooks.install(syms, name, *f);
    }
    hooks.trampoline(TASK_LOOP, "sim_wifi task", task_loop);
}

fn stub_ok(_c: &mut HleCtx) -> Flow {
    Flow::Return(Some(ESP_OK))
}

fn sym(c: &HleCtx, name: &str) -> u32 {
    c.syms.addr(name).unwrap_or_else(|| panic!("firmware lacks symbol {name}"))
}

/// Reserve `n` bytes on the guest stack, returning their address. Leaves 16
/// bytes of headroom: on Xtensa the words just below SP belong to the caller
/// (its spilled a0-a3).
fn stack_alloc(c: &mut HleCtx, n: u32) -> u32 {
    c.cpu.alloc_scratch(n)
}

// ---- driver API ----------------------------------------------------------------------------------

fn wifi_init(c: &mut HleCtx) -> Flow {
    c.state.wifi.initialized = true;
    if c.state.wifi.task_created {
        return Flow::Return(Some(ESP_OK));
    }
    c.state.wifi.task_created = true;
    // xTaskCreatePinnedToCore(TASK_LOOP, "sim_wifi", 4096, NULL, 23, NULL, tskNO_AFFINITY)
    let saved_sp = c.cpu.sp();
    let name = stack_alloc(c, 16);
    c.mem.write_bytes(name, b"sim_wifi\0");
    Flow::Call {
        func: sym(c, "xTaskCreatePinnedToCore"),
        args: vec![TASK_LOOP, name, 4096, 0, 23, 0, 0x7fff_ffff],
        then: Box::new(move |c, _| {
            c.cpu.set_sp(saved_sp);
            Flow::Return(Some(ESP_OK))
        }),
    }
}

/// Arduino 3 deinitializes the driver whenever WiFi is turned off (`WiFi.mode(WIFI_OFF)`,
/// `WiFi.disconnect(true)`); until the next esp_wifi_init its API fails with
/// ESP_ERR_WIFI_NOT_INIT, so e.g. `WiFi.reconnect()` doesn't connect a torn-down station.
fn wifi_deinit(c: &mut HleCtx) -> Flow {
    let w = &mut c.state.wifi;
    if !w.initialized {
        return Flow::Return(Some(ESP_ERR_WIFI_NOT_INIT));
    }
    if w.started {
        return Flow::Return(Some(ESP_ERR_WIFI_NOT_STOPPED));
    }
    w.initialized = false;
    w.connecting = false;
    w.connected = None;
    w.events.clear();
    // like the real driver (wifi_init.c): the interfaces' receive callbacks go with their
    // netifs, so a frame for the next soft-AP can't reach the old one's glue
    w.rxcb = [0; 2];
    w.rx.clear();
    Flow::Return(Some(ESP_OK))
}

fn set_mode(c: &mut HleCtx) -> Flow {
    if !c.state.wifi.initialized {
        return Flow::Return(Some(ESP_ERR_WIFI_NOT_INIT));
    }
    let mode = c.cpu.arg(0);
    if mode > 3 {
        return Flow::Return(Some(ESP_ERR_INVALID_ARG));
    }
    let now = c.env.now_ns();
    c.env.console(&format!("wifi: esp_wifi_set_mode({mode})"));
    let w = &mut c.state.wifi;
    let old = w.mode;
    w.mode = mode;
    if w.started {
        // Interfaces coming and going while started generate start/stop events,
        // like the real driver restarting with the new mode.
        let (sta_was, sta_now, ap_was, ap_now) = (old & 1 != 0, mode & 1 != 0, old & 2 != 0, mode & 2 != 0);
        if sta_was && !sta_now {
            if let Some(i) = w.connected {
                let ap = w.networks[i].clone();
                let d = w.disconnected_event(Some(&ap), REASON_ASSOC_LEAVE);
                w.post(now, EV_STA_DISCONNECTED, d);
            }
            w.events.retain(|e| e.id != EV_STA_CONNECTED);
            w.post(now, EV_STA_STOP, vec![]);
        }
        if ap_was && !ap_now {
            w.post(now, EV_AP_STOP, vec![]);
        }
        if !sta_was && sta_now {
            w.post(now + MS, EV_STA_START, vec![]);
        }
        if !ap_was && ap_now {
            w.post(now + MS, EV_AP_START, vec![]);
        }
        if mode == 0 {
            w.started = false;
        }
    }
    Flow::Return(Some(ESP_OK))
}

fn get_mode(c: &mut HleCtx) -> Flow {
    if !c.state.wifi.initialized {
        return Flow::Return(Some(ESP_ERR_WIFI_NOT_INIT));
    }
    let p = c.cpu.arg(0);
    let mode = c.state.wifi.mode;
    if p != 0 {
        c.mem.write_u32(p, mode);
    }
    Flow::Return(Some(ESP_OK))
}

fn start(c: &mut HleCtx) -> Flow {
    if !c.state.wifi.initialized {
        return Flow::Return(Some(ESP_ERR_WIFI_NOT_INIT));
    }
    let now = c.env.now_ns();
    c.env.console("wifi: esp_wifi_start()");
    let w = &mut c.state.wifi;
    if !w.started {
        w.started = true;
        if w.mode & 1 != 0 {
            w.post(now + 5 * MS, EV_STA_START, vec![]);
        }
        if w.mode & 2 != 0 {
            w.post(now + 5 * MS, EV_AP_START, vec![]);
        }
    }
    Flow::Return(Some(ESP_OK))
}

/// Like the real driver, `esp_wifi_stop` posts its DISCONNECTED/STOP events before
/// returning (callers tear down their netifs right after).
fn stop(c: &mut HleCtx) -> Flow {
    c.env.console("wifi: esp_wifi_stop()");
    let w = &mut c.state.wifi;
    let mut events = Vec::new();
    if w.started {
        w.started = false;
        if let Some(i) = w.connected.take() {
            let ap = w.networks[i].clone();
            events.push((EV_STA_DISCONNECTED, w.disconnected_event(Some(&ap), REASON_ASSOC_LEAVE)));
        }
        if w.mode & 1 != 0 {
            events.push((EV_STA_STOP, vec![]));
        }
        if w.mode & 2 != 0 {
            events.push((EV_AP_STOP, vec![]));
            w.ap_client = None;
            w.ap_client_joined = false;
            w.ap_client_associated = false;
            w.rx.retain(|(ifx, _)| *ifx != 1);
        }
        w.connecting = false;
        // A connection attempt still under way ends here: its outcome (connected, or a
        // failure's DISCONNECTED) never comes, or it would reach the netif freed after this.
        w.events.retain(|e| !matches!(e.id, EV_STA_CONNECTED | EV_STA_DISCONNECTED | EV_AP_STACONNECTED));
    }
    let posted = !events.is_empty();
    post_then(c, events.into(), move |c| {
        let delay = c.syms.addr("vTaskDelay").unwrap_or(0);
        if !posted || delay == 0 {
            return Flow::Return(Some(ESP_OK));
        }
        // The real call blocks while the driver task stops, and the (higher priority) event
        // task handles STA_STOP meanwhile; callers free their netifs right after returning.
        Flow::Call { func: delay, args: vec![STOP_SETTLE_TICKS], then: Box::new(|_, _| Flow::Return(Some(ESP_OK))) }
    })
}

/// FreeRTOS ticks `esp_wifi_stop` blocks for after posting its events (1 kHz tick).
const STOP_SETTLE_TICKS: u32 = 20;

/// Post events from inside a hook (each via a guest call to `esp_event_post`), then
/// continue with `done`.
fn post_then(
    c: &mut HleCtx,
    mut events: std::collections::VecDeque<(u32, Vec<u8>)>,
    done: impl FnOnce(&mut HleCtx) -> Flow + Send + 'static,
) -> Flow {
    let Some((id, data)) = events.pop_front() else {
        return done(c);
    };
    c.env.console(&format!("wifi: event WIFI_EVENT {id} (sync)"));
    let base = c.mem.read_u32(sym(c, "WIFI_EVENT")).unwrap_or(0);
    let saved_sp = c.cpu.sp();
    let len = data.len() as u32;
    let ptr = if len > 0 {
        let p = stack_alloc(c, len.max(16));
        c.mem.write_bytes(p, &data);
        p
    } else {
        0
    };
    Flow::Call {
        func: sym(c, "esp_event_post"),
        args: vec![base, id, ptr, len, 0xffff_ffff],
        then: Box::new(move |c, _| {
            c.cpu.set_sp(saved_sp);
            post_then(c, events, done)
        }),
    }
}

fn set_config(c: &mut HleCtx) -> Flow {
    let (ifx, p) = (c.cpu.arg(0), c.cpu.arg(1));
    let Some(data) = c.mem.read_bytes(p, c.state.wifi.abi.config_size) else {
        return Flow::Return(Some(ESP_ERR_INVALID_ARG));
    };
    let w = &mut c.state.wifi;
    match ifx {
        0 => w.sta_config.copy_from_slice(&data),
        1 => w.ap_config.copy_from_slice(&data),
        _ => return Flow::Return(Some(ESP_ERR_INVALID_ARG)),
    }
    Flow::Return(Some(ESP_OK))
}

fn get_config(c: &mut HleCtx) -> Flow {
    let (ifx, p) = (c.cpu.arg(0), c.cpu.arg(1));
    let data = match ifx {
        0 => c.state.wifi.sta_config.clone(),
        1 => c.state.wifi.ap_config.clone(),
        _ => return Flow::Return(Some(ESP_ERR_INVALID_ARG)),
    };
    c.mem.write_bytes(p, &data);
    Flow::Return(Some(ESP_OK))
}

fn connect(c: &mut HleCtx) -> Flow {
    if !c.state.wifi.initialized {
        return Flow::Return(Some(ESP_ERR_WIFI_NOT_INIT));
    }
    let now = c.env.now_ns();
    let w = &mut c.state.wifi;
    if !w.started {
        // like the real driver (initialized but stopped)
        return Flow::Return(Some(ESP_ERR_WIFI_NOT_STARTED));
    }
    if w.mode & 1 == 0 {
        return Flow::Return(Some(ESP_ERR_WIFI_MODE));
    }
    if w.connected.is_none() && !w.connecting {
        let ssid = w.sta_ssid();
        let eap = match (&w.eap.enabled, w.eap.username.as_ref().or(w.eap.identity.as_ref())) {
            (true, Some(user)) => format!(" (WPA2-Enterprise as \"{user}\")"),
            (true, None) => " (WPA2-Enterprise, no identity)".into(),
            (false, _) => String::new(),
        };
        c.env.console(&format!("wifi: connecting to \"{ssid}\"{eap}"));
        w.start_connect(now);
    }
    Flow::Return(Some(ESP_OK))
}

fn disconnect(c: &mut HleCtx) -> Flow {
    if !c.state.wifi.initialized {
        return Flow::Return(Some(ESP_ERR_WIFI_NOT_INIT));
    }
    let now = c.env.now_ns();
    let w = &mut c.state.wifi;
    if !w.started {
        return Flow::Return(Some(ESP_ERR_WIFI_NOT_STARTED));
    }
    w.events.retain(|e| e.id != EV_STA_CONNECTED);
    w.connecting = false;
    if let Some(i) = w.connected {
        let ap = w.networks[i].clone();
        let d = w.disconnected_event(Some(&ap), REASON_ASSOC_LEAVE);
        w.post(now + MS, EV_STA_DISCONNECTED, d);
    }
    Flow::Return(Some(ESP_OK))
}

fn scan_start(c: &mut HleCtx) -> Flow {
    if !c.state.wifi.initialized {
        return Flow::Return(Some(ESP_ERR_WIFI_NOT_INIT));
    }
    let now = c.env.now_ns();
    let w = &mut c.state.wifi;
    w.scan_results = if w.available { w.networks.iter().filter(|a| w.visible(a)).cloned().collect() } else { vec![] };
    let mut d = vec![0u8; 8];
    d[4] = w.scan_results.len() as u8;
    w.post(now + 1200 * MS, EV_SCAN_DONE, d);
    Flow::Return(Some(ESP_OK))
}

fn scan_get_ap_num(c: &mut HleCtx) -> Flow {
    let p = c.cpu.arg(0);
    let n = c.state.wifi.scan_results.len() as u16;
    c.mem.write_bytes(p, &n.to_le_bytes());
    Flow::Return(Some(ESP_OK))
}

fn scan_get_ap_records(c: &mut HleCtx) -> Flow {
    let (pn, precs) = (c.cpu.arg(0), c.cpu.arg(1));
    let max = c.mem.read_bytes(pn, 2).map(|b| u16::from_le_bytes([b[0], b[1]])).unwrap_or(0) as usize;
    let results = std::mem::take(&mut c.state.wifi.scan_results);
    let n = results.len().min(max);
    for (i, ap) in results.iter().take(n).enumerate() {
        let idx = c.state.wifi.networks.iter().position(|a| a.ssid == ap.ssid).unwrap_or(i);
        let rec = c.state.wifi.ap_record(ap, idx);
        c.mem.write_bytes(precs + (i * rec.len()) as u32, &rec);
    }
    c.mem.write_bytes(pn, &(n as u16).to_le_bytes());
    Flow::Return(Some(ESP_OK))
}

fn sta_get_ap_info(c: &mut HleCtx) -> Flow {
    let p = c.cpu.arg(0);
    let w = &c.state.wifi;
    match w.connected {
        Some(i) => {
            let rec = w.ap_record(&w.networks[i], i);
            c.mem.write_bytes(p, &rec);
            Flow::Return(Some(ESP_OK))
        }
        None => Flow::Return(Some(ESP_ERR_WIFI_NOT_CONNECT)),
    }
}

fn ap_get_sta_list(c: &mut HleCtx) -> Flow {
    let p = c.cpu.arg(0);
    let n = c.state.wifi.abi.sta_list_entries;
    let mut list = vec![0u8; n * 12 + 4];
    if c.state.wifi.ap_client_joined {
        list[..6].copy_from_slice(&[0x02, 0, 0, 0, 0, 0x99]);
        list[6] = (-40i8) as u8;
        list[8] = 0b111;
        list[n * 12] = 1;
    }
    c.mem.write_bytes(p, &list);
    Flow::Return(Some(ESP_OK))
}

fn get_mac(c: &mut HleCtx) -> Flow {
    let (ifx, p) = (c.cpu.arg(0), c.cpu.arg(1));
    let mac = if ifx == 1 { c.state.wifi.ap_mac() } else { c.state.wifi.sta_mac() };
    c.mem.write_bytes(p, &mac);
    Flow::Return(Some(ESP_OK))
}

fn get_channel(c: &mut HleCtx) -> Flow {
    let (pch, psec) = (c.cpu.arg(0), c.cpu.arg(1));
    let w = &c.state.wifi;
    let ch = w.connected.map(|i| w.networks[i].channel).unwrap_or(1);
    c.mem.write_bytes(pch, &[ch]);
    if psec != 0 {
        c.mem.write_u32(psec, 0);
    }
    Flow::Return(Some(ESP_OK))
}

fn reg_rxcb(c: &mut HleCtx) -> Flow {
    let (ifx, f) = (c.cpu.arg(0) as usize, c.cpu.arg(1));
    if ifx < 2 {
        c.state.wifi.rxcb[ifx] = f;
    }
    Flow::Return(Some(ESP_OK))
}

fn internal_tx(c: &mut HleCtx) -> Flow {
    let (ifx, buf, len) = (c.cpu.arg(0) as usize, c.cpu.arg(1), c.cpu.arg(2) & 0xffff);
    if let Some(frame) = c.mem.read_bytes(buf, len as usize) {
        c.state.wifi.tx(ifx, &frame);
    }
    Flow::Return(Some(ESP_OK))
}

/// Our rx buffers come from the guest heap: release them with free().
fn free_rx_buffer(c: &mut HleCtx) -> Flow {
    let eb = c.cpu.arg(0);
    if eb == 0 {
        return Flow::Return(None);
    }
    Flow::Call { func: sym(c, "free"), args: vec![eb], then: Box::new(|_, _| Flow::Return(None)) }
}

// ---- WPA2-Enterprise ----------------------------------------------------------------------------

fn eap_enable(c: &mut HleCtx) -> Flow {
    c.state.wifi.eap.enabled = true;
    Flow::Return(Some(ESP_OK))
}

fn eap_disable(c: &mut HleCtx) -> Flow {
    c.state.wifi.eap.enabled = false;
    Flow::Return(Some(ESP_OK))
}

/// `(const unsigned char *value, int len)`; like the supplicant, 1..=128 bytes (the IDF 5
/// password setter takes up to 128 too).
fn eap_value(c: &mut HleCtx) -> Result<String, u32> {
    let (p, len) = (c.cpu.arg(0), c.cpu.arg(1) as i32);
    if p == 0 || !(1..=128).contains(&len) {
        return Err(ESP_ERR_INVALID_ARG);
    }
    let bytes = c.mem.read_bytes(p, len as usize).ok_or(ESP_ERR_INVALID_ARG)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn eap_set(c: &mut HleCtx, field: fn(&mut Eap) -> &mut Option<String>) -> Flow {
    match eap_value(c) {
        Ok(v) => {
            *field(&mut c.state.wifi.eap) = Some(v);
            Flow::Return(Some(ESP_OK))
        }
        Err(e) => Flow::Return(Some(e)),
    }
}

fn eap_set_identity(c: &mut HleCtx) -> Flow {
    eap_set(c, |e| &mut e.identity)
}

fn eap_set_username(c: &mut HleCtx) -> Flow {
    eap_set(c, |e| &mut e.username)
}

fn eap_set_password(c: &mut HleCtx) -> Flow {
    eap_set(c, |e| &mut e.password)
}

fn eap_clear_identity(c: &mut HleCtx) -> Flow {
    c.state.wifi.eap.identity = None;
    Flow::Return(None)
}

fn eap_clear_username(c: &mut HleCtx) -> Flow {
    c.state.wifi.eap.username = None;
    Flow::Return(None)
}

fn eap_clear_password(c: &mut HleCtx) -> Flow {
    c.state.wifi.eap.password = None;
    Flow::Return(None)
}

// ---- the driver task -------------------------------------------------------------------------------

fn back_to_loop(c: &mut HleCtx, _ret: u32) -> Flow {
    c.cpu.set_pc(TASK_LOOP);
    Flow::Redirected
}

fn task_loop(c: &mut HleCtx) -> Flow {
    let now = c.env.now_ns();
    c.state.wifi.pump();

    // The host "browser client" joins the soft-AP shortly after it starts.
    let w = &mut c.state.wifi;
    if w.ap_client.is_some() && !w.ap_client_joined && !w.portal_client_away && w.mode & 2 != 0 {
        w.ap_client_joined = true;
        let mut d = vec![0u8; 8];
        d[..6].copy_from_slice(&[0x02, 0, 0, 0, 0, 0x99]);
        d[6] = 1;
        w.post(now + 1000 * MS, EV_AP_STACONNECTED, d);
    }

    if let Some(ev) = c.state.wifi.take_due_event(now) {
        return post_event(c, ev);
    }
    if let Some((ifx, frame)) = c.state.wifi.rx.pop_front() {
        let cb = c.state.wifi.rxcb[ifx];
        if cb != 0 {
            return deliver_frame(c, cb, frame);
        }
    }
    Flow::Call { func: sym(c, "vTaskDelay"), args: vec![1], then: Box::new(back_to_loop) }
}

fn post_event(c: &mut HleCtx, ev: PendingEvent) -> Flow {
    let base_ptr = sym(c, "WIFI_EVENT");
    let base = c.mem.read_u32(base_ptr).unwrap_or(0);
    let saved_sp = c.cpu.sp();
    let len = ev.data.len() as u32;
    let data = if len > 0 {
        let p = stack_alloc(c, len.max(16) + 16);
        c.mem.write_bytes(p, &ev.data);
        p
    } else {
        0
    };
    let name = match ev.id {
        EV_SCAN_DONE => "SCAN_DONE",
        EV_STA_START => "STA_START",
        EV_STA_STOP => "STA_STOP",
        EV_STA_CONNECTED => "STA_CONNECTED",
        EV_STA_DISCONNECTED => "STA_DISCONNECTED",
        EV_AP_START => "AP_START",
        EV_AP_STOP => "AP_STOP",
        EV_AP_STACONNECTED => "AP_STACONNECTED",
        EV_AP_STADISCONNECTED => "AP_STADISCONNECTED",
        _ => "?",
    };
    c.env.console(&format!("wifi: event WIFI_EVENT_{name}"));
    Flow::Call {
        func: sym(c, "esp_event_post"),
        args: vec![base, ev.id, data, len, 0xffff_ffff],
        then: Box::new(move |c, _| {
            c.cpu.set_sp(saved_sp);
            c.cpu.set_pc(TASK_LOOP);
            Flow::Redirected
        }),
    }
}

fn deliver_frame(c: &mut HleCtx, cb: u32, frame: Vec<u8>) -> Flow {
    let len = frame.len() as u32;
    Flow::Call {
        func: sym(c, "malloc"),
        args: vec![len],
        then: Box::new(move |c, buf| {
            if buf == 0 {
                log::warn!("wifi: guest out of memory, dropping rx frame");
                c.cpu.set_pc(TASK_LOOP);
                return Flow::Redirected;
            }
            c.mem.write_bytes(buf, &frame);
            c.state.wifi.stats.rx_frames += 1;
            Flow::Call { func: cb, args: vec![buf, len, buf], then: Box::new(back_to_loop) }
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn associated() -> WifiState {
        let mut w = WifiState::new([0x02, 0, 0, 0, 0, 1]);
        w.connected = Some(0);
        w
    }

    /// bb_epaper's busy wait: 20 ms light sleeps with a few microseconds awake in between.
    fn busy_wait(w: &mut WifiState, from: u64, for_ns: u64) -> u64 {
        let mut t = from;
        while t < from + for_ns {
            w.light_sleep_begins(t);
            t += 20 * MS;
            w.light_sleep_ends(t);
            t += 10_000;
        }
        t
    }

    fn beacon_timeouts(w: &WifiState) -> usize {
        w.events.iter().filter(|e| e.id == EV_STA_DISCONNECTED && e.data[39] == REASON_BEACON_TIMEOUT).count()
    }

    #[test]
    fn one_refresh_of_light_sleep_keeps_the_association() {
        let mut w = associated();
        busy_wait(&mut w, 0, 2500 * MS);
        assert!(w.is_connected());
        assert_eq!(beacon_timeouts(&w), 0);
    }

    #[test]
    fn a_color_refresh_of_light_sleep_keeps_the_association() {
        let mut w = associated();
        busy_wait(&mut w, 0, 35_000 * MS);
        assert!(w.is_connected());
    }

    #[test]
    fn light_sleep_past_the_limit_drops_the_association() {
        let mut w = associated();
        let end = busy_wait(&mut w, 0, 37_000 * MS);
        assert!(!w.is_connected());
        assert_eq!(beacon_timeouts(&w), 1);
        assert!(w.events[0].at_ns > LIGHT_SLEEP_LOSES_AP_NS && w.events[0].at_ns <= end + 100 * MS);
    }

    #[test]
    fn waking_long_enough_to_hear_a_beacon_restarts_the_count() {
        let mut w = associated();
        let mut t = 0;
        for _ in 0..60 {
            t = busy_wait(&mut w, t, 2500 * MS) + HEARS_BEACON_NS;
        }
        assert!(w.is_connected());
    }

    #[test]
    fn short_awake_windows_between_refreshes_do_not_restart_the_count() {
        let mut w = associated();
        let mut t = 0;
        for _ in 0..15 {
            t = busy_wait(&mut w, t, 2500 * MS) + 50 * MS;
        }
        assert!(!w.is_connected());
    }

    #[test]
    fn reassociating_restarts_the_count() {
        let mut w = associated();
        let t = busy_wait(&mut w, 0, 30_000 * MS);
        w.post(t, EV_STA_CONNECTED, w.connected_event(&w.networks[0].clone(), 0));
        assert!(w.take_due_event(t).is_some());
        busy_wait(&mut w, t, 30_000 * MS);
        assert!(w.is_connected());
    }

    fn corp(enterprise: sim_api::Enterprise) -> WifiState {
        let mut w = WifiState::new([2, 0, 0, 0, 0, 1]);
        let mut n = sim_api::WifiNetwork::new("Corp");
        n.enterprise = Some(enterprise);
        w.set_networks(&[n, sim_api::WifiNetwork::new("Home")], 0);
        w
    }

    fn eap(identity: Option<&str>, username: Option<&str>, password: Option<&str>) -> Eap {
        Eap {
            enabled: true,
            identity: identity.map(Into::into),
            username: username.map(Into::into),
            password: password.map(Into::into),
        }
    }

    #[test]
    fn enterprise_aps_scan_as_wpa2_enterprise() {
        let w = corp(sim_api::Enterprise::default());
        assert_eq!(w.networks[0].authmode, AUTH_WPA2_ENTERPRISE);
        assert_eq!(w.ap_record(&w.networks[0], 0)[48], AUTH_WPA2_ENTERPRISE as u8);
        assert_eq!(w.networks[1].authmode, 3);
    }

    #[test]
    fn eap_credentials_decide_the_join() {
        let alice = sim_api::Enterprise { username: Some("alice".into()), password: Some("s3cret".into()) };
        let mut w = corp(alice);
        let ap = w.networks[0].clone();
        // Not configured for EAP: a PSK station.
        assert_eq!(w.eap_outcome(&ap), Err(REASON_NO_AP_FOUND));
        w.eap = eap(Some("alice"), None, Some("s3cret"));
        assert_eq!(w.eap_outcome(&ap), Ok(()), "username falls back to the identity");
        w.eap = eap(Some("anonymous"), Some("alice"), Some("s3cret"));
        assert_eq!(w.eap_outcome(&ap), Ok(()));
        w.eap = eap(Some("alice"), None, Some("wrong"));
        assert_eq!(w.eap_outcome(&ap), Err(REASON_802_1X_AUTH_FAILED));
        w.eap = eap(Some("bob"), None, Some("s3cret"));
        assert_eq!(w.eap_outcome(&ap), Err(REASON_802_1X_AUTH_FAILED));
        w.eap = eap(None, Some("alice"), Some("s3cret"));
        assert_eq!(w.eap_outcome(&ap), Err(REASON_802_1X_AUTH_FAILED), "no identity");

        let any = corp(sim_api::Enterprise::default()).networks[0].clone();
        w.eap = eap(Some("anyone"), None, Some("x"));
        assert_eq!(w.eap_outcome(&any), Ok(()));
        w.eap = eap(Some("anyone"), None, Some(sim_api::FAIL_PASSWORD));
        assert_eq!(w.eap_outcome(&any), Err(REASON_802_1X_AUTH_FAILED));
    }

    #[test]
    fn join_posts_the_outcome() {
        let mut w = corp(sim_api::Enterprise::default());
        w.sta_config[..4].copy_from_slice(b"Corp");
        w.eap = eap(Some("alice"), None, Some(sim_api::FAIL_PASSWORD));
        w.start_connect(0);
        let e = w.take_due_event(10_000 * MS).unwrap();
        assert_eq!((e.id, e.data[39]), (EV_STA_DISCONNECTED, REASON_802_1X_AUTH_FAILED));

        w.eap.password = Some("ok".into());
        w.start_connect(0);
        assert_eq!(w.take_due_event(10_000 * MS).unwrap().id, EV_STA_CONNECTED);
        assert_eq!(w.connected, Some(0));

        // Still in 802.1X mode, a PSK network can't be joined.
        w.connected = None;
        w.sta_config[..4].copy_from_slice(b"Home");
        w.start_connect(0);
        let e = w.take_due_event(10_000 * MS).unwrap();
        assert_eq!((e.id, e.data[39]), (EV_STA_DISCONNECTED, REASON_NO_AP_FOUND));
        w.eap.enabled = false;
        w.start_connect(0);
        assert_eq!(w.take_due_event(10_000 * MS).unwrap().id, EV_STA_CONNECTED);
    }
}
