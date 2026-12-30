use anyhow::{Context, Result};
use chrono::{NaiveTime, Weekday};
use config::{Config, File};
use fancy_regex::Regex;
use serde::Deserialize;
use std::{
    collections::HashMap,
    fmt,
    path::Path,
    str::FromStr,
    sync::{OnceLock, RwLock},
};

const MAX_WINDOWS_COM_PORT: u16 = 128;

static DEVICE_PATH_MAP: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();

fn device_path_map() -> &'static RwLock<HashMap<String, String>> {
    DEVICE_PATH_MAP.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Record logical `com_port` -> OS serial `device_path` mappings for runtime opening.
pub fn register_device_paths(devices: &[Device]) {
    let mut map = device_path_map()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    map.clear();
    for dev in devices {
        if let Some(ref path) = dev.device_path {
            let trimmed = path.trim();
            if !trimmed.is_empty() {
                map.insert(dev.com_port.trim().to_ascii_uppercase(), trimmed.to_string());
            }
        }
    }
}

/// Resolve a logical port identifier (e.g. `COM1`) to its OS serial device path
/// (e.g. `/dev/ttyCH9344USB0` or `/dev/serial/by-path/...` on Linux, `COM1` on Windows).
pub fn resolve_serial_path(com_port: &str) -> String {
    let key = com_port.trim().to_ascii_uppercase();
    let map = device_path_map()
        .read()
        .unwrap_or_else(|e| e.into_inner());
    map.get(&key)
        .cloned()
        .unwrap_or_else(|| com_port.to_string())
}

pub const MMS_SEND_MODE_DIRECT: &str = "modem_direct_attachment_upload";
pub const MMS_SEND_MODE_HOST_STAGED: &str = "host_staged_attachment_upload";

pub fn normalize_mms_send_mode(value: Option<&str>) -> Option<&'static str> {
    match value.map(str::trim) {
        Some(MMS_SEND_MODE_DIRECT) => Some(MMS_SEND_MODE_DIRECT),
        Some(MMS_SEND_MODE_HOST_STAGED) => Some(MMS_SEND_MODE_HOST_STAGED),
        _ => None,
    }
}

pub fn resolve_mms_send_mode(
    profile_mode: Option<&str>,
    profile_source: Option<&str>,
    configured_default: &str,
) -> &'static str {
    if profile_source == Some("user") {
        if let Some(mode) = normalize_mms_send_mode(profile_mode) {
            return mode;
        }
    }

    normalize_mms_send_mode(Some(configured_default)).unwrap_or(MMS_SEND_MODE_DIRECT)
}

#[cfg(test)]
mod mms_send_mode_tests {
    use super::*;

    #[test]
    fn config_default_applies_until_user_saves_an_override() {
        assert_eq!(
            resolve_mms_send_mode(
                Some(MMS_SEND_MODE_DIRECT),
                None,
                MMS_SEND_MODE_HOST_STAGED,
            ),
            MMS_SEND_MODE_HOST_STAGED
        );
        assert_eq!(
            resolve_mms_send_mode(
                Some(MMS_SEND_MODE_DIRECT),
                Some("user"),
                MMS_SEND_MODE_HOST_STAGED,
            ),
            MMS_SEND_MODE_DIRECT
        );
        assert_eq!(
            resolve_mms_send_mode(
                Some(MMS_SEND_MODE_HOST_STAGED),
                Some("user"),
                MMS_SEND_MODE_DIRECT,
            ),
            MMS_SEND_MODE_HOST_STAGED
        );
    }

    #[test]
    fn ch9344_indices_map_one_to_one_with_windows_com_numbers() {
        assert_eq!(parse_ch9344_index("ttyCH9344USB0"), Some(0));
        assert_eq!(parse_ch9344_index("ttyCH9344USB27"), Some(27));
        assert_eq!(parse_ch9344_index("ttyCH9344USB31"), Some(31));
        assert_eq!(parse_ch9344_index("ttyUSB0"), None);

        let devices = devices_from_ch9344_indices(vec![27, 0, 31, 0]);
        assert_eq!(devices.len(), 3);
        assert_eq!(devices[0].com_port, "COM1");
        assert_eq!(devices[0].device_path.as_deref(), Some("/dev/ttyCH9344USB0"));
        assert_eq!(devices[1].com_port, "COM28");
        assert_eq!(devices[1].device_path.as_deref(), Some("/dev/ttyCH9344USB27"));
        assert_eq!(devices[2].com_port, "COM32");
        assert_eq!(devices[2].device_path.as_deref(), Some("/dev/ttyCH9344USB31"));
    }

