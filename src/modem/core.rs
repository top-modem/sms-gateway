use chrono::{Timelike, Utc};
use log::{debug, error, info, warn};
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::sync::{mpsc, Mutex, RwLock};
use tokio::task::JoinHandle;
use tokio_serial::{SerialPortBuilderExt, SerialStream};

use crate::api::SseManager;
use crate::config::SmsStorage;
use crate::db::{Contact, ModemSMS, SimCard, Sms};
use crate::decode::parse_pdu_sms;
use crate::webhook;

use super::ftp_uploader;
use super::pdu::{build_pdus, string_to_ucs2_pub};
use super::types::*;

/// All SMS timestamps (incoming and outgoing) are normalized to GMT+8 so they
/// don't depend on the host OS's configured timezone. See also
/// `decode::parse_timestamp`, which applies the same target offset when
/// decoding incoming SMS-DELIVER PDU timestamps.
fn now_gmt8() -> chrono::NaiveDateTime {
    (Utc::now() + chrono::Duration::hours(8)).naive_utc()
}

/// A hung module stops draining USB; an unbounded write or flush then holds the command
/// lock for ever and every later AT (also the operator's) waits until the port is power-cycled.
async fn write_serial(write: &mut WriteHalf<SerialStream>, bytes: &[u8], name: &str) -> io::Result<()> {
    let limit = Duration::from_secs(5) + Duration::from_millis(bytes.len() as u64 / 5);
    match tokio::time::timeout(limit, async {
        write.write_all(bytes).await?;
        write.flush().await
    }).await {
        Ok(result) => result,
        Err(_) => {
            warn!("[{}] serial write of {} bytes did not complete in {} s: the module is not reading", name, bytes.len(), limit.as_secs());
            Err(io::Error::new(io::ErrorKind::TimedOut, format!("Serial write timed out for device {}", name)))
        }
    }
}

/// UK modules use SIMs from a remote SIM bank, so module reboots and SIM failures are paced
/// fleet-wide: a link stall made ~55 ports fail at once and 55 reboots re-read every SIM together.
pub(crate) struct SimPacing {
    state: std::sync::Mutex<SimPacingState>,
}

#[derive(Default)]
struct SimPacingState {
    /// Port -> (first, last) failure of its current failing streak.
    failures: std::collections::HashMap<String, (Instant, Instant)>,
    reboots: std::collections::VecDeque<Instant>,
    outage_until: Option<Instant>,
    outage_started: Option<Instant>,
}

impl SimPacing {
    /// Ports that start failing within this window count towards a SIM bank outage.
    const OUTAGE_WINDOW: Duration = Duration::from_secs(60);
    const OUTAGE_PORTS: usize = 8;
    /// A port still failing within this long continues its streak and is not a new failure:
    /// UK 2026-12-10 51 ports stuck in CME 13 re-counted every minute and held reboots for good.
    const STREAK_GAP: Duration = Duration::from_secs(300);
    /// Reboots stay on hold this long after the last port that newly started failing.
    const OUTAGE_HOLD: Duration = Duration::from_secs(120);
    /// One outage holds reboots at most this long, and a new one is not declared for
    /// `OUTAGE_REARM`: at a start most SIMs fail at first, and the hold kept 38 CME 13 ports
    /// waiting ~3 min (UK 2026-12-11) although AT+CFUN=1,1 recovers them at once.
    const OUTAGE_MAX: Duration = Duration::from_secs(60);
    const OUTAGE_REARM: Duration = Duration::from_secs(600);
    /// The pool firmware recovers CME 13 modules with AT+CFUN=1,1: 44 at once, all READY; UK
    /// 12-26 17:43 all 128 restarted at once were READY within 6 min, while 20 a minute kept a
    /// start with every SIM in CME 13 down for minutes.
    const REBOOTS_PER_MINUTE: usize = 64;

    /// Records a SIM failure; true while failures look like a SIM bank / network outage.
    pub(crate) fn note_failure(&self, com_port: &str) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        state.failures.retain(|_, (_, last)| now.duration_since(*last) < Self::STREAK_GAP);
        let new_port = !state.failures.contains_key(com_port);
        state.failures.entry(com_port.to_string()).or_insert((now, now)).1 = now;
        let starting = state.failures.values().filter(|(first, _)| now.duration_since(*first) < Self::OUTAGE_WINDOW).count();
        let was_outage = state.outage_until.is_some_and(|until| now < until);
        if new_port && starting >= Self::OUTAGE_PORTS {
            match state.outage_started.filter(|started| now.duration_since(*started) < Self::OUTAGE_REARM) {
                None => {
                    warn!("[SIM bank] {} ports started reporting a SIM failure within {} s: treating it as a SIM bank / network link outage; module reboots are held for up to {} s",
                        starting, Self::OUTAGE_WINDOW.as_secs(), Self::OUTAGE_MAX.as_secs());
                    state.outage_started = Some(now);
                    state.outage_until = Some(now + Self::OUTAGE_HOLD.min(Self::OUTAGE_MAX));
                }
                Some(started) if was_outage => {
                    state.outage_until = Some((now + Self::OUTAGE_HOLD).min(started + Self::OUTAGE_MAX));
                }
                Some(_) => {}
            }
        }
        state.outage_until.is_some_and(|until| now < until)
    }

    /// True while SIM failures look like a SIM bank / network link outage.
    pub(crate) fn outage_active(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.outage_until.is_some_and(|until| Instant::now() < until)
    }

    /// A slot for one module reboot: none during an outage, at most a few per minute.
    pub(crate) fn take_reboot_slot(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if state.outage_until.is_some_and(|until| now < until) {
            return false;
        }
        if state.outage_until.take().is_some() {
            info!("[SIM bank] no new SIM failures for {} s: SIM bank link outage over", Self::OUTAGE_HOLD.as_secs());
        }
        while state.reboots.front().is_some_and(|at| now.duration_since(*at) >= Duration::from_secs(60)) {
            state.reboots.pop_front();
        }
        if state.reboots.len() >= Self::REBOOTS_PER_MINUTE {
            return false;
        }
        state.reboots.push_back(now);
        true
    }
}

pub(crate) fn sim_pacing() -> &'static SimPacing {
    static PACING: std::sync::OnceLock<SimPacing> = std::sync::OnceLock::new();
    PACING.get_or_init(|| SimPacing { state: Default::default() })
}

