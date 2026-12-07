use std::sync::Arc;

use super::core::Modem;
use crate::api::SseManager;
use crate::db::{Call, FirefoxPlatformItem, SimCard};

/// Item ids per platform, used only when the platform reported no item name.
/// WhatsApp is 1008 on WorldCode but 1000 on RedLine, where 1000 on WorldCode is Telegram.
const VIBER_ITEM_IDS: &[(&str, &str)] = &[("worldcode", "1049"), ("redline", "1064")];
const WHATSAPP_ITEM_IDS: &[(&str, &str)] = &[("worldcode", "1008"), ("redline", "1000")];

/// What the platform is waiting on for the SIM's number when a call rings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum WaitingFor {
    /// Viber flash call: the code is the last 4 digits of the caller number; never answer.
    Viber,
    /// WhatsApp voice call: press the key the IVR names, then hear the code.
    WhatsApp,
    /// Another app that reads its code out in the call.
    OtherApp,
    /// Viber and a voice-code app at once: answer, and use the caller number as the Viber code
    /// only when the call carried no code (UK: a WhatsApp call was uploaded as a Viber flash call).
    ViberOrVoice,
    Nothing,
}

/// (platform, item_id, item_name) of the waiting items; a known name decides, the id only without one.
fn names(items: &[(String, String, Option<String>)], ids: &[(&str, &str)], word: &str) -> bool {
    items.iter().any(|(platform, id, name)| match name {
        Some(name) => name.to_lowercase().contains(word),
        None => ids.iter().any(|(p, i)| p == platform && i == id),
    })
}

pub(super) fn classify(items: &[(String, String, Option<String>)]) -> WaitingFor {
    if items.is_empty() {
        WaitingFor::Nothing
    } else if names(items, VIBER_ITEM_IDS, "viber") {
        let only_viber = items.iter().all(|item| names(std::slice::from_ref(item), VIBER_ITEM_IDS, "viber"));
        if only_viber { WaitingFor::Viber } else { WaitingFor::ViberOrVoice }
    } else if names(items, WHATSAPP_ITEM_IDS, "whats") {
        WaitingFor::WhatsApp
    } else {
        WaitingFor::OtherApp
    }
}

pub(super) async fn waiting_for(sim_id: &str) -> WaitingFor {
    let phone = match SimCard::find_by_conditions(Some(sim_id), None, None, None).await {
        Ok(cards) => cards.into_iter().next().and_then(|card| card.phone_number).filter(|phone| !phone.trim().is_empty()),
        Err(error) => {
            log::warn!("[{}] cannot read the SIM number for call routing: {}", sim_id, error);
            None
        }
    };
    let Some(phone) = phone else { return WaitingFor::Nothing };
    classify(&waiting_items(&phone).await)
}

/// (platform, item_id, item_name) the platforms wait for on this number right now. The live
/// waiting list decides: the local rows stay "fresh" for 60 s after an order ended (UK: a Vinted
/// IVR call was taken for a Viber flash call of an order closed seconds before). The local rows
/// are used only for a platform whose list cannot be read.
pub(super) async fn waiting_items(phone: &str) -> Vec<(String, String, Option<String>)> {
    let local = FirefoxPlatformItem::waiting_items_for_phone(phone).await.unwrap_or_else(|error| {
        log::warn!("cannot read the platform waiting list for {}: {}", phone, error);
        Vec::new()
    });
    let Ok(client) = reqwest::Client::builder().timeout(std::time::Duration::from_secs(4)).build() else { return local };
    let mut items = Vec::new();
    for account in crate::platform::enabled_accounts().await {
        let platform = account.platform.id();
        match super::core::wait_list_items_for_phone(&client, &account, phone).await {
            Some(rows) => {
                for (item_id, _) in rows {
                    let name = crate::db::item_name(platform, &item_id).await.ok().flatten();
                    items.push((platform.to_string(), item_id, name));
                }
            }
            None => items.extend(local.iter().filter(|(p, _, _)| p == platform).cloned()),
        }
    }
    items
}

/// UK Vinted voice codes come from these London lines (Viber flash calls use the same lines,
/// so a number awaited for Viber is checked first). The platforms take no voice codes for Vinted.
const VINTED_CALLER_PREFIXES: &[&str] = &["2081033", "2080925"];

