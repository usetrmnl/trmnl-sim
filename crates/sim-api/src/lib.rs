//! The contract between the emulator thread and front-ends (GUI, headless CLI).
//! Front-ends only see this module; they never touch the machine directly.

mod preferences;
pub use preferences::*;

mod bluetooth;
pub use bluetooth::*;

mod debug;
pub use debug::*;

mod framed;
pub use framed::*;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crossbeam_channel::{Receiver, Sender};
use parking_lot::Mutex;

/// What the viewer sees on the e-paper: per-pixel darkness 0 (white) ..= 255 (black).
#[derive(Clone)]
pub struct Frame {
    pub width: usize,
    pub height: usize,
    /// Darkness per pixel: 0 = paper, 255 = full ink.
    pub pixels: Vec<u8>,
    /// Color panels: what a viewer sees, RGB888 per pixel. `None` on grayscale panels,
    /// whose color follows from `pixels`.
    pub rgb: Option<Vec<u8>>,
    /// Bumped whenever `pixels` changes.
    pub generation: u64,
}

impl Frame {
    pub fn new(width: usize, height: usize) -> Self {
        Frame { width, height, pixels: vec![0; width * height], rgb: None, generation: 0 }
    }

    pub fn is_color(&self) -> bool {
        self.rgb.is_some()
    }

    /// A region as seen by a viewer: gray (1 byte/pixel, 0 = black, 255 = paper) or,
    /// on color panels, RGB (3 bytes/pixel). Returns (width, height, channels, data).
    pub fn viewer(&self, crop: Option<(usize, usize, usize, usize)>) -> (usize, usize, usize, Vec<u8>) {
        let (x0, y0, w, h) = crop.unwrap_or((0, 0, self.width, self.height));
        let (x0, y0) = (x0.min(self.width), y0.min(self.height));
        let (w, h) = (w.min(self.width - x0), h.min(self.height - y0));
        let ch = if self.rgb.is_some() { 3 } else { 1 };
        let mut out = Vec::with_capacity(w * h * ch);
        for y in y0..y0 + h {
            let row = y * self.width + x0;
            match &self.rgb {
                Some(rgb) => out.extend_from_slice(&rgb[row * 3..(row + w) * 3]),
                None => out.extend(self.pixels[row..row + w].iter().map(|d| 255 - d)),
            }
        }
        (w, h, ch, out)
    }
}

pub type SharedFrame = Arc<Mutex<Frame>>;

/// A swipe or flick along the TRMNL X touch bar, towards "next" (right) or "back".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliderGesture {
    SwipeNext,
    SwipeBack,
    FlickNext,
    FlickBack,
}

impl SliderGesture {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "swipe_next" => SliderGesture::SwipeNext,
            "swipe_back" => SliderGesture::SwipeBack,
            "flick_next" => SliderGesture::FlickNext,
            "flick_back" => SliderGesture::FlickBack,
            _ => return None,
        })
    }
}

/// A zone of a capacitive touch bar (TRMNL X).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchZone {
    Left,
    Center,
    Right,
}

impl TouchZone {
    pub fn bit(self) -> u8 {
        match self {
            TouchZone::Left => 1,
            TouchZone::Center => 2,
            TouchZone::Right => 4,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            TouchZone::Left => "left",
            TouchZone::Center => "center",
            TouchZone::Right => "right",
        }
    }

    pub fn parse(s: &str) -> Option<TouchZone> {
        match s {
            "left" => Some(TouchZone::Left),
            "center" | "centre" | "middle" => Some(TouchZone::Center),
            "right" => Some(TouchZone::Right),
            _ => None,
        }
    }
}

/// What the simulated board has, so front-ends only offer relevant controls.
#[derive(Debug, Clone, Default)]
pub struct BoardInfo {
    pub name: String,
    pub has_button: bool,
    pub has_touchbar: bool,
    pub has_dock: bool,
    pub has_5ghz: bool,
    /// The panel's refresh flashes can be switched off (`Command::SetRefreshFlashing`).
    pub has_refresh_flashing: bool,
    /// A fuel gauge on I2C (TRMNL X: BQ27427 at 0x55) that `Faults::i2c_absent` can remove.
    pub has_fuel_gauge: bool,
    /// An accelerometer (TRMNL X: BMA530 at 0x18) that reads the device's [`Pose`].
    pub has_accelerometer: bool,
    /// The same bezel on all four sides (TRMNL Frame) instead of a chin below the screen.
    pub even_bezel: bool,
    /// The body's color as the device ships (front-ends may offer the others).
    pub default_bezel: Bezel,
    /// Buttons besides the main one (`has_button`), by name: `Command::ExtraButton` index
    /// 0, 1, ... (TRMNL Frame: BTN3 on GPIO4 and BTN4 on GPIO1, which only wake the device).
    pub extra_buttons: Vec<String>,
    /// A status LED, whose color is `Status::led`.
    pub has_led: bool,
    /// A microSD card slot (`Command::SdCard`, `Status::sd_card`).
    pub has_sd_slot: bool,
}

/// A file or directory on the SD card, with its path from the root ("/images/a.png").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdFile {
    pub path: String,
    pub size: u64,
    pub dir: bool,
}

