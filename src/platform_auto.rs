//! Automatic number upload to every enabled platform, and removal of all numbers when the gateway exits.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::db::{AppSetting, FirefoxBatchUpload, SimCard};
use crate::firefox_api;
use crate::modem::manager::ModemManager;
use crate::platform::{Account, Platform};

const SETTING: &str = "worldcode_auto_upload";
const CHECK_INTERVAL: Duration = Duration::from_secs(10);
/// After a failed or rejected upload, wait this many checks (5 min) before trying again.
const BACKOFF_CHECKS: u32 = 30;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct AutoUploadSettings {
    pub enabled: bool,
    /// Country chosen on the page; empty means "from the SIM's IMSI".
    pub country_id: String,
}

impl Default for AutoUploadSettings {
    fn default() -> Self {
        Self { enabled: true, country_id: String::new() }
    }
}

impl AutoUploadSettings {
    pub async fn load() -> Self {
        AppSetting::get(SETTING).await.ok().flatten()
            .and_then(|value| serde_json::from_str(&value).ok())
            .unwrap_or_default()
    }

    pub async fn save(&self) -> anyhow::Result<()> {
        AppSetting::set(SETTING, Some(&serde_json::to_string(self)?)).await
    }
}

fn country_for_imsi(imsi: Option<&str>) -> Option<&'static str> {
    match imsi?.get(..3)? {
        "234" | "235" => Some("eng"),
        "460" | "461" => Some("chn"),
        "454" => Some("hkg"),
        "455" => Some("mac"),
        "262" => Some("deu"),
        "208" => Some("fra"),
        "222" => Some("ita"),
        "214" => Some("esp"),
        "310" | "311" | "312" | "313" | "314" | "315" | "316" => Some("usa"),
        _ => None,
    }
}

fn com_port_number(com_name: &str) -> u32 {
    com_name.trim_start_matches(|c: char| !c.is_ascii_digit()).parse().unwrap_or(u32::MAX)
}

pub struct UploadOutcome {
    pub uploaded_count: usize,
    pub batch_ids: Vec<String>,
    pub responses: Vec<firefox_api::ApiResponse>,
}

/// Uploads the SIMs' numbers under `country_id`; SIMs in batches the platform accepted are
/// marked as uploaded to that platform.
pub async fn upload_sim_numbers(
    mm: &ModemManager,
    client: &reqwest::Client,
    account: &Account,
    country_id: &str,
    cards: Vec<SimCard>,
) -> anyhow::Result<UploadOutcome> {
    let mut phones = Vec::new();
    let mut card_by_number = HashMap::new();
    for card in cards {
        let number: String = card.phone_number.as_deref().unwrap_or("")
            .chars().filter(|c| c.is_ascii_digit() || *c == '+').collect();
        if number.is_empty() {
            continue;
        }
        let com_name = match mm.get_modem(&card.id).await {
            Some(modem) => modem.com_port.clone(),
            None => String::new(),
        };
        phones.push(firefox_api::PhoneUpload { phone: number.clone(), com_name: com_name.clone() });
        card_by_number.insert(number, (card, com_name));
    }
    if phones.is_empty() {
        anyhow::bail!("None of the selected SIM cards have a valid phone number");
    }
    // The platform lists numbers in upload order: send them COM1, COM2, … COM128.
    phones.sort_by_key(|entry| com_port_number(&entry.com_name));
    let platform = account.platform;
    let results = firefox_api::upload_phone_batch(client, account, country_id, &phones).await?;
    let mut accepted = 0;
    for result in &results {
        if result.response.code != "1" {
            log::warn!("[{}] PhoneAddBatch rejected {} number(s): {:?}", platform.id(), result.phone_numbers.len(), result.response.data);
            continue;
        }
        accepted += result.phone_numbers.len();
        if let Err(error) = FirefoxBatchUpload::insert(platform.id(), &result.batch_id, country_id, &result.phone_numbers).await {
            log::warn!("Failed to persist {} batch upload record (batch_id={}): {}", platform.name(), result.batch_id, error);
        }
        tokio::spawn(log_batch_result(client.clone(), account.clone(), result.batch_id.clone()));
        for number in &result.phone_numbers {
            if let Some((mut card, com_name)) = card_by_number.get(number).cloned() {
                if let Err(error) = crate::db::mark_sim_platform(&card.id, platform.id(), country_id, &com_name).await {
                    log::warn!("Failed to mark {} as uploaded to {}: {}", card.id, platform.name(), error);
                }
                card.country_code = Some(country_id.to_string());
                mm.update_sim_cache(card).await;
            }
        }
    }
    Ok(UploadOutcome {
        uploaded_count: accepted,
        batch_ids: results.iter().filter(|r| r.response.code == "1").map(|r| r.batch_id.clone()).collect(),
        responses: results.into_iter().map(|r| r.response).collect(),
    })
}

