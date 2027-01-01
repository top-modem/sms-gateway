use fancy_regex::Regex;
use std::{collections::{HashMap, HashSet}, convert::Infallible, path::PathBuf, sync::Arc, sync::OnceLock, time::Duration};

use axum::{
    extract::{Path, Query, State},
    response::{sse::Event, IntoResponse, Response, Sse},
    routing::{delete, get, post, put},
    Json, Router,
};
use futures_util::StreamExt;
use log::debug;
use log::error;
use mime_guess::from_path;
use reqwest::{header, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx;
#[allow(unused_imports)]
pub use sse_manager::{CallEvent, SseManager};

use crate::{
    config::SmsStorage,
    db::{AppSetting, BarcodeScan, Call, Contact, Conversation, SimCard, Sms},
    firefox_api,
    modem::manager::TranscribeConfig,
    modem::{ModemInfo as ModemModel, NetworkRegistrationStatus, OperatorInfo, SignalQuality, SmsType},
    phone_number::{import_phone_numbers, new_task_handle, call_exchange, sms_exchange, ussd_batch, PhoneNumberTask, TaskHandle},
    service_control,
    ModemManagerRef,
};

static PHONE_NUMBER_TASK: OnceLock<TaskHandle> = OnceLock::new();

/// Combined state for call routes that need both modem access and SSE broadcast.
#[derive(Clone)]
struct CallState {
    mm: ModemManagerRef,
    sse: Arc<SseManager>,
}

#[derive(Clone)]
struct RestartPortsState {
    mm: ModemManagerRef,
    sse: Arc<SseManager>,
    transcribe_cfg: Option<Arc<TranscribeConfig>>,
}

#[derive(Clone)]
struct BarcodeState {
    output_file: Option<String>,
    launcher_path: Option<String>,
}

#[derive(Clone)]
struct MmsProfileState {
    default_send_mode: String,
}

fn decode_sms_center(sms_center: &str) -> String {
    // Check if it's UCS2 encoded (contains sequences like 002B, 0030, etc.)
    if sms_center.contains("002B") || sms_center.contains("0030") {
        let mut decoded = String::new();
        let chars: Vec<char> = sms_center.chars().collect();

        for chunk in chars.chunks(4) {
            if chunk.len() == 4 {
                let hex_str: String = chunk.iter().collect();
                if let Ok(char_code) = u16::from_str_radix(&hex_str, 16) {
                    if char_code > 0 {
                        if let Some(ch) = char::from_u32(char_code as u32) {
                            decoded.push(ch);
                        }
                    }
                }
            }
        }

        if !decoded.is_empty() {
            return decoded;
        }
    }

    sms_center.to_string()
}

fn format_memory_status(memory_status: &str) -> String {
    // Parse +CPMS: "SM",5,10,"SM",5,10,"SM",5,10 format
    if let Ok(re) =
        Regex::new(r#"\+CPMS:\s*"([^"]+)",(\d+),(\d+),"([^"]+)",(\d+),(\d+),"([^"]+)",(\d+),(\d+)"#)
    {
        if let Ok(Some(captures)) = re.captures(memory_status) {
            if let (Some(used1), Some(max1), Some(used2), Some(max2), Some(used3), Some(max3)) = (
                captures.get(2),
                captures.get(3),
                captures.get(5),
                captures.get(6),
                captures.get(8),
                captures.get(9),
            ) {
                return format!(
                    "Read: {}/{}, Write: {}/{}, Receive: {}/{}",
                    used1.as_str(),
                    max1.as_str(),
                    used2.as_str(),
                    max2.as_str(),
                    used3.as_str(),
                    max3.as_str()
                );
            }
        }
    }

    memory_status.to_string()
}

fn resolve_sim_status(
    sim_status: Option<String>,
    has_sim: bool,
    available: bool,
    has_recent_imei: bool,
) -> Option<String> {
    if has_sim {
        return sim_status.filter(|status| !status.trim().is_empty());
    }

    let _ = available;
    if has_recent_imei {
        Some("SIM REMOVED".to_string())
    } else {
        Some("DISCONNECTED".to_string())
    }
}

fn resolve_runtime_fallback_status(
    module_connected: bool,
    has_historical_sim: bool,
    has_recent_imei: bool,
) -> String {
    if has_recent_imei {
        let _ = has_historical_sim;
        "SIM REMOVED".to_string()
    } else {
        let _ = module_connected;
        "DISCONNECTED".to_string()
    }
}

mod auth;
#[cfg(not(feature = "mock-data"))]
pub mod esim;
#[cfg(not(feature = "mock-data"))]
pub mod msim;
pub(crate) mod sse_manager;

#[cfg(test)]
mod tests {
    use super::resolve_sim_status;

    #[test]
    fn earning_items_show_each_items_money() {
        let raw = "Telegram/TG（飞机）\u{1E}30.0\u{1F}Facebook, Inc\u{1E}0.0\u{1F}X\u{1E}1.5";
        assert_eq!(super::format_earning_items(raw), "Telegram/TG（飞机）:30 | Facebook, Inc:0 | X:1.5");
        assert_eq!(super::format_earning_items(""), "");
    }

    #[test]
    fn resolves_removed_state_for_unavailable_ports() {
        assert_eq!(
            resolve_sim_status(None, false, false, true),
            Some("SIM REMOVED".to_string())
        );
    }

    #[test]
    fn resolves_disconnected_when_imei_is_missing() {
        assert_eq!(
            resolve_sim_status(None, false, false, false),
            Some("DISCONNECTED".to_string())
        );
    }

    #[test]
    fn preserves_live_status_for_inserted_sims() {
        assert_eq!(
            resolve_sim_status(Some("READY".to_string()), true, true, false),
            Some("READY".to_string())
        );
    }
}

use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "frontend/dist"]
struct Asset;

pub async fn run_api(
    modem_manager: ModemManagerRef,
    server_host: &str,
    server_port: &u16,
    username: &str,
    password: &str,
    sse_manager: Arc<SseManager>,
    transcribe_cfg: Option<Arc<TranscribeConfig>>,
    barcode_output_file: Option<String>,
    barcode_launcher_path: Option<String>,
    mms_default_send_mode: String,
    #[cfg(not(feature = "mock-data"))] esim_service: Arc<crate::esim::EsimService>,
) -> anyhow::Result<()> {
    let barcode_state = BarcodeState {
        output_file: barcode_output_file,
        launcher_path: barcode_launcher_path,
    };
    let mms_profile_state = MmsProfileState {
        default_send_mode: mms_default_send_mode,
    };

    let api = Router::new()
        .route("/check", get(check))
        .route("/update/status", get(get_update_status))
        .route(
            "/update/check",
            post(trigger_update_check).with_state(modem_manager.clone()),
        )
        .route("/service/status", get(get_service_status))
        .route("/service/start", post(start_service))
        .route("/service/stop", post(stop_service))
        .route("/sms", get(get_sms_paginated))
        .route("/sms", post(send_sms).with_state((modem_manager.clone(), sse_manager.clone())))
        .route("/sms", delete(delete_sms_bulk))
        .route("/sms/{id}", delete(delete_sms_by_id))
        .route("/sms/sse", get(sse_events).with_state(sse_manager.clone()))
        // 破坏性改造: 删除所有/api/device路径，改为/api/sims
        .route(
            "/sims/info",
            get(get_all_sim_info).with_state(modem_manager.clone()),
        )
        .route(
            "/sims/{sim_id}/refresh",
            get(refresh_sim_sms).with_state(modem_manager.clone()),
        )
        .route(
            "/at/{com_port}",
            post(send_at_command_handler).with_state(modem_manager.clone()),
        )
        .route("/contacts", get(get_contacts))
        .route("/contacts", post(create_contact))
        .route("/contacts/{id}", delete(delete_contact_by_id))
        .route("/conversation", get(get_conversation))
        .route("/conversations/{id}/unread", post(get_conversation_unread))
        .route("/sim-cards", get(get_all_sim_cards).with_state(modem_manager.clone())) // 保留用于管理
        .route("/sims/stats", get(get_sim_sms_stats))
        .route(
            "/sims/force-register",
            post(force_register_sims).with_state(modem_manager.clone()),
        )
        .route(
            "/sims/re-register",
            post(re_register_sims).with_state(modem_manager.clone()),
        )
        .route(
            "/sims/restart-ports",
            post(restart_ports).with_state(RestartPortsState {
                mm: modem_manager.clone(),
                sse: sse_manager.clone(),
                transcribe_cfg: transcribe_cfg.clone(),
            }),
        )
        .route(
            "/sims/restart-status",
            get(restart_status).with_state(modem_manager.clone()),
        )
        .route(
            "/sims/{sim_id}/info",
            get(get_enhanced_sim_info).with_state(modem_manager.clone()),
        )
        .route(
            "/sim-cards/{sim_id}/alias",
            put(update_sim_alias).with_state(modem_manager.clone()),
        )
        .route(
            "/sim-cards/{sim_id}/phone",
            put(update_sim_phone).with_state(modem_manager.clone()),
        )
        .route(
            "/sims/{sim_id}/storage",
            get(get_sms_storage_status).with_state(modem_manager.clone()),
        )
        .route(
            "/sims/{sim_id}/storage",
            put(set_sms_storage).with_state(modem_manager.clone()),
        )
        .route(
            "/sims/{sim_id}/phone",
            post(set_sim_phone_number).with_state(modem_manager.clone()),
        )
        // ── Phone number management routes ──────────────────────────────────────
        .route(
            "/phone-numbers/import",
            post(phone_numbers_import).with_state(modem_manager.clone()),
        )
        .route(
            "/phone-numbers/barcode-scan",
            post(phone_numbers_barcode_submit).with_state(barcode_state.clone()),
        )
        .route(
            "/phone-numbers/barcode-scan",
            get(phone_numbers_barcode_scan).with_state(barcode_state.clone()),
        )
        .route(
            "/phone-numbers/barcode-scans",
            get(phone_numbers_barcode_scans_list),
        )
        .route(
            "/phone-numbers/barcode-scans",
            delete(phone_numbers_barcode_scans_clear),
        )
        .route(
            "/phone-numbers/barcode-scans/import",
            post(phone_numbers_barcode_scans_import).with_state(modem_manager.clone()),
        )
        .route(
            "/phone-numbers/barcode-scan/launch",
            post(phone_numbers_barcode_launch).with_state(barcode_state.clone()),
        )
        .route(
            "/phone-numbers/barcode-scan/run",
            post(phone_numbers_barcode_run).with_state(barcode_state.clone()),
        )
        .route(
            "/phone-numbers/call-exchange",
            post(phone_numbers_call_exchange).with_state(modem_manager.clone()),
        )
        .route(
            "/phone-numbers/sms-exchange",
            post(phone_numbers_sms_exchange).with_state(modem_manager.clone()),
        )
        .route(
            "/phone-numbers/ussd",
            post(phone_numbers_ussd).with_state(modem_manager.clone()),
        )
        .route(
            "/phone-numbers/free-sms",
            post(phone_numbers_free_sms).with_state(modem_manager.clone()),
        )
        .route("/phone-numbers/status", get(phone_numbers_status))
        .route("/phone-numbers/cancel", post(phone_numbers_cancel))
        // ── 火狐狸 platform integration routes ─────────────────────────────
        .route("/settings/firefox-api-key", get(get_firefox_api_key))
        .route("/settings/firefox-api-key", put(set_firefox_api_key))
        .route("/settings/worldcode-api-key", get(get_firefox_api_key).put(set_firefox_api_key))
        .route("/settings/welcome-sms-sync", get(get_welcome_sms_sync).put(set_welcome_sms_sync))
        .route("/settings/worldcode-auto-upload", get(get_worldcode_auto_upload).put(set_worldcode_auto_upload))
        .route("/platforms", get(list_platforms))
        .route("/platforms/{id}/enabled", post(set_platform_enabled))
        .route("/platforms/{id}/device-id", put(set_platform_device_id))
        .route("/platforms/{id}/key", put(set_platform_key))
        .route("/platforms/{id}/test", post(test_platform_key))
        .route("/settings/voice-otp", get(get_voice_otp_settings).put(set_voice_otp_settings).with_state(modem_manager.clone()))
        .route("/settings/aliyun-asr", get(get_aliyun_asr_settings).put(set_aliyun_asr_settings))
        .route("/settings/aliyun-asr/test", post(test_aliyun_asr))
        .route("/firefox/countries", get(get_firefox_countries))
        .route(
            "/firefox/upload",
            post(firefox_upload).with_state(modem_manager.clone()),
        )
        .route("/firefox/batch-status", post(firefox_batch_status))
        .route("/firefox/batch-uploads", get(firefox_batch_uploads))
        .route("/firefox/delete-batch", post(firefox_delete_batch))
        .route("/firefox/delete-batch-by-id", post(firefox_delete_batch_by_id))
        .route("/firefox/delete-country", post(firefox_delete_country))
        .route("/firefox/delete-all", post(firefox_delete_all))
        .route("/firefox/wait-list", get(firefox_wait_list))
        .route("/firefox/result-list", get(firefox_result_list))
        .route("/firefox/upload-sms", post(firefox_upload_sms))
        .route("/firefox/platform-items", get(firefox_platform_items))
        .route("/firefox/platform-items/{item_id}", get(firefox_platform_item_detail))
        .route("/firefox/platform-statistics", get(firefox_platform_statistics))
        .route(
            "/firefox/money-stats",
            get(firefox_money_stats).with_state(modem_manager.clone()),
        )
        .route("/firefox/money-items", get(firefox_money_items))
        .route("/firefox/money-item-earning", get(firefox_money_item_earning))
        .route("/firefox/money-item-platform-prices", get(firefox_money_item_platform_prices))
        .route("/firefox/money-item-price", post(firefox_update_money_item_price))
        .route("/firefox/money-sms-detail", get(firefox_money_sms_detail))
        .route("/firefox/platform-rejection-reasons", get(firefox_platform_rejection_reasons))
        // ── Firefox upload retry queue routes ────────────────────────────
        .route("/firefox/upload-retry/stats", get(firefox_upload_retry_stats))
        .route("/firefox/upload-retry/queue", get(firefox_upload_retry_queue))
        .route("/firefox/upload-retry/dead-letter", get(firefox_upload_retry_dead_letter))
        .route("/firefox/upload-retry/{id}/retry", post(firefox_upload_retry_manual))
        .route("/firefox/upload-retry/{id}", delete(firefox_upload_retry_delete))
        // ── Voice call routes ─────────────────────────────────────────────
        .route(
            "/calls",
            get(get_calls),
        )
        .route(
            "/calls/sse",
            get(calls_sse_events).with_state(sse_manager.clone()),
        )
        .route(
            "/calls/make",
            post(make_call).with_state(CallState { mm: modem_manager.clone(), sse: sse_manager.clone() }),
        )
        .route(
            "/calls/answer",
            post(answer_call).with_state(CallState { mm: modem_manager.clone(), sse: sse_manager.clone() }),
        )
        .route(
            "/calls/hangup",
            post(hangup_call).with_state(CallState { mm: modem_manager.clone(), sse: sse_manager.clone() }),
        )
        .route(
            "/calls/{id}/recording",
            get(get_call_recording),
        )
        .route(
            "/calls/{id}/transcript",
            get(get_call_transcript),
        )
        .route("/calls/{id}/voice-cancel", post(cancel_voice_otp).with_state(modem_manager.clone()))
        // ── MMS routes (EC20/EC25 via AT+QMMSEDIT/AT+QMMSEND) ────────────
        .route(
            "/mms",
            post(create_mms).with_state(modem_manager.clone()),
        )
        .route("/mms", get(get_mms_paginated))
        .route("/mms", delete(delete_mms_by_sim))
        .route("/mms/{id}", get(get_mms_detail))
        .route("/mms/{id}", delete(delete_mms))
        .route(
            "/sim-cards/{sim_id}/mms-profile",
            get(get_mms_profile).with_state(mms_profile_state.clone()),
        )
        .route(
            "/sim-cards/{sim_id}/mms-profile",
            put(set_mms_profile).with_state(mms_profile_state),
        )
        .route("/mms/inbox", get(get_mms_inbox_paginated))
        .route("/mms/inbox", delete(delete_mms_inbox_by_sim))
        .route("/mms/inbox/{id}", get(get_mms_inbox_detail))
        .route("/mms/inbox/{id}", delete(delete_mms_inbox))
        .route("/mms/inbox/{id}/parts/{part_id}", get(get_mms_inbox_part));

    #[cfg(not(feature = "mock-data"))]
    let api = api.merge(esim::routes(esim_service.clone()));

    #[cfg(not(feature = "mock-data"))]
    let api = api.merge(msim::routes(Arc::new(crate::msim::MsimService::new(
        modem_manager.clone(), sse_manager.clone(), transcribe_cfg.clone(),
    ).await?)));

    let api = api.layer(axum::middleware::from_fn_with_state(
        (username.to_string(), password.to_string()),
        auth::basic_auth,
    ));

    let app = Router::new()
        .nest_service("/api", api)
        .fallback(static_handler);

    // The startup update check already bound the port to show its progress page.
    let listener = match crate::update::take_prebound_listener() {
        Some(listener) => listener,
        None => tokio::net::TcpListener::bind(format!("{}:{}", server_host, server_port)).await?,
    };
    debug!("listening on {}", listener.local_addr()?);
    crate::update::signal_startup_ready();
    axum::serve(listener, app).await?;
    Ok(())
}

#[derive(Serialize)]
pub struct PaginatedSmsResponse {
    data: Vec<Sms>,
    total: i64,
    page: u32,
    per_page: u32,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub struct SmsQuery {
    page: u32,
    per_page: u32,
    #[serde(default)]
    contact_id: Option<String>,
    /// Restrict a contact's conversation to one SIM (several SIMs often share a sender such as "Three").
    #[serde(default)]
    sim_id: Option<String>,
    /// "inbox" = received, "sent" = sent. Returns SmsRow with contact_name resolved.
    #[serde(default)]
    direction: Option<String>,
}

#[derive(Deserialize, Debug, Default)]
pub struct DeleteSmsQuery {
    #[serde(default)]
    sim_id: Option<String>,
    #[serde(default)]
    phone_number: Option<String>,
}

#[derive(Serialize)]
struct ServiceStatusResponse {
    running: bool,
}

async fn get_service_status() -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(ServiceStatusResponse {
            running: service_control::is_running(),
        }),
    )
}