/// The SD card slot (boards with `BoardInfo::has_sd_slot`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SdCardStatus {
    pub inserted: bool,
    /// The card's capacity.
    pub bytes: u64,
    /// Blocks the firmware read and wrote since the card went in.
    pub reads: u64,
    pub writes: u64,
}

/// Host-side SD card operations (`Command::SdCard`). File operations work on the card's
/// FAT file system from outside, like a card reader: the firmware's own cached view of it
/// may not notice changes made while it has the card mounted.
#[derive(Debug, Clone)]
pub enum SdCardOperation {
    /// Insert a new card of this many bytes, formatted (an MBR, one FAT partition).
    InsertBlank {
        bytes: u64,
    },
    /// Insert a card holding this raw image (a copy: the file isn't changed).
    InsertImage(std::path::PathBuf),
    /// Insert a new formatted card (at least `bytes`, bigger if needed) with a copy of this
    /// host directory's files and directories.
    InsertDir {
        dir: std::path::PathBuf,
        bytes: u64,
    },
    Eject,
    List,
    ReadFile(String),
    /// Create or replace a file (and its directories).
    WriteFile(String, Vec<u8>),
    /// Delete a file or an empty directory.
    Remove(String),
    /// Write the whole card to a raw image file.
    Export(std::path::PathBuf),
}

#[derive(Debug, Clone)]
pub enum SdCardReply {
    Done,
    Files(Vec<SdFile>),
    Data(Vec<u8>),
}

impl BoardInfo {
    pub fn body_shape(&self) -> BodyShape {
        if self.has_touchbar {
            BodyShape::TouchBar
        } else if self.even_bezel {
            BodyShape::Even
        } else {
            BodyShape::Chin
        }
    }
}

/// How the device is held, for its accelerometer (`Command::SetPose`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pose {
    /// Turn of the device in its own plane, in degrees: 0 is landscape as shipped, and
    /// 90/180/270 are the poses the TRMNL X firmware draws at bb_epaper rotation
    /// 90/180/270 (portrait_upright, landscape_left, portrait_upside_down).
    pub rotation_deg: f32,
    /// Lean back from standing upright, in degrees: 90 is lying flat on its back.
    pub tilt_deg: f32,
}

impl Default for Pose {
    /// Standing in landscape on its stand.
    fn default() -> Self {
        Pose { rotation_deg: 0.0, tilt_deg: 15.0 }
    }
}

impl Pose {
    /// Named poses, by the firmware's orientation names (accelerometer.cpp
    /// `bma530_orientation_to_string`), plus `flat`.
    pub const NAMES: &[&str] =
        &["landscape_right", "portrait_upright", "landscape_left", "portrait_upside_down", "flat"];

    pub fn named(name: &str) -> Option<Self> {
        let rotation_deg = match name {
            "landscape_right" => 0.0,
            "portrait_upright" => 90.0,
            "landscape_left" => 180.0,
            "portrait_upside_down" => 270.0,
            "flat" => return Some(Pose { rotation_deg: 0.0, tilt_deg: 90.0 }),
            _ => return None,
        };
        Some(Pose { rotation_deg, ..Pose::default() })
    }

    /// The firmware's name for the pose's quadrant, or `flat` when it lies too flat for
    /// the firmware to trust the rotation (tilt past ~52°, its BMA530 theta threshold).
    pub fn name(&self) -> &'static str {
        if self.tilt_deg.abs() > 52.0 {
            return "flat";
        }
        Self::NAMES[self.quarter_turns() as usize]
    }

    /// The rotation to the nearest quarter turn, 0..=3 (the firmware's quadrants).
    pub fn quarter_turns(&self) -> u8 {
        ((self.rotation_deg.rem_euclid(360.0) + 45.0) / 90.0) as u8 % 4
    }
}

// ---- faults -------------------------------------------------------------------------------------

/// An access point in range of the device's own WiFi radio (`Command::SetWifiNetworks`,
/// `--wifi-networks`). The TRMNL X's 5 GHz modem sees its own, fixed networks.
#[derive(Debug, Clone, PartialEq)]
pub struct WifiNetwork {
    pub ssid: String,
    /// None: any password is accepted, except [`FAIL_PASSWORD`].
    pub password: Option<String>,
    pub rssi: i8,
    pub channel: u8,
    /// No encryption (otherwise WPA2-PSK, or WPA2-Enterprise with `enterprise`).
    pub open: bool,
    /// Whether joining it actually gets you online.
    pub internet: bool,
    /// WPA2-Enterprise (802.1X/EAP) instead of a pre-shared key: the credentials its
    /// RADIUS server accepts. `password` is then unused.
    pub enterprise: Option<Enterprise>,
}

impl WifiNetwork {
    pub fn new(ssid: &str) -> Self {
        WifiNetwork {
            ssid: ssid.into(),
            password: None,
            rssi: -54,
            channel: 6,
            open: false,
            internet: true,
            enterprise: None,
        }
    }
}

/// A USB Ethernet adapter (RTL8153, CDC-ECM) on an ESP32-S3's USB port, as the control API and
/// `--ethernet` set it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EthernetAdapter {
    /// In the USB port.
    pub plugged: bool,
    /// A cable to a live network is in the adapter's jack.
    pub link: bool,
    /// The network's DHCP server answers (without it the device gets link but no address).
    pub dhcp: bool,
}