/// Logs each number's result, e.g. `[eng][COM12][7700900100]`, which shows the port the platform stored.
async fn log_batch_result(client: reqwest::Client, account: Account, batch_id: String) {
    let tag = account.platform.id();
    // The platform answers code 0 while the batch is processed: retry every 5 s, at most 7 times.
    for _ in 0..7 {
        tokio::time::sleep(Duration::from_secs(5)).await;
        match firefox_api::query_batch_status(&client, &account, &batch_id).await {
            Ok(status) if status.code == "1" => {
                log::info!("[{}] PhoneBatchResult BatchID={} response: {}", tag, batch_id,
                    serde_json::to_string(&status).unwrap_or_default());
                for row in status.data.and_then(|d| d.as_array().cloned()).unwrap_or_default() {
                    log::info!("[{}] batch {} number {}: status={} {}", tag, batch_id,
                        row.get("Phone_Num").and_then(|v| v.as_str()).unwrap_or("?"),
                        row.get("Phone_Status").and_then(|v| v.as_str()).unwrap_or("?"),
                        row.get("Phone_Msg").and_then(|v| v.as_str()).unwrap_or(""));
                }
                return;
            }
            Ok(_) => continue,
            Err(error) => {
                log::warn!("[{}] batch {} result query failed: {:#}", tag, batch_id, error);
                return;
            }
        }
    }
    log::warn!("[{}] batch {} still processing after 35 s", tag, batch_id);
}

/// RedLine shows a device as online from its heartbeats; send one every minute with our DeviceID.
pub async fn heartbeat_worker() {
    const INTERVAL: Duration = Duration::from_secs(60);
    let Ok(client) = reqwest::Client::builder().timeout(Duration::from_secs(15)).build() else { return };
    let mut last_state: HashMap<Platform, String> = HashMap::new();
    loop {
        tokio::time::sleep(INTERVAL).await;
        if !crate::service_control::is_running() {
            continue;
        }
        for account in crate::platform::enabled_accounts().await.into_iter().filter(|a| a.platform == Platform::RedLine) {
            let state = match firefox_api::heartbeat(&client, &account).await {
                Ok(response) => format!("code={} data={:?}", response.code, response.data),
                Err(error) => format!("error: {:#}", error),
            };
            if last_state.get(&account.platform) != Some(&state) {
                log::info!("[{}] HeartBeat DeviceID={}: {}", account.platform.id(), account.device_id.as_deref().unwrap_or("0"), state);
                last_state.insert(account.platform, state);
            }
        }
    }
}

