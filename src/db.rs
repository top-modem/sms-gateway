// migrations: 20260529000001_calls_recording 20260529000002_calls_transcript
use anyhow::Result;
use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use sqlx::sqlite::{SqlitePool, SqlitePoolOptions};
use sqlx::Row;
use sqlx::{migrate, Sqlite, Transaction};
use sqlx::{FromRow, QueryBuilder};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};
use uuid::Uuid;

const MAX_BATCH_SIZE: usize = 500;

static POOL: OnceLock<SqlitePool> = OnceLock::new();
static DATA_DIR: OnceLock<std::path::PathBuf> = OnceLock::new();

/// Set the base directory for `data.db` (defaults to `./data` when unset).
pub fn set_data_dir(dir: impl Into<std::path::PathBuf>) {
    let _ = DATA_DIR.set(dir.into());
}

/// Active data directory containing `data.db` (defaults to `./data`).
pub fn data_dir() -> std::path::PathBuf {
    DATA_DIR
        .get()
        .cloned()
        .unwrap_or_else(|| std::path::PathBuf::from("./data"))
}

/// Represents a single SMS message
#[derive(Debug, FromRow, Deserialize, Serialize, Default)]
pub struct Sms {
    pub id: i64,
    pub contact_id: String,
    pub timestamp: NaiveDateTime,
    pub message: String,
    pub sim_id: String,
    pub send: bool,
    pub status: SmsStatus,
    pub uploaded_to_platform: bool,
    pub platform_item_id: Option<String>,
    pub platform_uploaded_at: Option<NaiveDateTime>,
    pub platform_response: Option<String>,
}

/// SMS row with contact name resolved — used for inbox/sent list view.
#[derive(Debug, FromRow, Serialize)]
pub struct SmsRow {
    pub id: i64,
    pub contact_id: String,
    pub contact_name: String,
    pub timestamp: NaiveDateTime,
    pub message: String,
    pub sim_id: String,
    pub send: bool,
    pub status: SmsStatus,
}

#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, sqlx::Type, Default)]
#[repr(i32)]
#[serde(into = "i32", from = "i32")]
pub enum SmsStatus {
    #[default]
    Unread = 0,
    Read = 1,
    Loading = 2,
    Failed = 3,
}

impl From<i32> for SmsStatus {
    fn from(value: i32) -> Self {
        match value {
            1 => SmsStatus::Read,
            2 => SmsStatus::Loading,
            3 => SmsStatus::Failed,
            _ => SmsStatus::Unread,
        }
    }
}

impl From<SmsStatus> for i32 {
    fn from(status: SmsStatus) -> Self {
        status as i32
    }
}

#[derive(Debug, Clone)]
pub struct ModemSMS {
    pub contact: String,
    pub timestamp: NaiveDateTime,
    pub message: String,
    pub send: bool,
    pub sim_id: String,
}

#[derive(Debug, FromRow, Deserialize, Serialize, Default, Clone)]
pub struct Contact {
    pub id: String,
    pub name: String,
}

#[derive(Debug, FromRow, Deserialize, Serialize, Default, Clone)]
pub struct SMSPreview {
    pub message: String,
    pub timestamp: NaiveDateTime,
    pub status: SmsStatus,
    pub sim_id: String,
}

#[derive(Debug, FromRow, Deserialize, Serialize, Default, Clone)]
pub struct SimCard {
    pub id: String, // ICCID
    pub imsi: Option<String>,
    pub phone_number: Option<String>, // Phone number from SIM
    pub phone_number_source: Option<String>,
    pub operator_name: Option<String>,
    pub alias: Option<String>,        // User-defined alias
    pub country_code: Option<String>, // 火狐狸 platform country code
    // Note: port_path removed - SIM to port mapping is runtime only
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, FromRow, Deserialize, Serialize, Default, Clone)]
pub struct Conversation {
    #[sqlx(flatten)]
    pub contact: Contact,
    #[sqlx(flatten)]
    pub sms_preview: SMSPreview,
}

#[derive(Debug, FromRow, Deserialize, Serialize, Default, Clone)]
pub struct SimSmsStat {
    pub sim_id: String,
    pub recv: i64,
    pub sent: i64,
    pub calls_in: i64,
    pub calls_out: i64,
    pub phone_number: Option<String>,
}

#[derive(Debug, FromRow, Deserialize, Serialize, Clone)]
pub struct Call {
    pub id: String,
    pub sim_id: String,
    pub phone: Option<String>,
    pub direction: String, // "inbound" | "outbound"
    pub status: String,    // "ringing" | "active" | "ended" | "missed"
    pub started_at: NaiveDateTime,
    pub ended_at: Option<NaiveDateTime>,
    pub voice_otp: Option<String>,
}

impl Call {
    pub async fn insert(sim_id: &str, phone: Option<&str>, direction: &str) -> Result<String> {
        let pool = get_pool()?;
        let id = Uuid::new_v4().to_string();
        sqlx::query(
            r#"INSERT INTO calls (id, sim_id, phone, direction, status) VALUES (?, ?, ?, ?, 'ringing')"#,
        )
        .bind(&id)
        .bind(sim_id)
        .bind(phone)
        .bind(direction)
        .execute(pool)
        .await?;
        Ok(id)
    }