impl Default for EthernetAdapter {
    /// Not plugged in; plugging it in gives link and DHCP unless said otherwise.
    fn default() -> Self {
        EthernetAdapter { plugged: false, link: true, dhcp: true }
    }
}

/// The adapter and what the firmware did with it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EthernetStatus {
    pub adapter: EthernetAdapter,
    /// The host enumerated the adapter and enabled its CDC-ECM data interface.
    pub active: bool,
    /// The address the network's DHCP server gave the device.
    pub ip: Option<String>,
    /// Ethernet frames the device sent and received.
    pub tx_frames: u64,
    pub rx_frames: u64,
}

/// The EAP credentials a WPA2-Enterprise network accepts (the inner, phase 2 ones a
/// PEAP/TTLS server checks; the outer identity may be anonymous).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Enterprise {
    /// None: any username is accepted, except [`FAIL_PASSWORD`].
    pub username: Option<String>,
    /// None: any password is accepted, except [`FAIL_PASSWORD`].
    pub password: Option<String>,
}

impl Enterprise {
    /// Whether the server accepts this username and password.
    pub fn accepts(&self, username: &str, password: &str) -> bool {
        password_accepted(self.username.as_deref(), username) && password_accepted(self.password.as_deref(), password)
    }
}

/// The password that an access point which takes any password rejects, so a wrong password
/// can be tried from the setup portal (or the device) without reconfiguring the networks.
pub const FAIL_PASSWORD: &str = "fail";

/// Whether an access point with `password` (None: any) accepts `given`.
pub fn password_accepted(password: Option<&str>, given: &str) -> bool {
    match password {
        Some(p) => p == given,
        None => given != FAIL_PASSWORD,
    }
}

/// The PlatformIO environment named in a firmware file name, as `-<env>` followed by the end of
/// the name, `.` or `-` (the firmware's versioned copies: `FW1.8.17-trmnl.bin`,
/// `FW1.8.17-TRMNL_X-ota.bin`). The longest of `envs` that fits wins.
pub fn env_in_file_name<'a>(name: &str, envs: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    envs.into_iter()
        .filter(|env| {
            name.match_indices(&format!("-{env}"))
                .any(|(i, m)| name[i + m.len()..].chars().next().is_none_or(|c| c == '.' || c == '-'))
        })
        .max_by_key(|env| env.len())
}

/// Faults injected into the simulated device on demand (`Command::SetFaults`). All off by
/// default; each field is independent.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Faults {
    pub net: NetFaults,
    /// Cut power when the firmware does a matching flash program/erase (one-shot: cleared
    /// once it fires).
    pub power_loss: Option<PowerLoss>,
    /// 7-bit I2C addresses whose device is gone: every transfer to them NACKs.
    pub i2c_absent: Vec<u8>,
    /// The display never finishes: UC8179 BUSY held low (OG/BWRY); on the TRMNL X, whose
    /// parallel panel has no BUSY line, the PMIC never reports power good.
    pub panel_busy_stuck: bool,
    /// The TRMNL X PMIC reports power good this long after each power-up instead of ~1 ms
    /// (a slow board that still works).
    pub panel_power_good_delay_ms: Option<u64>,
    /// The TRMNL X modem stops answering AT commands (input is ignored; the ROM loader
    /// still works).
    pub modem_unresponsive: bool,
    /// The TRMNL X modem answers ERROR to AT commands starting with one of these
    /// (e.g. "AT+CWMODE").
    pub modem_at_errors: Vec<String>,
    /// The TRMNL X modem reports this firmware version (`AT+FWVER?`) whatever was flashed.
    pub modem_fw_version: Option<String>,
    /// Flashing the TRMNL X modem fails once this many bytes of an image are written (the
    /// ROM loader answers FLASH_DATA with an error); the flash is left half written.
    pub modem_flash_fail_after: Option<u64>,
    /// The TRMNL X touch controller (IQS323) misbehaves.
    pub touch_bar: Option<TouchBarFault>,
    /// A TRMNL X touch bar pad drifts off its baseline and taps itself, until the IQS323 is
    /// reset or re-tuned (as the firmware's full init does).
    pub touch_bar_drift: Option<TouchBarDrift>,
    /// The TRMNL X fuel gauge (BQ27427) has a power-on reset, once, when the fault is set
    /// (as when the battery is disconnected): its data memory is back to factory defaults
    /// and it reports ITPOR.
    pub gauge_reset: bool,
    /// The ESP32-C3's die temperature (°C) as its on-chip sensor reads it, instead of 25 °C
    /// (e.g. a board that overheats under load).
    pub chip_temp_c: Option<f32>,
    /// The SD card refuses writes (as a card whose TMP_WRITE_PROTECT is set does).
    pub sd_write_protected: bool,
    /// The SD card stops answering: MISO stays high, as with a dead card.
    pub sd_unresponsive: bool,
    /// No USB host on the ESP32-S3's USB serial/JTAG port (a battery or a charger-only dock):
    /// it sees no start-of-frame, so the firmware reads the port as unplugged.
    pub usb_host_absent: bool,
}