/// Every 10 s uploads numbers that are known, on a registered network and not yet on an enabled
/// platform, and removes numbers whose SIM is no longer in any port.
pub async fn auto_upload_worker(mm: Arc<ModemManager>) {
    let client = match reqwest::Client::builder().timeout(Duration::from_secs(30)).build() {
        Ok(client) => client,
        Err(error) => {
            log::error!("[auto upload] cannot build HTTP client: {}", error);
            return;
        }
    };
    let started = std::time::Instant::now();
    let mut skip_checks: HashMap<Platform, u32> = HashMap::new();
    let mut removal = RemovalState::default();
    let mut count_checks: HashMap<Platform, CountCheck> = HashMap::new();
    let mut sweeps: HashMap<Platform, OrphanSweep> = HashMap::new();
    loop {
        tokio::time::sleep(CHECK_INTERVAL).await;
        if !crate::service_control::is_running() {
            continue;
        }
        let settings = AutoUploadSettings::load().await;
        if !settings.enabled {
            removal = RemovalState::default();
            continue;
        }
        let accounts = crate::platform::enabled_accounts().await;
        if started.elapsed() >= UPLOAD_STARTUP_DELAY && !COPIED_DATABASE.load(std::sync::atomic::Ordering::SeqCst) {
            for account in &accounts {
                let sweep = sweeps.entry(account.platform).or_default();
                if sweep.next_at.is_some_and(|at| at > std::time::Instant::now()) {
                    continue;
                }
                sweep.next_at = Some(std::time::Instant::now() + ORPHAN_SWEEP_INTERVAL);
                match delete_orphaned_numbers(&mm, &client, account, &mut sweep.deleted).await {
                    // The rest of the backlog goes on the next check.
                    Ok(true) => sweep.next_at = None,
                    Ok(false) => {}
                    Err(error) => log::warn!("[auto upload {}] cannot delete numbers left by earlier uploads: {:#}", account.platform.id(), error),
                }
            }
        }
        for account in accounts {
            let skip = skip_checks.entry(account.platform).or_insert(0);
            if *skip > 0 {
                *skip -= 1;
            } else if started.elapsed() >= UPLOAD_STARTUP_DELAY {
                if let Err(error) = upload_ready_numbers(&mm, &client, &account, &settings).await {
                    log::warn!("[auto upload {}] upload failed, retrying in 5 minutes: {:#}", account.platform.id(), error);
                    *skip = BACKOFF_CHECKS;
                }
            }
            // Runs after the upload so a moved SIM is uploaded again only after its delete went out.
            if let Err(error) = remove_missing_numbers(&mm, &client, &account, &mut removal).await {
                log::warn!("[auto upload {}] removing numbers of pulled SIMs failed: {:#}", account.platform.id(), error);
            }
            let check = count_checks.entry(account.platform).or_default();
            let now = std::time::Instant::now();
            if started.elapsed() >= UPLOAD_STARTUP_DELAY + COUNT_CHECK_INTERVAL && check.next_at.is_none_or(|at| at <= now) {
                check.next_at = Some(now + COUNT_CHECK_INTERVAL);
                match reupload_lost_numbers(&mm, &client, &account, check).await {
                    Ok(()) => check.failing = false,
                    Err(error) if !check.failing => {
                        log::warn!("[auto upload {}] cannot compare the platform's number count: {:#}", account.platform.id(), error);
                        check.failing = true;
                    }
                    Err(_) => {}
                }
            }
        }
    }
}

/// The first upload waits for the ports to come up, so one batch holds them in COM order.
const UPLOAD_STARTUP_DELAY: Duration = Duration::from_secs(90);

/// How long a port must keep answering `AT+CPIN?` without READY before its number is removed.
const NO_SIM_CONFIRM: Duration = Duration::from_secs(30);
/// Without any word from the port (modem unplugged, still starting), wait this long.
const NO_EVIDENCE_REMOVAL: Duration = Duration::from_secs(600);

#[derive(Default)]
struct RemovalState {
    /// When the uploaded SIM was first seen not active in any port.
    missing_since: HashMap<(Platform, String), std::time::Instant>,
    /// When its upload port was first seen answering without a READY SIM.
    no_sim_since: HashMap<(Platform, String), std::time::Instant>,
}