async fn start_service() -> impl IntoResponse {
    service_control::start();
    (
        StatusCode::OK,
        Json(ServiceStatusResponse {
            running: true,
        }),
    )
}

async fn stop_service() -> impl IntoResponse {
    service_control::stop();
    (
        StatusCode::OK,
        Json(ServiceStatusResponse {
            running: false,
        }),
    )
}

async fn get_update_status() -> impl IntoResponse {
    (StatusCode::OK, Json(crate::update::current_status()))
}

async fn trigger_update_check(
    State(modem_manager): State<ModemManagerRef>,
) -> impl IntoResponse {
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        let launch_args: Vec<String> = std::env::args().skip(1).collect();
        let started = crate::update::spawn_auto_update(modem_manager, launch_args);
        (
            StatusCode::ACCEPTED,
            Json(json!({
                "started": started,
                "status": crate::update::current_status(),
            })),
        )
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = modem_manager;
        (
            StatusCode::OK,
            Json(json!({
                "started": false,
                "status": crate::update::current_status(),
            })),
        )
    }
}

async fn get_sms_paginated(Query(query): Query<SmsQuery>) -> Response {
    // Direction-filtered view (inbox / sent) — returns SmsRow (includes contact_name)
    if let Some(ref dir) = query.direction {
        let send = dir.as_str() == "sent";
        return match crate::db::Sms::paginate_by_direction(send, query.sim_id.as_deref().filter(|id| !id.is_empty()), query.page, query.per_page).await {
            Ok((rows, total)) => Json(json!({
                "data": rows,
                "total": total,
                "page": query.page,
                "per_page": query.per_page,
            })).into_response(),
            Err(e) => {
                error!("{}", e);
                (StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to get SMS: {}", e)).into_response()
            }
        };
    }

    let result = match &query.contact_id {
        Some(contact_id) => {
            let sim_id = query.sim_id.as_deref().filter(|sim| !sim.is_empty());
            Sms::paginate_by_contact_id(contact_id, sim_id, query.page, query.per_page).await
        }
        None => Sms::paginate(query.page, query.per_page).await,
    };

    let (sms_list, total) = match result {
        Ok(res) => res,
        Err(e) => {
            error!("{}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to get SMS: {}", e),
            )
                .into_response();
        }
    };

    Json(PaginatedSmsResponse {
        data: sms_list,
        total,
        page: query.page,
        per_page: query.per_page,
    })
    .into_response()
}

async fn delete_sms_by_id(
    Path(id): Path<i64>,
    Query(query): Query<DeleteSmsQuery>,
) -> Response {
    match Sms::delete_by_id_scoped(
        id,
        query.sim_id.as_deref(),
        query.phone_number.as_deref(),
    )
    .await
    {
        Ok(true) => Json(json!({ "deleted": true, "id": id })).into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "SMS not found or scope did not match" })),
        )
            .into_response(),
        Err(e) => {
            error!("Failed to delete SMS {}: {}", id, e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("Failed to delete SMS: {}", e) })),
            )
                .into_response()
        }
    }
}

async fn delete_sms_bulk(Query(query): Query<DeleteSmsQuery>) -> Response {
    let has_sim_id = query.sim_id.as_deref().is_some_and(|value| !value.trim().is_empty());
    let has_phone_number = query
        .phone_number
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());

    if has_sim_id == has_phone_number {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Specify exactly one of sim_id or phone_number" })),
        )
            .into_response();
    }

    match Sms::delete_all_by_scope(
        if has_sim_id { query.sim_id.as_deref() } else { None },
        if has_phone_number {
            query.phone_number.as_deref()
        } else {
            None
        },
    )
    .await
    {
        Ok(deleted_count) => Json(json!({
            "deleted": true,
            "deleted_count": deleted_count,
            "sim_id": query.sim_id,
            "phone_number": query.phone_number,
        }))
        .into_response(),
        Err(e) => {
            error!("Failed to bulk delete SMS: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("Failed to bulk delete SMS: {}", e) })),
            )
                .into_response()
        }
    }
}

async fn send_sms(
    State((modem_manager, sse_manager)): State<(ModemManagerRef, Arc<SseManager>)>,
    Json(mut payload): Json<SmsPayload>,
) -> impl IntoResponse {
    // Resolve the sim_id: use sim_id directly, or look it up from phone_number.
    let sim_id = match payload.sim_id.clone() {
        Some(id) => id,
        None => match payload.phone_number.as_deref() {
            Some(phone) => match modem_manager.find_sim_id_by_phone_number(phone).await {
                Some(id) => id,
                None => return (
                    StatusCode::NOT_FOUND,
                    format!("No SIM card found with phone number: {}", phone),
                ).into_response(),
            },
            None => return (
                StatusCode::BAD_REQUEST,
                "Either sim_id or phone_number must be provided".to_string(),
            ).into_response(),
        },
    };

    if payload.new {
        payload.contact.find_or_create().await.unwrap();
    }

    match modem_manager
        .send_sms(&sim_id, &payload.contact, &payload.message)
        .await
    {
        Ok((sms_id, contact_id)) => {
            if let Ok(convs) =
                Conversation::query_by_contact_ids(&[contact_id.clone()]).await
            {
                sse_manager.send(convs);
            }
            (
                StatusCode::OK,
                Json(json!({ "sms_id": sms_id, "contact_id": contact_id })),
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Send failed: {}", e),
        )
            .into_response(),
    }
}

async fn get_all_sim_info(
    State(modem_manager): State<ModemManagerRef>,
) -> Response {
    use futures::future::join_all;
    use tokio::time::{timeout, Duration};

    let handler_start = std::time::Instant::now();

    // Self-heal stale runtime lifecycle before taking snapshots used by the
    // dashboard response. This keeps a live port from being shown as
    // "SIM REMOVED" when runtime state drifted out of sync.
    modem_manager.sync_port_runtime_with_live_modems().await;

    fn to_data_error<T, E: ToString>(result: Result<T, E>) -> (Option<T>, Option<String>) {
        match result {
            Ok(data) => (Some(data), None),
            Err(e) => (None, Some(e.to_string())),
        }
    }

    let port_snapshots = modem_manager.get_port_runtime_snapshots().await;
    let manual_restarting_ports = modem_manager.get_manual_restarting_ports().await;
    let identity_revalidating_ports = modem_manager.get_identity_revalidating_ports().await;
    let sim_unreadable_ports = modem_manager.get_sim_unreadable_ports().await;
    log::debug!(
        "[sims/info] snapshots fetched after {}ms",
        handler_start.elapsed().as_millis()
    );
    let modem_futures: Vec<_> = port_snapshots
        .iter()
        .filter(|snapshot| {
            snapshot.active_sim_id.is_some()
                && !identity_revalidating_ports.contains(&snapshot.com_port)
                && !manual_restarting_ports.contains(&snapshot.com_port)
        })
        .map(|snapshot| {
            let sim_id = snapshot.active_sim_id.clone().unwrap_or_default();
            let com_port = snapshot.com_port.clone();
            let baud_rate = snapshot.baud_rate;
            let modem_manager = modem_manager.clone();
            async move {
                log::debug!("Getting SIM details for: {} on {}", sim_id, com_port);
                let port_start = std::time::Instant::now();

                // Skip AT queries entirely while the port is in eSIM-management mode:
                // normal AT commands (CSQ/CREG/COPS/etc.) can't succeed there, and would
                // otherwise each block for the full 5s timeout, stalling this endpoint
                // (and every page that calls it) for as long as any port has an eSIM
                // session open.
                let (esim_active, voice_busy) = match modem_manager.get_modem_by_com_port(&com_port).await {
                    Some(modem) => (modem.is_esim_mode().await, modem.voice_otp_call_id.lock().await.is_some()),
                    None => (false, false),
                };

                fn skip<T>() -> Result<anyhow::Result<T>, tokio::time::error::Elapsed> {
                    Ok(Err(anyhow::anyhow!("eSIM session active")))
                }
                fn busy<T>() -> Result<anyhow::Result<T>, tokio::time::error::Elapsed> {
                    Ok(Err(anyhow::anyhow!("Port busy with voice call")))
                }

                    let (
                    signal_result,
                    network_result,
                    operator_result,
                    model_result,
                    sms_center_result,
                    sim_status_result,
                    memory_status_result,
                    imei_result,
                ) = if voice_busy {
                    (
                        busy::<Option<crate::modem::types::SignalQuality>>(),
                        busy::<Option<crate::modem::types::NetworkRegistrationStatus>>(),
                        busy::<Option<crate::modem::types::OperatorInfo>>(),
                        busy::<Option<crate::modem::types::ModemInfo>>(),
                        busy::<Option<String>>(),
                        busy::<Option<String>>(),
                        busy::<Option<String>>(),
                        busy::<Option<String>>(),
                    )
                } else if esim_active {
                    (
                        skip::<Option<crate::modem::types::SignalQuality>>(),
                        skip::<Option<crate::modem::types::NetworkRegistrationStatus>>(),
                        skip::<Option<crate::modem::types::OperatorInfo>>(),
                        skip::<Option<crate::modem::types::ModemInfo>>(),
                        skip::<Option<String>>(),
                        skip::<Option<String>>(),
                        skip::<Option<String>>(),
                        skip::<Option<String>>(),
                    )
                } else {
                    // Rollback to full live SIM info reads for dashboard fields,
                    // while keeping per-field timeouts to avoid long request stalls.
                    const LIVE_STATUS_TIMEOUT: Duration = Duration::from_millis(900);
                    let signal_future = timeout(
                        LIVE_STATUS_TIMEOUT,
                        modem_manager.get_signal_quality(&sim_id),
                    );
                    let network_future = timeout(
                        LIVE_STATUS_TIMEOUT,
                        modem_manager.check_network_registration(&sim_id),
                    );
                    let operator_future = timeout(
                        LIVE_STATUS_TIMEOUT,
                        modem_manager.check_operator(&sim_id),
                    );
                    let sim_status_future = timeout(
                        LIVE_STATUS_TIMEOUT,
                        modem_manager.get_sim_status(&sim_id),
                    );
                    let model_future = timeout(
                        LIVE_STATUS_TIMEOUT,
                        modem_manager.get_modem_model(&sim_id),
                    );
                    let sms_center_future = timeout(
                        LIVE_STATUS_TIMEOUT,
                        modem_manager.get_sms_center(&sim_id),
                    );
                    let memory_status_future = timeout(
                        LIVE_STATUS_TIMEOUT,
                        modem_manager.get_memory_status(&sim_id),
                    );
                    let imei_future = timeout(
                        LIVE_STATUS_TIMEOUT,
                        modem_manager.get_imei(&sim_id),
                    );

                    tokio::join!(
                        signal_future,
                        network_future,
                        operator_future,
                        model_future,
                        sms_center_future,
                        sim_status_future,
                        memory_status_future,
                        imei_future
                    )
                };

                let (signal_data, signal_error) = to_data_error(
                    signal_result
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("Signal quality timeout"))),
                );
                let (network_data, network_error) = to_data_error(
                    network_result
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("Network registration timeout"))),
                );
                let (operator_data, operator_error) = to_data_error(
                    operator_result
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("Operator info timeout"))),
                );
                let (model_data, model_error) = to_data_error(
                    model_result.unwrap_or_else(|_| Err(anyhow::anyhow!("Model info timeout"))),
                );
                let (sms_center_data, sms_center_error) = to_data_error(
                    sms_center_result
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("SMS center timeout"))),
                );
                let (sim_status_data, sim_status_error) = to_data_error(
                    sim_status_result
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("SIM status timeout"))),
                );
                let (memory_status_data, memory_status_error) = to_data_error(
                    memory_status_result
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("Memory status timeout"))),
                );
                let (imei_data, _imei_error) = to_data_error(
                    imei_result.unwrap_or_else(|_| Err(anyhow::anyhow!("IMEI timeout"))),
                );

                let sim_data = modem_manager.get_sim_card_cached(&sim_id).await;

                let elapsed_ms = port_start.elapsed().as_millis();
                if elapsed_ms > 500 {
                    log::warn!(
                        "[sims/info][{}][{}] slow: {}ms esim_active={} errs: signal={:?} network={:?} operator={:?} model={:?} sms_center={:?} sim_status={:?} memory_status={:?}",
                        com_port, sim_id, elapsed_ms, esim_active,
                        signal_error, network_error, operator_error, model_error,
                        sms_center_error, sim_status_error, memory_status_error
                    );
                } else {
                    log::debug!("All AT commands completed for {} in {}ms", sim_id, elapsed_ms);
                }

                (
                    sim_id,
                    com_port,
                    baud_rate,
                    signal_data,
                    signal_error,
                    network_data,
                    network_error,
                    operator_data,
                    operator_error,
                    model_data,
                    model_error,
                    sim_data,
                    sms_center_data,
                    sms_center_error,
                    sim_status_data,
                    sim_status_error,
                    memory_status_data,
                    memory_status_error,
                    imei_data,
                )
            }
        })
        .collect();

    let modem_results = join_all(modem_futures).await;
    log::debug!(
        "[sims/info] join_all completed after {}ms",
        handler_start.elapsed().as_millis()
    );

    // 构建响应数据
    // Last good row per port, reused when a busy port's live AT queries time out.
    static LAST_GOOD_ROWS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, (std::time::Instant, String, serde_json::Value)>>> =
        std::sync::LazyLock::new(Default::default);
    const LAST_GOOD_MAX_AGE: Duration = Duration::from_secs(120);
    let mut details = Vec::new();
    const STATUS_TRACE_PORTS: [&str; 3] = ["COM91", "COM92", "COM96"];
    for (
        sim_id,
        com_port,
        baud_rate,
        signal_data,
        _signal_error,
        network_data,
        _network_error,
        operator_data,
        _operator_error,
        model_data,
        _model_error,
        sim_data,
        sms_center_data,
        _sms_center_error,
        sim_status_data,
        sim_status_error,
        memory_status_data,
        _memory_status_error,
        imei_data,
    ) in modem_results
    {
        let (sim_data, _sim_error): (Option<SimCard>, Option<String>) = (sim_data, None);

        let sim_status_value = sim_status_data.flatten();
        // SIM presence is defined only by CPIN READY.
        let cpin_ready = sim_status_value
            .as_deref()
            .map(|v| v.trim().eq_ignore_ascii_case("READY"))
            .unwrap_or(false);
        let has_sim = cpin_ready && !sim_id.starts_with("fallback_sim_");
        let json_sim_id: Option<&str> = if has_sim { Some(&sim_id) } else { None };
        let available = has_sim;

        // Get the SIM card effective alias for display
        let _display_name = if let Some(ref sim) = sim_data {
            sim.get_effective_alias()
        } else {
            format!("SIM {}", sim_id)
        };

        let phone_number = sim_data.as_ref().and_then(|s| s.phone_number.clone());
        let resolved_sim_status = resolve_sim_status(
            sim_status_value.clone(),
            has_sim,
            available,
            imei_data.is_some(),
        );

        if STATUS_TRACE_PORTS.contains(&com_port.as_str()) {
            log::debug!(
                "[sims/info][trace][active] port={} sim_id={} cpin_raw={:?} cpin_ready={} has_sim={} available={} imei_present={} resolved_status={:?}",
                com_port,
                sim_id,
                sim_status_value,
                cpin_ready,
                has_sim,
                available,
                imei_data.is_some(),
                resolved_sim_status
            );
        }

        let live_signal = signal_data.is_some();
        details.push(json!({
            "available": available,
            "sim_id": json_sim_id,
            "has_sim": has_sim,
            "name": if has_sim { Some(sim_id.clone()) } else { None },
            "com_port": com_port,
            "baud_rate": baud_rate,
            "signal_quality": if has_sim { signal_data } else { None },
            "network_registration": if has_sim { network_data } else { None },
            "operator_info": if has_sim { operator_data } else { None },
            "model_info": model_data,
            "imei": imei_data,
            "sms_center": if has_sim { sms_center_data.as_ref().and_then(|s| s.as_ref()).map(|s| decode_sms_center(s)) } else { None },
            "sim_status": resolved_sim_status,
            "memory_status": if has_sim { memory_status_data.as_ref().and_then(|s| s.as_ref()).map(|s| format_memory_status(s)) } else { None },
            "phone_number": if has_sim { phone_number } else { None }
        }));
        let port_busy = sim_status_error.as_deref().is_some_and(|error| {
            error.contains("timeout") || error.contains("busy")
                || crate::modem::core::Modem::is_sim_busy_error(&std::io::Error::other(error.to_string()))
        });
        let absence_suspected = match modem_manager.get_modem_by_com_port(&com_port).await {
            Some(modem) => modem.sim_absence_suspected.load(std::sync::atomic::Ordering::SeqCst),
            None => false,
        };
        let mut last_good = LAST_GOOD_ROWS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if has_sim && live_signal {
            last_good.insert(com_port.clone(), (std::time::Instant::now(), sim_id.clone(), details.last().unwrap().clone()));
        } else if absence_suspected || (!has_sim && !port_busy) {
            last_good.remove(&com_port);
        } else if port_busy {
            if let Some((saved_at, saved_sim, row)) = last_good.get(&com_port) {
                if *saved_sim == sim_id && saved_at.elapsed() < LAST_GOOD_MAX_AGE {
                    *details.last_mut().unwrap() = row.clone();
                }
            }
        }
    }

    let active_ports: std::collections::HashSet<String> = details
        .iter()
        .filter_map(|entry| entry["com_port"].as_str().map(str::to_owned))
        .collect();
    for snapshot in port_snapshots {
        if active_ports.contains(&snapshot.com_port) {
            continue;
        }

        let has_historical_sim = snapshot.last_sim_id.is_some();
        let absence_suspected = match modem_manager.get_modem_by_com_port(&snapshot.com_port).await {
            Some(modem) => modem.sim_absence_suspected.load(std::sync::atomic::Ordering::SeqCst),
            None => false,
        };
        if absence_suspected {
            LAST_GOOD_ROWS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&snapshot.com_port);
        }
        if identity_revalidating_ports.contains(&snapshot.com_port)
            && !manual_restarting_ports.contains(&snapshot.com_port)
            && !sim_unreadable_ports.contains(&snapshot.com_port)
        {
            let known_sim = snapshot.active_sim_id.as_ref().or(snapshot.last_sim_id.as_ref());
            let reused = LAST_GOOD_ROWS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&snapshot.com_port)
                .filter(|(saved_at, saved_sim, _)| Some(saved_sim) == known_sim && saved_at.elapsed() < LAST_GOOD_MAX_AGE)
                .map(|(_, _, row)| row.clone());
            if let Some(row) = reused {
                details.push(row);
                continue;
            }
        }
        let available = snapshot.active_sim_id.is_some()
            && !manual_restarting_ports.contains(&snapshot.com_port)
            && !identity_revalidating_ports.contains(&snapshot.com_port)
            && matches!(snapshot.lifecycle, crate::modem::manager::PortLifecycle::Active);
        let reconnecting = manual_restarting_ports.contains(&snapshot.com_port)
            || identity_revalidating_ports.contains(&snapshot.com_port)
            || matches!(
                snapshot.lifecycle,
                crate::modem::manager::PortLifecycle::Probing
            );
        let fallback_status = if reconnecting {
            Some("RECONNECTING".to_string())
        } else if !available {
            Some(resolve_runtime_fallback_status(
                snapshot.module_connected,
                has_historical_sim,
                snapshot.last_imei.is_some(),
            ))
        } else {
            resolve_sim_status(
                None,
                snapshot.active_sim_id.is_some(),
                available,
                snapshot.last_imei.is_some(),
            )
        };

        if STATUS_TRACE_PORTS.contains(&snapshot.com_port.as_str()) {
            log::debug!(
                "[sims/info][trace][fallback] port={} lifecycle={:?} has_active_sim={} has_last_sim={} module_connected={} imei_present={} available={} resolved_status={:?}",
                snapshot.com_port,
                snapshot.lifecycle,
                snapshot.active_sim_id.is_some(),
                has_historical_sim,
                snapshot.module_connected,
                snapshot.last_imei.is_some(),
                available,
                fallback_status
            );
        }

        details.push(json!({
            "available": available,
            "sim_id": if available { snapshot.active_sim_id.clone() } else { snapshot.last_sim_id.clone() },
            "has_sim": available,
            "name": if available { snapshot.active_sim_id.clone() } else { snapshot.last_sim_id.clone() },
            "com_port": snapshot.com_port,
            "baud_rate": snapshot.baud_rate,
            "signal_quality": null,
            "network_registration": null,
            "operator_info": null,
            "model_info": null,
            "imei": if available { Option::<String>::None } else { snapshot.last_imei.clone() },
            "sms_center": null,
            "sim_status": fallback_status,
            "memory_status": null,
            "phone_number": null
        }));
    }

    #[cfg(not(feature = "mock-data"))]
    add_machine_labels(&modem_manager, &mut details).await;

    // Sort by COM port number (COM1, COM2, ..., COM10, COM11, ...)
    details.sort_by_key(|entry| {
        entry["com_port"]
            .as_str()
            .unwrap_or("")
            .trim_start_matches(|c: char| !c.is_ascii_digit())
            .parse::<u32>()
            .unwrap_or(u32::MAX)
    });

    log::debug!(
        "[sims/info] handler total {}ms",
        handler_start.elapsed().as_millis()
    );
    (StatusCode::OK, Json(details)).into_response()
}