/// How the IQS323 misbehaves (`Faults::touch_bar`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchBarFault {
    /// It resets on its own (brown-out), once, when the fault is set: its configuration is
    /// lost and it reports SHOW_RESET.
    Reset,
    /// Its I2C interface locks up: the lock-up check register no longer reads 0xEE.
    Lockup,
    /// Auto-tuning (ATI) fails: SYSTEM_STATUS reports ATI_ERROR until the next re-ATI.
    AtiError,
}

/// A drifting touch bar pad (`Faults::touch_bar_drift`): once set, the pad reads below its
/// long-term average and reports a touch of `touch_ms` every `every_ms`, the first `every_ms`
/// after the fault is set. A reset or re-ATI recalibrates it away; it comes back only when the
/// fault is set again with other values, or cleared and set again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TouchBarDrift {
    /// 0 = left (CH0), 1 = middle (CH1), 2 = right (CH2).
    pub zone: u8,
    pub every_ms: u32,
    pub touch_ms: u32,
}

impl TouchBarFault {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "reset" => TouchBarFault::Reset,
            "lockup" => TouchBarFault::Lockup,
            "ati_error" => TouchBarFault::AtiError,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            TouchBarFault::Reset => "reset",
            TouchBarFault::Lockup => "lockup",
            TouchBarFault::AtiError => "ati_error",
        }
    }
}

impl Faults {
    pub fn is_empty(&self) -> bool {
        *self == Faults::default()
    }

    /// One line for logs, e.g. "latency 300 ms, DNS servfail, power loss at program #1 in nvs".
    pub fn summary(&self) -> String {
        let n = &self.net;
        let mut v = Vec::new();
        if n.latency_ms > 0 {
            v.push(format!("latency {} ms", n.latency_ms));
        }
        if n.loss > 0.0 {
            v.push(format!("loss {:.0}%", n.loss * 100.0));
        }
        if let Some(b) = n.bandwidth_bps {
            v.push(format!("bandwidth {b} B/s"));
        }
        if let Some(d) = n.dns {
            v.push(format!("DNS {}", d.name()));
        }
        if n.no_internet {
            v.push("no internet".into());
        }
        if n.offline {
            v.push("offline".into());
        }
        if let Some(c) = n.tcp_cut {
            let port = c.port.map(|p| format!(" to port {p}")).unwrap_or_default();
            let how = if c.stall { "stall" } else { "reset" };
            v.push(format!("TCP {how} after {} bytes{port}", c.after_bytes));
        }
        if let Some(p) = &self.power_loss {
            let mut w = format!("power loss at {} #{}", p.op.name(), p.nth);
            if let Some(name) = &p.partition {
                w += &format!(" in {name}");
            }
            if let Some((a, b)) = p.range {
                w += &format!(" in {a:#x}..{b:#x}");
            }
            w += &format!(" (cut {})", p.cut.name());
            v.push(w);
        }
        if !self.i2c_absent.is_empty() {
            let a: Vec<String> = self.i2c_absent.iter().map(|a| format!("{a:#04x}")).collect();
            v.push(format!("I2C absent {}", a.join(" ")));
        }
        if self.panel_busy_stuck {
            v.push("panel busy stuck".into());
        }
        if let Some(ms) = self.panel_power_good_delay_ms {
            v.push(format!("panel power good after {ms} ms"));
        }
        if !self.modem_at_errors.is_empty() {
            v.push(format!("modem ERROR for {}", self.modem_at_errors.join(", ")));
        }
        if let Some(ver) = &self.modem_fw_version {
            v.push(format!("modem reports firmware {ver}"));
        }
        if let Some(n) = self.modem_flash_fail_after {
            v.push(format!("modem flash fails after {n} bytes"));
        }
        if let Some(t) = self.touch_bar {
            v.push(format!("touch bar {}", t.name()));
        }
        if let Some(d) = self.touch_bar_drift {
            v.push(format!("touch bar pad {} taps itself every {} ms", d.zone, d.every_ms));
        }
        if self.modem_unresponsive {
            v.push("modem unresponsive".into());
        }
        if self.gauge_reset {
            v.push("fuel gauge reset".into());
        }
        if let Some(t) = self.chip_temp_c {
            v.push(format!("chip at {t} °C"));
        }
        if self.sd_write_protected {
            v.push("SD card write protected".into());
        }
        if self.sd_unresponsive {
            v.push("SD card unresponsive".into());
        }
        if self.usb_host_absent {
            v.push("no USB host".into());
        }
        if v.is_empty() { "none".into() } else { v.join(", ") }
    }
}

/// Network faults, applied to the S3/C3's own WiFi path (the `vnet` router) and, where
/// they make sense, to the TRMNL X modem's host-side HTTP requests.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NetFaults {
    /// Extra delay on every packet towards the device (so round trips grow by this much).
    pub latency_ms: u32,
    /// Probability (0..=1) of dropping each packet, in each direction.
    pub loss: f64,
    /// Link rate limit in bytes per second, each direction.
    pub bandwidth_bps: Option<u64>,
    pub dns: Option<DnsFault>,
    /// The access point works (association, DHCP) but nothing is routed beyond it: DNS goes
    /// unanswered and connections (even to the host, 10.0.2.2) time out.
    pub no_internet: bool,
    /// Only the host (10.0.2.2) is reachable, like `--offline`.
    pub offline: bool,
    pub tcp_cut: Option<TcpCut>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DnsFault {
    /// Answer SERVFAIL.
    ServFail,
    /// Answer NXDOMAIN (no such name).
    NxDomain,
    /// Answer NOERROR without addresses.
    Empty,
    /// Never answer.
    Timeout,
}