    pub async fn update_status(id: &str, status: &str) -> Result<()> {
        let pool = get_pool()?;
        // Use CURRENT_TIMESTAMP (UTC) to match started_at which is also stored in UTC
        if status == "ended" || status == "missed" {
            sqlx::query(
                r#"UPDATE calls SET status = ?, ended_at = CURRENT_TIMESTAMP WHERE id = ?"#,
            )
            .bind(status)
            .bind(id)
            .execute(pool)
            .await?;
        } else {
            sqlx::query(r#"UPDATE calls SET status = ? WHERE id = ?"#)
                .bind(status)
                .bind(id)
                .execute(pool)
                .await?;
        }
        Ok(())
    }

    /// Update the phone number on an existing call record (e.g. when +CLIP: arrives after RING).
    pub async fn update_phone(id: &str, phone: &str) -> Result<()> {
        let pool = get_pool()?;
        sqlx::query(r#"UPDATE calls SET phone = ? WHERE id = ?"#)
            .bind(phone)
            .bind(id)
            .execute(pool)
            .await?;
        Ok(())
    }

    pub async fn phone_of(id: &str) -> Result<Option<String>> {
        let pool = get_pool()?;
        let phone: Option<Option<String>> = sqlx::query_scalar("SELECT phone FROM calls WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?;
        Ok(phone.flatten())
    }

    /// Whether the call is not marked ended and started less than `max_age_secs` ago (`None`: any age).
    pub async fn is_live(id: &str, max_age_secs: Option<u64>) -> Result<bool> {
        let pool = get_pool()?;
        let live: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM calls WHERE id = ? AND status NOT IN ('ended', 'missed') \
             AND (? IS NULL OR started_at >= datetime('now', '-' || ? || ' seconds'))",
        )
        .bind(id)
        .bind(max_age_secs.map(|secs| secs as i64))
        .bind(max_age_secs.map(|secs| secs as i64))
        .fetch_optional(pool)
        .await?;
        Ok(live.is_some())
    }

    pub async fn query_by_sim(sim_id: &str, limit: i64) -> Result<Vec<Self>> {
        let pool = get_pool()?;
        let calls = sqlx::query_as(
                r#"SELECT id, sim_id, phone, direction, status, started_at, ended_at, voice_otp
               FROM calls WHERE sim_id = ? ORDER BY started_at DESC LIMIT ?"#,
        )
        .bind(sim_id)
        .bind(limit)
        .fetch_all(pool)
        .await?;
        Ok(calls)
    }

    pub async fn query_all(limit: i64, offset: i64) -> Result<(Vec<Self>, i64)> {
        let pool = get_pool()?;
        let calls = sqlx::query_as(
                r#"SELECT id, sim_id, phone, direction, status, started_at, ended_at, voice_otp
               FROM calls ORDER BY started_at DESC LIMIT ? OFFSET ?"#,
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM calls")
            .fetch_one(pool)
            .await?;
        Ok((calls, total))
    }

    /// Find the most recent ringing/active inbound call for a SIM.
    #[allow(dead_code)]
    pub async fn find_active_inbound(sim_id: &str) -> Result<Option<Self>> {
        let pool = get_pool()?;
        let call = sqlx::query_as(
                r#"SELECT id, sim_id, phone, direction, status, started_at, ended_at, voice_otp
               FROM calls WHERE sim_id = ? AND direction = 'inbound'
               AND status IN ('ringing', 'active')
               ORDER BY started_at DESC LIMIT 1"#,
        )
        .bind(sim_id)
        .fetch_optional(pool)
        .await?;
        Ok(call)
    }

    /// Save a raw recording blob for a call.
    pub async fn save_recording(id: &str, data: &[u8]) -> Result<()> {
        let pool = get_pool()?;
        sqlx::query(r#"UPDATE calls SET recording = ? WHERE id = ?"#)
            .bind(data)
            .bind(id)
            .execute(pool)
            .await?;
        Ok(())
    }

    pub(crate) async fn save_voice_otp(id: &str, progress: &crate::transcribe::VoiceOtpProgress) -> Result<()> {
        Self::save_voice_otp_in_pool(get_pool()?, id, progress).await
    }

    async fn save_voice_otp_in_pool(pool: &SqlitePool, id: &str, progress: &crate::transcribe::VoiceOtpProgress) -> Result<()> {
        sqlx::query("UPDATE calls SET voice_otp = ? WHERE id = ?")
            .bind(serde_json::to_string(progress)?)
            .bind(id)
            .execute(pool)
            .await?;
        Ok(())
    }

    async fn interrupt_voice_otp_in_pool(pool: &SqlitePool) -> Result<()> {
        sqlx::query("UPDATE calls SET voice_otp = json_set(voice_otp, '$.state', 'interrupted',
                '$.error', 'Gateway restarted before the local voice flow completed'),
                status = CASE WHEN status IN ('active', 'ringing') THEN 'ended' ELSE status END,
                ended_at = COALESCE(ended_at, CURRENT_TIMESTAMP)
            WHERE voice_otp IS NOT NULL AND json_valid(voice_otp)
                AND json_extract(voice_otp, '$.state') NOT IN ('completed', 'failed', 'cancelled', 'interrupted')")
            .execute(pool).await?;
        Ok(())
    }

    pub(crate) async fn save_prompt_recording(id: &str, data: &[u8]) -> Result<()> {
        sqlx::query("UPDATE calls SET prompt_recording = ? WHERE id = ?")
            .bind(data).bind(id).execute(get_pool()?).await?;
        Ok(())
    }

    pub(crate) async fn get_prompt_recording(id: &str) -> Result<Option<Vec<u8>>> {
        let row: Option<(Vec<u8>,)> = sqlx::query_as(
            "SELECT prompt_recording FROM calls WHERE id = ? AND prompt_recording IS NOT NULL",
        ).bind(id).fetch_optional(get_pool()?).await?;
        Ok(row.map(|(data,)| data))
    }

    /// Fetch the raw recording blob for a call. Returns `None` if no recording exists.
    pub async fn get_recording(id: &str) -> Result<Option<Vec<u8>>> {
        let pool = get_pool()?;
        let row: Option<(Vec<u8>,)> =
            sqlx::query_as(r#"SELECT recording FROM calls WHERE id = ? AND recording IS NOT NULL"#)
                .bind(id)
                .fetch_optional(pool)
                .await?;
        Ok(row.map(|(data,)| data))
    }

    /// Save the speech-recognition transcript for a call.
    pub async fn save_transcript(id: &str, text: &str) -> Result<()> {
        let pool = get_pool()?;
        sqlx::query(r#"UPDATE calls SET transcript = ? WHERE id = ?"#)
            .bind(text)
            .bind(id)
            .execute(pool)
            .await?;
        Ok(())
    }

    /// Fetch the transcript for a call. Returns `None` if not yet transcribed.
    pub async fn get_transcript(id: &str) -> Result<Option<String>> {
        let pool = get_pool()?;
        let row: Option<(String,)> = sqlx::query_as(
            r#"SELECT transcript FROM calls WHERE id = ? AND transcript IS NOT NULL"#,
        )
        .bind(id)
        .fetch_optional(pool)
        .await?;
        Ok(row.map(|(text,)| text))
    }
}

/// Deletes the SMS and call history of a SIM that left its port; returns (sms, calls) removed.
pub async fn delete_sim_history(sim_id: &str) -> Result<(u64, u64)> {
    let mut tx = get_pool()?.begin().await?;
    let sms = sqlx::query("DELETE FROM sms WHERE sim_id = ?").bind(sim_id).execute(&mut *tx).await?.rows_affected();
    let calls = sqlx::query("DELETE FROM calls WHERE sim_id = ?").bind(sim_id).execute(&mut *tx).await?.rows_affected();
    tx.commit().await?;
    if let Err(error) = Contact::delete_contacts_without_messages().await {
        log::warn!("Failed to clean up contacts after deleting SIM {} history: {}", sim_id, error);
    }
    Ok((sms, calls))
}

impl Sms {
    /// Delete all SMS rows belonging to one SIM or one phone/contact.
    pub async fn delete_all_by_scope(
        sim_id: Option<&str>,
        phone_number: Option<&str>,
    ) -> Result<u64> {
        let pool = get_pool()?;
        let (column, value) = match (sim_id, phone_number) {
            (Some(sim_id), None) => ("sim_id", sim_id),
            (None, Some(phone_number)) => ("contact_id", phone_number),
            _ => return Err(anyhow::anyhow!("Specify exactly one of sim_id or phone_number")),
        };

        let query = format!("DELETE FROM sms WHERE {} = ?", column);
        let result = sqlx::query(&query).bind(value).execute(pool).await?;
        Ok(result.rows_affected())
    }

    /// Delete one SMS, optionally requiring matching SIM and phone/contact ID.
    pub async fn delete_by_id_scoped(
        id: i64,
        sim_id: Option<&str>,
        phone_number: Option<&str>,
    ) -> Result<bool> {
        let pool = get_pool()?;
        let mut query = String::from("DELETE FROM sms WHERE id = ?");
        if sim_id.is_some() {
            query.push_str(" AND sim_id = ?");
        }
        if phone_number.is_some() {
            query.push_str(" AND contact_id = ?");
        }

        let mut request = sqlx::query(&query).bind(id);
        if let Some(sim_id) = sim_id {
            request = request.bind(sim_id);
        }
        if let Some(phone_number) = phone_number {
            request = request.bind(phone_number);
        }

        Ok(request.execute(pool).await?.rows_affected() > 0)
    }

    pub async fn count() -> Result<i64> {
        let pool = get_pool()?;
        let count = sqlx::query_scalar(
            r#"
            SELECT COUNT(*) FROM sms
            "#,
        )
        .fetch_one(pool)
        .await?;
        Ok(count)
    }

    pub async fn count_by_contact_id(contact_id: &str) -> Result<i64> {
        let pool = get_pool()?;
        let count = sqlx::query_scalar(
            r#"
            SELECT COUNT(*) FROM sms WHERE contact_id = ?
            "#,
        )
        .bind(contact_id)
        .fetch_one(pool)
        .await?;
        Ok(count)
    }

    pub async fn count_by_sim_id() -> Result<Vec<SimSmsStat>> {
        let pool = get_pool()?;
        let rows = sqlx::query_as::<_, SimSmsStat>(
            r#"
            SELECT
                t.sim_id,
                SUM(t.recv) AS recv,
                SUM(t.sent) AS sent,
                SUM(t.calls_in) AS calls_in,
                SUM(t.calls_out) AS calls_out,
                sc.phone_number
            FROM (
                SELECT sim_id, CASE WHEN send = 0 THEN 1 ELSE 0 END AS recv, CASE WHEN send = 1 THEN 1 ELSE 0 END AS sent,
                       0 AS calls_in, 0 AS calls_out
                FROM sms
                UNION ALL
                SELECT sim_id, 0, 0, CASE WHEN direction = 'inbound' THEN 1 ELSE 0 END, CASE WHEN direction = 'outbound' THEN 1 ELSE 0 END
                FROM calls
            ) t
            LEFT JOIN sim_cards sc ON t.sim_id = sc.id
            GROUP BY t.sim_id
            "#,
        )
        .fetch_all(pool)
        .await?;
        Ok(rows)
    }

    /// Retrieves paginated SMS records
    pub async fn paginate(page: u32, per_page: u32) -> Result<(Vec<Self>, i64)> {
        if page == 0 {
            return Err(anyhow::anyhow!("Page number must be greater than 0"));
        }
        let offset = (page - 1) * per_page;
        let pool = get_pool()?;

        let sms_list = sqlx::query_as(
            r#"
            SELECT id, contact_id, timestamp, message, sim_id, send, status, 
                   uploaded_to_platform, platform_item_id, platform_uploaded_at, platform_response
            FROM sms 
            ORDER BY timestamp DESC
            LIMIT ? OFFSET ?
            "#,
        )
        .bind(per_page as i32)
        .bind(offset as i32)
        .fetch_all(pool)
        .await?;

        let total = Sms::count().await?;

        Ok((sms_list, total))
    }
    pub async fn paginate_by_contact_id(
        contact_id: &str,
        sim_id: Option<&str>,
        page: u32,
        per_page: u32,
    ) -> Result<(Vec<Self>, i64)> {
        let sms_list = Self::page_by_contact_in_pool(get_pool()?, contact_id, sim_id, page, per_page).await?;
        let total = Sms::count_by_contact_id(contact_id).await?;
        Ok((sms_list, total))
    }

    async fn page_by_contact_in_pool(
        pool: &SqlitePool,
        contact_id: &str,
        sim_id: Option<&str>,
        page: u32,
        per_page: u32,
    ) -> Result<Vec<Self>> {
        if page == 0 {
            return Err(anyhow::anyhow!("Page number must be greater than 0"));
        }
        let offset = (page - 1) * per_page;

        let mut tx = pool.begin().await?;

        let sms_list = sqlx::query_as(
            r#"
            SELECT id, contact_id, timestamp, message, sim_id, send, status, 
                   uploaded_to_platform, platform_item_id, platform_uploaded_at, platform_response
            FROM sms 
            WHERE contact_id = ? AND (? IS NULL OR sim_id = ?)
            ORDER BY timestamp DESC, id DESC
            LIMIT ? OFFSET ?
            "#,
        )
        .bind(contact_id)
        .bind(sim_id)
        .bind(sim_id)
        .bind(per_page as i32)
        .bind(offset as i32)
        .fetch_all(&mut *tx)
        .await?;

        if page == 1 {
            sqlx::query(
                r#"
                UPDATE sms
                SET status = ?
                WHERE contact_id = ? AND status = ? AND (? IS NULL OR sim_id = ?)
                "#,
            )
            .bind(SmsStatus::Read as i32)
            .bind(contact_id)
            .bind(SmsStatus::Unread as i32)
            .bind(sim_id)
            .bind(sim_id)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(sms_list)
    }

    /// Paginated inbox (send=false) or sent (send=true) view, with contact name resolved;
    /// `sim_id` limits it to one SIM.
    pub async fn paginate_by_direction(
        send: bool,
        sim_id: Option<&str>,
        page: u32,
        per_page: u32,
    ) -> Result<(Vec<SmsRow>, i64)> {
        if page == 0 {
            return Err(anyhow::anyhow!("Page number must be greater than 0"));
        }
        let offset = (page - 1) * per_page;
        let pool = get_pool()?;

        let rows = sqlx::query_as::<_, SmsRow>(
            r#"
            SELECT s.id, s.contact_id,
                   COALESCE(c.name, s.contact_id) AS contact_name,
                   s.timestamp, s.message, s.sim_id, s.send, s.status
            FROM sms s
            LEFT JOIN contacts c ON s.contact_id = c.id
            WHERE s.send = ? AND (? IS NULL OR s.sim_id = ?)
            ORDER BY s.timestamp DESC, s.id DESC
            LIMIT ? OFFSET ?
            "#,
        )
        .bind(send)
        .bind(sim_id)
        .bind(sim_id)
        .bind(per_page as i64)
        .bind(offset as i64)
        .fetch_all(pool)
        .await?;

        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sms WHERE send = ? AND (? IS NULL OR sim_id = ?)")
            .bind(send)
            .bind(sim_id)
            .bind(sim_id)
            .fetch_one(pool)
            .await?;

        Ok((rows, total))
    }

    pub async fn insert(&self) -> Result<i64> {
        let pool = get_pool()?;
        let sms_id = sqlx::query_scalar::<_, i64>(
            r#"
            INSERT INTO sms (contact_id, timestamp, message, sim_id, send, status,
                             uploaded_to_platform, platform_item_id, platform_uploaded_at, platform_response)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id
            "#,
        )
        .bind(&self.contact_id)
        .bind(self.timestamp)
        .bind(&self.message)
        .bind(&self.sim_id)
        .bind(self.send)
        .bind(self.status as i32)
        .bind(self.uploaded_to_platform)
        .bind(&self.platform_item_id)
        .bind(self.platform_uploaded_at)
        .bind(&self.platform_response)
        .fetch_one(pool)
        .await?;

        Ok(sms_id)
    }
    pub async fn query_unread_by_contact_id(contact_id: &str) -> Result<Vec<Self>> {
        let pool = get_pool()?;
        let mut tx = pool.begin().await?;
        let sms_list = sqlx::query_as(
            r#"
            SELECT id, contact_id, timestamp, message, sim_id, send, status, 
                   uploaded_to_platform, platform_item_id, platform_uploaded_at, platform_response
            FROM sms 
            WHERE contact_id = ? AND status = ?
            ORDER BY timestamp DESC
            "#,
        )
        .bind(contact_id)
        .bind(SmsStatus::Unread as i32)
        .fetch_all(&mut *tx)
        .await?;

        sqlx::query(
            r#"
                UPDATE sms
                SET status = ?
                WHERE contact_id = ? AND status = ?
                "#,
        )
        .bind(SmsStatus::Read as i32)
        .bind(contact_id)
        .bind(SmsStatus::Unread as i32)
        .execute(&mut *tx)
        .await?;

        Ok(sms_list)
    }

    /// Incoming SMS on a SIM with id greater than `after_id`, joined with the sender name.
    pub async fn incoming_after_id(sim_id: &str, after_id: i64) -> Result<Vec<(String, String)>> {
        let pool = get_pool()?;
        Ok(sqlx::query_as(
            "SELECT COALESCE(c.name, s.contact_id), s.message FROM sms s LEFT JOIN contacts c ON c.id = s.contact_id \
             WHERE s.sim_id = ? AND s.send = 0 AND s.id > ? ORDER BY s.id",
        )
        .bind(sim_id)
        .bind(after_id)
        .fetch_all(pool)
        .await?)
    }

    pub async fn max_id() -> Result<i64> {
        let pool = get_pool()?;
        Ok(sqlx::query_scalar::<_, Option<i64>>("SELECT MAX(id) FROM sms").fetch_one(pool).await?.unwrap_or(0))
    }

    pub async fn find_latest_incoming_by_sim_id(sim_id: &str) -> Result<Option<Self>> {
        let pool = get_pool()?;
        let sms = sqlx::query_as(
            r#"
            SELECT id, contact_id, timestamp, message, sim_id, send, status, 
                   uploaded_to_platform, platform_item_id, platform_uploaded_at, platform_response
            FROM sms
            WHERE sim_id = ? AND send = 0
            ORDER BY timestamp DESC, id DESC
            LIMIT 1
            "#,
        )
        .bind(sim_id)
        .fetch_optional(pool)
        .await?;
        Ok(sms)
    }

    /// Find the latest incoming SMS row id by SIM and message body.
    pub async fn find_latest_incoming_id_by_sim_message(
        sim_id: &str,
        message: &str,
    ) -> Result<Option<i64>> {
        let pool = get_pool()?;
        let sms_id = sqlx::query_scalar(
            r#"
            SELECT id
            FROM sms
            WHERE sim_id = ? AND message = ? AND send = 0
            ORDER BY timestamp DESC, id DESC
            LIMIT 1
            "#,
        )
        .bind(sim_id)
        .bind(message)
        .fetch_optional(pool)
        .await?;
        Ok(sms_id)
    }

    pub async fn _update_status(&self, status: SmsStatus) -> Result<()> {
        let pool = get_pool()?;
        sqlx::query(
            r#"
            UPDATE sms
            SET status = ?
            WHERE id = ?
            "#,
        )
        .bind(status as i32)
        .bind(self.id)
        .execute(pool)
        .await?;

        Ok(())
    }

    pub async fn update_status_by_id(id: i64, status: SmsStatus) -> Result<()> {
        let pool = get_pool()?;
        sqlx::query(
            r#"
            UPDATE sms
            SET status = ?
            WHERE id = ?
            "#,
        )
        .bind(status as i32)
        .bind(id)
        .execute(pool)
        .await?;

        Ok(())
    }

    fn resolve_platform_item_id(
        explicit_item_id: Option<&str>,
        resolved_item_id: Option<String>,
        phone_num: &str,
    ) -> Result<String> {
        if let Some(item_id) = explicit_item_id {
            return Ok(item_id.to_string());
        }

        match resolved_item_id {
            Some(item_id) => Ok(item_id),
            None => Err(anyhow::anyhow!(
                "No platform item found for phone_num: {}",
                phone_num
            )),
        }
    }

    /// Mark SMS records with the latest platform upload attempt result.
    pub async fn mark_platform_attempt_by_phone_message(
        phone_num: &str,
        sim_id: &str,
        messages: &[String],
        explicit_item_id: Option<&str>,
        uploaded_to_platform: bool,
        platform_response: Option<String>,
    ) -> Result<()> {
        let pool = get_pool()?;
        let resolved_item_id = if explicit_item_id.is_some() {
            None
        } else {
            FirefoxPlatformItem::find_latest_item_for_phone(phone_num).await?
        };
        let platform_item_id =
            Self::resolve_platform_item_id(explicit_item_id, resolved_item_id, phone_num)?;

        for message in messages {
            sqlx::query(
                r#"
                UPDATE sms
                SET uploaded_to_platform = ?,
                    platform_item_id = ?,
                    platform_uploaded_at = datetime('now'),
                    platform_response = ?
                WHERE id = (
                    SELECT id
                    FROM sms
                    WHERE sim_id = ?
                      AND message = ?
                      AND send = 0
                      AND (platform_item_id IS NULL OR platform_item_id = ? OR (uploaded_to_platform = 0 AND ?))
                      AND NOT (uploaded_to_platform = 1 AND NOT ?)
                    ORDER BY timestamp DESC, id DESC
                    LIMIT 1
                )
                "#,
            )
            .bind(uploaded_to_platform)
            .bind(&platform_item_id)
            .bind(&platform_response)
            .bind(sim_id)
            .bind(message)
            .bind(&platform_item_id)
            .bind(uploaded_to_platform)
            .bind(uploaded_to_platform)
            .execute(pool)
            .await?;
        }

        Ok(())
    }

    /// Find SMS records that were recently inserted for a SIM card
    /// Whether this SIM's same incoming text was accepted by a platform in the last hour, or a
    /// text without any service name carries a code already accepted. Services resend a code in
    /// other words (Facebook "Your verification code for the session is: 08114" after "08114 is
    /// your Facebook code"); the nameless wording went to the number's next order (UK: a Facebook
    /// code filled an Amazon order, whose real OTP was then refused with 已回码或释放). A resend
    /// naming its service still goes out: Facebook reuses a code for the next Facebook order.
    pub async fn was_uploaded(sim_id: &str, message: &str) -> Result<bool> {
        let accepted: Vec<String> = sqlx::query_scalar(
            "SELECT message FROM sms WHERE sim_id = ? AND send = 0 AND uploaded_to_platform = 1
               AND platform_uploaded_at >= datetime('now', '-60 minutes') ORDER BY id DESC LIMIT 100",
        )
        .bind(sim_id)
        .fetch_all(get_pool()?)
        .await?;
        if accepted.iter().any(|text| text == message) {
            return Ok(true);
        }
        let Some(code) = message_code(message) else { return Ok(false) };
        if !accepted.iter().any(|text| message_code(text).as_ref() == Some(&code)) {
            return Ok(false);
        }
        Ok(!message_names_some_service(message).await?)
    }

    /// Received SMS of the last `minutes` that never reached a platform (e.g. the number was
    /// still unknown), oldest first.
    pub async fn find_recent_unuploaded(sim_id: &str, minutes: i64) -> Result<Vec<ModemSMS>> {
        let rows: Vec<(String, NaiveDateTime, String)> = sqlx::query_as(
            "SELECT contact_id, timestamp, message FROM sms
             WHERE sim_id = ? AND send = 0 AND uploaded_to_platform = 0 AND platform_response IS NULL
               AND timestamp >= datetime('now', 'localtime', ?)
             ORDER BY timestamp, id",
        )
        .bind(sim_id)
        .bind(format!("-{} minutes", minutes))
        .fetch_all(get_pool()?)
        .await?;
        Ok(rows.into_iter().map(|(contact, timestamp, message)| ModemSMS {
            contact, timestamp, message, send: false, sim_id: sim_id.to_string(),
        }).collect())
    }

    /// Stored welcome SMS for a SIM, newest first, so a missed number sync can be retried.
    pub async fn find_welcome_sms(sim_id: &str) -> Result<Vec<ModemSMS>> {
        let pool = get_pool()?;
        let rows: Vec<(String, NaiveDateTime, String)> = sqlx::query_as(
            "SELECT contact_id, timestamp, message FROM sms
             WHERE sim_id = ? AND send = 0 AND LOWER(message) LIKE '%welcome to three%'
             ORDER BY timestamp DESC LIMIT 3",
        )
        .bind(sim_id)
        .fetch_all(pool)
        .await?;
        Ok(rows.into_iter().map(|(contact, timestamp, message)| ModemSMS {
            contact, timestamp, message, send: false, sim_id: sim_id.to_string(),
        }).collect())
    }

    pub async fn find_recent_received_sms(sim_id: &str, limit: i32) -> Result<Vec<Self>> {
        let pool = get_pool()?;
        let sms_records = sqlx::query_as(
            r#"
            SELECT id, contact_id, timestamp, message, sim_id, send, status, 
                   uploaded_to_platform, platform_item_id, platform_uploaded_at, platform_response
            FROM sms
            WHERE sim_id = ? AND send = 0 AND uploaded_to_platform = 0
            ORDER BY timestamp DESC
            LIMIT ?
            "#,
        )
        .bind(sim_id)
        .bind(limit)
        .fetch_all(pool)
        .await?;

        Ok(sms_records)
    }

    /// Normalize failed SMS attempt rows to the currently active platform item for a phone/SIM.
    ///
    /// This is used to repair historical rows that were previously recorded with stale item IDs.
    pub async fn normalize_failed_item_mapping_for_phone(
        platform: &str,
        sim_id: &str,
        phone_num: &str,
        active_item_id: &str,
    ) -> Result<u64> {
        let pool = get_pool()?;

        // Look up the item name for the active item. Only remap SMS whose content
        // contains the item name, to avoid assigning a Yahoo message to Instagram, etc.
        let item_name = item_name(platform, active_item_id).await?;

        let Some(item_name) = item_name else {
            return Ok(0);
        };

        let result = sqlx::query(
            r#"
            UPDATE sms
            SET platform_item_id = ?
            WHERE sim_id = ?
              AND send = 0
              AND uploaded_to_platform = 0
              AND platform_item_id IS NOT NULL
              AND platform_item_id != ?
              AND timestamp > datetime('now', '-2 days')
              AND LOWER(message) LIKE '%' || LOWER(?) || '%'
            "#,
        )
        .bind(active_item_id)
        .bind(sim_id)
        .bind(active_item_id)
        .bind(item_name)
        .execute(pool)
        .await?;

        if result.rows_affected() > 0 {
            log::info!(
                "[数据修复] 已修正失败短信平台映射: sim_id={}, phone={}, active_item_id={}, affected={}",
                sim_id,
                phone_num,
                active_item_id,
                result.rows_affected()
            );
        }

        Ok(result.rows_affected())
    }
}

impl Contact {
    pub async fn query_all() -> Result<Vec<Self>> {
        let pool = get_pool()?;
        let contacts = sqlx::query_as("SELECT id, name FROM contacts")
            .fetch_all(pool)
            .await?;

        Ok(contacts)
    }
    pub async fn query_by_id(id: &str) -> Result<Self> {
        let pool = get_pool()?;
        let contact = sqlx::query_as("SELECT id, name FROM contacts WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await?;

        Ok(contact)
    }
    pub async fn insert(&self) -> Result<()> {
        let pool = get_pool()?;

        sqlx::query(
            r#"
            INSERT INTO contacts (id, name) VALUES (?, ?)
            "#,
        )
        .bind(&self.id)
        .bind(&self.name)
        .execute(pool)
        .await?;

        Ok(())
    }
    pub async fn find_or_create(&mut self) -> Result<()> {
        let pool = get_pool()?;

        let existing_id = sqlx::query_scalar::<_, Option<String>>(
            r#"
            SELECT id FROM contacts WHERE name = ?
            "#,
        )
        .bind(&self.name)
        .fetch_one(pool)
        .await;

        if let Ok(Some(id)) = existing_id {
            self.id = id;
            return Ok(());
        }

        sqlx::query(
            r#"
            INSERT INTO contacts (id, name) VALUES (?, ?)
            "#,
        )
        .bind(&self.id)
        .bind(&self.name)
        .execute(pool)
        .await?;

        Ok(())
    }

    pub async fn delete_contacts_without_messages() -> Result<u64> {
        let pool = get_pool()?;

        let affected_rows = sqlx::query(
            r#"
            DELETE FROM contacts 
            WHERE id NOT IN (SELECT DISTINCT contact_id FROM sms)
            "#,
        )
        .execute(pool)
        .await?;

        Ok(affected_rows.rows_affected())
    }
    pub async fn delete_by_id(id: &str) -> Result<bool> {
        let pool = get_pool()?;

        sqlx::query(
            r#"
            DELETE FROM sms WHERE contact_id = ?
            "#,
        )
        .bind(id)
        .execute(pool)
        .await?;

        let result = sqlx::query(
            r#"
            DELETE FROM contacts WHERE id = ?
            "#,
        )
        .bind(id)
        .execute(pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }
}

impl SimCard {
    /// 1. 根据条件查询
    pub async fn find_by_conditions(
        id: Option<&str>,
        imsi: Option<&str>,
        alias: Option<&str>,
        phone_number: Option<&str>,
    ) -> Result<Vec<Self>> {
        let pool = get_pool()?;
        let mut query = String::from(
            "SELECT id, imsi, phone_number, phone_number_source, operator_name, alias, country_code, created_at, updated_at FROM sim_cards WHERE 1=1",
        );
        let mut binds = Vec::new();

        if let Some(id) = id {
            query.push_str(" AND id = ?");
            binds.push(id);
        }
        if let Some(imsi) = imsi {
            query.push_str(" AND imsi = ?");
            binds.push(imsi);
        }
        if let Some(alias) = alias {
            query.push_str(" AND alias = ?");
            binds.push(alias);
        }
        if let Some(phone_number) = phone_number {
            query.push_str(" AND phone_number = ?");
            binds.push(phone_number);
        }

        let mut query_builder = sqlx::query_as::<_, SimCard>(&query);
        for bind in binds {
            query_builder = query_builder.bind(bind);
        }

        Ok(query_builder.fetch_all(pool).await?)
    }

    /// 2. 更新国家代码（火狐狸平台）
    pub async fn update_country_code(&mut self, country_code: Option<String>) -> Result<()> {
        let pool = get_pool()?;
        self.country_code = country_code.clone();
        sqlx::query(
            "UPDATE sim_cards SET country_code = ?, updated_at = CURRENT_TIMESTAMP WHERE id = ?",
        )
        .bind(&country_code)
        .bind(&self.id)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 3. 更新手机号
    pub async fn update_phone_number(&mut self, phone_number: Option<String>) -> Result<()> {
        let guard = Self::lock_phone_number(&self.id).await;
        self.update_phone_number_locked(phone_number, &guard).await
    }

    pub(crate) async fn lock_phone_number(id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        static LOCKS: LazyLock<Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> =
            LazyLock::new(Default::default);
        let lock = {
            let mut locks = LOCKS.lock().unwrap_or_else(|error| error.into_inner());
            locks.retain(|_, lock| lock.strong_count() > 0);
            match locks.get(id).and_then(Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(tokio::sync::Mutex::new(()));
                    locks.insert(id.to_string(), Arc::downgrade(&lock));
                    lock
                }
            }
        };
        lock.lock_owned().await
    }

    pub(crate) async fn update_phone_number_locked(
        &mut self,
        phone_number: Option<String>,
        _guard: &tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<()> {
        let pool = get_pool()?;
        sqlx::query(
            "UPDATE sim_cards SET phone_number = ?, phone_number_source = 'manual', updated_at = CURRENT_TIMESTAMP WHERE id = ?",
        )
        .bind(&phone_number)
        .bind(&self.id)
        .execute(pool)
        .await?;
        self.phone_number = phone_number;
        self.phone_number_source = Some("manual".to_string());
        Ok(())
    }

    /// 4. 更新别名
    pub async fn update_alias(&mut self, alias: Option<String>) -> Result<()> {
        let pool = get_pool()?;
        self.alias = alias.clone();
        sqlx::query("UPDATE sim_cards SET alias = ?, updated_at = CURRENT_TIMESTAMP WHERE id = ?")
            .bind(&alias)
            .bind(&self.id)
            .execute(pool)
            .await?;
        Ok(())
    }

    /// 5. 删除
    pub async fn delete(&self) -> Result<bool> {
        SimCard::delete_by_id(&self.id).await
    }

    /// 5b. 根据 ID 删除
    pub async fn delete_by_id(id: &str) -> Result<bool> {
        let pool = get_pool()?;
        let result = sqlx::query("DELETE FROM sim_cards WHERE id = ?")
            .bind(id)
            .execute(pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 6. 新增 - 批量插入
    pub async fn bulk_insert(sim_cards: &[Self]) -> Result<()> {
        if sim_cards.is_empty() {
            return Ok(());
        }

        let pool = get_pool()?;
        let mut transaction = pool.begin().await?;

        for chunk in sim_cards.chunks(MAX_BATCH_SIZE) {
            let mut query_builder = QueryBuilder::new(
                "INSERT INTO sim_cards (id, imsi, phone_number, phone_number_source, operator_name, alias, country_code, created_at, updated_at) ",
            );
            query_builder.push_values(chunk, |mut b, sim_card| {
                b.push_bind(&sim_card.id)
                    .push_bind(&sim_card.imsi)
                    .push_bind(&sim_card.phone_number)
                    .push_bind(&sim_card.phone_number_source)
                    .push_bind(&sim_card.operator_name)
                    .push_bind(&sim_card.alias)
                    .push_bind(&sim_card.country_code)
                    .push_bind(sim_card.created_at)
                    .push_bind(sim_card.updated_at);
            });
            query_builder.build().execute(&mut *transaction).await?;
        }

        transaction.commit().await?;
        Ok(())
    }

    /// 7. 新增 - 单条插入（调用批量插入）
    pub async fn insert(&self) -> Result<()> {
        Self::bulk_insert(std::slice::from_ref(self)).await
    }

    /// 8. 查询全部. The table keeps every SIM a pool ever presented (UK 12-28: 77,000 rows,
    /// 2.3 s per read): use `find_by_id` / `query_by_ids` / `query_listed` wherever possible.
    pub async fn query_all() -> Result<Vec<Self>> {
        let pool = get_pool()?;
        let sim_cards = sqlx::query_as::<_, SimCard>(
            "SELECT id, imsi, phone_number, phone_number_source, operator_name, alias, country_code, created_at, updated_at FROM sim_cards ORDER BY created_at"
        )
        .fetch_all(pool)
        .await?;
        Ok(sim_cards)
    }

    pub async fn find_by_id(id: &str) -> Result<Option<Self>> {
        Ok(Self::find_by_conditions(Some(id), None, None, None).await?.into_iter().next())
    }

    pub async fn query_by_ids(ids: &[String]) -> Result<Vec<Self>> {
        let mut cards = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(500) {
            let refs: Vec<&str> = chunk.iter().map(String::as_str).collect();
            cards.extend(Self::get_by_ids(&refs).await?.into_values());
        }
        Ok(cards)
    }

    /// ICCIDs whose number is one of `phones`.
    pub async fn ids_for_phones(phones: &[&str]) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        for chunk in phones.chunks(500) {
            let mut query = QueryBuilder::new("SELECT id FROM sim_cards WHERE phone_number IN (");
            let mut separated = query.separated(", ");
            for phone in chunk {
                separated.push_bind(*phone);
            }
            separated.push_unseparated(")");
            ids.extend(query.build_query_scalar::<String>().fetch_all(get_pool()?).await?);
        }
        Ok(ids)
    }

    /// The cards the panel lists: SIMs with messages, calls or platform marks, plus `ids` (the SIMs in ports).
    pub async fn query_listed(ids: &[String]) -> Result<Vec<Self>> {
        let mut cards: Vec<Self> = sqlx::query_as(
            "SELECT id, imsi, phone_number, phone_number_source, operator_name, alias, country_code, created_at, updated_at FROM sim_cards
             WHERE id IN (SELECT sim_id FROM sms UNION SELECT sim_id FROM calls UNION SELECT sim_id FROM sim_platforms)
                OR COALESCE(alias, '') != ''
             ORDER BY created_at",
        )
        .fetch_all(get_pool()?)
        .await?;
        let listed: HashSet<String> = cards.iter().map(|card| card.id.clone()).collect();
        let missing: Vec<String> = ids.iter().filter(|id| !listed.contains(*id)).cloned().collect();
        cards.extend(Self::query_by_ids(&missing).await?);
        Ok(cards)
    }

    /// 工具方法：获取有效别名（非数据库操作）
    pub fn get_effective_alias(&self) -> String {
        self.alias
            .as_ref()
            .filter(|a| !a.trim().is_empty())
            .cloned()
            .or_else(|| {
                self.phone_number
                    .as_ref()
                    .filter(|p| !p.trim().is_empty())
                    .cloned()
            })
            .unwrap_or_else(|| format!("SIM-{}", &self.id[self.id.len().saturating_sub(4)..]))
    }

    /// 兼容性方法：根据ID批量查询（返回HashMap）
    pub async fn get_by_ids(ids: &[&str]) -> Result<HashMap<String, Self>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }

        let pool = get_pool()?;
        let mut query_builder = QueryBuilder::new(
            "SELECT id, imsi, phone_number, phone_number_source, operator_name, alias, country_code, created_at, updated_at FROM sim_cards WHERE id IN ("
        );
        let mut separated = query_builder.separated(", ");
        for id in ids {
            separated.push_bind(id);
        }
        separated.push_unseparated(")");

        let sim_cards: Vec<SimCard> = query_builder.build_query_as().fetch_all(pool).await?;
        Ok(sim_cards.into_iter().map(|s| (s.id.clone(), s)).collect())
    }

    /// 兼容性方法：查找或创建（带手机号）
    pub async fn find_or_create_with_phone(
        id: &str,
        imsi: Option<String>,
        phone_number: Option<String>,
    ) -> Result<Self> {
        let id = crate::esim::normalize_iccid(id);
        let existing = Self::find_by_conditions(Some(&id), None, None, None).await?;

        if !existing.is_empty() {
            Self::backfill_identity_in_pool(get_pool()?, &id, imsi.as_deref(), phone_number.as_deref()).await?;
            return Self::find_by_conditions(Some(&id), None, None, None).await?
                .into_iter().next().ok_or_else(|| anyhow::anyhow!("SIM card disappeared during identity refresh"));
        }

        // Older builds stored the modem's trailing F padding in the primary key.
        let padded = format!("{}F", id);
        if let Some(_old) = Self::find_by_conditions(Some(&padded), None, None, None).await?.into_iter().next() {
            let pool = get_pool()?;
            sqlx::query("UPDATE sms SET sim_id = ? WHERE sim_id = ?")
                .bind(&id)
                .bind(&padded)
                .execute(pool)
                .await?;
            sqlx::query("UPDATE sim_cards SET id = ? WHERE id = ?")
                .bind(&id)
                .bind(&padded)
                .execute(pool)
                .await?;
            Self::backfill_identity_in_pool(pool, &id, imsi.as_deref(), phone_number.as_deref()).await?;
            return Self::find_by_conditions(Some(&id), None, None, None).await?
                .into_iter().next().ok_or_else(|| anyhow::anyhow!("SIM card disappeared while removing ICCID padding"));
        }

        // Only create new SIM card with baseband phone_number on first initialization
        let now = chrono::Utc::now().naive_utc();
        let sim_card = SimCard {
            id: id.clone(),
            imsi,
            phone_number_source: phone_number.as_deref().filter(|phone| !phone.is_empty()).map(|_| "sim_read".to_string()),
            phone_number,
            operator_name: None,
            alias: None,
            country_code: None,
            created_at: now,
            updated_at: now,
        };
        sim_card.insert().await?;
        if sim_card.phone_number.as_deref().is_some_and(|phone| !phone.is_empty()) {
            sqlx::query("UPDATE sim_cards SET phone_number_source = COALESCE(phone_number_source, 'sim_read') WHERE id = ?")
                .bind(&id).execute(get_pool()?).await?;
        }
        Ok(sim_card)
    }

    pub(crate) fn accepts_welcome_sms_number(&self, phone: &str) -> bool {
        !matches!(self.phone_number_source.as_deref(), Some("manual" | "welcome_sms"))
            && self.phone_number.as_deref().is_none_or(|current| {
                current.trim().is_empty()
                    || crate::phone_number::normalize_msisdn(current) == phone
            })
    }

    pub(crate) async fn save_welcome_sms_identity(&self, phone: &str, operator: &str) -> Result<bool> {
        Self::save_welcome_sms_identity_in_pool(get_pool()?, self, phone, operator).await
    }

    async fn save_welcome_sms_identity_in_pool(pool: &SqlitePool, card: &Self, phone: &str, operator: &str) -> Result<bool> {
        if !card.accepts_welcome_sms_number(phone) {
            return Ok(false);
        }
        let updated = sqlx::query(
            "UPDATE sim_cards SET phone_number = ?, phone_number_source = 'welcome_sms',
             operator_name = ?, updated_at = CURRENT_TIMESTAMP
             WHERE id = ? AND phone_number IS ? AND phone_number_source IS ?",
        ).bind(phone).bind(operator).bind(&card.id)
            .bind(&card.phone_number).bind(&card.phone_number_source).execute(pool).await?;
        Ok(updated.rows_affected() == 1)
    }

    /// Drops dummy own-numbers (e.g. "440000000000") read from SIMs so number lookup treats them as missing.
    async fn clear_placeholder_numbers_in_pool(pool: &SqlitePool) -> Result<()> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT id, phone_number FROM sim_cards WHERE phone_number_source = 'sim_read' AND phone_number IS NOT NULL",
        ).fetch_all(pool).await?;
        for (id, phone) in rows.into_iter().filter(|(_, phone)| crate::phone_number::is_placeholder_msisdn(phone)) {
            sqlx::query("UPDATE sim_cards SET phone_number = NULL, phone_number_source = NULL WHERE id = ? AND phone_number = ?")
                .bind(&id).bind(&phone).execute(pool).await?;
            log::info!("Cleared placeholder SIM number {} on {}", phone, id);
        }
        Ok(())
    }

    async fn backfill_identity_in_pool(pool: &SqlitePool, id: &str, imsi: Option<&str>, phone: Option<&str>) -> Result<()> {
        sqlx::query(
            "UPDATE sim_cards SET imsi = COALESCE(?1, imsi),
             phone_number = CASE WHEN COALESCE(phone_number, '') = ''
                 AND COALESCE(phone_number_source, '') != 'manual' AND COALESCE(?2, '') != ''
                 THEN ?2 ELSE phone_number END,
             phone_number_source = CASE WHEN COALESCE(phone_number, '') = ''
                 AND COALESCE(phone_number_source, '') != 'manual' AND COALESCE(?2, '') != ''
                 THEN 'sim_read' ELSE phone_number_source END,
             updated_at = CURRENT_TIMESTAMP
             WHERE id = ?3 AND ((?1 IS NOT NULL AND COALESCE(imsi, '') != ?1)
                 OR (COALESCE(phone_number, '') = '' AND COALESCE(phone_number_source, '') != 'manual'
                     AND COALESCE(?2, '') != ''))",
        ).bind(imsi).bind(phone).bind(id).execute(pool).await?;
        Ok(())
    }
}

#[derive(Debug, FromRow, Deserialize, Serialize, Default, Clone)]
pub struct FirefoxBatchUpload {
    pub id: i64,
    pub batch_id: String,
    pub country_id: String,
    pub phone_numbers: String,
    pub created_at: Option<chrono::NaiveDateTime>,
    pub platform: String,
}

impl FirefoxBatchUpload {
    pub async fn insert(platform: &str, batch_id: &str, country_id: &str, phone_numbers: &[String]) -> Result<()> {
        let pool = get_pool()?;
        sqlx::query(
            "INSERT INTO firefox_batch_uploads (batch_id, country_id, phone_numbers, platform) VALUES (?, ?, ?, ?)",
        )
        .bind(batch_id)
        .bind(country_id)
        .bind(phone_numbers.join(","))
        .bind(platform)
        .execute(pool)
        .await?;
        Ok(())
    }

    #[allow(dead_code)]
    pub async fn query_by_country(country_id: &str) -> Result<Vec<Self>> {
        let pool = get_pool()?;
        let uploads = sqlx::query_as(
            "SELECT id, batch_id, country_id, phone_numbers, created_at, platform FROM firefox_batch_uploads WHERE country_id = ? ORDER BY created_at DESC",
        )
        .bind(country_id)
        .fetch_all(pool)
        .await?;
        Ok(uploads)
    }

    pub async fn query_recent(limit: i64) -> Result<Vec<Self>> {
        let pool = get_pool()?;
        let uploads = sqlx::query_as(
            "SELECT id, batch_id, country_id, phone_numbers, created_at, platform FROM firefox_batch_uploads ORDER BY created_at DESC LIMIT ?",
        )
        .bind(limit)
        .fetch_all(pool)
        .await?;
        Ok(uploads)
    }

    pub async fn query_by_batch_id(batch_id: &str) -> Result<Option<Self>> {
        let pool = get_pool()?;
        let upload = sqlx::query_as(
            "SELECT id, batch_id, country_id, phone_numbers, created_at, platform FROM firefox_batch_uploads WHERE batch_id = ? ORDER BY created_at DESC LIMIT 1",
        )
        .bind(batch_id)
        .fetch_optional(pool)
        .await?;
        Ok(upload)
    }

    #[allow(dead_code)]
    pub async fn exists() -> Result<bool> {
        let pool = get_pool()?;
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM firefox_batch_uploads")
            .fetch_one(pool)
            .await?;
        Ok(count > 0)
    }

    pub async fn delete_by_id(id: i64) -> Result<()> {
        let pool = get_pool()?;
        sqlx::query("DELETE FROM firefox_batch_uploads WHERE id = ?")
            .bind(id)
            .execute(pool)
            .await?;
        Ok(())
    }

    /// Every distinct (country_id, phone) ever uploaded to `platform`, most recent upload first.
    pub async fn uploaded_numbers(platform: &str) -> Result<Vec<(String, String)>> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT country_id, phone_numbers FROM firefox_batch_uploads WHERE platform = ? ORDER BY created_at DESC, id DESC",
        )
        .bind(platform)
        .fetch_all(get_pool()?)
        .await?;
        let mut seen = std::collections::HashSet::new();
        Ok(rows.into_iter()
            .flat_map(|(country_id, phones)| phones.split(',').map(|phone| (country_id.clone(), phone.trim().to_string())).collect::<Vec<_>>())
            .filter(|(_, phone)| !phone.is_empty())
            .filter(|(_, phone)| seen.insert(phone.clone()))
            .collect())
    }

    #[allow(dead_code)]
    pub async fn delete_all() -> Result<()> {
        let pool = get_pool()?;
        sqlx::query("DELETE FROM firefox_batch_uploads")
            .execute(pool)
            .await?;
        Ok(())
    }
}

impl Sms {
    /// Mark an SMS with the latest platform upload attempt result.
    pub async fn mark_platform_attempt(
        id: i64,
        item_id: &str,
        uploaded_to_platform: bool,
        response: Option<&str>,
    ) -> Result<()> {
        let pool = get_pool()?;
        // A failure on one platform must not hide that another platform accepted the SMS.
        sqlx::query(
            "UPDATE sms SET uploaded_to_platform = ?, platform_item_id = ?, platform_uploaded_at = datetime('now'), platform_response = ? \
             WHERE id = ? AND NOT (uploaded_to_platform = 1 AND NOT ?)",
        )
        .bind(uploaded_to_platform)
        .bind(item_id)
        .bind(response)
        .bind(id)
        .bind(uploaded_to_platform)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Mark an SMS as uploaded to the platform.
    pub async fn mark_uploaded(id: i64, item_id: &str, response: Option<&str>) -> Result<()> {
        Self::mark_platform_attempt(id, item_id, true, response).await
    }

    /// Query SMS attempts for a given platform item.
    pub async fn query_by_platform_item(item_id: &str) -> Result<Vec<Self>> {
        Self::query_by_platform_item_and_sim(item_id, None).await
    }

    /// Query SMS attempts for a given platform item and optional SIM context.
    pub async fn query_by_platform_item_and_sim(
        item_id: &str,
        sim_id: Option<&str>,
    ) -> Result<Vec<Self>> {
        let pool = get_pool()?;
        let sms_list = if let Some(sim_id) = sim_id {
            sqlx::query_as(
                "SELECT id, contact_id, timestamp, message, sim_id, send, status, \
                 uploaded_to_platform, platform_item_id, platform_uploaded_at, platform_response \
                 FROM sms WHERE platform_item_id = ? AND sim_id = ? ORDER BY platform_uploaded_at DESC, id DESC",
            )
            .bind(item_id)
            .bind(sim_id)
            .fetch_all(pool)
            .await?
        } else {
            sqlx::query_as(
                "SELECT id, contact_id, timestamp, message, sim_id, send, status, \
                 uploaded_to_platform, platform_item_id, platform_uploaded_at, platform_response \
                 FROM sms WHERE platform_item_id = ? ORDER BY platform_uploaded_at DESC, id DESC",
            )
            .bind(item_id)
            .fetch_all(pool)
            .await?
        };
        Ok(sms_list)
    }

    /// Find an incoming SMS by SIM ID and message content (latest match).
    pub async fn find_by_sim_and_message(sim_id: &str, message: &str) -> Result<Option<Self>> {
        let pool = get_pool()?;
        let sms = sqlx::query_as(
            "SELECT id, contact_id, timestamp, message, sim_id, send, status, \
             uploaded_to_platform, platform_item_id, platform_uploaded_at, platform_response \
             FROM sms WHERE sim_id = ? AND message = ? AND send = 0 \
             ORDER BY timestamp DESC LIMIT 1",
        )
        .bind(sim_id)
        .bind(message)
        .fetch_optional(pool)
        .await?;
        Ok(sms)
    }
}

#[derive(Debug, FromRow, Deserialize, Serialize, Default, Clone)]
pub struct FirefoxPlatformItem {
    pub id: i64,
    pub item_id: String,
    pub item_name: Option<String>,
    pub country_id: String,
    pub phone_num: String,
    pub iccid: Option<String>,
    pub sim_id: Option<String>,
    pub status: String,
    pub created_at: Option<NaiveDateTime>,
    pub updated_at: Option<NaiveDateTime>,
}

impl FirefoxPlatformItem {
    #[allow(dead_code)]
    pub async fn upsert(platform: &str, item_id: &str, country_id: &str, phone_num: &str) -> Result<()> {
        let pool = get_pool()?;
        // sim_cards.id is the ICCID
        let sim_info: Option<(String,)> =
            sqlx::query_as("SELECT id FROM sim_cards WHERE phone_number = ? LIMIT 1")
                .bind(phone_num)
                .fetch_optional(pool)
                .await?;

        let (sim_id, iccid) = match sim_info {
            Some((id,)) => (Some(id.clone()), Some(id)),
            None => (None, None),
        };

        sqlx::query(
            "INSERT INTO firefox_platform_items (item_id, country_id, phone_num, iccid, sim_id, platform) \
             VALUES (?, ?, ?, ?, ?, ?) \
             ON CONFLICT(platform, item_id, country_id, phone_num) DO UPDATE SET \
             iccid = excluded.iccid, \
             sim_id = excluded.sim_id, \
             updated_at = datetime('now')",
        )
        .bind(item_id)
        .bind(country_id)
        .bind(phone_num)
        .bind(iccid)
        .bind(sim_id)
        .bind(platform)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Platforms that recently had orders on this phone, newest first.
    pub async fn recent_platforms_for_phone(phone_num: &str) -> Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT platform FROM firefox_platform_items WHERE phone_num = ? \
             GROUP BY platform ORDER BY MAX(updated_at) DESC",
        )
        .bind(phone_num)
        .fetch_all(get_pool()?)
        .await?;
        Ok(rows.into_iter().map(|row| row.0).collect())
    }

    pub async fn query_all() -> Result<Vec<Self>> {
        let pool = get_pool()?;
        let items = sqlx::query_as(
            "SELECT p.id, p.item_id, n.item_name AS item_name, p.country_id, p.phone_num, p.iccid, p.sim_id, p.status, p.created_at, p.updated_at \
             FROM firefox_platform_items p
             LEFT JOIN firefox_item_names n ON p.item_id = n.item_id
             ORDER BY p.updated_at DESC",
        )
        .fetch_all(pool)
        .await?;
        Ok(items)
    }

    pub async fn query_by_item_id(item_id: &str) -> Result<Vec<Self>> {
        let pool = get_pool()?;
        let items = sqlx::query_as(
            "SELECT id, p.item_id, n.item_name AS item_name, p.country_id, p.phone_num, p.iccid, p.sim_id, p.status, p.created_at, p.updated_at \
             FROM firefox_platform_items p \
             LEFT JOIN firefox_item_names n ON p.item_id = n.item_id \
             WHERE p.item_id = ? ORDER BY p.phone_num",
        )
        .bind(item_id)
        .fetch_all(pool)
        .await?;
        Ok(items)
    }

    /// Find the latest item_id for a given phone number.
    #[allow(dead_code)]
    pub async fn find_latest_item_for_phone(phone_num: &str) -> Result<Option<String>> {
        let pool = get_pool()?;
        let result: Option<(String,)> = sqlx::query_as(
            "SELECT item_id FROM firefox_platform_items \
             WHERE phone_num = ? \
             ORDER BY updated_at DESC LIMIT 1",
        )
        .bind(phone_num)
        .fetch_optional(pool)
        .await?;
        Ok(result.map(|r| r.0))
    }

    /// Distinct items recently ordered on this phone on `platform`, newest first.
    pub async fn recent_items_for_phone(platform: &str, phone_num: &str, limit: i64) -> Result<Vec<String>> {
        let pool = get_pool()?;
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT item_id FROM firefox_platform_items \
             WHERE phone_num = ? AND platform = ? \
             GROUP BY item_id ORDER BY MAX(updated_at) DESC LIMIT ?",
        )
        .bind(phone_num)
        .bind(platform)
        .bind(limit)
        .fetch_all(pool)
        .await?;
        Ok(rows.into_iter().map(|row| row.0).collect())
    }

    /// (platform, item_id, item_name) the platforms are waiting on for this number now; the poll
    /// worker refreshes `updated_at` of every waiting row every few seconds.
    pub async fn waiting_items_for_phone(phone_num: &str) -> Result<Vec<(String, String, Option<String>)>> {
        let wanted = crate::phone_number::normalize_msisdn(phone_num);
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT p.platform, p.item_id, p.phone_num, COALESCE(pn.item_name, n.item_name) FROM firefox_platform_items p \
             LEFT JOIN platform_item_names pn ON pn.platform = p.platform AND pn.item_id = p.item_id \
             LEFT JOIN firefox_item_names n ON p.item_id = n.item_id \
             WHERE p.updated_at >= datetime('now', '-60 seconds')",
        )
        .fetch_all(get_pool()?)
        .await?;
        Ok(rows
            .into_iter()
            .filter(|(_, _, phone, _)| crate::phone_number::normalize_msisdn(phone) == wanted)
            .map(|(platform, item_id, _, name)| (platform, item_id, name))
            .collect())
    }

    pub async fn has_any_waiting_items() -> Result<bool> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(1) FROM firefox_platform_items WHERE updated_at >= datetime('now', '-60 seconds')",
        )
        .fetch_one(get_pool()?)
        .await?;
        Ok(count > 0)
    }

    pub async fn query_statistics() -> Result<Vec<PlatformItemStat>> {
        let pool = get_pool()?;
        let stats = sqlx::query_as::<_, PlatformItemStat>(
            "SELECT \
                s.platform_item_id AS item_id, \
                MAX(n.item_name) AS item_name, \
               COALESCE(MAX(i.country_id), MAX(sc.country_code), '') AS country_id, \
               COALESCE(MAX(i.phone_num), MAX(sc.phone_number), '') AS phone_num, \
                s.sim_id AS iccid, \
                COUNT(*) AS total_sms, \
                SUM(CASE WHEN s.uploaded_to_platform THEN 1 ELSE 0 END) AS uploaded_sms, \
                SUM(CASE WHEN s.uploaded_to_platform THEN 0 ELSE 1 END) AS failed_sms \
             FROM sms s \
             LEFT JOIN firefox_platform_items i \
                 ON s.platform_item_id = i.item_id AND s.sim_id = i.iccid \
             LEFT JOIN sim_cards sc \
                 ON s.sim_id = sc.id \
             LEFT JOIN firefox_item_names n \
                 ON s.platform_item_id = n.item_id \
             WHERE s.platform_item_id IS NOT NULL \
             GROUP BY s.platform_item_id, s.sim_id \
             ORDER BY total_sms DESC",
        )
        .fetch_all(pool)
        .await?;
        Ok(stats)
    }
}

/// Whether an SMS names the item, e.g. "Telegram code: 72850" for "Telegram/TG（飞机）".
fn message_names_item(message: &str, item_name: &str) -> bool {
    let words: Vec<String> = message
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    item_name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| word.len() >= 2)
        .any(|keyword| words.iter().any(|word| word.eq_ignore_ascii_case(keyword)))
}