/// Deletes from the platform the numbers of uploaded SIMs that left their port: the port answers
/// `AT+CPIN?` without READY, holds another SIM (ICCID), or never comes back. SIMs moved to
/// another port are deleted too; the next check uploads them again with the new port.
async fn remove_missing_numbers(
    mm: &ModemManager,
    client: &reqwest::Client,
    account: &Account,
    state: &mut RemovalState,
) -> anyhow::Result<()> {
    let platform = account.platform;
    let active: HashSet<String> = mm.get_sim_ids().await.into_iter().collect();
    let uploads = crate::db::platform_uploads(platform.id()).await?;
    let now = std::time::Instant::now();
    let still_missing = |(p, sim_id): &(Platform, String)| *p != platform
        || (!active.contains(sim_id) && uploads.iter().any(|(uploaded, _, _)| uploaded == sim_id));
    state.missing_since.retain(|key, _| still_missing(key));
    state.no_sim_since.retain(|key, _| still_missing(key));
    let cards = SimCard::query_by_ids(&uploads.iter().map(|(sim_id, _, _)| sim_id.clone()).collect::<Vec<_>>()).await?;
    // RedLine replaces the number on a Phone_ComName when another number is uploaded with it.
    let uploaded_ports: HashMap<String, String> = uploads.iter()
        .filter_map(|(sim_id, _, port)| port.clone().map(|port| (sim_id.clone(), port)))
        .collect();
    let mut gone: Vec<(String, String, String)> = Vec::new();
    let mut replaced: HashSet<String> = HashSet::new();
    let mut reasons: Vec<String> = Vec::new();
    for (sim_id, country_id, uploaded_port) in uploads {
        let key = (platform, sim_id.clone());
        if active.contains(&sim_id) {
            let modem = mm.get_modem(&sim_id).await;
            let port = modem.as_ref().map(|modem| modem.com_port.clone()).unwrap_or_default();
            let lost = crate::modem::core::ims_lost_for(&sim_id).filter(|lost| *lost >= crate::modem::core::IMS_LOST_REMOVE);
            // A port in a call (or USSD) is reachable now; its code still needs the order.
            let mut busy = match (&modem, lost) {
                (Some(modem), Some(_)) => !modem.is_idle().await,
                _ => false,
            };
            // SMS still arrive without IMS: removal released running orders and dropped their codes
            // (UK 12-15 06:20 COM35 and COM74, Ticketmaster codes a minute later).
            if lost.is_some() && !busy {
                if let Some(phone) = cards.iter().find(|card| card.id == sim_id).and_then(|card| card.phone_number.as_deref()) {
                    busy = !crate::db::FirefoxPlatformItem::waiting_items_for_phone(phone).await.unwrap_or_default().is_empty();
                }
            }
            if let Some(lost) = lost.filter(|_| !busy) {
                reasons.push(format!("{} on {} has had no IMS for {} s", sim_id, port, lost.as_secs()));
            } else {
                match uploaded_port {
                    _ if port.is_empty() => continue,
                    None => {
                        crate::db::set_sim_platform_port(&sim_id, platform.id(), &port).await?;
                        continue;
                    }
                    Some(uploaded_port) if uploaded_port == port => continue,
                    Some(uploaded_port) => reasons.push(format!("{} moved {}->{}", sim_id, uploaded_port, port)),
                }
            }
        } else {
            let missing_for = now.duration_since(*state.missing_since.entry(key.clone()).or_insert(now));
            let port_sim = match uploaded_port.as_deref() {
                Some(port) => match mm.get_modem_by_com_port(port).await {
                    Some(modem) => modem.sim_id.read().await.clone(),
                    None => None,
                },
                None => None,
            };
            let port = uploaded_port.as_deref().unwrap_or("?");
            if let Some(new_sim) = port_sim.filter(|new_sim| *new_sim != sim_id) {
                if platform == Platform::RedLine && uploaded_ports.get(&new_sim).map(String::as_str) == Some(port) {
                    replaced.insert(sim_id.clone());
                    reasons.push(format!("{} replaced by {} on {}", sim_id, new_sim, port));
                } else {
                    reasons.push(format!("{} swapped for {} on {}", sim_id, new_sim, port));
                }
            } else if uploaded_port.is_some() && mm.port_has_no_sim(port).await {
                let since = *state.no_sim_since.entry(key.clone()).or_insert(now);
                if now.duration_since(since) < NO_SIM_CONFIRM {
                    continue;
                }
                reasons.push(format!("{} pulled from {} (CPIN not READY)", sim_id, port));
            } else {
                state.no_sim_since.remove(&key);
                if missing_for < NO_EVIDENCE_REMOVAL {
                    continue;
                }
                reasons.push(format!("{} gone from {} for {} s", sim_id, port, missing_for.as_secs()));
            }
        }
        let phone: String = cards.iter().find(|card| card.id == sim_id)
            .and_then(|card| card.phone_number.as_deref())
            .unwrap_or("").chars().filter(|c| c.is_ascii_digit() || *c == '+').collect();
        gone.push((sim_id, country_id, phone));
    }
    if gone.is_empty() {
        return Ok(());
    }
    let entries: Vec<(&str, &str)> = gone.iter()
        .filter(|(sim_id, _, phone)| !phone.is_empty() && !replaced.contains(sim_id))
        .map(|(_, country_id, phone)| (country_id.as_str(), phone.as_str()))
        .collect();
    if !entries.is_empty() {
        let results = firefox_api::delete_phone_batch(client, account, &entries).await?;
        if let Some(rejected) = results.iter().find(|r| r.code != "1") {
            anyhow::bail!("the platform refused to delete: {}", rejected.data.as_deref().unwrap_or("?"));
        }
        // The delete is processed as a batch too: log each number's result.
        for batch_id in results.iter().filter_map(|r| r.data.clone()).filter(|id| !id.is_empty()) {
            tokio::spawn(log_batch_result(client.clone(), account.clone(), batch_id));
        }
    }
    let sim_ids: Vec<String> = gone.iter().map(|(sim_id, _, _)| sim_id.clone()).collect();
    crate::db::clear_sim_platform(platform.id(), Some(&sim_ids), None).await?;
    for sim_id in &sim_ids {
        state.missing_since.remove(&(platform, sim_id.clone()));
        state.no_sim_since.remove(&(platform, sim_id.clone()));
    }
    log::info!("[auto upload {}] removed {} number(s) {:?}: {:?}", platform.id(), entries.len(),
        entries.iter().map(|(_, phone)| *phone).collect::<Vec<_>>(), reasons);
    Ok(())
}