impl DnsFault {
    pub const ALL: [DnsFault; 4] = [DnsFault::ServFail, DnsFault::NxDomain, DnsFault::Empty, DnsFault::Timeout];

    pub fn name(self) -> &'static str {
        match self {
            DnsFault::ServFail => "servfail",
            DnsFault::NxDomain => "nxdomain",
            DnsFault::Empty => "empty",
            DnsFault::Timeout => "timeout",
        }
    }

    pub fn parse(s: &str) -> Option<DnsFault> {
        DnsFault::ALL.into_iter().find(|d| d.name().eq_ignore_ascii_case(s))
    }
}

/// Cut TCP connections (opened after the fault is set) once `after_bytes` of data went
/// towards the device on them. On the TRMNL X modem path, bytes of HTTP body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TcpCut {
    pub after_bytes: u64,
    /// Stall silently (the connection stays open, no more data) instead of sending a RST.
    pub stall: bool,
    /// Only connections to this destination port.
    pub port: Option<u16>,
}

/// Which flash operations a [`PowerLoss`] counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FlashOp {
    #[default]
    Any,
    Program,
    Erase,
}

impl FlashOp {
    pub fn name(self) -> &'static str {
        match self {
            FlashOp::Any => "any",
            FlashOp::Program => "program",
            FlashOp::Erase => "erase",
        }
    }

    pub fn parse(s: &str) -> Option<FlashOp> {
        [FlashOp::Any, FlashOp::Program, FlashOp::Erase].into_iter().find(|o| o.name() == s)
    }
}

/// How much of the operation that loses power gets done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CutPoint {
    /// Power fails as the operation starts: nothing changes.
    #[default]
    Before,
    /// Halfway: the first half of a page program lands, or the first half of an erase
    /// (a torn page / half-erased sector, as on real NOR flash).
    Torn,
    /// Right after the operation completed.
    After,
}

impl CutPoint {
    pub fn name(self) -> &'static str {
        match self {
            CutPoint::Before => "before",
            CutPoint::Torn => "torn",
            CutPoint::After => "after",
        }
    }

    pub fn parse(s: &str) -> Option<CutPoint> {
        [CutPoint::Before, CutPoint::Torn, CutPoint::After].into_iter().find(|c| c.name() == s)
    }
}

/// Cut power at the `nth` flash operation matching `op` and the address filters (a named
/// partition and/or a byte range; an operation matches if it overlaps them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerLoss {
    pub op: FlashOp,
    /// Partition label from the partition table, e.g. "nvs", "otadata", "app1", "spiffs".
    pub partition: Option<String>,
    /// Flash byte range `[start, end)`.
    pub range: Option<(u32, u32)>,
    /// 1 = the first matching operation (counted from when the fault is set).
    pub nth: u32,
    pub cut: CutPoint,
}

impl Default for PowerLoss {
    fn default() -> Self {
        PowerLoss { op: FlashOp::Any, partition: None, range: None, nth: 1, cut: CutPoint::Before }
    }
}

/// A partition table entry, for front-ends (`Status::partitions`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionInfo {
    pub label: String,
    /// 0 = app, 1 = data.
    pub kind: u8,
    pub subtype: u8,
    pub offset: u32,
    pub size: u32,
}

impl PartitionInfo {
    /// Look up a partition by label, or by the usual aliases (`ota_0`, `ota_1`, ... for the
    /// app slots, `littlefs` for the filesystem partition, `factory`).
    pub fn find<'a>(parts: &'a [PartitionInfo], name: &str) -> Option<&'a PartitionInfo> {
        if let Some(p) = parts.iter().find(|p| p.label.eq_ignore_ascii_case(name)) {
            return Some(p);
        }
        let (kind, subtype) = match name.to_ascii_lowercase().as_str() {
            "factory" => (0, 0),
            "littlefs" | "fat" => (1, 0x82),
            n => (0, 0x10 + n.strip_prefix("ota_")?.parse::<u8>().ok().filter(|&i| i < 16)?),
        };
        parts.iter().find(|p| p.kind == kind && p.subtype == subtype)
    }
}

/// A save point the emulator keeps in memory (see `Command::SavePoint`).
#[derive(Debug, Clone, PartialEq)]
pub struct SavePointInfo {
    /// Slot number, for `SavePointSource::Slot`.
    pub id: u32,
    pub label: String,
    /// Taken in deep sleep (restores into that sleep). Otherwise only non-volatile state
    /// was kept, and restoring powers the device on.
    pub deep_sleep: bool,
    /// Virtual time when it was taken.
    pub sim_time_ns: u64,
    /// Deep-sleep wake time (virtual ns), if a timer was armed.
    pub wake_at_ns: Option<u64>,
    /// The file it was saved to or loaded from.
    pub path: Option<PathBuf>,
    /// Compressed size in bytes.
    pub bytes: usize,
}