/// Add machine-type fields for eSIM and Multi-SIM ports; normal ports are left untouched.
#[cfg(not(feature = "mock-data"))]
async fn add_machine_labels(modem_manager: &ModemManagerRef, details: &mut [serde_json::Value]) {
    use crate::esim::{normalize_iccid, profile_display_name, profile_row_is_enabled};

    let hardware = match crate::db::get_port_hardware_map().await {
        Ok(map) => map,
        Err(e) => {
            log::warn!("[sims/info] failed to load port hardware: {}", e);
            return;
        }
    };
    if !hardware
        .values()
        .any(|h| matches!(h.machine_type.as_str(), "esim" | "msim"))
    {
        return;
    }
    let mut profiles: std::collections::HashMap<String, Vec<crate::db::EsimProfileRow>> =
        std::collections::HashMap::new();
    for row in crate::db::get_all_esim_profiles().await.unwrap_or_default() {
        profiles.entry(row.com_port.clone()).or_default().push(row);
    }

    for entry in details.iter_mut() {
        let Some(com_port) = entry["com_port"].as_str().map(str::to_owned) else {
            continue;
        };
        let Some(hw) = hardware.get(&com_port) else {
            continue;
        };
        // Only a module answering on this port now names the type: a copied database still held
        // "esim" for every port of another machine (12-31: every COM showed an eSIM label).
        let Some(modem) = modem_manager.get_modem_by_com_port(&com_port).await else {
            continue;
        };
        let live_type = *modem.machine_type.read().await;
        let machine_type = live_type.map(|kind| kind.as_str()).unwrap_or(hw.machine_type.as_str());
        match machine_type {
            "esim" => {
                let esim_mode = modem.is_esim_mode().await;
                let rows = profiles.get(&com_port).map(Vec::as_slice).unwrap_or(&[]);
                let current = entry["sim_id"].as_str().map(normalize_iccid);
                let active = current
                    .and_then(|id| rows.iter().find(|r| normalize_iccid(&r.iccid) == id))
                    .or_else(|| rows.iter().find(|r| profile_row_is_enabled(r)));
                entry["machine_type"] = json!("esim");
                entry["esim_mode"] = json!(esim_mode);
                entry["esim_active_iccid"] = json!(active.map(|r| r.iccid.clone()));
                entry["esim_active_nickname"] = json!(active.map(profile_display_name));
            }
            "msim" => {
                entry["machine_type"] = json!("msim");
                entry["msim_active_slot"] = json!(hw.active_slot);
            }
            _ => {}
        }
    }
}

#[derive(Deserialize)]
struct AtCommandRequest {
    command: String,
}

#[derive(Deserialize)]
struct ForceRegisterRequest {
    sim_ids: Vec<String>,
}

#[derive(Deserialize)]
struct RestartPortsRequest {
    com_ports: Vec<String>,
}

async fn restart_status(State(mm): State<ModemManagerRef>) -> Response {
    Json(json!(mm.get_restart_statuses().await)).into_response()
}

async fn restart_ports(
    State(state): State<RestartPortsState>,
    Json(request): Json<RestartPortsRequest>,
) -> Response {
    if request.com_ports.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "com_ports is required"})),
        )
            .into_response();
    }

    let configured: HashMap<String, String> = state
        .mm
        .configured_ports()
        .into_iter()
        .map(|(port, _)| (port.to_ascii_uppercase(), port))
        .collect();
    let mut seen = HashSet::new();
    let mut accepted = Vec::new();
    let mut rejected = Vec::new();
    let busy_ports = {
        let task = get_phone_number_task().read().await;
        if task.running { task.busy_ports.clone() } else { HashSet::new() }
    };

    for requested in request.com_ports {
        let normalized = requested.trim().to_ascii_uppercase();
        if normalized.is_empty() || !seen.insert(normalized.clone()) {
            continue;
        }

        let Some(com_port) = configured.get(&normalized).cloned() else {
            rejected.push(json!({
                "com_port": requested,
                "success": false,
                "message": "Unknown configured COM port",
            }));
            continue;
        };
        let block = if busy_ports.contains(&com_port.to_ascii_uppercase()) {
            Some("该端口正在取号（USSD/短信），请先停止取号任务".to_string())
        } else {
            state.mm.restart_block_reason(&com_port).await
        };
        if let Some(reason) = block {
            log::warn!("[manual-restart {}] rejected: {}", com_port, reason);
            rejected.push(json!({
                "com_port": com_port,
                "success": false,
                "message": reason,
            }));
            continue;
        }

        accepted.push(json!({
            "com_port": com_port,
            "success": true,
            "message": "Restart accepted",
        }));

        state.mm.manual_restarting_ports_insert(&com_port).await;
        let mm = state.mm.clone();
        let sse = state.sse.clone();
        let transcribe_cfg = state.transcribe_cfg.clone();
        tokio::spawn(mm.manual_restart_port(com_port, sse, transcribe_cfg));
    }

    let accepted_count = accepted.len();
    let rejected_count = rejected.len();
    (StatusCode::ACCEPTED, Json(json!({
        "accepted": accepted,
        "rejected": rejected,
        "accepted_count": accepted_count,
        "rejected_count": rejected_count,
    })))
        .into_response()
}

/// Force network registration sequence immediately, then start an immediate
/// background recovery check per selected SIM.
async fn force_register_sims(
    State(modem_manager): State<ModemManagerRef>,
    Json(request): Json<ForceRegisterRequest>,
) -> Response {
    use futures::stream::{FuturesUnordered, StreamExt};

    if request.sim_ids.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "sim_ids is required"})),
        )
            .into_response();
    }

    let mut futs = FuturesUnordered::new();
    for sim_id in request.sim_ids.clone() {
        let mm = modem_manager.clone();
        futs.push(async move {
            let com_port = mm.get_modem(&sim_id).await.map(|m| m.com_port.clone());
            let result = mm.force_register(&sim_id).await;
            (sim_id, com_port, result)
        });
    }

    let mut results = Vec::new();
    while let Some((sim_id, com_port, result)) = futs.next().await {
        results.push(json!({
            "sim_id": sim_id,
            "com_port": com_port,
            "success": result.is_ok(),
            "message": match &result {
                Ok(()) => "OK (immediate recovery started)".to_string(),
                Err(e) => e.clone(),
            },
        }));
    }

    (StatusCode::OK, Json(json!({ "results": results }))).into_response()
}

async fn re_register_sims(
    State(modem_manager): State<ModemManagerRef>,
    Json(request): Json<ForceRegisterRequest>,
) -> Response {
    use futures::stream::{FuturesUnordered, StreamExt};

    if request.sim_ids.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "sim_ids is required"})),
        )
            .into_response();
    }

    let mut futs = FuturesUnordered::new();
    for sim_id in request.sim_ids.clone() {
        let mm = modem_manager.clone();
        futs.push(async move {
            let com_port = mm.get_modem(&sim_id).await.map(|m| m.com_port.clone());
            let result = mm.re_register(&sim_id).await;
            (sim_id, com_port, result)
        });
    }

    let mut results = Vec::new();
    while let Some((sim_id, com_port, result)) = futs.next().await {
        results.push(json!({
            "sim_id": sim_id,
            "com_port": com_port,
            "success": result.is_ok(),
            "message": match &result {
                Ok(()) => "OK".to_string(),
                Err(e) => e.clone(),
            }
        }));
    }

    results = results
        .into_iter()
        .map(|item| item)
        .collect();

    (StatusCode::OK, Json(json!({"results": results}))).into_response()
}

