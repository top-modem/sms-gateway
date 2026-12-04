//! Automatic number upload to every enabled platform, and removal of all numbers when the gateway exits.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::db::{AppSetting, FirefoxBatchUpload, SimCard};
use crate::firefox_api;
use crate::modem::manager::ModemManager;
use crate::platform::{Account, Platform};

const SETTING: &str = "worldcode_auto_upload";
const CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// After a failed or rejected upload, wait this many checks (5 min) before trying again.
const BACKOFF_CHECKS: u32 = 10;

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

/// Every 30 s uploads numbers that are known, on a registered network and not yet on an enabled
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
    let mut missing_since: HashMap<(Platform, String), std::time::Instant> = HashMap::new();
    loop {
        tokio::time::sleep(CHECK_INTERVAL).await;
        if !crate::service_control::is_running() {
            continue;
        }
        let settings = AutoUploadSettings::load().await;
        if !settings.enabled {
            missing_since.clear();
            continue;
        }
        for account in crate::platform::enabled_accounts().await {
            let skip = skip_checks.entry(account.platform).or_insert(0);
            if *skip > 0 {
                *skip -= 1;
            } else if started.elapsed() >= UPLOAD_STARTUP_DELAY {
                if let Err(error) = upload_ready_numbers(&mm, &client, &account, &settings).await {
                    log::warn!("[auto upload {}] upload failed, retrying in 5 minutes: {:#}", account.platform.id(), error);
                    *skip = BACKOFF_CHECKS;
                }
            }
            // Right after start most ports are still initialising; their SIMs only look missing.
            // Runs after the upload so a moved SIM is uploaded again only after its delete went out.
            if started.elapsed() >= REMOVAL_STARTUP_DELAY {
                if let Err(error) = remove_missing_numbers(&mm, &client, &account, &mut missing_since).await {
                    log::warn!("[auto upload {}] removing numbers of pulled SIMs failed: {:#}", account.platform.id(), error);
                }
            }
        }
    }
}

/// The first upload waits for the ports to come up, so one batch holds them in COM order.
const UPLOAD_STARTUP_DELAY: Duration = Duration::from_secs(90);

/// A SIM must be gone this long before its number is removed. A SIM only leaves the active list
/// after the port reports it missing three times, so this only bridges short port restarts.
const REMOVAL_GRACE: Duration = Duration::from_secs(60);
const REMOVAL_STARTUP_DELAY: Duration = Duration::from_secs(600);

/// Deletes from the platform the numbers of uploaded SIMs that are no longer active in any port,
/// and of SIMs moved to another port (the next check uploads those again with the new port).
async fn remove_missing_numbers(
    mm: &ModemManager,
    client: &reqwest::Client,
    account: &Account,
    missing_since: &mut HashMap<(Platform, String), std::time::Instant>,
) -> anyhow::Result<()> {
    let platform = account.platform;
    let active: HashSet<String> = mm.get_sim_ids().await.into_iter().collect();
    let uploads = crate::db::platform_uploads(platform.id()).await?;
    let now = std::time::Instant::now();
    missing_since.retain(|(p, sim_id), _| *p != platform
        || (!active.contains(sim_id) && uploads.iter().any(|(uploaded, _, _)| uploaded == sim_id)));
    let cards = SimCard::query_all().await?;
    let mut gone: Vec<(String, String, String)> = Vec::new();
    let mut moved: Vec<String> = Vec::new();
    for (sim_id, country_id, uploaded_port) in uploads {
        if active.contains(&sim_id) {
            let port = mm.get_modem(&sim_id).await.map(|modem| modem.com_port.clone()).unwrap_or_default();
            match uploaded_port {
                _ if port.is_empty() => continue,
                None => {
                    crate::db::set_sim_platform_port(&sim_id, platform.id(), &port).await?;
                    continue;
                }
                Some(uploaded_port) if uploaded_port == port => continue,
                Some(uploaded_port) => moved.push(format!("{} {}->{}", sim_id, uploaded_port, port)),
            }
        } else {
            let since = *missing_since.entry((platform, sim_id.clone())).or_insert(now);
            if now.duration_since(since) < REMOVAL_GRACE {
                continue;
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
        .filter(|(_, _, phone)| !phone.is_empty())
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
        missing_since.remove(&(platform, sim_id.clone()));
    }
    log::info!("[auto upload {}] removed {} number(s) whose SIM left or changed its port: {:?}; moved: {:?}", platform.id(), entries.len(),
        entries.iter().map(|(_, phone)| *phone).collect::<Vec<_>>(), moved);
    Ok(())
}

async fn upload_ready_numbers(
    mm: &ModemManager,
    client: &reqwest::Client,
    account: &Account,
    settings: &AutoUploadSettings,
) -> anyhow::Result<()> {
    let cards = SimCard::query_all().await?;
    let uploaded: HashSet<String> = crate::db::all_sim_platforms().await?
        .into_iter()
        .filter(|(_, platform)| platform == account.platform.id())
        .map(|(sim_id, _)| sim_id)
        .collect();
    let mut by_country: HashMap<String, Vec<SimCard>> = HashMap::new();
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
        let country = if settings.country_id.trim().is_empty() {
            match country_for_imsi(card.imsi.as_deref()) {
                Some(country) => country.to_string(),
                None => continue,
            }
        } else {
            settings.country_id.trim().to_string()
        };
        let registered = matches!(
            mm.check_network_registration(&sim_id).await,
            Ok(Some(status)) if matches!(status.status_code().trim(), "1" | "5")
        );
        if registered {
            by_country.entry(country).or_default().push(card.clone());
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
    futures::future::join_all(accounts.iter().map(|account| remove_all_numbers(&client, account))).await;
}

async fn remove_all_numbers(client: &reqwest::Client, account: &Account) {
    let tag = account.platform.id();
    match tokio::time::timeout(Duration::from_secs(15), firefox_api::delete_phone_all(client, account)).await {
        Ok(Ok(response)) if response.code == "1" => {
            log::info!("[auto upload {}] removed all numbers from the platform on exit: {:?}", tag, response.data);
            if let Err(error) = crate::db::clear_sim_platform(tag, None, None).await {
                log::warn!("[auto upload {}] cannot clear the upload marks: {}", tag, error);
            }
        }
        Ok(Ok(response)) => log::warn!("[auto upload {}] platform refused to remove numbers on exit: {:?}", tag, response.data),
        Ok(Err(error)) => log::warn!("[auto upload {}] removing numbers on exit failed: {}", tag, error),
        Err(_) => log::warn!("[auto upload {}] removing numbers on exit timed out", tag),
    }
}