/// Where to restore a save point from.
#[derive(Debug, Clone, PartialEq)]
pub enum SavePointSource {
    /// An in-memory slot (`SavePointInfo::id`).
    Slot(u32),
    File(PathBuf),
}

/// Answer to a save point command: what was saved / restored, or why not.
pub type SavePointReply = Sender<Result<SavePointInfo, String>>;

/// Requests from the front-end to the emulator thread.
#[derive(Debug, Clone)]
pub enum Command {
    Bluetooth {
        operation: BluetoothOperation,
        reply: BluetoothReplySender,
    },
    /// The physical button is held down (true) or released (false).
    Button(bool),
    /// Change or read the SD card in the board's slot.
    SdCard {
        operation: SdCardOperation,
        reply: Sender<Result<SdCardReply, String>>,
    },
    /// One of the board's `BoardInfo::extra_buttons` is held down (true) or released.
    ExtraButton {
        index: usize,
        down: bool,
    },
    /// Press the button and release it after exactly this many milliseconds of
    /// virtual time (precise even when running faster or slower than real time).
    Press {
        ms: u64,
    },
    /// `count` presses of `ms` each, `gap_ms` apart (virtual time), e.g. a double click;
    /// counts as one press in `presses_done` once the last one is released.
    PressRepeat {
        ms: u64,
        gap_ms: u64,
        count: u32,
    },
    /// Tap a touch bar zone (finger down for `ms` of virtual time, default ~120 ms).
    Touch {
        zone: TouchZone,
        ms: u64,
    },
    /// Finger down on a touch bar zone (several zones may be held at once).
    TouchDown(TouchZone),
    /// Finger lifted from a touch bar zone.
    TouchUp(TouchZone),
    /// A swipe or flick along the touch bar (the IQS323 reports it only when the firmware
    /// enabled that gesture, i.e. in slide mode).
    Gesture(SliderGesture),
    /// Put the device on (true) or take it off (false) its magnetic dock.
    SetDocked(bool),
    /// Battery voltage in millivolts.
    SetBatteryMv(u32),
    /// Turn or tilt the device (what its accelerometer reads).
    SetPose(Pose),
    /// Plug a USB Ethernet adapter in or out of the ESP32-S3's USB port, or change its link.
    SetEthernet(EthernetAdapter),
    /// Bytes a USB host sends to the serial console (ESP32-S3 USB serial/JTAG).
    SerialInput(Vec<u8>),
    /// Show the black/white flashes of a (4-color) panel refresh (true, the default), or
    /// keep the old image until the new one appears (false). Refresh timing is unchanged.
    SetRefreshFlashing(bool),
    /// Press the reset button (chip reset, RTC memory and display kept).
    Reset,
    /// Remove and restore power: RTC memory is lost; flash and display are kept.
    PowerCycle,
    /// End a deep/light sleep now, as if its timer expired.
    WakeFromSleep,
    /// Enable/disable the simulated access point the device joins.
    SetWifiAvailable(bool),
    /// Replace the access points in range (the defaults: "TRMNL-Sim", any password,
    /// -54 dBm, and "Neighbors WiFi", password "hunter2hunter2", -81 dBm).
    SetWifiNetworks(Vec<WifiNetwork>),
    /// Whether the host's portal client joins the device's setup access point (true, the
    /// default). While it is joined the simulation keeps to wall-clock time, even in turbo
    /// mode, so a person can use the portal; without it an unattended portal (and its
    /// 15-minute timeout) runs ahead.
    SetPortalClient(bool),
    /// Run as fast as possible (true) or pace to wall-clock time (false).
    SetTurbo(bool),
    Pause(bool),
    /// Replace the set of injected faults.
    SetFaults(Faults),
    /// Write CPU state and board diagnostics to the console (as [sim] lines).
    DumpDebug,
    /// Take a save point into a new in-memory slot, and also write it to `path` if given.
    /// Full state in deep sleep; at other times only what survives a battery pull.
    SavePoint {
        label: Option<String>,
        path: Option<PathBuf>,
        reply: Option<SavePointReply>,
    },
    /// Replace the device with a save point (from a slot, or a file, which is also added
    /// as a slot). It must come from the same firmware build.
    RestoreSavePoint {
        from: SavePointSource,
        reply: Option<SavePointReply>,
    },
    /// Write the code coverage recorded so far as an lcov tracefile (to `path`, default
    /// the `--coverage` file), then forget it if `reset`. Needs `--coverage`.
    WriteCoverage {
        path: Option<std::path::PathBuf>,
        reset: bool,
        reply: Sender<Result<CoverageSummary, String>>,
    },
    /// Load an app ELF the device may boot after an OTA update (HLE needs its symbols);
    /// replies with the app's name.
    AddApp {
        elf: PathBuf,
        reply: Option<Sender<Result<String, String>>>,
    },
    /// Reply with the `--memcheck` report (JSON; `{"enabled": false}` when it's off).
    Memcheck(Sender<String>),
    /// Read committed NVS values from live flash without calling into the guest.
    ReadPreferences(Sender<PreferencesSnapshot>),
    /// Host-side NVS change; the runner accepts it only in deep sleep.
    ChangePreference {
        change: PreferenceChange,
        reply: Sender<Result<PreferencesSnapshot, String>>,
    },
    /// A debugger (the GDB stub) request.
    Debug {
        request: DebugRequest,
        reply: DebugReplySender,
    },
    Quit,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RunState {
    Running,
    Paused,
    /// Stopped by the debugger (breakpoint, step, interrupt...).
    Debugger,
    /// Waiting for an interrupt (FreeRTOS idle); still "awake".
    Idle,
    LightSleep {
        wake_at_ns: Option<u64>,
    },
    DeepSleep {
        wake_at_ns: Option<u64>,
    },
    /// The emulator stopped: CPU exception, unimplemented feature, etc.
    Halted(String),
}

#[derive(Debug, Clone)]
pub struct Status {
    pub bluetooth: BluetoothStatus,
    pub state: RunState,
    /// Virtual time since power-on, in nanoseconds.
    pub sim_time_ns: u64,
    /// Emulation speed in millions of guest instructions per second.
    pub mips: f64,
    /// Virtual time / wall time over the last second (1.0 = realtime).
    pub speed_ratio: f64,
    pub board: BoardInfo,
    pub battery_mv: u32,
    pub button_down: bool,
    /// `BoardInfo::extra_buttons` held down (bit n = button n).
    pub extra_buttons_down: u32,
    /// The status LED's color (boards with `has_led`; black when off).
    pub led: [u8; 3],
    /// The SD card slot (boards with `has_sd_slot`).
    pub sd_card: SdCardStatus,
    /// Touch bar zone currently touched, if any.
    pub touching: Option<TouchZone>,
    /// All touch bar zones currently held (bit 0 left, 1 center, 2 right).
    pub touch_mask: u8,
    pub docked: bool,
    /// How the device is held (boards with an accelerometer).
    pub pose: Pose,
    /// The battery is being charged (docked and not full).
    pub charging: bool,
    /// Number of completed `Command::Touch` taps.
    pub touches_done: u64,
    pub wifi_available: bool,
    pub wifi_connected: bool,
    pub ip: Option<String>,
    /// The USB Ethernet adapter (None: the chip has no USB host port).
    pub ethernet: Option<EthernetStatus>,
    /// Host URL of the device's captive portal while it runs its setup access point.
    pub portal_url: Option<String>,
    /// True while the e-paper panel reports BUSY (refreshing).
    pub display_busy: bool,
    pub display_refreshes: u64,
    pub boot_count: u32,
    /// Number of completed `Command::Press` presses.
    pub presses_done: u64,
    pub firmware: String,
    pub turbo: bool,
    /// In-memory save points, oldest first.
    pub savepoints: Vec<SavePointInfo>,
    /// Faults currently injected.
    pub faults: Faults,
    /// Times power was cut by a `Faults::power_loss` trigger.
    pub power_losses: u64,
    /// Flash page programs and erases since the simulator started.
    pub flash_programs: u64,
    pub flash_erases: u64,
    /// The flash's partition table.
    pub partitions: Vec<PartitionInfo>,
}

impl Default for Status {
    fn default() -> Self {
        Status {
            bluetooth: BluetoothStatus::default(),
            state: RunState::Running,
            sim_time_ns: 0,
            mips: 0.0,
            speed_ratio: 0.0,
            board: BoardInfo::default(),
            battery_mv: 4100,
            button_down: false,
            extra_buttons_down: 0,
            led: [0; 3],
            sd_card: SdCardStatus::default(),
            touching: None,
            touch_mask: 0,
            docked: false,
            pose: Pose::default(),
            charging: false,
            touches_done: 0,
            wifi_available: true,
            wifi_connected: false,
            ip: None,
            ethernet: None,
            portal_url: None,
            display_busy: false,
            display_refreshes: 0,
            boot_count: 0,
            presses_done: 0,
            firmware: String::new(),
            turbo: false,
            savepoints: Vec::new(),
            faults: Faults::default(),
            power_losses: 0,
            flash_programs: 0,
            flash_erases: 0,
            partitions: Vec::new(),
        }
    }
}

/// Totals of a written coverage report.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CoverageSummary {
    /// Where the lcov tracefile was written.
    pub path: String,
    pub files: u64,
    /// Source lines with code, and how many of them executed.
    pub lines_found: u64,
    pub lines_hit: u64,
    pub functions_found: u64,
    pub functions_hit: u64,
}