fn sms_reads() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, chrono::NaiveDateTime>> {
    static READS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, chrono::NaiveDateTime>>> =
        std::sync::OnceLock::new();
    READS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// Last successful read of the port's SMS storage (GMT+8, like stored SMS timestamps).
fn last_sms_read(com_port: &str) -> Option<chrono::NaiveDateTime> {
    sms_reads().get(com_port).copied()
}

fn note_sms_read(com_port: &str) {
    sms_reads().insert(com_port.to_string(), now_gmt8());
}

/// Whether this port's SMS storage was read since the program started.
pub(crate) fn sms_read_before(com_port: &str) -> bool {
    sms_reads().contains_key(com_port)
}

/// Per port: first and latest CMS 314/350 read failure since the last good read, restarts made.
type SmsStoreFailures = std::collections::HashMap<String, (Instant, Instant, u32)>;

fn sms_store_failures() -> std::sync::MutexGuard<'static, SmsStoreFailures> {
    static FAILURES: std::sync::OnceLock<std::sync::Mutex<SmsStoreFailures>> = std::sync::OnceLock::new();
    FAILURES.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// SMS storage answering CMS 314/350 this long has not come back by itself: UK 12-14, two new
/// Three SIMs kept their welcome SMS (and number) in module memory for 17 and 58 min.
pub(crate) const SMS_STORE_STUCK: Duration = Duration::from_secs(180);

fn note_sms_store(com_port: &str, ready: bool) {
    let mut failures = sms_store_failures();
    if ready {
        failures.remove(com_port);
    } else {
        let now = Instant::now();
        failures.entry(com_port.to_string()).or_insert((now, now, 0)).1 = now;
    }
}

/// Ports whose SMS storage has refused every read for `SMS_STORE_STUCK` (longer after each of
/// at most three restarts) and still did within the last two sweeps.
pub(crate) fn stuck_sms_stores() -> Vec<(String, Duration)> {
    sms_store_failures().iter()
        .filter(|(_, (since, last, restarts))| {
            *restarts < 3 && last.elapsed() < Duration::from_secs(150) && since.elapsed() >= SMS_STORE_STUCK * (restarts + 1)
        })
        .map(|(port, (since, _, _))| (port.clone(), since.elapsed()))
        .collect()
}

pub(crate) fn note_sms_store_restart(com_port: &str) {
    if let Some(entry) = sms_store_failures().get_mut(com_port) {
        // The next restart waits for a longer stretch of failures after this one (UK: 3 in 3 min).
        entry.0 = Instant::now();
        entry.2 += 1;
    }
}

fn sim_trouble() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, Instant>> {
    static TROUBLE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, Instant>>> =
        std::sync::OnceLock::new();
    TROUBLE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// A SIM error (CPIN error, SIM busy, SMS storage not ready) seen on this port.
pub(crate) fn note_sim_trouble(com_port: &str) {
    sim_trouble().insert(com_port.to_string(), Instant::now());
}

/// How long the port's SIM has answered without errors (`None`: no error seen since start).
pub(crate) fn sim_quiet_for(com_port: &str) -> Option<Duration> {
    sim_trouble().get(com_port).map(Instant::elapsed)
}

/// Length of an in-band key tone (and its pause), in ms.
const INBAND_DTMF_MS: u64 = 300;

/// Three UK (234-20, 235-94) has no 2G/3G: calls reach its SIMs only over VoLTE, once IMS is registered.
pub(crate) fn calls_need_ims(imsi: Option<&str>) -> bool {
    imsi.is_some_and(|imsi| imsi.starts_with("23420") || imsi.starts_with("23594"))
}

static URC_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
static FULL_URC_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `urc_mode` in config.toml: unset reads SMS on `+CMTI` / `+QIND: SMS DONE`; `true` also takes the
/// SIM state from `+QSIMSTAT` / `+CPIN` and polls the SIM only as a fallback; `false` polls everything.
pub(crate) fn set_urc_mode(setting: Option<bool>) {
    URC_MODE.store(setting != Some(false), std::sync::atomic::Ordering::SeqCst);
    FULL_URC_MODE.store(setting == Some(true), std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn urc_mode() -> bool {
    URC_MODE.load(std::sync::atomic::Ordering::SeqCst)
}

pub(crate) fn full_urc_mode() -> bool {
    FULL_URC_MODE.load(std::sync::atomic::Ordering::SeqCst)
}

/// Module and SIM state URCs that no command of ours gets as its reply.
pub(crate) fn is_state_urc(line: &str) -> bool {
    ["+CMTI:", "+CDSI:", "+QIND:", "+QSIMSTAT:", "+QUSIM:", "+CFUN:", "+CREG:", "+CEREG:"].iter().any(|prefix| line.starts_with(prefix))
}

#[derive(Default)]
struct RegistrationReports {
    creg: Option<NetworkRegistrationStatus>,
    cereg: Option<NetworkRegistrationStatus>,
    updated: Option<Instant>,
}

fn registration_reports() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, RegistrationReports>> {
    static REPORTS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, RegistrationReports>>> = std::sync::OnceLock::new();
    REPORTS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// Full URC mode: the registration from `+CREG`/`+CEREG` reports is used for this long before
/// AT+CEREG?/AT+CREG? are asked again in case a report was lost.
const REGISTRATION_REFRESH: Duration = Duration::from_secs(300);

/// LTE (CEREG) when registered there, else 2G/3G (CREG): a 2G-only SIM answers `+CEREG: 0,0`.
fn combined_registration(creg: Option<&NetworkRegistrationStatus>, cereg: Option<&NetworkRegistrationStatus>) -> Option<NetworkRegistrationStatus> {
    cereg.filter(|status| status.is_registered())
        .or(creg.filter(|status| status.is_registered()))
        .or(cereg)
        .or(creg)
        .cloned()
}

/// Stores a `+CREG:`/`+CEREG:` line of this port; returns the combined registration when its
/// status changed.
pub(crate) fn note_registration_report(com_port: &str, line: &str) -> Option<NetworkRegistrationStatus> {
    let status = NetworkRegistrationStatus::from_line(line)?;
    store_registration(com_port, line.starts_with("+CEREG:"), status)
}

fn store_registration(com_port: &str, eps: bool, status: NetworkRegistrationStatus) -> Option<NetworkRegistrationStatus> {
    let mut reports = registration_reports();
    let entry = reports.entry(com_port.to_string()).or_default();
    let before = combined_registration(entry.creg.as_ref(), entry.cereg.as_ref()).map(|s| s.status_code().to_string());
    if eps {
        entry.cereg = Some(status);
    } else {
        entry.creg = Some(status);
    }
    entry.updated = Some(Instant::now());
    let after = combined_registration(entry.creg.as_ref(), entry.cereg.as_ref());
    let changed = after.as_ref().map(|s| s.status_code()) != before.as_deref();
    if changed {
        operator_reports().remove(com_port);
    }
    changed.then_some(after).flatten()
}

/// Full URC mode: the last AT+COPS? answer, kept until the registration changes or `QIND_REFRESH`
/// passes; the panel asked every port on every refresh (Pi 12-29: operator null on a registered port).
fn operator_reports() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, (OperatorInfo, Instant)>> {
    static REPORTS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, (OperatorInfo, Instant)>>> = std::sync::OnceLock::new();
    REPORTS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

fn reported_registration(com_port: &str) -> Option<NetworkRegistrationStatus> {
    let reports = registration_reports();
    let entry = reports.get(com_port)?;
    entry.updated.filter(|at| at.elapsed() < REGISTRATION_REFRESH)?;
    combined_registration(entry.creg.as_ref(), entry.cereg.as_ref())
}

/// Full URC mode: signal and network type from `+QIND` reports are used for this long before
/// AT+CSQ / AT+COPS? are asked again; reports only come on a change.
const QIND_REFRESH: Duration = Duration::from_secs(300);

fn signal_reports() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, (SignalQuality, Instant)>> {
    static REPORTS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, (SignalQuality, Instant)>>> = std::sync::OnceLock::new();
    REPORTS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

fn access_reports() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, (String, Instant)>> {
    static REPORTS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, (String, Instant)>>> = std::sync::OnceLock::new();
    REPORTS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// `+QIND: "csq",<rssi>,<ber>`.
pub(crate) fn note_signal_report(com_port: &str, line: &str) -> Option<SignalQuality> {
    let signal = SignalQuality::from_qind(line)?;
    signal_reports().insert(com_port.to_string(), (signal.clone(), Instant::now()));
    Some(signal)
}

/// `+QIND: "act","LTE"`; returns the network type when it changed.
pub(crate) fn note_access_report(com_port: &str, line: &str) -> Option<String> {
    let act = line.split_once(',')?.1.trim().trim_matches('"').to_string();
    let previous = access_reports().insert(com_port.to_string(), (act.clone(), Instant::now()));
    (previous.map(|(before, _)| before).as_deref() != Some(act.as_str())).then_some(act)
}

/// The access technology name from the last fresh `+QIND: "act"` report (full URC mode).
pub(crate) fn reported_access(com_port: &str) -> Option<String> {
    access_reports().get(com_port).filter(|(_, at)| at.elapsed() < QIND_REFRESH).map(|(act, _)| act.clone())
}

/// The `+QIND: "act"` name as the AT+COPS? access technology (0 = GSM, 2 = 3G, 7 = LTE).
fn access_technology_code(act: &str) -> Option<u8> {
    match act.to_ascii_uppercase().as_str() {
        "GSM" | "GPRS" => Some(0),
        "EDGE" => Some(3),
        "LTE" | "FDD LTE" | "TDD LTE" | "CAT-M" | "NB-IOT" => Some(7),
        "" | "UNKNOWN" | "NONE" | "NOSERVICE" => None,
        _ => Some(2),
    }
}

fn sim_removed_at() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, Instant>> {
    static REMOVED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, Instant>>> = std::sync::OnceLock::new();
    REMOVED.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// URC mode: `+QSIMSTAT: 1,0` / `+CPIN: NOT INSERTED` / `+CPIN: NOT READY` (false) or
/// `+QSIMSTAT: 1,1` / `+CPIN: READY` (true).
pub(crate) fn note_sim_presence_urc(com_port: &str, present: bool) {
    if !urc_mode() {
        return;
    }
    let mut removed = sim_removed_at();
    let changed = if present {
        removed.remove(com_port).is_some()
    } else if removed.contains_key(com_port) {
        false
    } else {
        removed.insert(com_port.to_string(), Instant::now());
        true
    };
    drop(removed);
    if changed {
        sim_events().insert(com_port.to_string(), Instant::now());
        operator_reports().remove(com_port);
    }
}

fn sim_events() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, Instant>> {
    static EVENTS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, Instant>>> = std::sync::OnceLock::new();
    EVENTS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// When the module last reported its SIM leaving or arriving on this port.
pub(crate) fn sim_event_at(com_port: &str) -> Option<Instant> {
    sim_events().get(com_port).copied()
}

/// Full URC mode: a SIM is polled with AT+CPIN? only this often unless the module reports a change.
pub(crate) const URC_SIM_FALLBACK: Duration = Duration::from_secs(30);

/// How long the module has reported its SIM slot empty (URC mode only).
pub(crate) fn sim_removed_for(com_port: &str) -> Option<Duration> {
    sim_removed_at().get(com_port).map(Instant::elapsed)
}

/// A SIM bank swapping cards reports the slot empty, then the next SIM within seconds; a reboot
/// in between only delays it (local 12-13: CME 13 reboots of 32 ports, new SIMs 95 s later).
pub(crate) const SIM_SWAP_WAIT: Duration = Duration::from_secs(60);

type SmsReadRequests = (mpsc::UnboundedSender<String>, std::sync::Mutex<Option<mpsc::UnboundedReceiver<String>>>);

fn sms_read_requests() -> &'static SmsReadRequests {
    static REQUESTS: std::sync::OnceLock<SmsReadRequests> = std::sync::OnceLock::new();
    REQUESTS.get_or_init(|| {
        let (tx, rx) = mpsc::unbounded_channel();
        (tx, std::sync::Mutex::new(Some(rx)))
    })
}

fn sms_reports() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, Instant>> {
    static REPORTS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, Instant>>> = std::sync::OnceLock::new();
    REPORTS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// Asks the SMS reader to read this port now (URC mode).
pub(crate) fn request_sms_read(com_port: &str) {
    sms_reports().insert(com_port.to_string(), Instant::now());
    let _ = sms_read_requests().0.send(com_port.to_string());
}

/// Whether the module reported a new SMS (or a ready SMS store) on this port within `window`.
pub(crate) fn sms_reported_within(com_port: &str, window: Duration) -> bool {
    sms_reports().get(com_port).is_some_and(|at| at.elapsed() < window)
}

/// The receiving end for the SMS reader; `None` after the first call.
pub(crate) fn take_sms_read_requests() -> Option<mpsc::UnboundedReceiver<String>> {
    sms_read_requests().1.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// IMS state of a SIM as last seen by the IMS watchdog.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ImsWatch {
    pub registered: bool,
    /// When `registered` last changed (first check for a new SIM).
    pub since: Instant,
    /// Last successful AT+QCFG="ims" reading.
    pub checked: Instant,
    pub reattaches: u32,
    pub last_reattach: Option<Instant>,
    pub first_seen: Instant,
    pub welcome_reattaches: u32,
}

pub(crate) fn ims_watch() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, ImsWatch>> {
    static WATCH: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, ImsWatch>>> =
        std::sync::OnceLock::new();
    WATCH.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// A number whose SIM lost IMS this long comes off the platforms until IMS is back: a WhatsApp
/// call it cannot take gets the number blacklisted (UK 12-12: COM63 went up after 10 min without IMS).
pub(crate) const IMS_LOST_REMOVE: Duration = Duration::from_secs(120);

/// Whether a SIM that needs IMS for calls may go on the platforms (UK: WhatsApp voice calls never
/// reached Three SIMs that registered on LTE band 20 without IMS).
pub(crate) fn ims_ready_for_platform(sim_id: &str) -> bool {
    ims_watch().get(sim_id).is_some_and(|watch| watch.registered)
}

/// How long a watched SIM has been without IMS, by a reading of the last minute (`None`:
/// registered, not watched or not read lately). UK 12-13 09:44: COM51 was taken off the platforms
/// on a 2-minute-old reading while it took a WhatsApp call, and the code it read had no order.
pub(crate) fn ims_lost_for(sim_id: &str) -> Option<Duration> {
    ims_watch().get(sim_id)
        .filter(|watch| !watch.registered && watch.checked.elapsed() <= Duration::from_secs(60))
        .map(|watch| watch.since.elapsed())
}

/// A call reached the SIM, so its IMS works whatever the last reading said.
pub(crate) fn note_call_reached(sim_id: &str) {
    if let Some(watch) = ims_watch().get_mut(sim_id) {
        if !watch.registered {
            watch.registered = true;
            watch.since = Instant::now();
        }
    }
}

#[cfg(test)]
mod sim_pacing_tests {
    use super::*;

    #[test]
    fn many_ports_failing_together_hold_reboots() {
        let pacing = SimPacing { state: Default::default() };
        for port in 1..SimPacing::OUTAGE_PORTS {
            assert!(!pacing.note_failure(&format!("COM{}", port)));
        }
        assert!(pacing.note_failure("COM99"));
        assert!(!pacing.take_reboot_slot());
    }

    #[test]
    fn ports_stuck_in_cme13_do_not_renew_an_outage() {
        let pacing = SimPacing { state: Default::default() };
        let earlier = Instant::now() - Duration::from_secs(90);
        {
            let mut state = pacing.state.lock().unwrap();
            for port in 1..=50 {
                state.failures.insert(format!("COM{}", port), (earlier, earlier));
            }
        }
        for port in 1..=50 {
            assert!(!pacing.note_failure(&format!("COM{}", port)));
        }
        assert!(pacing.take_reboot_slot());
    }

    #[test]
    fn an_outage_holds_reboots_for_one_minute_at_most() {
        let pacing = SimPacing { state: Default::default() };
        {
            let mut state = pacing.state.lock().unwrap();
            state.outage_started = Some(Instant::now() - Duration::from_secs(70));
            state.outage_until = Some(Instant::now() - Duration::from_secs(10));
        }
        for port in 1..=20 {
            assert!(!pacing.note_failure(&format!("COM{}", port)));
        }
        assert!(pacing.take_reboot_slot());
    }

    #[test]
    fn cme13_answers_the_quick_probe() {
        assert_eq!(Modem::classify_quick_probe("\r\n+CME ERROR: 13\r\n"), QuickProbe::Present);
        assert_eq!(Modem::classify_quick_probe("\r\n+CPIN: READY\r\n\r\nOK\r\n"), QuickProbe::Present);
        assert_eq!(Modem::classify_quick_probe("\r\n+CME ERROR: 10\r\n"), QuickProbe::NoSim);
        assert_eq!(Modem::classify_quick_probe("\r\n+CPIN: READY\r\n"), QuickProbe::NoAnswer);
        assert_eq!(Modem::classify_quick_probe(""), QuickProbe::NoAnswer);
    }

    #[test]
    fn reboots_are_limited_per_minute() {
        let pacing = SimPacing { state: Default::default() };
        for _ in 0..SimPacing::REBOOTS_PER_MINUTE {
            assert!(pacing.take_reboot_slot());
        }
        assert!(!pacing.take_reboot_slot());
        assert!(Modem::touches_sim("AT+CPIN?\r\n"));
        assert!(!Modem::touches_sim("AT+CSQ\r\n"));
    }
}

/// Result of the recovery worker's short AT+CPIN? exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickProbe {
    NoAnswer,
    /// The module answers but reports no SIM inserted.
    NoSim,
    Present,
}

const TERMINATORS: &[&[u8]] = &[
    b"\r\nOK\r\n",
    b"\r\nERROR\r\n",
    b"\r\n> ",
    b"\r\n+CME ERROR",
    b"\r\n+CMS ERROR",
    b"\r\nESIM\r\n",
    // Multi-SIM `ath?` reply carries no trailing OK.
    b"\r\nMSIM",
    // AT+QFUPL "ready to receive binary data" prompt (used for MMS attachment upload).
    b"CONNECT\r\n",
];

/// Terminators that have a variable-length error code after the prefix.
/// When matched, we scan ahead for the trailing `\r\n` to include the full error message.
const ERROR_TERMINATORS: &[&[u8]] = &[b"\r\n+CME ERROR", b"\r\n+CMS ERROR"];

/// Terminators considered for raw-byte responses (e.g. `AT+QFDWL`).
///
/// Deliberately excludes `CONNECT\r\n` and `\r\n> `: those are interim prompts
/// that precede the actual binary payload, not completion markers. Since raw
/// downloads arrive over several serial reads, the `CONNECT\r\n` prompt often
/// lands in `line_buf` on its own before any payload bytes have arrived; if it
/// were accepted as a terminator here, the raw response would be dispatched
/// with just `"CONNECT\r\n"` and no payload, well before the download actually
/// completes.
const RAW_TERMINATORS: &[&[u8]] = &[
    b"\r\nOK\r\n",
    b"\r\nERROR\r\n",
    b"\r\n+CME ERROR",
    b"\r\n+CMS ERROR",
];

const MAX_RETRIES: u32 = 3;
const RETRY_DELAY: Duration = Duration::from_millis(500);
/// Commands answered from the remote SIM bank (UK modules, SIMs in HK) wait on internet round trips.
const SIM_COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_LINE_BUF: usize = 64 * 1024;

/// Shared routing state between the background reader task and the command processor.
/// When `response_tx` is `Some`, bytes from the serial port are buffered for the command.
/// When `raw_response_tx` is `Some`, raw bytes are buffered (for binary transfers like AT+QFDWL).
/// When both are `None`, complete lines are dispatched as URCs via `urc_tx`.
struct ReaderState {
    response_tx: Option<tokio::sync::oneshot::Sender<io::Result<String>>>,
    raw_response_tx: Option<tokio::sync::oneshot::Sender<io::Result<Vec<u8>>>>,
}

pub struct Modem {
    pub name: String,
    pub com_port: String,
    pub baud_rate: u32,
    /// The HashMap key used when this modem has no SIM (e.g. "fallback_sim_3")
    pub fallback_key: String,
    command_tx: mpsc::UnboundedSender<ATCommand>,
    pub sim_id: RwLock<Option<String>>,
    _connection_state: Arc<RwLock<ConnectionState>>,
    /// Write half of the serial stream. `None` while disconnected.
    write_half: Arc<Mutex<Option<WriteHalf<SerialStream>>>>,
    /// Shared routing state for the background reader task.
    reader_state: Arc<Mutex<ReaderState>>,
    /// Serializes ownership of `reader_state.response_tx` across the queued
    /// command processor and the raw multi-step senders (`send_pdu_atomic`,
    /// `upload_file`, `send_http_url`, `fetch_mms_content_via_requestheader`).
    /// Without this, a queued command (e.g. the periodic AT+CCID health check)
    /// can release the write lock before its response arrives, letting another
    /// sender overwrite `response_tx` and steal that response -- observed as
    /// e.g. an MMS `AT+QFUPL` CONNECT-prompt wait receiving a `+CCID` reply.
    command_lock: Arc<Mutex<()>>,
    /// URC sender (background reader holds a clone; kept here for test injection).
    _urc_tx: mpsc::UnboundedSender<String>,
    /// URC receiver — subscribed to by the ModemManager URC handler task.
    pub urc_rx: Arc<Mutex<mpsc::UnboundedReceiver<String>>>,
    /// Call ID of the active outbound call, set by manager after ATD succeeds.
    pub outbound_call_id: Arc<tokio::sync::Mutex<Option<String>>>,
    /// Cancel sender for the CLCC polling task; send () to stop polling (e.g. on user hangup).
    pub outbound_poll_cancel_tx: Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    /// Becomes true when the CLCC poller observes stat=0 (remote answered the call).
    pub outbound_call_answered: Arc<tokio::sync::Mutex<bool>>,
    /// Call ID of the current inbound call, set by the URC handler on RING and
    /// cleared when the call ends. Lets a manual `/calls/answer` request update
    /// the same DB/SSE/recording state that auto-answer would.
    pub inbound_call_id: Arc<tokio::sync::Mutex<Option<String>>>,
    /// Cancel sender for the pending auto-answer delay; fired when the call is
    /// answered manually before the timer elapses, so the URC handler does not
    /// also send ATA.
    pub inbound_auto_answer_cancel_tx: Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    /// True once the current inbound call has been answered, by either path.
    pub inbound_call_answered: Arc<std::sync::atomic::AtomicBool>,
    /// Cancel sender for the inbound call's 30s recording timer, shared so a
    /// manually-started recording is still stopped/downloaded by the URC
    /// handler's NO CARRIER cleanup.
    pub inbound_recording_cancel_tx: Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    pub voice_otp_call_id: tokio::sync::Mutex<Option<String>>,
    voice_otp_microphone_state: tokio::sync::Mutex<Option<(String, bool)>>,
    pub voice_otp_cancel_tx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    pub voice_otp_finishing: std::sync::atomic::AtomicBool,
    pub voice_otp_dtmf_sent: std::sync::atomic::AtomicBool,
    /// Set by a +CME 10/13/50 CPIN reply, cleared by CPIN READY; stale SIM rows must not be shown meanwhile.
    pub sim_absence_suspected: std::sync::atomic::AtomicBool,
    /// The configured SMS storage could not be selected at init (SIM still busy).
    sms_storage_pending: std::sync::atomic::AtomicBool,
    /// Set after a SIM swap: module memory still holds the previous SIM's SMS.
    pub clear_stored_sms_pending: std::sync::atomic::AtomicBool,
    /// Last time any byte arrived from the serial port.
    last_rx: Arc<std::sync::Mutex<Instant>>,
    /// Held from AT+CMGL to AT+CMGD: a second reader deleting by index could remove an SMS
    /// that arrived in a freed slot in between.
    sms_read_lock: tokio::sync::Mutex<()>,
    /// Receives the `+CUSD:` URC, which arrives after the AT+CUSD command's OK.
    pub ussd_reply_tx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<String>>>,
    /// Reader task handle so we can abort and release COM resources on drop.
    reader_task: Mutex<Option<JoinHandle<()>>>,
    /// Command processor task handle so it does not outlive modem shutdown.
    command_task: Mutex<Option<JoinHandle<()>>>,
    /// If true, force COPS 46001 when IMSI MCC is 234/235.
    force_uk_mcc_to_46001: bool,
    /// Oneshot sender for the in-flight MMS send, resolved by the URC handler when
    /// the modem emits the async `+QMMSEND: <err>,<httprsp>` completion notification.
    pending_mms: Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<(i32, i32)>>>>,
    /// Oneshot sender for the in-flight FTP login completion, resolved by the URC
    /// handler when the modem emits `+QFTPOPEN: <err>,<protocol_error>`.
    pending_ftp_open: Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<(i32, i32)>>>>,
    /// Oneshot sender for the in-flight FTP download completion, resolved by the URC
    /// handler when the modem emits `+QFTPGET: <err>,<transferlen>`.
    pending_ftp_get: Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<(i32, i64)>>>>,
    /// Oneshot sender for the in-flight MMS content fetch, resolved by the URC handler
    /// when the modem emits the async `+QHTTPGET: <err>,<httprsp>,<content_length>`
    /// completion notification.
    pending_http_get:
        Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<(i32, i32, i64)>>>>,
    /// Oneshot sender for the in-flight `AT+QHTTPREADFILE`, resolved by the URC handler
    /// when the modem emits the async `+QHTTPREADFILE: <err>` completion notification.
    /// `AT+QHTTPREADFILE` returns `OK` as soon as the command is accepted, not once the
    /// file is actually written -- issuing `AT+QFDWL` right after that `OK` races the file
    /// write for larger downloads (observed on real hardware as a 0-byte file via QFDWL).
    pending_http_readfile: Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<i32>>>>,
    /// Machine type from `ath?`; `None` until a probe gives a definite answer.
    pub machine_type: RwLock<Option<MachineType>>,
    /// True while this port is in eSIM-management mode (SMS/recheck suspended).
    pub esim_mode: RwLock<bool>,
    /// Number of commands currently queued or in-flight in `command_processor`.
    /// Used by `send_command_priority` to fail fast (instead of piling on more
    /// queued commands) when a modem's single-lane queue is already backlogged --
    /// e.g. by a slow/unresponsive modem or overlapping status-refresh requests.
    /// Without this, a caller's outer `tokio::time::timeout` giving up does NOT
    /// cancel the already-queued command; it still runs to completion (with its
    /// own internal retries), so repeated polling can pile up an ever-growing
    /// backlog that never drains.
    pending_commands: Arc<AtomicUsize>,
    ftp_uploader: ftp_uploader::FtpUploader,
    /// First time each still-incomplete multipart SMS (sender, reference, total)
    /// was seen in storage. Its fragments are kept until all parts arrive or
    /// `INCOMPLETE_MULTIPART_TIMEOUT` passes.
    incomplete_multipart_seen: std::sync::Mutex<std::collections::HashMap<(String, u16, u8), Instant>>,
    /// Storage selected by `AT+CPMS`. A list is retried after this selection succeeds.
    sms_storage: std::sync::Mutex<Option<SmsStorage>>,
}

/// How long to wait for the missing parts of a multipart SMS before storing
/// the parts received so far. Operators sometimes deliver parts minutes apart.
const INCOMPLETE_MULTIPART_TIMEOUT: Duration = Duration::from_secs(30 * 60);

impl Modem {
    pub async fn new(
        com_port: &str,
        baud_rate: u32,
        name: &str,
        index: usize,
        force_uk_mcc_to_46001: bool,
    ) -> io::Result<Self> {
        let serial_stream = Self::create_serial_connection(com_port, baud_rate).await?;
        let (read_half, write_half_stream) = tokio::io::split(serial_stream);

        let (command_tx, command_rx) = mpsc::unbounded_channel::<ATCommand>();
        let (urc_tx, urc_rx) = mpsc::unbounded_channel::<String>();

        let write_half = Arc::new(Mutex::new(Some(write_half_stream)));
        let connection_state = Arc::new(RwLock::new(ConnectionState::Connected));
        let reader_state = Arc::new(Mutex::new(ReaderState {
            response_tx: None,
            raw_response_tx: None,
        }));

        // Spawn background reader task — owns ReadHalf, routes bytes to commands or URC channel
        let last_rx = Arc::new(std::sync::Mutex::new(Instant::now()));
        let reader_task = tokio::spawn({
            let reader_state = reader_state.clone();
            let urc_tx = urc_tx.clone();
            let write_half = write_half.clone();
            let connection_state = connection_state.clone();
            let name_c = name.to_string();
            let com_port_c = com_port.to_string();
            let last_rx = last_rx.clone();
            async move {
                Self::reader_task_main(
                    read_half,
                    reader_state,
                    urc_tx,
                    write_half,
                    name_c,
                    com_port_c,
                    baud_rate,
                    connection_state,
                    last_rx,
                )
                .await;
            }
        });

        // Spawn sequential command processor
        let pending_commands = Arc::new(AtomicUsize::new(0));
        let command_lock = Arc::new(Mutex::new(()));
        let command_task = tokio::spawn({
            let write_half = write_half.clone();
            let reader_state = reader_state.clone();
            let name_c = name.to_string();
            let pending_commands = pending_commands.clone();
            let command_lock = command_lock.clone();
            async move {
                Self::command_processor(command_rx, write_half, reader_state, name_c, pending_commands, command_lock).await;
            }
        });

        info!("device:{}, com:{} connected successfully", name, com_port);

        Ok(Modem {
            name: name.to_string(),
            com_port: com_port.to_string(),
            baud_rate,
            fallback_key: format!("fallback_sim_{}", index),
            command_tx,
            sim_id: RwLock::new(None),
            _connection_state: connection_state,
            write_half,
            reader_state,
            command_lock,
            _urc_tx: urc_tx,
            urc_rx: Arc::new(Mutex::new(urc_rx)),
            outbound_call_id: Arc::new(tokio::sync::Mutex::new(None)),
            outbound_poll_cancel_tx: Arc::new(tokio::sync::Mutex::new(None)),
            outbound_call_answered: Arc::new(tokio::sync::Mutex::new(false)),
            inbound_call_id: Arc::new(tokio::sync::Mutex::new(None)),
            inbound_auto_answer_cancel_tx: Arc::new(tokio::sync::Mutex::new(None)),
            inbound_call_answered: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            inbound_recording_cancel_tx: Arc::new(tokio::sync::Mutex::new(None)),
            voice_otp_call_id: tokio::sync::Mutex::new(None),
            voice_otp_microphone_state: tokio::sync::Mutex::new(None),
            voice_otp_cancel_tx: tokio::sync::Mutex::new(None),
            voice_otp_finishing: std::sync::atomic::AtomicBool::new(false),
            voice_otp_dtmf_sent: std::sync::atomic::AtomicBool::new(false),
            sim_absence_suspected: std::sync::atomic::AtomicBool::new(false),
            sms_storage_pending: std::sync::atomic::AtomicBool::new(false),
            clear_stored_sms_pending: std::sync::atomic::AtomicBool::new(false),
            last_rx,
            sms_read_lock: tokio::sync::Mutex::new(()),
            ussd_reply_tx: tokio::sync::Mutex::new(None),
            reader_task: Mutex::new(Some(reader_task)),
            command_task: Mutex::new(Some(command_task)),
            force_uk_mcc_to_46001,
            pending_mms: Arc::new(tokio::sync::Mutex::new(None)),
            pending_ftp_open: Arc::new(tokio::sync::Mutex::new(None)),
            pending_ftp_get: Arc::new(tokio::sync::Mutex::new(None)),
            pending_http_get: Arc::new(tokio::sync::Mutex::new(None)),
            pending_http_readfile: Arc::new(tokio::sync::Mutex::new(None)),
            ftp_uploader: ftp_uploader::FtpUploader::new(ftp_uploader::FtpUploadConfig {
                host: "47.237.101.133".to_string(),
                port: 21,
                username: "ftpuser".to_string(),
                password: "ftpuser".to_string(),
                timeout: Duration::from_secs(60),
                passive: true,
            }),
            machine_type: RwLock::new(None),
            esim_mode: RwLock::new(false),
            pending_commands,
            incomplete_multipart_seen: std::sync::Mutex::new(std::collections::HashMap::new()),
            sms_storage: std::sync::Mutex::new(None),
        })
    }
}

impl Drop for Modem {
    fn drop(&mut self) {
        if let Some(task) = self.reader_task.get_mut().take() { task.abort(); }
        if let Some(task) = self.command_task.get_mut().take() { task.abort(); }
    }
}

async fn stop_serial_task(task: &Mutex<Option<JoinHandle<()>>>) {
    let mut handle = task.lock().await;
    if let Some(task) = handle.take() {
        task.abort();
        let _ = task.await;
    }
}

impl Modem {
    /// Release the serial port immediately, without waiting for every `Arc<Modem>`
    /// clone to be dropped. The reader task auto-reconnects on I/O errors, so a
    /// lingering clone would otherwise keep re-opening the COM port and block any
    /// attempt to re-initialize the modem on it.
    pub async fn shutdown(&self) {
        stop_serial_task(&self.command_task).await;
        stop_serial_task(&self.reader_task).await;
        *self.write_half.lock().await = None;
        *self._connection_state.write().await = ConnectionState::Disconnected;
    }
}

/// eSIM machine support. On these devices each COM port has two modes: a normal
/// SMS mode and an eSIM-management mode. The mode is toggled with vendor AT
/// commands over the same serial port; the actual eUICC/profile work is done
/// out-of-band via lpac over PC/SC. See esim_feature_design.txt.
impl Modem {
    /// Whether this port has been detected as an eSIM machine.
    pub async fn is_esim_capable(&self) -> bool {
        *self.machine_type.read().await == Some(MachineType::Esim)
    }

    /// Whether this port is currently in eSIM-management mode.
    pub async fn is_esim_mode(&self) -> bool {
        *self.esim_mode.read().await
    }

    async fn set_esim_mode(&self, on: bool) {
        *self.esim_mode.write().await = on;
    }

    /// Detect the machine type with `ath?` (`ESIM`, `MSIM`, or `ERROR` for a
    /// normal machine). Live replies override cached types; an
    /// unanswered probe falls back to the last persisted type without caching.
    pub async fn detect_machine_type(&self) -> MachineType {
        let probed = self.probe_machine_type().await;
        if probed != MachineType::Unknown {
            return probed;
        }
        match crate::db::get_port_hardware(&self.com_port).await {
            Ok(Some(hw)) => MachineType::from_db(&hw.machine_type),
            _ => MachineType::Unknown,
        }
    }

    pub async fn probe_machine_type(&self) -> MachineType {
        if self.is_esim_mode().await {
            if let Some(cached) = *self.machine_type.read().await {
                return cached;
            }
        }
        // A port in eSIM mode does not answer AT commands.
        let probed = if self.is_esim_mode().await {
            MachineType::Unknown
        } else {
            match tokio::time::timeout(Duration::from_secs(5), self.send_command("ath?\r\n")).await {
                Ok(Ok(resp)) => {
                    let detected = MachineType::from_type_reply(&resp);
                    if detected != MachineType::Unknown {
                        let reply = Self::format_log(resp.trim());
                        if let Err(e) = crate::db::upsert_port_machine_type(
                            &self.com_port,
                            detected.as_str(),
                            Some(&reply),
                        )
                        .await
                        {
                            warn!("[{}] failed to persist machine type: {}", self.com_port, e);
                        }
                    }
                    detected
                }
                _ => MachineType::Unknown,
            }
        };
        if probed != MachineType::Unknown {
            *self.machine_type.write().await = Some(probed);
        }
        probed
    }

    pub async fn detect_esim_capability(&self) -> bool {
        self.probe_machine_type().await == MachineType::Esim
    }

    /// Send a single mode-switch command (e.g. `atl6`) and require an `OK` reply.
    async fn send_switch_command(&self, cmd: &str) -> io::Result<()> {
        const SWITCH_TIMEOUT_SECS: u64 = 10;
        let started = Instant::now();
        let full = format!("{}\r\n", cmd);
        let resp = tokio::time::timeout(Duration::from_secs(SWITCH_TIMEOUT_SECS), self.send_command(&full))
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "{} timed out after {} ms",
                        cmd,
                        started.elapsed().as_millis()
                    ),
                )
            })??;
        if resp.contains("OK") {
            debug!(
                "[{}] switch {} ok in {} ms: {}",
                self.com_port,
                cmd,
                started.elapsed().as_millis(),
                Self::format_log(&resp)
            );
            Ok(())
        } else {
            warn!(
                "[{}] switch {} non-ok in {} ms: {}",
                self.com_port,
                cmd,
                started.elapsed().as_millis(),
                Self::format_log(&resp)
            );
            Err(io::Error::other(format!(
                "{} did not return OK: {}",
                cmd,
                Self::format_log(&resp)
            )))
        }
    }

    /// Enter eSIM-management mode: `atl6` then `ath7`. A Windows smart-card
    /// device appears after `ath7`. Sets `esim_mode` on success.
    pub async fn esim_enter(&self) -> io::Result<()> {
        // Mark as eSIM-busy before switching so periodic SIM probes skip this port
        // while atl6/ath7 are in flight.
        self.set_esim_mode(true).await;

        if let Err(e) = self.send_switch_command("atl6").await {
            self.set_esim_mode(false).await;
            return Err(e);
        }

        if let Err(e) = self.send_switch_command("ath7").await {
            self.set_esim_mode(false).await;
            return Err(e);
        }

        Ok(())
    }

    /// Exit eSIM-management mode: `atl7` then `ath6`. Always clears `esim_mode`
    /// (even on partial failure) so the port is never left flagged as busy.
    pub async fn esim_exit(&self) -> io::Result<()> {
        let r1 = self.send_switch_command("atl7").await;
        let r2 = self.send_switch_command("ath6").await;
        self.set_esim_mode(false).await;
        match (r1, r2) {
            (Ok(_), Ok(_)) => Ok(()),
            (Err(e1), Ok(_)) => {
                let msg = e1.to_string().to_ascii_lowercase();
                if msg.contains("atl7") && msg.contains("timed out") {
                    log::warn!(
                        "[{}] atl7 timed out but ath6 succeeded; treating exit as recovered",
                        self.com_port
                    );
                    Ok(())
                } else {
                    Err(e1)
                }
            }
            (Ok(_), Err(e2)) => Err(e2),
            (Err(e1), Err(e2)) => Err(io::Error::other(format!(
                "exit failed (atl7: {}; ath6: {})",
                e1, e2
            ))),
        }
    }

    /// Abnormal-state recovery: `ath0` restores factory defaults. Clears `esim_mode`.
    pub async fn esim_reset(&self) -> io::Result<()> {
        let r = self.send_switch_command("ath0").await;
        self.set_esim_mode(false).await;
        r
    }
}

#[cfg(test)]
mod serial_reopen_tests {
    use super::*;

    #[tokio::test]
    async fn msim_shutdown_waits_for_task_resources_to_drop() {
        struct Resource(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Resource {
            fn drop(&mut self) { self.0.store(true, Ordering::SeqCst); }
        }
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let resource = Resource(released.clone());
        let (started, ready) = tokio::sync::oneshot::channel();
        let task = Mutex::new(Some(tokio::spawn(async move {
            let _resource = resource;
            let _ = started.send(());
            futures_util::future::pending::<()>().await;
        })));
        ready.await.unwrap();
        stop_serial_task(&task).await;
        assert!(released.load(Ordering::SeqCst));
        stop_serial_task(&task).await;
    }

    #[tokio::test]
    async fn msim_cancelled_queued_selection_never_executes() {
        let (sender, receiver) = mpsc::unbounded_channel();
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        drop(response_rx);
        sender.send(ATCommand { command: "ath4\r\n".into(), response_tx,
            _priority: 5, retries: 0, counted: true }).unwrap();
        drop(sender);
        let count = Arc::new(AtomicUsize::new(1));
        let result = tokio::time::timeout(Duration::from_millis(100), Modem::command_processor(
            receiver, Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(ReaderState { response_tx: None, raw_response_tx: None })),
            "cancelled-selection-test".into(), count.clone(), Arc::new(Mutex::new(())),
        )).await;
        assert!(result.is_ok(), "a cancelled command attempted execution/retry");
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[ignore = "requires MODEM_TEST_PORT and exclusive access to a port with a ready SIM"]
    async fn serial_port_reopens_with_ready_sim() {
        let port = std::env::var("MODEM_TEST_PORT").expect("set MODEM_TEST_PORT");
        for cycle in 0..2 {
            assert!(Modem::quick_probe_port(&port, 115200).await, "quick probe cycle {cycle}");
            tokio::time::sleep(Duration::from_millis(500)).await;
            let modem = Modem::new(&port, 115200, "serial_reopen_test", 0, false)
                .await.expect("open test modem");
            assert!(modem.is_responsive().await, "AT cycle {cycle}");
            assert_eq!(modem.get_sim_status().await.unwrap().as_deref(), Some("READY"));
            assert!(modem.get_sim_iccid().await.unwrap().is_some());
            modem.shutdown().await;
            drop(modem);
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

impl Modem {
    const SERIAL_OPEN_TIMEOUT_SECS: u64 = 20;

    async fn create_serial_connection(com_port: &str, baud_rate: u32) -> io::Result<SerialStream> {
        let port_name = crate::config::resolve_serial_path(com_port);
        let port_name_for_err = port_name.clone();
        let open_task = tokio::task::spawn_blocking(move || {
            tokio_serial::new(&port_name, baud_rate)
                .timeout(Duration::from_secs(10))
                .flow_control(tokio_serial::FlowControl::None)
                .open_native_async()
                .map_err(|e| {
                    let kind = match e.kind() {
                        tokio_serial::ErrorKind::Io(kind) => kind,
                        _ => io::ErrorKind::Other,
                    };
                    io::Error::new(kind, format!("Failed to open {}: {}", port_name, e))
                })
        });

        match tokio::time::timeout(
            Duration::from_secs(Self::SERIAL_OPEN_TIMEOUT_SECS),
            open_task,
        )
        .await
        {
            Ok(joined) => match joined {
                Ok(result) => result,
                Err(e) => Err(io::Error::other(format!(
                    "Serial open worker failed for {}: {}",
                    port_name_for_err, e
                ))),
            },
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "Opening serial port {} timed out after {}s",
                    com_port,
                    Self::SERIAL_OPEN_TIMEOUT_SECS
                ),
            )),
        }
    }

    /// Open briefly, send one AT line, return the raw response (or None on open/IO failure).
    async fn quick_probe_exchange(com_port: &str, baud_rate: u32, command: &[u8]) -> Option<String> {
        const OPEN_TIMEOUT: Duration = Duration::from_secs(2);
        const READ_TIMEOUT: Duration = Duration::from_millis(300);
        const RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);
        const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

        let open_result = tokio::time::timeout(
            OPEN_TIMEOUT,
            tokio::task::spawn_blocking({
                let port = crate::config::resolve_serial_path(com_port);
                move || {
                    tokio_serial::new(&port, baud_rate)
                        .timeout(READ_TIMEOUT)
                        .flow_control(tokio_serial::FlowControl::None)
                        .open_native_async()
                        .map_err(|e| io::Error::other(format!("Failed to open {}: {}", port, e)))
                }
            }),
        )
        .await;

        let mut stream = match open_result {
            Ok(Ok(Ok(stream))) => stream,
            _ => return None,
        };

        // Drain any stale bytes that may be sitting in the port buffer.
        let mut drain = [0u8; 256];
        while let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_millis(100), stream.read(&mut drain)).await
        {
            if n == 0 {
                break;
            }
        }

        // A write to a module that is re-enumerating on USB can block forever; that froze the
        // port's recovery worker (and its probe slot) for good.
        if !matches!(tokio::time::timeout(WRITE_TIMEOUT, async {
            stream.write_all(command).await?;
            stream.flush().await
        }).await, Ok(Ok(()))) {
            return None;
        }

        let mut buf = [0u8; 512];
        let mut response = String::new();
        let deadline = tokio::time::Instant::now() + RESPONSE_TIMEOUT;
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), stream.read(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => {
                    response.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if response.contains("\r\nOK\r\n") || response.contains("\r\nERROR") {
                        break;
                    }
                }
                _ => break,
            }
        }
        Some(response)
    }

    /// True when a bare AT exchange proves the module is answering. Used after
    /// AT+CFUN=1,1: SIM may still return CME 10/13/14 on CPIN while the UART is fine.
    pub(crate) fn modem_answered_at(response: &str) -> bool {
        let upper = response.to_uppercase();
        upper.contains("OK") || upper.contains("ERROR")
    }

    /// Post-reset / exclusive-handle liveness: plain AT. External serial tools
    /// also use AT, so this matches what operators observe when "the COM is normal".
    pub async fn quick_probe_alive(com_port: &str, baud_rate: u32) -> bool {
        Self::quick_probe_exchange(com_port, baud_rate, b"AT\r\n")
            .await
            .is_some_and(|response| Self::modem_answered_at(&response))
    }

    /// Quick probe used by the reconnection worker: open a port with a short
    /// timeout, send AT+CPIN?, and report whether a SIM (or at least a modem
    /// responding to CPIN) is present. This avoids the ~10-20 second cost of a
    /// full modem initialization on every empty port.
    pub async fn quick_probe_port(com_port: &str, baud_rate: u32) -> bool {
        Self::quick_probe_state(com_port, baud_rate).await == QuickProbe::Present
    }

    /// Opens an empty slot's port for `listen_for_sim`. A handle closed a moment ago is released
    /// late on Windows, so the open is retried for a few seconds.
    pub async fn open_sim_listener(com_port: &str, baud_rate: u32) -> Option<SerialStream> {
        for attempt in 0..6 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            let opened = tokio::time::timeout(
                Duration::from_secs(2),
                tokio::task::spawn_blocking({
                    let port = crate::config::resolve_serial_path(com_port);
                    move || {
                        tokio_serial::new(&port, baud_rate)
                            .timeout(Duration::from_millis(300))
                            .flow_control(tokio_serial::FlowControl::None)
                            .open_native_async()
                    }
                }),
            )
            .await;
            if let Ok(Ok(Ok(stream))) = opened {
                return Some(stream);
            }
        }
        None
    }

    async fn write_listener_command(stream: &mut SerialStream, command: &[u8]) -> bool {
        matches!(tokio::time::timeout(Duration::from_secs(2), async {
            stream.write_all(command).await?;
            stream.flush().await
        }).await, Ok(Ok(())))
    }

    /// Full URC mode, port without a SIM: waits for the module's SIM reports instead of polling
    /// AT+CPIN?. True after `+CPIN: READY`, or once an inserted slot has had 30 s to become READY.
    pub async fn listen_for_sim(com_port: &str, mut stream: SerialStream, window: Duration) -> bool {
        const READY_WAIT: Duration = Duration::from_secs(30);
        // READY may have been reported while the port was closed: ask once the slot shows a card.
        const CPIN_AFTER: Duration = Duration::from_secs(3);
        // Reporting is off after every module reboot; the query reads the card-detect pin, not the SIM.
        if !Self::write_listener_command(&mut stream, b"AT+QSIMSTAT=1;+QSIMSTAT?\r\n").await {
            return false;
        }
        let mut deadline = tokio::time::Instant::now() + window;
        let mut cpin_at: Option<tokio::time::Instant> = None;
        let mut inserted = false;
        let mut pending = String::new();
        let mut buf = [0u8; 256];
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return inserted;
            }
            if cpin_at.is_some_and(|at| at <= now) {
                cpin_at = None;
                if !Self::write_listener_command(&mut stream, b"AT+CPIN?\r\n").await {
                    return inserted;
                }
            }
            let until = cpin_at.map_or(deadline, |at| at.min(deadline));
            match tokio::time::timeout(until.saturating_duration_since(now), stream.read(&mut buf)).await {
                Ok(Ok(0)) => return false,
                Ok(Ok(n)) => pending.push_str(&String::from_utf8_lossy(&buf[..n])),
                Ok(Err(error)) if error.kind() == io::ErrorKind::TimedOut => continue,
                Ok(Err(_)) => return false,
                Err(_) => continue,
            }
            while let Some(end) = pending.find('\n') {
                let line: String = pending.drain(..=end).collect();
                match line.trim() {
                    "+CPIN: READY" => {
                        note_sim_presence_urc(com_port, true);
                        return true;
                    }
                    "+QSIMSTAT: 1,1" if !inserted => {
                        note_sim_presence_urc(com_port, true);
                        inserted = true;
                        let now = tokio::time::Instant::now();
                        deadline = deadline.max(now + READY_WAIT);
                        cpin_at = Some(now + CPIN_AFTER);
                    }
                    "+QSIMSTAT: 1,0" | "+CPIN: NOT INSERTED" | "+CPIN: NOT READY" => {
                        note_sim_presence_urc(com_port, false);
                        inserted = false;
                        cpin_at = None;
                    }
                    _ => {}
                }
            }
        }
    }

    pub async fn quick_probe_state(com_port: &str, baud_rate: u32) -> QuickProbe {
        let Some(response) = Self::quick_probe_exchange(com_port, baud_rate, b"AT+CPIN?\r\n").await
        else {
            return QuickProbe::NoAnswer;
        };
        let probe = Self::classify_quick_probe(&response);
        if probe == QuickProbe::NoAnswer && !response.trim().is_empty() {
            log::info!("[{}] quick probe got output but no final result: {:?}", com_port, response);
        }
        probe
    }

    fn classify_quick_probe(response: &str) -> QuickProbe {
        let upper = response.to_uppercase();
        if upper.contains("NOT INSERTED") || upper.contains("CME ERROR: 10\r") {
            return QuickProbe::NoSim;
        }
        // A "+CPIN:" without a final OK/ERROR can be an unsolicited report from a module whose
        // AT parser is stuck on the remote SIM (UK COM5: "Present" for 25 min, AT never answered).
        // CME 13 answers too: taken as silent, 51 such ports waited ~2 min each for the one
        // fallback init slot and their SIM recovery reboot never came.
        if upper.contains("\r\nOK") || upper.contains("ERROR") { QuickProbe::Present } else { QuickProbe::NoAnswer }
    }

    // ─── Background reader task ────────────────────────────────────────────────

    /// Long-lived task that owns the read half of the serial stream.
    /// Routes bytes: when `response_tx` is set → command-response buffer;
    ///               otherwise → URC channel, line by line.
    async fn reader_task_main(
        read_half: ReadHalf<SerialStream>,
        reader_state: Arc<Mutex<ReaderState>>,
        urc_tx: mpsc::UnboundedSender<String>,
        write_half: Arc<Mutex<Option<WriteHalf<SerialStream>>>>,
        name: String,
        com_port: String,
        baud_rate: u32,
        connection_state: Arc<RwLock<ConnectionState>>,
        last_rx: Arc<std::sync::Mutex<Instant>>,
    ) {
        let mut read_half = Some(read_half);
        let mut raw_buf = [0u8; 256];
        let mut line_buf: Vec<u8> = Vec::with_capacity(4096);
        while let Some(reader) = read_half.as_mut() {
            match reader.read(&mut raw_buf).await {
                Ok(0) => {
                    error!("Reader [{}]: EOF on serial port", name);
                    let ok = Self::reader_do_reconnect(
                        &mut read_half,
                        &write_half,
                        &reader_state,
                        &com_port,
                        baud_rate,
                        &connection_state,
                        &name,
                    )
                    .await;
                    line_buf.clear();
                    if !ok {
                        break;
                    }
                }
                Ok(n) => {
                    *last_rx.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
                    line_buf.extend_from_slice(&raw_buf[..n]);
                    // Raw-byte transfers (AT+QFDWL: MMS content, call recordings) can
                    // legitimately exceed MAX_LINE_BUF -- they're bounded by their own
                    // timeout in download_file(), not by this guard. Clearing the buffer
                    // mid-transfer would silently truncate the download (this previously
                    // corrupted MMS content fetches larger than 64KB). Only apply the
                    // overflow guard to string/URC-mode buffers.
                    let is_raw_mode = reader_state.lock().await.raw_response_tx.is_some();
                    if !is_raw_mode && line_buf.len() > MAX_LINE_BUF {
                        error!("Reader [{}]: buffer overflow, clearing", name);
                        let mut state = reader_state.lock().await;
                        if let Some(tx) = state.response_tx.take() {
                            let _ = tx.send(Err(io::Error::other("Buffer overflow")));
                        }
                        line_buf.clear();
                        continue;
                    }
                    Self::drain_reader_buf(&mut line_buf, &reader_state, &urc_tx, &name).await;
                }
                Err(e) => {
                    error!("Reader [{}]: read error: {}", name, e);
                    let ok = Self::reader_do_reconnect(
                        &mut read_half,
                        &write_half,
                        &reader_state,
                        &com_port,
                        baud_rate,
                        &connection_state,
                        &name,
                    )
                    .await;
                    line_buf.clear();
                    if !ok {
                        break;
                    }
                }
            }
        }
        error!("Reader task [{}] exiting", name);
    }

    /// Reconnect: notify any pending command, reset state, attempt up to 3 reconnects.
    /// Returns `true` on success, `false` after all attempts fail.
    async fn reader_do_reconnect(
        read_half: &mut Option<ReadHalf<SerialStream>>,
        write_half: &Arc<Mutex<Option<WriteHalf<SerialStream>>>>,
        reader_state: &Arc<Mutex<ReaderState>>,
        com_port: &str,
        baud_rate: u32,
        connection_state: &Arc<RwLock<ConnectionState>>,
        name: &str,
    ) -> bool {
        {
            let mut state = reader_state.lock().await;
            if let Some(tx) = state.response_tx.take() {
                let _ = tx.send(Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "Serial port disconnected",
                )));
            }
        }
        *connection_state.write().await = ConnectionState::Disconnected;
        *write_half.lock().await = None;
        drop(read_half.take());

        info!("Attempting to reconnect {} on {}", name, com_port);
        for attempt in 1..=3u32 {
            tokio::time::sleep(Duration::from_secs(2)).await;
            match Self::create_serial_connection(com_port, baud_rate).await {
                Ok(new_stream) => {
                    let (new_read, new_write) = tokio::io::split(new_stream);
                    *write_half.lock().await = Some(new_write);
                    *read_half = Some(new_read);
                    *connection_state.write().await = ConnectionState::Connected;
                    info!("Reconnected {} on {}", name, com_port);
                    return true;
                }
                Err(e) => {
                    error!("Reconnect attempt {} failed for {}: {}", attempt, name, e);
                }
            }
        }
        error!("Failed to reconnect {} after 3 attempts", name);
        false
    }

    /// Drain `line_buf`, routing its content to command response or URC channel.
    async fn drain_reader_buf(
        line_buf: &mut Vec<u8>,
        reader_state: &Arc<Mutex<ReaderState>>,
        urc_tx: &mpsc::UnboundedSender<String>,
        name: &str,
    ) {
        loop {
            let (has_str_tx, has_raw_tx) = {
                let state = reader_state.lock().await;
                (state.response_tx.is_some(), state.raw_response_tx.is_some())
            };
            if has_str_tx || has_raw_tx {
                // Command-response mode: buffer until we see a terminator. Raw-byte
                // responses (AT+QFDWL) use a restricted terminator set that excludes
                // the interim CONNECT\r\n prompt -- see RAW_TERMINATORS.
                let found = if has_raw_tx {
                    Self::find_raw_terminator(line_buf)
                } else {
                    Self::find_terminator(line_buf)
                };
                if let Some((term, pos)) = found {
                    // For error terminators (e.g. +CMS ERROR), scan ahead to include
                    // the full error code (e.g. "+CMS ERROR: 500") instead of cutting
                    // off at the prefix.
                    let end = if ERROR_TERMINATORS.contains(&term) {
                        let after_prefix = pos + term.len();
                        // Look for the trailing \r\n to capture the complete error line
                        if let Some(rn_pos) = line_buf[after_prefix..]
                            .windows(2)
                            .position(|w| w == b"\r\n")
                        {
                            after_prefix + rn_pos + 2
                        } else {
                            // Trailing \r\n not yet received — wait for more data
                            break;
                        }
                    } else {
                        pos + term.len()
                    };
                    let mut state = reader_state.lock().await;
                    if let Some(tx) = state.raw_response_tx.take() {
                        // Raw bytes mode (e.g. AT+QFDWL binary download)
                        let data = line_buf[..end].to_vec();
                        drop(state);
                        line_buf.drain(..end);
                        let _ = tx.send(Ok(data));
                    } else if let Some(tx) = state.response_tx.take() {
                        let response = String::from_utf8_lossy(&line_buf[..end]).into_owned();
                        debug!("RX [{}]: {}", name, Self::format_log(&response));
                        drop(state);
                        line_buf.drain(..end);
                        let _ = tx.send(Ok(response.clone()));
                        // Some modems (e.g. EC20F) embed call-state URCs like NO CARRIER
                        // inside the command response (before OK). Re-forward them so the
                        // URC handler can update the call record.
                        Self::forward_embedded_call_urcs(&response, urc_tx, name);
                    } else {
                        drop(state);
                        line_buf.drain(..end);
                    }
                    // Loop continues: remaining bytes may be URCs
                } else {
                    break; // Need more bytes
                }
            } else {
                // URC mode: dispatch one complete \r\n-terminated line per iteration
                if let Some(pos) = line_buf.windows(2).position(|w| w == b"\r\n") {
                    let line_bytes = line_buf[..pos].to_vec();
                    line_buf.drain(..pos + 2);
                    if !line_bytes.is_empty() {
                        let line = String::from_utf8_lossy(&line_bytes).into_owned();
                        let trimmed = line.trim().to_string();
                        if !trimmed.is_empty() {
                            debug!("URC [{}]: {}", name, Self::format_log(&trimmed));
                            let _ = urc_tx.send(trimmed);
                        }
                    }
                    // Loop continues: more lines may be present
                } else {
                    break; // Need more bytes
                }
            }
        }
    }

    // ─── Command processor ─────────────────────────────────────────────────────

    /// Sequential command processor: one ATCommand at a time, with retry on transient errors.
    async fn command_processor(
        mut command_rx: mpsc::UnboundedReceiver<ATCommand>,
        write_half: Arc<Mutex<Option<WriteHalf<SerialStream>>>>,
        reader_state: Arc<Mutex<ReaderState>>,
        name: String,
        pending_commands: Arc<AtomicUsize>,
        command_lock: Arc<Mutex<()>>,
    ) {
        while let Some(mut at_command) = command_rx.recv().await {
            loop {
                if at_command.response_tx.is_closed() {
                    if at_command.counted { pending_commands.fetch_sub(1, Ordering::SeqCst); }
                    break;
                }
                let sim_command = Self::touches_sim(&at_command.command);
                match Self::execute_command_impl(
                    &write_half,
                    &reader_state,
                    &at_command.command,
                    &name,
                    if sim_command { SIM_COMMAND_TIMEOUT } else { Duration::from_secs(8) },
                    &command_lock,
                )
                .await
                {
                    Ok(response) => {
                        let _ = at_command.response_tx.send(Ok(response));
                        if at_command.counted {
                            pending_commands.fetch_sub(1, Ordering::SeqCst);
                        }
                        break;
                    }
                    // Resending a SIM command while the module still waits on the remote SIM
                    // piled commands up until the module stopped answering.
                    Err(e) if at_command.retries < MAX_RETRIES && !(sim_command && e.kind() == io::ErrorKind::TimedOut) => {
                        at_command.retries += 1;
                        tokio::time::sleep(RETRY_DELAY).await;
                    }
                    Err(e) => {
                        let _ = at_command.response_tx.send(Err(e));
                        if at_command.counted {
                            pending_commands.fetch_sub(1, Ordering::SeqCst);
                        }
                        break;
                    }
                }
            }
        }
    }

    /// Commands the module answers only after reading the SIM.
    fn touches_sim(command: &str) -> bool {
        const SIM_COMMANDS: &[&str] = &[
            "AT+CPIN", "AT+CCID", "AT+QCCID", "AT+CIMI", "AT+CNUM", "AT+CPBS", "AT+CPBW", "AT+CPBR",
            "AT+CSCA", "AT+CPMS", "AT+CRSM", "AT+CSIM", "AT$QCPBMPREF",
        ];
        let upper = command.trim_start().to_ascii_uppercase();
        SIM_COMMANDS.iter().any(|prefix| upper.starts_with(prefix))
    }

    /// Send one AT command and await its response.
    /// Write lock is released immediately after flushing, before waiting for the response,
    /// so reconnect logic is never blocked by a pending command timeout.
    async fn execute_command_impl(
        write_half: &Arc<Mutex<Option<WriteHalf<SerialStream>>>>,
        reader_state: &Arc<Mutex<ReaderState>>,
        command: &str,
        name: &str,
        timeout_dur: Duration,
        command_lock: &Arc<Mutex<()>>,
    ) -> io::Result<String> {
        // Held for the whole write+response round trip so no other sender can
        // steal this command's response out of `reader_state.response_tx`.
        let _command_guard = command_lock.lock().await;
        Self::execute_command_locked(write_half, reader_state, command, name, timeout_dur, &_command_guard).await
    }

    async fn execute_command_locked(
        write_half: &Arc<Mutex<Option<WriteHalf<SerialStream>>>>,
        reader_state: &Arc<Mutex<ReaderState>>,
        command: &str,
        name: &str,
        timeout_dur: Duration,
        _guard: &tokio::sync::MutexGuard<'_, ()>,
    ) -> io::Result<String> {
        let (tx, rx) = tokio::sync::oneshot::channel::<io::Result<String>>();
        {
            let mut write_guard = write_half.lock().await;
            let write = write_guard.as_mut().ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotConnected, "Serial port not connected")
            })?;
            reader_state.lock().await.response_tx = Some(tx);
            debug!("TX [{}]: {}", name, Self::format_log(command));
            if let Err(error) = write_serial(write, command.as_bytes(), name).await {
                reader_state.lock().await.response_tx = None;
                return Err(error);
            }
        } // write_guard drops here, releasing the write lock before waiting for response
        match tokio::time::timeout(timeout_dur, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "Reader channel closed",
            )),
            Err(_) => {
                reader_state.lock().await.response_tx = None;
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("Command timeout for device {}", name),
                ))
            }
        }
    }

    /// Forward any URC lines embedded inside a command response buffer.
    /// EC20F modems can include e.g. `NO CARRIER` before `OK` in the ATH response, and a
    /// `+CMTI` or `+QIND: SMS DONE` arriving during a command was swallowed with its reply.
    fn forward_embedded_call_urcs(
        response: &str,
        urc_tx: &mpsc::UnboundedSender<String>,
        name: &str,
    ) {
        for line in response.split("\r\n") {
            let trimmed = line.trim();
            if matches!(trimmed, "NO CARRIER" | "BUSY" | "RING" | "CONNECT" | "RDY" | "POWERED DOWN")
                || trimmed.starts_with("VOICE CALL: END")
                || trimmed.starts_with("+CLIP:")
                || trimmed.starts_with("+CEND:")
                || trimmed.starts_with("+CUSD:")
                || is_state_urc(trimmed)
            {
                debug!("Re-forwarding embedded URC [{}]: {}", name, trimmed);
                let _ = urc_tx.send(trimmed.to_string());
            }
        }
    }

    fn find_terminator(buffer: &[u8]) -> Option<(&'static [u8], usize)> {
        TERMINATORS
            .iter()
            .filter_map(|&t| {
                buffer
                    .windows(t.len())
                    .position(|w| w == t)
                    .map(|pos| (t, pos))
            })
            .max_by_key(|&(_, pos)| pos)
    }

    /// Like `find_terminator`, but for raw-byte responses -- see `RAW_TERMINATORS`.
    fn find_raw_terminator(buffer: &[u8]) -> Option<(&'static [u8], usize)> {
        RAW_TERMINATORS
            .iter()
            .filter_map(|&t| {
                buffer
                    .windows(t.len())
                    .position(|w| w == t)
                    .map(|pos| (t, pos))
            })
            .max_by_key(|&(_, pos)| pos)
    }

    pub async fn init_modem(&self, sms_storage: Option<SmsStorage>) -> io::Result<()> {
        *self.sms_storage.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = sms_storage;
        self.apply_session_settings().await?;

        if let Err(e) = self.init_sim_info().await {
            log::warn!(
                "Failed to initialize SIM info for device {}: {}",
                self.name,
                e
            );
        }
        self.apply_network_mode().await;

        // Select storage only after the SIM has answered. Selecting earlier returns
        // +CMS ERROR: 314 (SIM busy); a following AT+CMGL then fails with +CMS ERROR: 350.
        // One try: the SMS reader selects it again on 314/350. Retrying here held one of the 3 init
        // slots ~4 s per port; after a pool rotation SIMs reported back waited 26 s (p90 88 s) for one.
        if sms_storage.is_some() {
            if let Err(e) = self.select_sms_storage_tries(1).await {
                self.sms_storage_pending.store(true, std::sync::atomic::Ordering::SeqCst);
                log::debug!(
                    "SMS storage of device {} not selected yet ({}); the SMS reader selects it",
                    self.name,
                    e
                );
            }
        }

        Ok(())
    }

    /// Settings the module forgets on every reboot.
    async fn apply_session_settings(&self) -> io::Result<()> {
        let init_commands = vec![
            ("ATE0\r\n", "Disable echo"),
            ("AT+CMEE=1\r\n", "Enable error messages"),
            ("AT+CMGF=0\r\n", "Set PDU mode"),
            ("AT+CSCS=\"UCS2\"\r\n", "Set character encoding"),
            ("AT+CLIP=1\r\n", "Enable caller ID (CLIP)"),
        ];

        for (cmd, description) in init_commands {
            if let Err(e) = self.send_command_with_ok(cmd).await {
                error!("Failed to {}: {}", description, e);
                return Err(e);
            }
        }

        if urc_mode() {
            // New SMS as +CMTI to this port; SIM insert/remove as +QSIMSTAT.
            let mut commands = vec!["AT+CNMI=2,1,0,0,0\r\n", "AT+QSIMSTAT=1\r\n"];
            if full_urc_mode() {
                // Registration as +CREG (2G/3G) / +CEREG (LTE); signal and network type as +QIND.
                registration_reports().remove(&self.com_port);
                signal_reports().remove(&self.com_port);
                operator_reports().remove(&self.com_port);
                access_reports().remove(&self.com_port);
                commands.extend(["AT+CREG=2\r\n", "AT+CEREG=2\r\n", "AT+QINDCFG=\"csq\",1\r\n", "AT+QINDCFG=\"act\",1\r\n"]);
            }
            for command in commands {
                if let Err(error) = self.send_command_with_ok(command).await {
                    warn!("[{}] URC mode: {} failed: {}", self.com_port, command.trim(), error);
                }
            }
        }
        Ok(())
    }

    /// After the module rebooted by itself (`RDY`): its settings are back to defaults, so SMS would
    /// come without +CMTI and SIM / network changes without reports.
    pub(crate) async fn reapply_after_reboot(&self) {
        if let Err(error) = self.apply_session_settings().await {
            warn!("[{}] re-applying settings after the module restarted failed: {}", self.com_port, error);
            return;
        }
        if let Err(error) = self.select_sms_storage().await {
            warn!("[{}] SMS storage after the module restarted: {}", self.com_port, error);
        }
        info!("[{}] module restarted by itself; settings and reports re-applied", self.com_port);
    }

    /// Three UK SIMs stay on LTE only (no 2G/3G network, calls only over VoLTE); every other SIM
    /// gets automatic mode, so 2G-only SIMs register (UK modules were left on LTE only, mode 3).
    /// Also undoes a GSM-only mode left by a USSD lookup interrupted by a port restart.
    async fn apply_network_mode(&self) {
        let Some(sim_id) = self.sim_id.read().await.clone() else { return };
        let imsi = SimCard::find_by_conditions(Some(&sim_id), None, None, None).await
            .ok()
            .and_then(|cards| cards.into_iter().next())
            .and_then(|card| card.imsi)
            .filter(|imsi| !imsi.trim().is_empty());
        let Some(imsi) = imsi else { return };
        let wanted = if calls_need_ims(Some(&imsi)) { 3 } else { 0 };
        match self.nwscanmode().await {
            Ok(mode) if mode != wanted => match self.set_nwscanmode(wanted).await {
                Ok(()) => info!("[{}] network scan mode {} -> {} for IMSI {}", self.com_port, mode, wanted, imsi),
                Err(error) => warn!("[{}] network scan mode is {} and could not be set to {}: {}", self.com_port, mode, wanted, error),
            },
            Ok(_) => {}
            Err(error) => warn!("[{}] cannot read the network scan mode: {}", self.com_port, error),
        }
    }

    /// SIM SMS storage is not ready yet (314) or a list was rejected because storage
    /// was never selected (modem answers with the send-side code 350).
    fn sms_service_not_ready(error: &std::io::Error) -> bool {
        let text = error.to_string();
        text.contains("CMS ERROR: 314")
            || text.contains("CMS ERROR:314")
            || text.contains("CMS ERROR: 350")
            || text.contains("CMS ERROR:350")
    }

    async fn select_sms_storage(&self) -> io::Result<()> {
        self.select_sms_storage_tries(5).await
    }

    /// After the SIM came back on a live port the module drops the storage selection; the next
    /// AT+CMGL would fail with CMS 350 first (Pi 12-29 COM15).
    pub(crate) fn reselect_sms_storage_on_next_read(&self) {
        if self.sms_storage.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).is_some() {
            self.sms_storage_pending.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    async fn select_sms_storage_tries(&self, tries: u32) -> io::Result<()> {
        let Some(storage) = *self.sms_storage.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) else {
            return Ok(());
        };
        let mut last_error = None;
        for attempt in 1..=tries {
            match self.configure_sms_storage(storage).await {
                Ok(()) => {
                    self.sms_storage_pending.store(false, std::sync::atomic::Ordering::SeqCst);
                    return Ok(());
                }
                Err(error) if Self::sms_service_not_ready(&error) && attempt < tries => {
                    note_sim_trouble(&self.com_port);
                    // Normal for a few seconds after every SIM change (UK 12-27/28: 51,000 lines).
                    log::debug!(
                        "[{}] SMS storage is not ready ({}); retry {}/{}",
                        self.com_port,
                        error,
                        attempt,
                        tries
                    );
                    last_error = Some(error);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Err(error) => return Err(error),
            }
        }
        Err(last_error.unwrap_or_else(|| io::Error::other("SMS storage was not selected")))
    }

    async fn configure_sms_storage(&self, storage: SmsStorage) -> io::Result<()> {
        let storage_str = match storage {
            SmsStorage::SIM => "SM",
            SmsStorage::ME => "ME",
            SmsStorage::MT => "MT",
        };

        let cmd = format!("AT+CPMS=\"{0}\",\"{0}\",\"{0}\"\r\n", storage_str);

        match self.send_command_with_ok(&cmd).await {
            Ok(_) => {
                info!(
                    "SMS storage set to {} for device {}",
                    storage_str, self.name
                );
                Ok(())
            }
            Err(e) => {
                // The caller logs each not-ready retry already (UK 12-14: 21k duplicate lines).
                if Self::sms_service_not_ready(&e) {
                    log::debug!("Failed to set SMS storage: {}", e);
                } else {
                    error!("Failed to set SMS storage: {}", e);
                }
                Err(e)
            }
        }
    }

    /// Re-probe ICCID/IMSI/phone and refresh the cached `sim_id`. Exposed so callers
    /// (e.g. the eSIM module) can force a refresh after switching profiles, instead
    /// of waiting for the next hot-swap detection cycle.
    pub(crate) async fn init_sim_info(&self) -> anyhow::Result<()> {
        let (iccid_result, imsi_result) = tokio::join!(self.get_sim_iccid(), self.get_sim_imsi());
        let iccid = iccid_result.ok().flatten();
        // Every SIM read crosses the internet to the remote SIM bank: skip AT+CNUM once the number is known.
        let known_number = match iccid.as_deref() {
            Some(id) => SimCard::find_by_conditions(Some(&crate::esim::normalize_iccid(id)), None, None, None).await
                .ok()
                .and_then(|cards| cards.into_iter().next())
                .and_then(|card| card.phone_number)
                .is_some_and(|phone| !phone.trim().is_empty()),
            None => false,
        };
        let phone_result = if known_number { Ok(None) } else { self.get_phone_number().await };

        let imsi = imsi_result.ok().flatten();
        // Normalize the modem-reported MSISDN before storing: digits only,
        // no `+` prefix, no leading zeros.
        let phone_number = phone_result
            .ok()
            .flatten()
            .map(|p| crate::phone_number::normalize_msisdn(&p))
            .filter(|p| !p.is_empty());
        let should_force_china_unicom = self.force_uk_mcc_to_46001
            && imsi
                .as_deref()
                .is_some_and(|v| v.starts_with("234") || v.starts_with("235"));

        if let Some(iccid) = iccid {
            match SimCard::find_or_create_with_phone(&iccid, imsi.clone(), phone_number).await {
                Ok(_) => {
                    *self.sim_id.write().await = Some(iccid.clone());
                    info!(
                        "SIM card initialized for device {}: ICCID={}, IMSI={}",
                        self.name,
                        iccid,
                        imsi.as_deref().unwrap_or("unknown")
                    );

                    if should_force_china_unicom {
                        info!(
                            "Forcing operator 46001 for UK MCC SIM on device {}: ICCID={}, IMSI={}",
                            self.name,
                            iccid,
                            imsi.as_deref().unwrap_or("unknown")
                        );
                        if let Err(e) = self.send_cops_command().await {
                            log::warn!(
                                "Failed to force operator 46001 for UK MCC SIM on device {}: {}",
                                self.name,
                                e
                            );
                        } else {
                            info!(
                                "Forced operator 46001 for UK MCC SIM on device {}",
                                self.name
                            );
                        }
                    }
                }
                Err(e) => {
                    error!("Failed to store SIM card info: {}", e);
                    return Err(e);
                }
            }
        } else {
            log::warn!("Could not retrieve SIM card ICCID for device {}", self.name);
        }

        Ok(())
    }

    /// Send AT+COPS command with extended timeout (20s) since network registration
    /// can take longer when the device is searching for operators, especially for
    /// forced operator selection on UK MCC SIMs (234/235 -> 46001).
    async fn send_cops_command(&self) -> io::Result<String> {
        let (tx, rx) = tokio::sync::oneshot::channel::<io::Result<String>>();

        let at_command = ATCommand {
            command: "AT+COPS=1,2,\"46001\"\r\n".to_string(),
            response_tx: tx,
            _priority: 5,
            retries: 0,
            counted: false,
        };

        self.command_tx
            .send(at_command)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "Command queue closed"))?;

        // Use 20-second timeout instead of default 8 seconds.
        match tokio::time::timeout(Duration::from_secs(20), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "Response channel closed",
            )),
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "AT+COPS command timed out after 20s",
            )),
        }
    }

    /// Send an AT command with a custom outer timeout. The command processor
    /// still caps each attempt at 8s with retries; this only bounds the total wait.
    async fn send_command_outer_timeout(&self, command: &str, timeout_secs: u64) -> io::Result<String> {
        let (tx, rx) = tokio::sync::oneshot::channel::<io::Result<String>>();

        let at_command = ATCommand {
            command: command.to_string(),
            response_tx: tx,
            _priority: 5,
            retries: 0,
            counted: false,
        };

        self.command_tx
            .send(at_command)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "Command queue closed"))?;

        match tokio::time::timeout(Duration::from_secs(timeout_secs), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "Response channel closed",
            )),
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("AT command timed out after {}s", timeout_secs),
            )),
        }
    }

    /// Force network registration to China Unicom (46001) using only
    /// AT+COPS=1,2,"46001",7.
    pub async fn force_register(&self) -> Result<(), String> {
        self.register_cops_46001().await?;
        info!("[force_register] AT+COPS succeeded on {}", self.com_port);
        Ok(())
    }

    /// Force network registration to China Unicom 46000 using only
    /// AT+COPS=1,2,"46000",7.
    pub async fn register_cops_46000(&self) -> Result<(), String> {
        let response = self
            .send_command_outer_timeout("AT+COPS=1,2,\"46000\",7\r\n", 30)
            .await
            .map_err(|e| format!("AT+COPS failed: {}", e))?;
        if !response.contains("OK") {
            return Err(format!("AT+COPS failed: {}", Self::format_log(&response)));
        }
        Ok(())
    }

    /// Manually register to China Unicom 46001 (LTE) via AT+COPS=1,2,"46001",7.
    /// Uses a 30s outer timeout since network registration is slow.
    pub async fn register_cops_46001(&self) -> Result<(), String> {
        let response = self
            .send_command_outer_timeout("AT+COPS=1,2,\"46001\",7\r\n", 30)
            .await
            .map_err(|e| format!("AT+COPS failed: {}", e))?;
        if !response.contains("OK") {
            return Err(format!("AT+COPS failed: {}", Self::format_log(&response)));
        }
        Ok(())
    }

    /// Reboot the module via AT+CFUN=1,1. The module may reset before replying,
    /// so OK, timeout, or a dropped connection all count as "reboot initiated".
    pub async fn reboot(&self) {
        let _ = self
            .send_command_outer_timeout("AT+CFUN=1,1\r\n", 8)
            .await;
    }

    /// Manual module reset on a live connection; returns the reply (or the error) for logging.
    pub async fn reset_module(&self) -> String {
        match self.send_command_outer_timeout("AT+CFUN=1,1\r\n", 8).await {
            Ok(response) => Self::format_log(&response),
            Err(error) => format!("no reply ({})", error),
        }
    }

    /// Send AT+CFUN=1,1 on a port that has no live modem handle. Returns false if the
    /// port cannot be opened or the module rejects the command. Silence after a
    /// successful write counts as sent: the module often reboots before OK.
    pub async fn send_reset_on_port(com_port: &str, baud_rate: u32) -> bool {
        let open_result = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::task::spawn_blocking({
                let port = crate::config::resolve_serial_path(com_port);
                move || {
                    tokio_serial::new(&port, baud_rate)
                        .timeout(Duration::from_millis(300))
                        .flow_control(tokio_serial::FlowControl::None)
                        .open_native_async()
                }
            }),
        )
        .await;
        let Ok(Ok(Ok(mut stream))) = open_result else {
            return false;
        };
        if !matches!(tokio::time::timeout(Duration::from_secs(2), async {
            stream.write_all(b"AT+CFUN=1,1\r\n").await?;
            stream.flush().await
        }).await, Ok(Ok(()))) {
            return false;
        }
        let mut buf = [0u8; 256];
        let mut response = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(300), stream.read(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => {
                    response.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if response.contains("OK") || response.contains("ERROR") {
                        break;
                    }
                }
                Ok(Err(_)) => break,
                _ => {}
            }
        }
        info!("[manual-restart {}] reset reply without live handle: {:?}", com_port, response.trim());
        // OK, silence, or a dropped link all mean the reset was written. Quectel
        // modules often reboot before they can send OK. An explicit ERROR means
        // the module refused the command and is still the old session.
        let upper = response.to_ascii_uppercase();
        !(upper.contains("ERROR") && !upper.contains("OK"))
    }

    /// How long the module has sent no byte at all.
    pub fn silent_for(&self) -> Duration {
        self.last_rx.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).elapsed()
    }

    /// True while this modem still has AT commands queued or executing.
    /// A busy queue is a live port, not a USB unplug.
    pub fn commands_pending(&self) -> bool {
        self.pending_commands.load(Ordering::SeqCst) > 0
    }

    /// Quick liveness probe. A modem that sent bytes recently, or that still has
    /// a command in flight, is alive even when a fresh AT cannot be answered
    /// within 3 s (a new SIM's AT+CMGL, or a welcome-SMS phonebook write).
    pub async fn probe_alive(&self) -> bool {
        if self.commands_pending() {
            return true;
        }
        // A fresh SIM can keep the module silent for >10 s inside one long AT+CMGL.
        if self.last_rx.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).elapsed() < Duration::from_secs(30) {
            return true;
        }
        matches!(
            self.send_command_outer_timeout("AT\r\n", 3).await,
            Ok(resp) if resp.contains("OK")
        )
    }

    async fn send_command_priority(&self, command: &str, priority: u8) -> io::Result<String> {
        // Bound concurrent callers; cancelled queued commands are discarded by
        // command_processor before execution or retry.
        //
        // NOTE: a single /api/sims/info request legitimately fires 8 concurrent AT
        // commands per modem (see get_all_sim_info's tokio::join! of signal/network/
        // operator/model/sms_center/sim_status/memory_status/imei futures), so the
        // threshold must comfortably exceed that to avoid self-rejecting a normal,
        // isolated request (which would otherwise also starve modem initialization).
        const MAX_QUEUED_COMMANDS: usize = 16;
        if self.pending_commands.load(Ordering::SeqCst) >= MAX_QUEUED_COMMANDS {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("Command queue backlogged for device {}", self.name),
            ));
        }

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();

        let at_command = ATCommand {
            command: command.to_string(),
            response_tx,
            _priority: priority,
            retries: 0,
            counted: true,
        };

        self.pending_commands.fetch_add(1, Ordering::SeqCst);
        if let Err(e) = self.command_tx.send(at_command) {
            self.pending_commands.fetch_sub(1, Ordering::SeqCst);
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, format!("Command queue closed: {}", e)));
        }

        response_rx
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "Response channel closed"))?
    }

    pub async fn send_command(&self, command: &str) -> io::Result<String> {
        self.send_command_priority(command, 5).await
    }

    async fn send_command_with_ok(&self, command: &str) -> io::Result<String> {
        let response = self.send_command(command).await?;

        if response.contains("OK\r\n") {
            Ok(response)
        } else {
            // Non-OK responses (e.g. +CME ERROR: 10/13 for absent SIMs) are
            // expected on empty ports; the error is propagated so callers log
            // it with context. Keep this low-level line at debug to avoid noise.
            debug!("Command failed: {}", Self::format_log(&response));
            Err(io::Error::other(format!(
                "Command failed: {}",
                Self::format_log(&response)
            )))
        }
    }

    /// Send a PDU SMS atomically: holds the write mutex across both the AT+CMGS prompt step
    /// and the PDU data step, preventing other AT commands from slipping in between and
    /// corrupting the modem's PDU input state.
    async fn send_pdu_atomic(&self, tpdu_len: usize, pdu_hex: &str) -> anyhow::Result<()> {
        let setup_cmd = format!("AT+CMGS={}\r", tpdu_len);
        let full_pdu = format!("{}\x1A", pdu_hex);

        // Hold command_lock for the whole exchange so a queued command can't
        // steal the CMGS prompt/response out of reader_state.response_tx.
        let _command_guard = self.command_lock.lock().await;
        // Hold write lock for the entire two-step PDU sequence
        let mut write_guard = self.write_half.lock().await;
        let write = write_guard
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Serial port not connected"))?;

        // Step 1: Send AT+CMGS=<n>\r and wait for the '>' prompt.
        let (tx1, rx1) = tokio::sync::oneshot::channel::<io::Result<String>>();
        self.reader_state.lock().await.response_tx = Some(tx1);
        debug!("TX [{}]: {}", self.name, Self::format_log(&setup_cmd));
        write_serial(write, setup_cmd.as_bytes(), &self.name).await?;
        let prompt = match tokio::time::timeout(Duration::from_secs(8), rx1).await {
            Ok(Ok(Ok(r))) => r,
            Ok(Ok(Err(e))) => return Err(e.into()),
            Ok(Err(_)) => return Err(anyhow::anyhow!("Reader channel closed")),
            Err(_) => return Err(anyhow::anyhow!("Timeout waiting for SMS prompt")),
        };
        if !prompt.contains("> ") {
            return Err(anyhow::anyhow!(
                "SMS prompt not received: {}",
                Self::format_log(&prompt)
            ));
        }

        // Step 2: Send PDU + Ctrl-Z and wait for +CMGS:/OK.
        // Use a 30-second timeout — network transmission can be slow.
        let (tx2, rx2) = tokio::sync::oneshot::channel::<io::Result<String>>();
        self.reader_state.lock().await.response_tx = Some(tx2);
        debug!(
            "TX [{}]: <PDU {} bytes + Ctrl-Z>",
            self.name,
            pdu_hex.len() / 2
        );
        write_serial(write, full_pdu.as_bytes(), &self.name).await?;
        let final_response = match tokio::time::timeout(Duration::from_secs(30), rx2).await {
            Ok(Ok(Ok(r))) => r,
            Ok(Ok(Err(e))) => return Err(e.into()),
            Ok(Err(_)) => return Err(anyhow::anyhow!("Reader channel closed")),
            Err(_) => return Err(anyhow::anyhow!("Timeout waiting for SMS send confirmation")),
        };

        if final_response.contains("OK\r\n") && final_response.contains("+CMGS:") {
            Ok(())
        } else {
            error!(
                "Incomplete SMS response: {}",
                Self::format_log(&final_response)
            );
            Err(anyhow::anyhow!("Incomplete SMS response"))
        }
    }

    async fn send_sms_content<F>(
        &self,
        setup_cmd: &str,
        message: &str,
        transform_fn: F,
    ) -> anyhow::Result<String>
    where
        F: FnOnce(&str) -> anyhow::Result<String>,
    {
        let prompt_response = self.send_command_priority(setup_cmd, 1).await?;

        if !prompt_response.contains("> ") {
            return Err(anyhow::anyhow!("SMS prompt not received"));
        }

        let transformed_message = transform_fn(message)?;
        let full_message = format!("{}\x1A", transformed_message);

        let final_response = self.send_command_priority(&full_message, 1).await?;

        if final_response.contains("OK\r\n") && final_response.contains("+CMGS:") {
            Ok(final_response)
        } else {
            error!(
                "Incomplete SMS response: {}",
                Self::format_log(&final_response)
            );
            Err(anyhow::anyhow!("Incomplete SMS response"))
        }
    }

    pub async fn send_sms_pdu(
        &self,
        contact: &Contact,
        message: &str,
    ) -> anyhow::Result<(i64, String)> {
        // Use contact.id if it looks like a phone number (starts with + or is all digits),
        // otherwise fall back to contact.name (contacts auto-created from received SMS
        // store the phone number in the name field with a UUID as the id).
        let phone = if contact.id.starts_with('+') || contact.id.chars().all(|c| c.is_ascii_digit())
        {
            contact.id.clone()
        } else {
            contact.name.clone()
        };
        info!("Sending SMS via PDU to {}: {}", phone, message);

        let sim_id = self.sim_id.read().await.clone().unwrap_or_default();

        let sms = Sms {
            id: 0,
            contact_id: contact.id.clone(),
            timestamp: now_gmt8().with_nanosecond(0).unwrap(),
            message: message.to_string(),
            sim_id,
            send: true,
            status: crate::db::SmsStatus::Loading,
            uploaded_to_platform: false,
            platform_item_id: None,
            platform_uploaded_at: None,
            platform_response: None,
        };

        let sms_id = sms.insert().await?;

        match self.send_pdu_message(&phone, message).await {
            Ok(_) => {
                Sms::update_status_by_id(sms_id, crate::db::SmsStatus::Read).await?;
                Ok((sms_id, contact.id.clone()))
            }
            Err(e) => {
                Sms::update_status_by_id(sms_id, crate::db::SmsStatus::Failed).await?;
                Err(e)
            }
        }
    }

    async fn send_pdu_message(&self, phone: &str, message: &str) -> anyhow::Result<()> {
        let pdus = build_pdus(phone, message, false)?;

        for (pdu_data, tpdu_length) in pdus {
            self.send_pdu_atomic(tpdu_length, &pdu_data).await?;
        }

        Ok(())
    }

    pub async fn read_sms_async_insert(
        &self,
        _sms_type: SmsType,
        sse_manager: Arc<SseManager>,
        webhook_manager: Option<webhook::WebhookManager>,
    ) -> anyhow::Result<usize> {
        // Always read ALL messages so previously-read messages aren't missed
        let (sms_list, contact_ids) = self.take_stored_sms().await?;
        if sms_list.is_empty() {
            return Ok(0);
        }

        if let Some(webhook_mgr) = webhook_manager {
            for sms in &sms_list {
                if let Err(e) = webhook_mgr.send(sms.clone()) {
                    log::error!("Failed to send webhook: {}", e);
                }
            }
        }
        if let Ok(conversations) = crate::db::Conversation::query_by_contact_ids(&contact_ids).await {
            sse_manager.send(conversations);
        }
        if let Err(error) = self.sync_welcome_sms_identity(&sms_list).await {
            log::warn!("[{}] Welcome SMS SIM sync failed: {}", self.com_port, error);
        }

        self.upload_incoming_sms(&sms_list).await;
        Ok(sms_list.iter().filter(|sms| !sms.send && !crate::decode::is_partial_multipart(&sms.message)).count())
    }

    /// Uploads received messages (already stored in the `sms` table) to the enabled platforms
    /// the number is on; with several, only to those waiting for the number.
    pub(crate) async fn upload_incoming_sms(&self, sms_list: &[ModemSMS]) {
        let sim_id = self.sim_id.read().await.clone().unwrap_or_default();
        if sim_id.is_empty() {
            log::warn!("Skipping SMS upload: SIM ID is empty on device {}", self.name);
            return;
        }
        let card = match SimCard::find_by_id(&sim_id).await {
            Ok(card) => card,
            Err(e) => {
                log::warn!("[{}] Skipping SMS upload: failed to query sim_cards: {}", sim_id, e);
                return;
            }
        };
        let Some(phone_num) = card.and_then(|card| card.phone_number).filter(|p| !p.trim().is_empty()) else {
            log::warn!("[{}] Skipping SMS upload: SIM card has no phone number", sim_id);
            return;
        };
        // The module can hand back an SMS that was already read (failed delete); uploading it
        // again only earns 重复验证码 and a retry loop (UK: one code re-sent for 20 min).
        let mut fresh = Vec::new();
        for sms in sms_list {
            if !sms.send && (crate::phone_number::is_operator_notice_sms(&sms.message) || crate::decode::is_partial_multipart(&sms.message)) {
                continue;
            }
            if !sms.send && crate::db::Sms::was_uploaded(&sim_id, &sms.message).await.unwrap_or(false) {
                log::info!("[{}] SMS or its code already accepted by a platform; not uploading it again: {:?}", sim_id, sms.message);
            } else {
                fresh.push(sms.clone());
            }
        }
        if fresh.iter().all(|sms| sms.send) {
            return;
        }
        let sms_list = &fresh[..];
        let uploads = crate::db::sim_platforms(&sim_id).await.unwrap_or_else(|e| {
            log::warn!("[{}] Failed to read platform uploads: {}", sim_id, e);
            Vec::new()
        });
        let client = match reqwest::Client::builder().timeout(std::time::Duration::from_secs(10)).build() {
            Ok(client) => client,
            Err(e) => {
                log::error!("[{}] Failed to build HTTP client for SMS upload: {}", sim_id, e);
                return;
            }
        };
        // The waiting list is the platform's truth: a number can still be on a platform after
        // the local upload mark was cleared (exit removal runs in the platform's background).
        let mut marked = Vec::new();
        let mut waiting = Vec::new();
        for account in crate::platform::enabled_accounts().await {
            let mark = uploads.iter().find(|(platform, _)| platform == account.platform.id()).map(|(_, country)| country.clone());
            let rows = wait_list_items_for_phone(&client, &account, &phone_num).await.unwrap_or_default();
            if let Some(country_id) = rows.iter().map(|(_, country)| country.clone()).find(|c| !c.is_empty()).or_else(|| mark.clone()).filter(|_| !rows.is_empty()) {
                if mark.is_none() {
                    log::info!("[{}] {} waits for {} although it is not marked as uploaded there", sim_id, account.platform.name(), phone_num);
                }
                waiting.push((account.clone(), country_id, rows.iter().map(|(item, _)| item.clone()).collect::<Vec<_>>()));
            }
            if let Some(country_id) = mark {
                marked.push((account, country_id));
            }
        }
        // Several platforms wait on the number: an SMS naming one platform's item (e.g. a
        // Ticketmaster code while the other waits for Instagram) goes only there.
        if waiting.len() > 1 {
            let mut named = Vec::new();
            for (account, country_id, items) in &waiting {
                let mut names = false;
                for sms in sms_list.iter().filter(|sms| !sms.send) {
                    names |= crate::db::message_names_any_item(account.platform.id(), items, &sms.message).await.unwrap_or(false);
                }
                if names {
                    named.push((account.clone(), country_id.clone(), items.clone()));
                }
            }
            if !named.is_empty() && named.len() < waiting.len() {
                log::info!("[{}] SMS names the item of {:?} only; not uploading to the other platforms",
                    sim_id, named.iter().map(|(account, _, _)| account.platform.id()).collect::<Vec<_>>());
                waiting = named;
            }
        }
        let waiting: Vec<_> = waiting.into_iter().map(|(account, country_id, _)| (account, country_id)).collect();
        let from_wait_list = !waiting.is_empty();
        let mut targets = if from_wait_list { waiting } else { marked };
        if targets.is_empty() {
            log::warn!(
                "[{}] Skipping SMS upload: number {} is neither uploaded to nor awaited by any enabled platform",
                sim_id, phone_num
            );
            return;
        }
        if targets.len() > 1 && !from_wait_list {
            // Nobody waits now (order just finished or list unreachable): use the platform of the latest order.
            let recent = crate::db::FirefoxPlatformItem::recent_platforms_for_phone(&phone_num).await.unwrap_or_default();
            if let Some(latest) = recent.first() {
                if targets.iter().any(|(account, _)| account.platform.id() == latest) {
                    targets.retain(|(account, _)| account.platform.id() == latest);
                }
            }
        }
        for (account, country_id) in &targets {
            self.upload_incoming_sms_to(&client, account, country_id, &sim_id, &phone_num, sms_list).await;
        }
    }

    async fn upload_incoming_sms_to(
        &self,
        client: &reqwest::Client,
        api_key: &crate::platform::Account,
        country_id: &str,
        sim_id: &str,
        phone_num: &str,
        sms_list: &[ModemSMS],
    ) {
                                            let sms_list = sms_list.to_vec();
                                        {
                                            let wait_list_item_ids: Vec<String> = wait_list_items_for_phone(client, api_key, phone_num).await
                                                .unwrap_or_default().into_iter().map(|(item_id, _)| item_id).collect();

                                            let platform = api_key.platform.id();
                                            let recent_item_ids = match crate::db::FirefoxPlatformItem::recent_items_for_phone(platform, &phone_num, 5).await {
                                                Ok(v) => v,
                                                Err(e) => {
                                                    log::warn!(
                                                        "[{}] Failed to resolve recent platform items for phone {}: {}",
                                                        sim_id,
                                                        phone_num,
                                                        e
                                                    );
                                                    Vec::new()
                                                }
                                            };

                                            let use_wait_list = !wait_list_item_ids.is_empty();
                                            if use_wait_list {
                                                log::info!(
                                                    "[{}] Upload item source=wait-list for phone {}: {:?}",
                                                    sim_id,
                                                    phone_num,
                                                    wait_list_item_ids
                                                );
                                            } else {
                                                log::info!(
                                                    "[{}] Upload item source=db-recent for phone {}: {:?}",
                                                    sim_id,
                                                    phone_num,
                                                    recent_item_ids
                                                );
                                            }

                                            for sms in &sms_list {
                                                if sms.send {
                                                    continue;
                                                }

                                                let candidates = if use_wait_list { &wait_list_item_ids } else { &recent_item_ids };
                                                let preferred_item_id = match crate::db::pick_upload_item_for_message(platform, candidates, &sms.message).await {
                                                    Ok(item_id) => item_id,
                                                    Err(e) => {
                                                        log::warn!("[{}] Failed to match SMS to a platform item: {}", sim_id, e);
                                                        candidates.first().cloned()
                                                    }
                                                };
                                                if candidates.len() > 1 {
                                                    log::info!("[{}] Phone {} items {:?}; SMS matched item {:?}",
                                                        sim_id, phone_num, candidates, preferred_item_id);
                                                }
                                                if let Some(item_id) = preferred_item_id.as_deref() {
                                                    if crate::db::sms_not_for_item(platform, item_id, &sms.message).await {
                                                        log::info!("[{}] SMS {:?} does not name item {} on {}; not uploaded there", sim_id, sms.message, item_id, platform);
                                                        continue;
                                                    }
                                                }

                                                let upload_content = match preferred_item_id.as_deref() {
                                                    // A prefix would make the platform book e.g. a Ticketmaster code as Instagram.
                                                    Some(_) if crate::db::message_names_other_item(platform, candidates, &sms.message).await.unwrap_or(false) => {
                                                        log::info!("[{}] SMS names another service than items {:?}; uploading it unchanged", sim_id, candidates);
                                                        sms.message.clone()
                                                    }
                                                    Some(item_id) => crate::db::build_upload_sms_content(platform, item_id, &sms.message)
                                                        .await
                                                        .unwrap_or_else(|e| {
                                                            log::warn!(
                                                                "[{}] Failed to build upload content for item {}: {}, falling back to raw message",
                                                                sim_id,
                                                                item_id,
                                                                e
                                                            );
                                                            sms.message.clone()
                                                        }),
                                                    None => crate::db::flash_call_content_for(platform, &sms.message),
                                                };

                                                match crate::firefox_api::upload_sms(
                                                    &client,
                                                    &api_key,
                                                    &country_id,
                                                    &phone_num,
                                                    &upload_content,
                                                )
                                                .await
                                                {
                                                    Ok(resp) if resp.code == "1" => {
                                                        info!(
                                                            "[{}] Uploaded incoming SMS to 火狐狸: phone={}, code={}, data={:?}",
                                                            sim_id,
                                                            phone_num,
                                                            resp.code,
                                                            resp.data
                                                        );

                                                        let response_json =
                                                            serde_json::to_string(&resp).ok();
                                                        if let Err(e) = crate::db::Sms::mark_platform_attempt_by_phone_message(
                                                            &phone_num,
                                                            &sim_id,
                                                            &[sms.message.clone()],
                                                            preferred_item_id.as_deref(),
                                                            true,
                                                            response_json,
                                                        )
                                                        .await
                                                        {
                                                            log::error!(
                                                                "[{}] Failed to mark SMS as uploaded after successful platform response: {}",
                                                                sim_id,
                                                                e
                                                            );
                                                        }
                                                    }
                                                    Ok(resp) => {
                                                        // Enqueue for retry instead of just logging
                                                        log::warn!(
                                                            "[{}] Failed to upload incoming SMS to 火狐狸 (platform rejected): phone={}, code={}, data={:?}",
                                                            sim_id,
                                                            phone_num,
                                                            resp.code,
                                                            resp.data
                                                        );

                                                        let response_json =
                                                            serde_json::to_string(&resp).ok();
                                                        if let Err(e) = crate::db::Sms::mark_platform_attempt_by_phone_message(
                                                            &phone_num,
                                                            &sim_id,
                                                            &[sms.message.clone()],
                                                            preferred_item_id.as_deref(),
                                                            false,
                                                            response_json,
                                                        )
                                                        .await
                                                        {
                                                            log::error!(
                                                                "[{}] Failed to mark incoming SMS as failed after platform rejection: {}",
                                                                sim_id,
                                                                e
                                                            );
                                                        }

                                                        if crate::firefox_api::is_unretryable_platform_rejection(&resp) {
                                                            log::warn!(
                                                                "[{}] Skipping retry enqueue for non-retryable rejection: phone={}, code={}, data={:?}",
                                                                sim_id,
                                                                phone_num,
                                                                resp.code,
                                                                resp.data
                                                            );
                                                        } else {
                                                            let sms_id = match crate::db::Sms::find_latest_incoming_id_by_sim_message(
                                                                &sim_id,
                                                                &sms.message,
                                                            )
                                                            .await
                                                            {
                                                                Ok(Some(id)) => id,
                                                                Ok(None) => {
                                                                    log::error!(
                                                                        "[{}] Failed to enqueue retry for incoming SMS: sms row not found (sim_id={}, phone={})",
                                                                        sim_id,
                                                                        sim_id,
                                                                        phone_num
                                                                    );
                                                                    continue;
                                                                }
                                                                Err(e) => {
                                                                    log::error!(
                                                                        "[{}] Failed to resolve sms_id for retry enqueue: {}",
                                                                        sim_id,
                                                                        e
                                                                    );
                                                                    continue;
                                                                }
                                                            };

                                                            let retry_item = crate::firefox_upload_retry::FirefoxUploadRetryItem::new(
                                                                api_key.platform,
                                                                sms_id,
                                                                phone_num.to_string(),
                                                                country_id.to_string(),
                                                                sms.message.clone(),
                                                                format!("Auto-upload failed with code: {}", resp.code),
                                                                Some(resp.code.clone()),
                                                            );

                                                            if let Ok(pool) = crate::db::get_pool() {
                                                                if let Err(e) = crate::firefox_upload_retry::FirefoxUploadRetryItem::insert(pool, &retry_item).await {
                                                                    log::error!(
                                                                        "[{}] Failed to enqueue retry for incoming SMS: {}",
                                                                        sim_id,
                                                                        e
                                                                    );
                                                                }
                                                            }
                                                        }
                                                    }
                                                    Err(e) => {
                                                        log::warn!(
                                                            "[{}] Failed to upload incoming SMS to 火狐狸: phone={}, error={}",
                                                            sim_id,
                                                            phone_num,
                                                            e
                                                        );

                                                        let error_message =
                                                            format!("Auto-upload failed: {}", e);
                                                        if let Err(mark_err) = crate::db::Sms::mark_platform_attempt_by_phone_message(
                                                            &phone_num,
                                                            &sim_id,
                                                            &[sms.message.clone()],
                                                            None,
                                                            false,
                                                            Some(error_message.clone()),
                                                        )
                                                        .await
                                                        {
                                                            log::error!(
                                                                "[{}] Failed to mark incoming SMS as failed after upload error: {}",
                                                                sim_id,
                                                                mark_err
                                                            );
                                                        }

                                                        let sms_id = match crate::db::Sms::find_latest_incoming_id_by_sim_message(
                                                            &sim_id,
                                                            &sms.message,
                                                        )
                                                        .await
                                                        {
                                                            Ok(Some(id)) => id,
                                                            Ok(None) => {
                                                                log::error!(
                                                                    "[{}] Failed to enqueue retry for incoming SMS: sms row not found (sim_id={}, phone={})",
                                                                    sim_id,
                                                                    sim_id,
                                                                    phone_num
                                                                );
                                                                continue;
                                                            }
                                                            Err(e) => {
                                                                log::error!(
                                                                    "[{}] Failed to resolve sms_id for retry enqueue: {}",
                                                                    sim_id,
                                                                    e
                                                                );
                                                                continue;
                                                            }
                                                        };

                                                        let retry_item = crate::firefox_upload_retry::FirefoxUploadRetryItem::new(
                                                            api_key.platform,
                                                            sms_id,
                                                            phone_num.to_string(),
                                                            country_id.to_string(),
                                                            sms.message.clone(),
                                                            format!("Auto-upload failed: {}", e),
                                                            None,
                                                        );

                                                        if let Ok(pool) = crate::db::get_pool() {
                                                            if let Err(e) = crate::firefox_upload_retry::FirefoxUploadRetryItem::insert(pool, &retry_item).await {
                                                                log::error!(
                                                                    "[{}] Failed to enqueue retry for incoming SMS: {}",
                                                                    sim_id,
                                                                    e
                                                                );
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
    }

    /// Lists all stored SMS, saves them to the database and only then deletes the handled
    /// storage entries (incomplete multipart fragments stay). If saving fails the SMS stay
    /// on the SIM for the next poll. Only one caller per modem runs this at a time.
    pub async fn take_stored_sms(&self) -> anyhow::Result<(Vec<ModemSMS>, Vec<String>)> {
        let _reading = self.sms_read_lock.lock().await;
        // Module memory can still hold SMS of the SIM that left, but the new SIM's welcome SMS
        // arrive within a minute of it registering: deleting all of them (AT+CMGD=1,4) lost
        // Three welcome SMS and the numbers in them (UK 2026-12-12). Only SMS older than the
        // last read on this port can belong to the previous SIM.
        let swap_cutoff = self.clear_stored_sms_pending.load(std::sync::atomic::Ordering::SeqCst).then(|| {
            last_sms_read(&self.com_port)
                .map(|at| at - chrono::Duration::minutes(2))
                .unwrap_or_else(|| now_gmt8() - chrono::Duration::minutes(30))
        });
        let (mut sms_list, consumed) = match self.read_sms_dropping_before(SmsType::All, swap_cutoff).await {
            Ok(read) => read,
            Err(error) => {
                if Self::sms_service_not_ready(&error) {
                    note_sms_store(&self.com_port, false);
                }
                return Err(error.into());
            }
        };
        note_sms_store(&self.com_port, true);
        if let Some(cutoff) = swap_cutoff {
            let before = sms_list.len();
            sms_list.retain(|sms| sms.send || sms.timestamp >= cutoff);
            self.clear_stored_sms_pending.store(false, std::sync::atomic::Ordering::SeqCst);
            log::info!("[{}] SIM swap: dropped {} SMS of the previous SIM from module memory, kept {} received since {}",
                self.com_port, before - sms_list.len(), sms_list.len(), cutoff);
        }
        note_sms_read(&self.com_port);
        let mut contact_ids = Vec::new();
        if !sms_list.is_empty() {
            let mut attempt = 0;
            contact_ids = loop {
                attempt += 1;
                match ModemSMS::bulk_insert(&sms_list).await {
                    Ok(ids) => break ids,
                    Err(error) if attempt < 3 => {
                        log::warn!("[{}] Insert SMS failed (attempt {}/3), retrying: {}", self.com_port, attempt, error);
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                    Err(error) => {
                        log::error!("[{}] Insert SMS error; leaving {} SMS on the SIM for the next poll: {}", self.com_port, sms_list.len(), error);
                        return Err(error);
                    }
                }
            };
        }
        if !consumed.is_empty() {
            if let Err(e) = self.delete_sms_indices(&consumed).await {
                log::warn!("Failed to delete SMS from modem after reading: {}", e);
            }
        }
        Ok((sms_list, contact_ids))
    }

    /// Reads all SMS from modem storage. Returns the regular SMS list plus the
    /// storage indices that were fully handled (SMS, completed multipart SMS,
    /// MMS WAP-push notifications, unparseable PDUs). Callers must delete only
    /// those indices (`delete_sms_indices`): fragments of a multipart SMS whose
    /// other parts have not arrived yet are left in storage so the next poll can
    /// complete them, and SMS arriving after this listing are not wiped unread.
    pub async fn read_sms(&self, sms_type: SmsType) -> io::Result<(Vec<ModemSMS>, Vec<u32>)> {
        self.read_sms_dropping_before(sms_type, None).await
    }

    /// `read_sms`, also deleting multipart fragments older than `drop_before` (the previous
    /// SIM's: local 12-13, a Lebara 1/5 fragment was kept for the Chinese SIM that followed).
    async fn read_sms_dropping_before(&self, sms_type: SmsType, drop_before: Option<chrono::NaiveDateTime>) -> io::Result<(Vec<ModemSMS>, Vec<u32>)> {
        let command = format!("AT+CMGL={}\r\n", sms_type.to_at_command_pdu());
        // Otherwise CMGL lists the module's default store and SMS land where they are never read.
        if self.sms_storage_pending.load(std::sync::atomic::Ordering::SeqCst) {
            self.select_sms_storage().await?;
        }
        let response = match self.send_command_with_ok(&command).await {
            Ok(response) => response,
            Err(error) if Self::sms_service_not_ready(&error) => {
                log::warn!(
                    "[{}] AT+CMGL was rejected ({}); selecting SMS storage before reading again",
                    self.com_port,
                    error
                );
                let _ = self.send_command_with_ok("AT+CMGF=0\r\n").await;
                self.select_sms_storage().await?;
                self.send_command_with_ok(&command).await?
            }
            Err(error) => return Err(error),
        };

        let sim_id = self.sim_id.read().await.clone().unwrap_or_default();
        let trimmed = response.trim();
        if trimmed != "OK" && !trimmed.is_empty() {
            log::debug!("[{}] AT+CMGL raw response: {}", sim_id, trimmed);
        }
        let mut batch = parse_pdu_sms(&response, &sim_id);
        if let Some(cutoff) = drop_before {
            let (old, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut batch.incomplete).into_iter()
                .partition(|item| item.timestamp < cutoff);
            for item in &old {
                log::info!("[{}] SIM swap: deleting {} fragment(s) of a multipart SMS from {} (ref {}) of the previous SIM",
                    self.com_port, item.indices.len(), item.sender, item.reference);
                batch.consumed_indices.extend(item.indices.iter().copied());
            }
            batch.incomplete = kept;
        }
        // Part 1 of Three's 5-part welcome SMS holds the number; do not wait for parts that may never come.
        let early_welcome: Vec<ModemSMS> = batch.incomplete.iter()
            .filter_map(|item| {
                let first = item.parts.first()?.as_ref()?;
                crate::phone_number::parse_welcome_sms(first)?;
                Some(ModemSMS { contact: item.sender.clone(), timestamp: item.timestamp, message: first.clone(), send: false, sim_id: sim_id.clone() })
            })
            .collect();
        let mut sms_list = batch.messages;
        let mut consumed = batch.consumed_indices;
        let expired = self.take_expired_incomplete(batch.incomplete, Instant::now());
        for partial in expired {
            log::warn!(
                "[{}] Multipart SMS from {} (ref {}, {} parts) still incomplete after {} min; storing received parts",
                sim_id,
                partial.sender,
                partial.reference,
                partial.total,
                INCOMPLETE_MULTIPART_TIMEOUT.as_secs() / 60
            );
            consumed.extend(partial.indices.iter().copied());
            sms_list.push(partial.into_partial_sms(&sim_id));
        }
        // Capture MMS WAP-push notifications *before* the caller deletes SMS from
        // the modem (this is our only chance -- there is no "leave undeleted for
        // retry" option like a ModemManager-based stack would have).
        for candidate in batch.mms_candidates {
            if let Err(e) = crate::mms_wap::handle_notification_candidate(&sim_id, candidate).await
            {
                log::warn!(
                    "[{}] Failed to process MMS WAP-push notification: {}",
                    sim_id,
                    e
                );
            }
        }
        if !early_welcome.is_empty() {
            if let Err(error) = self.sync_welcome_sms_identity(&early_welcome).await {
                log::warn!("[{}] Welcome SMS SIM sync from its first part failed: {}", self.com_port, error);
            }
        }
        Ok((sms_list, consumed))
    }

    /// Track still-incomplete multipart SMS and return the ones that have
    /// waited longer than `INCOMPLETE_MULTIPART_TIMEOUT`.
    fn take_expired_incomplete(
        &self,
        incomplete: Vec<crate::decode::IncompleteMultipart>,
        now: Instant,
    ) -> Vec<crate::decode::IncompleteMultipart> {
        let mut seen = self
            .incomplete_multipart_seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut still_pending = std::collections::HashMap::new();
        let mut expired = Vec::new();
        for item in incomplete {
            let key = (item.sender.clone(), item.reference, item.total);
            let first_seen = seen.get(&key).copied().unwrap_or(now);
            if now.duration_since(first_seen) >= INCOMPLETE_MULTIPART_TIMEOUT {
                expired.push(item);
            } else {
                if first_seen == now {
                    log::info!(
                        "[{}] Multipart SMS from {} (ref {}) has {}/{} parts; keeping fragments until the rest arrive",
                        self.com_port,
                        item.sender,
                        item.reference,
                        item.parts.iter().filter(|p| p.is_some()).count(),
                        item.total
                    );
                }
                still_pending.insert(key, first_seen);
            }
        }
        *seen = still_pending;
        expired
    }

    /// Delete the given storage indices (AT+CMGD=<index>).
    pub async fn delete_sms_indices(&self, indices: &[u32]) -> io::Result<()> {
        let mut first_error = None;
        for index in indices {
            if let Err(e) = self
                .send_command_with_ok(&format!("AT+CMGD={}\r\n", index))
                .await
            {
                log::warn!("[{}] Failed to delete SMS index {}: {}", self.com_port, index, e);
                first_error.get_or_insert(e);
            }
        }
        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    async fn get_modem_info<T>(
        &self,
        command: &str,
        parser: fn(&str) -> Option<T>,
    ) -> io::Result<Option<T>> {
        let raw_response = self.send_command_with_ok(command).await?;
        let cleaned_response = raw_response.trim().replace("OK", "");
        Ok(parser(&cleaned_response))
    }

    /// Ping the modem with a harmless command and a short timeout to verify it
    /// is actually responsive.  Some virtual COM ports open successfully but
    /// never return data; this catches them before we waste time on longer
    /// commands.
    pub async fn is_responsive(&self) -> bool {
        const PROBE_ATTEMPTS: usize = 2;

        for attempt in 0..PROBE_ATTEMPTS {
            let (tx, rx) = tokio::sync::oneshot::channel::<io::Result<String>>();
            let command = ATCommand {
                command: "AT\r\n".to_string(),
                response_tx: tx,
                _priority: 5,
                // Start at MAX_RETRIES so command_processor performs a single
                // quick probe attempt instead of 4 long timeout retries.
                retries: MAX_RETRIES,
                counted: false,
            };
            if self.command_tx.send(command).is_err() {
                return false;
            }

            let ok = matches!(
                tokio::time::timeout(Duration::from_secs(5), rx).await,
                Ok(Ok(Ok(resp))) if resp.trim().contains("OK")
            );

            if ok {
                return true;
            }

            if attempt + 1 < PROBE_ATTEMPTS {
                tokio::time::sleep(Duration::from_millis(700)).await;
            }
        }

        false
    }

    pub async fn get_signal_quality(&self) -> io::Result<Option<SignalQuality>> {
        if full_urc_mode() {
            if let Some((signal, _)) = signal_reports().get(&self.com_port).filter(|(_, at)| at.elapsed() < QIND_REFRESH) {
                return Ok(Some(signal.clone()));
            }
        }
        let signal = self.get_modem_info("AT+CSQ\r\n", SignalQuality::from_response).await;
        if let (true, Ok(Some(signal))) = (full_urc_mode(), &signal) {
            signal_reports().insert(self.com_port.clone(), (signal.clone(), Instant::now()));
        }
        signal
    }

    pub async fn check_network_registration(
        &self,
    ) -> io::Result<Option<NetworkRegistrationStatus>> {
        if full_urc_mode() {
            if let Some(status) = reported_registration(&self.com_port) {
                return Ok(Some(status));
            }
        }
        // AT+CEREG? (EPS/LTE) first; AT+CREG? (CS, 2G/3G) when LTE is not registered.
        let cereg = self
            .get_modem_info("AT+CEREG?\r\n", NetworkRegistrationStatus::from_cereg_response)
            .await;
        if let Ok(Some(status)) = &cereg {
            if status.is_registered() {
                if full_urc_mode() {
                    store_registration(&self.com_port, true, status.clone());
                }
                return Ok(Some(status.clone()));
            }
        }
        let creg = self.get_modem_info("AT+CREG?\r\n", NetworkRegistrationStatus::from_response).await;
        if full_urc_mode() {
            if let Ok(Some(status)) = &cereg {
                store_registration(&self.com_port, true, status.clone());
            }
            if let Ok(Some(status)) = &creg {
                store_registration(&self.com_port, false, status.clone());
            }
        }
        match (cereg, creg) {
            (Ok(cereg), Ok(creg)) => Ok(combined_registration(creg.as_ref(), cereg.as_ref())),
            (Ok(Some(cereg)), Err(_)) => Ok(Some(cereg)),
            (_, creg) => creg,
        }
    }

    pub async fn check_operator(&self) -> io::Result<Option<OperatorInfo>> {
        if full_urc_mode() {
            if let Some((operator, _)) = operator_reports().get(&self.com_port).filter(|(_, at)| at.elapsed() < QIND_REFRESH) {
                return Ok(Some(operator.clone()));
            }
        }
        let operator = self.get_modem_info("AT+COPS?\r\n", OperatorInfo::from_response).await;
        if let (true, Ok(Some(operator))) = (full_urc_mode(), &operator) {
            operator_reports().insert(self.com_port.clone(), (operator.clone(), Instant::now()));
        }
        operator
    }

    pub async fn get_modem_model(&self) -> io::Result<Option<ModemInfo>> {
        self.get_modem_info("ATI\r\n", ModemInfo::from_response)
            .await
    }

    pub async fn get_imei(&self) -> io::Result<Option<String>> {
        self.get_modem_info("AT+GSN\r\n", |response| {
            response
                .lines()
                .map(|l| l.trim())
                .find(|l| l.len() == 15 && l.chars().all(|c| c.is_ascii_digit()))
                .map(|s| s.to_string())
        })
        .await
    }

    pub async fn get_sim_iccid(&self) -> io::Result<Option<String>> {
        self.get_modem_info("AT+CCID\r\n", Self::parse_iccid).await
    }

    fn parse_iccid(response: &str) -> Option<String> {
        response
                .lines()
                .find(|line| {
                    line.contains("CCID:")
                        || (line.trim().len() >= 19
                            && line.trim().chars().all(|c| c.is_ascii_hexdigit()))
                })
                .map(|line| {
                    let raw = if line.contains("CCID:") {
                        line.split("CCID:")
                            .nth(1)
                            .map(|s| s.trim().to_string())
                            .unwrap_or_else(|| line.trim().to_string())
                    } else {
                        line.trim().to_string()
                    };
                    // AT+CCID pads an odd last nibble with F. That is not part of the ICCID.
                    crate::esim::normalize_iccid(&raw)
                })
                .filter(|id| !id.is_empty())
    }

    pub async fn get_sim_imsi(&self) -> io::Result<Option<String>> {
        self.get_modem_info("AT+CIMI\r\n", |response| {
            response
                .lines()
                .find(|line| {
                    let trimmed = line.trim();
                    trimmed.len() >= 15 && trimmed.chars().all(|c| c.is_ascii_digit())
                })
                .map(|line| line.trim().to_string())
        })
        .await
    }

    pub async fn get_phone_number(&self) -> io::Result<Option<String>> {
        // Set phonebook memory preference to SIM card before querying MSISDN.
        // Ignore errors — non-critical and modem may already be set correctly.
        let _ = self.send_command_with_ok("AT$QCPBMPREF=1\r\n").await;
        self.get_modem_info("AT+CNUM\r\n", Self::parse_phone_number)
            .await
    }

    /// No call, USSD or queued command: a slow SIM phonebook access cannot hold anything up.
    pub async fn is_idle(&self) -> bool {
        !self.commands_pending() && !self.in_call_or_ussd().await
    }

    pub async fn in_call_or_ussd(&self) -> bool {
        self.inbound_call_id.lock().await.is_some()
            || self.outbound_call_id.lock().await.is_some()
            || self.voice_otp_call_id.lock().await.is_some()
            || self.ussd_reply_tx.lock().await.is_some()
    }

    /// `+QCFG: "ims",1,1`: the last value is whether IMS (VoLTE) is registered.
    fn parse_ims_registered(response: &str) -> Option<bool> {
        let line = response.lines().find(|line| line.trim_start().starts_with("+QCFG: \"ims\""))?;
        Some(line.split(',').nth(2)?.trim() == "1")
    }

    pub async fn ims_registered(&self) -> Option<bool> {
        let response = self.send_command_with_ok("AT+QCFG=\"ims\"\r\n").await.ok()?;
        Self::parse_ims_registered(&response)
    }

    /// Radio off and on (the SIM stays powered): the module attaches again and retries IMS,
    /// often on another band (UK Three: no IMS on band 20, then IMS on band 1).
    pub async fn reattach_network(&self) -> io::Result<()> {
        self.send_command_with_ok("AT+CFUN=4\r\n").await?;
        tokio::time::sleep(Duration::from_secs(3)).await;
        let mut result = Ok(());
        for _ in 0..3 {
            result = self.send_command_with_ok("AT+CFUN=1\r\n").await.map(|_| ());
            if result.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        result
    }

    /// One AT+CPBS/AT+CPBW pair, never repeated: the SIM is in a remote SIM bank and a retried
    /// write right after USSD left 10 of 2085 UK modules answering nothing.
    pub async fn write_own_number(&self, phone_number: &str) -> io::Result<()> {
        self.send_command_with_ok("AT+CPBS=\"ON\"\r\n").await?;
        self.send_command_with_ok(&format!("AT+CPBW=1,\"{}\",145\r\n", phone_number)).await?;
        Ok(())
    }

    pub async fn answers_at(&self) -> bool {
        matches!(self.send_command_outer_timeout("AT\r\n", 5).await, Ok(response) if response.contains("OK"))
    }

    fn parse_phone_number(response: &str) -> Option<String> {
        response
            .lines()
            .find(|line| line.starts_with("+CNUM:"))
            .and_then(|line| {
                let parts: Vec<&str> = line.split(',').collect();
                if parts.len() >= 2 {
                    let number = parts[1].trim().trim_matches('"').to_string();
                    if number.is_empty() || crate::phone_number::is_placeholder_msisdn(&number) {
                        None
                    } else {
                        Some(number)
                    }
                } else {
                    None
                }
            })
    }

    fn format_log(input: &str) -> String {
        input
            .replace("\r\n", "\\r\\n")
            .replace("\r", "\\r")
            .replace("\n", "\\n")
    }

    fn cme_code(err: &io::Error) -> Option<String> {
        let upper = err.to_string().to_ascii_uppercase();
        let (_, tail) = upper.split_once("+CME")?;
        let tail = tail.trim_start_matches(|character: char| character.is_ascii_whitespace() || character == ':').strip_prefix("ERROR")?;
        Some(tail
            .trim_start_matches(|character: char| character.is_ascii_whitespace() || character == ':')
            .chars()
            .take_while(|character| character.is_ascii_digit())
            .collect())
    }

    /// +CME ERROR 13 (SIM failure) / 50: recovered by a module restart.
    pub(crate) fn is_recoverable_sim_error(err: &io::Error) -> bool {
        matches!(Self::cme_code(err).as_deref(), Some("13" | "50"))
    }

    /// +CME ERROR 14 (SIM busy): transient while the SIM initialises; retry without restarting.
    pub(crate) fn is_sim_busy_error(err: &io::Error) -> bool {
        Self::cme_code(err).as_deref() == Some("14")
    }

    /// Marker carried by the error returned once a CME 13/50 recovery reboot was sent.
    pub(crate) const SIM_RECOVERY_REBOOT_MARKER: &'static str = "SIM_RECOVERY_REBOOT";
    /// After AT+CFUN=1,1 the module drops off USB for at least this long.
    pub(crate) const SIM_RECOVERY_REBOOT_QUIET: Duration = Duration::from_secs(35);

    fn sim_recoveries() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, (Instant, u32)>> {
        static RECOVERIES: std::sync::OnceLock<
            std::sync::Mutex<std::collections::HashMap<String, (Instant, u32)>>,
        > = std::sync::OnceLock::new();
        RECOVERIES
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Back-off between recovery reboots of one port: 2, 4, 8, then every 10 minutes.
    pub(crate) fn sim_recovery_cooldown(consecutive: u32) -> Duration {
        const BASE_SECS: u64 = 120;
        const MAX_SECS: u64 = 600;
        let factor = 1_u64 << consecutive.saturating_sub(1).min(3);
        Duration::from_secs((BASE_SECS * factor).min(MAX_SECS))
    }

    /// True while a recovery reboot sent on this port is still inside its quiet window.
    pub(crate) fn sim_recovery_reboot_pending(com_port: &str) -> Option<Duration> {
        let recoveries = Self::sim_recoveries();
        let (at, _) = recoveries.get(com_port)?;
        Self::SIM_RECOVERY_REBOOT_QUIET.checked_sub(at.elapsed()).filter(|left| !left.is_zero())
    }

    pub(crate) fn is_sim_recovery_reboot(err: &str) -> bool {
        err.contains(Self::SIM_RECOVERY_REBOOT_MARKER)
    }

    fn clear_sim_recovery_backoff(&self) {
        Self::sim_recoveries().remove(&self.com_port);
    }

    /// How long this port has kept reporting CME 13/50 (per COM port, across handles). Not
    /// cleared by CPIN READY: UK COM89 answered CPIN READY but CME 13 on the ICCID read, and the
    /// grace restarted every init so it was never rebooted. Three minutes without failures start
    /// over (with 50 ports re-initialising, one port's attempts were over a minute apart).
    fn sim_failure_streak(com_port: &str, failing: bool) -> Duration {
        static SINCE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, (Instant, Instant)>>> =
            std::sync::OnceLock::new();
        let mut since = SINCE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        if !failing {
            since.remove(com_port);
            return Duration::ZERO;
        }
        let now = Instant::now();
        let entry = since.entry(com_port.to_string()).or_insert((now, now));
        if now.duration_since(entry.1) > Duration::from_secs(180) {
            entry.0 = now;
        }
        entry.1 = now;
        now.duration_since(entry.0)
    }

    /// The SIMs sit in a remote SIM bank: a CME 13 can be a stalled link that comes back by itself,
    /// but since the pool firmware update AT+CFUN=1,1 recovers it at once (UK 2026-12-11).
    pub(crate) const SIM_FAILURE_GRACE: Duration = Duration::from_secs(20);

    /// Whether a CME 13/50 on this port should now be answered with a recovery reboot.
    pub(crate) async fn sim_failure_reboot_due(&self, cause: &io::Error) -> bool {
        if sim_removed_for(&self.com_port).is_some_and(|removed| removed < SIM_SWAP_WAIT) {
            log::debug!("[CPIN恢复] 端口 {} SIM slot reported empty (+QSIMSTAT); waiting for the next SIM instead of rebooting", self.com_port);
            return false;
        }
        let failing_for = Self::sim_failure_streak(&self.com_port, true);
        if sim_pacing().note_failure(&self.com_port) {
            return false;
        }
        if failing_for < Self::SIM_FAILURE_GRACE {
            static LAST_LOG: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, Instant>>> =
                std::sync::LazyLock::new(Default::default);
            let mut last_log = LAST_LOG.lock().unwrap_or_else(|e| e.into_inner());
            if last_log.get(&self.com_port).is_none_or(|at| at.elapsed() >= Duration::from_secs(15)) {
                last_log.insert(self.com_port.clone(), Instant::now());
                info!("[CPIN恢复] 端口 {} {} 已持续 {} 秒，等待远程 SIM 自行恢复（{} 秒后再重启）",
                    self.com_port, cause, failing_for.as_secs(), Self::SIM_FAILURE_GRACE.as_secs());
            }
            return false;
        }
        if !self.sim_recovery_allowed().await {
            info!("[CPIN恢复] 端口 {} 仍为 {}，恢复重启处于退避期或排队中", self.com_port, cause);
            return false;
        }
        Self::sim_failure_streak(&self.com_port, false);
        true
    }

    /// Whether an `AT+CFUN=1,1` SIM recovery may run now. eSIM machines recover with
    /// `ath0` instead, and repeat reboots back off so a dead SIM is not rebooted in a
    /// tight loop. The counter resets once the port reads CPIN READY.
    pub(crate) async fn sim_recovery_allowed(&self) -> bool {
        if *self.machine_type.read().await == Some(MachineType::Esim) || self.is_esim_mode().await {
            return false;
        }
        let mut recoveries = Self::sim_recoveries();
        let now = Instant::now();
        match recoveries.get(&self.com_port).copied() {
            Some((at, count)) if now.duration_since(at) < Self::sim_recovery_cooldown(count) => false,
            _ if !sim_pacing().take_reboot_slot() => false,
            previous => {
                let count = previous.map_or(1, |(_, count)| count.saturating_add(1));
                recoveries.insert(self.com_port.clone(), (now, count));
                true
            }
        }
    }

    /// Send AT+CFUN=1,1 for a CME 13/50 SIM failure and return at once. The caller
    /// must drop this handle and re-initialise after `SIM_RECOVERY_REBOOT_QUIET`:
    /// waiting inside a timeout-wrapped SIM query got cancelled before the module was back.
    pub(crate) async fn start_sim_recovery_reboot(&self, cause: &io::Error) -> io::Error {
        warn!(
            "[CPIN恢复] 端口 {} (设备 {}) 检测到可恢复错误 {}，发送 AT+CFUN=1,1；{} 秒后重新初始化",
            self.com_port,
            self.name,
            cause,
            Self::SIM_RECOVERY_REBOOT_QUIET.as_secs()
        );
        self.reboot().await;
        io::Error::other(format!("{}: {} ({})", Self::SIM_RECOVERY_REBOOT_MARKER, self.com_port, cause))
    }

    pub async fn send_sms_text(
        &self,
        contact: &Contact,
        message: &str,
    ) -> anyhow::Result<(i64, String)> {
        let phone = if contact.id.starts_with('+') || contact.id.chars().all(|c| c.is_ascii_digit())
        {
            contact.id.clone()
        } else {
            contact.name.clone()
        };
        info!("Sending SMS text to {}: {}", phone, message);

        let sim_id = self.sim_id.read().await.clone().unwrap_or_default();

        let sms = Sms {
            id: 0,
            contact_id: contact.id.clone(),
            timestamp: now_gmt8().with_nanosecond(0).unwrap(),
            message: message.to_string(),
            sim_id,
            send: true,
            status: crate::db::SmsStatus::Loading,
            uploaded_to_platform: false,
            platform_item_id: None,
            platform_uploaded_at: None,
            platform_response: None,
        };

        let sms_id = sms.insert().await?;

        match self.send_text_message(&phone, message).await {
            Ok(_) => {
                Sms::update_status_by_id(sms_id, crate::db::SmsStatus::Read).await?;
                Ok((sms_id, contact.id.clone()))
            }
            Err(e) => {
                Sms::update_status_by_id(sms_id, crate::db::SmsStatus::Failed).await?;
                Err(e)
            }
        }
    }

    async fn send_text_message(&self, phone: &str, message: &str) -> anyhow::Result<()> {
        self.send_sms_content(&format!("AT+CMGS=\"{}\"\r", phone), message, |msg| {
            string_to_ucs2_pub(msg)
        })
        .await?;
        Ok(())
    }

    pub(super) async fn sync_welcome_sms_identity(&self, sms_list: &[ModemSMS]) -> anyhow::Result<()> {
        let candidates: Vec<_> = sms_list.iter().filter(|sms| !sms.send)
            .filter_map(|sms| crate::phone_number::parse_welcome_sms(&sms.message).map(|identity| (sms, identity)))
            .collect();
        let Some((sms, identity)) = candidates.first() else { return Ok(()); };
        if crate::db::AppSetting::get("welcome_sms_phone_sync_enabled").await?.as_deref() != Some("true") {
            return Ok(());
        }
        if candidates.iter().any(|(_, candidate)| candidate.phone_number != identity.phone_number) {
            anyhow::bail!("Conflicting welcome SMS numbers; no SIM write performed");
        }
        let Some(sim_id) = self.sim_id.read().await.clone() else { return Ok(()); };
        let _phone_guard = SimCard::lock_phone_number(&sim_id).await;
        let current_sim = self.sim_id.read().await;
        let esim_mode = self.esim_mode.read().await;
        if sms.sim_id != sim_id || current_sim.as_deref() != Some(sim_id.as_str()) || *esim_mode {
            return Ok(());
        }
        let Some(card) = SimCard::find_by_conditions(Some(&sim_id), None, None, None).await?.into_iter().next() else {
            return Ok(());
        };
        if !card.accepts_welcome_sms_number(&identity.phone_number) {
            return Ok(());
        }
        let command_guard = self.command_lock.lock().await;
        let type_reply = self.send_command_exclusive("ath?\r\n", &command_guard).await?;
        let machine_type = MachineType::from_type_reply(&type_reply);
        let iccid_reply = self.send_command_exclusive("AT+CCID\r\n", &command_guard).await?;
        let current_iccid = Self::parse_iccid(&iccid_reply)
            .ok_or_else(|| anyhow::anyhow!("Cannot verify receiving SIM ICCID"))?;
        if crate::esim::normalize_iccid(&current_iccid) != crate::esim::normalize_iccid(&sim_id) {
            anyhow::bail!("Receiving SIM identity changed; no SIM write performed");
        }
        match machine_type {
            // No SIM phonebook write: it crossed the internet to the remote SIM bank and hung modules.
            MachineType::Normal | MachineType::Msim | MachineType::Esim => {}
            MachineType::Unknown => anyhow::bail!("Cannot verify machine type; identity not saved"),
        }
        drop(command_guard);
        if card.save_welcome_sms_identity(&identity.phone_number, identity.operator).await? {
            log::info!("[{}] Welcome SMS identity saved: operator={}", self.com_port, identity.operator);
        }
        Ok(())
    }

    /// Re-applies a stored welcome SMS when the first sync was skipped or failed
    /// (e.g. command timeouts while 128 new SIMs register at once).
    pub(crate) async fn retry_welcome_sms_identity(&self) {
        const RETRY_INTERVAL: Duration = Duration::from_secs(60);
        static LAST_TRY: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, Instant>>> =
            std::sync::LazyLock::new(Default::default);
        let Some(sim_id) = self.sim_id.read().await.clone() else { return };
        {
            let mut last_try = LAST_TRY.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if last_try.get(&sim_id).is_some_and(|at| at.elapsed() < RETRY_INTERVAL) {
                return;
            }
            last_try.insert(sim_id.clone(), Instant::now());
        }
        let has_number = SimCard::find_by_conditions(Some(&sim_id), None, None, None).await
            .ok()
            .and_then(|cards| cards.into_iter().next())
            .is_some_and(|card| card.phone_number.is_some_and(|phone| !phone.trim().is_empty()));
        if has_number {
            return;
        }
        match crate::db::Sms::find_welcome_sms(&sim_id).await {
            Ok(stored) if !stored.is_empty() => {
                if let Err(error) = self.sync_welcome_sms_identity(&stored).await {
                    log::warn!("[{}] Welcome SMS SIM sync retry failed: {}", self.com_port, error);
                }
            }
            Ok(_) => {}
            Err(error) => log::warn!("[{}] Cannot read stored welcome SMS: {}", self.com_port, error),
        }
    }

    async fn send_command_exclusive(
        &self,
        command: &str,
        guard: &tokio::sync::MutexGuard<'_, ()>,
    ) -> io::Result<String> {
        Self::execute_command_locked(
            &self.write_half, &self.reader_state, command, &self.name, Duration::from_secs(8), guard,
        ).await
    }

    pub async fn read_sms_sync_insert(&self, _sms_type: SmsType) -> anyhow::Result<()> {
        let (sms_list, _) = self.take_stored_sms().await?;
        if !sms_list.is_empty() {
            if let Err(error) = self.sync_welcome_sms_identity(&sms_list).await {
                log::warn!("[{}] Welcome SMS SIM sync failed: {}", self.com_port, error);
            }
            // This read takes the SMS off the module, so the regular reader never uploads them.
            self.upload_recent_sms(&sms_list).await;
        }
        Ok(())
    }

    /// Uploads SMS that a read other than the regular one took off the module (UK 2026-12-12
    /// 09:50: Telegram and Ticketmaster codes stored but never uploaded). Older SMS were
    /// left on the module while nothing read it; their orders are gone.
    pub(crate) async fn upload_recent_sms(&self, sms_list: &[ModemSMS]) {
        let since = now_gmt8() - chrono::Duration::minutes(15);
        let recent: Vec<ModemSMS> = sms_list.iter().filter(|sms| !sms.send && sms.timestamp >= since).cloned().collect();
        if !recent.is_empty() {
            self.upload_incoming_sms(&recent).await;
        }
    }

    pub async fn get_sms_center(&self) -> io::Result<Option<String>> {
        self.get_modem_info("AT+CSCA?\r\n", |response| {
            response
                .lines()
                .find(|line| line.starts_with("+CSCA:"))
                .and_then(|line| {
                    line.split('"')
                        .nth(1)
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string())
                })
        })
        .await
    }

    pub async fn get_network_info(&self) -> io::Result<Option<String>> {
        self.get_modem_info("AT+CPSI?\r\n", |response| {
            response
                .lines()
                .find(|line| line.starts_with("+CPSI:"))
                .map(|line| line.to_string())
        })
        .await
    }

    pub async fn get_sim_status(&self) -> io::Result<Option<String>> {
        let result = self.read_sim_status().await;
        if result.as_ref().is_ok_and(|status| status.as_deref().is_some_and(|value| value.trim().eq_ignore_ascii_case("READY"))) {
            self.sim_absence_suspected.store(false, std::sync::atomic::Ordering::SeqCst);
            self.clear_sim_recovery_backoff();
        }
        result
    }

    async fn query_cpin(&self) -> io::Result<Option<String>> {
        self.get_modem_info("AT+CPIN?\r\n", |response| {
            response
                .lines()
                .find(|line| line.starts_with("+CPIN:"))
                .and_then(|line| line.split(':').nth(1).map(|s| s.trim().to_string()))
        })
        .await
    }

    /// How long this port has answered CPIN with nothing but CME 14. Kept per
    /// COM port, not per handle, because each init attempt opens a new handle.
    fn sim_busy_streak(com_port: &str, busy: bool) -> Duration {
        static SINCE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, Instant>>> =
            std::sync::OnceLock::new();
        let mut since = SINCE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        if !busy {
            since.remove(com_port);
            return Duration::ZERO;
        }
        since.entry(com_port.to_string()).or_insert_with(Instant::now).elapsed()
    }

    /// CME 14 longer than this is a wedged SIM, not a slow one; only a reboot clears it.
    pub(crate) const SIM_BUSY_STUCK: Duration = Duration::from_secs(45);

    async fn read_sim_status(&self) -> io::Result<Option<String>> {
        // CME 14 is normal while a fresh SIM or a rebooting module initialises.
        // The retry budget must fit inside the 20s init timeout, otherwise the
        // caller is cancelled before it can act on a SIM that stays busy.
        const SIM_BUSY_RETRIES: u8 = 6;
        const SIM_BUSY_DELAY_SECS: u64 = 2;

        let mut first_err = match self.query_cpin().await {
            Ok(status) => {
                Self::sim_busy_streak(&self.com_port, false);
                return Ok(status);
            }
            Err(e) => {
                note_sim_trouble(&self.com_port);
                e
            }
        };

        let mut busy_for = Duration::ZERO;
        for attempt in 1..=SIM_BUSY_RETRIES {
            if !Self::is_sim_busy_error(&first_err) {
                break;
            }
            busy_for = Self::sim_busy_streak(&self.com_port, true);
            if busy_for >= Self::SIM_BUSY_STUCK {
                break;
            }
            info!(
                "[CPIN] {} SIM busy (+CME ERROR: 14) for {}s, retry {}/{} in {}s",
                self.com_port, busy_for.as_secs(), attempt, SIM_BUSY_RETRIES, SIM_BUSY_DELAY_SECS
            );
            tokio::time::sleep(Duration::from_secs(SIM_BUSY_DELAY_SECS)).await;
            match self.query_cpin().await {
                Ok(status) => {
                    Self::sim_busy_streak(&self.com_port, false);
                    return Ok(status);
                }
                Err(e) => first_err = e,
            }
        }
        if Self::is_sim_busy_error(&first_err) {
            busy_for = busy_for.max(Self::sim_busy_streak(&self.com_port, true));
            if busy_for < Self::SIM_BUSY_STUCK {
                return Err(first_err);
            }
            if !self.sim_recovery_allowed().await {
                info!(
                    "[CPIN恢复] 端口 {} +CME ERROR: 14 已持续 {} 秒，恢复重启处于退避期",
                    self.com_port, busy_for.as_secs()
                );
                return Err(first_err);
            }
            Self::sim_busy_streak(&self.com_port, false);
            return Err(self.start_sim_recovery_reboot(&first_err).await);
        }
        Self::sim_busy_streak(&self.com_port, false);
        // Only "not inserted" blanks the dashboard. CME 13/50 keep the last SIM identity.
        if matches!(Self::cme_code(&first_err).as_deref(), Some("10")) {
            self.sim_absence_suspected.store(true, std::sync::atomic::Ordering::SeqCst);
        }

        if !Self::is_recoverable_sim_error(&first_err) {
            return Err(first_err);
        }
        if !self.sim_failure_reboot_due(&first_err).await {
            return Err(first_err);
        }
        Err(self.start_sim_recovery_reboot(&first_err).await)
    }

    pub async fn get_memory_status(&self) -> io::Result<Option<String>> {
        self.get_modem_info("AT+CPMS?\r\n", |response| {
            response
                .lines()
                .find(|line| line.starts_with("+CPMS:"))
                .map(|line| line.to_string())
        })
        .await
    }

    pub async fn get_temperature_info(&self) -> io::Result<Option<String>> {
        self.get_modem_info("AT+QTEMP?\r\n", |response| {
            response
                .lines()
                .find(|line| line.starts_with("+QTEMP:"))
                .map(|line| line.to_string())
        })
        .await
    }

    pub async fn set_sms_storage(&self, sms_storage: SmsStorage) -> io::Result<()> {
        let storage_str = match sms_storage {
            SmsStorage::SIM => "SM",
            SmsStorage::ME => "ME",
            SmsStorage::MT => "MT",
        };

        let cmd = format!("AT+CPMS=\"{0}\",\"{0}\",\"{0}\"\r\n", storage_str);

        match self.send_command_with_ok(&cmd).await {
            Ok(_) => {
                info!(
                    "SMS storage changed to {} for device {}",
                    storage_str, self.name
                );
                Ok(())
            }
            Err(e) => {
                error!(
                    "Failed to change SMS storage to {} for device {}: {}",
                    storage_str, self.name, e
                );
                Err(e)
            }
        }
    }

    pub async fn get_sms_storage_status(&self) -> io::Result<Option<String>> {
        self.get_modem_info("AT+CPMS?\r\n", |response| {
            response
                .lines()
                .find(|line| line.starts_with("+CPMS:"))
                .map(|line| line.to_string())
        })
        .await
    }

    // ─── Voice call AT commands ────────────────────────────────────────────────

    /// Initiate an outbound voice call. The trailing `;` keeps AT command mode active.
    pub async fn make_call(&self, phone: &str) -> io::Result<()> {
        self.send_command_with_ok(&format!("ATD{};\r\n", phone))
            .await?;
        Ok(())
    }

    /// Query the current call list. Returns raw response (contains "+CLCC:" lines when calls active).
    pub async fn query_clcc(&self) -> io::Result<String> {
        self.send_command_with_ok("AT+CLCC\r\n").await
    }

    /// Answer an incoming call.
    pub async fn answer_call(&self) -> io::Result<()> {
        self.send_command_with_ok("ATA\r\n").await?;
        Ok(())
    }

    /// Hang up the active or incoming call.
    pub async fn hangup_call(&self) -> io::Result<()> {
        self.send_command_with_ok("ATH\r\n").await?;
        Ok(())
    }

    /// Send a USSD code and wait for the network's `+CUSD:` reply.
    /// Returns the decoded response text.
    pub async fn send_ussd(&self, code: &str) -> io::Result<String> {
        if code.is_empty() || code.len() > 32 || !code.chars().all(|c| c.is_ascii_digit() || matches!(c, '*' | '#' | '+')) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "USSD code may only contain digits, *, # and +"));
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        // A USSD dialogue left open on the module or network makes the next request go unanswered.
        let _ = self.send_command("AT+CUSD=2\r\n").await;
        *self.ussd_reply_tx.lock().await = Some(tx);
        let result = async {
            // The modem runs with AT+CSCS="UCS2", so the USSD string is UCS2 hex.
            let encoded = string_to_ucs2_pub(code).map_err(io::Error::other)?;
            let response = self
                .send_command_outer_timeout(&format!("AT+CUSD=1,\"{}\",15\r\n", encoded), 30)
                .await?;
            if !response.contains("OK") {
                return Err(io::Error::other(format!("AT+CUSD failed: {}", Self::format_log(&response))));
            }
            let line = match response.lines().find(|line| line.trim_start().starts_with("+CUSD:")) {
                Some(line) => line.to_string(),
                None => tokio::time::timeout(Duration::from_secs(USSD_REPLY_SECS), rx)
                    .await
                    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("No USSD reply within {}s", USSD_REPLY_SECS)))?
                    .map_err(|_| io::Error::other("USSD reply channel closed"))?,
            };
            parse_cusd(&line)
        }
        .await;
        *self.ussd_reply_tx.lock().await = None;
        match &result {
            Ok(text) => info!("[USSD {}] {} reply: {:?}", self.com_port, code, text),
            Err(error) => warn!("[USSD {}] {} failed: {}", self.com_port, code, error),
        }
        result
    }

    /// Deliver a `+CUSD:` URC to a pending `send_ussd`; returns false when nobody waits.
    pub async fn deliver_ussd_reply(&self, line: &str) -> bool {
        match self.ussd_reply_tx.lock().await.take() {
            Some(tx) => tx.send(line.to_string()).is_ok(),
            None => false,
        }
    }

    async fn nwscanmode(&self) -> io::Result<u8> {
        let response = self.send_command_with_ok("AT+QCFG=\"nwscanmode\"\r\n").await?;
        response
            .lines()
            .find_map(|line| line.trim().strip_prefix("+QCFG: \"nwscanmode\","))
            .and_then(|value| value.split(',').next()?.trim().parse().ok())
            .ok_or_else(|| io::Error::other("Module did not report nwscanmode"))
    }

    async fn set_nwscanmode(&self, mode: u8) -> io::Result<()> {
        self.send_command_with_ok(&format!("AT+QCFG=\"nwscanmode\",{},1\r\n", mode)).await?;
        Ok(())
    }

    /// Access technology of the serving cell from AT+COPS? (0/1/3 = GSM, 2 = 3G, 7 = 4G); in full
    /// URC mode from the last `+QIND: "act"` report.
    async fn serving_access_technology(&self) -> Option<u8> {
        if full_urc_mode() {
            if let Some((act, _)) = access_reports().get(&self.com_port).filter(|(_, at)| at.elapsed() < QIND_REFRESH) {
                return access_technology_code(act);
            }
        }
        cops_access_technology(&self.send_command("AT+COPS?\r\n").await.ok()?)
    }

    /// Registered on GSM: let the location update finish, then send; an unanswered request is
    /// sent once more before leaving 2G (switching networks again costs far more).
    async fn send_ussd_on_2g(&self, code: &str) -> Result<String, String> {
        let rssi = self.csq_rssi().await;
        info!("[USSD {}] registered on 2G ({}), sending {}", self.com_port, signal_note(rssi), code);
        tokio::time::sleep(Duration::from_secs(USSD_SETTLE_SECS)).await;
        let mut last_error = String::new();
        for attempt in 1..=USSD_ATTEMPTS_ON_2G {
            match self.send_ussd(code).await {
                Ok(text) => return Ok(text),
                Err(error) => {
                    last_error = error.to_string();
                    if attempt < USSD_ATTEMPTS_ON_2G {
                        warn!("[USSD {}] attempt {}/{} failed ({}), sending again on 2G", self.com_port, attempt, USSD_ATTEMPTS_ON_2G, error);
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }
            }
        }
        Err(format!("2G USSD 失败（{}，已尝试 {} 次）: {}", signal_note(rssi), USSD_ATTEMPTS_ON_2G, last_error))
    }

    async fn csq_rssi(&self) -> Option<i32> {
        self.get_signal_quality().await.ok().flatten().map(|signal| signal.rssi())
    }

    /// Waits until the module is registered on a GSM cell, `stop` is set, the port is closed or
    /// `max_wait` passes. CREG alone is not enough: right after the switch it still reports the
    /// LTE combined attach.
    async fn wait_2g_registration(&self, stop: &std::sync::atomic::AtomicBool, max_wait: Option<Duration>) -> Result<(), String> {
        let started = Instant::now();
        let mut next_report = Duration::from_secs(60);
        loop {
            let registered = self.wait_registered(&[false], Duration::from_secs(1)).await.is_some();
            let act = self.serving_access_technology().await;
            if registered && matches!(act, Some(0 | 1 | 3)) {
                return Ok(());
            }
            if stop.load(std::sync::atomic::Ordering::SeqCst)
                || matches!(*self._connection_state.read().await, ConnectionState::Disconnected)
            {
                return Err("等待注册到 2G 时已停止".to_string());
            }
            if max_wait.is_some_and(|limit| started.elapsed() >= limit) {
                return Err(format!("{} 秒内未注册到 2G（{}），下一轮再试", started.elapsed().as_secs(), signal_note(self.csq_rssi().await)));
            }
            if started.elapsed() >= next_report {
                info!("[USSD {}] still waiting for 2G after {} s: creg_registered={} act={:?} {}",
                    self.com_port, started.elapsed().as_secs(), registered, act, signal_note(self.csq_rssi().await));
                next_report += Duration::from_secs(60);
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    /// Waits until one of the domains (true = EPS/4G via CEREG, false = CS via CREG) is registered
    /// and returns which one.
    async fn wait_registered(&self, domains: &[bool], timeout: Duration) -> Option<bool> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            for &eps in domains {
                let command = if eps { "AT+CEREG?\r\n" } else { "AT+CREG?\r\n" };
                if let Ok(response) = self.send_command(command).await {
                    let status = if eps {
                        NetworkRegistrationStatus::from_cereg_response(&response)
                    } else {
                        NetworkRegistrationStatus::from_response(&response)
                    };
                    if status.is_some_and(|status| matches!(status.status_code().trim(), "1" | "5")) {
                        return Some(eps);
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        None
    }

    /// USSD only works on 2G: switch to GSM only, send the code, then restore automatic (4G) mode.
    /// Without 2G registration no number can be read, so with no `max_wait` the wait only ends when `stop` is set.
    pub async fn send_ussd_on_legacy_network(&self, code: &str, stop: &std::sync::atomic::AtomicBool, max_wait: Option<Duration>) -> Result<String, String> {
        let original = self.nwscanmode().await.map_err(|e| format!("读取网络模式失败: {}", e))?;
        info!("[USSD {}] original nwscanmode={}, switching to 2G for {}", self.com_port, original, code);
        let switched = self.set_nwscanmode(1).await;
        let result = match &switched {
            Err(e) => {
                // Some modules reject GSM-only scan mode (CME ERROR 3); selecting the home network on GSM still works on some.
                warn!("[USSD {}] module rejected 2G-only mode ({}); selecting the home network on GSM instead", self.com_port, Self::format_log(&e.to_string()));
                self.send_ussd_via_gsm_operator(code, stop, max_wait).await.map_err(|cops_error| format!(
                    "模块拒绝切换到 2G（{}）；{}", Self::format_log(&e.to_string()), cops_error))
            }
            Ok(()) => match self.wait_2g_registration(stop, max_wait).await {
                Ok(()) => self.send_ussd_on_2g(code).await,
                Err(error) => Err(error),
            },
        };
        // An open USSD dialogue can keep the module on 2G; close it before switching back.
        let _ = self.send_command("AT+CUSD=2\r\n").await;
        if switched.is_err() {
            // The scan mode never changed: nothing to restore or wait for (Pi 12-29: 25 s per rejected lookup).
            return result;
        }
        // A port that was already 2G/3G-only still goes back to automatic (4G) selection.
        let restore = if matches!(original, 1 | 2) { 0 } else { original };
        let mode_restored = self.restore_nwscanmode(restore).await;
        // Prefer 4G; SIMs without a 4G plan only come back on CREG. The module keeps registering
        // after this, so the wait is short: it only holds the port's USSD slot.
        let restored = if mode_restored {
            match self.wait_registered(&[true], Duration::from_secs(20)).await {
                Some(eps) => Some(eps),
                None => self.wait_registered(&[false], Duration::from_secs(5)).await,
            }
        } else {
            None
        };
        match restored {
            Some(true) => info!("[USSD {}] restored nwscanmode {} and registered on 4G", self.com_port, restore),
            Some(false) => info!("[USSD {}] restored nwscanmode {}; registered on 2G/3G only (no 4G registration)", self.com_port, restore),
            None if mode_restored => warn!("[USSD {}] restored nwscanmode {} but the network is not registered yet", self.com_port, restore),
            None => {}
        }
        if !mode_restored {
            let message = format!("网络模式未能恢复为 {}，请重启该端口", restore);
            return match result {
                Ok(text) => Ok(format!("{} ({})", text, message)),
                Err(error) => Err(format!("{}；{}", error, message)),
            };
        }
        result.map(|text| if restored.is_some() { text } else { format!("{} (已恢复网络模式，网络尚未注册)", text) })
    }

    /// Manually selects the SIM's home network with GSM access (AT+COPS=1,2,"<mccmnc>",0),
    /// sends the code, then returns to automatic selection. Falls back to the current network.
    async fn send_ussd_via_gsm_operator(&self, code: &str, stop: &std::sync::atomic::AtomicBool, max_wait: Option<Duration>) -> Result<String, String> {
        let plmn = self.get_sim_imsi().await.ok().flatten()
            .map(|imsi| imsi.chars().take(5).collect::<String>())
            .filter(|plmn| plmn.len() == 5 && plmn.chars().all(|c| c.is_ascii_digit()));
        let selected = match &plmn {
            Some(plmn) => match self.send_command_outer_timeout(&format!("AT+COPS=1,2,\"{}\",0\r\n", plmn), 180).await {
                Ok(response) if response.contains("OK") => true,
                Ok(response) => {
                    warn!("[USSD {}] GSM operator selection {} failed: {}", self.com_port, plmn, Self::format_log(&response));
                    false
                }
                // The AT processor gives up after 8 s while the module keeps searching.
                Err(error) if error.kind() == io::ErrorKind::TimedOut => true,
                Err(error) => {
                    warn!("[USSD {}] GSM operator selection {} failed: {}", self.com_port, plmn, error);
                    false
                }
            },
            None => false,
        };
        let result = if selected {
            match self.wait_2g_registration(stop, max_wait.or(Some(Duration::from_secs(180)))).await {
                Ok(()) => self.send_ussd_on_2g(code).await,
                Err(error) => Err(error),
            }
        } else {
            self.send_ussd(code).await.map_err(|e| format!("无法选择 2G 网络，在当前网络发送也失败: {}", e))
        };
        if plmn.is_some() {
            let _ = self.send_command("AT+CUSD=2\r\n").await;
            if let Err(error) = self.send_command_outer_timeout("AT+COPS=0\r\n", 180).await {
                warn!("[USSD {}] could not return to automatic operator selection: {}", self.com_port, error);
            }
        }
        result
    }

    /// Sets nwscanmode and reads it back: the module can answer OK yet keep the old mode.
    async fn restore_nwscanmode(&self, mode: u8) -> bool {
        for attempt in 1..=3 {
            if let Err(e) = self.set_nwscanmode(mode).await {
                warn!("[USSD {}] restore nwscanmode {} attempt {}/3 failed: {}", self.com_port, mode, attempt, e);
            } else {
                // Read at once it still gave the old mode (UK 12-27: 3,666 times, right the next attempt).
                tokio::time::sleep(Duration::from_secs(1)).await;
                match self.nwscanmode().await {
                    Ok(current) if current == mode => return true,
                    Ok(current) => warn!("[USSD {}] nwscanmode is still {} after setting {} (attempt {}/3)", self.com_port, current, mode, attempt),
                    Err(e) => warn!("[USSD {}] cannot read nwscanmode after restore (attempt {}/3): {}", self.com_port, attempt, e),
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        error!("[USSD {}] nwscanmode could not be restored to {}; the port stays on 2G/3G", self.com_port, mode);
        false
    }

    /// Service provider name from the SIM (AT+CSPN?), e.g. "giffgaff".
    pub async fn read_spn(&self) -> Option<String> {
        let response = self.send_command_with_ok("AT+CSPN?\r\n").await.ok()?;
        let line = response.lines().find(|line| line.trim_start().starts_with("+CSPN:"))?;
        let start = line.find('"')? + 1;
        let end = start + line[start..].find('"')?;
        let raw = line[start..end].trim();
        let name = if raw.len() >= 4 && raw.len() % 4 == 0 && raw.chars().all(|c| c.is_ascii_hexdigit()) {
            ucs2_hex_to_string(raw)
        } else {
            raw.to_string()
        };
        (!name.trim().is_empty()).then(|| name.trim().to_string())
    }

    /// Query CLCC and extract the caller's phone number from an incoming call.
    /// Returns None if no incoming call with a number is found.
    pub async fn read_clcc_caller_number(&self) -> io::Result<Option<String>> {
        let response = self.query_clcc().await?;
        Ok(parse_clcc_incoming_number(&response))
    }

    /// Whether AT+CLCC lists an incoming or waiting voice call (stat 4/5, mode 0); true when unknown.
    pub async fn has_ringing_call(&self) -> bool {
        let Ok(response) = self.query_clcc().await else { return true };
        response.lines().filter_map(|line| line.trim().strip_prefix("+CLCC:")).any(|line| {
            let fields: Vec<_> = line.split(',').map(str::trim).collect();
            fields.get(1) == Some(&"1") && matches!(fields.get(2), Some(&"4") | Some(&"5")) && fields.get(3) == Some(&"0")
        })
    }

    /// Delete all files from modem UFS to free space before a new recording.
    pub async fn delete_files(&self) -> io::Result<()> {
        self.send_command_with_ok("AT+QFDEL=\"*\"\r\n").await?;
        Ok(())
    }

    /// Start downlink audio recording to UFS (AMR format).
    /// `filename` is stored in modem UFS, e.g. `"a.amr"`.
    pub async fn start_recording(&self, filename: &str) -> io::Result<()> {
        self.send_command_with_ok(&format!("AT+QAUDRD=1,\"{}\",3,1\r\n", filename))
            .await?;
        Ok(())
    }

    /// Stop the active audio recording.
    pub async fn stop_recording(&self) -> io::Result<()> {
        self.send_command_with_ok("AT+QAUDRD=0\r\n").await?;
        Ok(())
    }

    pub(super) async fn voice_call_command(
        &self,
        call_id: &str,
        sim_id: &str,
        command: &str,
        verify_voice: bool,
    ) -> io::Result<()> {
        let current_call = self.inbound_call_id.lock().await;
        let current_sim = self.sim_id.read().await;
        if current_call.as_deref() != Some(call_id)
            || current_sim.as_deref() != Some(sim_id)
            || !self.inbound_call_answered.load(std::sync::atomic::Ordering::SeqCst)
            || *self.esim_mode.read().await
        {
            return Err(io::Error::other("The owned incoming call is no longer active"));
        }
        let guard = self.command_lock.lock().await;
        if verify_voice {
            let response = self.send_command_exclusive("AT+CLCC\r\n", &guard).await?;
            let active_voice = response.lines().filter_map(|line| line.trim().strip_prefix("+CLCC:"))
                .any(|line| {
                    let fields: Vec<_> = line.split(',').map(str::trim).collect();
                    fields.get(1) == Some(&"1") && fields.get(2) == Some(&"0") && fields.get(3) == Some(&"0")
                });
            if !active_voice {
                return Err(io::Error::other("No active incoming voice call for DTMF"));
            }
        }
        if command == "ATH\r\n" {
            self.restore_voice_microphone_locked(call_id, &guard).await;
        }
        if command.starts_with("AT+QAUDRD=1") {
            // A recording left running by a previous call makes the next start fail.
            let _ = self.send_command_exclusive("AT+QAUDRD=0\r\n", &guard).await;
        }
        let response = self.send_command_exclusive(command, &guard).await?;
        if !response.contains("OK\r\n") {
            return Err(io::Error::other(format!(
                "Modem rejected {}: {}",
                Self::format_log(command).trim(),
                Self::format_log(&response).trim()
            )));
        }
        Ok(())
    }

    /// A read-only AT query while the owned call is up (call diagnostics); the reply as received.
    pub(super) async fn voice_call_query(&self, call_id: &str, sim_id: &str, command: &str) -> io::Result<String> {
        if self.inbound_call_id.lock().await.as_deref() != Some(call_id)
            || self.sim_id.read().await.as_deref() != Some(sim_id)
        {
            return Err(io::Error::other("The owned incoming call is no longer active"));
        }
        let guard = self.command_lock.lock().await;
        self.send_command_exclusive(command, &guard).await
    }

    pub(super) async fn quiet_voice_microphone(&self, call_id: &str, sim_id: &str) -> io::Result<()> {
        let current_call = self.inbound_call_id.lock().await;
        let current_sim = self.sim_id.read().await;
        if current_call.as_deref() != Some(call_id)
            || current_sim.as_deref() != Some(sim_id)
            || !self.inbound_call_answered.load(std::sync::atomic::Ordering::SeqCst)
            || *self.esim_mode.read().await
        {
            return Err(io::Error::other("Cannot mute a changed or inactive voice call"));
        }
        let guard = self.command_lock.lock().await;
        let reply = self.send_command_exclusive("AT+CMUT?\r\n", &guard).await?;
        let previous = Self::parse_voice_microphone_state(&reply)?;
        *self.voice_otp_microphone_state.lock().await = Some((call_id.to_string(), previous));
        if !previous {
            let reply = self.send_command_exclusive("AT+CMUT=1\r\n", &guard).await?;
            if !reply.contains("OK\r\n") {
                return Err(io::Error::other("The modem rejected uplink microphone muting"));
            }
        }
        Ok(())
    }

    pub(super) fn parse_voice_microphone_state(reply: &str) -> io::Result<bool> {
        if !reply.contains("OK\r\n") {
            return Err(io::Error::other("Cannot read the previous microphone mute state"));
        }
        match reply.lines().find_map(|line| line.trim().strip_prefix("+CMUT:")).map(str::trim) {
            Some("0") => Ok(false),
            Some("1") => Ok(true),
            _ => Err(io::Error::other("Unknown microphone mute state")),
        }
    }

    async fn restore_voice_microphone_locked(&self, call_id: &str, guard: &tokio::sync::MutexGuard<'_, ()>) {
        let mut saved = self.voice_otp_microphone_state.lock().await;
        if let Some((owner, previous)) = saved.as_ref() {
            if owner != call_id { return; }
            if !previous {
                match self.send_command_exclusive("AT+CMUT=0\r\n", guard).await {
                    Ok(reply) if reply.contains("OK\r\n") => {}
                    // EC25 answers ERROR once the call is gone; mute ends with the call anyway.
                    _ => log::debug!("[{}] microphone restore was not acknowledged for the ended voice call", self.com_port),
                }
            }
            *saved = None;
        }
    }

    pub(super) async fn send_voice_dtmf(&self, call_id: &str, sim_id: &str, digit: char) -> io::Result<()> {
        let command = Self::voice_dtmf_command(digit)?;
        if self.voice_otp_dtmf_sent.compare_exchange(
            false, true, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst,
        ).is_err() {
            return Err(io::Error::other("DTMF has already been attempted for this call"));
        }
        match self.voice_call_command(call_id, sim_id, &command, true).await {
            // UK 12-31: every call to an EE SIM got "+CME ERROR: 257" (network rejected request).
            Err(error) if error.to_string().contains("+CME ERROR") => {
                log::warn!("[{}] call={} {}; sending key {} again unmuted, then in-band", self.com_port, call_id, error, digit);
                self.send_voice_dtmf_fallback(call_id, sim_id, digit).await
                    .map_err(|fallback| io::Error::other(format!("{}; fallback: {}", error, fallback)))
            }
            other => other,
        }
    }

    /// `AT+VTS` once more with the uplink unmuted, then the key as an in-band tone (`AT+QWDTMF`)
    /// that needs no DTMF support from the network. The microphone is muted again afterwards.
    async fn send_voice_dtmf_fallback(&self, call_id: &str, sim_id: &str, digit: char) -> io::Result<()> {
        {
            let current_call = self.inbound_call_id.lock().await;
            let current_sim = self.sim_id.read().await;
            if current_call.as_deref() != Some(call_id) || current_sim.as_deref() != Some(sim_id)
                || !self.inbound_call_answered.load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(io::Error::other("The owned incoming call is no longer active"));
            }
        }
        let guard = self.command_lock.lock().await;
        let muted = self.voice_otp_microphone_state.lock().await.as_ref()
            .is_some_and(|(owner, previous)| owner == call_id && !previous);
        if muted {
            let _ = self.send_command_exclusive("AT+CMUT=0\r\n", &guard).await;
        }
        let retried = self.send_command_exclusive(&Self::voice_dtmf_command(digit)?, &guard).await;
        let result = match retried {
            Ok(reply) if reply.contains("OK\r\n") => {
                log::info!("[{}] call={} key {} sent by AT+VTS with the uplink unmuted", self.com_port, call_id, digit);
                Ok(())
            }
            _ => {
                let reply = self.send_command_exclusive(&format!("AT+QWDTMF=1,0,\"{}\",{},{}\r\n", digit, INBAND_DTMF_MS, INBAND_DTMF_MS), &guard).await;
                match reply {
                    Ok(reply) if reply.contains("OK\r\n") => {
                        tokio::time::sleep(Duration::from_millis(INBAND_DTMF_MS + 200)).await;
                        log::info!("[{}] call={} key {} played in-band (AT+QWDTMF)", self.com_port, call_id, digit);
                        Ok(())
                    }
                    Ok(reply) => Err(io::Error::other(format!("AT+QWDTMF rejected: {}", Self::format_log(&reply).trim()))),
                    Err(error) => Err(error),
                }
            }
        };
        if muted {
            let _ = self.send_command_exclusive("AT+CMUT=1\r\n", &guard).await;
        }
        result
    }

    pub(super) async fn stop_ended_voice_recording(&self, call_id: &str, sim_id: &str) -> io::Result<()> {
        let current_call = self.inbound_call_id.lock().await;
        let current_sim = self.sim_id.read().await;
        if current_call.is_some()
            || current_sim.as_deref() != Some(sim_id)
            || self.voice_otp_call_id.lock().await.as_deref() != Some(call_id)
            || self.outbound_call_id.lock().await.is_some()
            || *self.esim_mode.read().await
        {
            return Err(io::Error::other("Cannot finalize audio for a changed call or SIM"));
        }
        let mut guard = self.command_lock.lock().await;
        // Right after the far end hangs up, AT+CLCC can still list the call for a moment.
        let mut attempt = 0;
        loop {
            let calls = self.send_command_exclusive("AT+CLCC\r\n", &guard).await?;
            if calls.contains("OK\r\n") && !calls.lines().any(|line| line.trim().starts_with("+CLCC:")) {
                break;
            }
            attempt += 1;
            if attempt >= 6 {
                // UK: after NO CARRIER the module kept listing the ended call (or answered without
                // OK) for over 3 s on nearly every IVR call, and the whole recording was lost.
                // No new call is known here (checked above), so stop this call's recording anyway.
                log::warn!("[{}] call={} still listed after it ended: {}; stopping its recording anyway",
                    self.com_port, call_id, Self::format_log(&calls));
                break;
            }
            drop(guard);
            tokio::time::sleep(Duration::from_millis(500)).await;
            guard = self.command_lock.lock().await;
        }
        self.restore_voice_microphone_locked(call_id, &guard).await;
        let response = self.send_command_exclusive("AT+QAUDRD=0\r\n", &guard).await?;
        if !response.contains("OK\r\n") && !response.contains("ERROR") {
            return Err(io::Error::other("Cannot confirm the ended call recording is stopped"));
        }
        Ok(())
    }

    /// The duration is left out: its unit differs between modules (EC20/EC25: 100 ms steps,
    /// EG912U: ms), and without it the module plays its AT+VTD default (EC20F: 300 ms).
    pub(super) fn voice_dtmf_command(digit: char) -> io::Result<String> {
        if !digit.is_ascii_digit() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Only one DTMF digit 0-9 is allowed"));
        }
        Ok(format!("AT+VTS=\"{}\"\r\n", digit))
    }

    /// Inject a synthetic URC line into the URC channel.
    /// Used by the 30s recording timer to guarantee the URC handler processes
    /// call-end cleanup even when the modem doesn't emit NO CARRIER after ATH.
    pub fn inject_urc(&self, line: &str) {
        let _ = self._urc_tx.send(line.to_string());
    }

    /// Download a file from the modem UFS using AT+QFDWL and return its raw bytes.
    ///
    /// Protocol: modem responds `CONNECT\r\n`, then streams binary data, then
    /// `\r\n+QFDWL: <size>,<checksum>\r\nOK\r\n` when done.
    pub async fn download_file(&self, filename: &str) -> io::Result<Vec<u8>> {
        let _command_guard = self.command_lock.lock().await;
        let (raw_tx, raw_rx) = tokio::sync::oneshot::channel::<io::Result<Vec<u8>>>();
        let command = format!("AT+QFDWL=\"{}\"\r\n", filename);

        {
            let mut write_guard = self.write_half.lock().await;
            let write = write_guard.as_mut().ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotConnected, "Serial port not connected")
            })?;
            self.reader_state.lock().await.raw_response_tx = Some(raw_tx);
            debug!("TX [{}]: {}", self.name, Self::format_log(&command));
            if let Err(error) = write_serial(write, command.as_bytes(), &self.name).await {
                self.reader_state.lock().await.raw_response_tx = None;
                return Err(error);
            }
            // write_guard drops here, releasing the write lock
        }

        let raw = match tokio::time::timeout(Duration::from_secs(60), raw_rx).await {
            Ok(Ok(result)) => result?,
            Ok(Err(_)) => {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "Reader channel closed",
                ))
            }
            Err(_) => {
                self.reader_state.lock().await.raw_response_tx = None;
                return Err(io::Error::new(io::ErrorKind::TimedOut, "AT+QFDWL timeout"));
            }
        };

        Self::parse_qfdwl_response(&raw)
    }

    /// Parse the raw bytes returned by `AT+QFDWL`.
    /// Strips the `CONNECT\r\n` header and `\r\n+QFDWL: <size>,<checksum>\r\nOK\r\n` trailer.
    fn parse_qfdwl_response(raw: &[u8]) -> io::Result<Vec<u8>> {
        const CONNECT_MARKER: &[u8] = b"CONNECT\r\n";
        const TRAILER_MARKER: &[u8] = b"\r\n+QFDWL:";

        let connect_end = raw
            .windows(CONNECT_MARKER.len())
            .position(|w| w == CONNECT_MARKER)
            .map(|p| p + CONNECT_MARKER.len())
            .ok_or_else(|| io::Error::other("AT+QFDWL: missing CONNECT response"))?;

        let after_connect = &raw[connect_end..];
        let trailer_pos = after_connect
            .windows(TRAILER_MARKER.len())
            .enumerate()
            .filter(|(_, w)| *w == TRAILER_MARKER)
            .last()
            .map(|(pos, _)| pos)
            .ok_or_else(|| io::Error::other("AT+QFDWL: missing +QFDWL trailer"))?;

        Ok(after_connect[..trailer_pos].to_vec())
    }

    // ─── MMS (AT+QMMSCFG / AT+QMMSEDIT / AT+QMMSEND / AT+QFUPL) ────────────────

    /// Upload a file to modem RAM storage using `AT+QFUPL`, used to attach images
    /// to an MMS draft before `AT+QMMSEND`. Mirrors `send_pdu_atomic`'s two-step
    /// pattern: hold the write lock across the setup command (wait for the
    /// `CONNECT` prompt) and the raw data write (wait for `+QFUPL: <size>,<crc>`/`OK`).
    pub async fn upload_file(&self, filename: &str, data: &[u8]) -> anyhow::Result<()> {
        let setup_cmd = format!("AT+QFUPL=\"{}\",{}\r\n", filename, data.len());

        // Hold command_lock for the whole exchange so a queued command (e.g. the
        // periodic AT+CCID health check) can't steal the CONNECT prompt/final
        // response out of reader_state.response_tx.
        let _command_guard = self.command_lock.lock().await;
        let mut write_guard = self.write_half.lock().await;
        let write = write_guard
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Serial port not connected"))?;

        // Step 1: send AT+QFUPL=... and wait for the CONNECT prompt.
        let (tx1, rx1) = tokio::sync::oneshot::channel::<io::Result<String>>();
        self.reader_state.lock().await.response_tx = Some(tx1);
        debug!("TX [{}]: {}", self.name, Self::format_log(&setup_cmd));
        write_serial(write, setup_cmd.as_bytes(), &self.name).await?;
        let prompt = match tokio::time::timeout(Duration::from_secs(10), rx1).await {
            Ok(Ok(Ok(r))) => r,
            Ok(Ok(Err(e))) => return Err(e.into()),
            Ok(Err(_)) => return Err(anyhow::anyhow!("Reader channel closed")),
            Err(_) => {
                self.reader_state.lock().await.response_tx = None;
                return Err(anyhow::anyhow!("Timeout waiting for QFUPL CONNECT prompt"));
            }
        };
        if !prompt.contains("CONNECT") {
            return Err(anyhow::anyhow!(
                "QFUPL CONNECT prompt not received: {}",
                Self::format_log(&prompt)
            ));
        }

        // Step 2: write the raw file bytes and wait for the +QFUPL/OK confirmation.
        let (tx2, rx2) = tokio::sync::oneshot::channel::<io::Result<String>>();
        self.reader_state.lock().await.response_tx = Some(tx2);
        debug!("TX [{}]: <QFUPL {} bytes>", self.name, data.len());
        write_serial(write, data, &self.name).await?;
        let final_response = match tokio::time::timeout(Duration::from_secs(60), rx2).await {
            Ok(Ok(Ok(r))) => r,
            Ok(Ok(Err(e))) => return Err(e.into()),
            Ok(Err(_)) => return Err(anyhow::anyhow!("Reader channel closed")),
            Err(_) => {
                self.reader_state.lock().await.response_tx = None;
                return Err(anyhow::anyhow!("Timeout waiting for QFUPL completion"));
            }
        };

        if final_response.contains("OK\r\n") && final_response.contains("+QFUPL:") {
            Ok(())
        } else {
            error!(
                "Incomplete QFUPL response: {}",
                Self::format_log(&final_response)
            );
            Err(anyhow::anyhow!("Incomplete QFUPL response"))
        }
    }

    /// Apply an MMS profile (APN/MMSC/proxy) to the modem before sending.
    /// Mirrors the `AT+QICSGP` / `AT+QMMSCFG` sequence used by python-gsmmodem's `APNS` command.
    ///
    /// `character` is deliberately set to `"ASCII"`, not `"UTF8"`. Every independent
    /// reference implementation found (daddyfix/cellular_modem_communicator,
    /// cmmakerclub/TEE_UC20_Shield-lib, Darthux/remote_sensor) uses ASCII and passes
    /// TO/Title strings as plain text; UTF8 mode expects those fields hex-encoded
    /// instead, which caused a real-hardware `+CME ERROR: 756` ("Invalid parameter")
    /// on the subject field (the plain-digit phone number happened to still parse as
    /// valid hex, masking the bug on the TO field).
    pub async fn configure_mms_profile(
        &self,
        apn: &str,
        mmsc: &str,
        proxy_host: &str,
        proxy_port: u16,
    ) -> anyhow::Result<()> {
        // QICSGP changes the profile, but does not replace an already-active
        // bearer. Deactivate/reactivate so QMMSEND actually uses the MMS APN.
        let _ = self.send_command("AT+QIDEACT=1\r\n").await;
        self.send_command_with_ok(&format!("AT+QICSGP=1,1,\"{}\",\"\",\"\",0\r\n", apn))
            .await?;
        self.send_command_with_ok("AT+QIACT=1\r\n").await?;
        self.send_command_with_ok("AT+QMMSCFG=\"contextid\",1\r\n")
            .await?;
        self.send_command_with_ok(&format!("AT+QMMSCFG=\"mmsc\",\"{}\"\r\n", mmsc))
            .await?;
        self.send_command_with_ok(&format!(
            "AT+QMMSCFG=\"proxy\",\"{}\",{}\r\n",
            proxy_host, proxy_port
        ))
        .await?;
        self.send_command_with_ok("AT+QMMSCFG=\"character\",\"ASCII\"\r\n")
            .await?;
        // Request the carrier's MMS delivery response using the verified modem
        // setting: report parameters, delivery/read notification flags, and
        // the carrier-specific response options.
        self.send_command_with_ok("AT+QMMSCFG=\"sendparam\",6,3,1,1,2,4\r\n")
            .await?;
        Ok(())
    }

    /// Register a completion waiter for the next `+QMMSEND:` URC.
    /// Must be called immediately before issuing `AT+QMMSEND`.
    async fn take_mms_waiter(&self) -> tokio::sync::oneshot::Receiver<(i32, i32)> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        *self.pending_mms.lock().await = Some(tx);
        rx
    }

    /// Called by the URC handler when a `+QMMSEND: <err>,<httprsp>` notification arrives.
    pub async fn resolve_mms_completion(&self, err_code: i32, http_code: i32) {
        if let Some(tx) = self.pending_mms.lock().await.take() {
            let _ = tx.send((err_code, http_code));
        }
    }

    fn sanitize_mms_filename(filename: &str) -> String {
        filename
            .replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|', ' '], "_")
    }

    fn build_mms_ram_name(own_number: &str, idx: usize, filename: &str) -> String {
        let cleaned_phone = crate::phone_number::normalize_msisdn(own_number);
        let safe_name = Self::sanitize_mms_filename(filename);
        if cleaned_phone.is_empty() {
            format!("RAM:mms_{}_{}", idx, safe_name)
        } else {
            format!("RAM:{}_{}_{}", cleaned_phone, idx, safe_name)
        }
    }

    fn host_staged_remote_name(phone_number: &str, filename: &str) -> String {
        let cleaned_phone = crate::phone_number::normalize_msisdn(phone_number);
        let safe_name = Self::sanitize_mms_filename(filename);
        let extension = std::path::Path::new(&safe_name)
            .extension()
            .and_then(|value| value.to_str());

        match (cleaned_phone.is_empty(), extension) {
            (false, Some(extension)) => format!("{}.{}", cleaned_phone, extension),
            (false, None) => cleaned_phone,
            (true, _) => safe_name,
        }
    }

    fn build_ftp_apn_command(apn: &str) -> String {
        format!("AT+QICSGP=2,1,\"{}\",\"\",\"\",1\r\n", apn)
    }

    fn select_ftp_apn(ftp_apn: Option<String>) -> String {
        ftp_apn
            .filter(|apn| !apn.trim().is_empty())
            .unwrap_or_else(|| "cmnet".to_string())
    }

    fn is_qiact_context_active(response: &str, context_id: u8) -> bool {
        response.lines().any(|line| {
            let line = line.trim_start();
            let Some(data) = line.strip_prefix("+QIACT:") else {
                return false;
            };
            data.trim_start()
                .split(',')
                .next()
                .and_then(|value| value.trim().parse::<u8>().ok())
                == Some(context_id)
        })
    }

    async fn ftp_upload_to_server(&self, remote_name: &str, data: &[u8]) -> anyhow::Result<()> {
        self.ftp_uploader.upload(remote_name, data).await
    }

    fn upload_attempt_order(mode: &str) -> Vec<&str> {
        match mode {
            "host_staged_attachment_upload" => vec!["host_staged_attachment_upload"],
            _ => vec!["modem_direct_attachment_upload"],
        }
    }

    /// Compose and send an MMS: clears any existing draft, sets recipient/subject,
    /// uploads and attaches each file, then issues `AT+QMMSEND` and awaits the
    /// asynchronous `+QMMSEND: <err>,<httprsp>` completion URC.
    ///
    /// Returns `(quectel_err_code, http_response_code)`. `err_code == 0` means success.
    pub async fn send_mms(
        &self,
        to: &str,
        subject: Option<&str>,
        attachments: &[(String, Vec<u8>)],
        attachment_upload_mode: &str,
        send_timeout_secs: u64,
        mms_profile: Option<(&str, &str, &str, u16)>,
    ) -> anyhow::Result<(i32, i32)> {
        // Clear any stale draft first (ignore errors — there may be nothing to clear).
        let _ = self.send_command_with_ok("AT+QMMSEDIT=0\r\n").await;

        self.send_command_with_ok(&format!("AT+QMMSEDIT=1,1,\"{}\"\r\n", to))
            .await?;
        if let Some(subject) = subject {
            if !subject.is_empty() {
                self.send_command_with_ok(&format!("AT+QMMSEDIT=4,1,\"{}\"\r\n", subject))
                    .await?;
            }
        }

        let own_number = self.get_phone_number().await.ok().flatten().unwrap_or_default();
        let mut ram_names = Vec::with_capacity(attachments.len());
        for (idx, (filename, data)) in attachments.iter().enumerate() {
            let ram_name = Self::build_mms_ram_name(&own_number, idx, filename);
            let _ = self.send_command(&format!("AT+QFDEL=\"{}\"\r\n", ram_name)).await;

            let mut last_err = None;
            for strategy in Self::upload_attempt_order(attachment_upload_mode) {
                match strategy {
                    "host_staged_attachment_upload" => {
                        let remote_name = Self::host_staged_remote_name(&own_number, filename);
                        warn!(
                            "[{}] uploading local attachment {} to FTP host as {} before modem fetch",
                            self.name, filename, remote_name
                        );
                        match self.ftp_upload_to_server(&remote_name, data).await {
                            Ok(()) => {}
                            Err(err) => {
                                warn!(
                                    "[{}] app-side FTP upload failed for {} -> {}: {}",
                                    self.name, filename, remote_name, err
                                );
                                last_err = Some(err);
                                continue;
                            }
                        }
                        match self.ftp_download_to_ram(&remote_name, &ram_name, send_timeout_secs).await {
                            Ok(()) => break,
                            Err(err) => {
                                warn!(
                                    "[{}] host-staged attachment upload failed for {}: {}",
                                    self.name, filename, err
                                );
                                last_err = Some(err);
                            }
                        }
                    }
                    _ => {
                        warn!(
                            "[{}] trying direct serial MMS upload for {}",
                            self.name, filename
                        );
                        match self.upload_file(&ram_name, data).await {
                            Ok(()) => break,
                            Err(err) => {
                                warn!(
                                    "[{}] direct serial MMS upload failed for {}: {}",
                                    self.name, filename, err
                                );
                                last_err = Some(err.into());
                            }
                        }
                    }
                }
            }

            if last_err.is_some() {
                return Err(anyhow::anyhow!(
                    "All MMS attachment upload strategies failed for {} ({}). Last error: {}",
                    filename,
                    attachment_upload_mode,
                    last_err.unwrap()
                ));
            }

            self.send_command_with_ok(&format!("AT+QMMSEDIT=5,1,\"{}\"\r\n", ram_name))
                .await?;
            ram_names.push(ram_name);
        }

        // Host-staged FTP uses a separate PDP/APN. Restore the MMS profile before
        // QMMSEND so the modem submits through the carrier's MMS bearer.
        if attachment_upload_mode == "host_staged_attachment_upload" {
            if let Some((apn, mmsc, proxy_host, proxy_port)) = mms_profile {
                self.configure_mms_profile(apn, mmsc, proxy_host, proxy_port).await?;
            }
        }

        let waiter = self.take_mms_waiter().await;
        let send_result = self
            .send_command_with_ok(&format!("AT+QMMSEND={}\r\n", send_timeout_secs))
            .await;

        let outcome = if let Err(e) = send_result {
            *self.pending_mms.lock().await = None;
            Err(anyhow::anyhow!("AT+QMMSEND rejected: {}", e))
        } else {
            match tokio::time::timeout(Duration::from_secs(send_timeout_secs + 15), waiter).await {
                Ok(Ok((err, http))) => Ok((err, http)),
                Ok(Err(_)) => Err(anyhow::anyhow!("MMS completion channel closed")),
                Err(_) => {
                    *self.pending_mms.lock().await = None;
                    Err(anyhow::anyhow!("Timed out waiting for +QMMSEND completion"))
                }
            }
        };

        // Best-effort cleanup regardless of outcome — free RAM storage and clear the draft.
        for ram_name in &ram_names {
            let _ = self
                .send_command(&format!("AT+QFDEL=\"{}\"\r\n", ram_name))
                .await;
        }
        let _ = self.send_command("AT+QMMSEDIT=0\r\n").await;

        outcome
    }

    /// Parse a `+QMMSEND: <err>,<httprsp>` URC line.
    pub fn parse_qmmsend(line: &str) -> Option<(i32, i32)> {
        let data = line.split(':').nth(1)?;
        let parts: Vec<&str> = data.split(',').collect();
        if parts.len() >= 2 {
            let err = parts[0].trim().parse().ok()?;
            let http = parts[1].trim().parse().ok()?;
            Some((err, http))
        } else {
            None
        }
    }

    /// Parse a `+QFTPOPEN: <err>,<protocol_error>` URC line from the Quectel FTP API.
    pub fn parse_qftpopen(line: &str) -> Option<(i32, i32)> {
        let data = line.split(':').nth(1)?;
        let parts: Vec<&str> = data.split(',').collect();
        if parts.len() >= 2 {
            let err = parts[0].trim().parse().ok()?;
            let proto = parts[1].trim().parse().ok()?;
            Some((err, proto))
        } else {
            None
        }
    }

    /// Parse a `+QFTPGET: <err>,<transferlen>` URC line from the Quectel FTP API.
    pub fn parse_qftpget(line: &str) -> Option<(i32, i64)> {
        let data = line.split(':').nth(1)?;
        let parts: Vec<&str> = data.split(',').collect();
        if parts.len() >= 2 {
            let err = parts[0].trim().parse().ok()?;
            let len = parts[1].trim().parse().ok()?;
            Some((err, len))
        } else {
            None
        }
    }

    /// Register a completion waiter for the next `+QFTPOPEN:` URC.
    async fn take_ftp_open_waiter(&self) -> tokio::sync::oneshot::Receiver<(i32, i32)> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        *self.pending_ftp_open.lock().await = Some(tx);
        rx
    }

    /// Called by the URC handler when a `+QFTPOPEN: <err>,<protocol_error>` notification arrives.
    pub async fn resolve_ftp_open_completion(&self, err_code: i32, protocol_error: i32) {
        if let Some(tx) = self.pending_ftp_open.lock().await.take() {
            let _ = tx.send((err_code, protocol_error));
        }
    }

    /// Register a completion waiter for the next `+QFTPGET:` URC.
    async fn take_ftp_get_waiter(&self) -> tokio::sync::oneshot::Receiver<(i32, i64)> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        *self.pending_ftp_get.lock().await = Some(tx);
        rx
    }

    /// Called by the URC handler when a `+QFTPGET: <err>,<transferlen>` notification arrives.
    pub async fn resolve_ftp_get_completion(&self, err_code: i32, transfer_len: i64) {
        if let Some(tx) = self.pending_ftp_get.lock().await.take() {
            let _ = tx.send((err_code, transfer_len));
        }
    }

    /// Download an attachment from the configured FTP server into modem RAM, avoiding
    /// the fragile serial-byte upload path when the hardware rejects `AT+QFUPL`.
    /// This is intentionally a fallback: healthy modems keep using the direct serial
    /// upload path, while a failing modem can fetch the file over cellular data instead.
    pub async fn ftp_download_to_ram(
        &self,
        remote_name: &str,
        local_ram_name: &str,
        timeout_secs: u64,
    ) -> anyhow::Result<()> {
        const FTP_HOST: &str = "47.237.101.133";
        const FTP_PORT: u16 = 21;
        const FTP_USER: &str = "ftpuser";
        const FTP_PASS: &str = "ftpuser";
        const CONTEXT_ID: u8 = 2;

        let ftp_apn = if let Some(sim_id) = self.sim_id.read().await.clone() {
            crate::db::MmsProfile::get(&sim_id)
                .await
                .ok()
                .flatten()
                .and_then(|profile| profile.ftp_apn)
                .map(|apn| Self::select_ftp_apn(Some(apn)))
                .unwrap_or_else(|| "cmnet".to_string())
        } else {
            "cmnet".to_string()
        };

        // Match the known-good modem flow used on real hardware:
        // 1) ensure a cellular PDP context exists and is active;
        // 2) configure FTP context/account/filetype/transmode/timeout;
        // 3) then open the FTP session and fetch the remote attachment.
        let qiact_before = self.send_command_with_ok("AT+QIACT?\r\n").await;
        let qiact_active = qiact_before
            .as_ref()
            .map(|v| Self::is_qiact_context_active(v, CONTEXT_ID))
            .unwrap_or(false);
        info!(
            "[{}] FTP APN before open: '{}' ; QIACT before: {} ; active={}",
            self.name,
            ftp_apn,
            qiact_before
                .as_ref()
                .map(|v| Self::format_log(v))
                .unwrap_or_else(|e| format!("<error: {}>", e)),
            qiact_active
        );

        // FIZZ uses PDP 1 for MMS and PDP 2 for data with the same APN. Only
        // recycle PDP 2 so the active MMS bearer remains available.
        if qiact_active {
            info!(
                "[{}] deactivating FTP PDP context {} before reconfiguration",
                self.name, CONTEXT_ID
            );
            self.send_command_with_ok(&format!("AT+QIDEACT={}\r\n", CONTEXT_ID))
                .await
                .map_err(|e| anyhow::anyhow!("FTP PDP {} deactivation failed: {}", CONTEXT_ID, e))?;
        }
        info!(
            "[{}] configuring FTP PDP context {} with APN '{}'",
            self.name, CONTEXT_ID, ftp_apn
        );
        self.send_command_with_ok(&Self::build_ftp_apn_command(&ftp_apn))
            .await
            .map_err(|e| anyhow::anyhow!("FTP PDP {} APN configuration failed: {}", CONTEXT_ID, e))?;
        self.send_command_with_ok(&format!("AT+QIACT={}\r\n", CONTEXT_ID))
            .await
            .map_err(|e| anyhow::anyhow!("FTP PDP {} activation failed: {}", CONTEXT_ID, e))?;
        let qiact_after = self.send_command_with_ok("AT+QIACT?\r\n").await;
        info!(
            "[{}] QIACT after FTP PDP {} activation: {}",
            self.name,
            CONTEXT_ID,
            qiact_after
                .as_ref()
                .map(|v| Self::format_log(v))
                .unwrap_or_else(|e| format!("<error: {}>", e))
        );
        if !qiact_after
            .as_ref()
            .map(|response| Self::is_qiact_context_active(response, CONTEXT_ID))
            .unwrap_or(false)
        {
            return Err(anyhow::anyhow!(
                "FTP PDP {} activation was accepted but context is not active",
                CONTEXT_ID
            ));
        }

        info!(
            "[{}] configuring FTP session for PDP context {}",
            self.name, CONTEXT_ID
        );
        self.send_command_with_ok(&format!("AT+QFTPCFG=\"contextid\",{}\r\n", CONTEXT_ID))
            .await
            .map_err(|e| anyhow::anyhow!("FTP context selection failed for PDP {}: {}", CONTEXT_ID, e))?;
        self.send_command_with_ok(&format!(
            "AT+QFTPCFG=\"account\",\"{}\",\"{}\"\r\n",
            FTP_USER, FTP_PASS
        ))
        .await?;
        self.send_command_with_ok("AT+QFTPCFG=\"filetype\",0\r\n").await?;
        self.send_command_with_ok("AT+QFTPCFG=\"transmode\",0\r\n").await?;
        self.send_command_with_ok(&format!("AT+QFTPCFG=\"rsptimeout\",{}\r\n", timeout_secs.max(30)))
            .await?;

        let waiter = self.take_ftp_open_waiter().await;
        info!(
            "[{}] opening FTP session to {}:{} for remote file {} -> RAM {}",
            self.name,
            FTP_HOST,
            FTP_PORT,
            remote_name,
            local_ram_name
        );
        info!(
            "[{}] FTP remote target name: '{}' (local RAM name: '{}')",
            self.name,
            remote_name,
            local_ram_name
        );
        self.send_command_with_ok(&format!(
            "AT+QFTPOPEN=\"{}\",{}\r\n",
            FTP_HOST, FTP_PORT
        ))
        .await?;

        match tokio::time::timeout(Duration::from_secs(timeout_secs.max(15) + 10), waiter).await {
            Ok(Ok((err_code, protocol_error))) => {
                if err_code != 0 || protocol_error != 0 {
                    return Err(anyhow::anyhow!(
                        "AT+QFTPOPEN failed: err={}, protocol_error={}",
                        err_code,
                        protocol_error
                    ));
                }
            }
            Ok(Err(_)) => return Err(anyhow::anyhow!("FTP open completion channel closed")),
            Err(_) => {
                return Err(anyhow::anyhow!(
                    "Timed out waiting for +QFTPOPEN completion"
                ));
            }
        }

        let get_waiter = self.take_ftp_get_waiter().await;
        let cmd = format!(
            "AT+QFTPGET=\"{}\",\"{}\",0\r\n",
            remote_name, local_ram_name
        );
        info!(
            "[{}] executing FTP download: {}",
            self.name,
            Self::format_log(&cmd)
        );
        self.send_command_with_ok(&cmd).await?;

        match tokio::time::timeout(Duration::from_secs(timeout_secs + 20), get_waiter).await {
            Ok(Ok((err_code, transfer_len))) => {
                if err_code != 0 {
                    return Err(anyhow::anyhow!(
                        "AT+QFTPGET failed for {} -> {}: err={}, transfer_len={}",
                        remote_name,
                        local_ram_name,
                        err_code,
                        transfer_len
                    ));
                }
                if transfer_len <= 0 {
                    return Err(anyhow::anyhow!(
                        "AT+QFTPGET returned zero-length transfer for {} -> {}",
                        remote_name,
                        local_ram_name
                    ));
                }
            }
            Ok(Err(_)) => return Err(anyhow::anyhow!("FTP download completion channel closed")),
            Err(_) => {
                return Err(anyhow::anyhow!(
                    "Timed out waiting for +QFTPGET completion"
                ));
            }
        }

        let _ = self.send_command("AT+QFTPCLOSE\r\n").await;
        Ok(())
    }

    // ─── MMS content fetch (AT+QHTTPxxx) ───────────────────────────────────────
    //
    // The EC20/EC25 has no dedicated MMS-retrieve AT command (see `mms_wap.rs`), so
    // fetching the M-Retrieve.conf body from a WAP-push `content_location` URL is done
    // with Quectel's generic HTTP AT command set, mirroring how `AT+QMMSEND` already
    // reaches the MMSC over the same APN/context. The modem performs the HTTP GET
    // itself; the response body is saved to a RAM file and pulled to the host with the
    // existing `download_file()` (`AT+QFDWL`, already used for call recordings).

    /// Register a completion waiter for the next `+QHTTPGET:` URC.
    /// Must be called immediately before issuing `AT+QHTTPGET`.
    async fn take_http_waiter(&self) -> tokio::sync::oneshot::Receiver<(i32, i32, i64)> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        *self.pending_http_get.lock().await = Some(tx);
        rx
    }

    /// Called by the URC handler when a `+QHTTPGET: <err>,<httprsp>,<content_length>`
    /// notification arrives.
    pub async fn resolve_http_get_completion(
        &self,
        err_code: i32,
        http_code: i32,
        content_length: i64,
    ) {
        if let Some(tx) = self.pending_http_get.lock().await.take() {
            let _ = tx.send((err_code, http_code, content_length));
        }
    }

    /// Register a completion waiter for the next `+QHTTPREADFILE:` URC.
    /// Must be called immediately before issuing `AT+QHTTPREADFILE`.
    async fn take_http_readfile_waiter(&self) -> tokio::sync::oneshot::Receiver<i32> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        *self.pending_http_readfile.lock().await = Some(tx);
        rx
    }

    /// Called by the URC handler when a `+QHTTPREADFILE: <err>` notification arrives.
    pub async fn resolve_http_readfile_completion(&self, err_code: i32) {
        if let Some(tx) = self.pending_http_readfile.lock().await.take() {
            let _ = tx.send(err_code);
        }
    }

    /// Parse a `+QHTTPREADFILE: <err>` URC line.
    pub fn parse_qhttpreadfile(line: &str) -> Option<i32> {
        line.split(':').nth(1)?.trim().parse().ok()
    }

    /// Issue `AT+QHTTPREADFILE`, wait for its async `+QHTTPREADFILE: <err>` completion
    /// URC (not just the immediate `OK`, which only confirms the command was accepted),
    /// then pull the file to the host with `download_file()`.
    ///
    /// Skipping the completion wait races the modem's internal file write for larger
    /// downloads: `AT+QFDWL` issued right after `OK` can see a still-empty (0-byte) file
    /// if the actual write hasn't finished yet -- observed on real hardware for MMS
    /// content in the 100KB+ range (small content_location bodies complete fast enough
    /// that the race is rarely hit).
    async fn readfile_then_download(
        &self,
        ram_file: &str,
        timeout_secs: u64,
    ) -> anyhow::Result<Vec<u8>> {
        let waiter = self.take_http_readfile_waiter().await;
        if let Err(e) = self
            .send_command_with_ok(&format!(
                "AT+QHTTPREADFILE=\"{}\",{}\r\n",
                ram_file, timeout_secs
            ))
            .await
        {
            *self.pending_http_readfile.lock().await = None;
            return Err(anyhow::anyhow!("AT+QHTTPREADFILE failed: {}", e));
        }

        match tokio::time::timeout(Duration::from_secs(timeout_secs + 15), waiter).await {
            Ok(Ok(0)) => {}
            Ok(Ok(err_code)) => {
                return Err(anyhow::anyhow!(
                    "AT+QHTTPREADFILE completed with err={}",
                    err_code
                ));
            }
            Ok(Err(_)) => return Err(anyhow::anyhow!("QHTTPREADFILE completion channel closed")),
            Err(_) => {
                *self.pending_http_readfile.lock().await = None;
                return Err(anyhow::anyhow!(
                    "Timed out waiting for +QHTTPREADFILE completion"
                ));
            }
        }

        self.download_file(ram_file)
            .await
            .map_err(anyhow::Error::from)
    }

    /// Parse a `+QHTTPGET: <err>[,<httprsp>,<content_length>]` URC line. On
    /// real EC20 firmware, error completions arrive as a bare `<err>` with no
    /// httprsp/content_length (e.g. `+QHTTPGET: 702` = HTTP(S) timeout, per
    /// Quectel's extended HTTP error table); only successful GETs (`<err>=0`)
    /// include the extra fields.
    pub fn parse_qhttpget(line: &str) -> Option<(i32, i32, i64)> {
        let data = line.split(':').nth(1)?;
        let parts: Vec<&str> = data.split(',').collect();
        let err = parts.first()?.trim().parse().ok()?;
        let http = parts
            .get(1)
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(-1);
        let len = parts
            .get(2)
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(-1);
        Some((err, http, len))
    }

    /// `AT+QHTTPURL=<len>,<timeout>` two-step: wait for the `CONNECT` prompt, then write
    /// the raw URL bytes. Mirrors `upload_file`'s two-step pattern (setup command that
    /// waits for a prompt, then a raw payload write), holding the write lock across both
    /// steps so no other AT command can slip in and corrupt the modem's input state.
    async fn send_http_url(&self, url: &str, timeout_secs: u64) -> anyhow::Result<()> {
        let setup_cmd = format!("AT+QHTTPURL={},{}\r\n", url.len(), timeout_secs);

        // Hold command_lock for the whole exchange so a queued command can't
        // steal the CONNECT prompt/final response out of reader_state.response_tx.
        let _command_guard = self.command_lock.lock().await;
        let mut write_guard = self.write_half.lock().await;
        let write = write_guard
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Serial port not connected"))?;

        let (tx1, rx1) = tokio::sync::oneshot::channel::<io::Result<String>>();
        self.reader_state.lock().await.response_tx = Some(tx1);
        debug!("TX [{}]: {}", self.name, Self::format_log(&setup_cmd));
        write_serial(write, setup_cmd.as_bytes(), &self.name).await?;
        let prompt = match tokio::time::timeout(Duration::from_secs(10), rx1).await {
            Ok(Ok(Ok(r))) => r,
            Ok(Ok(Err(e))) => return Err(e.into()),
            Ok(Err(_)) => return Err(anyhow::anyhow!("Reader channel closed")),
            Err(_) => {
                self.reader_state.lock().await.response_tx = None;
                return Err(anyhow::anyhow!(
                    "Timeout waiting for QHTTPURL CONNECT prompt"
                ));
            }
        };
        if !prompt.contains("CONNECT") {
            return Err(anyhow::anyhow!(
                "QHTTPURL CONNECT prompt not received: {}",
                Self::format_log(&prompt)
            ));
        }

        let (tx2, rx2) = tokio::sync::oneshot::channel::<io::Result<String>>();
        self.reader_state.lock().await.response_tx = Some(tx2);
        debug!("TX [{}]: <QHTTPURL {} bytes>", self.name, url.len());
        write_serial(write, url.as_bytes(), &self.name).await?;
        let final_response =
            match tokio::time::timeout(Duration::from_secs(timeout_secs.max(10)), rx2).await {
                Ok(Ok(Ok(r))) => r,
                Ok(Ok(Err(e))) => return Err(e.into()),
                Ok(Err(_)) => return Err(anyhow::anyhow!("Reader channel closed")),
                Err(_) => {
                    self.reader_state.lock().await.response_tx = None;
                    return Err(anyhow::anyhow!("Timeout waiting for QHTTPURL completion"));
                }
            };

        if final_response.contains("OK\r\n") {
            Ok(())
        } else {
            Err(anyhow::anyhow!(
                "QHTTPURL rejected: {}",
                Self::format_log(&final_response)
            ))
        }
    }

    /// Parse an absolute HTTP URL into host, port, and path components.
    fn parse_http_url(url: &str) -> anyhow::Result<(String, u16, String)> {
        let (scheme, rest) = url
            .split_once("://")
            .ok_or_else(|| anyhow::anyhow!("MMS content URL is missing a scheme: {}", url))?;
        anyhow::ensure!(
            scheme.eq_ignore_ascii_case("http"),
            "unsupported MMS URL scheme: {}",
            scheme
        );

        let (authority, path) = match rest.find('/') {
            Some(pos) => (&rest[..pos], &rest[pos..]),
            None => (rest, "/"),
        };
        anyhow::ensure!(
            !authority.is_empty(),
            "MMS content URL has an empty host: {}",
            url
        );

        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
                (host.to_string(), port.parse::<u16>()?)
            }
            _ => (authority.to_string(), 80),
        };

        Ok((host, port, path.to_string()))
    }

    /// Build a minimal GET request block for Quectel `requestheader` mode.
    ///
    /// This module's `AT+QHTTPCFG` has no `"proxy"` key (confirmed against the
    /// local HTTP(S) application guide: the only settable keys are contextid,
    /// requestheader, responseheader, sslctxid, contenttype, rspout/auto,
    /// closed/ind, windowsize, closewaittime, custom_header), so proxy routing
    /// has to happen the way a real HTTP forward proxy works: the request line
    /// carries the absolute content URL while the TCP connection itself (set via
    /// `AT+QHTTPURL`, see `fetch_mms_content_via_requestheader`) targets the proxy.
    fn build_requestheader_get(url: &str) -> anyhow::Result<String> {
        let (host, port, _path) = Self::parse_http_url(url)?;
        let authority = if port == 80 {
            host.clone()
        } else {
            format!("{}:{}", host, port)
        };

        Ok(format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nX-Online-Host: {}\r\nProxy-Connection: Keep-Alive\r\nConnection: Keep-Alive\r\n\r\n",
            url,
            authority,
            host,
        ))
    }

    /// Try fetching MMS content through Quectel `requestheader` mode.
    ///
    /// Since this firmware has no dedicated HTTP proxy config key, the modem's
    /// TCP connection is pointed at the proxy itself via `AT+QHTTPURL`, while the
    /// custom request block sent after `AT+QHTTPGET` carries the real absolute
    /// content URL as the request line -- mirroring how a standard HTTP forward
    /// proxy request is built.
    async fn fetch_mms_content_via_requestheader(
        &self,
        url: &str,
        proxy_host: &str,
        proxy_port: u16,
        timeout_secs: u64,
    ) -> anyhow::Result<Vec<u8>> {
        const CONTEXT_ID: u8 = 1;

        self.send_command_with_ok("AT+QHTTPCFG=\"requestheader\",1\r\n")
            .await?;
        self.send_command_with_ok(&format!("AT+QHTTPCFG=\"contextid\",{}\r\n", CONTEXT_ID))
            .await?;

        if let Err(e) = self
            .send_command_with_ok(&format!("AT+QIACT={}\r\n", CONTEXT_ID))
            .await
        {
            debug!(
                "AT+QIACT={} did not return OK in requestheader mode (likely already active): {}",
                CONTEXT_ID, e
            );
        }

        // Connect the modem's HTTP socket to the carrier's MMS proxy, not the
        // content host -- the content host is typically unreachable directly
        // over the MMS APN (this is what produced the `+QHTTPGET: 702` timeouts).
        let proxy_url = format!("http://{}:{}/", proxy_host, proxy_port);
        self.send_http_url(&proxy_url, timeout_secs).await?;

        let request_headers = Self::build_requestheader_get(url)?;
        let waiter = self.take_http_waiter().await;

        // In requestheader mode AT+QHTTPGET takes <rsptime>,<data_length>[,<input_time>]
        // -- omitting <data_length> is rejected with +CME ERROR: 730 (Invalid parameter).
        let setup_cmd = format!("AT+QHTTPGET={},{}\r\n", timeout_secs, request_headers.len());
        // Held only across the response_tx round trip below (steps 1+2); released
        // before awaiting the async +QHTTPGET completion URC and issuing the
        // follow-up queued commands, which acquire this same lock themselves.
        let command_guard = self.command_lock.lock().await;
        let mut write_guard = self.write_half.lock().await;
        let write = write_guard
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Serial port not connected"))?;

        let (tx1, rx1) = tokio::sync::oneshot::channel::<io::Result<String>>();
        self.reader_state.lock().await.response_tx = Some(tx1);
        debug!("TX [{}]: {}", self.name, Self::format_log(&setup_cmd));
        write_serial(write, setup_cmd.as_bytes(), &self.name).await?;

        let prompt = match tokio::time::timeout(Duration::from_secs(10), rx1).await {
            Ok(Ok(Ok(r))) => r,
            Ok(Ok(Err(e))) => return Err(e.into()),
            Ok(Err(_)) => return Err(anyhow::anyhow!("Reader channel closed")),
            Err(_) => {
                self.reader_state.lock().await.response_tx = None;
                return Err(anyhow::anyhow!(
                    "Timeout waiting for QHTTPGET requestheader prompt"
                ));
            }
        };
        if !prompt.contains("CONNECT") && !prompt.contains("> ") {
            return Err(anyhow::anyhow!(
                "QHTTPGET requestheader prompt not received: {}",
                Self::format_log(&prompt)
            ));
        }

        let (tx2, rx2) = tokio::sync::oneshot::channel::<io::Result<String>>();
        self.reader_state.lock().await.response_tx = Some(tx2);
        debug!(
            "TX [{}]: <QHTTPGET request headers {} bytes>",
            self.name,
            request_headers.len()
        );
        write_serial(write, request_headers.as_bytes(), &self.name).await?;
        // Release the write lock now -- everything after this point (awaiting the
        // completion URC, then AT+QHTTPREADFILE/AT+QFDEL via send_command_with_ok)
        // needs to acquire this same lock through the command processor task. Holding
        // it here would deadlock that task against ourselves.
        drop(write_guard);

        let final_response =
            match tokio::time::timeout(Duration::from_secs(timeout_secs.max(10)), rx2).await {
                Ok(Ok(Ok(r))) => r,
                Ok(Ok(Err(e))) => return Err(e.into()),
                Ok(Err(_)) => return Err(anyhow::anyhow!("Reader channel closed")),
                Err(_) => {
                    self.reader_state.lock().await.response_tx = None;
                    return Err(anyhow::anyhow!(
                        "Timeout waiting for QHTTPGET requestheader completion"
                    ));
                }
            };

        if !final_response.contains("OK\r\n") {
            return Err(anyhow::anyhow!(
                "QHTTPGET requestheader rejected: {}",
                Self::format_log(&final_response)
            ));
        }
        // response_tx round trip is done; release before the follow-up queued
        // commands below try to acquire the same command_lock.
        drop(command_guard);

        let (err_code, http_code, _content_length) =
            match tokio::time::timeout(Duration::from_secs(timeout_secs + 15), waiter).await {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => return Err(anyhow::anyhow!("HTTP GET completion channel closed")),
                Err(_) => {
                    *self.pending_http_get.lock().await = None;
                    return Err(anyhow::anyhow!(
                        "Timed out waiting for +QHTTPGET completion"
                    ));
                }
            };

        if err_code != 0 {
            return Err(anyhow::anyhow!(
                "AT+QHTTPGET failed: err={} ({})",
                err_code,
                Self::describe_qhttp_error(err_code)
            ));
        }
        if !(200..300).contains(&http_code) {
            return Err(anyhow::anyhow!(
                "MMS content fetch HTTP error: {}",
                http_code
            ));
        }

        let port_tag: String = self
            .com_port
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        let ram_file = format!("RAM:mmsdl_hdr_{}.bin", port_tag);
        let result = self.readfile_then_download(&ram_file, timeout_secs).await;

        let _ = self
            .send_command(&format!("AT+QFDEL=\"{}\"\r\n", ram_file))
            .await;
        result
    }

    /// Fetch an MMS content URL (a WAP-push `content_location`, e.g. the M-Retrieve.conf
    /// body) over the modem's configured MMS APN context and return the raw response body.
    ///
    /// Sequence: bind the HTTP module to context 1 (already configured for MMS by
    /// `configure_mms_profile`) → point it at the carrier's MMS proxy (same one used for
    /// sending, if configured — MMS APNs are typically walled off from the open internet
    /// and only reachable via this proxy) → ensure the context is active → set the URL →
    /// issue GET and await the async completion URC → save the body to a RAM file → pull
    /// it to the host with `download_file()` → clean up the RAM file.
    pub async fn fetch_mms_content(
        &self,
        url: &str,
        proxy_host: Option<&str>,
        proxy_port: Option<u16>,
        timeout_secs: u64,
    ) -> anyhow::Result<Vec<u8>> {
        const CONTEXT_ID: u8 = 1;
        // Include the COM port in the RAM filename so concurrent fetches on different
        // modems in the same process don't collide (PID alone is shared across all
        // modem instances in this process).
        let port_tag: String = self
            .com_port
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        let ram_file = format!("RAM:mmsdl_{}.bin", port_tag);

        // EC20/EC25 needs an explicit HTTP session start before QHTTPURL/QHTTPGET.
        // Best-effort: Quectel firmware returns ERROR (not OK) when the HTTP service
        // is already initialized (e.g. left open by a previous fetch attempt), so a
        // failure here does not necessarily mean the HTTP stack is unusable.
        if let Err(e) = self.send_command_with_ok("AT+QHTTPINIT\r\n").await {
            debug!(
                "AT+QHTTPINIT did not return OK on {} (likely already initialized): {}",
                self.com_port, e
            );
        }

        if let (Some(host), Some(port)) = (proxy_host, proxy_port) {
            match self
                .fetch_mms_content_via_requestheader(url, host, port, timeout_secs)
                .await
            {
                Ok(bytes) => {
                    let _ = self.send_command("AT+QHTTPTERM\r\n").await;
                    return Ok(bytes);
                }
                Err(e) => {
                    warn!(
                        "requestheader-based MMS fetch failed for {} on {}: {} -- falling back to direct QHTTP",
                        url,
                        self.com_port,
                        e
                    );
                }
            }
        } else {
            debug!("No MMS proxy configured for this SIM; fetching content_location directly");
        }

        let fetch_result = async {
            self.send_command_with_ok(&format!("AT+QHTTPCFG=\"contextid\",{}\r\n", CONTEXT_ID))
                .await?;

            // Note: this firmware's AT+QHTTPCFG has no "proxy" key (confirmed against the
            // local HTTP(S) application guide -- only contextid/requestheader/responseheader/
            // sslctxid/contenttype/rspout,auto/closed,ind/windowsize/closewaittime/custom_header
            // are supported), so there is no way to make this direct-fetch fallback route
            // through the MMS proxy. It only succeeds when content_location's host happens
            // to be reachable directly over the MMS APN; the requestheader-based attempt
            // above is what actually goes through the proxy.

            // Activate the PDP context if not already active. Quectel firmware returns an
            // error (rather than OK) when re-activating an already-active context, so this
            // is best-effort: MMS send already exercises this same context/APN successfully,
            // so a failure here most likely just means it's already up.
            if let Err(e) = self
                .send_command_with_ok(&format!("AT+QIACT={}\r\n", CONTEXT_ID))
                .await
            {
                debug!(
                    "AT+QIACT={} did not return OK (likely already active): {}",
                    CONTEXT_ID, e
                );
            }

            self.send_http_url(url, timeout_secs).await?;

            // AT+QHTTPGET only accepts the request; completion arrives asynchronously as a
            // `+QHTTPGET: <err>,<httprsp>,<content_length>` URC (mirrors +QMMSEND).
            let waiter = self.take_http_waiter().await;
            if let Err(e) = self
                .send_command_with_ok(&format!("AT+QHTTPGET={}\r\n", timeout_secs))
                .await
            {
                *self.pending_http_get.lock().await = None;
                return Err(anyhow::anyhow!("AT+QHTTPGET rejected: {}", e));
            }

            let (err_code, http_code, _content_length) =
                match tokio::time::timeout(Duration::from_secs(timeout_secs + 15), waiter).await {
                    Ok(Ok(result)) => result,
                    Ok(Err(_)) => {
                        return Err(anyhow::anyhow!("HTTP GET completion channel closed"))
                    }
                    Err(_) => {
                        *self.pending_http_get.lock().await = None;
                        return Err(anyhow::anyhow!(
                            "Timed out waiting for +QHTTPGET completion"
                        ));
                    }
                };

            if err_code != 0 {
                return Err(anyhow::anyhow!(
                    "AT+QHTTPGET failed: err={} ({})",
                    err_code,
                    Self::describe_qhttp_error(err_code)
                ));
            }
            if !(200..300).contains(&http_code) {
                return Err(anyhow::anyhow!(
                    "MMS content fetch HTTP error: {}",
                    http_code
                ));
            }

            let result = self.readfile_then_download(&ram_file, timeout_secs).await;

            // Best-effort cleanup regardless of outcome — free RAM storage.
            let _ = self
                .send_command(&format!("AT+QFDEL=\"{}\"\r\n", ram_file))
                .await;

            result
        }
        .await;

        let _ = self.send_command("AT+QHTTPTERM\r\n").await;

        fetch_result
    }

    /// Human-readable description for Quectel's extended HTTP(S) `<err>` codes
    /// (701-723 range) returned directly in the `+QHTTPGET:`/`+QHTTPPOST:` URC on
    /// this firmware, for clearer logs. Falls back to a generic label for codes
    /// outside the documented table (e.g. the low 0-19 basic-error range).
    fn describe_qhttp_error(err: i32) -> &'static str {
        match err {
            0 => "success",
            701 => "HTTP(S) unknown error",
            702 => "HTTP(S) timeout",
            703 => "HTTP(S) busy",
            704 => "HTTP(S) UART busy",
            705 => "HTTP(S) no GET/POST/PUT requests",
            706 => "HTTP(S) network busy",
            707 => "HTTP(S) network open failed",
            708 => "HTTP(S) network no configuration",
            709 => "HTTP(S) network deactivated",
            710 => "HTTP(S) network error",
            711 => "HTTP(S) URL error",
            712 => "HTTP(S) empty URL",
            713 => "HTTP(S) IP address error",
            714 => "HTTP(S) DNS error",
            715 => "HTTP(S) socket create error",
            716 => "HTTP(S) socket connect error",
            717 => "HTTP(S) socket read error",
            718 => "HTTP(S) socket write error",
            719 => "HTTP(S) socket closed",
            720 => "HTTP(S) data encode error",
            721 => "HTTP(S) data decode error",
            722 => "HTTP(S) read timeout",
            723 => "HTTP(S) response failed",
            _ => "unknown error",
        }
    }

    /// Extract the caller number from a `+CLIP:` URC line.
    /// e.g. `+CLIP: "18612345678",161,,,,0` → `Some("18612345678")`
    pub fn parse_clip(line: &str) -> Option<String> {
        if !line.starts_with("+CLIP:") {
            return None;
        }
        let rest = &line[6..];
        let start = rest.find('"')? + 1;
        let end = rest[start..].find('"')?;
        let number = &rest[start..start + end];
        if number.is_empty() {
            None
        } else {
            Some(number.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Modem;

    #[test]
    fn urc_lines_inside_a_command_reply_are_forwarded() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        // A new SMS and SMS DONE arriving while a command waits for OK used to be swallowed.
        Modem::forward_embedded_call_urcs("\r\n+CPIN: READY\r\n+CMTI: \"ME\",3\r\n+QIND: SMS DONE\r\n\r\nOK\r\n", &tx, "t");
        assert_eq!(rx.try_recv().ok().as_deref(), Some("+CMTI: \"ME\",3"));
        assert_eq!(rx.try_recv().ok().as_deref(), Some("+QIND: SMS DONE"));
        assert!(rx.try_recv().is_err(), "the command's own +CPIN reply is not a URC");
    }

    #[test]
    fn ims_state_is_the_last_qcfg_value() {
        assert_eq!(Modem::parse_ims_registered("\r\n+QCFG: \"ims\",1,1\r\n\r\nOK\r\n"), Some(true));
        assert_eq!(Modem::parse_ims_registered("\r\n+QCFG: \"ims\",1,0\r\n\r\nOK\r\n"), Some(false));
        assert_eq!(Modem::parse_ims_registered("\r\nOK\r\n"), None);
        assert!(super::calls_need_ims(Some("234200509051010")));
        assert!(!super::calls_need_ims(Some("234159374334740")));
    }

    #[test]
    fn cops_access_technology_reads_last_field() {
        use super::cops_access_technology;
        assert_eq!(cops_access_technology("\r\n+COPS: 0,0,\"vodafone UK\",0\r\n\r\nOK\r\n"), Some(0));
        assert_eq!(cops_access_technology("+COPS: 0,2,\"23415\",7\r\nOK"), Some(7));
        assert_eq!(cops_access_technology("+COPS: 0,0,\"0076006F0064\",3"), Some(3));
        assert_eq!(cops_access_technology("+COPS: 0\r\nOK"), None);
    }

    #[test]
    fn sim_busy_is_transient_not_recoverable() {
        for response in ["+CME ERROR: 14", "Command failed: \\r\\n+CME ERROR: 14\\r\\n", "+cme error 14"] {
            assert!(Modem::is_sim_busy_error(&std::io::Error::other(response)), "{}", response);
        }
        for response in ["+CME ERROR: 13", "+CME ERROR: 140", "+CMS ERROR: 14", "timeout"] {
            assert!(!Modem::is_sim_busy_error(&std::io::Error::other(response)), "{}", response);
        }
    }

    #[test]
    fn a_list_is_retried_when_storage_was_not_selected() {
        assert!(Modem::sms_service_not_ready(&std::io::Error::other(
            "Command failed: \\r\\n+CMS ERROR: 314\\r\\n"
        )));
        assert!(Modem::sms_service_not_ready(&std::io::Error::other(
            "Command failed: \\r\\n+CMS ERROR: 350\\r\\n"
        )));
        assert!(!Modem::sms_service_not_ready(&std::io::Error::other(
            "Command failed: \\r\\n+CMS ERROR: 322\\r\\n"
        )));
    }

    #[test]
    fn iccid_drops_the_modem_padding_nibble() {
        assert_eq!(
            Modem::parse_iccid("+CCID: 8944200205596061923F\r\nOK\r\n").as_deref(),
            Some("8944200205596061923")
        );
        assert_eq!(
            Modem::parse_iccid("+CCID: 8944200205596061923\r\nOK\r\n").as_deref(),
            Some("8944200205596061923")
        );
    }

    #[test]
    fn cusd_reply_decodes_ucs2_and_keeps_commas() {
        let hex = super::string_to_ucs2_pub("Your number is 07848998171, thanks").unwrap();
        assert_eq!(super::parse_cusd(&format!("+CUSD: 0,\"{}\",72", hex)).unwrap(), "Your number is 07848998171, thanks");
        assert_eq!(super::parse_cusd("+CUSD: 0,\"Balance: 5, number 07848998171\",15").unwrap(), "Balance: 5, number 07848998171");
        assert!(super::parse_cusd("+CUSD: 4").is_err());
        assert!(super::parse_cusd("+CUSD: 2").is_err());
    }

    #[test]
    fn access_reports_map_to_cops_technology_and_report_changes() {
        assert_eq!(super::access_technology_code("GSM"), Some(0));
        assert_eq!(super::access_technology_code("EDGE"), Some(3));
        assert_eq!(super::access_technology_code("HSDPA&HSUPA"), Some(2));
        assert_eq!(super::access_technology_code("FDD LTE"), Some(7));
        assert_eq!(super::access_technology_code("UNKNOWN"), None);
        assert_eq!(super::note_access_report("COM_ACT_TEST", "+QIND: \"act\",\"LTE\"").as_deref(), Some("LTE"));
        assert_eq!(super::note_access_report("COM_ACT_TEST", "+QIND: \"act\",\"LTE\""), None);
        assert_eq!(super::note_access_report("COM_ACT_TEST", "+QIND: \"act\",\"GSM\"").as_deref(), Some("GSM"));
    }

    #[test]
    fn recoverable_sim_error_matches_supported_codes_and_formats() {
        for response in ["+CME ERROR: 13", "+CME ERROR:50", "+CME: ERROR 50", "+cme error 13", "Command failed: \\r\\n+CME ERROR: 50\\r\\n"] {
            assert!(Modem::is_recoverable_sim_error(&std::io::Error::other(response)), "{}", response);
        }
    }

    #[test]
    fn sim_recovery_reboot_backs_off_and_is_detectable() {
        use std::time::Duration;
        assert_eq!(Modem::sim_recovery_cooldown(1), Duration::from_secs(120));
        assert_eq!(Modem::sim_recovery_cooldown(2), Duration::from_secs(240));
        assert_eq!(Modem::sim_recovery_cooldown(3), Duration::from_secs(480));
        assert_eq!(Modem::sim_recovery_cooldown(9), Duration::from_secs(600));
        assert!(Modem::sim_recovery_cooldown(1) > Modem::SIM_RECOVERY_REBOOT_QUIET);
        assert!(Modem::is_sim_recovery_reboot("SIM_RECOVERY_REBOOT: COM18 (Command failed: +CME ERROR: 13)"));
        assert!(!Modem::is_sim_recovery_reboot("Command failed: +CME ERROR: 13"));
        assert!(Modem::sim_recovery_reboot_pending("COM_NEVER_REBOOTED").is_none());
    }

    #[test]
    fn sim_busy_streak_spans_handles_and_resets_on_other_answers() {
        use std::time::Duration;
        let port = "COM_BUSY_STREAK_TEST";
        assert!(Modem::sim_busy_streak(port, true) < Duration::from_millis(20));
        std::thread::sleep(Duration::from_millis(20));
        assert!(Modem::sim_busy_streak(port, true) >= Duration::from_millis(20));
        assert_eq!(Modem::sim_busy_streak(port, false), Duration::ZERO);
        assert!(Modem::sim_busy_streak(port, true) < Duration::from_millis(20));
        assert!(Modem::SIM_BUSY_STUCK > Duration::from_secs(12));
    }

    #[test]
    fn recoverable_sim_error_rejects_other_codes() {
        for response in ["+CME ERROR: 10", "+CME ERROR: 130", "+CME ERROR: 500", "+CMS ERROR: 50", "ERROR", "timeout", "+CME ERROR: 14"] {
            assert!(!Modem::is_recoverable_sim_error(&std::io::Error::other(response)), "{}", response);
        }
    }

    #[test]
    fn build_ftp_apn_command_uses_configured_apn() {
        let command = Modem::build_ftp_apn_command("customftp");
        assert_eq!(command, "AT+QICSGP=2,1,\"customftp\",\"\",\"\",1\r\n");
    }

    #[test]
    fn ftp_apn_defaults_to_cmnet_without_profile_value() {
        assert_eq!(Modem::select_ftp_apn(None), "cmnet");
        assert_eq!(Modem::select_ftp_apn(Some("  ".to_string())), "cmnet");
    }

    #[test]
    fn ftp_apn_preserves_explicit_profile_value() {
        assert_eq!(Modem::select_ftp_apn(Some("customftp".to_string())), "customftp");
    }

    #[test]
    fn qiact_context_active_only_matches_requested_context() {
        let response = "+QIACT: 1,1,1,\"10.129.219.75\"\r\n\r\nOK\r\n";
        assert!(!Modem::is_qiact_context_active(response, 2));
        assert!(Modem::is_qiact_context_active(response, 1));
    }

    #[test]
    fn build_mms_ram_name_uses_own_phone_number() {
        assert_eq!(
            Modem::build_mms_ram_name("+86 138 1234 5678", 0, "a.png"),
            "RAM:8613812345678_0_a.png"
        );
    }

    #[test]
    fn host_staged_remote_name_uses_own_sim_number_and_extension() {
        assert_eq!(
            Modem::host_staged_remote_name("18126101015", "image.png"),
            "18126101015.png"
        );
        assert_eq!(
            Modem::host_staged_remote_name("18126101015", "message.txt"),
            "18126101015.txt"
        );
    }

}

/// Decode a UCS2 hex string (e.g. "00410042" → "AB").
/// Parse `+CUSD: <m>[,"<str>"[,<dcs>]]`; the text may contain commas.
/// Network USSD replies arrive within 10 s when they come at all.
const USSD_REPLY_SECS: u64 = 15;
/// Pause after GSM registration so the location update completes before the request.
const USSD_SETTLE_SECS: u64 = 5;
const USSD_ATTEMPTS_ON_2G: u32 = 2;

/// (item id, country id) the platform waits for on this phone; None when the waiting list cannot be read.
pub(super) async fn wait_list_items_for_phone(client: &reqwest::Client, account: &crate::platform::Account, phone: &str) -> Option<Vec<(String, String)>> {
    fn normalize(phone: &str) -> String {
        phone.chars().filter(|c| c.is_ascii_digit()).collect::<String>().trim_start_matches('0').to_string()
    }
    let wanted = normalize(phone);
    let response = match crate::firefox_api::get_wait_phone_list(client, account).await {
        Ok(response) => response,
        Err(e) => {
            log::warn!("[{}] Failed to read wait-list for phone {}: {:#}", account.platform.id(), phone, e);
            return None;
        }
    };
    let rows = response.data.and_then(|data| data.as_array().cloned()).unwrap_or_default();
    Some(rows.iter()
        .filter(|row| row.get("Phone_Num").and_then(|v| v.as_str()).is_some_and(|p| !wanted.is_empty() && normalize(p) == wanted))
        .filter_map(|row| {
            let item_id = match row.get("Item_ID")? {
                serde_json::Value::String(id) => Some(id.trim().to_string()).filter(|id| !id.is_empty())?,
                serde_json::Value::Number(id) => id.to_string(),
                _ => return None,
            };
            let country_id = row.get("Country_ID").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            Some((item_id, country_id))
        })
        .collect())
}

/// Last field of `+COPS: <mode>,<format>,<oper>,<AcT>`; None when not registered.
fn cops_access_technology(response: &str) -> Option<u8> {
    let line = response.lines().find_map(|line| line.trim().strip_prefix("+COPS:"))?;
    if line.split(',').count() < 4 {
        return None;
    }
    line.rsplit(',').next()?.trim().parse().ok()
}

fn signal_note(rssi: Option<i32>) -> String {
    match rssi {
        None | Some(99) => "无信号 CSQ 99".to_string(),
        Some(rssi) if rssi < 10 => format!("信号弱 CSQ {}", rssi),
        Some(rssi) => format!("CSQ {}", rssi),
    }
}

fn parse_cusd(line: &str) -> io::Result<String> {
    let body = line.trim().strip_prefix("+CUSD:").unwrap_or(line).trim();
    let status = body.split(',').next().unwrap_or("").trim();
    let text = match (body.find('"'), body.rfind('"')) {
        (Some(start), Some(end)) if end > start => &body[start + 1..end],
        _ => "",
    };
    if text.is_empty() {
        return Err(io::Error::other(match status {
            "2" => "USSD session terminated by network".to_string(),
            "4" => "USSD operation not supported".to_string(),
            other => format!("Empty USSD reply (status {})", other),
        }));
    }
    let looks_ucs2 = text.len() >= 4 && text.len() % 4 == 0 && text.chars().all(|c| c.is_ascii_hexdigit());
    Ok(if looks_ucs2 { ucs2_hex_to_string(text) } else { text.to_string() })
}

fn ucs2_hex_to_string(hex: &str) -> String {
    (0..hex.len())
        .step_by(4)
        .filter_map(|i| u32::from_str_radix(&hex[i..i + 4], 16).ok())
        .filter_map(char::from_u32)
        .collect()
}

/// Parse the raw AT+CLCC response and return the caller's phone number from an incoming call.
/// Looks for mobile-terminated calls (dir=1) regardless of status.
fn parse_clcc_incoming_number(response: &str) -> Option<String> {
    for line in response.lines() {
        let line = line.trim();
        if !line.starts_with("+CLCC:") {
            continue;
        }
        let parts: Vec<&str> = line[6..].split(',').map(|s| s.trim()).collect();
        if parts.len() >= 7 {
            let dir = parts[1].parse::<i32>().unwrap_or(-1);
            if dir == 1 {
                let number = parts[5].trim_matches('"').to_string();
                if !number.is_empty() {
                    return Some(number);
                }
            }
        }
    }
    None
}
