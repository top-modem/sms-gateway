//! Automatic WorldCode number upload, and removal of all numbers when the gateway exits.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::db::{AppSetting, FirefoxBatchUpload, SimCard};
use crate::firefox_api;
use crate::modem::manager::ModemManager;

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

pub struct UploadOutcome {
    pub uploaded_count: usize,
    pub batch_ids: Vec<String>,
    pub responses: Vec<firefox_api::ApiResponse>,
}

/// Uploads the SIMs' numbers under `country_id`; SIMs in batches the platform accepted get the
/// country saved, which marks them as uploaded.
pub async fn upload_sim_numbers(
    mm: &ModemManager,
    client: &reqwest::Client,
    api_key: &str,
    country_id: &str,
    cards: Vec<SimCard>,
) -> anyhow::Result<UploadOutcome> {
    let mut numbers = Vec::new();
    let mut card_by_number = HashMap::new();
    for card in cards {
        let number: String = card.phone_number.as_deref().unwrap_or("")
            .chars().filter(|c| c.is_ascii_digit() || *c == '+').collect();
        if !number.is_empty() {
            numbers.push(number.clone());
            card_by_number.insert(number, card);
        }
    }
    if numbers.is_empty() {
        anyhow::bail!("None of the selected SIM cards have a valid phone number");
    }
    let results = firefox_api::upload_phone_batch(client, api_key, country_id, &numbers).await?;
    for result in &results {
        if let Err(error) = FirefoxBatchUpload::insert(&result.batch_id, country_id, &result.phone_numbers).await {
            log::warn!("Failed to persist WorldCode batch upload record (batch_id={}): {}", result.batch_id, error);
        }
        if result.response.code != "1" {
            log::warn!("[WorldCode] PhoneAddBatch rejected {} number(s): {:?}", result.phone_numbers.len(), result.response.data);
            continue;
        }
        for number in &result.phone_numbers {
            if let Some(mut card) = card_by_number.get(number).cloned() {
                if let Err(error) = card.update_country_code(Some(country_id.to_string())).await {
                    log::warn!("Failed to update country_code for {}: {}", card.id, error);
                }
                mm.update_sim_cache(card).await;
            }
        }
    }
    Ok(UploadOutcome {
        uploaded_count: numbers.len(),
        batch_ids: results.iter().map(|r| r.batch_id.clone()).collect(),
        responses: results.into_iter().map(|r| r.response).collect(),
    })
}

/// Every 30 s uploads numbers that are known, on a registered network and not yet on the platform.
pub async fn auto_upload_worker(mm: Arc<ModemManager>) {
    let client = match reqwest::Client::builder().timeout(Duration::from_secs(30)).build() {
        Ok(client) => client,
        Err(error) => {
            log::error!("[WorldCode auto] cannot build HTTP client: {}", error);
            return;
        }
    };
    let mut skip_checks = 0;
    loop {
        tokio::time::sleep(CHECK_INTERVAL).await;
        if skip_checks > 0 {
            skip_checks -= 1;
            continue;
        }
        if !crate::service_control::is_running() {
            continue;
        }
        let settings = AutoUploadSettings::load().await;
        if !settings.enabled {
            continue;
        }
        let Some(api_key) = AppSetting::get(firefox_api::API_KEY_SETTING).await.ok().flatten()
            .filter(|key| !key.trim().is_empty()) else { continue };
        if let Err(error) = upload_ready_numbers(&mm, &client, &api_key, &settings).await {
            log::warn!("[WorldCode auto] upload failed, retrying in 5 minutes: {:#}", error);
            skip_checks = BACKOFF_CHECKS;
        }
    }
}

async fn upload_ready_numbers(
    mm: &ModemManager,
    client: &reqwest::Client,
    api_key: &str,
    settings: &AutoUploadSettings,
) -> anyhow::Result<()> {
    let cards = SimCard::query_all().await?;
    let mut by_country: HashMap<String, Vec<SimCard>> = HashMap::new();
    for sim_id in mm.get_sim_ids().await {
        let Some(card) = cards.iter().find(|card| card.id == sim_id) else { continue };
        if card.country_code.as_deref().is_some_and(|code| !code.trim().is_empty()) {
            continue;
        }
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
        let outcome = upload_sim_numbers(mm, client, api_key, &country, cards).await?;
        log::info!("[WorldCode auto] uploaded {} number(s) for {}: batches {:?}", outcome.uploaded_count, country, outcome.batch_ids);
        if outcome.responses.iter().any(|response| response.code != "1") {
            anyhow::bail!("the platform rejected part of the upload");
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

/// With auto upload on, numbers must not stay on the platform while the gateway is down.
pub async fn remove_numbers_on_exit() {
    if !AutoUploadSettings::load().await.enabled {
        return;
    }
    let Some(api_key) = AppSetting::get(firefox_api::API_KEY_SETTING).await.ok().flatten()
        .filter(|key| !key.trim().is_empty()) else { return };
    let Ok(client) = reqwest::Client::builder().timeout(Duration::from_secs(10)).build() else { return };
    match tokio::time::timeout(Duration::from_secs(15), firefox_api::delete_phone_all(&client, &api_key)).await {
        Ok(Ok(response)) if response.code == "1" => {
            log::info!("[WorldCode auto] removed all numbers from the platform on exit: {:?}", response.data);
            if let Ok(cards) = SimCard::query_all().await {
                for mut card in cards.into_iter().filter(|card| card.country_code.is_some()) {
                    let _ = card.update_country_code(None).await;
                }
            }
        }
        Ok(Ok(response)) => log::warn!("[WorldCode auto] platform refused to remove numbers on exit: {:?}", response.data),
        Ok(Err(error)) => log::warn!("[WorldCode auto] removing numbers on exit failed: {}", error),
        Err(_) => log::warn!("[WorldCode auto] removing numbers on exit timed out"),
    }
}