async fn upload_ready_numbers(
    mm: &ModemManager,
    client: &reqwest::Client,
    account: &Account,
    settings: &AutoUploadSettings,
) -> anyhow::Result<()> {
    let cards = SimCard::query_by_ids(&mm.get_sim_ids().await).await?;
    let uploaded: HashSet<String> = crate::db::all_sim_platforms().await?
        .into_iter()
        .filter(|(_, platform)| platform == account.platform.id())
        .map(|(sim_id, _)| sim_id)
        .collect();
    let mut candidates: Vec<(String, SimCard)> = Vec::new();
    for sim_id in mm.get_sim_ids().await {
        if uploaded.contains(&sim_id) {
            continue;
        }
        let Some(card) = cards.iter().find(|card| card.id == sim_id) else { continue };
        if !card.phone_number.as_deref()
            .is_some_and(|phone| !phone.trim().is_empty() && !crate::phone_number::is_placeholder_msisdn(phone))
        {
            continue;
        }
        if crate::modem::core::calls_need_ims(card.imsi.as_deref()) && !crate::modem::core::ims_ready_for_platform(&sim_id) {
            continue;
        }
        let country = if settings.country_id.trim().is_empty() {
            match country_for_imsi(card.imsi.as_deref()) {
                Some(country) => country.to_string(),
                None => continue,
            }
        } else {
            settings.country_id.trim().to_string()
        };
        candidates.push((country, card.clone()));
    }
    // All at once with a short limit: one sequential check per SIM let a few wedged ports
    // hold back the whole upload for minutes (local test: 100 s per platform).
    let checks = candidates.iter().map(|(_, card)| async move {
        matches!(
            tokio::time::timeout(Duration::from_secs(5), mm.check_network_registration(&card.id)).await,
            Ok(Ok(Some(status))) if matches!(status.status_code().trim(), "1" | "5")
        )
    });
    let registered = futures::future::join_all(checks).await;
    let mut by_country: HashMap<String, Vec<SimCard>> = HashMap::new();
    for ((country, card), registered) in candidates.into_iter().zip(registered) {
        if registered {
            by_country.entry(country).or_default().push(card);
        }
    }
    for (country, cards) in by_country {
        let outcome = upload_sim_numbers(mm, client, account, &country, cards).await?;
        log::info!("[auto upload {}] uploaded {} number(s) for {}: batches {:?}", account.platform.id(), outcome.uploaded_count, country, outcome.batch_ids);
        if let Some(rejected) = outcome.responses.iter().find(|response| response.code != "1") {
            anyhow::bail!("the platform rejected the upload: {}", rejected.data.as_deref().unwrap_or("?"));
        }
    }
    Ok(())
}