/// Name of an item on one platform. Item ids are per platform (WhatsApp: WorldCode 1008,
/// RedLine 1000); the shared table only holds the WorldCode catalog and is the fallback.
pub async fn item_name(platform: &str, item_id: &str) -> Result<Option<String>> {
    let own: Option<String> = sqlx::query_scalar("SELECT item_name FROM platform_item_names WHERE platform = ? AND item_id = ?")
        .bind(platform)
        .bind(item_id)
        .fetch_optional(get_pool()?)
        .await?;
    if own.is_some() {
        return Ok(own);
    }
    Ok(sqlx::query_scalar("SELECT item_name FROM firefox_item_names WHERE item_id = ?")
        .bind(item_id)
        .fetch_optional(get_pool()?)
        .await?)
}

/// Services whose SMS always carry their name ("Your WhatsApp code: 123-456"): an SMS that does
/// not name one is not its code. UK 12-19: Bilibili's bare "183039" arrived during a WhatsApp call,
/// was prefixed "[whatsapp（WS/WA）]" and taken by WorldCode instead of the voice code 583481.
fn item_names_itself(item_name: &str) -> bool {
    // Not Facebook: its codes often come as "FB-12345".
    const SELF_NAMING: &[&str] = &[
        "whatsapp", "telegram", "openai", "chatgpt", "instagram", "viber", "google", "microsoft", "tiktok",
    ];
    let name = item_name.to_ascii_lowercase();
    SELF_NAMING.iter().any(|brand| name.contains(brand))
}