async fn send_at_command_handler(
    Path(com_port): Path<String>,
    State(modem_manager): State<ModemManagerRef>,
    Json(body): Json<AtCommandRequest>,
) -> Response {
    match modem_manager.send_at_command(&com_port, &body.command).await {
        Ok(response) => (StatusCode::OK, Json(json!({"response": response}))).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

async fn refresh_sim_sms(
    Path(sim_id): Path<String>,
    State(modem_manager): State<ModemManagerRef>,
) -> Response {
    match modem_manager
        .read_sms_sync_insert(&sim_id, SmsType::RecUnread)
        .await
    {
        Ok(_) => (StatusCode::OK).into_response(),
        Err(err) => (StatusCode::BAD_GATEWAY, err.to_string()).into_response(),
    }
}

async fn check() -> impl IntoResponse {
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
struct PhoneNumberImportEntry {
    iccid: String,
    msisdn: String,
}

#[derive(Deserialize)]
struct PhoneNumberImportRequest {
    entries: Vec<PhoneNumberImportEntry>,
}

#[derive(Deserialize)]
struct PhoneNumberUssdRequest {
    code: String,
    /// Empty means every port without a number.
    #[serde(default)]
    com_ports: Vec<String>,
    /// Repeat rounds until the selected ports have numbers.
    #[serde(default)]
    auto: bool,
}

fn get_phone_number_task() -> &'static TaskHandle {
    PHONE_NUMBER_TASK.get_or_init(new_task_handle)
}

#[derive(Serialize)]
struct BarcodeScanEntry {
    iccid: String,
    msisdn: String,
}

#[derive(Debug, Deserialize)]
struct BarcodeSubmitRequest {
    iccid: String,
    msisdn: String,
}

#[derive(Serialize)]
struct BarcodeInvalidLine {
    line_no: usize,
    raw: String,
    reason: String,
}

#[derive(Serialize)]
struct BarcodeScanResponse {
    source_file: String,
    total_lines: usize,
    valid_count: usize,
    invalid_count: usize,
    entries: Vec<BarcodeScanEntry>,
    invalid_lines: Vec<BarcodeInvalidLine>,
}

fn resolve_barcode_output_file(configured: Option<&str>) -> PathBuf {
    if let Some(path) = configured {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }

    let candidates = [
        PathBuf::from("../bar_code/dist/号码.txt"),
        PathBuf::from("../bar_code/号码.txt"),
        PathBuf::from("./号码.txt"),
    ];

    candidates
        .into_iter()
        .find(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("../bar_code/dist/号码.txt"))
}

fn resolve_barcode_launcher_file(configured: Option<&str>) -> PathBuf {
    if let Some(path) = configured {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }

    let candidates = [
        PathBuf::from("../bar_code/dist/扫码枪录入程序.exe"),
        PathBuf::from("../bar_code/扫码枪录入程序.exe"),
        PathBuf::from("./扫码枪录入程序.exe"),
    ];

    candidates
        .into_iter()
        .find(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("../bar_code/dist/扫码枪录入程序.exe"))
}

fn normalize_msisdn(raw: &str) -> String {
    let digits: String = raw.trim().chars().filter(|c| c.is_ascii_digit()).collect();
    digits.trim_start_matches('0').to_string()
}

fn normalize_iccid(raw: &str) -> String {
    raw.chars().filter(|c| c.is_ascii_digit()).collect()
}

fn validate_barcode_pair(iccid: &str, msisdn: &str) -> Result<(), String> {
    if !iccid.starts_with("8944") || iccid.len() != 20 {
        return Err("Invalid ICCID".to_string());
    }

    if msisdn.is_empty() {
        return Err("Invalid MSISDN".to_string());
    }

    Ok(())
}

async fn phone_numbers_barcode_submit(Json(payload): Json<BarcodeSubmitRequest>) -> Response {
    let iccid = normalize_iccid(&payload.iccid);
    let msisdn = normalize_msisdn(&payload.msisdn);

    if let Err(err) = validate_barcode_pair(&iccid, &msisdn) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": err}))).into_response();
    }

    match BarcodeScan::upsert(&iccid, &msisdn).await {
        Ok(()) => (StatusCode::OK, Json(json!({"status": "saved"}))).into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": format!("Failed to save barcode scan: {}", e)})),
        )
            .into_response(),
    }
}

async fn phone_numbers_barcode_scan(State(state): State<BarcodeState>) -> Response {
    let output_path = resolve_barcode_output_file(state.output_file.as_deref());
    let source_file = output_path.to_string_lossy().to_string();

    if !output_path.exists() {
        let response = BarcodeScanResponse {
            source_file,
            total_lines: 0,
            valid_count: 0,
            invalid_count: 0,
            entries: Vec::new(),
            invalid_lines: Vec::new(),
        };
        return (StatusCode::OK, Json(response)).into_response();
    }

    let bytes = match tokio::fs::read(&output_path).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error": format!("Failed to read barcode output file: {}", e)})),
            )
                .into_response();
        }
    };

    let content = match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).to_string(),
    };

    let mut entries = Vec::new();
    let mut invalid_lines = Vec::new();
    let mut seen = HashSet::<(String, String)>::new();
    let mut total_lines = 0usize;

    for (idx, line) in content.lines().enumerate() {
        let raw = line.trim();
        if raw.is_empty() {
            continue;
        }
        total_lines += 1;

        let mut parts = raw.splitn(2, ',').map(|s| s.trim());
        let iccid_raw = parts.next().unwrap_or_default();
        let msisdn_raw = parts.next().unwrap_or_default();

        if iccid_raw.is_empty() || msisdn_raw.is_empty() {
            invalid_lines.push(BarcodeInvalidLine {
                line_no: idx + 1,
                raw: raw.to_string(),
                reason: "Expected format ICCID,MSISDN".to_string(),
            });
            continue;
        }

        let iccid = normalize_iccid(iccid_raw);
        let msisdn = normalize_msisdn(msisdn_raw);

        if let Err(reason) = validate_barcode_pair(&iccid, &msisdn) {
            invalid_lines.push(BarcodeInvalidLine {
                line_no: idx + 1,
                raw: raw.to_string(),
                reason,
            });
            continue;
        }

        if seen.insert((iccid.clone(), msisdn.clone())) {
            entries.push(BarcodeScanEntry { iccid, msisdn });
        }
    }

    let response = BarcodeScanResponse {
        source_file,
        total_lines,
        valid_count: entries.len(),
        invalid_count: invalid_lines.len(),
        entries,
        invalid_lines,
    };

    (StatusCode::OK, Json(response)).into_response()
}

async fn phone_numbers_barcode_scans_list() -> Response {
    match BarcodeScan::list_unimported().await {
        Ok(rows) => (StatusCode::OK, Json(rows)).into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": format!("Failed to load barcode scans: {}", e)})),
        )
            .into_response(),
    }
}

async fn phone_numbers_barcode_scans_clear() -> Response {
    match BarcodeScan::delete_all().await {
        Ok(()) => (StatusCode::OK, Json(json!({"status": "cleared"}))).into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": format!("Failed to clear barcode scans: {}", e)})),
        )
            .into_response(),
    }
}

async fn phone_numbers_barcode_scans_import(State(mm): State<ModemManagerRef>) -> Response {
    let rows = match BarcodeScan::list_unimported().await {
        Ok(rows) => rows,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error": format!("Failed to load barcode scans: {}", e)})),
            )
                .into_response()
        }
    };

    let entries: Vec<(String, String)> = rows
        .iter()
        .map(|row| (row.iccid.clone(), normalize_msisdn(&row.msisdn)))
        .collect();
    let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();

    if entries.is_empty() {
        return (StatusCode::OK, Json(json!({"status": "empty"}))).into_response();
    }

    match BarcodeScan::mark_imported(&ids).await {
        Ok(()) => {
            let task = get_phone_number_task().clone();
            tokio::spawn(import_phone_numbers(mm, task, entries));
            (StatusCode::ACCEPTED, Json(json!({"status": "started", "count": ids.len()}))).into_response()
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": format!("Failed to mark barcode scans imported: {}", e)})),
        )
            .into_response(),
    }
}

async fn phone_numbers_barcode_launch(State(state): State<BarcodeState>) -> Response {
    let launcher_path = resolve_barcode_launcher_file(state.launcher_path.as_deref());
    let launcher_str = launcher_path.to_string_lossy().to_string();

    if !launcher_path.exists() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("Barcode scanner executable not found: {}", launcher_str)})),
        )
            .into_response();
    }

    match std::process::Command::new(&launcher_path).spawn() {
        Ok(child) => (
            StatusCode::OK,
            Json(json!({"message": "Barcode scanner launched", "pid": child.id(), "path": launcher_str})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": format!("Failed to launch barcode scanner: {}", e)})),
        )
            .into_response(),
    }
}

async fn phone_numbers_barcode_run(State(state): State<BarcodeState>) -> Response {
    let launcher_path = resolve_barcode_launcher_file(state.launcher_path.as_deref());
    let launcher_str = launcher_path.to_string_lossy().to_string();

    if !launcher_path.exists() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("Barcode scanner executable not found: {}", launcher_str)})),
        )
            .into_response();
    }

    let mut child = match std::process::Command::new(&launcher_path).spawn() {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error": format!("Failed to launch barcode scanner: {}", e)})),
            )
                .into_response();
        }
    };

    let pid = child.id();
    let wait_result = tokio::task::spawn_blocking(move || child.wait()).await;
    match wait_result {
        Ok(Ok(_status)) => {
            let scan_resp = phone_numbers_barcode_scan(State(state)).await;
            let mut response = scan_resp.into_response();
            response
                .headers_mut()
                .insert("x-barcode-scanner-pid", header::HeaderValue::from_str(&pid.to_string()).unwrap_or(header::HeaderValue::from_static("0")));
            response
        }
        Ok(Err(e)) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": format!("Barcode scanner process wait failed: {}", e)})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": format!("Barcode scanner task join failed: {}", e)})),
        )
            .into_response(),
    }
}

async fn phone_numbers_import(
    State(mm): State<ModemManagerRef>,
    Json(payload): Json<PhoneNumberImportRequest>,
) -> Response {
    let entries: Vec<(String, String)> = payload
        .entries
        .into_iter()
        .map(|e| (e.iccid, normalize_msisdn(&e.msisdn)))
        .collect();

    let task = get_phone_number_task().clone();
    tokio::spawn(import_phone_numbers(mm, task, entries));

    (StatusCode::ACCEPTED, Json(json!({"status": "started"}))).into_response()
}

async fn phone_numbers_call_exchange(State(mm): State<ModemManagerRef>) -> Response {
    let task = get_phone_number_task().clone();
    tokio::spawn(call_exchange(mm, task));
    (StatusCode::ACCEPTED, Json(json!({"status": "started"}))).into_response()
}

async fn phone_numbers_sms_exchange(State(mm): State<ModemManagerRef>) -> Response {
    let task = get_phone_number_task().clone();
    tokio::spawn(sms_exchange(mm, task));
    (StatusCode::ACCEPTED, Json(json!({"status": "started"}))).into_response()
}

async fn phone_numbers_ussd(
    State(mm): State<ModemManagerRef>,
    Json(payload): Json<PhoneNumberUssdRequest>,
) -> Response {
    let task = get_phone_number_task().clone();
    let code = payload.code.trim().to_string();
    if code.is_empty() || code.len() > 32 || !code.chars().all(|c| c.is_ascii_digit() || matches!(c, '*' | '#' | '+')) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "USSD code may only contain digits, *, # and +"}))).into_response();
    }
    if !claim_phone_number_task(&task, "ussd").await {
        return (StatusCode::CONFLICT, Json(json!({"error": "Another phone-number task is running"}))).into_response();
    }
    if payload.auto && payload.com_ports.is_empty() {
        save_ussd_auto(true, &code).await;
    }
    tokio::spawn(ussd_batch(mm, task, code, payload.com_ports, payload.auto));
    (StatusCode::ACCEPTED, Json(json!({"status": "started"}))).into_response()
}

/// Auto USSD over all ports survives restarts until the operator stops it.
const USSD_AUTO_SETTING: &str = "ussd_auto";
static USSD_AUTO_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

async fn save_ussd_auto(enabled: bool, code: &str) {
    USSD_AUTO_ACTIVE.store(enabled, std::sync::atomic::Ordering::SeqCst);
    let value = json!({ "enabled": enabled, "code": code }).to_string();
    if let Err(error) = crate::db::AppSetting::set(USSD_AUTO_SETTING, Some(&value)).await {
        log::warn!("[ussd] cannot save the auto USSD setting: {}", error);
    }
}

