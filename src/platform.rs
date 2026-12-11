//! Card-merchant platforms sharing the KS API (`ksapi.ashx`); numbers can be on several at once.

use std::sync::atomic::{AtomicU8, Ordering};

use crate::db::AppSetting;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    WorldCode,
    RedLine,
}

/// Comma-separated platform ids; installs from before multi-platform only have `platform_active`.
const ENABLED_SETTING: &str = "platform_enabled";
const LEGACY_ACTIVE_SETTING: &str = "platform_active";
/// Bit `bit()` set = platform enabled.
static ENABLED: AtomicU8 = AtomicU8::new(1);
/// WorldCode's device id when the user has not entered one.
const WORLDCODE_DEFAULT_DEVICE_ID: &str = "77777";

impl Platform {
    pub const ALL: [Platform; 2] = [Platform::WorldCode, Platform::RedLine];

    pub fn id(self) -> &'static str {
        match self {
            Platform::WorldCode => "worldcode",
            Platform::RedLine => "redline",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Platform::WorldCode => "沃码 WorldCode",
            Platform::RedLine => "火狐 RedLine",
        }
    }

    pub fn api_base(self) -> &'static str {
        match self {
            Platform::WorldCode => "https://www.worldcode.win/ksapi.ashx",
            Platform::RedLine => "https://api.redline.fun/ksapi.ashx",
        }
    }

    /// The WorldCode key keeps its original setting name so existing installs keep working.
    pub fn key_setting(self) -> &'static str {
        match self {
            Platform::WorldCode => crate::firefox_api::API_KEY_SETTING,
            Platform::RedLine => "redline_api_key",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|platform| platform.id() == id.trim())
    }

    pub async fn api_key(self) -> Option<String> {
        AppSetting::get(self.key_setting()).await.ok().flatten().filter(|key| !key.trim().is_empty())
    }

    fn device_id_setting(self) -> &'static str {
        match self {
            Platform::WorldCode => "worldcode_device_id",
            Platform::RedLine => "redline_device_id",
        }
    }

    /// What the user entered; WorldCode falls back to 77777, RedLine to none (device 0).
    pub async fn device_id(self) -> Option<String> {
        let saved = AppSetting::get(self.device_id_setting()).await.ok().flatten()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty());
        match self {
            Platform::WorldCode => saved.or_else(|| Some(WORLDCODE_DEFAULT_DEVICE_ID.to_string())),
            Platform::RedLine => saved,
        }
    }

    pub fn default_device_id(self) -> &'static str {
        match self {
            Platform::WorldCode => WORLDCODE_DEFAULT_DEVICE_ID,
            Platform::RedLine => "",
        }
    }

    fn bit(self) -> u8 {
        match self {
            Platform::WorldCode => 1,
            Platform::RedLine => 2,
        }
    }
}

/// The KS API accepts device ids 0..=2147483647.
pub fn valid_device_id(id: &str) -> bool {
    let id = id.trim();
    !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()) && id.parse::<u64>().is_ok_and(|n| n <= i32::MAX as u64)
}

pub async fn set_device_id(platform: Platform, device_id: &str) -> anyhow::Result<()> {
    let device_id = device_id.trim();
    if !device_id.is_empty() && !valid_device_id(device_id) {
        anyhow::bail!("DeviceID must be a whole number from 0 to 2147483647");
    }
    AppSetting::set(platform.device_id_setting(), (!device_id.is_empty()).then_some(device_id)).await
}

pub fn is_enabled(platform: Platform) -> bool {
    ENABLED.load(Ordering::SeqCst) & platform.bit() != 0
}

pub fn enabled() -> Vec<Platform> {
    Platform::ALL.into_iter().filter(|platform| is_enabled(*platform)).collect()
}

fn parse_enabled(value: &str) -> u8 {
    value.split(',').filter_map(Platform::from_id).fold(0, |bits, platform| bits | platform.bit())
}

/// Reads the enabled platforms; call once after the database is ready.
pub async fn load_enabled() {
    let saved = match AppSetting::get(ENABLED_SETTING).await.ok().flatten() {
        Some(value) => value,
        None => AppSetting::get(LEGACY_ACTIVE_SETTING).await.ok().flatten().unwrap_or_else(|| Platform::WorldCode.id().to_string()),
    };
    ENABLED.store(parse_enabled(&saved), Ordering::SeqCst);
    log::info!("[platform] enabled platforms: {:?}", enabled().iter().map(|p| p.name()).collect::<Vec<_>>());
}

pub async fn set_enabled(platform: Platform, on: bool) -> anyhow::Result<()> {
    let bits = ENABLED.load(Ordering::SeqCst);
    let bits = if on { bits | platform.bit() } else { bits & !platform.bit() };
    let value = Platform::ALL.into_iter().filter(|p| bits & p.bit() != 0).map(Platform::id).collect::<Vec<_>>().join(",");
    AppSetting::set(ENABLED_SETTING, Some(&value)).await?;
    ENABLED.store(bits, Ordering::SeqCst);
    Ok(())
}

/// What a request to one platform needs. Not `Debug`: it holds the API key.
#[derive(Clone)]
pub struct Account {
    pub platform: Platform,
    pub key: String,
    pub device_id: Option<String>,
}

impl Account {
    pub async fn load(platform: Platform) -> Option<Self> {
        Some(Self { platform, key: platform.api_key().await?, device_id: platform.device_id().await })
    }
}

/// Enabled platforms that have an API key.
pub async fn enabled_accounts() -> Vec<Account> {
    let mut accounts = Vec::new();
    for platform in enabled() {
        if let Some(account) = Account::load(platform).await {
            accounts.push(account);
        }
    }
    accounts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platforms_have_distinct_ids_addresses_and_keys() {
        assert_eq!(Platform::from_id("redline"), Some(Platform::RedLine));
        assert_eq!(Platform::from_id(" worldcode "), Some(Platform::WorldCode));
        assert_eq!(Platform::from_id("other"), None);
        assert_eq!(Platform::RedLine.api_base(), "https://api.redline.fun/ksapi.ashx");
        assert_eq!(Platform::WorldCode.key_setting(), "worldcode_api_key");
        assert_ne!(Platform::WorldCode.key_setting(), Platform::RedLine.key_setting());
        for platform in Platform::ALL {
            assert_eq!(Platform::from_id(platform.id()), Some(platform));
        }
    }

    #[test]
    fn enabled_list_and_device_ids_are_parsed() {
        assert_eq!(parse_enabled("worldcode,redline"), 3);
        assert_eq!(parse_enabled("redline"), 2);
        assert_eq!(parse_enabled(""), 0);
        assert!(valid_device_id("77777"));
        assert!(valid_device_id("2147483647"));
        assert!(!valid_device_id("2147483648"));
        assert!(!valid_device_id("-1"));
        assert!(!valid_device_id("12a"));
    }
}