/// Serial console output, split into lines.
#[derive(Default)]
pub struct Console {
    pub lines: VecDeque<String>,
    partial: Vec<u8>,
    /// Total lines ever pushed (lets viewers detect new output cheaply).
    pub total: u64,
}

impl Console {
    /// Lines with absolute index >= `since` still in the buffer, as (index, line).
    pub fn lines_since(&self, since: u64) -> Vec<(u64, String)> {
        let first = self.total - self.lines.len() as u64;
        let start = since.max(first);
        self.lines
            .iter()
            .skip((start - first) as usize)
            .enumerate()
            .map(|(i, l)| (start + i as u64, l.clone()))
            .collect()
    }
}

impl Console {
    const MAX_LINES: usize = 20_000;

    pub fn push_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            match b {
                b'\n' => {
                    let line = String::from_utf8_lossy(&self.partial).trim_end_matches('\r').to_string();
                    self.partial.clear();
                    self.push_line(line);
                }
                _ => self.partial.push(b),
            }
        }
    }

    /// A line generated by the simulator itself (not the guest).
    pub fn push_sim(&mut self, msg: &str) {
        self.push_line(format!("[sim] {msg}"));
    }

    fn push_line(&mut self, line: String) {
        self.lines.push_back(line);
        self.total += 1;
        while self.lines.len() > Self::MAX_LINES {
            self.lines.pop_front();
        }
    }
}