static RUNTIME: OnceLock<tokio::runtime::Handle> = OnceLock::new();

pub fn remember_runtime() {
    let _ = RUNTIME.set(tokio::runtime::Handle::current());
}

/// For exit paths outside the async runtime, such as the tray menu.
#[cfg(target_os = "windows")]
pub fn remove_numbers_on_exit_blocking() {
    if let Some(runtime) = RUNTIME.get() {
        runtime.block_on(remove_numbers_on_exit());
    }
}

/// With auto upload on, numbers must not stay on any platform while the gateway is down.
pub async fn remove_numbers_on_exit() {
    if !AutoUploadSettings::load().await.enabled {
        return;
    }
    let Ok(client) = reqwest::Client::builder().timeout(Duration::from_secs(10)).build() else { return };
    let accounts = crate::platform::enabled_accounts().await;
    futures::future::join_all(accounts.iter().map(|account| remove_own_numbers(&client, account))).await;
}

/// Deletes only the numbers uploaded from here: PhoneDeleteAll also deletes every other device's
/// numbers on the account (UK 12-17 16:07: both platforms lost all numbers of the running gateway).
async fn remove_own_numbers(client: &reqwest::Client, account: &Account) {
    let tag = account.platform.id();
    match tokio::time::timeout(Duration::from_secs(15), delete_own_numbers(client, account)).await {
        Ok(Ok(0)) => {}
        Ok(Ok(count)) => log::info!("[auto upload {}] removed {} number(s) from the platform on exit", tag, count),
        Ok(Err(error)) => log::warn!("[auto upload {}] removing numbers on exit failed: {:#}", tag, error),
        Err(_) => log::warn!("[auto upload {}] removing numbers on exit timed out", tag),
    }
}

/// Deletes every number marked as uploaded to this platform with a per-number delete the platform
/// confirms, then forgets the marks; returns how many were deleted.
pub async fn delete_own_numbers(client: &reqwest::Client, account: &Account) -> anyhow::Result<usize> {
    let tag = account.platform.id();
    let uploads = crate::db::platform_uploads(tag).await?;
    let cards = SimCard::query_by_ids(&uploads.iter().map(|(sim_id, _, _)| sim_id.clone()).collect::<Vec<_>>()).await?;
    let numbers: Vec<(String, String)> = uploads.into_iter().filter_map(|(sim_id, country_id, _)| {
        let phone: String = cards.iter().find(|card| card.id == sim_id)?.phone_number.as_deref()?
            .chars().filter(|c| c.is_ascii_digit() || *c == '+').collect();
        (!phone.is_empty()).then_some((country_id, phone))
    }).collect();
    if !numbers.is_empty() {
        let entries: Vec<(&str, &str)> = numbers.iter().map(|(country_id, phone)| (country_id.as_str(), phone.as_str())).collect();
        let results = firefox_api::delete_phone_batch(client, account, &entries).await?;
        if let Some(rejected) = results.iter().find(|result| result.code != "1") {
            anyhow::bail!("the platform refused to delete: {}", rejected.data.as_deref().unwrap_or("?"));
        }
    }
    crate::db::clear_sim_platform(tag, None, None).await?;
    Ok(numbers.len())
}

const MACHINE_SETTING: &str = "platform_upload_machine";
/// Set when the database came from another PC: its upload history is that PC's.
static COPIED_DATABASE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn resolve_machine_name_with_fallback(
    computername: Option<String>,
    hostname_env: Option<String>,
    etc_hostname: Option<String>,
) -> Option<String> {
    [computername, hostname_env, etc_hostname]
        .into_iter()
        .flatten()
        .map(|s| s.trim().to_string())
        .find(|s| !s.is_empty())
}

fn current_machine_name() -> Option<String> {
    let etc_hostname = std::fs::read_to_string("/etc/hostname").ok();
    resolve_machine_name_with_fallback(
        std::env::var("COMPUTERNAME").ok(),
        std::env::var("HOSTNAME").ok(),
        etc_hostname,
    )
}