/// A phone can wait for several items at once; upload under the one the SMS names, else the first.
pub async fn pick_upload_item_for_message(platform: &str, item_ids: &[String], message: &str) -> Result<Option<String>> {
    if item_ids.len() <= 1 {
        return Ok(item_ids.first().cloned());
    }
    for item_id in item_ids {
        if item_name(platform, item_id).await?.is_some_and(|name| message_names_item(message, &name)) {
            return Ok(Some(item_id.clone()));
        }
    }
    let mut unnamed = Vec::new();
    for item_id in item_ids {
        if !item_name(platform, item_id).await?.is_some_and(|name| item_names_itself(&name)) {
            unnamed.push(item_id.clone());
        }
    }
    let item_ids = if unnamed.is_empty() { item_ids } else { &unnamed[..] };
    // Named by nobody: the one item whose usual code length matches (Yahoo 6, Telegram 5).
    if let Some(length) = message_code_length(message) {
        let mut matching = Vec::new();
        for item_id in item_ids {
            if item_code_length(platform, item_id).await? == Some(length) {
                matching.push(item_id.clone());
            }
        }
        if let [only] = matching.as_slice() {
            return Ok(Some(only.clone()));
        }
    }
    Ok(item_ids.first().cloned())
}

fn message_code_length(message: &str) -> Option<usize> {
    message_code(message).map(|code| code.len())
}

/// The digits of the first 4–8 digit code in an SMS ("FB-59117" → 59117, "123 456" → 123456).
fn message_code(message: &str) -> Option<String> {
    static CODE: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| {
        fancy_regex::Regex::new(r"(?<![\d])\d(?:[ -]?\d){3,7}(?![\d])").expect("valid code pattern")
    });
    let found = CODE.find_iter(message).next()?.ok()?;
    Some(found.as_str().chars().filter(char::is_ascii_digit).collect())
}

/// Whether the SMS names one of these items of `platform`, e.g. "Telegram code: 72850".
pub async fn message_names_any_item(platform: &str, item_ids: &[String], message: &str) -> Result<bool> {
    for item_id in item_ids {
        if item_name(platform, item_id).await?.is_some_and(|name| message_names_item(message, &name)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the SMS clearly belongs to another service than these items, e.g. a Ticketmaster
/// code while the number waits for Instagram. Such an SMS must not get an item prefix.
pub async fn message_names_other_item(platform: &str, item_ids: &[String], message: &str) -> Result<bool> {
    if message_names_any_item(platform, item_ids, message).await? {
        return Ok(false);
    }
    let mut own = Vec::new();
    for item_id in item_ids {
        if let Some(name) = item_name(platform, item_id).await? {
            own.push(name);
        }
    }
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT item_name FROM firefox_item_names UNION SELECT item_name FROM platform_item_names",
    )
    .fetch_all(get_pool()?)
    .await?;
    Ok(names.iter()
        .filter(|name| !own.contains(name))
        .any(|name| message_names_service(message, name)))
}

/// Whether the SMS names any catalog service.
async fn message_names_some_service(message: &str) -> Result<bool> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT item_name FROM firefox_item_names UNION SELECT item_name FROM platform_item_names",
    )
    .fetch_all(get_pool()?)
    .await?;
    Ok(names.iter().any(|name| message_names_service(message, name)))
}

/// Stricter than `message_names_item`: only distinctive words, so "Any other" or "code" never count.
fn message_names_service(message: &str, item_name: &str) -> bool {
    // Plain English words that are also catalog item names ("HELLO CYCLING", "send", "money"):
    // UK "Hello - 430098" was taken for HELLO CYCLING and uploaded without the Yahoo prefix.
    const GENERIC: &[&str] = &[
        "other", "code", "your", "voice", "live", "mail", "messenger", "verification", "account",
        "hello", "send", "money", "know", "price", "support", "payment", "rewards", "course", "surveys",
        "access", "airlines", "factory", "menu", "with", "view", "league", "major", "five",
        "gaming", "game", "cash", "coin", "test", "bakery", "wave", "flip", "keep", "peach", "soup",
        "ping", "club", "coffee", "shop", "life", "point", "wallet", "pass", "card", "plus", "online",
        "family", "express", "global", "energy", "health", "bike", "share", "cloud", "chat", "talk",
        "meet", "dating", "link", "works", "cycling", "sign", "time", "here", "this", "from",
    ];
    let words: Vec<String> = message
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    item_name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .map(str::to_ascii_lowercase)
        .filter(|keyword| keyword.len() >= 4 && !keyword.chars().all(|c| c.is_ascii_digit()) && !GENERIC.contains(&keyword.as_str()))
        .any(|keyword| words.contains(&keyword))
}

/// Usual code length of an item, from the SMS a platform accepted for it (Vinted 4,
/// Telegram 5, Ticketmaster 6, ...). None when there is no history yet.
pub async fn item_code_length(platform: &str, item_id: &str) -> Result<Option<usize>> {
    static CODE: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| {
        fancy_regex::Regex::new(r"(?<![\d])\d(?:[ -]?\d){3,7}(?![\d])").expect("valid code pattern")
    });
    let messages: Vec<String> = sqlx::query_scalar(
        "SELECT message FROM sms WHERE platform_item_id = ? AND uploaded_to_platform = 1 AND send = 0
         ORDER BY id DESC LIMIT 100",
    )
    .bind(item_id)
    .fetch_all(get_pool()?)
    .await?;
    let name = item_name(platform, item_id).await?;
    let mut counts: HashMap<usize, usize> = HashMap::new();
    // Only SMS naming the item: others were filed under it by a guess (UK: Telegram codes under Instagram).
    for message in messages.iter().filter(|message| name.as_deref().is_some_and(|name| message_names_item(message, name))) {
        if let Some(Ok(found)) = CODE.find_iter(message).next() {
            *counts.entry(found.as_str().chars().filter(char::is_ascii_digit).count()).or_default() += 1;
        }
    }
    Ok(counts.into_iter().max_by_key(|(_, count)| *count).map(|(length, _)| length))
}

/// "Telegram (TG) / (飞机)" -> "Telegram": the word a voice code SMS is labelled with.
pub fn item_label(item_name: &str) -> String {
    item_name.split(|c: char| !c.is_ascii_alphanumeric())
        .find(|word| word.len() >= 2)
        .unwrap_or(item_name)
        .to_string()
}

/// Viber flash-call codes go up in the exact form RedLine parses.
pub const FLASH_CALL_SMS_PREFIX: &str = "来电号码转短信";

/// The stored flash-call SMS is in RedLine's form `来电号码转短信[+447700900123]:447700900123`;
/// WorldCode wants the digits in Chinese numerals: `来电号码转短信[三九四…]:394…`.
pub fn flash_call_content_for(platform: &str, stored: &str) -> String {
    if platform != "worldcode" || !stored.starts_with(FLASH_CALL_SMS_PREFIX) {
        return stored.to_string();
    }
    let Some(digits) = stored.rsplit(':').next().map(str::trim).filter(|tail| !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit())) else {
        return stored.to_string();
    };
    const NUMERALS: [char; 10] = ['零', '一', '二', '三', '四', '五', '六', '七', '八', '九'];
    let spoken: String = digits.chars().map(|c| NUMERALS[c.to_digit(10).unwrap() as usize]).collect();
    format!("{}[{}]:{}", FLASH_CALL_SMS_PREFIX, spoken, digits)
}

/// Whether an SMS cannot be `item_id`'s code: the item's SMS always name it and this one does not.
/// Uploading it at all (even unprefixed) let WorldCode book it (UK 12-20 COM51: Bilibili's "862583" as WhatsApp).
pub async fn sms_not_for_item(platform: &str, item_id: &str, message: &str) -> bool {
    if message.starts_with(FLASH_CALL_SMS_PREFIX) {
        return false;
    }
    matches!(item_name(platform, item_id).await, Ok(Some(name)) if item_names_itself(&name) && !message_names_item(message, &name))
}

/// Build the SMS content to upload to the platform.
/// If the raw message does not already contain the item name keyword,
/// prefix it with `[Item_Name] ` so the platform accepts it.
pub async fn build_upload_sms_content(platform: &str, item_id: &str, raw_content: &str) -> Result<String> {
    if raw_content.starts_with(FLASH_CALL_SMS_PREFIX) {
        return Ok(flash_call_content_for(platform, raw_content));
    }
    let item_name = item_name(platform, item_id).await?;

    let Some(item_name) = item_name else {
        return Ok(raw_content.to_string());
    };

    let raw_lower = raw_content.to_ascii_lowercase();
    let name_lower = item_name.to_ascii_lowercase();
    if raw_lower.contains(&name_lower) {
        return Ok(raw_content.to_string());
    }
    if item_names_itself(&item_name) && !message_names_item(raw_content, &item_name) {
        log::info!("[Upload SMS] {:?} does not name {}; uploading it without that prefix", raw_content, item_name);
        return Ok(raw_content.to_string());
    }

    let prefixed = format!("[{}] {}", item_name, raw_content);
    log::info!(
        "[Upload SMS] Prefixed item name to SMS content: item_id={}, item_name={}, original={:?}, prefixed={:?}",
        item_id, item_name, raw_content, prefixed
    );
    Ok(prefixed)
}

#[derive(Debug, FromRow, Deserialize, Serialize, Default, Clone)]
pub struct BarcodeScan {
    pub id: i64,
    pub iccid: String,
    pub msisdn: String,
    pub imported: bool,
    pub created_at: Option<NaiveDateTime>,
}

#[derive(Debug, FromRow, Deserialize, Serialize, Default, Clone)]
pub struct BarcodeScanRow {
    pub id: i64,
    pub iccid: String,
    pub msisdn: String,
    pub imported: bool,
    pub created_at: Option<NaiveDateTime>,
    pub phone_number: Option<String>,
}

impl BarcodeScan {
    pub async fn upsert(iccid: &str, msisdn: &str) -> Result<()> {
        let pool = get_pool()?;
        sqlx::query(
            "INSERT INTO barcode_scans (iccid, msisdn) \
             VALUES (?, ?) \
             ON CONFLICT(iccid) DO UPDATE SET \
             msisdn = excluded.msisdn, \
             imported = 0, \
               created_at = datetime('now', 'localtime')",
        )
        .bind(iccid)
        .bind(msisdn)
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn list_unimported() -> Result<Vec<BarcodeScanRow>> {
        let pool = get_pool()?;
        let rows = sqlx::query_as::<_, BarcodeScanRow>(
            "SELECT bs.id, bs.iccid, bs.msisdn, bs.imported, bs.created_at, sc.phone_number \
             FROM barcode_scans bs \
             LEFT JOIN sim_cards sc ON bs.iccid = sc.id \
             WHERE bs.imported = 0 \
             ORDER BY bs.created_at DESC",
        )
        .fetch_all(pool)
        .await?;
        Ok(rows)
    }

    pub async fn mark_imported(ids: &[i64]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let pool = get_pool()?;
        let mut query_builder =
            QueryBuilder::new("UPDATE barcode_scans SET imported = 1 WHERE id IN (");
        let mut separated = query_builder.separated(", ");
        for id in ids {
            separated.push_bind(id);
        }
        separated.push_unseparated(")");
        query_builder.build().execute(pool).await?;
        Ok(())
    }

    pub async fn delete_all() -> Result<()> {
        let pool = get_pool()?;
        sqlx::query("DELETE FROM barcode_scans")
            .execute(pool)
            .await?;
        Ok(())
    }
}

#[derive(Debug, FromRow, Deserialize, Serialize, Default, Clone)]
pub struct PlatformRejectionReasonStat {
    pub reason: String,
    pub count: i64,
}

impl Sms {
    pub async fn query_platform_rejection_reason_summary(
        limit: i64,
    ) -> Result<Vec<PlatformRejectionReasonStat>> {
        let pool = get_pool()?;
        let rows = sqlx::query_as::<_, PlatformRejectionReasonStat>(
            "SELECT \
                CASE \
                    WHEN s.platform_response LIKE '%丢弃纯数字%' THEN '丢弃纯数字' \
                    WHEN s.platform_response LIKE '%未匹配到关键字%' THEN '未匹配到关键字' \
                    WHEN s.platform_response LIKE '%code=0%' THEN 'Platform rejected (other)' \
                    WHEN s.platform_response IS NULL OR TRIM(s.platform_response) = '' THEN 'Unknown failure' \
                    ELSE 'Upload/Network error' \
                END AS reason, \
                COUNT(*) AS count \
             FROM sms s \
             WHERE s.send = 0 \
               AND s.platform_item_id IS NOT NULL \
               AND s.uploaded_to_platform = 0 \
             GROUP BY reason \
             ORDER BY count DESC \
             LIMIT ?",
        )
        .bind(limit)
        .fetch_all(pool)
        .await?;
        Ok(rows)
    }
}

#[derive(Debug, FromRow, Deserialize, Serialize, Default, Clone)]
pub struct PlatformItemStat {
    pub item_id: String,
    pub item_name: Option<String>,
    pub country_id: String,
    pub phone_num: String,
    pub iccid: String,
    pub total_sms: i64,
    pub uploaded_sms: i64,
    pub failed_sms: i64,
}

#[derive(Debug, FromRow, Deserialize, Serialize, Default, Clone)]
pub struct FirefoxMoneyStat {
    pub sim_id: String,
    pub phone_number: Option<String>,
    pub received_sms_count: i64,
    pub successful_uploaded_sms_count: i64,
    pub failed_sms_count: i64,
    pub money_earning: f64,
    pub earning_item_names: Option<String>,
}

#[derive(Debug, FromRow, Deserialize, Serialize, Default, Clone)]
pub struct MoneyItemOption {
    pub item_id: String,
    pub item_name: String,
    pub seller_item_price: f64,
}

/// One platform ("大厅") price row for an item, scoped to a country.
#[derive(Debug, FromRow, Deserialize, Serialize, Default, Clone)]
pub struct PlatformItemPrice {
    pub country_id: Option<String>,
    pub country_title: Option<String>,
    pub item_uprice: f64,
}

/// One received SMS row for the Money page's per-SIM detail panel.
#[derive(Debug, FromRow, Deserialize, Serialize, Default, Clone)]
pub struct MoneySmsDetailRow {
    pub id: i64,
    pub timestamp: NaiveDateTime,
    pub phone_number: String,
    pub message: String,
    pub success: bool,
    pub platform_response: Option<String>,
    pub money: f64,
}

impl FirefoxMoneyStat {
    pub async fn query_all_by_sim() -> Result<Vec<Self>> {
        let pool = get_pool()?;
        let rows = sqlx::query_as::<_, FirefoxMoneyStat>(
            r#"
            SELECT
                s.sim_id AS sim_id,
                MAX(sc.phone_number) AS phone_number,
                SUM(CASE WHEN s.send = 0 THEN 1 ELSE 0 END) AS received_sms_count,
                SUM(CASE WHEN s.send = 0 AND s.platform_item_id IS NOT NULL AND s.uploaded_to_platform = 1 THEN 1 ELSE 0 END) AS successful_uploaded_sms_count,
                SUM(CASE WHEN s.send = 0 AND s.platform_item_id IS NOT NULL AND s.uploaded_to_platform = 0 THEN 1 ELSE 0 END) AS failed_sms_count,
                COALESCE(
                    SUM(
                        CASE
                            WHEN s.send = 0 AND s.platform_item_id IS NOT NULL AND s.uploaded_to_platform = 1
                                THEN COALESCE(fin.seller_item_price, 0.0)
                            ELSE 0.0
                        END
                    ),
                    0.0
                ) AS money_earning,
                (
                    SELECT GROUP_CONCAT(per_item.name || char(30) || per_item.money, char(31))
                    FROM (
                        SELECT
                            COALESCE(MAX(fin2.item_name), s2.platform_item_id) AS name,
                            SUM(COALESCE(fin2.seller_item_price, 0.0)) AS money
                        FROM sms s2
                        LEFT JOIN firefox_item_names fin2
                            ON fin2.item_id = s2.platform_item_id
                        WHERE s2.sim_id = s.sim_id
                            AND s2.send = 0 AND s2.platform_item_id IS NOT NULL AND s2.uploaded_to_platform = 1
                        GROUP BY s2.platform_item_id
                        ORDER BY money DESC
                    ) AS per_item
                ) AS earning_item_names
            FROM sms s
            LEFT JOIN sim_cards sc
                ON sc.id = s.sim_id
            LEFT JOIN firefox_item_names fin
                ON fin.item_id = s.platform_item_id
            GROUP BY s.sim_id
            "#,
        )
        .fetch_all(pool)
        .await?;
        Ok(rows)
    }