/// Starts auto USSD (default `*#100#`) once the ports are up, unless the operator stopped it
/// last time, so new SIMs get their number without opening the USSD page.
pub async fn start_ussd_auto_on_launch(mm: ModemManagerRef) {
    let saved: serde_json::Value = crate::db::AppSetting::get(USSD_AUTO_SETTING).await.ok().flatten()
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_else(|| json!({ "enabled": true, "code": "*#100#" }));
    if !saved["enabled"].as_bool().unwrap_or(true) {
        log::info!("[ussd] auto USSD was stopped by the operator; not starting it");
        return;
    }
    let code = saved["code"].as_str().unwrap_or("*#100#").to_string();
    while !mm.is_initialization_complete().await {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    let task = get_phone_number_task().clone();
    if !claim_phone_number_task(&task, "ussd").await {
        log::info!("[ussd] another phone-number task is running; auto USSD not started");
        return;
    }
    USSD_AUTO_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
    log::info!("[ussd] auto USSD {} started at launch", code);
    ussd_batch(mm, task, code, Vec::new(), true).await;
}

async fn phone_numbers_cancel() -> Response {
    let mut task = get_phone_number_task().write().await;
    if task.running {
        task.cancel_requested = true;
        task.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        task.current = "正在停止：等待进行中的端口完成并恢复网络".to_string();
        if task.task_type == "ussd" && USSD_AUTO_ACTIVE.load(std::sync::atomic::Ordering::SeqCst) {
            drop(task);
            save_ussd_auto(false, "*#100#").await;
        }
    }
    (StatusCode::OK, Json(json!({"status": "stopping"}))).into_response()
}

async fn phone_numbers_free_sms(State(mm): State<ModemManagerRef>) -> Response {
    let task = get_phone_number_task().clone();
    if !claim_phone_number_task(&task, "free_sms").await {
        return (StatusCode::CONFLICT, Json(json!({"error": "Another phone-number task is running"}))).into_response();
    }
    tokio::spawn(crate::phone_number::free_sms_batch(mm, task));
    (StatusCode::ACCEPTED, Json(json!({"status": "started"}))).into_response()
}

async fn claim_phone_number_task(task: &TaskHandle, task_type: &str) -> bool {
    let mut t = task.write().await;
    if t.running {
        return false;
    }
    t.running = true;
    t.cancel_requested = false;
    t.stop.store(false, std::sync::atomic::Ordering::SeqCst);
    t.task_type = task_type.to_string();
    t.done = 0;
    t.total = 0;
    t.results.clear();
    true
}

async fn phone_numbers_status() -> Response {
    let task = get_phone_number_task().read().await;
    let task_clone = PhoneNumberTask {
        running: task.running,
        task_type: task.task_type.clone(),
        total: task.total,
        done: task.done,
        current: task.current.clone(),
        errors: task.errors.clone(),
        results: task.results.clone(),
        cancel_requested: task.cancel_requested,
        stop: task.stop.clone(),
        busy_ports: Default::default(),
    };
    Json(task_clone).into_response()
}

async fn get_contacts() -> Json<Vec<Contact>> {
    let contacts = Contact::query_all().await.unwrap();
    Json(contacts)
}

async fn get_conversation() -> Json<Vec<Conversation>> {
    let conversation = Conversation::query_all().await.unwrap();
    Json(conversation)
}

async fn create_contact(Json(payload): Json<Contact>) -> Response {
    match Contact::insert(&payload).await {
        Ok(id) => (StatusCode::OK, Json(id)).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn delete_contact_by_id(Path(id): Path<String>) -> Response {
    match Contact::delete_by_id(&id).await {
        Ok(true) => (StatusCode::OK).into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, "Contact not found").into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

// ─── Voice call handlers ──────────────────────────────────────────────────────

#[derive(Deserialize)]
struct MakeCallRequest {
    sim_id: String,
    phone: String,
}

#[derive(Deserialize)]
struct SimIdRequest {
    sim_id: String,
}

#[derive(Deserialize)]
struct CallsQuery {
    sim_id: Option<String>,
    #[serde(default = "default_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
}

fn default_limit() -> i64 { 50 }

async fn get_calls(Query(q): Query<CallsQuery>) -> Response {
    let result = match q.sim_id {
        Some(sim_id) => Call::query_by_sim(&sim_id, q.limit).await.map(|v| {
            let total = v.len() as i64;
            json!({ "data": v, "total": total })
        }),
        None => Call::query_all(q.limit, q.offset).await.map(|(v, total)| {
            json!({ "data": v, "total": total })
        }),
    };
    match result {
        Ok(data) => Json(data).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct CallRecordingQuery {
    stage: Option<String>,
}

async fn get_call_recording(Path(id): Path<String>, Query(query): Query<CallRecordingQuery>) -> Response {
    let result = match query.stage.as_deref() {
        None | Some("code") => Call::get_recording(&id).await,
        Some("prompt") => Call::get_prompt_recording(&id).await,
        _ => return (StatusCode::BAD_REQUEST, "Recording stage must be prompt or code").into_response(),
    };
    match result {
        Ok(Some(data)) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, header::HeaderValue::from_static("audio/amr")),
                (header::CONTENT_DISPOSITION, header::HeaderValue::from_str(&format!("attachment; filename=\"{}.amr\"", id))
                    .unwrap_or_else(|_| header::HeaderValue::from_static("attachment"))),
            ],
            data,
        )
            .into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn get_call_transcript(Path(id): Path<String>) -> Response {
    match Call::get_transcript(&id).await {
        Ok(Some(text)) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            text,
        )
            .into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn voice_ready(manager: &ModemManagerRef) -> bool {
    manager.audio_tools_ready().await
        && crate::aliyun_asr::AliyunAsrSettings::load().await.is_ok_and(|aliyun| aliyun.ready())
}

async fn get_voice_otp_settings(State(manager): State<ModemManagerRef>) -> Response {
    match crate::transcribe::VoiceOtpSettings::load().await {
        Ok(settings) => Json(json!({ "settings": settings, "ready": voice_ready(&manager).await })).into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": error.to_string() }))).into_response(),
    }
}

async fn set_voice_otp_settings(
    State(manager): State<ModemManagerRef>,
    Json(settings): Json<crate::transcribe::VoiceOtpSettings>,
) -> Response {
    if let Err(error) = settings.validate() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": error.to_string() }))).into_response();
    }
    if settings.enabled && !manager.audio_tools_ready().await {
        return (StatusCode::CONFLICT, Json(json!({ "error": "ffmpeg is unavailable for converting call audio" }))).into_response();
    }
    if settings.enabled && !crate::aliyun_asr::AliyunAsrSettings::load().await.is_ok_and(|aliyun| aliyun.ready()) {
        return (StatusCode::CONFLICT, Json(json!({ "error": "Configure the Aliyun AppKey and token or AccessKey first" }))).into_response();
    }
    let value = match serde_json::to_string(&settings) {
        Ok(value) => value,
        Err(error) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": error.to_string() }))).into_response(),
    };
    match AppSetting::set("voice_otp_local_settings", Some(&value)).await {
        Ok(()) => Json(json!({ "settings": settings, "ready": voice_ready(&manager).await })).into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": error.to_string() }))).into_response(),
    }
}

async fn get_aliyun_asr_settings() -> Response {
    match crate::aliyun_asr::AliyunAsrSettings::load().await {
        Ok(settings) => Json(json!(settings.public())).into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": error.to_string() }))).into_response(),
    }
}

async fn set_aliyun_asr_settings(Json(update): Json<crate::aliyun_asr::AliyunAsrUpdate>) -> Response {
    match crate::aliyun_asr::AliyunAsrSettings::apply(update).await {
        Ok(settings) => Json(json!(settings.public())).into_response(),
        Err(error) => (StatusCode::BAD_REQUEST, Json(json!({ "error": error.to_string() }))).into_response(),
    }
}

/// Sends one second of generated silence to verify the saved Aliyun credentials.
async fn test_aliyun_asr() -> Response {
    let result = async {
        let settings = crate::aliyun_asr::AliyunAsrSettings::load().await?;
        if !settings.ready() {
            anyhow::bail!("Configure the Aliyun AppKey and token or AccessKey first");
        }
        let rate = settings.sample_rate as usize;
        let mut wav = Vec::with_capacity(44 + rate * 2);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&((36 + rate * 2) as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&(rate as u32).to_le_bytes());
        wav.extend_from_slice(&((rate * 2) as u32).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&((rate * 2) as u32).to_le_bytes());
        wav.resize(44 + rate * 2, 0);
        crate::aliyun_asr::recognize(&settings, wav).await
    }.await;
    match result {
        Ok(text) => Json(json!({ "ok": true, "result": text })).into_response(),
        Err(error) => (StatusCode::BAD_GATEWAY, Json(json!({ "ok": false, "error": format!("{:#}", error) }))).into_response(),
    }
}

async fn cancel_voice_otp(Path(id): Path<String>, State(manager): State<ModemManagerRef>) -> Response {
    match manager.cancel_voice_otp(&id).await {
        Ok(true) => StatusCode::ACCEPTED.into_response(),
        Ok(false) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": error.to_string() }))).into_response(),
    }
}

async fn make_call(State(cs): State<CallState>, Json(body): Json<MakeCallRequest>) -> Response {
    match cs.mm.make_call(&body.sim_id, &body.phone, cs.sse.clone()).await {
        Ok(call_id) => {
            cs.sse.send_call_event(CallEvent {
                event_type: "outbound_call_started".into(),
                sim_id: body.sim_id.clone(),
                call_id: call_id.clone(),
                phone: Some(body.phone.clone()),
                direction: "outbound".into(),
            });
            Json(json!({ "call_id": call_id })).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn answer_call(State(cs): State<CallState>, Json(body): Json<SimIdRequest>) -> Response {
    match cs.mm.answer_call(&body.sim_id, cs.sse.clone()).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn hangup_call(State(cs): State<CallState>, Json(body): Json<SimIdRequest>) -> Response {
    match cs.mm.hangup_call(&body.sim_id).await {
        Ok(Some((call_id, _status))) => {
            cs.sse.send_call_event(CallEvent {
                event_type: "call_ended".into(),
                sim_id: body.sim_id.clone(),
                call_id,
                phone: None,
                direction: "outbound".into(),
            });
            StatusCode::OK.into_response()
        }
        Ok(None) => StatusCode::OK.into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn calls_sse_events(State(sse_manager): State<Arc<SseManager>>) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let rx = sse_manager.subscribe_calls();

    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(event) => {
                    if let Ok(data) = serde_json::to_string(&event) {
                        let sse_event = Event::default().event("call_event").data(data);
                        return Some((Ok::<_, Infallible>(sse_event), rx));
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    error!("Calls SSE receiver lagged by {} messages", n);
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });

    Sse::new(stream).keep_alive(
        axum::response::sse::KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    )
}

async fn static_handler(uri: axum::http::Uri) -> impl IntoResponse {
    let path = uri.path().trim_start_matches('/');

    // Vite fingerprints filenames under assets/, so those can be cached forever.
    // index.html (and the SPA fallback) must always be revalidated, otherwise
    // browsers can keep serving a stale build after a server restart.
    match Asset::get(path) {
        Some(content) => {
            let mime = from_path(path).first_or_octet_stream();
            let cache_control = if path.starts_with("assets/") {
                "public, max-age=31536000, immutable"
            } else {
                "no-cache, must-revalidate"
            };
            Response::builder()
                .header(header::CONTENT_TYPE, mime.as_ref())
                .header(header::CACHE_CONTROL, cache_control)
                .body(content.data.into())
                .unwrap()
        }
        None => {
            if let Some(index) = Asset::get("index.html") {
                Response::builder()
                    .header(header::CONTENT_TYPE, "text/html")
                    .header(header::CACHE_CONTROL, "no-cache, must-revalidate")
                    .body(index.data.into())
                    .unwrap()
            } else {
                (StatusCode::NOT_FOUND, "File not found").into_response()
            }
        }
    }
}

async fn sse_events(
    State(sse_manager): State<Arc<SseManager>>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let rx_stream = tokio_stream::wrappers::BroadcastStream::new(sse_manager.subscribe()).map(
        |msg| match msg {
            Ok(cnversations) => {
                let timestamp = chrono::Utc::now().timestamp_millis();
                Ok(Event::default()
                    .id(timestamp.to_string())
                    .event("conversations")
                    .json_data(&cnversations)
                    .unwrap())
            }
            Err(_) => Ok(Event::default()
                .event("error")
                .comment("Failed to receive broadcast message")),
        },
    );

    Sse::new(rx_stream).keep_alive(
        axum::response::sse::KeepAlive::new()
            .interval(Duration::from_secs(15))
            .event(
                Event::default()
                    .event("keep-alive")
                    .id(chrono::Utc::now().timestamp_millis().to_string()),
            ),
    )
}

async fn get_conversation_unread(Path(id): Path<String>) -> Response {
    match Sms::query_unread_by_contact_id(&id).await {
        Ok(messages) => (StatusCode::OK, Json(messages)).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

// ── MMS routes ──────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct MmsAttachmentPayload {
    filename: String,
    #[serde(default)]
    content_type: Option<String>,
    /// Standard base64-encoded file bytes (no data: URL prefix).
    base64: String,
}

#[derive(Deserialize)]
pub struct CreateMmsPayload {
    sim_id: String,
    to: String,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    attachments: Vec<MmsAttachmentPayload>,
}

#[derive(Deserialize, Debug)]
pub struct MmsQuery {
    #[serde(default = "default_page")]
    page: u32,
    #[serde(default = "default_per_page")]
    per_page: u32,
}

fn default_page() -> u32 {
    1
}
fn default_per_page() -> u32 {
    20
}

#[derive(Serialize)]
pub struct PaginatedMmsResponse {
    data: Vec<crate::db::MmsMessage>,
    total: i64,
    page: u32,
    per_page: u32,
}

/// Enqueue a new MMS send job. The actual AT command exchange happens asynchronously
/// in the background MMS worker — poll GET /api/mms/{id} (or watch SSE) for the result.
async fn create_mms(
    State(modem_manager): State<ModemManagerRef>,
    Json(payload): Json<CreateMmsPayload>,
) -> Response {
    if !modem_manager.get_sim_ids().await.contains(&payload.sim_id) {
        return (
            StatusCode::NOT_FOUND,
            format!("No active modem found for SIM {}", payload.sim_id),
        )
            .into_response();
    }
    if payload.to.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, "`to` must not be empty".to_string()).into_response();
    }

    let mms_id = match crate::db::MmsMessage::insert_queued(
        &payload.sim_id,
        &payload.to,
        payload.subject.as_deref(),
    )
    .await
    {
        Ok(id) => id,
        Err(e) => {
            error!("Failed to enqueue MMS job: {}", e);
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to enqueue MMS: {}", e))
                .into_response();
        }
    };

    for attachment in &payload.attachments {
        use base64::prelude::*;
        let data = match BASE64_STANDARD.decode(&attachment.base64) {
            Ok(d) => d,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    format!("Invalid base64 for attachment {}: {}", attachment.filename, e),
                )
                    .into_response();
            }
        };
        if let Err(e) = crate::db::MmsAttachment::insert(
            &mms_id,
            &attachment.filename,
            attachment.content_type.as_deref(),
            &data,
        )
        .await
        {
            error!("Failed to save MMS attachment: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to save attachment: {}", e),
            )
                .into_response();
        }
    }

    (StatusCode::ACCEPTED, Json(json!({ "id": mms_id, "status": "queued" }))).into_response()
}

async fn get_mms_paginated(Query(query): Query<MmsQuery>) -> Response {
    match crate::db::MmsMessage::query_paginated(query.per_page as i64, ((query.page - 1) * query.per_page) as i64)
        .await
    {
        Ok((data, total)) => Json(PaginatedMmsResponse {
            data,
            total,
            page: query.page,
            per_page: query.per_page,
        })
        .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to list MMS: {}", e)).into_response(),
    }
}

async fn get_mms_detail(Path(id): Path<String>) -> Response {
    let job = match crate::db::MmsMessage::find_by_id(&id).await {
        Ok(Some(job)) => job,
        Ok(None) => return (StatusCode::NOT_FOUND, "MMS job not found".to_string()).into_response(),
        Err(e) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to load MMS: {}", e)).into_response()
        }
    };
    let attachments = crate::db::MmsAttachment::list_meta(&id).await.unwrap_or_default();
    Json(json!({ "job": job, "attachments": attachments })).into_response()
}

#[derive(Deserialize)]
struct MmsSimQuery {
    sim_id: String,
}

/// Deletes a sent/failed MMS job, or cancels a queued one. A job being sent answers 409.
async fn delete_mms(Path(id): Path<String>) -> Response {
    match crate::db::MmsMessage::delete(&id).await {
        Ok(Some(status)) if status == "sending" => (StatusCode::CONFLICT,
            Json(json!({ "error": "The MMS is being sent; delete it after it finishes", "id": id }))).into_response(),
        Ok(Some(status)) => Json(json!({ "deleted": true, "id": id, "previous_status": status })).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, Json(json!({ "error": "MMS job not found" }))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("Failed to delete MMS: {}", e) }))).into_response(),
    }
}

async fn delete_mms_by_sim(Query(query): Query<MmsSimQuery>) -> Response {
    match crate::db::MmsMessage::delete_by_sim(query.sim_id.trim()).await {
        Ok(count) => Json(json!({ "deleted": true, "deleted_count": count, "sim_id": query.sim_id })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("Failed to delete MMS: {}", e) }))).into_response(),
    }
}

/// Deletes a received MMS with its parts. One being fetched answers 409.
async fn delete_mms_inbox(Path(id): Path<String>) -> Response {
    match crate::db::MmsInboxNotification::delete(&id).await {
        Ok(Some(status)) if status == "fetching" => (StatusCode::CONFLICT,
            Json(json!({ "error": "The MMS content is being downloaded; delete it after it finishes", "id": id }))).into_response(),
        Ok(Some(status)) => Json(json!({ "deleted": true, "id": id, "previous_status": status })).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, Json(json!({ "error": "MMS notification not found" }))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("Failed to delete MMS: {}", e) }))).into_response(),
    }
}

async fn delete_mms_inbox_by_sim(Query(query): Query<MmsSimQuery>) -> Response {
    match crate::db::MmsInboxNotification::delete_by_sim(query.sim_id.trim()).await {
        Ok(count) => Json(json!({ "deleted": true, "deleted_count": count, "sim_id": query.sim_id })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("Failed to delete MMS: {}", e) }))).into_response(),
    }
}

async fn get_mms_profile(
    State(state): State<MmsProfileState>,
    Path(sim_id): Path<String>,
) -> Response {
    match crate::db::MmsProfile::get(&sim_id).await {
        Ok(Some(mut profile)) => {
            profile.mms_send_mode = Some(
                crate::config::resolve_mms_send_mode(
                    profile.mms_send_mode.as_deref(),
                    profile.mms_send_mode_source.as_deref(),
                    &state.default_send_mode,
                )
                .to_string(),
            );
            Json(profile).into_response()
        }
        Ok(None) => (StatusCode::NOT_FOUND, "SIM card not found".to_string()).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to load MMS profile: {}", e))
            .into_response(),
    }
}

#[derive(Deserialize)]
pub struct SetMmsProfilePayload {
    apn: Option<String>,
    mmsc: Option<String>,
    proxy_host: Option<String>,
    proxy_port: Option<i32>,
    mms_send_mode: Option<String>,
    ftp_apn: Option<String>,
}

async fn set_mms_profile(
    State(_state): State<MmsProfileState>,
    Path(sim_id): Path<String>,
    Json(payload): Json<SetMmsProfilePayload>,
) -> Response {
    let mms_send_mode = match payload.mms_send_mode.as_deref() {
        Some(value) => match crate::config::normalize_mms_send_mode(Some(value)) {
            Some(mode) => Some(mode),
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "Invalid MMS send mode"})),
                )
                    .into_response();
            }
        },
        None => None,
    };

    match crate::db::MmsProfile::set(
        &sim_id,
        payload.apn.as_deref(),
        payload.mmsc.as_deref(),
        payload.proxy_host.as_deref(),
        payload.proxy_port,
        mms_send_mode,
        payload.ftp_apn.as_deref(),
    )
    .await
    {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to update MMS profile: {}", e))
            .into_response(),
    }
}