/// A database copied to another PC still lists the numbers the original PC uploaded; that copy
/// must neither delete them on exit nor as "gone" SIMs, so it forgets them without calling a platform.
pub async fn claim_uploads_for_this_machine() {
    let Some(machine) = current_machine_name() else { return };
    let owner = AppSetting::get(MACHINE_SETTING).await.ok().flatten();
    if let Some(owner) = owner.as_deref().filter(|owner| *owner != machine) {
        log::warn!("[auto upload] this database comes from {}; its platform numbers stay on the platforms and are forgotten here", owner);
        COPIED_DATABASE.store(true, std::sync::atomic::Ordering::SeqCst);
        for platform in Platform::ALL {
            if let Err(error) = crate::db::clear_sim_platform(platform.id(), None, None).await {
                log::warn!("[auto upload {}] cannot clear the upload marks: {}", platform.id(), error);
            }
        }
    }
    if owner.as_deref() != Some(machine.as_str()) {
        if let Err(error) = AppSetting::set(MACHINE_SETTING, Some(&machine)).await {
            log::warn!("[auto upload] cannot save the machine name: {}", error);
        }
    }
}

/// How often the platform's number count is compared with the numbers uploaded from here.
const COUNT_CHECK_INTERVAL: Duration = Duration::from_secs(120);
/// After uploading a lost set again, the next re-upload of that country waits this long.
const REUPLOAD_COOLDOWN: Duration = Duration::from_secs(1800);

#[derive(Default)]
struct CountCheck {
    next_at: Option<std::time::Instant>,
    low_streak: HashMap<String, u32>,
    reuploaded_at: HashMap<String, std::time::Instant>,
    /// Countries the platform has reported a non-zero count for: WorldCode always answers 0.
    counted: HashSet<String>,
    failing: bool,
}

/// The platform can drop our numbers without telling us (UK 12-17 16:07: every UploadSms came back
/// 手机号不存在或已释放 while the page still showed them uploaded). When it lists fewer than half of
/// a country's uploaded numbers on two checks in a row, they are uploaded again. The upload marks
/// stay: clearing them lost the numbers of SIMs swapped out later (UK 12-18: up to 3 numbers per
/// port left on WorldCode).
async fn reupload_lost_numbers(mm: &ModemManager, client: &reqwest::Client, account: &Account, check: &mut CountCheck) -> anyhow::Result<()> {
    let platform = account.platform;
    let uploads = crate::db::platform_uploads(platform.id()).await?;
    let mut ours: HashMap<String, u64> = HashMap::new();
    for (_, country_id, _) in &uploads {
        *ours.entry(country_id.clone()).or_insert(0) += 1;
    }
    check.low_streak.retain(|country, _| ours.contains_key(country));
    if ours.is_empty() {
        return Ok(());
    }
    let listed = firefox_api::get_count_country(client, account).await?;
    for (country, uploaded) in ours {
        let count = listed.get(&country.to_ascii_lowercase()).copied().unwrap_or(0);
        if count > 0 {
            check.counted.insert(country.clone());
        }
        // A few numbers the platform refused stay marked; only a wholesale loss counts.
        if count * 2 >= uploaded || !check.counted.contains(&country) {
            check.low_streak.remove(&country);
            continue;
        }
        let streak = check.low_streak.entry(country.clone()).or_insert(0);
        *streak += 1;
        if *streak < 2 || check.reuploaded_at.get(&country).is_some_and(|at| at.elapsed() < REUPLOAD_COOLDOWN) {
            log::info!("[auto upload {}] the platform lists {} {} number(s), {} uploaded from here", platform.id(), count, country, uploaded);
            continue;
        }
        let active: HashSet<String> = mm.get_sim_ids().await.into_iter().collect();
        let cards: Vec<SimCard> = SimCard::query_by_ids(&active.iter().cloned().collect::<Vec<_>>()).await?.into_iter()
            .filter(|card| active.contains(&card.id)
                && uploads.iter().any(|(sim_id, country_id, _)| *sim_id == card.id && *country_id == country))
            .collect();
        log::warn!("[auto upload {}] the platform lists only {} {} number(s) but {} were uploaded from here; uploading {} again",
            platform.id(), count, country, uploaded, cards.len());
        check.low_streak.remove(&country);
        check.reuploaded_at.insert(country.clone(), std::time::Instant::now());
        if !cards.is_empty() {
            upload_sim_numbers(mm, client, account, &country, cards).await?;
        }
    }
    Ok(())
}