pub(super) fn is_vinted_caller(caller: &str) -> bool {
    let digits: String = caller.chars().filter(char::is_ascii_digit).collect();
    let national = digits.strip_prefix("44").or_else(|| digits.strip_prefix('0')).unwrap_or(&digits);
    VINTED_CALLER_PREFIXES.iter().any(|prefix| national.starts_with(prefix))
}

pub(super) fn viber_code(caller: &str) -> Option<String> {
    let digits: Vec<char> = caller.chars().filter(char::is_ascii_digit).collect();
    (digits.len() >= 4).then(|| digits[digits.len() - 4..].iter().collect())
}

/// RedLine's format for a flash call: the whole caller number, e.g.
/// `来电号码转短信[+447700900123]:447700900123`.
pub(super) fn viber_message(caller: &str) -> String {
    let digits: String = caller.chars().filter(char::is_ascii_digit).collect();
    let shown = if digits.starts_with('0') { digits.clone() } else { format!("+{}", digits) };
    format!("{}[{}]:{}", crate::db::FLASH_CALL_SMS_PREFIX, shown, digits)
}

/// Records the code on the call and stores and uploads it as a received SMS.
pub(super) async fn deliver_viber_code(
    modem: Arc<Modem>, sim_id: String, call_id: String, caller: String, code: String, sse: Arc<SseManager>,
) {
    let progress = crate::transcribe::VoiceOtpProgress {
        state: "completed".into(),
        provider: "flash_call".into(),
        app: Some("Viber".into()),
        otp: Some(code.clone()),
        ..Default::default()
    };
    if let Err(error) = Call::save_voice_otp(&call_id, &progress).await {
        log::warn!("[{}] call={} cannot save the Viber flash-call code on the call: {}", modem.com_port, call_id, error);
    }
    super::voice_otp::deliver_code_sms(modem, sim_id, call_id, caller.clone(), viber_message(&caller), sse).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(platform: &str, id: &str, name: Option<&str>) -> (String, String, Option<String>) {
        (platform.to_string(), id.to_string(), name.map(str::to_string))
    }

    #[test]
    fn viber_code_is_the_last_four_digits_of_the_caller() {
        assert_eq!(viber_code("+18165537405").as_deref(), Some("7405"));
        assert_eq!(viber_code("+1 816-553-7405").as_deref(), Some("7405"));
        assert_eq!(viber_code("123"), None);
        assert_eq!(viber_message("+447700900123"), "来电号码转短信[+447700900123]:447700900123");
        assert_eq!(viber_message("447700900123"), "来电号码转短信[+447700900123]:447700900123");
    }

    #[test]
    fn vinted_lines_are_recognised() {
        assert!(is_vinted_caller("02081033139"));
        assert!(is_vinted_caller("+442080925845"));
        assert!(!is_vinted_caller("01134678552"));
        assert!(!is_vinted_caller("02038564000"));
    }

    #[test]
    fn calls_are_routed_by_what_the_platform_waits_for() {
        assert_eq!(classify(&[]), WaitingFor::Nothing);
        assert_eq!(classify(&[item("worldcode", "1049", Some("Viber"))]), WaitingFor::Viber);
        assert_eq!(classify(&[item("worldcode", "1049", None)]), WaitingFor::Viber);
        assert_eq!(classify(&[item("redline", "1064", None)]), WaitingFor::Viber);
        assert_eq!(classify(&[item("redline", "2000", Some("Viber（VB）"))]), WaitingFor::Viber);
        assert_eq!(classify(&[item("redline", "1064", Some("Viber")), item("redline", "1006", Some("Facebook")),
            item("worldcode", "1000", Some("whatsapp（WS/WA）"))]), WaitingFor::ViberOrVoice);
        assert_eq!(classify(&[item("worldcode", "1008", Some("whatsapp（WS/WA）"))]), WaitingFor::WhatsApp);
        // The same id is a different app on the other platform.
        assert_eq!(classify(&[item("worldcode", "1008", None)]), WaitingFor::WhatsApp);
        assert_eq!(classify(&[item("redline", "1000", None)]), WaitingFor::WhatsApp);
        assert_eq!(classify(&[item("worldcode", "1000", None)]), WaitingFor::OtherApp);
        assert_eq!(classify(&[item("redline", "1008", None)]), WaitingFor::OtherApp);
        assert_eq!(classify(&[item("worldcode", "1000", Some("Telegram (TG) / (飞机)"))]), WaitingFor::OtherApp);
        assert_eq!(classify(&[item("redline", "1006", Some("Telegram/TG（飞机）"))]), WaitingFor::OtherApp);
    }
}