/// Everything a front-end needs. Cheap to clone.
#[derive(Clone)]
pub struct SimHandle {
    pub frame: SharedFrame,
    pub console: Arc<Mutex<Console>>,
    pub status: Arc<Mutex<Status>>,
    pub commands: Sender<Command>,
    /// How many clients are blocked until the device does something (see [`SimHandle::waiting`]).
    pub waiters: Arc<AtomicUsize>,
}

impl SimHandle {
    pub fn send(&self, c: Command) {
        let _ = self.commands.send(c);
    }

    /// Hold the result while blocked until the device does something (a control API wait): whoever
    /// drives the device is then not about to act on it, so turbo needn't keep to wall-clock time
    /// for their sake (the setup portal waiting for its person).
    pub fn waiting(&self) -> Waiting {
        self.waiters.fetch_add(1, Ordering::Relaxed);
        Waiting(self.waiters.clone())
    }
}

/// See [`SimHandle::waiting`].
pub struct Waiting(Arc<AtomicUsize>);

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The emulator thread's side of the handle.
pub struct SimPorts {
    pub frame: SharedFrame,
    pub console: Arc<Mutex<Console>>,
    pub status: Arc<Mutex<Status>>,
    pub commands: Receiver<Command>,
    /// How many clients are blocked until the device does something (see [`SimHandle::waiting`]).
    pub waiters: Arc<AtomicUsize>,
}

pub fn channel(frame: SharedFrame) -> (SimHandle, SimPorts) {
    let (tx, rx) = crossbeam_channel::unbounded();
    let console = Arc::new(Mutex::new(Console::default()));
    let status = Arc::new(Mutex::new(Status::default()));
    let waiters = Arc::new(AtomicUsize::new(0));
    (
        SimHandle {
            frame: frame.clone(),
            console: console.clone(),
            status: status.clone(),
            commands: tx,
            waiters: waiters.clone(),
        },
        SimPorts { frame, console, status, commands: rx, waiters },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pose_names_follow_the_firmware_quadrants() {
        for &name in Pose::NAMES {
            assert_eq!(Pose::named(name).unwrap().name(), name);
        }
        let at = |rotation_deg, tilt_deg| Pose { rotation_deg, tilt_deg }.name();
        assert_eq!(at(-30.0, 0.0), "landscape_right");
        assert_eq!(at(44.0, 0.0), "landscape_right");
        assert_eq!(at(46.0, 0.0), "portrait_upright");
        assert_eq!(at(359.0, 0.0), "landscape_right");
        assert_eq!(at(180.0, 50.0), "landscape_left");
        assert_eq!(at(180.0, 55.0), "flat");
        assert_eq!(Pose::named("sideways"), None);
    }

    #[test]
    fn env_from_file_names() {
        let envs = ["trmnl", "trmnl_4clr", "TRMNL_X", "TRMNL_X_E1003", "xteink_x4", "xteink_x4_pwr_btn"];
        let env = |n| env_in_file_name(n, envs);
        assert_eq!(env("FW1.8.17-trmnl.bin"), Some("trmnl"));
        assert_eq!(env("FW1.8.17-trmnl_4clr.bin"), Some("trmnl_4clr"));
        assert_eq!(env("FW1.8.17-TRMNL_X-ota.bin"), Some("TRMNL_X"));
        assert_eq!(env("FW1.8.17-TRMNL_X_E1003.bin"), Some("TRMNL_X_E1003"));
        assert_eq!(env("FW1.8.17-xteink_x4_pwr_btn.bin"), Some("xteink_x4_pwr_btn"));
        assert_eq!(env("my-trmnl"), Some("trmnl"));
        // Not at a boundary, or not after a dash.
        assert_eq!(env("FW1.8.17-trmnlx.bin"), None);
        assert_eq!(env("trmnl.bin"), None);
        assert_eq!(env("merged_firmware.bin"), None);
    }

    #[test]
    fn fail_password_is_rejected_where_any_password_goes() {
        assert!(password_accepted(None, "anything"));
        assert!(!password_accepted(None, FAIL_PASSWORD));
        assert!(password_accepted(Some("fail"), "fail"));
        assert!(!password_accepted(Some("secret"), "wrong"));
    }

    #[test]
    fn enterprise_credentials() {
        let any = Enterprise::default();
        assert!(any.accepts("alice", "pw"));
        assert!(!any.accepts("alice", FAIL_PASSWORD));
        assert!(!any.accepts(FAIL_PASSWORD, "pw"));
        let alice = Enterprise { username: Some("alice".into()), password: Some("s3cret".into()) };
        assert!(alice.accepts("alice", "s3cret"));
        assert!(!alice.accepts("bob", "s3cret"));
        assert!(!alice.accepts("alice", "wrong"));
    }
}