    pub async fn query_money_item_options(
        keyword: Option<&str>,
        limit: i64,
    ) -> Result<Vec<MoneyItemOption>> {
        let pool = get_pool()?;
        let keyword = keyword
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(|k| format!("%{}%", k));

        let rows = sqlx::query_as::<_, MoneyItemOption>(
            r#"
            WITH ids AS (
                SELECT DISTINCT item_id FROM firefox_platform_items
                UNION
                SELECT DISTINCT item_id FROM firefox_item_prices
                UNION
                SELECT DISTINCT item_id FROM firefox_item_names
                UNION
                SELECT DISTINCT platform_item_id AS item_id
                FROM sms
                WHERE platform_item_id IS NOT NULL AND TRIM(platform_item_id) <> ''
            ),
            -- Ids the platforms actually send orders under; the price catalog uses other ids for
            -- the same service (Vinted 1066 vs 1335, Ticketmaster 1113 vs 1168).
            used AS (
                SELECT item_id FROM firefox_platform_items
                UNION
                SELECT platform_item_id FROM sms WHERE platform_item_id IS NOT NULL
            )
            SELECT
                i.item_id AS item_id,
                COALESCE(fin.item_name, i.item_id) AS item_name,
                COALESCE(fin.seller_item_price, 0.0) AS seller_item_price
            FROM ids i
            LEFT JOIN firefox_item_names fin ON fin.item_id = i.item_id
            WHERE (
                ?1 IS NULL
                OR i.item_id LIKE ?1
                OR COALESCE(fin.item_name, '') LIKE ?1
            )
            AND (
                i.item_id IN (SELECT item_id FROM used)
                OR NOT EXISTS (
                    SELECT 1 FROM used u
                    JOIN firefox_item_names other ON other.item_id = u.item_id
                    WHERE other.item_id <> i.item_id
                      AND LOWER(TRIM(other.item_name)) = LOWER(TRIM(fin.item_name))
                )
            )
            ORDER BY i.item_id
            LIMIT ?2
            "#,
        )
        .bind(keyword)
        .bind(limit)
        .fetch_all(pool)
        .await?;

        Ok(rows)
    }

    /// Returns the platform ("大厅") reference price for an item, broken down by country.
    pub async fn query_platform_item_prices(item_id: &str) -> Result<Vec<PlatformItemPrice>> {
        let pool = get_pool()?;
        let rows = sqlx::query_as::<_, PlatformItemPrice>(
            "SELECT country_id, country_title, item_uprice FROM firefox_item_prices WHERE item_id = ? ORDER BY country_id",
        )
        .bind(item_id)
        .fetch_all(pool)
        .await?;

        Ok(rows)
    }

    /// Returns recent received SMS for a SIM, with per-message upload status and earning, for the Money page detail panel.
    pub async fn query_sms_detail_by_sim(sim_id: &str, limit: i64) -> Result<Vec<MoneySmsDetailRow>> {
        let pool = get_pool()?;
        let rows = sqlx::query_as::<_, MoneySmsDetailRow>(
            r#"
            SELECT
                s.id AS id,
                s.timestamp AS timestamp,
                COALESCE(sc.phone_number, '') AS phone_number,
                s.message AS message,
                (s.platform_item_id IS NOT NULL AND s.uploaded_to_platform = 1) AS success,
                s.platform_response AS platform_response,
                CASE
                    WHEN s.platform_item_id IS NOT NULL AND s.uploaded_to_platform = 1
                        THEN COALESCE(fin.seller_item_price, 0.0)
                    ELSE 0.0
                END AS money
            FROM sms s
            LEFT JOIN sim_cards sc ON sc.id = s.sim_id
            LEFT JOIN firefox_item_names fin ON fin.item_id = s.platform_item_id
            WHERE s.sim_id = ? AND s.send = 0
            ORDER BY s.timestamp DESC, s.id DESC
            LIMIT ?
            "#,
        )
        .bind(sim_id)
        .bind(limit)
        .fetch_all(pool)
        .await?;

        Ok(rows)
    }

    /// Returns recent SMS attempts for a platform item (across all SIMs), for the Money page detail panel.
    pub async fn query_sms_detail_by_item(item_id: &str, limit: i64) -> Result<Vec<MoneySmsDetailRow>> {
        let pool = get_pool()?;
        let rows = sqlx::query_as::<_, MoneySmsDetailRow>(
            r#"
            SELECT
                s.id AS id,
                s.timestamp AS timestamp,
                COALESCE(sc.phone_number, '') AS phone_number,
                s.message AS message,
                (s.platform_item_id IS NOT NULL AND s.uploaded_to_platform = 1) AS success,
                s.platform_response AS platform_response,
                CASE
                    WHEN s.platform_item_id IS NOT NULL AND s.uploaded_to_platform = 1
                        THEN COALESCE(fin.seller_item_price, 0.0)
                    ELSE 0.0
                END AS money
            FROM sms s
            LEFT JOIN sim_cards sc ON sc.id = s.sim_id
            LEFT JOIN firefox_item_names fin ON fin.item_id = s.platform_item_id
            WHERE s.platform_item_id = ? AND s.send = 0
            ORDER BY s.timestamp DESC, s.id DESC
            LIMIT ?
            "#,
        )
        .bind(item_id)
        .bind(limit)
        .fetch_all(pool)
        .await?;

        Ok(rows)
    }

    /// Updates the seller's own price for an existing item, or inserts a new item row if none exists yet.
    /// Items with the same name get the same price: the catalog has duplicates (Ticketmaster is
    /// 1113 and 1168) and SMS may be filed under either id.
    pub async fn update_money_item_price(item_id: &str, seller_item_price: f64) -> Result<()> {
        let pool = get_pool()?;
        let updated = sqlx::query(
            "UPDATE firefox_item_names SET seller_item_price = ?1 \
             WHERE item_id = ?2 OR (TRIM(item_name) <> '' AND LOWER(TRIM(item_name)) = \
               (SELECT LOWER(TRIM(item_name)) FROM firefox_item_names WHERE item_id = ?2 AND item_name <> item_id))",
        )
        .bind(seller_item_price)
        .bind(item_id)
        .execute(pool)
        .await?;

        if updated.rows_affected() == 0 {
            sqlx::query(
                "INSERT INTO firefox_item_names (item_id, item_name, seller_item_price) VALUES (?, ?, ?)",
            )
            .bind(item_id)
            .bind(item_id)
            .bind(seller_item_price)
            .execute(pool)
            .await?;
        }

        Ok(())
    }

    pub async fn query_successful_uploaded_count_for_item(item_id: &str) -> Result<i64> {
        let pool = get_pool()?;
        let count: i64 = sqlx::query_scalar(
            r#"
            SELECT COUNT(*)
            FROM sms
            WHERE send = 0
              AND platform_item_id = ?
              AND uploaded_to_platform = 1
            "#,
        )
        .bind(item_id)
        .fetch_one(pool)
        .await?;

        Ok(count)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct FirefoxItemPriceUpsert {
    pub item_id: String,
    pub country_id: Option<String>,
    pub item_name: String,
    pub item_uprice: f64,
    pub country_title: Option<String>,
}

/// Item name reported by a platform's waiting list. Kept per platform: RedLine's names used to
/// overwrite the WorldCode catalog (UK: WorldCode 1008 WhatsApp became "TikTok").
pub async fn remember_item_name(platform: &str, item_id: &str, item_name: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO platform_item_names (platform, item_id, item_name) VALUES (?, ?, ?) \
         ON CONFLICT(platform, item_id) DO UPDATE SET item_name = excluded.item_name \
         WHERE platform_item_names.item_name IS NOT excluded.item_name",
    )
    .bind(platform)
    .bind(item_id)
    .bind(item_name)
    .execute(get_pool()?)
    .await?;
    // The shared table still gets a name for items it does not know (money page), never a rename.
    sqlx::query("INSERT INTO firefox_item_names (item_id, item_name) VALUES (?, ?) ON CONFLICT(item_id) DO NOTHING")
        .bind(item_id)
        .bind(item_name)
        .execute(get_pool()?)
        .await?;
    Ok(())
}

/// `sim_cards.country_code` stays the "uploaded somewhere" country the rest of the app shows.
async fn sync_sim_country_codes() -> Result<()> {
    sqlx::query(
        "UPDATE sim_cards SET country_code = \
         (SELECT p.country_id FROM sim_platforms p WHERE p.sim_id = sim_cards.id ORDER BY p.uploaded_at DESC LIMIT 1) \
         WHERE country_code IS NOT \
         (SELECT p.country_id FROM sim_platforms p WHERE p.sim_id = sim_cards.id ORDER BY p.uploaded_at DESC LIMIT 1)",
    )
    .execute(get_pool()?)
    .await?;
    Ok(())
}

/// (platform, country_id) for every platform the SIM's number is uploaded to.
pub async fn sim_platforms(sim_id: &str) -> Result<Vec<(String, String)>> {
    Ok(sqlx::query_as("SELECT platform, country_id FROM sim_platforms WHERE sim_id = ?")
        .bind(sim_id)
        .fetch_all(get_pool()?)
        .await?)
}

/// (sim_id, platform) for all uploads.
pub async fn all_sim_platforms() -> Result<Vec<(String, String)>> {
    Ok(sqlx::query_as("SELECT sim_id, platform FROM sim_platforms ORDER BY sim_id, platform")
        .fetch_all(get_pool()?)
        .await?)
}

/// (sim_id, country_id, com_port) of every SIM uploaded to `platform`.
pub async fn platform_uploads(platform: &str) -> Result<Vec<(String, String, Option<String>)>> {
    Ok(sqlx::query_as("SELECT sim_id, country_id, com_port FROM sim_platforms WHERE platform = ?")
        .bind(platform)
        .fetch_all(get_pool()?)
        .await?)
}

/// Records the port of an upload made before ports were stored.
pub async fn set_sim_platform_port(sim_id: &str, platform: &str, com_port: &str) -> Result<()> {
    sqlx::query("UPDATE sim_platforms SET com_port = ? WHERE sim_id = ? AND platform = ?")
        .bind(com_port)
        .bind(sim_id)
        .bind(platform)
        .execute(get_pool()?)
        .await?;
    Ok(())
}

pub async fn mark_sim_platform(sim_id: &str, platform: &str, country_id: &str, com_port: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO sim_platforms (sim_id, platform, country_id, com_port) VALUES (?, ?, ?, ?) \
         ON CONFLICT(sim_id, platform) DO UPDATE SET country_id = excluded.country_id, com_port = excluded.com_port, \
         uploaded_at = CURRENT_TIMESTAMP",
    )
    .bind(sim_id)
    .bind(platform)
    .bind(country_id)
    .bind(com_port)
    .execute(get_pool()?)
    .await?;
    sync_sim_country_codes().await
}

/// Forgets uploads on `platform`; `sim_ids` None means every SIM, `country_id` limits to one country.
pub async fn clear_sim_platform(platform: &str, sim_ids: Option<&[String]>, country_id: Option<&str>) -> Result<()> {
    let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new("DELETE FROM sim_platforms WHERE platform = ");
    query.push_bind(platform);
    if let Some(country_id) = country_id {
        query.push(" AND country_id = ").push_bind(country_id);
    }
    if let Some(sim_ids) = sim_ids {
        if sim_ids.is_empty() {
            return Ok(());
        }
        query.push(" AND sim_id IN (");
        let mut separated = query.separated(", ");
        for sim_id in sim_ids {
            separated.push_bind(sim_id);
        }
        separated.push_unseparated(")");
    }
    let removed = query.build().execute(get_pool()?).await?.rows_affected();
    log::info!("[platform] cleared {} upload mark(s) on {} (sims={:?}, country={:?})", removed, platform, sim_ids.map(|ids| ids.len()), country_id);
    sync_sim_country_codes().await
}

pub async fn upsert_firefox_item_prices(items: &[FirefoxItemPriceUpsert]) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }

    let pool = get_pool()?;
    let mut tx = pool.begin().await?;

    for item in items {
        sqlx::query(
            r#"
            INSERT INTO firefox_item_prices (item_id, country_id, item_name, item_uprice, country_title, updated_at)
            VALUES (?, ?, ?, ?, ?, datetime('now'))
            ON CONFLICT(item_id, country_id)
            DO UPDATE SET
                item_name = excluded.item_name,
                item_uprice = excluded.item_uprice,
                country_title = excluded.country_title,
                updated_at = datetime('now')
            "#,
        )
        .bind(&item.item_id)
        .bind(item.country_id.as_deref())
        .bind(&item.item_name)
        .bind(item.item_uprice)
        .bind(item.country_title.as_deref())
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            r#"
            INSERT INTO firefox_item_names (item_id, item_name)
            VALUES (?, ?)
            ON CONFLICT(item_id)
            DO UPDATE SET item_name = excluded.item_name
            "#,
        )
        .bind(&item.item_id)
        .bind(&item.item_name)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(())
}

#[derive(Debug, FromRow, Deserialize, Serialize, Default, Clone)]
pub struct AppSetting {
    pub key: String,
    pub value: Option<String>,
}

impl AppSetting {
    pub async fn get(key: &str) -> Result<Option<String>> {
        let pool = get_pool()?;
        let value: Option<(String,)> =
            sqlx::query_as("SELECT value FROM app_settings WHERE key = ?")
                .bind(key)
                .fetch_optional(pool)
                .await?;
        Ok(value.map(|v| v.0))
    }

    pub async fn set(key: &str, value: Option<&str>) -> Result<()> {
        let pool = get_pool()?;
        sqlx::query(
            r#"
            INSERT INTO app_settings (key, value) VALUES (?, ?)
            ON CONFLICT(key) DO UPDATE SET value = excluded.value
            "#,
        )
        .bind(key)
        .bind(value)
        .execute(pool)
        .await?;
        Ok(())
    }
}

impl Conversation {
    pub async fn query_all() -> Result<Vec<Self>> {
        let pool = get_pool()?;

        let conversations = sqlx::query_as(
              "SELECT id, name, timestamp, message, status, sim_id FROM v_contacts_with_sim ORDER BY timestamp DESC"
        )
        .fetch_all(pool)
        .await?;

        Ok(conversations)
    }

    pub async fn _query_unread() -> Result<Vec<Self>> {
        let pool = get_pool()?;

        let conversations = sqlx::query_as(
              "SELECT id, name, timestamp, message, status, sim_id FROM v_contacts_with_sim where status = ? ORDER BY timestamp DESC"
        )
        .bind(SmsStatus::Unread as i32)
        .fetch_all(pool)
        .await?;

        Ok(conversations)
    }
    pub async fn query_by_contact_ids(contact_ids: &[String]) -> Result<Vec<Self>> {
        let pool = get_pool()?;

        if contact_ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut query_builder = QueryBuilder::new(
            "SELECT id, name, timestamp, message, status, sim_id FROM v_contacts_with_sim WHERE id IN (",
        );

        let mut separated = query_builder.separated(", ");
        for id in contact_ids {
            separated.push_bind(id);
        }
        separated.push_unseparated(") ORDER BY timestamp DESC");

        let conversations = query_builder.build_query_as().fetch_all(pool).await?;

        Ok(conversations)
    }

    pub async fn _mark_as_read(&self) -> Result<()> {
        let pool = get_pool()?;

        sqlx::query(
            r#"
            UPDATE sms 
            SET status = ? 
            WHERE contact_id = ? 
            AND timestamp = (
                SELECT timestamp 
                FROM sms 
                WHERE contact_id = ? 
                ORDER BY timestamp DESC 
                LIMIT 1
            )"#,
        )
        .bind(SmsStatus::Read as i32)
        .bind(&self.contact.id)
        .bind(&self.contact.id)
        .execute(pool)
        .await?;

        Ok(())
    }
}

impl ModemSMS {
    pub async fn get_contact_id<'a>(
        &self,
        transaction: &'a mut Transaction<'_, Sqlite>,
    ) -> Result<String> {
        let contact_id = sqlx::query_scalar::<_, String>(
            r#"
            SELECT id FROM contacts WHERE name = ?
            "#,
        )
        .bind(&self.contact)
        .fetch_optional(&mut **transaction)
        .await?;

        if let Some(contact_id) = contact_id {
            Ok(contact_id)
        } else {
            let uuid = Uuid::new_v4().to_string();

            sqlx::query(
                r#"
                INSERT INTO contacts (id, name) VALUES (?, ?)
                "#,
            )
            .bind(&uuid)
            .bind(&self.contact)
            .execute(&mut **transaction)
            .await?;

            Ok(uuid)
        }
    }

    pub async fn insert(&self) -> Result<i64> {
        let pool = get_pool()?;

        let mut transaction = pool.begin().await?;
        let sms_id = self.insert_transaction(&mut transaction).await?;
        transaction.commit().await?;
        Ok(sms_id)
    }

    pub async fn insert_transaction(
        &self,
        transaction: &mut Transaction<'_, Sqlite>,
    ) -> Result<i64> {
        let contact_id = self.get_contact_id(transaction).await?;

        //When send is true, status defaults to Read
        let sms_id = sqlx::query_scalar::<_, i64>(
            r#"
            INSERT INTO sms (contact_id, timestamp, message, sim_id, send, status,
                             uploaded_to_platform, platform_item_id, platform_uploaded_at, platform_response)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id
            "#,
        )
        .bind(contact_id)
        .bind(self.timestamp)
        .bind(&self.message)
        .bind(&self.sim_id)
        .bind(self.send)
        .bind(if self.send {
            SmsStatus::Read as i32
        } else {
            SmsStatus::Unread as i32
        })
        .bind(false)
        .bind(None::<String>)
        .bind(None::<NaiveDateTime>)
        .bind(None::<String>)
        .fetch_one(&mut **transaction)
        .await?;

        Ok(sms_id)
    }
    pub async fn bulk_insert(records: &[Self]) -> Result<Vec<String>> {
        let pool = get_pool()?;

        let mut transaction = pool.begin().await?;

        let mut contact_names = HashSet::new();
        for record in records {
            contact_names.insert(record.contact.clone());
        }

        let contact_names = contact_names.iter().cloned().collect::<Vec<String>>();

        // Write first: a transaction that reads before writing gets "database is locked" at once
        // instead of waiting when another writer commits in between (UK: 1353 insert retries in 2.5 h).
        for contact_name in contact_names.iter() {
            sqlx::query("INSERT OR IGNORE INTO contacts (id, name) VALUES (?, ?)")
                .bind(Uuid::new_v4().to_string())
                .bind(contact_name)
                .execute(&mut *transaction)
                .await?;
        }

        let mut query_builder = QueryBuilder::new("SELECT id, name FROM contacts WHERE name IN (");

        let mut separated = query_builder.separated(", ");
        for contact in contact_names.iter() {
            separated.push_bind(contact);
        }
        separated.push_unseparated(") ");

        let rows = query_builder.build().fetch_all(&mut *transaction).await?;

        let contact_map: HashMap<String, String> = rows
            .into_iter()
            .map(|row| {
                let id: String = row.try_get(0).unwrap();
                let name: String = row.try_get(1).unwrap();

                (name, id)
            })
            .collect();

        for chunk in records.chunks(MAX_BATCH_SIZE) {
            let mut query_builder = QueryBuilder::new(
                "INSERT OR IGNORE INTO sms (contact_id, timestamp, message, sim_id, send, status) ",
            );

            query_builder.push_values(chunk, |mut b, sms| {
                b.push_bind(contact_map.get(&sms.contact))
                    .push_bind(sms.timestamp)
                    .push_bind(&sms.message)
                    .push_bind(&sms.sim_id)
                    .push_bind(sms.send)
                    .push_bind(if sms.send {
                        SmsStatus::Read as i32
                    } else {
                        SmsStatus::Unread as i32
                    });
            });

            query_builder.build().execute(&mut *transaction).await?;
        }

        transaction.commit().await?;

        Ok(contact_map.into_values().collect())
    }
}