    #[test]
    fn by_path_discovery_sorts_naturally_and_filters_quectel_interfaces() {
        let entries = vec![
            (
                "platform-xhci-hcd.0-usb-0:1.10:1.0-port0".into(),
                "/dev/serial/by-path/platform-xhci-hcd.0-usb-0:1.10:1.0-port0".into(),
            ),
            (
                "platform-xhci-hcd.0-usb-0:1.10:1.2-port0".into(),
                "/dev/serial/by-path/platform-xhci-hcd.0-usb-0:1.10:1.2-port0".into(),
            ),
            (
                "platform-xhci-hcd.0-usb-0:1.10:1.3-port0".into(),
                "/dev/serial/by-path/platform-xhci-hcd.0-usb-0:1.10:1.3-port0".into(),
            ),
            (
                "platform-xhci-hcd.0-usb-0:1.2:1.0-port0".into(),
                "/dev/serial/by-path/platform-xhci-hcd.0-usb-0:1.2:1.0-port0".into(),
            ),
        ];
        let selected = filter_and_sort_by_path_entries(entries, None);
        assert_eq!(
            selected,
            vec![
                "/dev/serial/by-path/platform-xhci-hcd.0-usb-0:1.2:1.0-port0",
                "/dev/serial/by-path/platform-xhci-hcd.0-usb-0:1.10:1.2-port0",
            ]
        );
        assert_eq!(parse_usb_interface_number("if02"), Some(2));
        assert_eq!(parse_usb_interface_number(":1.3"), Some(3));
        assert_eq!(parse_usb_interface_number("2"), Some(2));
    }

    #[test]
    fn serial_path_registry_resolves_mapped_and_unmapped_ports() {
        register_device_paths(&[
            Device {
                com_port: "COM1".into(),
                device_path: Some("/dev/ttyCH9344USB0".into()),
                baud_rate: 115_200,
                sms_storage: None,
            },
            Device {
                com_port: "COM2".into(),
                device_path: None,
                baud_rate: 115_200,
                sms_storage: None,
            },
        ]);
        assert_eq!(resolve_serial_path("COM1"), "/dev/ttyCH9344USB0");
        assert_eq!(resolve_serial_path("com1"), "/dev/ttyCH9344USB0");
        assert_eq!(resolve_serial_path("COM2"), "COM2");
        assert_eq!(resolve_serial_path("COM99"), "COM99");
    }
}

#[derive(Debug, Deserialize)]
pub struct AppConfig {
    pub settings: Settings,
    #[serde(default)]
    pub devices: Vec<Device>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Settings {
    pub server_host: String,
    pub server_port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub read_sms_frequency: u64,
    /// Unset: SMS are read when the module reports them (+CMTI, +QIND: SMS DONE), with a full sweep
    /// every `urc_sms_sweep_secs`. `true`: the SIM state also comes from +QSIMSTAT / +CPIN and
    /// AT+CPIN? is only a slow fallback. `false`: SMS are read every `read_sms_frequency` seconds.
    pub urc_mode: Option<bool>,
    /// Seconds between full SMS sweeps in URC mode (default 60).
    pub urc_sms_sweep_secs: Option<u64>,
    pub auto_update: Option<bool>,
    pub webhooks_max_concurrent: Option<usize>,
    pub webhooks: Option<Vec<WebhookConfig>>,
    pub sms_storage: Option<SmsStorage>,
    /// Path to ffmpeg executable (converts call AMR audio to WAV for Aliyun recognition).
    pub ffmpeg_exe: Option<String>,
    /// Delay in seconds before auto-answering incoming calls (0 = immediate, default 2 = let it ring briefly).
    pub auto_answer_delay_secs: Option<u64>,
    /// Enable or disable auto-answering of incoming calls (default true = enabled).
    pub auto_answer_enabled: Option<bool>,
    /// If true, when IMSI MCC is UK (234/235), force operator to 46001 with AT+COPS.
    pub force_uk_mcc_to_46001: Option<bool>,
    /// Maximum number of modems to initialize concurrently (default 3).
    /// Set to 1 (or 0) for fully serial initialization if your USB hub is unstable.
    pub max_concurrent_modem_init: Option<usize>,
    /// Seconds to pass as the `AT+QMMSEND=<timeout>` argument and to wait for the
    /// modem's `+QMMSEND:` completion URC before giving up (default 60).
    pub mms_send_timeout_secs: Option<u64>,
    /// MMS attachment upload strategy: "modem_direct_attachment_upload" or
    /// "host_staged_attachment_upload". Default is modem_direct_attachment_upload.
    pub mms_send_mode: Option<String>,
    /// Optional Windows COM auto-expansion range start, e.g. 1 for COM1.
    pub windows_com_port_start: Option<u16>,
    /// Optional Windows COM auto-expansion range end, e.g. 64 for COM64.
    pub windows_com_port_end: Option<u16>,
    /// Linux: optional USB interface selector for multi-interface modems (e.g. "2" or "if02").
    /// Defaults to interface 2 (Quectel AT command port) when a USB device exposes multiple serial ports.
    pub linux_usb_interface: Option<String>,
    /// Linux (Raspberry Pi 5 modem pool): optional UART controlling the CH9344 AT-port switch board
    /// (e.g. "/dev/ttyAMA0" at 9600 baud). When set, sends '1' on startup and waits for CH9344 ports.
    pub linux_at_switch_uart: Option<String>,
    /// Linux: expected number of /dev/ttyCH9344USB* ports to wait for after enabling the AT switch (default 32).
    pub linux_at_switch_expected_ports: Option<usize>,
    /// Linux: maximum seconds to wait for /dev/ttyCH9344USB* ports after enabling the AT switch (default 15).
    pub linux_at_switch_wait_secs: Option<u64>,
    /// Enable the eSIM management feature (default false).
    pub esim_enabled: Option<bool>,
    /// Path to the lpac executable used for eUICC/profile operations.
    pub lpac_exe: Option<String>,
    /// lpac APDU backend (default "pcsc").
    pub lpac_apdu_backend: Option<String>,
    /// lpac HTTP backend (default "winhttp" on Windows).
    pub lpac_http_backend: Option<String>,
    /// Optional fixed PC/SC reader name for lpac (LPAC_APDU_PCSC_DRV_NAME).
    pub lpac_pcsc_reader_name: Option<String>,
    /// Fallback SM-DP+ server address used when a download omits `-s`.
    pub esim_default_smdp: Option<String>,
    /// Milliseconds to wait after `ath7` for the smart-card reader to appear (default 1500).
    pub esim_reader_settle_ms: Option<u64>,
    /// Directory scanned for batch activation sources (QR images + text lists).
    /// Numeric filename stems map to COM ports (e.g. `2.jpg` -> COM2). Default "./esim/com_port".
    pub esim_source_dir: Option<String>,
    /// Enable the freshly-downloaded profile automatically during batch download (default true).
    pub esim_batch_auto_enable: Option<bool>,
    /// Delete any existing profile before a batch download (single-profile eUICC) (default true).
    pub esim_batch_replace_existing: Option<bool>,
    /// Abort the remaining ports if one port fails during a batch job (default false).
    pub esim_batch_stop_on_error: Option<bool>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Device {
    pub com_port: String,
    /// Optional underlying OS serial path (e.g. `/dev/ttyCH9344USB0` or `/dev/serial/by-path/...`
    /// on Linux) when `com_port` is a logical alias like `COM1`.
    #[serde(default)]
    pub device_path: Option<String>,
    pub baud_rate: u32,
    pub sms_storage: Option<SmsStorage>,
}

#[derive(Debug, Deserialize, Clone, Copy)]
#[serde(rename_all = "UPPERCASE")]
pub enum SmsStorage {
    SIM, // Store on SIM card
    ME,  // Store in module memory
    MT,  // Use module default
}

#[derive(Debug, Clone, PartialEq)]
pub enum Method {
    Get,
    Post,
    Put,
    Delete,
    Patch,
    Head,
    Options,
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Method::Get => write!(f, "GET"),
            Method::Post => write!(f, "POST"),
            Method::Put => write!(f, "PUT"),
            Method::Delete => write!(f, "DELETE"),
            Method::Patch => write!(f, "PATCH"),
            Method::Head => write!(f, "HEAD"),
            Method::Options => write!(f, "OPTIONS"),
        }
    }
}