#[derive(Serialize)]
pub struct PaginatedMmsInboxResponse {
    data: Vec<crate::db::MmsInboxNotification>,
    total: i64,
    page: u32,
    per_page: u32,
}

/// Phase 1: lists detected MMS WAP-push notifications (status will read
/// "notified" until the fetch/decode phase is implemented).
async fn get_mms_inbox_paginated(Query(query): Query<MmsQuery>) -> Response {
    match crate::db::MmsInboxNotification::query_paginated(
        query.per_page as i64,
        ((query.page - 1) * query.per_page) as i64,
    )
    .await
    {
        Ok((data, total)) => Json(PaginatedMmsInboxResponse {
            data,
            total,
            page: query.page,
            per_page: query.per_page,
        })
        .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to list MMS inbox: {}", e))
            .into_response(),
    }
}

async fn get_mms_inbox_detail(Path(id): Path<String>) -> Response {
    match crate::db::MmsInboxNotification::find_by_id(&id).await {
        Ok(Some(item)) => {
            let parts = crate::db::MmsInboxPart::list_meta(&id).await.unwrap_or_default();
            Json(json!({ "notification": item, "parts": parts })).into_response()
        }
        Ok(None) => (StatusCode::NOT_FOUND, "MMS notification not found".to_string()).into_response(),
        Err(e) => {
            (StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to load MMS notification: {}", e))
                .into_response()
        }
    }
}

/// Download/view a single decoded MMS part's raw bytes (image, SMIL, text, ...).
async fn get_mms_inbox_part(Path((_id, part_id)): Path<(String, String)>) -> Response {
    match crate::db::MmsInboxPart::fetch_data(&part_id).await {
        Ok(Some((content_type, filename, data))) => {
            let content_type = content_type.unwrap_or_else(|| "application/octet-stream".to_string());
            let filename = filename.unwrap_or_else(|| part_id.clone());
            let content_type = header::HeaderValue::from_str(&content_type)
                .unwrap_or_else(|_| header::HeaderValue::from_static("application/octet-stream"));
            let safe_name: String = filename.chars().filter(|c| c.is_ascii_graphic() && *c != '"' || *c == ' ').collect();
            let content_disposition = header::HeaderValue::from_str(&format!("inline; filename=\"{}\"", safe_name))
                .unwrap_or_else(|_| header::HeaderValue::from_static("inline"));
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, content_type),
                    (header::CONTENT_DISPOSITION, content_disposition),
                ],
                data,
            )
                .into_response()
        }
        Ok(None) => (StatusCode::NOT_FOUND, "MMS part not found".to_string()).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to load MMS part: {}", e)).into_response(),
    }
}

#[derive(serde::Deserialize)]
pub struct SmsPayload {
    /// ICCID-based SIM identifier. Either this or `phone_number` must be supplied.
    sim_id: Option<String>,
    /// SIM phone number (e.g. "+8618126101015"). Used as an alternative to `sim_id`.
    phone_number: Option<String>,
    contact: Contact,
    message: String,
    new: bool,
}

#[derive(Serialize)]
pub struct EnhancedModemInfo {
    pub name: String,
    pub com_port: String,
    pub baud_rate: u32,
    pub signal_quality: Option<SignalQuality>,
    pub network_registration: Option<NetworkRegistrationStatus>,
    pub operator_info: Option<OperatorInfo>,
    pub model_info: Option<ModemModel>,
    pub sms_center: Option<String>,
    pub sim_status: Option<String>,
    pub memory_status: Option<String>,
}

#[derive(Serialize)]
#[allow(dead_code)]
pub struct ModemInfo {
    pub name: String,
    pub com_port: String,
    pub baud_rate: u32,
}

async fn get_sim_sms_stats() -> Response {
    match Sms::count_by_sim_id().await {
        Ok(stats) => (StatusCode::OK, Json(stats)).into_response(),
        Err(e) => {
            error!("Failed to get SIM SMS stats: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, format!("Failed: {}", e)).into_response()
        }
    }
}

async fn get_all_sim_cards(State(modem_manager): State<ModemManagerRef>) -> Response {
    // Every SIM a pool ever presented is kept (UK: 77,000); the panel needs those in or last seen
    // in a port and those with messages, calls or platform marks.
    let mut ids = modem_manager.get_sim_ids().await;
    for snapshot in modem_manager.get_port_runtime_snapshots().await {
        ids.extend(snapshot.active_sim_id.into_iter().chain(snapshot.last_sim_id));
    }
    match SimCard::query_listed(&ids).await {
        Ok(sim_cards) => (StatusCode::OK, Json(sim_cards)).into_response(),
        Err(e) => {
            error!("Failed to get SIM cards: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to get SIM cards: {}", e),
            )
                .into_response()
        }
    }
}

async fn get_enhanced_sim_info(
    Path(sim_id): Path<String>,
    State(modem_manager): State<ModemManagerRef>,
) -> Response {
    match modem_manager.get_modem(&sim_id).await {
        Some(modem) => {
            let sms_center_raw = modem_manager.get_sms_center(&sim_id).await.ok().flatten();
            let memory_status_raw = modem_manager
                .get_memory_status(&sim_id)
                .await
                .ok()
                .flatten();

            let enhanced_info = EnhancedModemInfo {
                name: sim_id.clone(),
                com_port: modem.com_port.clone(),
                baud_rate: modem.baud_rate,
                signal_quality: modem_manager
                    .get_signal_quality(&sim_id)
                    .await
                    .ok()
                    .flatten(),
                network_registration: modem_manager
                    .check_network_registration(&sim_id)
                    .await
                    .ok()
                    .flatten(),
                operator_info: modem_manager.check_operator(&sim_id).await.ok().flatten(),
                model_info: modem_manager.get_modem_model(&sim_id).await.ok().flatten(),
                sms_center: sms_center_raw.as_ref().map(|s| decode_sms_center(s)),
                sim_status: modem_manager.get_sim_status(&sim_id).await.ok().flatten(),
                memory_status: memory_status_raw.as_ref().map(|s| format_memory_status(s)),
            };

            (StatusCode::OK, Json(enhanced_info)).into_response()
        }
        _ => (StatusCode::NOT_FOUND, "SIM not found").into_response(),
    }
}

#[derive(serde::Deserialize)]
pub struct UpdateAliasRequest {
    alias: Option<String>,
}

#[derive(serde::Deserialize)]
pub struct UpdatePhoneRequest {
    phone_number: Option<String>,
}

async fn update_sim_alias(
    Path(sim_id): Path<String>,
    State(modem_manager): State<ModemManagerRef>,
    Json(request): Json<UpdateAliasRequest>,
) -> Response {
    match SimCard::find_by_id(&sim_id).await {
        Ok(found) => {
            if let Some(mut sim_card) = found {
                match sim_card.update_alias(request.alias.clone()).await {
                    Ok(_) => {
                        // Update cache
                        modem_manager.update_sim_cache(sim_card.clone()).await;
                        (StatusCode::OK, Json(sim_card)).into_response()
                    }
                    Err(e) => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Failed to update alias: {}", e),
                    )
                        .into_response(),
                }
            } else {
                (StatusCode::NOT_FOUND, "SIM card not found").into_response()
            }
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to query SIM cards: {}", e),
        )
            .into_response(),
    }
}

async fn update_sim_phone(
    Path(sim_id): Path<String>,
    State(modem_manager): State<ModemManagerRef>,
    Json(request): Json<UpdatePhoneRequest>,
) -> Response {
    match SimCard::find_by_id(&sim_id).await {
        Ok(found) => {
            if let Some(mut sim_card) = found {
                match sim_card
                    .update_phone_number(request.phone_number.clone())
                    .await
                {
                    Ok(_) => {
                        // Update cache
                        modem_manager.update_sim_cache(sim_card.clone()).await;
                        (StatusCode::OK, Json(sim_card)).into_response()
                    }
                    Err(e) => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Failed to update phone number: {}", e),
                    )
                        .into_response(),
                }
            } else {
                (StatusCode::NOT_FOUND, "SIM card not found").into_response()
            }
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to query SIM cards: {}", e),
        )
            .into_response(),
    }
}

// DELETE: refresh_alias_mapping_api - 不再需要，因为直接使用SIM ID作为键
// async fn refresh_alias_mapping_api() {...}

#[derive(Deserialize)]
struct SmsStorageRequest {
    storage: SmsStorage,
}

async fn get_sms_storage_status(
    Path(sim_id): Path<String>,
    State(modem_manager): State<ModemManagerRef>,
) -> Response {
    match modem_manager.get_sms_storage_status(&sim_id).await {
        Ok(Some(status)) => (StatusCode::OK, Json(json!({"status": status}))).into_response(),
        Ok(None) => (StatusCode::OK, Json(json!({"status": "Unknown"}))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Failed to get SMS storage status: {}", e)})),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct SetPhoneRequest {
    phone_number: String,
}

async fn set_sim_phone_number(
    Path(sim_id): Path<String>,
    State(modem_manager): State<ModemManagerRef>,
    Json(request): Json<SetPhoneRequest>,
) -> Response {
    let phone_number = request.phone_number.trim();
    if phone_number.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Phone number is required"})),
        )
            .into_response();
    }

    // Normalize to digits only (no '+' prefix, no leading zeros).
    let normalized = crate::phone_number::normalize_msisdn(phone_number);
    if normalized.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Invalid phone number"})),
        )
            .into_response();
    }

    if let Err(e) = modem_manager.set_sim_phone_number(&sim_id, &normalized).await {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": format!("Failed to save phone number: {}", e)})),
        )
            .into_response();
    }

    // 2. Persist the number in the database and refresh the in-memory cache.
    match SimCard::find_by_id(&sim_id).await {
        Ok(found) => {
            if let Some(mut sim_card) = found {
                match sim_card.update_phone_number(Some(normalized.to_string())).await {
                    Ok(_) => {
                        modem_manager.update_sim_cache(sim_card.clone()).await;
                        (StatusCode::OK, Json(sim_card)).into_response()
                    }
                    Err(e) => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error": format!("Failed to update phone number: {}", e)})),
                    )
                        .into_response(),
                }
            } else {
                (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": "SIM card not found"})),
                )
                    .into_response()
            }
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Failed to query SIM cards: {}", e)})),
        )
            .into_response(),
    }
}

// ─── 火狐狸 platform integration handlers ─────────────────────────────────────

async fn get_welcome_sms_sync() -> Response {
    match AppSetting::get("welcome_sms_phone_sync_enabled").await {
        Ok(value) => (StatusCode::OK, Json(json!({ "enabled": value.as_deref() == Some("true") }))).into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": error.to_string() }))).into_response(),
    }
}

#[derive(Deserialize)]
struct WelcomeSmsSyncSetting {
    enabled: bool,
}

async fn set_welcome_sms_sync(Json(request): Json<WelcomeSmsSyncSetting>) -> Response {
    let value = if request.enabled { "true" } else { "false" };
    match AppSetting::set("welcome_sms_phone_sync_enabled", Some(value)).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "enabled": request.enabled }))).into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": error.to_string() }))).into_response(),
    }
}

async fn list_platforms() -> Response {
    let mut platforms = Vec::new();
    for platform in crate::platform::Platform::ALL {
        platforms.push(json!({
            "id": platform.id(),
            "name": platform.name(),
            "api_base": platform.api_base(),
            "api_key": platform.api_key().await.unwrap_or_default(),
            "enabled": crate::platform::is_enabled(platform),
            "device_id": platform.device_id().await.unwrap_or_default(),
            "default_device_id": platform.default_device_id(),
        }));
    }
    let mut sim_platforms: HashMap<String, Vec<String>> = HashMap::new();
    for (sim_id, platform) in crate::db::all_sim_platforms().await.unwrap_or_default() {
        sim_platforms.entry(sim_id).or_default().push(platform);
    }
    Json(json!({ "platforms": platforms, "sim_platforms": sim_platforms })).into_response()
}

fn platform_from_path(id: &str) -> Result<crate::platform::Platform, Response> {
    crate::platform::Platform::from_id(id)
        .ok_or_else(|| (StatusCode::NOT_FOUND, Json(json!({"error": format!("Unknown platform: {}", id)}))).into_response())
}

async fn set_platform_key(Path(id): Path<String>, Json(request): Json<SetFirefoxApiKeyRequest>) -> Response {
    let platform = match platform_from_path(&id) {
        Ok(platform) => platform,
        Err(response) => return response,
    };
    let api_key = request.api_key.trim();
    match AppSetting::set(platform.key_setting(), (!api_key.is_empty()).then_some(api_key)).await {
        Ok(()) => Json(json!({"message": "API key saved"})).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Failed to save API key: {}", e)}))).into_response(),
    }
}

async fn test_platform_key(Path(id): Path<String>) -> Response {
    let platform = match platform_from_path(&id) {
        Ok(platform) => platform,
        Err(response) => return response,
    };
    let Some(account) = crate::platform::Account::load(platform).await else {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "API key not configured"}))).into_response();
    };
    let client = match reqwest::Client::builder().timeout(Duration::from_secs(15)).build() {
        Ok(client) => client,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "error": e.to_string()}))).into_response(),
    };
    match firefox_api::check_key(&client, &account).await {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({"ok": false, "error": format!("{:#}", e)}))).into_response(),
    }
}

#[derive(Deserialize)]
struct SetDeviceIdRequest {
    device_id: String,
}

async fn set_platform_device_id(Path(id): Path<String>, Json(request): Json<SetDeviceIdRequest>) -> Response {
    let platform = match platform_from_path(&id) {
        Ok(platform) => platform,
        Err(response) => return response,
    };
    match crate::platform::set_device_id(platform, &request.device_id).await {
        Ok(()) => Json(json!({"device_id": request.device_id.trim()})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

#[derive(Deserialize)]
struct SetPlatformEnabledRequest {
    enabled: bool,
    /// When turning a platform off, delete every number from it so no more orders come in.
    #[serde(default)]
    remove_numbers: bool,
}

async fn set_platform_enabled(Path(id): Path<String>, Json(request): Json<SetPlatformEnabledRequest>) -> Response {
    let platform = match platform_from_path(&id) {
        Ok(platform) => platform,
        Err(response) => return response,
    };
    let account = crate::platform::Account::load(platform).await;
    if request.enabled && account.is_none() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": format!("{}: API key not configured", platform.name())}))).into_response();
    }
    let mut removed = false;
    if !request.enabled && request.remove_numbers {
        if let Some(account) = &account {
            let client = match reqwest::Client::builder().timeout(Duration::from_secs(15)).build() {
                Ok(client) => client,
                Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
            };
            // WorldCode only queues PhoneDeleteAll (UK 12-20: numbers stayed); our own ones go first, confirmed.
            if let Err(e) = crate::platform_auto::delete_own_numbers(&client, account).await {
                log::warn!("[platform] deleting own numbers from {} failed: {:#}", platform.name(), e);
            }
            match firefox_api::delete_phone_all(&client, account).await {
                Ok(response) if response.code == "1" => removed = true,
                Ok(response) => return (StatusCode::BAD_GATEWAY, Json(json!({
                    "error": format!("{} refused to delete the numbers: {}", platform.name(), response.data.unwrap_or_default())
                }))).into_response(),
                Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({
                    "error": format!("Deleting the numbers from {} failed: {:#}", platform.name(), e)
                }))).into_response(),
            }
        }
    }
    if !request.enabled {
        if let Err(e) = crate::db::clear_sim_platform(platform.id(), None, None).await {
            log::warn!("[platform] cannot clear upload marks of {}: {}", platform.name(), e);
        }
    }
    if let Err(e) = crate::platform::set_enabled(platform, request.enabled).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Failed to save: {}", e)}))).into_response();
    }
    log::info!("[platform] {} {} (numbers removed: {})", platform.name(), if request.enabled { "enabled" } else { "disabled" }, removed);
    Json(json!({"enabled": request.enabled, "removed": removed})).into_response()
}

