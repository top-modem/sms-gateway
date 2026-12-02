//! Card-merchant platforms sharing the KS API (`ksapi.ashx`); one is active at a time.

use std::sync::atomic::{AtomicU8, Ordering};

use crate::db::AppSetting;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    WorldCode,
    RedLine,
}

const ACTIVE_SETTING: &str = "platform_active";
static ACTIVE: AtomicU8 = AtomicU8::new(0);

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
            Platform::RedLine => "红线 RedLine",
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

    fn index(self) -> u8 {
        match self {
            Platform::WorldCode => 0,
            Platform::RedLine => 1,
        }
    }
}

pub fn active() -> Platform {
    match ACTIVE.load(Ordering::SeqCst) {
        1 => Platform::RedLine,
        _ => Platform::WorldCode,
    }
}

/// Reads the saved active platform; call once after the database is ready.
pub async fn load_active() {
    let saved = AppSetting::get(ACTIVE_SETTING).await.ok().flatten();
    let platform = saved.as_deref().and_then(Platform::from_id).unwrap_or(Platform::WorldCode);
    ACTIVE.store(platform.index(), Ordering::SeqCst);
    log::info!("[platform] active platform: {}", platform.name());
}

pub async fn set_active(platform: Platform) -> anyhow::Result<()> {
    AppSetting::set(ACTIVE_SETTING, Some(platform.id())).await?;
    ACTIVE.store(platform.index(), Ordering::SeqCst);
    Ok(())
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
}