impl FromStr for Method {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_uppercase().as_str() {
            "GET" => Ok(Method::Get),
            "POST" => Ok(Method::Post),
            "PUT" => Ok(Method::Put),
            "DELETE" => Ok(Method::Delete),
            "PATCH" => Ok(Method::Patch),
            "HEAD" => Ok(Method::Head),
            "OPTIONS" => Ok(Method::Options),
            _ => Err(format!("Invalid HTTP method: {}", s)),
        }
    }
}

impl From<Method> for reqwest::Method {
    fn from(method: Method) -> Self {
        match method {
            Method::Get => reqwest::Method::GET,
            Method::Post => reqwest::Method::POST,
            Method::Put => reqwest::Method::PUT,
            Method::Delete => reqwest::Method::DELETE,
            Method::Patch => reqwest::Method::PATCH,
            Method::Head => reqwest::Method::HEAD,
            Method::Options => reqwest::Method::OPTIONS,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WebhookConfig {
    pub url: Vec<TemplateSegment>,
    pub method: Method,
    pub headers: Option<HashMap<String, Vec<TemplateSegment>>>,
    pub body: Option<Vec<TemplateSegment>>,
    pub url_params: Option<HashMap<String, Vec<TemplateSegment>>>,
    pub timeout: Option<u64>,

    // Filters
    pub contact_filter: Option<Vec<String>>, // List of contacts to include
    pub sim_filter: Option<Vec<String>>,     // List of SIM cards to include
    pub time_filter: Option<TimeFilter>,     // Time-based filtering
    pub message_filter: Option<MessageFilter>, // Content-based filtering
    pub include_self_sent: Option<bool>, // If true, include messages sent by the user in webhook
}

#[derive(Debug, Clone)]
pub struct TimeFilter {
    pub start_time: Option<NaiveTime>,      // Format: HH:MM
    pub end_time: Option<NaiveTime>,        // Format: HH:MM
    pub days_of_week: Option<Vec<Weekday>>, // 0-6, where 0 is Sunday
}

#[derive(Debug, Clone)]
pub struct MessageFilter {
    pub contains: Option<Vec<String>>, // Strings that must be in the message
    pub not_contains: Option<Vec<String>>, // Strings that must not be in the message
    pub regex: Option<Regex>,          // Regular expression pattern to match
}

#[derive(Debug, Clone)]
pub enum TemplateSegment {
    Fixed(String),
    Placeholder(Placeholder),
}

#[derive(Debug, Clone)]
pub struct Placeholder {
    pub name: SegmentName,
    pub regex: Option<Regex>,
    pub regex_name: Option<String>,
    pub regex_index: Option<usize>,
}

#[derive(Debug, Clone)]
pub enum SegmentName {
    Contact,
    Timestamp,
    Message,
    Sim,
    Send,
}

impl AppConfig {
    /// Load configuration from a config file
    pub fn load(config_file_path: &Path) -> Result<AppConfig> {
        // Use the `config` crate to load the config file
        let config = Config::builder()
            .add_source(File::from(config_file_path))
            .build()
            .context("Failed to load config file")?;

        // Deserialize the config file into the `AppConfig` struct
        let mut app_config: AppConfig = config.try_deserialize()?;

        // Prefer system COM auto-discovery when [[devices]] is omitted.
        // Fallback to legacy windows_com_port_start/end only when discovery
        // yields no ports (for backward compatibility / restricted systems).
        if app_config.devices.is_empty() {
            app_config.devices = build_devices_from_system_ports(&app_config.settings)?;
            if app_config.devices.is_empty() {
                app_config.devices = build_devices_from_windows_range(&app_config.settings)?;
            }
        }

        // Validate the configuration
        test_config(&app_config)?;

        // Populate global logical-port -> OS serial path registry
        register_device_paths(&app_config.devices);

        Ok(app_config)
    }
}

#[cfg(windows)]
fn parse_windows_com_number(port_name: &str) -> Option<u16> {
    let trimmed = port_name.trim();
    if !trimmed.to_ascii_uppercase().starts_with("COM") {
        return None;
    }
    let num = trimmed[3..].trim().parse::<u16>().ok()?;
    if (1..=MAX_WINDOWS_COM_PORT).contains(&num) {
        Some(num)
    } else {
        None
    }
}

/// Natural numeric ordering so `1-1.2` sorts before `1-1.10` and `ttyUSB2` before `ttyUSB10`.
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ia = a.bytes().peekable();
    let mut ib = b.bytes().peekable();

    loop {
        match (ia.peek().copied(), ib.peek().copied()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(ca), Some(cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
                let mut na: u128 = 0;
                let mut la: usize = 0;
                while let Some(&d) = ia.peek() {
                    if !d.is_ascii_digit() {
                        break;
                    }
                    na = na.saturating_mul(10).saturating_add((d - b'0') as u128);
                    la += 1;
                    ia.next();
                }
                let mut nb: u128 = 0;
                let mut lb: usize = 0;
                while let Some(&d) = ib.peek() {
                    if !d.is_ascii_digit() {
                        break;
                    }
                    nb = nb.saturating_mul(10).saturating_add((d - b'0') as u128);
                    lb += 1;
                    ib.next();
                }
                match na.cmp(&nb) {
                    std::cmp::Ordering::Equal => match la.cmp(&lb) {
                        std::cmp::Ordering::Equal => continue,
                        other => return other,
                    },
                    other => return other,
                }
            }
            (Some(ca), Some(cb)) => {
                ia.next();
                ib.next();
                match ca.cmp(&cb) {
                    std::cmp::Ordering::Equal => continue,
                    other => return other,
                }
            }
        }
    }
}

/// Parse an optional interface selector like `"2"`, `"02"`, `"if02"`, or `":1.2"` into an interface number.
fn parse_usb_interface_number(spec: &str) -> Option<u32> {
    let s = spec.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix("if") {
        return rest.parse::<u32>().ok();
    }
    if let Some((_, iface)) = s.rsplit_once('.') {
        if let Ok(n) = iface.parse::<u32>() {
            return Some(n);
        }
    }
    s.parse::<u32>().ok()
}

/// Split a Linux `/dev/serial/by-path/` entry name into `(usb_device_key, interface_number)`.
/// Example: `platform-xhci-hcd.0-usb-0:1.2.3:1.2-port0` -> `("platform-xhci-hcd.0-usb-0:1.2.3", Some(2))`.
fn split_by_path_usb_interface(name: &str) -> (String, Option<u32>) {
    let trimmed = name.split("-port").next().unwrap_or(name);
    if let Some((prefix, cfg_iface)) = trimmed.rsplit_once(':') {
        if let Some((cfg, iface)) = cfg_iface.split_once('.') {
            if cfg.chars().all(|c| c.is_ascii_digit()) && iface.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(iface_num) = iface.parse::<u32>() {
                    return (prefix.to_string(), Some(iface_num));
                }
            }
        }
    }
    if let Some((prefix, iface)) = trimmed.rsplit_once("-if") {
        if let Ok(iface_num) = iface.parse::<u32>() {
            return (prefix.to_string(), Some(iface_num));
        }
    }
    (trimmed.to_string(), None)
}

/// Filter `/dev/serial/by-path` entries so single-interface adapters are always kept,
/// while multi-interface modems (e.g. Quectel EC20/EC25 with DM/NMEA/AT/Modem interfaces)
/// yield only their AT command interface (`preferred_iface`, default `2`).
fn filter_and_sort_by_path_entries(
    entries: Vec<(String, String)>,
    preferred_iface: Option<u32>,
) -> Vec<String> {
    let target_iface = preferred_iface.unwrap_or(2);
    let mut grouped: HashMap<String, Vec<(Option<u32>, String, String)>> = HashMap::new();
    for (name, full_path) in entries {
        let (device_key, iface_num) = split_by_path_usb_interface(&name);
        grouped
            .entry(device_key)
            .or_default()
            .push((iface_num, name, full_path));
    }

    let mut chosen: Vec<(String, String)> = Vec::new();
    for (_key, mut items) in grouped {
        items.sort_by(|a, b| natural_cmp(&a.1, &b.1));
        if items.len() == 1 {
            let (_, name, path) = items.remove(0);
            chosen.push((name, path));
        } else if let Some(pos) = items.iter().position(|(iface, _, _)| *iface == Some(target_iface)) {
            let (_, name, path) = items.remove(pos);
            chosen.push((name, path));
        } else {
            // Fallback: pick the last interface if target_iface isn't present.
            let (_, name, path) = items.pop().unwrap();
            chosen.push((name, path));
        }
    }

    chosen.sort_by(|a, b| natural_cmp(&a.0, &b.0));
    chosen.into_iter().map(|(_, path)| path).collect()
}

/// Parse a Pi 5 modem pool CH9344 device filename (`ttyCH9344USB<N>`) into its 0-based index `N`.
fn parse_ch9344_index(file_name: &str) -> Option<u16> {
    let suffix = file_name.strip_prefix("ttyCH9344USB")?;
    let idx = suffix.parse::<u16>().ok()?;
    if idx < MAX_WINDOWS_COM_PORT {
        Some(idx)
    } else {
        None
    }
}

/// Convert 0-based `/dev/ttyCH9344USB<N>` indices into strictly aligned `COM<N+1>` devices
/// matching Windows COM numbering (`COM1` <-> `ttyCH9344USB0`, `COM32` <-> `ttyCH9344USB31`).
fn devices_from_ch9344_indices(mut indices: Vec<u16>) -> Vec<Device> {
    indices.sort_unstable();
    indices.dedup();
    indices
        .into_iter()
        .filter(|&idx| idx < MAX_WINDOWS_COM_PORT)
        .map(|idx| Device {
            com_port: format!("COM{}", idx + 1),
            device_path: Some(format!("/dev/ttyCH9344USB{}", idx)),
            baud_rate: 115_200,
            sms_storage: None,
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn scan_ch9344_indices_in_dev() -> Vec<u16> {
    let Ok(rd) = std::fs::read_dir("/dev") else {
        return Vec::new();
    };
    let mut indices = Vec::new();
    for entry in rd.flatten() {
        if let Some(name) = entry.file_name().to_str() {
            if let Some(idx) = parse_ch9344_index(name) {
                indices.push(idx);
            }
        }
    }
    indices.sort_unstable();
    indices.dedup();
    indices
}

/// Toggle the Raspberry Pi 5 modem-pool AT-port switch board via UART (e.g. `/dev/ttyAMA0`, 9600 8N1).
/// Sending `'1'` enables all 32 `/dev/ttyCH9344USB0..31` ports; `'0'` disables them.
#[cfg(target_os = "linux")]
pub fn switch_linux_at_ports(uart_path: &str, enable: bool) -> Result<()> {
    use std::io::Write;
    let mut port = serialport::new(uart_path, 9600)
        .data_bits(serialport::DataBits::Eight)
        .stop_bits(serialport::StopBits::One)
        .parity(serialport::Parity::None)
        .flow_control(serialport::FlowControl::None)
        .timeout(std::time::Duration::from_secs(2))
        .open()
        .with_context(|| format!("Failed to open AT switch UART {}", uart_path))?;
    let cmd = if enable { b"1" } else { b"0" };
    port.write_all(cmd)
        .with_context(|| format!("Failed to write AT switch command to {}", uart_path))?;
    let _ = port.flush();
    Ok(())
}

#[cfg(target_os = "linux")]
fn maybe_enable_linux_at_switch(settings: &Settings) {
    let Some(uart) = settings
        .linux_at_switch_uart
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return;
    };

    let expected = settings.linux_at_switch_expected_ports.unwrap_or(32).max(1);
    let existing = scan_ch9344_indices_in_dev().len();
    if existing >= expected {
        log::info!(
            "Linux AT switch ({}): {} CH9344 ports already present (expected >= {}), skipping switch pulse",
            uart,
            existing,
            expected
        );
        return;
    }

    if !Path::new(uart).exists() {
        log::warn!(
            "Linux AT switch UART {} does not exist; continuing with normal serial discovery",
            uart
        );
        return;
    }

    log::info!(
        "Enabling Pi modem-pool AT ports via {} (9600 baud, waiting up to {}s for {} CH9344 ports)...",
        uart,
        settings.linux_at_switch_wait_secs.unwrap_or(15),
        expected
    );
    if let Err(err) = switch_linux_at_ports(uart, true) {
        log::warn!("Failed to toggle AT switch UART {}: {:#}", uart, err);
        return;
    }

    let deadline = std::time::Instant::now()
        + std::time::Duration::from_secs(settings.linux_at_switch_wait_secs.unwrap_or(15));
    loop {
        let count = scan_ch9344_indices_in_dev().len();
        if count >= expected {
            log::info!("Linux AT switch: {} CH9344 ports enumerated", count);
            break;
        }
        if std::time::Instant::now() >= deadline {
            log::warn!(
                "Linux AT switch wait timed out with {}/{} CH9344 ports present",
                count,
                expected
            );
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
}

fn build_devices_from_system_ports(settings: &Settings) -> Result<Vec<Device>> {
    #[cfg(windows)]
    {
        let _ = settings;
        let mut com_numbers: Vec<u16> = serialport::available_ports()
            .context("Failed to enumerate system serial ports")?
            .iter()
            .filter_map(|p| parse_windows_com_number(&p.port_name))
            .collect();

        com_numbers.sort_unstable();
        com_numbers.dedup();

        let devices = com_numbers
            .into_iter()
            .map(|num| Device {
                com_port: format!("COM{}", num),
                device_path: None,
                baud_rate: 115_200,
                sms_storage: None,
            })
            .collect();

        return Ok(devices);
    }

    #[cfg(target_os = "linux")]
    {
        maybe_enable_linux_at_switch(settings);

        // 1. Prefer Raspberry Pi 5 modem-pool CH9344 serial ports (/dev/ttyCH9344USB0..31 -> COM1..COM32).
        let ch9344_indices = scan_ch9344_indices_in_dev();
        if !ch9344_indices.is_empty() {
            let devices = devices_from_ch9344_indices(ch9344_indices);
            log::info!(
                "Linux serial discovery: mapped {} CH9344 ports ({}..{})",
                devices.len(),
                devices.first().map(|d| d.com_port.as_str()).unwrap_or(""),
                devices.last().map(|d| d.com_port.as_str()).unwrap_or("")
            );
            return Ok(devices);
        }

        // 2. Scan /dev/serial/by-path/* for deterministic physical USB hub topology ordering.
        let preferred_iface = settings
            .linux_usb_interface
            .as_deref()
            .and_then(parse_usb_interface_number);
        let by_path_dir = Path::new("/dev/serial/by-path");
        if by_path_dir.is_dir() {
            let mut entries = Vec::new();
            if let Ok(rd) = std::fs::read_dir(by_path_dir) {
                for entry in rd.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.starts_with('.') {
                        continue;
                    }
                    entries.push((name, entry.path().to_string_lossy().into_owned()));
                }
            }
            let selected = filter_and_sort_by_path_entries(entries, preferred_iface);
            if !selected.is_empty() {
                let devices: Vec<Device> = selected
                    .into_iter()
                    .take(MAX_WINDOWS_COM_PORT as usize)
                    .enumerate()
                    .map(|(i, path)| Device {
                        com_port: format!("COM{}", i + 1),
                        device_path: Some(path),
                        baud_rate: 115_200,
                        sms_storage: None,
                    })
                    .collect();
                log::info!(
                    "Linux serial discovery: mapped {} /dev/serial/by-path ports to COM1..COM{}",
                    devices.len(),
                    devices.len()
                );
                return Ok(devices);
            }
        }

        // 3. Fallback: enumerate /dev/ttyUSB* and /dev/ttyACM* sorted naturally.
        let mut fallback_paths: Vec<String> = serialport::available_ports()
            .unwrap_or_default()
            .into_iter()
            .map(|p| p.port_name)
            .filter(|name| {
                name.starts_with("/dev/ttyUSB")
                    || name.starts_with("/dev/ttyACM")
                    || name.starts_with("/dev/ttyCH9344USB")
            })
            .collect();
        fallback_paths.sort_by(|a, b| natural_cmp(a, b));
        fallback_paths.dedup();

        let devices: Vec<Device> = fallback_paths
            .into_iter()
            .take(MAX_WINDOWS_COM_PORT as usize)
            .enumerate()
            .map(|(i, path)| Device {
                com_port: format!("COM{}", i + 1),
                device_path: Some(path),
                baud_rate: 115_200,
                sms_storage: None,
            })
            .collect();
        if !devices.is_empty() {
            log::info!(
                "Linux serial discovery: mapped {} ttyUSB/ttyACM ports to COM1..COM{}",
                devices.len(),
                devices.len()
            );
        }
        return Ok(devices);
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = settings;
        Ok(Vec::new())
    }
}

fn build_devices_from_windows_range(settings: &Settings) -> Result<Vec<Device>> {
    #[cfg(not(windows))]
    {
        let _ = settings;
        return Ok(Vec::new());
    }

    #[cfg(windows)]
    {
        let Some(start) = settings.windows_com_port_start else {
            return Ok(Vec::new());
        };
        let Some(end) = settings.windows_com_port_end else {
            return Ok(Vec::new());
        };

        if start == 0 {
            anyhow::bail!("Fatal: windows_com_port_start must be >= 1");
        }
        if end < start {
            anyhow::bail!(
                "Fatal: windows_com_port_end ({}) must be >= windows_com_port_start ({})",
                end,
                start
            );
        }
        if end > MAX_WINDOWS_COM_PORT {
            anyhow::bail!(
                "Fatal: windows_com_port_end ({}) exceeds maximum {}",
                end,
                MAX_WINDOWS_COM_PORT
            );
        }

        let mut devices = Vec::new();
        for port in start..=end {
            devices.push(Device {
                com_port: format!("COM{}", port),
                device_path: None,
                baud_rate: 115_200,
                sms_storage: None,
            });
        }

        Ok(devices)
    }
}

/// Validate required configuration fields
fn test_config(app_config: &AppConfig) -> Result<()> {
    // Validate SETTINGS section
    if app_config.settings.server_host.trim().is_empty() {
        anyhow::bail!("Fatal: server_host is not set");
    }
    if app_config.settings.server_port == 0 {
        anyhow::bail!("Fatal: server_port is not set");
    }

    // Validate DEVICES section
    #[cfg(not(feature = "mock-data"))]
    {
        if app_config.devices.is_empty() {
            anyhow::bail!("Fatal: No devices configured");
        }

        for (index, device) in app_config.devices.iter().enumerate() {
            if device.com_port.trim().is_empty() {
                anyhow::bail!("Fatal: Device {} com_port is not set", index);
            }
            if device.baud_rate == 0 {
                anyhow::bail!("Fatal: Device {} baud_rate is not set", index);
            }
        }
    }

    Ok(())
}

impl<'de> Deserialize<'de> for WebhookConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use fancy_regex::Regex;
        use serde::{de::Error, Deserialize};

        #[derive(Debug, Clone, Deserialize)]
        struct WebhookConfigDeserializer {
            pub url: String,
            pub method: String,
            pub headers: Option<HashMap<String, String>>,
            pub body: Option<String>,
            pub url_params: Option<HashMap<String, String>>,
            pub timeout: Option<u64>,
            pub contact_filter: Option<Vec<String>>,
            pub sim_filter: Option<Vec<String>>,
            pub time_filter: Option<TimeFilter>,
            pub message_filter: Option<MessageFilterDeserializer>,
            pub include_self_sent: Option<bool>,
        }

        #[derive(Debug, Clone, Deserialize)]
        struct MessageFilterDeserializer {
            pub contains: Option<Vec<String>>,
            pub not_contains: Option<Vec<String>>,
            pub regex: Option<String>,
        }

        fn parse_template_segments(s: &str) -> Result<Vec<TemplateSegment>, String> {
            let mut segments = Vec::new();
            let re = match Regex::new(r"\@(.*?)\@") {
                Ok(re) => re,
                Err(e) => return Err(format!("Invalid template syntax: {}", e)),
            };

            let mut last = 0;
            for caps in re.captures_iter(s).flatten() {
                let m = caps.get(0).unwrap();
                if m.start() > last {
                    let fixed = &s[last..m.start()];
                    if !fixed.is_empty() {
                        segments.push(TemplateSegment::Fixed(fixed.to_string()));
                    }
                }
                let inner = &caps[1];
                let parts: Vec<&str> = inner.split("::").collect();
                let (name, regex, regex_name, regex_index) = match parts.len() {
                    1 => (parts[0], None, None, None),
                    2 => (parts[0], Some(parts[1].to_string()), None, None),
                    n if n >= 3 => {
                        let name = parts[0];
                        let regex = if n > 2 {
                            Some(parts[1..n - 1].join("::"))
                        } else {
                            None
                        };
                        let last = parts[n - 1];
                        if let Ok(idx) = last.parse::<usize>() {
                            (name, regex, None, Some(idx))
                        } else {
                            (name, regex, Some(last.to_string()), None)
                        }
                    }
                    _ => return Err(format!("Invalid template format in placeholder: {}", inner)),
                };

                let regex_obj = if let Some(r) = regex.as_ref() {
                    match Regex::new(r) {
                        Ok(re) => Some(re),
                        Err(e) => return Err(format!("Invalid regex in template '{}': {}", r, e)),
                    }
                } else {
                    None
                };

                let segment_name = parse_segment_name(name)?;

                segments.push(TemplateSegment::Placeholder(Placeholder {
                    name: segment_name,
                    regex: regex_obj,
                    regex_name,
                    regex_index,
                }));
                last = m.end();
            }

            if last < s.len() {
                let fixed = &s[last..];
                if !fixed.is_empty() {
                    segments.push(TemplateSegment::Fixed(fixed.to_string()));
                }
            }

            Ok(segments)
        }

        fn parse_segment_name(s: &str) -> Result<SegmentName, String> {
            match s.trim().to_lowercase().as_str() {
                "contact" => Ok(SegmentName::Contact),
                "timestamp" => Ok(SegmentName::Timestamp),
                "message" => Ok(SegmentName::Message),
                "sim" => Ok(SegmentName::Sim),
                "send" => Ok(SegmentName::Send),
                _ => Err(format!("Unknown segment name: '{}'. Valid names are: contact, timestamp, message, sim, send", s)),
            }
        }

        fn validate_url(url_str: &str) -> Result<(), String> {
            if !(url_str.starts_with("http://") || url_str.starts_with("https://")) {
                return Err(format!(
                    "URL must start with http:// or https:// (got: {})",
                    url_str
                ));
            }

            if url_str.trim().is_empty() {
                return Err("URL cannot be empty".to_string());
            }

            Ok(())
        }

        fn validate_time_filter(filter: &Option<TimeFilter>) -> Result<(), String> {
            if let Some(tf) = filter {
                if let (Some(start), Some(end)) = (tf.start_time, tf.end_time) {
                    if start > end {
                        return Err(format!(
                            "Invalid time range: start_time {} is after end_time {}",
                            start, end
                        ));
                    }
                }
            }
            Ok(())
        }

        let raw = WebhookConfigDeserializer::deserialize(deserializer)
            .map_err(|e| D::Error::custom(format!("Failed to deserialize WebhookConfig: {}", e)))?;

        validate_url(&raw.url).map_err(D::Error::custom)?;

        let method = Method::from_str(&raw.method).map_err(D::Error::custom)?;

        let url = parse_template_segments(&raw.url)
            .map_err(|e| D::Error::custom(format!("Invalid URL template: {}", e)))?;

        let headers = match raw.headers {
            Some(h) => {
                let mut result = HashMap::new();
                for (k, v) in h {
                    if k.trim().is_empty() {
                        return Err(D::Error::custom("Header key cannot be empty"));
                    }
                    let segments = parse_template_segments(&v).map_err(|e| {
                        D::Error::custom(format!("Invalid header template '{}': {}", k, e))
                    })?;
                    result.insert(k, segments);
                }
                Some(result)
            }
            None => None,
        };

        let body = match raw.body {
            Some(b) => {
                let segments = parse_template_segments(&b)
                    .map_err(|e| D::Error::custom(format!("Invalid body template: {}", e)))?;
                Some(segments)
            }
            None => None,
        };

        let url_params = match raw.url_params {
            Some(h) => {
                let mut result = HashMap::new();
                for (k, v) in h {
                    if k.trim().is_empty() {
                        return Err(D::Error::custom("URL parameter key cannot be empty"));
                    }
                    let segments = parse_template_segments(&v).map_err(|e| {
                        D::Error::custom(format!("Invalid URL param template '{}': {}", k, e))
                    })?;
                    result.insert(k, segments);
                }
                Some(result)
            }
            None => None,
        };

        let message_filter = match raw.message_filter {
            Some(mf) => {
                let regex = match mf.regex {
                    Some(r) => match Regex::new(&r) {
                        Ok(re) => Some(re),
                        Err(e) => {
                            return Err(D::Error::custom(format!(
                                "Invalid regex in message filter: {}",
                                e
                            )))
                        }
                    },
                    None => None,
                };

                Some(MessageFilter {
                    contains: mf.contains,
                    not_contains: mf.not_contains,
                    regex,
                })
            }
            None => None,
        };

        validate_time_filter(&raw.time_filter).map_err(D::Error::custom)?;

        if let Some(timeout) = raw.timeout {
            if timeout == 0 {
                return Err(D::Error::custom("Webhook timeout cannot be zero"));
            }
        }

        Ok(WebhookConfig {
            url,
            method,
            headers,
            body,
            url_params,
            timeout: raw.timeout,
            contact_filter: raw.contact_filter,
            sim_filter: raw.sim_filter,
            time_filter: raw.time_filter,
            message_filter,
            include_self_sent: raw.include_self_sent,
        })
    }
}

impl<'de> Deserialize<'de> for TimeFilter {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::{de::Error, Deserialize};

        #[derive(Deserialize)]
        struct TimeFilterHelper {
            pub start_time: Option<String>,
            pub end_time: Option<String>,
            pub days_of_week: Option<Vec<serde_json::Value>>,
        }

        let helper = TimeFilterHelper::deserialize(deserializer)?;

        let start_time = match helper.start_time {
            Some(s) => Some(
                NaiveTime::parse_from_str(&s, "%H:%M")
                    .map_err(|e| D::Error::custom(format!("Invalid start_time format: {}", e)))?,
            ),
            None => None,
        };

        let end_time = match helper.end_time {
            Some(s) => Some(
                NaiveTime::parse_from_str(&s, "%H:%M")
                    .map_err(|e| D::Error::custom(format!("Invalid end_time format: {}", e)))?,
            ),
            None => None,
        };

        let days_of_week = match helper.days_of_week {
            Some(days) => {
                let mut weekdays = Vec::new();
                for day in days {
                    let weekday = match day {
                        serde_json::Value::Number(n) => {
                            let num = n
                                .as_u64()
                                .ok_or_else(|| D::Error::custom("Invalid weekday number"))?;
                            match num {
                                0 => Weekday::Sun,
                                1 => Weekday::Mon,
                                2 => Weekday::Tue,
                                3 => Weekday::Wed,
                                4 => Weekday::Thu,
                                5 => Weekday::Fri,
                                6 => Weekday::Sat,
                                _ => {
                                    return Err(D::Error::custom(format!(
                                        "Invalid weekday number: {}, must be 0-6",
                                        num
                                    )))
                                }
                            }
                        }
                        serde_json::Value::String(s) => match s.to_lowercase().as_str() {
                            "sunday" | "sun" => Weekday::Sun,
                            "monday" | "mon" => Weekday::Mon,
                            "tuesday" | "tue" => Weekday::Tue,
                            "wednesday" | "wed" => Weekday::Wed,
                            "thursday" | "thu" => Weekday::Thu,
                            "friday" | "fri" => Weekday::Fri,
                            "saturday" | "sat" => Weekday::Sat,
                            _ => {
                                return Err(D::Error::custom(format!(
                                    "Invalid weekday string: {}",
                                    s
                                )))
                            }
                        },
                        _ => {
                            return Err(D::Error::custom(
                                "Weekday must be a number (0-6) or string",
                            ))
                        }
                    };
                    weekdays.push(weekday);
                }
                Some(weekdays)
            }
            None => None,
        };

        Ok(TimeFilter {
            start_time,
            end_time,
            days_of_week,
        })
    }
}
