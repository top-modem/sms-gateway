use std::sync::Arc;

use super::core::Modem;
use crate::api::SseManager;
use crate::db::{Call, FirefoxPlatformItem, SimCard};

/// WorldCode items for Viber and WhatsApp (see firefox_item_names); used when the item name is unknown.
const VIBER_ITEM_ID: &str = "1049";
const WHATSAPP_ITEM_ID: &str = "1000";

/// What the platform is waiting on for the SIM's number when a call rings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum WaitingFor {
    /// Viber flash call: the code is the last 4 digits of the caller number; never answer.
    Viber,
    /// WhatsApp voice call: press the key the IVR names, then hear the code.
    WhatsApp,
    /// Another app that reads its code out in the call.
    OtherApp,
    Nothing,
}

fn names(items: &[(String, Option<String>)], item_id: &str, word: &str) -> bool {
    items.iter().any(|(id, name)| id == item_id || name.as_deref().is_some_and(|name| name.to_lowercase().contains(word)))
}

pub(super) fn classify(items: &[(String, Option<String>)]) -> WaitingFor {
    if items.is_empty() {
        WaitingFor::Nothing
    } else if names(items, VIBER_ITEM_ID, "viber") {
        WaitingFor::Viber
    } else if names(items, WHATSAPP_ITEM_ID, "whats") {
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
    match FirefoxPlatformItem::waiting_items_for_phone(&phone).await {
        Ok(items) => classify(&items),
        Err(error) => {
            log::warn!("[{}] cannot read the platform waiting list for {}: {}", sim_id, phone, error);
            WaitingFor::Nothing
        }
    }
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

    fn item(id: &str, name: Option<&str>) -> (String, Option<String>) {
        (id.to_string(), name.map(str::to_string))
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
    fn calls_are_routed_by_what_the_platform_waits_for() {
        assert_eq!(classify(&[]), WaitingFor::Nothing);
        assert_eq!(classify(&[item("1049", Some("Viber"))]), WaitingFor::Viber);
        assert_eq!(classify(&[item("1049", None)]), WaitingFor::Viber);
        assert_eq!(classify(&[item("2000", Some("Viber（VB）"))]), WaitingFor::Viber);
        assert_eq!(classify(&[item("1000", Some("whatsapp（WS/WA）"))]), WaitingFor::WhatsApp);
        assert_eq!(classify(&[item("1000", None)]), WaitingFor::WhatsApp);
        assert_eq!(classify(&[item("1006", Some("Telegram/TG（飞机）"))]), WaitingFor::OtherApp);
    }
}