/// Represents a queued/sent MMS message
#[derive(Debug, FromRow, Deserialize, Serialize, Clone)]
pub struct MmsMessage {
    pub id: String,
    pub sim_id: String,
    pub to_number: String,
    pub subject: Option<String>,
    /// queued | sending | sent | failed | timeout
    pub status: String,
    pub quectel_err_code: Option<i32>,
    pub http_response_code: Option<i32>,
    pub error_message: Option<String>,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

impl MmsMessage {
    /// Deletes an MMS job and its attachments; a queued job is thereby cancelled. Returns the
    /// status the job had, or `None` when there is no such job. A job being sent is kept.
    pub async fn delete(id: &str) -> Result<Option<String>> {
        let mut tx = get_pool()?.begin().await?;
        let status: Option<String> = sqlx::query_scalar("SELECT status FROM mms_messages WHERE id = ?")
            .bind(id).fetch_optional(&mut *tx).await?;
        if status.as_deref().is_some_and(|status| status != "sending") {
            sqlx::query("DELETE FROM mms_attachments WHERE mms_id = ?").bind(id).execute(&mut *tx).await?;
            sqlx::query("DELETE FROM mms_messages WHERE id = ? AND status != 'sending'").bind(id).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(status)
    }

    /// Deletes every MMS job of a SIM except those being sent; returns how many.
    pub async fn delete_by_sim(sim_id: &str) -> Result<u64> {
        let mut tx = get_pool()?.begin().await?;
        sqlx::query("DELETE FROM mms_attachments WHERE mms_id IN (SELECT id FROM mms_messages WHERE sim_id = ? AND status != 'sending')")
            .bind(sim_id).execute(&mut *tx).await?;
        let deleted = sqlx::query("DELETE FROM mms_messages WHERE sim_id = ? AND status != 'sending'")
            .bind(sim_id).execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok(deleted)
    }

    /// Enqueue a new MMS send job with status "queued". Returns the new job id.
    pub async fn insert_queued(
        sim_id: &str,
        to_number: &str,
        subject: Option<&str>,
    ) -> Result<String> {
        let pool = get_pool()?;
        let id = Uuid::new_v4().to_string();
        let now = chrono::Utc::now().naive_utc();
        sqlx::query(
            r#"INSERT INTO mms_messages (id, sim_id, to_number, subject, status, created_at, updated_at)
               VALUES (?, ?, ?, ?, 'queued', ?, ?)"#,
        )
        .bind(&id)
        .bind(sim_id)
        .bind(to_number)
        .bind(subject)
        .bind(now)
        .bind(now)
        .execute(pool)
        .await?;
        Ok(id)
    }

    /// Fetch up to `limit` jobs that are still queued, oldest first.
    pub async fn get_queued(limit: i64) -> Result<Vec<Self>> {
        let pool = get_pool()?;
        let items = sqlx::query_as(
            r#"SELECT id, sim_id, to_number, subject, status, quectel_err_code, http_response_code,
                      error_message, created_at, updated_at
               FROM mms_messages WHERE status = 'queued' ORDER BY created_at ASC LIMIT ?"#,
        )
        .bind(limit)
        .fetch_all(pool)
        .await?;
        Ok(items)
    }

    pub async fn mark_sending(id: &str) -> Result<()> {
        let pool = get_pool()?;
        sqlx::query("UPDATE mms_messages SET status = 'sending', updated_at = ? WHERE id = ?")
            .bind(chrono::Utc::now().naive_utc())
            .bind(id)
            .execute(pool)
            .await?;
        Ok(())
    }

    /// Record the final outcome of a send attempt.
    pub async fn mark_result(
        id: &str,
        status: &str,
        quectel_err_code: Option<i32>,
        http_response_code: Option<i32>,
        error_message: Option<&str>,
    ) -> Result<()> {
        let pool = get_pool()?;
        sqlx::query(
            r#"UPDATE mms_messages
               SET status = ?, quectel_err_code = ?, http_response_code = ?, error_message = ?, updated_at = ?
               WHERE id = ?"#,
        )
        .bind(status)
        .bind(quectel_err_code)
        .bind(http_response_code)
        .bind(error_message)
        .bind(chrono::Utc::now().naive_utc())
        .bind(id)
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn find_by_id(id: &str) -> Result<Option<Self>> {
        let pool = get_pool()?;
        let item = sqlx::query_as(
            r#"SELECT id, sim_id, to_number, subject, status, quectel_err_code, http_response_code,
                      error_message, created_at, updated_at
               FROM mms_messages WHERE id = ?"#,
        )
        .bind(id)
        .fetch_optional(pool)
        .await?;
        Ok(item)
    }

    pub async fn query_paginated(limit: i64, offset: i64) -> Result<(Vec<Self>, i64)> {
        let pool = get_pool()?;
        let items = sqlx::query_as(
            r#"SELECT id, sim_id, to_number, subject, status, quectel_err_code, http_response_code,
                      error_message, created_at, updated_at
               FROM mms_messages ORDER BY created_at DESC LIMIT ? OFFSET ?"#,
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mms_messages")
            .fetch_one(pool)
            .await?;
        Ok((items, total))
    }
}

/// Attachment metadata (no blob data) — safe to serialize directly in API responses.
#[derive(Debug, FromRow, Deserialize, Serialize, Clone)]
pub struct MmsAttachmentMeta {
    pub id: String,
    pub mms_id: String,
    pub filename: String,
    pub content_type: Option<String>,
    pub size_bytes: i64,
}

/// Namespace for MMS attachment blob storage/retrieval.
pub struct MmsAttachment;

impl MmsAttachment {
    pub async fn insert(
        mms_id: &str,
        filename: &str,
        content_type: Option<&str>,
        data: &[u8],
    ) -> Result<String> {
        let pool = get_pool()?;
        let id = Uuid::new_v4().to_string();
        sqlx::query(
            r#"INSERT INTO mms_attachments (id, mms_id, filename, content_type, size_bytes, data)
               VALUES (?, ?, ?, ?, ?, ?)"#,
        )
        .bind(&id)
        .bind(mms_id)
        .bind(filename)
        .bind(content_type)
        .bind(data.len() as i64)
        .bind(data)
        .execute(pool)
        .await?;
        Ok(id)
    }

    pub async fn list_meta(mms_id: &str) -> Result<Vec<MmsAttachmentMeta>> {
        let pool = get_pool()?;
        let items = sqlx::query_as(
            r#"SELECT id, mms_id, filename, content_type, size_bytes
               FROM mms_attachments WHERE mms_id = ?"#,
        )
        .bind(mms_id)
        .fetch_all(pool)
        .await?;
        Ok(items)
    }

    /// Fetch attachment (filename, raw bytes) pairs for a job, in insertion order.
    pub async fn fetch_all_with_data(mms_id: &str) -> Result<Vec<(String, Vec<u8>)>> {
        let pool = get_pool()?;
        let rows: Vec<(String, Vec<u8>)> = sqlx::query_as(
            r#"SELECT filename, data FROM mms_attachments WHERE mms_id = ? ORDER BY rowid ASC"#,
        )
        .bind(mms_id)
        .fetch_all(pool)
        .await?;
        Ok(rows)
    }
}

/// Per-SIM MMS profile (APN/MMSC/proxy differ by carrier).
#[derive(Debug, FromRow, Deserialize, Serialize, Clone, Default)]
pub struct MmsProfile {
    pub sim_id: String,
    pub mms_apn: Option<String>,
    pub mms_mmsc: Option<String>,
    pub mms_proxy_host: Option<String>,
    pub mms_proxy_port: Option<i32>,
    pub mms_send_mode: Option<String>,
    #[serde(skip_serializing)]
    pub mms_send_mode_source: Option<String>,
    pub ftp_apn: Option<String>,
}

impl MmsProfile {
    pub async fn get(sim_id: &str) -> Result<Option<Self>> {
        let pool = get_pool()?;
        let row: Option<(String, Option<String>, Option<String>, Option<String>, Option<i32>, Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
            r#"SELECT id, mms_apn, mms_mmsc, mms_proxy_host, mms_proxy_port, mms_send_mode, mms_send_mode_source, ftp_apn FROM sim_cards WHERE id = ?"#,
        )
        .bind(sim_id)
        .fetch_optional(pool)
        .await?;
        Ok(row.map(
            |(sim_id, mms_apn, mms_mmsc, mms_proxy_host, mms_proxy_port, mms_send_mode, mms_send_mode_source, ftp_apn)| Self {
                sim_id,
                mms_apn,
                mms_mmsc,
                mms_proxy_host,
                mms_proxy_port,
                mms_send_mode,
                mms_send_mode_source,
                ftp_apn,
            },
        ))
    }

    pub async fn set(
        sim_id: &str,
        mms_apn: Option<&str>,
        mms_mmsc: Option<&str>,
        mms_proxy_host: Option<&str>,
        mms_proxy_port: Option<i32>,
        mms_send_mode: Option<&str>,
        ftp_apn: Option<&str>,
    ) -> Result<()> {
        let pool = get_pool()?;
        sqlx::query(
             r#"UPDATE sim_cards SET mms_apn = ?, mms_mmsc = ?, mms_proxy_host = ?, mms_proxy_port = ?,
             mms_send_mode = COALESCE(?, mms_send_mode),
             mms_send_mode_source = CASE WHEN ? IS NULL THEN mms_send_mode_source ELSE 'user' END,
             ftp_apn = ?
               WHERE id = ?"#,
        )
        .bind(mms_apn)
        .bind(mms_mmsc)
        .bind(mms_proxy_host)
        .bind(mms_proxy_port)
        .bind(mms_send_mode)
        .bind(mms_send_mode)
        .bind(ftp_apn)
        .bind(sim_id)
        .execute(pool)
        .await?;
        Ok(())
    }
}

/// A detected MMS WAP-push notification (phase 1: detect + store) whose content
/// may since have been fetched and decoded (phase 2, see `mms_retrieve.rs`).
#[derive(Debug, FromRow, Deserialize, Serialize, Clone)]
pub struct MmsInboxNotification {
    pub id: String,
    pub sim_id: String,
    pub sender: String,
    pub transaction_id: String,
    pub content_location: Option<String>,
    pub message_size: Option<i64>,
    pub message_class: Option<String>,
    pub expiry_at: Option<NaiveDateTime>,
    /// notified | fetching | fetched | failed | expired
    pub status: String,
    pub error_message: Option<String>,
    pub retry_count: i32,
    pub next_retry_at: Option<NaiveDateTime>,
    /// Populated once the content has been fetched and decoded (status = "fetched").
    pub subject: Option<String>,
    pub from_address: Option<String>,
    pub fetched_at: Option<NaiveDateTime>,
    pub report_recipient: Option<String>,
    pub report_status: Option<i32>,
    #[serde(skip_serializing)]
    // Kept for re-processing if the decoder in mms_wap.rs/mms_retrieve.rs is
    // fixed later; not useful to API consumers.
    #[allow(dead_code)]
    pub notification_raw: Vec<u8>,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

impl MmsInboxNotification {
    /// Deletes a received MMS and its decoded parts. Returns the status it had, or `None` when
    /// there is no such MMS. One being fetched right now is kept.
    pub async fn delete(id: &str) -> Result<Option<String>> {
        let mut tx = get_pool()?.begin().await?;
        let status: Option<String> = sqlx::query_scalar("SELECT status FROM mms_inbox WHERE id = ?")
            .bind(id).fetch_optional(&mut *tx).await?;
        if status.as_deref().is_some_and(|status| status != "fetching") {
            sqlx::query("DELETE FROM mms_inbox_parts WHERE inbox_id = ?").bind(id).execute(&mut *tx).await?;
            sqlx::query("DELETE FROM mms_inbox WHERE id = ? AND status != 'fetching'").bind(id).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(status)
    }

    /// Deletes every received MMS of a SIM except those being fetched; returns how many.
    pub async fn delete_by_sim(sim_id: &str) -> Result<u64> {
        let mut tx = get_pool()?.begin().await?;
        sqlx::query("DELETE FROM mms_inbox_parts WHERE inbox_id IN (SELECT id FROM mms_inbox WHERE sim_id = ? AND status != 'fetching')")
            .bind(sim_id).execute(&mut *tx).await?;
        let deleted = sqlx::query("DELETE FROM mms_inbox WHERE sim_id = ? AND status != 'fetching'")
            .bind(sim_id).execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok(deleted)
    }

    /// Insert a newly-seen notification, or refresh an existing one if the carrier
    /// re-sent the same (sim_id, transaction_id) — common when the network retries
    /// delivery before we've fetched the content.
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_or_update(
        sim_id: &str,
        transaction_id: &str,
        sender: &str,
        content_location: Option<&str>,
        message_size: Option<i64>,
        expiry_at: Option<NaiveDateTime>,
        message_class: Option<&str>,
        notification_raw: &[u8],
        received_at: NaiveDateTime,
    ) -> Result<()> {
        let pool = get_pool()?;
        let now = chrono::Utc::now().naive_utc();

        let existing: Option<String> =
            sqlx::query_scalar("SELECT id FROM mms_inbox WHERE sim_id = ? AND transaction_id = ?")
                .bind(sim_id)
                .bind(transaction_id)
                .fetch_optional(pool)
                .await?;

        if let Some(id) = existing {
            sqlx::query(
                r#"UPDATE mms_inbox
                   SET sender = ?, content_location = ?, message_size = ?, expiry_at = ?,
                       message_class = ?, notification_raw = ?, updated_at = ?
                   WHERE id = ?"#,
            )
            .bind(sender)
            .bind(content_location)
            .bind(message_size)
            .bind(expiry_at)
            .bind(message_class)
            .bind(notification_raw)
            .bind(now)
            .bind(&id)
            .execute(pool)
            .await?;
        } else {
            let id = Uuid::new_v4().to_string();
            sqlx::query(
                r#"INSERT INTO mms_inbox
                   (id, sim_id, sender, transaction_id, content_location, message_size,
                    message_class, expiry_at, status, retry_count, notification_raw, created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'notified', 0, ?, ?, ?)"#,
            )
            .bind(&id)
            .bind(sim_id)
            .bind(sender)
            .bind(transaction_id)
            .bind(content_location)
            .bind(message_size)
            .bind(message_class)
            .bind(expiry_at)
            .bind(notification_raw)
            .bind(received_at)
            .bind(now)
            .execute(pool)
            .await?;
        }
        Ok(())
    }

    pub async fn insert_delivery_report(
        sim_id: &str,
        message_id: &str,
        sender: &str,
        recipient: Option<&str>,
        delivery_status: Option<u8>,
        received_at: NaiveDateTime,
        notification_raw: &[u8],
    ) -> Result<()> {
        let pool = get_pool()?;
        let now = chrono::Utc::now().naive_utc();
        let message_class = delivery_status.map(|status| format!("delivery-status-0x{status:02X}"));
        let existing: Option<String> = sqlx::query_scalar(
            "SELECT id FROM mms_inbox WHERE sim_id = ? AND transaction_id = ?",
        )
        .bind(sim_id)
        .bind(message_id)
        .fetch_optional(pool)
        .await?;

        if let Some(id) = existing {
            sqlx::query(
                r#"UPDATE mms_inbox
                   SET sender = ?, report_recipient = ?, report_status = ?, message_class = ?,
                       status = 'delivery_report',
                       notification_raw = ?, updated_at = ?
                   WHERE id = ?"#,
            )
            .bind(sender)
            .bind(recipient)
            .bind(delivery_status.map(i32::from))
            .bind(message_class.as_deref())
            .bind(notification_raw)
            .bind(now)
            .bind(id)
            .execute(pool)
            .await?;
        } else {
            let id = Uuid::new_v4().to_string();
            sqlx::query(
                r#"INSERT INTO mms_inbox
                   (id, sim_id, sender, transaction_id, message_class, status, retry_count,
                    report_recipient, report_status, notification_raw, created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, 'delivery_report', 0, ?, ?, ?, ?, ?)"#,
            )
            .bind(id)
            .bind(sim_id)
            .bind(sender)
            .bind(message_id)
            .bind(message_class.as_deref())
            .bind(recipient)
            .bind(delivery_status.map(i32::from))
            .bind(notification_raw)
            .bind(received_at)
            .bind(now)
            .execute(pool)
            .await?;
        }
        Ok(())
    }

    pub async fn query_paginated(limit: i64, offset: i64) -> Result<(Vec<Self>, i64)> {
        let pool = get_pool()?;
        let items = sqlx::query_as(
            r#"SELECT id, sim_id, sender, transaction_id, content_location, message_size,
                      message_class, expiry_at, status, error_message, retry_count, next_retry_at,
                      subject, from_address, fetched_at, report_recipient, report_status,
                      notification_raw, created_at, updated_at
               FROM mms_inbox ORDER BY created_at DESC LIMIT ? OFFSET ?"#,
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mms_inbox")
            .fetch_one(pool)
            .await?;
        Ok((items, total))
    }

    pub async fn find_by_id(id: &str) -> Result<Option<Self>> {
        let pool = get_pool()?;
        let item = sqlx::query_as(
            r#"SELECT id, sim_id, sender, transaction_id, content_location, message_size,
                      message_class, expiry_at, status, error_message, retry_count, next_retry_at,
                      subject, from_address, fetched_at, report_recipient, report_status,
                      notification_raw, created_at, updated_at
               FROM mms_inbox WHERE id = ?"#,
        )
        .bind(id)
        .fetch_optional(pool)
        .await?;
        Ok(item)
    }

    /// Fetch up to `limit` notifications eligible for a content-fetch attempt:
    /// newly notified, or previously failed but due for retry, and not yet past
    /// their expiry (the MMSC will have discarded expired content anyway).
    pub async fn get_fetchable(limit: i64) -> Result<Vec<Self>> {
        let pool = get_pool()?;
        let now = chrono::Utc::now().naive_utc();
        let items = sqlx::query_as(
            r#"SELECT id, sim_id, sender, transaction_id, content_location, message_size,
                      message_class, expiry_at, status, error_message, retry_count, next_retry_at,
                      subject, from_address, fetched_at, report_recipient, report_status,
                      notification_raw, created_at, updated_at
               FROM mms_inbox
               WHERE status IN ('notified', 'failed')
                 AND content_location IS NOT NULL
                 AND (next_retry_at IS NULL OR next_retry_at <= ?)
                 AND (expiry_at IS NULL OR expiry_at > ?)
               ORDER BY created_at ASC
               LIMIT ?"#,
        )
        .bind(now)
        .bind(now)
        .bind(limit)
        .fetch_all(pool)
        .await?;
        Ok(items)
    }

    /// Mark any still-fetchable notifications that are now past their expiry as
    /// "expired" so the worker stops retrying content the MMSC has discarded.
    pub async fn expire_overdue() -> Result<u64> {
        let pool = get_pool()?;
        let now = chrono::Utc::now().naive_utc();
        let result = sqlx::query(
            r#"UPDATE mms_inbox SET status = 'expired', updated_at = ?
               WHERE status IN ('notified', 'failed') AND expiry_at IS NOT NULL AND expiry_at <= ?"#,
        )
        .bind(now)
        .bind(now)
        .execute(pool)
        .await?;
        Ok(result.rows_affected())
    }

    pub async fn mark_fetching(id: &str) -> Result<()> {
        let pool = get_pool()?;
        sqlx::query("UPDATE mms_inbox SET status = 'fetching', updated_at = ? WHERE id = ?")
            .bind(chrono::Utc::now().naive_utc())
            .bind(id)
            .execute(pool)
            .await?;
        Ok(())
    }

    pub async fn mark_fetched(
        id: &str,
        subject: Option<&str>,
        from_address: Option<&str>,
    ) -> Result<()> {
        let pool = get_pool()?;
        let now = chrono::Utc::now().naive_utc();
        sqlx::query(
            r#"UPDATE mms_inbox
               SET status = 'fetched', subject = ?, from_address = ?, fetched_at = ?,
                   error_message = NULL, next_retry_at = NULL, updated_at = ?
               WHERE id = ?"#,
        )
        .bind(subject)
        .bind(from_address)
        .bind(now)
        .bind(now)
        .bind(id)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Record a failed fetch attempt. `next_retry_at = None` means retries are
    /// exhausted -- the row stays in "failed" but will no longer be picked up by
    /// `get_fetchable()`.
    pub async fn mark_fetch_failed(
        id: &str,
        error_message: &str,
        next_retry_at: Option<NaiveDateTime>,
    ) -> Result<()> {
        let pool = get_pool()?;
        sqlx::query(
            r#"UPDATE mms_inbox
               SET status = 'failed', error_message = ?, retry_count = retry_count + 1,
                   next_retry_at = ?, updated_at = ?
               WHERE id = ?"#,
        )
        .bind(error_message)
        .bind(next_retry_at)
        .bind(chrono::Utc::now().naive_utc())
        .bind(id)
        .execute(pool)
        .await?;
        Ok(())
    }
}

/// One decoded part of a fetched MMS (SMIL, text, image, ...). Metadata-only
/// variant (no blob) is used for list views; `fetch_data` retrieves the bytes.
#[derive(Debug, FromRow, Deserialize, Serialize, Clone)]
pub struct MmsInboxPartMeta {
    pub id: String,
    pub inbox_id: String,
    pub content_type: Option<String>,
    pub filename: Option<String>,
    pub size_bytes: i64,
}

/// Namespace for fetched MMS part storage/retrieval.
pub struct MmsInboxPart;

impl MmsInboxPart {
    pub async fn insert(
        inbox_id: &str,
        content_type: &str,
        filename: Option<&str>,
        data: &[u8],
    ) -> Result<String> {
        let pool = get_pool()?;
        let id = Uuid::new_v4().to_string();
        sqlx::query(
            r#"INSERT INTO mms_inbox_parts (id, inbox_id, content_type, filename, size_bytes, data, created_at)
               VALUES (?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(&id)
        .bind(inbox_id)
        .bind(content_type)
        .bind(filename)
        .bind(data.len() as i64)
        .bind(data)
        .bind(chrono::Utc::now().naive_utc())
        .execute(pool)
        .await?;
        Ok(id)
    }

    /// Replace any previously stored parts for this notification (used when a
    /// retry succeeds after a partial failure, so stale parts don't linger).
    pub async fn delete_all_for_inbox(inbox_id: &str) -> Result<()> {
        let pool = get_pool()?;
        sqlx::query("DELETE FROM mms_inbox_parts WHERE inbox_id = ?")
            .bind(inbox_id)
            .execute(pool)
            .await?;
        Ok(())
    }

    pub async fn list_meta(inbox_id: &str) -> Result<Vec<MmsInboxPartMeta>> {
        let pool = get_pool()?;
        let items = sqlx::query_as(
            r#"SELECT id, inbox_id, content_type, filename, size_bytes
               FROM mms_inbox_parts WHERE inbox_id = ? ORDER BY rowid ASC"#,
        )
        .bind(inbox_id)
        .fetch_all(pool)
        .await?;
        Ok(items)
    }

    /// Fetch a single part's raw bytes + content type, for a download/view endpoint.
    pub async fn fetch_data(
        part_id: &str,
    ) -> Result<Option<(Option<String>, Option<String>, Vec<u8>)>> {
        let pool = get_pool()?;
        let row: Option<(Option<String>, Option<String>, Vec<u8>)> = sqlx::query_as(
            r#"SELECT content_type, filename, data FROM mms_inbox_parts WHERE id = ?"#,
        )
        .bind(part_id)
        .fetch_optional(pool)
        .await?;
        Ok(row)
    }
}

/// Initializes SQLite database
/// Append a row to the eSIM operation audit log. Best-effort: callers log but
/// do not fail their operation if this write fails.
pub async fn log_esim_operation(
    com_port: &str,
    eid: Option<&str>,
    op_type: &str,
    params_json: Option<&str>,
    result_code: Option<i64>,
    message: Option<&str>,
) -> Result<()> {
    let pool = get_pool()?;
    sqlx::query(
        r#"INSERT INTO esim_operations (com_port, eid, op_type, params_json, result_code, message)
           VALUES (?, ?, ?, ?, ?, ?)"#,
    )
    .bind(com_port)
    .bind(eid)
    .bind(op_type)
    .bind(params_json)
    .bind(result_code)
    .bind(message)
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct EsimLatestOperation {
    pub com_port: String,
    pub op_type: String,
    pub result_code: Option<i64>,
    pub message: Option<String>,
    pub created_at: String,
}

/// Return the most recent eSIM audit row per requested port.
pub async fn get_latest_esim_operations_by_ports(
    com_ports: &[String],
) -> Result<HashMap<String, EsimLatestOperation>> {
    if com_ports.is_empty() {
        return Ok(HashMap::new());
    }

    let pool = get_pool()?;
    let mut qb = QueryBuilder::<Sqlite>::new(
        "SELECT o.com_port, o.op_type, o.result_code, o.message, o.created_at \
         FROM esim_operations o \
         WHERE o.id IN (\
            SELECT MAX(id) FROM esim_operations WHERE com_port IN (",
    );

    {
        let mut separated = qb.separated(", ");
        for com in com_ports {
            separated.push_bind(com);
        }
    }

    qb.push(") GROUP BY com_port) \
             ORDER BY o.id DESC");

    let rows = qb.build().fetch_all(pool).await?;
    let mut out = HashMap::new();
    for row in rows {
        let item = EsimLatestOperation {
            com_port: row.get("com_port"),
            op_type: row.get("op_type"),
            result_code: row.get("result_code"),
            message: row.get("message"),
            created_at: row.get("created_at"),
        };
        out.insert(item.com_port.clone(), item);
    }
    Ok(out)
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct PortHardware {
    pub com_port: String,
    pub machine_type: String,
    pub type_reply: Option<String>,
    pub eid: Option<String>,
    pub active_slot: Option<i64>,
    pub profiles_refreshed_at: Option<String>,
    pub detected_at: Option<String>,
    pub updated_at: String,
}

const PORT_HARDWARE_COLUMNS: &str = "com_port, machine_type, type_reply, eid, active_slot, profiles_refreshed_at, detected_at, updated_at";

pub async fn upsert_port_machine_type(
    com_port: &str,
    machine_type: &str,
    type_reply: Option<&str>,
) -> Result<()> {
    upsert_port_machine_type_in_pool(get_pool()?, com_port, machine_type, type_reply).await
}

async fn upsert_port_machine_type_in_pool(
    pool: &SqlitePool,
    com_port: &str,
    machine_type: &str,
    type_reply: Option<&str>,
) -> Result<()> {
    // Every SIM rotation probes the port again; an unchanged type is not written (UK: hundreds of
    // upserts waiting on the write lock per rotation).
    let current: Option<(String, Option<String>)> = sqlx::query_as("SELECT machine_type, type_reply FROM port_hardware WHERE com_port = ?")
        .bind(com_port)
        .fetch_optional(pool)
        .await?;
    if current.is_some_and(|(stored_type, stored_reply)| stored_type == machine_type && stored_reply.as_deref() == type_reply) {
        return Ok(());
    }
    let mut transaction = pool.begin().await?;
    sqlx::query(
        r#"INSERT INTO port_hardware (com_port, machine_type, type_reply, detected_at, updated_at)
           VALUES (?, ?, ?, datetime('now'), datetime('now'))
           ON CONFLICT(com_port) DO UPDATE SET
               machine_type = excluded.machine_type,
               type_reply = excluded.type_reply,
               eid = CASE WHEN excluded.machine_type IN ('normal', 'msim') THEN NULL ELSE port_hardware.eid END,
               profiles_refreshed_at = CASE WHEN excluded.machine_type IN ('normal', 'msim') THEN NULL ELSE port_hardware.profiles_refreshed_at END,
               detected_at = excluded.detected_at,
               updated_at = excluded.updated_at"#,
    )
    .bind(com_port)
    .bind(machine_type)
    .bind(type_reply)
    .execute(&mut *transaction)
    .await?;
    if matches!(machine_type, "normal" | "msim") {
        sqlx::query("DELETE FROM esim_profiles WHERE com_port = ?")
            .bind(com_port)
            .execute(&mut *transaction)
            .await?;
    }
    transaction.commit().await?;
    Ok(())
}

#[cfg(test)]
mod hardware_type_tests {
    use super::*;

    #[tokio::test]
    async fn plain_database_is_encrypted_in_place() {
        let root = std::env::temp_dir().join(format!("sms-gateway-encrypt-test-{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("data.db");
        let plain = SqlitePoolOptions::new().max_connections(1)
            .connect_with(connect_options(&path, None).create_if_missing(true)
                .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)).await.unwrap();
        sqlx::query("CREATE TABLE sample (value TEXT)").execute(&plain).await.unwrap();
        sqlx::query("INSERT INTO sample VALUES ('secret')").execute(&plain).await.unwrap();
        plain.close().await;
        assert!(is_plain_database(&path));

        encrypt_plain_database(&path, "k'1").await.unwrap();
        assert!(!is_plain_database(&path));
        assert!(!std::fs::read(&path).unwrap().windows(6).any(|window| window == b"secret"));
        let pool = SqlitePoolOptions::new().max_connections(1).connect_with(connect_options(&path, Some("k'1"))).await.unwrap();
        let values: Vec<String> = sqlx::query_scalar("SELECT value FROM sample").fetch_all(&pool).await.unwrap();
        assert_eq!(values, vec!["secret"]);
        pool.close().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bare_codes_never_count_for_self_naming_services() {
        for name in ["whatsapp（WS/WA）", "OpenAI / ChatGpt", "Telegram/TG（飞机）"] {
            assert!(item_names_itself(name), "{name}");
            assert!(!message_names_item("183039", name), "{name}");
        }
        assert!(message_names_item("Your WhatsApp code: 123-456", "whatsapp（WS/WA）"));
        assert!(message_names_item("您的 OpenAI 验证代码是：543278", "OpenAI / ChatGpt"));
        assert!(!item_names_itself("Facebook(脸书)"));
        assert!(!item_names_itself("Bilibili (哔哩哔哩)"));
        assert!(!item_names_itself("Yahoo（雅虎）"));
    }

    #[test]
    fn flash_call_code_is_written_per_platform() {
        let stored = "来电号码转短信[+394608809134]:394608809134";
        assert_eq!(flash_call_content_for("worldcode", stored), "来电号码转短信[三九四六零八八零九一三四]:394608809134");
        assert_eq!(flash_call_content_for("redline", stored), stored);
        assert_eq!(flash_call_content_for("worldcode", "来电号码转短信[02081033139]:02081033139"),
            "来电号码转短信[零二零八一零三三一三九]:02081033139");
        assert_eq!(flash_call_content_for("worldcode", "Your code:123456"), "Your code:123456");
    }

    #[test]
    fn sms_is_matched_to_the_item_it_names() {
        assert!(message_names_item("Telegram code: 72850", "Telegram/TG（飞机）"));
        assert!(!message_names_item("Telegram code: 72850", "Facebook（脸书）"));
        assert!(message_names_item("<#> 08360 is your Facebook code\nLaz+nxCarLW", "Facebook（脸书）"));
        assert!(!message_names_item("Your code is 12345", "Viber"));
        assert!(message_names_item("Your WhatsApp Voice otp code: 734606", "whatsapp（WS/WA）"));
        assert!(message_names_item("WhatsApp voice code 734606", "WhatsApp / WS"));
    }

    #[test]
    fn only_distinctive_words_name_another_service() {
        assert!(message_names_service("434846 is your Ticketmaster code.", "Ticketmaster"));
        assert!(message_names_service("Telegram code: 39237", "Telegram (TG) / (飞机)"));
        assert!(!message_names_service("Your code is 12345", "Any other"));
        assert!(!message_names_service("Your verification code is 12345", "GoogleVoice"));
        assert!(!message_names_service("来电号码转短信[+447700900123]:447700900123", "Viber"));
        assert!(!message_names_service("Hello - 430098", "HELLO CYCLING"));
        assert!(message_names_service("Your LINE verification code is 1234", "LINE（赖）"));
        assert_eq!(message_code_length("Hello - 430098"), Some(6));
        assert_eq!(message_code("<#> 08114 is your Facebook code\nLaz+nxCarLW").as_deref(), Some("08114"));
        assert_eq!(message_code("Your verification code for the session is: 08114\n \n  ").as_deref(), Some("08114"));
        assert_eq!(message_code("FB-59117 is your Facebook confirmation code").as_deref(), Some("59117"));
    }

    #[tokio::test]
    async fn voice_otp_progress_migration_preserves_existing_call_audio() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("CREATE TABLE calls (id TEXT PRIMARY KEY, recording BLOB, transcript TEXT);
            INSERT INTO calls VALUES ('existing', X'010203', 'existing transcript');")
            .execute(&pool).await.unwrap();
        sqlx::raw_sql(include_str!("../migrations/20261106000003_local_voice_otp.sql"))
            .execute(&pool).await.unwrap();
        let progress = crate::transcribe::VoiceOtpProgress {
            state: "completed".into(), provider: "local".into(), otp: Some("005861".into()),
            ..Default::default()
        };
        Call::save_voice_otp_in_pool(&pool, "existing", &progress).await.unwrap();
        let row: (Vec<u8>, String, String) = sqlx::query_as(
            "SELECT recording, transcript, voice_otp FROM calls WHERE id = 'existing'",
        ).fetch_one(&pool).await.unwrap();
        assert_eq!(row.0, vec![1, 2, 3]);
        assert_eq!(row.1, "existing transcript");
        let restored: crate::transcribe::VoiceOtpProgress = serde_json::from_str(&row.2).unwrap();
        assert_eq!(restored.otp.as_deref(), Some("005861"));
    }

    #[tokio::test]
    async fn voice_otp_restart_marks_only_unfinished_jobs_interrupted() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("CREATE TABLE calls (id TEXT PRIMARY KEY, status TEXT, ended_at TEXT, voice_otp TEXT);
            INSERT INTO calls VALUES ('running', 'active', NULL, '{\"state\":\"transcribing_prompt\",\"provider\":\"local\"}'),
                ('done', 'ended', 'old', '{\"state\":\"completed\",\"otp\":\"005861\"}'),
                ('ordinary', 'ended', 'old', NULL);")
            .execute(&pool).await.unwrap();
        Call::interrupt_voice_otp_in_pool(&pool).await.unwrap();
        let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT id, status, json_extract(voice_otp, '$.state') FROM calls ORDER BY id",
        ).fetch_all(&pool).await.unwrap();
        assert_eq!(rows, vec![
            ("done".into(), "ended".into(), Some("completed".into())),
            ("ordinary".into(), "ended".into(), None),
            ("running".into(), "ended".into(), Some("interrupted".into())),
        ]);
    }

    #[tokio::test]
    async fn welcome_sms_identity_lock_excludes_same_card_but_not_other_cards() {
        let guard = SimCard::lock_phone_number("welcome-lock-card").await;
        let mut same_card = Box::pin(SimCard::lock_phone_number("welcome-lock-card"));
        assert!(futures::poll!(&mut same_card).is_pending());
        let other_card = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            SimCard::lock_phone_number("welcome-lock-other-card"),
        ).await.expect("different SIM numbers must not share a lock");
        drop(other_card);
        drop(guard);
        assert!(futures::poll!(&mut same_card).is_ready());
    }

    #[tokio::test]
    async fn welcome_sms_identity_preserves_manual_conflicting_and_repeated_numbers() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("CREATE TABLE sim_cards (id TEXT PRIMARY KEY, phone_number TEXT,
            phone_number_source TEXT, updated_at TEXT);
            INSERT INTO sim_cards VALUES ('unknown', NULL, NULL, 'old'),
                ('manual', '7848998171', 'manual', 'old'),
                ('cleared', NULL, 'manual', 'old'),
                ('conflict', '7700000000', 'sim_read', 'old'),
                ('same', '07848998171', 'sim_read', 'old');")
            .execute(&pool).await.unwrap();
        sqlx::raw_sql(include_str!("../migrations/20261106000001_welcome_sms_identity.sql"))
            .execute(&pool).await.unwrap();
        for (id, phone, source, expected) in [
            ("unknown", None, None, true),
            ("manual", Some("7848998171"), Some("manual"), false),
            ("cleared", None, Some("manual"), false),
            ("conflict", Some("7700000000"), Some("sim_read"), false),
            ("same", Some("07848998171"), Some("sim_read"), true),
        ] {
            let card = SimCard {
                id: id.to_string(), phone_number: phone.map(String::from),
                phone_number_source: source.map(String::from), ..Default::default()
            };
            assert_eq!(SimCard::save_welcome_sms_identity_in_pool(&pool, &card, "7848998171", "Three").await.unwrap(), expected);
            assert!(!SimCard::save_welcome_sms_identity_in_pool(&pool, &card, "7848998171", "Three").await.unwrap());
        }
        let rows: Vec<(String, Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT id, phone_number, phone_number_source, operator_name FROM sim_cards ORDER BY id",
        ).fetch_all(&pool).await.unwrap();
        assert_eq!(rows, vec![
            ("cleared".into(), None, Some("manual".into()), None),
            ("conflict".into(), Some("7700000000".into()), Some("sim_read".into()), None),
            ("manual".into(), Some("7848998171".into()), Some("manual".into()), None),
            ("same".into(), Some("7848998171".into()), Some("welcome_sms".into()), Some("Three".into())),
            ("unknown".into(), Some("7848998171".into()), Some("welcome_sms".into()), Some("Three".into())),
        ]);
    }

    #[tokio::test]
    async fn welcome_sms_identity_does_not_race_a_manual_edit() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("CREATE TABLE sim_cards (id TEXT PRIMARY KEY, phone_number TEXT,
            phone_number_source TEXT, operator_name TEXT, updated_at TEXT);
            INSERT INTO sim_cards VALUES ('card', NULL, 'manual', NULL, 'old');")
            .execute(&pool).await.unwrap();
        let before_edit = SimCard { id: "card".into(), ..Default::default() };
        assert!(!SimCard::save_welcome_sms_identity_in_pool(&pool, &before_edit, "7848998171", "Three").await.unwrap());
    }

    #[tokio::test]
    async fn msim_phone_backfill_preserves_manual_numbers_and_missing_imsi() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("CREATE TABLE sim_cards (id TEXT PRIMARY KEY, imsi TEXT, phone_number TEXT,
            phone_number_source TEXT, updated_at TEXT);
            INSERT INTO sim_cards VALUES ('manual', 'old-imsi', '77123456', 'manual', 'old'),
                ('cleared', 'old-imsi', NULL, 'manual', 'old'),
                ('legacy', 'old-imsi', '77999999', NULL, 'old'),
                ('missing', 'old-imsi', NULL, NULL, 'old');")
            .execute(&pool).await.unwrap();
        for id in ["manual", "cleared", "legacy", "missing"] {
            SimCard::backfill_identity_in_pool(&pool, id, None, Some("77000000")).await.unwrap();
        }
        let rows: Vec<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT id, imsi, phone_number, phone_number_source FROM sim_cards ORDER BY id",
        ).fetch_all(&pool).await.unwrap();
        assert_eq!(rows, vec![
            ("cleared".into(), "old-imsi".into(), None, Some("manual".into())),
            ("legacy".into(), "old-imsi".into(), Some("77999999".into()), None),
            ("manual".into(), "old-imsi".into(), Some("77123456".into()), Some("manual".into())),
            ("missing".into(), "old-imsi".into(), Some("77000000".into()), Some("sim_read".into())),
        ]);
        SimCard::backfill_identity_in_pool(&pool, "manual", Some("new-imsi"), Some("77111111")).await.unwrap();
        let row: (String, String) = sqlx::query_as("SELECT imsi, phone_number FROM sim_cards WHERE id = 'manual'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(row, ("new-imsi".into(), "77123456".into()));
    }

    #[tokio::test]
    async fn msim_schema_keeps_phone_identity_and_limits_slots() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("CREATE TABLE sim_cards (id TEXT PRIMARY KEY, phone_number TEXT);
            INSERT INTO sim_cards VALUES ('card-a', '77123456');")
            .execute(&pool).await.unwrap();
        sqlx::raw_sql(include_str!("../migrations/20261030000003_msim.sql"))
            .execute(&pool).await.unwrap();
        for slot in 1..=4 {
            sqlx::query("INSERT INTO msim_slots (com_port, slot) VALUES ('COM1', ?)")
                .bind(slot).execute(&pool).await.unwrap();
        }
        assert!(sqlx::query("INSERT INTO msim_slots (com_port, slot) VALUES ('COM1', 5)")
            .execute(&pool).await.is_err());
        let phone: String = sqlx::query_scalar("SELECT phone_number FROM sim_cards WHERE id = 'card-a'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(phone, "77123456");
        sqlx::query("INSERT INTO msim_operations (id, com_port, status, snapshot) VALUES ('one', 'COM1', 'running', '{}')")
            .execute(&pool).await.unwrap();
        assert!(sqlx::query("INSERT INTO msim_operations (id, com_port, status, snapshot) VALUES ('two', 'COM1', 'running', '{}')")
            .execute(&pool).await.is_err());
    }

    async fn seeded_pool() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../migrations/20261030000001_port_hardware.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE esim_profiles (com_port TEXT, iccid TEXT);
             CREATE TABLE sim_cards (id TEXT PRIMARY KEY, phone_number TEXT);
             INSERT INTO port_hardware (com_port, machine_type, eid, profiles_refreshed_at)
             VALUES ('COM1', 'esim', 'keep-eid', '2026-10-30'),
                    ('COM2', 'esim', 'stale-eid', '2026-10-30');
             INSERT INTO esim_profiles (com_port, iccid)
             VALUES ('COM1', 'keep-card'), ('COM2', 'old-card');
             INSERT INTO sim_cards (id, phone_number) VALUES ('old-card', '77123456');",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    #[tokio::test]
    async fn shared_sender_conversation_is_scoped_to_the_viewed_sim() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        migrate!("./migrations").run(&pool).await.unwrap();
        sqlx::query("INSERT INTO contacts (id, name) VALUES ('three', 'Three')").execute(&pool).await.unwrap();
        for (sim, number) in [("COM15-SIM", "07848998171"), ("COM16-SIM", "07848960859")] {
            sqlx::query("INSERT INTO sms (timestamp, message, contact_id, send, status, sim_id) VALUES ('2026-11-04 10:45:07', ?, 'three', 0, 0, ?)")
                .bind(format!("Hi there, welcome to Three. Your number for this SIM is {number}."))
                .bind(sim)
                .execute(&pool).await.unwrap();
        }
        let com15 = Sms::page_by_contact_in_pool(&pool, "three", Some("COM15-SIM"), 1, 50).await.unwrap();
        assert_eq!(com15.len(), 1);
        assert!(com15[0].message.contains("07848998171") && com15[0].sim_id == "COM15-SIM");
        let unread_other: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sms WHERE sim_id = 'COM16-SIM' AND status = 0")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(unread_other, 1, "viewing COM15 must not mark COM16's SMS as read");
        assert_eq!(Sms::page_by_contact_in_pool(&pool, "three", None, 1, 50).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn non_esim_detection_clears_only_the_ports_esim_cache() {
        for machine_type in ["msim", "normal"] {
            let pool = seeded_pool().await;
            upsert_port_machine_type_in_pool(&pool, "COM2", machine_type, Some("MSIM"))
                .await
                .unwrap();
            let hardware: (String, Option<String>, Option<String>) = sqlx::query_as(
                "SELECT machine_type, eid, profiles_refreshed_at FROM port_hardware WHERE com_port = 'COM2'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(hardware, (machine_type.to_string(), None, None));
            let profiles: Vec<(String, String)> = sqlx::query_as(
                "SELECT com_port, iccid FROM esim_profiles",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(profiles, vec![("COM1".to_string(), "keep-card".to_string())]);
            let phone: String = sqlx::query_scalar(
                "SELECT phone_number FROM sim_cards WHERE id = 'old-card'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(phone, "77123456");
        }
    }

    #[tokio::test]
    async fn esim_or_uncertain_detection_preserves_the_cache() {
        for machine_type in ["esim", "unknown"] {
            let pool = seeded_pool().await;
            upsert_port_machine_type_in_pool(&pool, "COM2", machine_type, None)
                .await
                .unwrap();
            let hardware: (Option<String>, Option<String>) = sqlx::query_as(
                "SELECT eid, profiles_refreshed_at FROM port_hardware WHERE com_port = 'COM2'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(hardware, (Some("stale-eid".to_string()), Some("2026-10-30".to_string())));
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM esim_profiles")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(count, 2);
        }
    }

    #[tokio::test]
    async fn migration_repairs_already_classified_msim_ports() {
        let pool = seeded_pool().await;
        sqlx::query("UPDATE port_hardware SET machine_type = 'msim' WHERE com_port = 'COM2'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../migrations/20261030000002_port_esim_cache.sql"))
            .execute(&pool)
            .await
            .unwrap();
        let eid: Option<String> = sqlx::query_scalar(
            "SELECT eid FROM port_hardware WHERE com_port = 'COM2'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(eid, None);
        let profiles: Vec<(String, String)> = sqlx::query_as(
            "SELECT com_port, iccid FROM esim_profiles",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(profiles, vec![("COM1".to_string(), "keep-card".to_string())]);
        let phone: String = sqlx::query_scalar(
            "SELECT phone_number FROM sim_cards WHERE id = 'old-card'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(phone, "77123456");
    }
}

/// Number last confirmed in the SIM's own-number phonebook.
pub async fn sim_number_written(iccid: &str) -> Result<Option<String>> {
    Ok(sqlx::query_scalar("SELECT phone_number FROM sim_number_written WHERE iccid = ?")
        .bind(iccid)
        .fetch_optional(get_pool()?)
        .await?)
}

pub async fn set_sim_number_written(iccid: &str, phone_number: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO sim_number_written (iccid, phone_number, written_at) VALUES (?, ?, datetime('now'))
         ON CONFLICT(iccid) DO UPDATE SET phone_number = excluded.phone_number, written_at = excluded.written_at",
    )
    .bind(iccid)
    .bind(phone_number)
    .execute(get_pool()?)
    .await?;
    Ok(())
}

/// A caller whose call was an IVR reading a voice code (it asked for a key or spoke the code).
pub async fn remember_voice_ivr_caller(phone: &str, app: Option<&str>) -> Result<()> {
    sqlx::query(
        "INSERT INTO voice_ivr_callers (phone, app, calls, last_seen) VALUES (?, ?, 1, datetime('now'))
         ON CONFLICT(phone) DO UPDATE SET app = COALESCE(excluded.app, app), calls = calls + 1, last_seen = excluded.last_seen",
    )
    .bind(phone)
    .bind(app)
    .execute(get_pool()?)
    .await?;
    Ok(())
}

/// Whether this caller is a known voice-code IVR (also from calls still on record where a key was pressed).
pub async fn is_voice_ivr_caller(phone: &str) -> Result<bool> {
    let known: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM voice_ivr_callers WHERE phone = ?
         UNION SELECT 1 FROM calls WHERE phone = ? AND json_valid(voice_otp) AND json_extract(voice_otp, '$.dtmf') IS NOT NULL
         LIMIT 1",
    )
    .bind(phone)
    .bind(phone)
    .fetch_optional(get_pool()?)
    .await?;
    Ok(known.is_some())
}

pub async fn set_port_msim_slot(com_port: &str, slot: i64) -> Result<()> {
    if !(1..=4).contains(&slot) {
        return Err(anyhow::anyhow!("Multi-SIM slot must be between 1 and 4"));
    }
    let pool = get_pool()?;
    sqlx::query(
        r#"INSERT INTO port_hardware (com_port, machine_type, active_slot, updated_at)
           VALUES (?, 'msim', ?, datetime('now'))
           ON CONFLICT(com_port) DO UPDATE SET
               machine_type = excluded.machine_type,
               active_slot = excluded.active_slot,
               updated_at = excluded.updated_at"#,
    )
    .bind(com_port)
    .bind(slot)
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct MsimSlot {
    pub slot: i64,
    pub state: String,
    pub iccid: Option<String>,
    pub imsi: Option<String>,
    pub last_checked_at: Option<String>,
    pub identity_verified_at: Option<String>,
    pub last_error: Option<String>,
    pub phone_number: Option<String>,
    pub phone_number_source: Option<String>,
}

pub async fn get_msim_slots(com_port: &str) -> Result<Vec<MsimSlot>> {
    let pool = get_pool()?;
    for slot in 1..=4 {
        sqlx::query("INSERT OR IGNORE INTO msim_slots (com_port, slot) VALUES (?, ?)")
            .bind(com_port).bind(slot).execute(pool).await?;
    }
    Ok(sqlx::query_as::<_, MsimSlot>(
        "SELECT s.slot, s.state, s.iccid, s.imsi, s.last_checked_at,
         s.identity_verified_at, s.last_error, c.phone_number,
         COALESCE(c.phone_number_source, CASE WHEN c.phone_number IS NOT NULL THEN 'legacy' END) AS phone_number_source
         FROM msim_slots s LEFT JOIN sim_cards c ON c.id = s.iccid
         WHERE s.com_port = ? ORDER BY s.slot",
    ).bind(com_port).fetch_all(pool).await?)
}

pub async fn save_msim_slot(
    com_port: &str, slot: i64, state: &str,
    iccid: Option<&str>, imsi: Option<&str>, error: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO msim_slots (com_port, slot, state, iccid, imsi, last_checked_at, identity_verified_at, last_error)
         VALUES (?, ?, ?, ?, ?, datetime('now'), CASE WHEN ? = 'present' THEN datetime('now') END, ?)
         ON CONFLICT(com_port, slot) DO UPDATE SET state = excluded.state,
         iccid = CASE WHEN excluded.state IN ('present', 'empty') THEN excluded.iccid ELSE msim_slots.iccid END,
         imsi = CASE WHEN excluded.state IN ('present', 'empty') THEN excluded.imsi ELSE msim_slots.imsi END,
         last_checked_at = excluded.last_checked_at,
         identity_verified_at = CASE WHEN excluded.state = 'present' THEN excluded.identity_verified_at
             WHEN excluded.state = 'empty' THEN NULL ELSE msim_slots.identity_verified_at END,
         last_error = excluded.last_error",
    ).bind(com_port).bind(slot).bind(state).bind(iccid).bind(imsi).bind(state).bind(error)
        .execute(get_pool()?).await?;
    Ok(())
}

pub async fn save_msim_phone(com_port: &str, slot: i64, iccid: &str, phone: Option<&str>) -> Result<bool> {
    let _phone_guard = SimCard::lock_phone_number(iccid).await;
    let result = sqlx::query(
        "UPDATE sim_cards SET phone_number = ?, phone_number_source = 'manual', updated_at = CURRENT_TIMESTAMP
         WHERE id = ? AND EXISTS (SELECT 1 FROM msim_slots WHERE com_port = ? AND slot = ? AND iccid = ?)",
    ).bind(phone).bind(iccid).bind(com_port).bind(slot).bind(iccid).execute(get_pool()?).await?;
    Ok(result.rows_affected() == 1)
}

pub async fn set_port_eid(com_port: &str, eid: &str) -> Result<()> {
    let pool = get_pool()?;
    sqlx::query(
        r#"INSERT INTO port_hardware (com_port, machine_type, eid, updated_at)
           VALUES (?, 'esim', ?, datetime('now'))
           ON CONFLICT(com_port) DO UPDATE SET eid = excluded.eid, updated_at = excluded.updated_at"#,
    )
    .bind(com_port)
    .bind(eid)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn get_port_hardware(com_port: &str) -> Result<Option<PortHardware>> {
    let pool = get_pool()?;
    let row = sqlx::query_as::<_, PortHardware>(&format!(
        "SELECT {} FROM port_hardware WHERE com_port = ?",
        PORT_HARDWARE_COLUMNS
    ))
    .bind(com_port)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_port_hardware_map() -> Result<HashMap<String, PortHardware>> {
    let pool = get_pool()?;
    let rows = sqlx::query_as::<_, PortHardware>(&format!(
        "SELECT {} FROM port_hardware",
        PORT_HARDWARE_COLUMNS
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| (r.com_port.clone(), r)).collect())
}

#[derive(Debug, Clone, FromRow, Serialize, Default)]
pub struct EsimProfileRow {
    pub com_port: String,
    pub eid: Option<String>,
    pub iccid: String,
    pub isdp_aid: Option<String>,
    pub profile_state: Option<String>,
    pub nickname: Option<String>,
    pub service_provider_name: Option<String>,
    pub profile_name: Option<String>,
    pub profile_class: Option<String>,
    pub updated_at: String,
}

const ESIM_PROFILE_COLUMNS: &str = "com_port, eid, iccid, isdp_aid, profile_state, nickname, service_provider_name, profile_name, profile_class, updated_at";

/// Replace the cached profile inventory of one port with a fresh `lpac profile list` result.
pub async fn replace_esim_profiles(com_port: &str, profiles: &[EsimProfileRow]) -> Result<()> {
    let pool = get_pool()?;
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM esim_profiles WHERE com_port = ?")
        .bind(com_port)
        .execute(&mut *tx)
        .await?;
    for p in profiles {
        sqlx::query(
            r#"INSERT INTO esim_profiles (com_port, eid, iccid, isdp_aid, profile_state, nickname,
                   service_provider_name, profile_name, profile_class, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, datetime('now'))"#,
        )
        .bind(com_port)
        .bind(&p.eid)
        .bind(&p.iccid)
        .bind(&p.isdp_aid)
        .bind(&p.profile_state)
        .bind(&p.nickname)
        .bind(&p.service_provider_name)
        .bind(&p.profile_name)
        .bind(&p.profile_class)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        r#"INSERT INTO port_hardware (com_port, machine_type, profiles_refreshed_at, updated_at)
           VALUES (?, 'esim', datetime('now'), datetime('now'))
           ON CONFLICT(com_port) DO UPDATE SET
               profiles_refreshed_at = excluded.profiles_refreshed_at,
               updated_at = excluded.updated_at"#,
    )
    .bind(com_port)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn get_esim_profiles(com_port: &str) -> Result<Vec<EsimProfileRow>> {
    let pool = get_pool()?;
    let rows = sqlx::query_as::<_, EsimProfileRow>(&format!(
        "SELECT {} FROM esim_profiles WHERE com_port = ? ORDER BY id",
        ESIM_PROFILE_COLUMNS
    ))
    .bind(com_port)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn get_all_esim_profiles() -> Result<Vec<EsimProfileRow>> {
    let pool = get_pool()?;
    let rows = sqlx::query_as::<_, EsimProfileRow>(&format!(
        "SELECT {} FROM esim_profiles ORDER BY com_port, id",
        ESIM_PROFILE_COLUMNS
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn db_init() -> Result<()> {
    let dir = data_dir();
    std::fs::create_dir_all(&dir)?;

    let path = database_file_path();
    if let Some(key) = database_key() {
        if is_plain_database(&path) {
            let started = std::time::Instant::now();
            encrypt_plain_database(&path, key).await?;
            log::info!("Database encrypted in {} ms", started.elapsed().as_millis());
        }
    }

    let pool = SqlitePoolOptions::new()
        .max_connections(10)
        .connect_with(connect_options(&path, database_key()).create_if_missing(true))
        .await?;

    sqlx::query("PRAGMA journal_mode=WAL")
        .execute(&pool)
        .await?;

    migrate!("./migrations").run(&pool).await?;
    Call::interrupt_voice_otp_in_pool(&pool).await?;
    SimCard::clear_placeholder_numbers_in_pool(&pool).await?;

    POOL.set(pool)
        .map_err(|_| anyhow::anyhow!("Failed to initialize database connection pool"))?;

    tokio::spawn(async {
        match Contact::delete_contacts_without_messages().await {
            Ok(count) => {
                log::info!("{} contacts without messages have been cleaned up", count);
            }
            Err(e) => {
                log::error!("Failed to clean up contacts without messages: {}", e);
            }
        }
    });

    Ok(())
}

/// Retrieves the database connection pool
pub fn get_pool() -> Result<&'static SqlitePool> {
    POOL.get()
        .ok_or(anyhow::anyhow!("Database not initialized"))
}

pub fn database_file_path() -> std::path::PathBuf {
    data_dir().join("data.db")
}

/// SQLCipher key compiled in from SMS_GATEWAY_DB_KEY (kept out of the public repository);
/// a build without it keeps a plain database.
pub(crate) fn database_key() -> Option<&'static str> {
    option_env!("SMS_GATEWAY_DB_KEY").map(str::trim).filter(|key| !key.is_empty())
}

fn connect_options(path: &std::path::Path, key: Option<&str>) -> sqlx::sqlite::SqliteConnectOptions {
    use sqlx::ConnectOptions;
    // Every page read past the default 2 MB cache is decrypted again (UK copy: 488 ms vs 25 ms per query set).
    // UK 12-29: a pool rotation swaps ~100 SIMs at once; with a WAL sync per commit the queued writes
    // waited past the 5 s busy timeout ("database is locked" lost SMS marks, calls and voice codes).
    let options = sqlx::sqlite::SqliteConnectOptions::new().filename(path).pragma("cache_size", "-32768")
        .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
        .busy_timeout(std::time::Duration::from_secs(30));
    match key {
        Some(key) => {
            // SQLCipher PBKDF2 key derivation on ARM/busy hosts can exceed SQLx's 1s slow-statement
            // threshold, which would otherwise log the raw `PRAGMA key = '...'` statement at WARN.
            options
                .pragma("key", format!("'{}'", key.replace('\'', "''")))
                .disable_statement_logging()
        }
        None => options,
    }
}

/// An unencrypted SQLite file starts with this header; an SQLCipher file starts with random salt.
fn is_plain_database(path: &std::path::Path) -> bool {
    use std::io::Read;
    let mut header = [0u8; 16];
    std::fs::File::open(path).and_then(|mut file| file.read_exact(&mut header)).is_ok() && &header == b"SQLite format 3\0"
}

/// Rewrites a plain database as an encrypted one in place; the plain file and its WAL are removed.
async fn encrypt_plain_database(path: &std::path::Path, key: &str) -> Result<()> {
    let encrypted = path.with_extension("db.encrypting");
    if encrypted.exists() {
        std::fs::remove_file(&encrypted)?;
    }
    let encrypted_str = encrypted.to_str().ok_or_else(|| anyhow::anyhow!("database path is not valid Unicode"))?;
    // ATTACH creates the encrypted file only on a connection allowed to create files.
    let plain = SqlitePoolOptions::new().max_connections(1).connect_with(connect_options(path, None).create_if_missing(true)).await?;
    {
        let mut conn = plain.acquire().await?;
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").execute(&mut *conn).await?;
        sqlx::query("ATTACH DATABASE ?1 AS encrypted KEY ?2").bind(encrypted_str).bind(key).execute(&mut *conn).await?;
        sqlx::query("SELECT sqlcipher_export('encrypted')").execute(&mut *conn).await?;
        sqlx::query("DETACH DATABASE encrypted").execute(&mut *conn).await?;
    }
    plain.close().await;

    let check = SqlitePoolOptions::new().max_connections(1).connect_with(connect_options(&encrypted, Some(key))).await?;
    let tables: i64 = sqlx::query_scalar("SELECT count(*) FROM sqlite_master").fetch_one(&check).await?;
    check.close().await;
    if tables == 0 {
        anyhow::bail!("encrypted copy of the database is empty");
    }
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let _ = std::fs::remove_file(std::path::PathBuf::from(sidecar));
    }
    std::fs::rename(&encrypted, path)?;
    Ok(())
}

pub async fn close_pool() {
    if let Some(pool) = POOL.get() {
        pool.close().await;
    }
}