async fn get_worldcode_auto_upload() -> Response {
    Json(json!(crate::platform_auto::AutoUploadSettings::load().await)).into_response()
}

async fn set_worldcode_auto_upload(Json(settings): Json<crate::platform_auto::AutoUploadSettings>) -> Response {
    match settings.save().await {
        Ok(()) => Json(json!(settings)).into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": error.to_string() }))).into_response(),
    }
}

async fn get_firefox_api_key() -> Response {
    match AppSetting::get(firefox_api::API_KEY_SETTING).await {
        Ok(value) => (StatusCode::OK, Json(json!({ "api_key": value }))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Failed to read API key: {}", e)})),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct SetFirefoxApiKeyRequest {
    api_key: String,
}

async fn set_firefox_api_key(Json(request): Json<SetFirefoxApiKeyRequest>) -> Response {
    let api_key = request.api_key.trim();
    if api_key.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "API key is required"})),
        )
            .into_response();
    }

    match AppSetting::set(firefox_api::API_KEY_SETTING, Some(api_key)).await {
        Ok(()) => (StatusCode::OK, Json(json!({"message": "API key saved"}))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Failed to save API key: {}", e)})),
        )
            .into_response(),
    }
}

async fn get_firefox_countries() -> Response {
    (StatusCode::OK, Json(json!(firefox_api::countries()))).into_response()
}

#[derive(Deserialize)]
struct FirefoxUploadRequest {
    sim_ids: Vec<String>,
    country_id: String,
    /// Platform ids to upload to; empty means every enabled platform.
    #[serde(default)]
    platforms: Vec<String>,
}

async fn firefox_upload(
    State(modem_manager): State<ModemManagerRef>,
    Json(request): Json<FirefoxUploadRequest>,
) -> Response {
    if request.sim_ids.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "No SIM cards selected"})),
        )
            .into_response();
    }

    let country_id = request.country_id.trim();
    if country_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Country code is required"})),
        )
            .into_response();
    }

    let mut invalid_network_sim_ids = Vec::new();
    for sim_id in &request.sim_ids {
        let is_allowed = match modem_manager.check_network_registration(sim_id).await {
            Ok(Some(status)) => matches!(status.status_code().trim(), "1" | "5"),
            _ => false,
        };

        if !is_allowed {
            invalid_network_sim_ids.push(sim_id.clone());
        }
    }

    if !invalid_network_sim_ids.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!(
                    "Only SIM cards registered on home or roaming networks can be uploaded: {}",
                    invalid_network_sim_ids.join(", ")
                )
            })),
        )
            .into_response();
    }

    let accounts = match selected_accounts(&request.platforms).await {
        Ok(accounts) => accounts,
        Err(e) => return e,
    };
    let client = match http_client() {
        Ok(client) => client,
        Err(e) => return e,
    };

    // Resolve phone numbers for the selected SIMs.
    let sim_cards = match SimCard::query_by_ids(&request.sim_ids).await {
        Ok(cards) => cards,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("Failed to query SIM cards: {}", e)})),
            )
                .into_response();
        }
    };

    let cards: Vec<SimCard> = sim_cards.into_iter().filter(|card| request.sim_ids.contains(&card.id)).collect();
    let mut uploaded_count = 0;
    let mut batch_ids = Vec::new();
    let mut results = Vec::new();
    let mut per_platform = Vec::new();
    for account in &accounts {
        let platform = account.platform;
        match crate::platform_auto::upload_sim_numbers(&modem_manager, &client, account, country_id, cards.clone()).await {
            Ok(outcome) => {
                uploaded_count = uploaded_count.max(outcome.uploaded_count);
                batch_ids.extend(outcome.batch_ids.iter().cloned());
                let rejected = outcome.responses.iter().find(|r| r.code != "1").and_then(|r| r.data.clone());
                per_platform.push(json!({"platform": platform.id(), "name": platform.name(), "ok": rejected.is_none(),
                    "error": rejected, "batch_ids": outcome.batch_ids}));
                results.extend(outcome.responses);
            }
            Err(e) => per_platform.push(json!({"platform": platform.id(), "name": platform.name(), "ok": false, "error": format!("{:#}", e)})),
        }
    }
    if per_platform.iter().all(|p| p["ok"] == false) {
        let errors: Vec<String> = per_platform.iter()
            .map(|p| format!("{}: {}", p["name"].as_str().unwrap_or(""), p["error"].as_str().unwrap_or("")))
            .collect();
        return (StatusCode::BAD_GATEWAY, Json(json!({"error": format!("Upload failed: {}", errors.join("; ")), "platforms": per_platform}))).into_response();
    }
    (
        StatusCode::OK,
        Json(json!({
            "message": "Upload completed",
            "uploaded_count": uploaded_count,
            "batch_ids": batch_ids,
            "results": results,
            "platforms": per_platform,
        })),
    )
        .into_response()
}

// ─── Helper: platform account + http client ────────────────────────────

fn http_client() -> Result<reqwest::Client, Response> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| {
            (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Failed to build HTTP client: {}", e)}))).into_response()
        })
}

/// The named platforms (must have a key), or every enabled platform with a key.
async fn selected_accounts(ids: &[String]) -> Result<Vec<crate::platform::Account>, Response> {
    let mut accounts = Vec::new();
    if ids.is_empty() {
        accounts = crate::platform::enabled_accounts().await;
    } else {
        for id in ids {
            let platform = platform_from_path(id)?;
            let account = crate::platform::Account::load(platform).await.ok_or_else(|| {
                (StatusCode::BAD_REQUEST, Json(json!({"error": format!("{}: API key not configured", platform.name())}))).into_response()
            })?;
            accounts.push(account);
        }
    }
    if accounts.is_empty() {
        return Err((StatusCode::BAD_REQUEST, Json(json!({"error": "No platform is enabled with an API key"}))).into_response());
    }
    Ok(accounts)
}

/// One platform: the named one, else the first enabled platform with a key.
async fn get_firefox_client(platform: Option<&str>) -> Result<(crate::platform::Account, reqwest::Client), Response> {
    let ids: Vec<String> = platform.map(|id| vec![id.to_string()]).unwrap_or_default();
    let account = selected_accounts(&ids).await?.remove(0);
    Ok((account, http_client()?))
}

#[derive(Deserialize, Default)]
struct PlatformSelector {
    #[serde(default)]
    platform: Option<String>,
}

// ─── 5. PhoneBatchResult ─────────────────────────────────────────────────

#[derive(Deserialize)]
struct FirefoxBatchStatusRequest {
    batch_id: String,
    #[serde(default)]
    platform: Option<String>,
}

async fn firefox_batch_status(Json(request): Json<FirefoxBatchStatusRequest>) -> Response {
    let batch_id = request.batch_id.trim().to_string();
    if batch_id.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "Batch ID is required"}))).into_response();
    }
    // A batch recorded locally knows its platform.
    let platform = match request.platform {
        Some(platform) => Some(platform),
        None => crate::db::FirefoxBatchUpload::query_by_batch_id(&batch_id).await.ok().flatten().map(|upload| upload.platform),
    };

    let (api_key, client) = match get_firefox_client(platform.as_deref()).await {
        Ok(v) => v,
        Err(e) => return e,
    };

    match firefox_api::query_batch_status(&client, &api_key, &batch_id).await {
        Ok(result) => (StatusCode::OK, Json(json!(result))).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({"error": format!("Query failed: {}", e)}))).into_response(),
    }
}

// ─── 5b. Firefox Batch Uploads History ──────────────────────────────────

async fn firefox_batch_uploads() -> Response {
    match crate::db::FirefoxBatchUpload::query_recent(100).await {
        Ok(uploads) => (StatusCode::OK, Json(json!(uploads))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Failed to query batch uploads: {}", e)})),
        )
            .into_response(),
    }
}

// ─── 6. PhoneDeleteBatch ─────────────────────────────────────────────────

#[derive(Deserialize)]
struct FirefoxDeleteBatchRequest {
    entries: Vec<DeleteBatchEntry>,
    #[serde(default)]
    platform: Option<String>,
}

#[derive(Deserialize)]
struct DeleteBatchEntry {
    country_id: String,
    phone_num: String,
}

/// SIM ids whose number is one of `phones`.
async fn sim_ids_for_phones<'a>(phones: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let wanted: Vec<&str> = phones.into_iter().collect();
    SimCard::ids_for_phones(&wanted).await.unwrap_or_default()
}

async fn firefox_delete_batch(Json(request): Json<FirefoxDeleteBatchRequest>) -> Response {
    if request.entries.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "No entries provided"}))).into_response();
    }

    let (api_key, client) = match get_firefox_client(request.platform.as_deref()).await {
        Ok(v) => v,
        Err(e) => return e,
    };

    let entries: Vec<(&str, &str)> = request.entries.iter().map(|e| (e.country_id.as_str(), e.phone_num.as_str())).collect();

    let sim_ids = sim_ids_for_phones(request.entries.iter().map(|e| e.phone_num.as_str())).await;
    let _ = crate::db::clear_sim_platform(api_key.platform.id(), Some(&sim_ids), None).await;

    match firefox_api::delete_phone_batch(&client, &api_key, &entries).await {
        Ok(results) => (StatusCode::OK, Json(json!({"message": "Delete completed", "results": results}))).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({"error": format!("Delete failed: {}", e)}))).into_response(),
    }
}

// ─── 6b. PhoneDeleteBatchById ────────────────────────────────────────────

#[derive(Deserialize)]
struct FirefoxDeleteBatchByIdRequest {
    batch_id: String,
}

async fn firefox_delete_batch_by_id(Json(request): Json<FirefoxDeleteBatchByIdRequest>) -> Response {
    let batch_id = request.batch_id.trim().to_string();
    if batch_id.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "Batch ID is required"}))).into_response();
    }

    let upload = match crate::db::FirefoxBatchUpload::query_by_batch_id(&batch_id).await {
        Ok(Some(u)) => u,
        Ok(None) => {
            return (StatusCode::NOT_FOUND, Json(json!({"error": "Batch not found"}))).into_response();
        }
        Err(e) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Failed to query batch: {}", e)}))).into_response();
        }
    };

    let phone_numbers: Vec<String> = upload
        .phone_numbers
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    if phone_numbers.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "No phone numbers in batch"}))).into_response();
    }

    let (api_key, client) = match get_firefox_client(Some(&upload.platform)).await {
        Ok(v) => v,
        Err(e) => return e,
    };

    let entries: Vec<(&str, &str)> = phone_numbers
        .iter()
        .map(|p| (upload.country_id.as_str(), p.as_str()))
        .collect();

    let sim_ids = sim_ids_for_phones(phone_numbers.iter().map(String::as_str)).await;
    let _ = crate::db::clear_sim_platform(api_key.platform.id(), Some(&sim_ids), None).await;

    match firefox_api::delete_phone_batch(&client, &api_key, &entries).await {
        Ok(results) => {
            // Optionally delete the local batch record after successful deletion
            let _ = crate::db::FirefoxBatchUpload::delete_by_id(upload.id).await;
            (StatusCode::OK, Json(json!({"message": "Delete by batch completed", "phone_numbers": phone_numbers, "results": results}))).into_response()
        }
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({"error": format!("Delete failed: {}", e)}))).into_response(),
    }
}

// ─── 7. PhoneDeleteCountry ───────────────────────────────────────────────

#[derive(Deserialize)]
struct FirefoxDeleteCountryRequest {
    country_id: String,
    #[serde(default)]
    platform: Option<String>,
}

async fn firefox_delete_country(Json(request): Json<FirefoxDeleteCountryRequest>) -> Response {
    let country_id = request.country_id.trim().to_string();
    if country_id.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "Country ID is required"}))).into_response();
    }

    let (api_key, client) = match get_firefox_client(request.platform.as_deref()).await {
        Ok(v) => v,
        Err(e) => return e,
    };
    let _ = crate::db::clear_sim_platform(api_key.platform.id(), None, Some(&country_id)).await;

    match firefox_api::delete_phone_country(&client, &api_key, &country_id).await {
        Ok(result) => (StatusCode::OK, Json(json!(result))).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({"error": format!("Delete failed: {}", e)}))).into_response(),
    }
}

// ─── 8. PhoneDeleteAll ───────────────────────────────────────────────────

#[derive(Deserialize, Default)]
struct FirefoxDeleteAllRequest {
    /// Platform ids to clear; empty means every enabled platform.
    #[serde(default)]
    platforms: Vec<String>,
}

async fn firefox_delete_all(Json(request): Json<FirefoxDeleteAllRequest>) -> Response {
    let accounts = match selected_accounts(&request.platforms).await {
        Ok(accounts) => accounts,
        Err(e) => return e,
    };
    let client = match http_client() {
        Ok(client) => client,
        Err(e) => return e,
    };
    let mut results = Vec::new();
    let mut errors = Vec::new();
    for account in &accounts {
        let platform = account.platform;
        if let Err(e) = crate::platform_auto::delete_own_numbers(&client, account).await {
            log::warn!("[platform] deleting own numbers from {} failed: {:#}", platform.name(), e);
        }
        match firefox_api::delete_phone_all(&client, account).await {
            Ok(result) => {
                if result.code == "1" {
                    let _ = crate::db::clear_sim_platform(platform.id(), None, None).await;
                } else {
                    errors.push(format!("{}: {}", platform.name(), result.data.clone().unwrap_or_default()));
                }
                results.push(json!({"platform": platform.id(), "code": result.code, "data": result.data}));
            }
            Err(e) => errors.push(format!("{}: {:#}", platform.name(), e)),
        }
    }
    if !errors.is_empty() {
        return (StatusCode::BAD_GATEWAY, Json(json!({"error": format!("Delete failed: {}", errors.join("; ")), "results": results}))).into_response();
    }
    (StatusCode::OK, Json(json!({"code": "1", "results": results}))).into_response()
}

// ─── 9. GetWaitPhoneList ─────────────────────────────────────────────────

/// One platform's list, or all enabled platforms merged with a `Platform` field on each row.
async fn firefox_wait_list(Query(selector): Query<PlatformSelector>) -> Response {
    let ids: Vec<String> = selector.platform.into_iter().collect();
    let accounts = match selected_accounts(&ids).await {
        Ok(accounts) => accounts,
        Err(e) => return e,
    };
    let client = match http_client() {
        Ok(client) => client,
        Err(e) => return e,
    };
    let mut rows = Vec::new();
    let mut errors = Vec::new();
    for account in &accounts {
        match firefox_api::get_wait_phone_list(&client, account).await {
            Ok(result) => {
                for mut row in result.data.and_then(|d| d.as_array().cloned()).unwrap_or_default() {
                    if let Some(object) = row.as_object_mut() {
                        object.insert("Platform".into(), json!(account.platform.id()));
                    }
                    rows.push(row);
                }
            }
            Err(e) => errors.push(format!("{}: {:#}", account.platform.name(), e)),
        }
    }
    if errors.len() == accounts.len() {
        return (StatusCode::BAD_GATEWAY, Json(json!({"error": format!("Query failed: {}", errors.join("; "))}))).into_response();
    }
    (StatusCode::OK, Json(json!({"code": "1", "data": rows, "errors": errors}))).into_response()
}

// ─── 10. GetResultPhoneList ──────────────────────────────────────────────

#[derive(Deserialize)]
struct FirefoxResultListRequest {
    country_id: String,
    phone_num: String,
    item_id: String,
    #[serde(default)]
    platform: Option<String>,
}

async fn firefox_result_list(Query(request): Query<FirefoxResultListRequest>) -> Response {
    let (api_key, client) = match get_firefox_client(request.platform.as_deref()).await {
        Ok(v) => v,
        Err(e) => return e,
    };

    match firefox_api::get_result_phone_list(&client, &api_key, &request.country_id, &request.phone_num, &request.item_id).await {
        Ok(result) => (StatusCode::OK, Json(json!(result))).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({"error": format!("Query failed: {}", e)}))).into_response(),
    }
}

// ─── 11. UploadSms ──────────────────────────────────────────────────────