const ORPHAN_SWEEP_INTERVAL: Duration = Duration::from_secs(600);
/// Numbers deleted per check, so a large backlog does not hold up uploads and removals.
const ORPHAN_SWEEP_STEP: usize = 1000;

#[derive(Default)]
struct OrphanSweep {
    next_at: Option<std::time::Instant>,
    /// Numbers already deleted this run, so each sweep only sends new ones.
    deleted: HashSet<String>,
}

/// Deletes numbers uploaded from here that no present SIM holds and nothing marks as uploaded:
/// anything that lost a number's mark without a confirmed delete left it on the platform
/// (UK 12-20 12:20: PhoneDeleteAll was only queued by WorldCode; two numbers per port remained).
/// The whole upload history is checked: a 48 h window missed 25,000 of the 31,000 numbers ever
/// uploaded, so numbers stranded on earlier days kept showing up under their old COM names (UK 12-20).
/// Returns true when more orphans are left for the next check.
async fn delete_orphaned_numbers(mm: &ModemManager, client: &reqwest::Client, account: &Account, deleted: &mut HashSet<String>) -> anyhow::Result<bool> {
    let platform = account.platform;
    let active: HashSet<String> = mm.get_sim_ids().await.into_iter().collect();
    let marked: HashSet<String> = crate::db::platform_uploads(platform.id()).await?.into_iter().map(|(sim_id, _, _)| sim_id).collect();
    let keep: HashSet<String> = SimCard::query_by_ids(&active.union(&marked).cloned().collect::<Vec<_>>()).await?.into_iter()
        .filter(|card| active.contains(&card.id) || marked.contains(&card.id))
        .filter_map(|card| card.phone_number)
        .map(|phone| phone.chars().filter(|c| c.is_ascii_digit() || *c == '+').collect())
        .collect();
    deleted.retain(|phone| !keep.contains(phone));
    let mut orphans: Vec<(String, String)> = FirefoxBatchUpload::uploaded_numbers(platform.id()).await?
        .into_iter()
        .filter(|(_, phone)| !keep.contains(phone) && !deleted.contains(phone))
        .collect();
    if orphans.is_empty() {
        return Ok(false);
    }
    let left = orphans.len().saturating_sub(ORPHAN_SWEEP_STEP);
    orphans.truncate(ORPHAN_SWEEP_STEP);
    let entries: Vec<(&str, &str)> = orphans.iter().map(|(country_id, phone)| (country_id.as_str(), phone.as_str())).collect();
    let results = firefox_api::delete_phone_batch(client, account, &entries).await?;
    if let Some(rejected) = results.iter().find(|result| result.code != "1") {
        anyhow::bail!("the platform refused to delete: {}", rejected.data.as_deref().unwrap_or("?"));
    }
    // One confirmation per step shows whether the platform really deletes them.
    if let Some(batch_id) = results.iter().filter_map(|result| result.data.clone()).find(|id| !id.is_empty()) {
        tokio::spawn(log_batch_result(client.clone(), account.clone(), batch_id));
    }
    let count = entries.len();
    deleted.extend(orphans.into_iter().map(|(_, phone)| phone));
    log::info!("[auto upload {}] deleted {} number(s) left on the platform by earlier uploads, {} more to go", platform.id(), count, left);
    Ok(left > 0)
}

#[cfg(test)]
mod machine_name_tests {
    use super::resolve_machine_name_with_fallback;

    #[test]
    fn prefers_env_then_falls_back_to_etc_hostname() {
        assert_eq!(
            resolve_machine_name_with_fallback(
                Some("WIN-BOX".into()),
                Some("linux-host".into()),
                Some("HT10010014\n".into()),
            ),
            Some("WIN-BOX".into())
        );
        assert_eq!(
            resolve_machine_name_with_fallback(
                Some("   ".into()),
                None,
                Some("HT10010014\n".into()),
            ),
            Some("HT10010014".into())
        );
        assert_eq!(resolve_machine_name_with_fallback(None, None, None), None);
    }
}