#[derive(Deserialize)]
struct FirefoxUploadSmsRequest {
    country_id: String,
    phone_num: String,
    sms_content: String,
    #[serde(default)]
    platform: Option<String>,
}

async fn firefox_upload_sms(Json(request): Json<FirefoxUploadSmsRequest>) -> Response {
    let country_id = request.country_id.trim().to_string();
    let phone_num = request.phone_num.trim().to_string();
    let sms_content = request.sms_content.trim().to_string();

    if country_id.is_empty() || phone_num.is_empty() || sms_content.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "country_id, phone_num, and sms_content are required"}))).into_response();
    }

    let (api_key, client) = match get_firefox_client(request.platform.as_deref()).await {
        Ok(v) => v,
        Err(e) => return e,
    };

    match firefox_api::upload_sms(&client, &api_key, &country_id, &phone_num, &sms_content).await {
        Ok(result) => (StatusCode::OK, Json(json!(result))).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({"error": format!("Upload SMS failed: {}", e)}))).into_response(),
    }
}

// ─── 12. Platform Items & Statistics ─────────────────────────────────────

async fn firefox_platform_items() -> Response {
    match crate::db::FirefoxPlatformItem::query_all().await {
        Ok(items) => (StatusCode::OK, Json(json!(items))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Failed to query platform items: {}", e)})),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct FirefoxPlatformItemDetailQuery {
    sim_id: Option<String>,
}

async fn firefox_platform_item_detail(
    Path(item_id): Path<String>,
    Query(query): Query<FirefoxPlatformItemDetailQuery>,
) -> Response {
    let item_id = item_id.trim().to_string();
    if item_id.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "Item ID is required"}))).into_response();
    }

    match crate::db::FirefoxPlatformItem::query_by_item_id(&item_id).await {
        Ok(items) => match crate::db::Sms::query_by_platform_item_and_sim(&item_id, query.sim_id.as_deref()).await {
            Ok(sms_list) => {
                let items = if let Some(sim_id) = query.sim_id.as_deref() {
                    items.into_iter()
                        .filter(|item| item.iccid.as_deref() == Some(sim_id) || item.sim_id.as_deref() == Some(sim_id))
                        .collect::<Vec<_>>()
                } else {
                    items
                };

                if items.is_empty() && sms_list.is_empty() {
                    return (StatusCode::NOT_FOUND, Json(json!({"error": "Item not found"}))).into_response();
                }

                (StatusCode::OK, Json(json!({
                    "item_id": item_id,
                    "sim_id": query.sim_id,
                    "items": items,
                    "sms_list": sms_list,
                }))).into_response()
            }
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Failed to query SMS: {}", e)}))).into_response(),
        },
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Failed to query item: {}", e)}))).into_response(),
    }
}

async fn firefox_platform_statistics() -> Response {
    match crate::db::FirefoxPlatformItem::query_statistics().await {
        Ok(stats) => (StatusCode::OK, Json(json!(stats))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Failed to query statistics: {}", e)})),
        )
            .into_response(),
    }
}

#[derive(Debug, Serialize)]
struct FirefoxMoneyStatsRow {
    com_port: String,
    phone_number: String,
    sim_id: Option<String>,
    imsi: Option<String>,
    country_code: Option<String>,
    platform_connected: bool,
    waiting_sms_count: i64,
    received_sms_count: i64,
    successful_uploaded_sms_count: i64,
    failed_sms_count: i64,
    money_earning: f64,
    earning_item_names: String,
}

#[derive(Debug, Deserialize)]
struct MoneyItemsQuery {
    keyword: Option<String>,
    limit: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct MoneyItemEarningQuery {
    item_id: String,
}

#[derive(Debug, Deserialize)]
struct MoneyItemPriceUpdate {
    item_id: String,
    item_uprice: f64,
}

fn normalize_phone_for_match(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_digit())
        .collect::<String>()
        .trim_start_matches('0')
        .to_string()
}

fn phone_match_loose(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    a == b || a.ends_with(b) || b.ends_with(a)
}

fn com_port_sort_key(port: &str) -> u32 {
    port.trim_start_matches(|c: char| !c.is_ascii_digit())
        .parse::<u32>()
        .unwrap_or(u32::MAX)
}

async fn firefox_money_stats(State(modem_manager): State<ModemManagerRef>) -> Response {
    let aggregate_rows = match crate::db::FirefoxMoneyStat::query_all_by_sim().await {
        Ok(rows) => rows,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("Failed to query money stats: {}", e)})),
            )
                .into_response();
        }
    };

    let mut aggregate_by_sim: HashMap<String, crate::db::FirefoxMoneyStat> = HashMap::new();
    for row in aggregate_rows {
        aggregate_by_sim.insert(row.sim_id.clone(), row);
    }

    let mut wait_count_by_phone: HashMap<String, i64> = HashMap::new();
    let mut wait_count_by_sim: HashMap<String, i64> = HashMap::new();
    for account in crate::platform::enabled_accounts().await {
        {
            if let Ok(client) = reqwest::Client::builder().timeout(Duration::from_secs(10)).build() {
                if let Ok(wait_resp) = firefox_api::get_wait_phone_list(&client, &account).await {
                    if let Some(items) = wait_resp.data.and_then(|d| d.as_array().cloned()) {
                        for item in items {
                            let phone = item
                                .get("Phone_Num")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .trim();
                            if phone.is_empty() {
                                continue;
                            }
                            let key = normalize_phone_for_match(phone);
                            if key.is_empty() {
                                continue;
                            }
                            *wait_count_by_phone.entry(key).or_insert(0) += 1;

                            if let Some(sim_id) = modem_manager.find_sim_id_by_phone_number(phone).await {
                                *wait_count_by_sim.entry(sim_id).or_insert(0) += 1;
                            }
                        }
                    }
                }
            }
        }
    }

    let sim_cards = match SimCard::query_by_ids(&modem_manager.get_sim_ids().await).await {
        Ok(cards) => cards,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("Failed to query SIM cards: {}", e)})),
            )
                .into_response();
        }
    };

    let sim_card_by_id: HashMap<String, SimCard> = sim_cards
        .into_iter()
        .map(|card| (card.id.clone(), card))
        .collect();

    let mut port_rows: Vec<(String, Option<String>, String)> = Vec::new();
    let sim_ids = modem_manager.get_sim_ids().await;
    let mut active_ports: HashSet<String> = HashSet::new();

    for sim_id in sim_ids {
        if let Some(modem) = modem_manager.get_modem(&sim_id).await {
            let phone_number = sim_card_by_id
                .get(&sim_id)
                .and_then(|c| c.phone_number.clone())
                .unwrap_or_default();
            active_ports.insert(modem.com_port.clone());
            port_rows.push((modem.com_port.clone(), Some(sim_id.clone()), phone_number));
        }
    }

    for (com_port, _baud_rate) in modem_manager.configured_ports() {
        if active_ports.contains(&com_port) {
            continue;
        }

        let mut sim_id: Option<String> = None;
        let mut phone_number = String::new();
        if let Some(last_known) = modem_manager.get_last_known_sim_card_for_port(&com_port).await {
            phone_number = last_known.phone_number.unwrap_or_default();
            sim_id = Some(last_known.id);
        }
        port_rows.push((com_port, sim_id, phone_number));
    }

    port_rows.sort_by_key(|row| com_port_sort_key(&row.0));

    let mut result: Vec<FirefoxMoneyStatsRow> = Vec::new();
    for (com_port, sim_id, phone_number) in port_rows {
        let agg = sim_id
            .as_ref()
            .and_then(|id| aggregate_by_sim.get(id));
        let sim_card = sim_id.as_ref().and_then(|id| sim_card_by_id.get(id));
        let imsi = sim_card.and_then(|c| c.imsi.clone());
        let country_code = sim_card
            .and_then(|c| c.country_code.clone())
            .filter(|code| !code.trim().is_empty());
        let platform_connected = country_code.is_some();

        let normalized_phone = normalize_phone_for_match(&phone_number);
        let waiting_by_sim = sim_id
            .as_ref()
            .and_then(|id| wait_count_by_sim.get(id))
            .copied()
            .unwrap_or(0);

        let waiting_by_phone = if normalized_phone.is_empty() {
            0
        } else {
            wait_count_by_phone
                .iter()
                .filter(|(k, _)| phone_match_loose(k, &normalized_phone))
                .map(|(_, v)| *v)
                .sum::<i64>()
        };

        let waiting_sms_count = waiting_by_sim.max(waiting_by_phone);

        let earning_item_names = format_earning_items(
            agg.and_then(|a| a.earning_item_names.as_deref()).unwrap_or_default(),
        );

        result.push(FirefoxMoneyStatsRow {
            com_port,
            phone_number,
            sim_id,
            imsi,
            country_code,
            platform_connected,
            waiting_sms_count,
            received_sms_count: agg.map(|a| a.received_sms_count).unwrap_or(0),
            successful_uploaded_sms_count: agg
                .map(|a| a.successful_uploaded_sms_count)
                .unwrap_or(0),
            failed_sms_count: agg.map(|a| a.failed_sms_count).unwrap_or(0),
            money_earning: agg.map(|a| a.money_earning).unwrap_or(0.0),
            earning_item_names,
        });
    }

    (StatusCode::OK, Json(json!(result))).into_response()
}

/// Turns `name\x1Emoney\x1F...` from the stats query into `Telegram/TG（飞机）:3 | Facebook（脸书）:0.5`.
fn format_earning_items(raw: &str) -> String {
    raw.split('\u{1F}')
        .filter_map(|entry| {
            let (name, money) = entry.split_once('\u{1E}')?;
            let name = name.trim();
            if name.is_empty() { return None; }
            let money = (money.trim().parse::<f64>().unwrap_or(0.0) * 100.0).round() / 100.0;
            let money = if money.fract() == 0.0 {
                format!("{}", money as i64)
            } else {
                format!("{:.2}", money).trim_end_matches('0').to_string()
            };
            Some(format!("{}:{}", name, money))
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

async fn firefox_platform_rejection_reasons() -> Response {
    match crate::db::Sms::query_platform_rejection_reason_summary(8).await {
        Ok(stats) => (StatusCode::OK, Json(json!(stats))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Failed to query rejection reason summary: {}", e)})),
        )
            .into_response(),
    }
}

async fn firefox_money_items(Query(query): Query<MoneyItemsQuery>) -> Response {
    let limit = query.limit.unwrap_or(200).clamp(1, 1000);
    match crate::db::FirefoxMoneyStat::query_money_item_options(query.keyword.as_deref(), limit)
        .await
    {
        Ok(items) => (StatusCode::OK, Json(json!(items))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Failed to query money item options: {}", e)})),
        )
            .into_response(),
    }
}

async fn firefox_money_item_earning(Query(query): Query<MoneyItemEarningQuery>) -> Response {
    let item_id = query.item_id.trim();
    if item_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "item_id is required"})),
        )
            .into_response();
    }

    match crate::db::FirefoxMoneyStat::query_successful_uploaded_count_for_item(item_id).await {
        Ok(success_count) => (
            StatusCode::OK,
            Json(json!({"item_id": item_id, "success_count": success_count})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Failed to query selected item earning stats: {}", e)})),
        )
            .into_response(),
    }
}

async fn firefox_money_item_platform_prices(Query(query): Query<MoneyItemEarningQuery>) -> Response {
    let item_id = query.item_id.trim();
    if item_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "item_id is required"})),
        )
            .into_response();
    }

    match crate::db::FirefoxMoneyStat::query_platform_item_prices(item_id).await {
        Ok(prices) => (StatusCode::OK, Json(json!(prices))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Failed to query platform item prices: {}", e)})),
        )
            .into_response(),
    }
}

async fn firefox_update_money_item_price(Json(payload): Json<MoneyItemPriceUpdate>) -> Response {
    let item_id = payload.item_id.trim();
    if item_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "item_id is required"})),
        )
            .into_response();
    }
    if !payload.item_uprice.is_finite() || payload.item_uprice < 0.0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "item_uprice must be a non-negative number"})),
        )
            .into_response();
    }

    match crate::db::FirefoxMoneyStat::update_money_item_price(item_id, payload.item_uprice).await {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({"item_id": item_id, "item_uprice": payload.item_uprice})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Failed to save item price: {}", e)})),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct MoneySmsDetailQuery {
    sim_id: Option<String>,
    item_id: Option<String>,
}

async fn firefox_money_sms_detail(Query(query): Query<MoneySmsDetailQuery>) -> Response {
    let sim_id = query.sim_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let item_id = query.item_id.as_deref().map(str::trim).filter(|s| !s.is_empty());

    let result = if let Some(item_id) = item_id {
        crate::db::FirefoxMoneyStat::query_sms_detail_by_item(item_id, 200).await
    } else if let Some(sim_id) = sim_id {
        crate::db::FirefoxMoneyStat::query_sms_detail_by_sim(sim_id, 200).await
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "sim_id or item_id is required"})),
        )
            .into_response();
    };

    match result {
        Ok(rows) => (StatusCode::OK, Json(json!(rows))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Failed to query SMS detail: {}", e)})),
        )
            .into_response(),
    }
}

async fn set_sms_storage(
    Path(sim_id): Path<String>,
    State(modem_manager): State<ModemManagerRef>,
    Json(request): Json<SmsStorageRequest>,
) -> Response {
    match modem_manager
        .set_sms_storage(&sim_id, request.storage)
        .await
    {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({"message": "SMS storage location updated successfully"})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Failed to set SMS storage: {}", e)})),
        )
            .into_response(),
    }
}

// ─── Firefox Upload Retry Queue Handlers ─────────────────────────────────

async fn firefox_upload_retry_stats() -> Response {
    match crate::firefox_upload_retry::FirefoxUploadRetryItem::get_stats(&crate::db::get_pool().unwrap_or_else(|_| panic!("No DB pool"))).await {
        Ok(stats) => (StatusCode::OK, Json(json!(stats))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Failed to get queue statistics: {}", e)}))).into_response(),
    }
}

async fn firefox_upload_retry_queue() -> Response {
    match crate::firefox_upload_retry::FirefoxUploadRetryItem::get_ready_for_retry(&crate::db::get_pool().unwrap_or_else(|_| panic!("No DB pool")), 100).await {
        Ok(items) => (StatusCode::OK, Json(json!({"items": items, "count": items.len()}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Failed to get queue items: {}", e)}))).into_response(),
    }
}

async fn firefox_upload_retry_dead_letter() -> Response {
    match crate::firefox_upload_retry::FirefoxUploadRetryItem::get_dead_letter_items(&crate::db::get_pool().unwrap_or_else(|_| panic!("No DB pool")), 100).await {
        Ok(items) => (StatusCode::OK, Json(json!({"items": items, "count": items.len()}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Failed to get dead-letter items: {}", e)}))).into_response(),
    }
}

async fn firefox_upload_retry_manual(Path(id): Path<String>) -> Response {
    let pool = match crate::db::get_pool() {
        Ok(p) => p,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Database error: {}", e)}))).into_response(),
    };
    
    // Update the item to retry immediately
    let now = chrono::Utc::now().naive_utc();
    match sqlx::query(
        "UPDATE firefox_upload_retry_queue SET next_retry_at = ? WHERE id = ?"
    )
    .bind(now)
    .bind(&id)
    .execute(pool)
    .await
    {
        Ok(_) => (StatusCode::OK, Json(json!({"message": "Item scheduled for immediate retry"}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Failed to update item: {}", e)}))).into_response(),
    }
}

async fn firefox_upload_retry_delete(Path(id): Path<String>) -> Response {
    let pool = match crate::db::get_pool() {
        Ok(p) => p,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Database error: {}", e)}))).into_response(),
    };
    
    match sqlx::query("DELETE FROM firefox_upload_retry_queue WHERE id = ?")
        .bind(&id)
        .execute(pool)
        .await
    {
        Ok(_) => (StatusCode::OK, Json(json!({"message": "Item deleted from retry queue"}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Failed to delete item: {}", e)}))).into_response(),
    }
}
