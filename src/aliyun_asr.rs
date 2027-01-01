use anyhow::{bail, Context, Result};
use base64::Engine;
use hmac::{Hmac, Mac};
use std::time::Duration;
use tokio::sync::Mutex;

const SETTING_KEY: &str = "aliyun_asr_settings";
/// Shenzhen first; Shanghai and Beijing stand in while it is slow or failing.
const REGIONS: [&str; 3] = ["cn-shenzhen", "cn-shanghai", "cn-beijing"];
/// A recognition slower than this (or failed) pauses its region for `SLOW_REGION_PAUSE`.
const SLOW_RECOGNITION: Duration = Duration::from_secs(4);
const SLOW_REGION_PAUSE: Duration = Duration::from_secs(600);
static REGION_PAUSED_UNTIL: std::sync::Mutex<[Option<std::time::Instant>; 3]> = std::sync::Mutex::new([None; 3]);

/// Regions to use now: the unpaused ones in preference order, then the paused ones.
fn region_order() -> [&'static str; 3] {
    let now = std::time::Instant::now();
    let paused = REGION_PAUSED_UNTIL.lock().map(|until| until.map(|at| at.is_some_and(|at| at > now))).unwrap_or([false; 3]);
    let mut order = REGIONS;
    order.sort_by_key(|region| REGIONS.iter().position(|r| r == region).map(|index| paused[index]).unwrap_or(true));
    order
}

fn pause_region(region: &str, reason: &str) {
    let Some(index) = REGIONS.iter().position(|r| *r == region) else { return };
    let Ok(mut until) = REGION_PAUSED_UNTIL.lock() else { return };
    let now = std::time::Instant::now();
    if until[index].is_some_and(|at| at > now) {
        return;
    }
    until[index] = Some(now + SLOW_REGION_PAUSE);
    drop(until);
    log::warn!("Aliyun {} {}; using {} for the next {} min", region, reason, region_order()[0], SLOW_REGION_PAUSE.as_secs() / 60);
}

/// CreateToken endpoint, API version and RegionId: one token serves every mainland region.
fn token_service() -> (&'static str, &'static str, &'static str) {
    ("https://nls-meta.cn-shanghai.aliyuncs.com/", "2019-02-28", "cn-shanghai")
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct AliyunAsrSettings {
    pub app_key: String,
    pub token: String,
    pub access_key_id: String,
    pub access_key_secret: String,
    pub region: String,
    pub sample_rate: u32,
    /// Hotword list created on the account by `ensure_vocabulary`.
    pub vocabulary_id: String,
    /// English digit hotwords, used only to hear the English WeChat IVR again.
    pub english_vocabulary_id: String,
    /// AppKey of a project with the English model, for the English WeChat IVR (same account).
    pub wechat_app_key: String,
}

/// Secret-free view returned to the browser.
#[derive(Debug, serde::Serialize)]
pub(crate) struct AliyunAsrPublic {
    pub app_key: String,
    pub region: String,
    pub sample_rate: u32,
    pub access_key_id: String,
    pub has_token: bool,
    pub has_access_key_secret: bool,
    pub has_wechat_app_key: bool,
    pub ready: bool,
}

/// Update: a missing field keeps its saved value, an empty string clears it.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct AliyunAsrUpdate {
    pub app_key: Option<String>,
    pub region: Option<String>,
    pub sample_rate: Option<u32>,
    pub access_key_id: Option<String>,
    pub token: Option<String>,
    pub access_key_secret: Option<String>,
    pub wechat_app_key: Option<String>,
}

static TOKEN_CACHE: Mutex<Option<(String, i64)>> = Mutex::const_new(None);

impl AliyunAsrSettings {
    pub async fn load() -> Result<Self> {
        let mut settings: Self = match crate::db::AppSetting::get(SETTING_KEY).await? {
            Some(value) => serde_json::from_str(&value).context("Invalid saved Aliyun ASR settings")?,
            None => Self::default(),
        };
        if !REGIONS.contains(&settings.region.as_str()) { settings.region = REGIONS[0].into(); }
        if settings.sample_rate == 0 { settings.sample_rate = 16000; }
        Ok(settings)
    }

    pub fn ready(&self) -> bool {
        !self.app_key.is_empty()
            && (!self.token.is_empty() || (!self.access_key_id.is_empty() && !self.access_key_secret.is_empty()))
    }

    pub fn public(&self) -> AliyunAsrPublic {
        // The panel shows only whether recognition is configured, never the credentials.
        AliyunAsrPublic {
            app_key: String::new(),
            region: region_order()[0].to_string(),
            sample_rate: self.sample_rate,
            access_key_id: String::new(),
            has_token: !self.token.is_empty(),
            has_access_key_secret: !self.access_key_secret.is_empty(),
            has_wechat_app_key: !self.wechat_app_key.is_empty(),
            ready: self.ready(),
        }
    }

    pub async fn apply(update: AliyunAsrUpdate) -> Result<Self> {
        let mut settings = Self::load().await?;
        let field = |value: &str| -> Result<String> {
            let value = value.trim();
            if value.len() > 128 || !value.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                bail!("Aliyun credentials may only contain letters, digits, '-' and '_'");
            }
            Ok(value.to_string())
        };
        if let Some(region) = update.region {
            if !REGIONS.contains(&region.as_str()) {
                bail!("Region must be cn-shenzhen, cn-shanghai or cn-beijing");
            }
            settings.region = region;
        }
        if let Some(sample_rate) = update.sample_rate {
            if !matches!(sample_rate, 8000 | 16000) {
                bail!("Sample rate must be 8000 or 16000");
            }
            settings.sample_rate = sample_rate;
        }
        if let Some(app_key) = update.app_key { settings.app_key = field(&app_key)?; }
        if let Some(id) = update.access_key_id {
            let id = field(&id)?;
            if id != settings.access_key_id {
                // Hotword lists belong to the account.
                settings.vocabulary_id.clear();
                settings.english_vocabulary_id.clear();
            }
            settings.access_key_id = id;
        }
        if let Some(token) = update.token { settings.token = field(&token)?; }
        if let Some(secret) = update.access_key_secret { settings.access_key_secret = field(&secret)?; }
        if let Some(app_key) = update.wechat_app_key { settings.wechat_app_key = field(&app_key)?; }
        crate::db::AppSetting::set(SETTING_KEY, Some(&serde_json::to_string(&settings)?)).await?;
        *TOKEN_CACHE.lock().await = None;
        tokio::spawn(ensure_vocabulary(Vocabulary::General));
        Ok(settings)
    }
}

fn client() -> Result<reqwest::Client> {
    // Shared so the TLS connection to the gateway stays warm between calls.
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    // Drop idle pooled connections before the gateway closes them, so a reused socket is never stale.
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(20))
        .pool_idle_timeout(Duration::from_secs(20))
        .build()?;
    Ok(CLIENT.get_or_init(|| client).clone())
}

fn pop_signature(secret: &str, canonical_query: &str) -> String {
    pop_signature_for("GET", secret, canonical_query)
}

fn pop_signature_for(method: &str, secret: &str, canonical_query: &str) -> String {
    let string_to_sign = format!("{}&%2F&{}", method, urlencoding::encode(canonical_query));
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(format!("{}&", secret).as_bytes()).expect("HMAC accepts any key length");
    mac.update(string_to_sign.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes())
}

fn canonical_query(params: &std::collections::BTreeMap<&str, String>) -> String {
    params.iter().map(|(k, v)| format!("{}={}", urlencoding::encode(k), urlencoding::encode(v))).collect::<Vec<_>>().join("&")
}

/// A token is refreshed this long before it expires, in the background, so no call waits for
/// CreateToken (local test 12-20: 3.9-8.8 s, one reset; the panel test timed out at 5 s).
const TOKEN_REFRESH_MARGIN: i64 = 3600;
static TOKEN_REFRESHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

async fn access_token(settings: &AliyunAsrSettings) -> Result<String> {
    if settings.access_key_id.is_empty() || settings.access_key_secret.is_empty() {
        return Ok(settings.token.clone());
    }
    let now = chrono::Utc::now().timestamp();
    if let Some((token, expires)) = TOKEN_CACHE.lock().await.clone() {
        if expires - TOKEN_REFRESH_MARGIN > now {
            return Ok(token);
        }
        if expires - 60 > now {
            if !TOKEN_REFRESHING.swap(true, std::sync::atomic::Ordering::SeqCst) {
                let settings = settings.clone();
                tokio::spawn(async move {
                    let _ = refresh_token(&settings).await;
                    TOKEN_REFRESHING.store(false, std::sync::atomic::Ordering::SeqCst);
                });
            }
            return Ok(token);
        }
    }
    refresh_token(settings).await
}

/// Keeps a fresh token ready from startup on.
pub(crate) async fn keep_token_fresh() {
    loop {
        if let Ok(settings) = AliyunAsrSettings::load().await {
            if settings.ready() {
                if let Err(error) = access_token(&settings).await {
                    log::warn!("Aliyun access token not available: {:#}", error);
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(600)).await;
    }
}

async fn refresh_token(settings: &AliyunAsrSettings) -> Result<String> {
    let mut last_error = None;
    for attempt in 1..=3 {
        match create_token(settings).await {
            Ok((token, expires)) => {
                *TOKEN_CACHE.lock().await = Some((token.clone(), expires));
                return Ok(token);
            }
            Err(error) => {
                log::warn!("Aliyun CreateToken attempt {} failed: {:#}", attempt, error);
                last_error = Some(error);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("Aliyun CreateToken failed")))
}

async fn create_token(settings: &AliyunAsrSettings) -> Result<(String, i64)> {
    static TOKEN_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    let client = match TOKEN_CLIENT.get() {
        Some(client) => client.clone(),
        None => {
            let client = reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(20))
                .build()?;
            TOKEN_CLIENT.get_or_init(|| client).clone()
        }
    };
    let (endpoint, version, region_id) = token_service();
    let params: std::collections::BTreeMap<&str, String> = [
        ("AccessKeyId", settings.access_key_id.clone()),
        ("Action", "CreateToken".into()),
        ("Format", "JSON".into()),
        ("RegionId", region_id.into()),
        ("SignatureMethod", "HMAC-SHA1".into()),
        ("SignatureNonce", uuid::Uuid::new_v4().to_string()),
        ("SignatureVersion", "1.0".into()),
        ("Timestamp", chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()),
        ("Version", version.into()),
    ].into_iter().collect();
    let query = canonical_query(&params);
    let url = format!("{}?{}&Signature={}",
        endpoint, query, urlencoding::encode(&pop_signature(&settings.access_key_secret, &query)));
    let response = client.get(url).send().await.map_err(reqwest::Error::without_url)
        .context("Failed to request Aliyun access token")?;
    let status = response.status();
    let body: serde_json::Value = response.json().await.map_err(reqwest::Error::without_url)
        .context("Invalid Aliyun token response")?;
    let token = body.pointer("/Token/Id").and_then(|v| v.as_str());
    let expires = body.pointer("/Token/ExpireTime").and_then(|v| v.as_i64());
    let (Some(token), Some(expires)) = (token, expires) else {
        bail!("Aliyun CreateToken failed (HTTP {}): {}", status,
            body.get("Code").and_then(|v| v.as_str()).unwrap_or("unknown error"));
    };
    Ok((token.to_string(), expires))
}

/// Prompt recognitions decide the key to press before the IVR hangs up (~15 s after answer);
/// recognitions of finished calls can wait for them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Priority {
    Urgent,
    Background,
}

static URGENT_RUNNING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Keeps a voice OTP code recognition inside its 60 s call deadline.
const BACKGROUND_MAX_WAIT: Duration = Duration::from_secs(20);

struct UrgentGuard;

impl UrgentGuard {
    fn enter() -> Self {
        URGENT_RUNNING.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        UrgentGuard
    }
}

impl Drop for UrgentGuard {
    fn drop(&mut self) {
        URGENT_RUNNING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

async fn wait_for_urgent(max_wait: Duration) {
    let deadline = tokio::time::Instant::now() + max_wait;
    while URGENT_RUNNING.load(std::sync::atomic::Ordering::SeqCst) > 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Recognise a short (<60 s) recording with the Aliyun 一句话识别 RESTful API.
pub(crate) async fn transcribe(amr_bytes: &[u8], ffmpeg_exe: &str, priority: Priority) -> Result<String> {
    transcribe_as(amr_bytes, ffmpeg_exe, priority, false, Vocabulary::General).await
}

/// The same recognition from lossless WAV instead of Opus, for a second opinion on a recording.
pub(crate) async fn transcribe_wav(amr_bytes: &[u8], ffmpeg_exe: &str, priority: Priority) -> Result<String> {
    transcribe_as(amr_bytes, ffmpeg_exe, priority, true, Vocabulary::General).await
}

/// A WAV recognition with English digit words boosted, for a code read in English.
pub(crate) async fn transcribe_english_digits(amr_bytes: &[u8], ffmpeg_exe: &str, priority: Priority) -> Result<String> {
    transcribe_as(amr_bytes, ffmpeg_exe, priority, true, Vocabulary::EnglishDigits).await
}

/// The English WeChat IVR recognised by the English-model project (`wechat_app_key`); `None`
/// when none is set. Local test 01-01: the Chinese model heard "eight one two zero six six" as
/// "h, one is exist"; the English model read all four samples right. The project's own hotword
/// list (console) applies, so none is sent.
pub(crate) async fn transcribe_english(amr_bytes: &[u8], ffmpeg_exe: &str, priority: Priority, wav: bool) -> Result<Option<String>> {
    let mut settings = AliyunAsrSettings::load().await?;
    if settings.wechat_app_key.is_empty() {
        static WARNED: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
        if let Ok(mut warned) = WARNED.lock() {
            if warned.is_none_or(|at| at.elapsed() > Duration::from_secs(600)) {
                *warned = Some(std::time::Instant::now());
                log::warn!("English speech heard but no English-model AppKey (wechat_app_key) is set: English WeChat codes cannot be read");
            }
        }
        return Ok(None);
    }
    settings.app_key = settings.wechat_app_key.clone();
    recognise_with(settings, amr_bytes, ffmpeg_exe, priority, wav, None).await.map(Some)
}

async fn transcribe_as(amr_bytes: &[u8], ffmpeg_exe: &str, priority: Priority, wav: bool, kind: Vocabulary) -> Result<String> {
    let settings = AliyunAsrSettings::load().await?;
    recognise_with(settings, amr_bytes, ffmpeg_exe, priority, wav, Some(kind)).await
}

async fn recognise_with(settings: AliyunAsrSettings, amr_bytes: &[u8], ffmpeg_exe: &str, priority: Priority, wav: bool, kind: Option<Vocabulary>) -> Result<String> {
    let _urgent = match priority {
        Priority::Urgent => Some(UrgentGuard::enter()),
        Priority::Background => {
            wait_for_urgent(BACKGROUND_MAX_WAIT).await;
            None
        }
    };
    if !settings.ready() {
        bail!("Aliyun ASR is not configured (AppKey and token or AccessKey required)");
    }
    let started = std::time::Instant::now();
    let opus = if wav { Err(anyhow::anyhow!("WAV requested")) } else {
        crate::transcribe::convert_to_opus(amr_bytes, ffmpeg_exe, settings.sample_rate).await
    };
    let (audio, format) = match opus {
        Ok(audio) => (audio, "opus"),
        Err(error) => {
            if !wav {
                log::warn!("Opus conversion failed, sending WAV instead: {:#}", error);
            }
            (crate::transcribe::convert_to_wav(amr_bytes, ffmpeg_exe, settings.sample_rate).await?, "wav")
        }
    };
    let converted_ms = started.elapsed().as_millis();
    let size = audio.len();
    let vocabulary = kind.map(|kind| kind.id(&settings).to_string()).filter(|id| !id.is_empty());
    if let (None, Some(kind)) = (&vocabulary, kind) {
        tokio::spawn(ensure_vocabulary(kind));
    }
    let text = match recognize_hedged(&settings, &audio, format, vocabulary.as_deref(), priority).await {
        Err(error) if vocabulary.is_some() => {
            log::warn!("Aliyun recognition with hotword list failed, retrying without it: {:#}", error);
            if let Some(kind) = kind { forget_vocabulary(kind).await; }
            recognize_hedged(&settings, &audio, format, None, priority).await?
        }
        result => result?,
    };
    log::info!("Aliyun ASR timing: ffmpeg {} ms, upload+recognition {} ms ({} {} bytes)",
        converted_ms, started.elapsed().as_millis() - converted_ms, format, size);
    Ok(text)
}

/// Hotword lists on the Aliyun account.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Vocabulary {
    /// Phone-quality audio rarely yields the brand name without a boost.
    General,
    /// UK 01-01 English WeChat IVR: "seven, three" came back as "seventy three", "six" as "sick".
    /// Kept apart so the Chinese WhatsApp readings are not pushed towards English words.
    EnglishDigits,
}

impl Vocabulary {
    fn name(self) -> &'static str {
        match self {
            Vocabulary::General => "sms-gateway-voice-otp",
            Vocabulary::EnglishDigits => "sms-gateway-voice-otp-en-digits",
        }
    }

    fn words(self) -> &'static str {
        match self {
            Vocabulary::General => r#"{"WhatsApp":5,"验证码":3}"#,
            Vocabulary::EnglishDigits => r#"{"zero":3,"one":3,"two":3,"three":3,"four":3,"five":3,"six":3,"seven":3,"eight":3,"nine":3,"WeChat":3}"#,
        }
    }

    fn id(self, settings: &AliyunAsrSettings) -> &str {
        match self {
            Vocabulary::General => &settings.vocabulary_id,
            Vocabulary::EnglishDigits => &settings.english_vocabulary_id,
        }
    }

    fn set_id(self, settings: &mut AliyunAsrSettings, id: String) {
        match self {
            Vocabulary::General => settings.vocabulary_id = id,
            Vocabulary::EnglishDigits => settings.english_vocabulary_id = id,
        }
    }
}

/// Finds or creates the hotword list once per account; needs an AccessKey, not just a token.
async fn ensure_vocabulary(kind: Vocabulary) {
    static LAST_FAILURE: std::sync::Mutex<[Option<std::time::Instant>; 2]> = std::sync::Mutex::new([None; 2]);
    static RUNNING: [std::sync::atomic::AtomicBool; 2] = [std::sync::atomic::AtomicBool::new(false), std::sync::atomic::AtomicBool::new(false)];
    let slot = kind as usize;
    if RUNNING[slot].swap(true, std::sync::atomic::Ordering::SeqCst) { return; }
    struct Done(usize);
    impl Drop for Done {
        fn drop(&mut self) { RUNNING[self.0].store(false, std::sync::atomic::Ordering::SeqCst); }
    }
    let _done = Done(slot);
    if LAST_FAILURE.lock().ok().and_then(|failures| failures[slot]).is_some_and(|at| at.elapsed() < Duration::from_secs(600)) { return; }
    let Ok(mut settings) = AliyunAsrSettings::load().await else { return };
    if !kind.id(&settings).is_empty() || settings.access_key_id.is_empty() || settings.access_key_secret.is_empty() {
        return;
    }
    match find_or_create_vocabulary(&settings, kind).await {
        Ok(id) => {
            log::info!("Aliyun hotword list {} ready: {}", kind.name(), id);
            // Saved on a fresh copy: the other list may have been stored meanwhile.
            let Ok(mut latest) = AliyunAsrSettings::load().await else { return };
            kind.set_id(&mut latest, id);
            settings = latest;
            if let Ok(value) = serde_json::to_string(&settings) {
                if let Err(error) = crate::db::AppSetting::set(SETTING_KEY, Some(&value)).await {
                    log::warn!("Cannot save the Aliyun hotword list id: {:#}", error);
                }
            }
        }
        Err(error) => {
            log::warn!("Cannot prepare the Aliyun hotword list {}: {:#}", kind.name(), error);
            if let Ok(mut failures) = LAST_FAILURE.lock() { failures[slot] = Some(std::time::Instant::now()); }
        }
    }
}

async fn forget_vocabulary(kind: Vocabulary) {
    if let Ok(mut settings) = AliyunAsrSettings::load().await {
        kind.set_id(&mut settings, String::new());
        if let Ok(value) = serde_json::to_string(&settings) {
            let _ = crate::db::AppSetting::set(SETTING_KEY, Some(&value)).await;
        }
    }
}

async fn find_or_create_vocabulary(settings: &AliyunAsrSettings, kind: Vocabulary) -> Result<String> {
    let list = vocabulary_call(settings, "ListAsrVocab", &[("PageSize", "100".into())]).await?;
    let existing = list.pointer("/Page/Content").and_then(|v| v.as_array()).and_then(|items| {
        items.iter().find(|item| item.get("Name").and_then(|v| v.as_str()) == Some(kind.name()))
            .and_then(|item| item.get("Id").and_then(|v| v.as_str()))
    });
    if let Some(id) = existing {
        return Ok(id.to_string());
    }
    let created = vocabulary_call(settings, "CreateAsrVocab", &[
        ("Name", kind.name().into()),
        ("Description", "sms-gateway voice OTP".into()),
        ("WordWeights", kind.words().into()),
    ]).await?;
    created.get("VocabId").and_then(|v| v.as_str()).map(str::to_string)
        .context("CreateAsrVocab returned no VocabId")
}

async fn vocabulary_call(settings: &AliyunAsrSettings, action: &str, extra: &[(&str, String)]) -> Result<serde_json::Value> {
    let mut params: std::collections::BTreeMap<&str, String> = [
        ("AccessKeyId", settings.access_key_id.clone()),
        ("Action", action.into()),
        ("Format", "JSON".into()),
        ("RegionId", "cn-shanghai".into()),
        ("SignatureMethod", "HMAC-SHA1".into()),
        ("SignatureNonce", uuid::Uuid::new_v4().to_string()),
        ("SignatureVersion", "1.0".into()),
        ("Timestamp", chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()),
        ("Version", "2018-11-20".into()),
    ].into_iter().collect();
    params.extend(extra.iter().map(|(key, value)| (*key, value.clone())));
    let query = canonical_query(&params);
    let body = format!("{}&Signature={}", query,
        urlencoding::encode(&pop_signature_for("POST", &settings.access_key_secret, &query)));
    let response = client()?.post("https://nls-slp.cn-shanghai.aliyuncs.com/")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .send().await.map_err(reqwest::Error::without_url)
        .with_context(|| format!("Failed to call Aliyun {}", action))?;
    let status = response.status();
    let value: serde_json::Value = response.json().await.map_err(reqwest::Error::without_url)
        .with_context(|| format!("Invalid Aliyun {} response", action))?;
    if !status.is_success() {
        bail!("Aliyun {} failed (HTTP {}): {}", action, status,
            value.get("Code").and_then(|v| v.as_str()).unwrap_or("unknown error"));
    }
    Ok(value)
}

/// UK evenings: most recognitions take 1-2 s, a few 5-10 s on the same audio (12-15 COM73: the
/// key came after the IVR hung up). An urgent request still running after this gets a twin and
/// the first answer wins.
const URGENT_HEDGE_AFTER: Duration = Duration::from_secs(3);

async fn recognize_hedged(settings: &AliyunAsrSettings, audio: &[u8], format: &str, vocabulary: Option<&str>, priority: Priority) -> Result<String> {
    let [primary, backup, _] = region_order();
    let started = std::time::Instant::now();
    let first = recognize_format(settings, primary, audio.to_vec(), format, vocabulary);
    if priority != Priority::Urgent {
        let result = first.await;
        if result.is_err() {
            pause_region(primary, "failed");
        } else if started.elapsed() > SLOW_RECOGNITION {
            pause_region(primary, &format!("took {} ms", started.elapsed().as_millis()));
        }
        return result;
    }
    tokio::pin!(first);
    tokio::select! {
        result = &mut first => {
            if result.is_ok() {
                return result;
            }
            pause_region(primary, "failed");
            return recognize_format(settings, backup, audio.to_vec(), format, vocabulary).await;
        }
        _ = tokio::time::sleep(URGENT_HEDGE_AFTER) => {}
    }
    pause_region(primary, &format!("still running after {} ms", URGENT_HEDGE_AFTER.as_millis()));
    log::info!("Aliyun recognition in {} still running after {} ms; sending a second request to {}", primary, URGENT_HEDGE_AFTER.as_millis(), backup);
    let second = recognize_format(settings, backup, audio.to_vec(), format, vocabulary);
    tokio::pin!(second);
    let (result, first_won) = tokio::select! {
        result = &mut first => (result, true),
        result = &mut second => (result, false),
    };
    match result {
        Ok(text) => Ok(text),
        Err(error) => {
            log::warn!("Aliyun {} request failed ({:#}); waiting for the other", if first_won { "first" } else { "second" }, error);
            if first_won { second.await } else { first.await }
        }
    }
}

pub(crate) async fn recognize(settings: &AliyunAsrSettings, wav: Vec<u8>) -> Result<String> {
    recognize_format(settings, region_order()[0], wav, "wav", None).await
}

async fn recognize_format(settings: &AliyunAsrSettings, region: &str, audio: Vec<u8>, format: &str, vocabulary: Option<&str>) -> Result<String> {
    let token = access_token(settings).await?;
    let mut url = format!(
        "https://nls-gateway-{}.aliyuncs.com/stream/v1/asr?appkey={}&format={}&sample_rate={}&enable_punctuation_prediction=true&enable_inverse_text_normalization=true",
        region, urlencoding::encode(&settings.app_key), format, settings.sample_rate);
    if let Some(id) = vocabulary {
        url.push_str(&format!("&vocabulary_id={}", urlencoding::encode(id)));
    }
    let mut attempt = 0;
    let response = loop {
        attempt += 1;
        let sent = client()?.post(&url)
            .header("X-NLS-Token", &token)
            .header("Content-Type", "application/octet-stream")
            .body(audio.clone())
            .send().await.map_err(reqwest::Error::without_url);
        match sent {
            Ok(response) => break response,
            Err(error) if attempt < 2 && !error.is_timeout() => {
                log::warn!("Aliyun request failed ({}), retrying once", error);
            }
            Err(error) => return Err(anyhow::Error::new(error).context("Failed to reach Aliyun speech recognition")),
        }
    };
    let body: serde_json::Value = response.json().await.map_err(reqwest::Error::without_url)
        .context("Invalid Aliyun recognition response")?;
    let status = body.get("status").and_then(|v| v.as_i64()).unwrap_or_default();
    let task_id = body.get("task_id").and_then(|v| v.as_str()).unwrap_or("-");
    if status == 40000001 {
        *TOKEN_CACHE.lock().await = None;
        bail!("Aliyun token is invalid or expired (task_id {}): enter a new token or an AccessKey ID/Secret for automatic renewal", task_id);
    }
    if status != 20000000 {
        let message = body.get("message").and_then(|v| v.as_str()).unwrap_or("").replace(token.as_str(), "***");
        bail!("Aliyun ASR error {} (task_id {}): {}", status, task_id, message);
    }
    log::debug!("Aliyun ASR ok: region={} task_id={} attempts={}", region, task_id, attempt);
    Ok(body.get("result").and_then(|v| v.as_str()).unwrap_or("").trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn background_recognition_waits_for_running_prompt_recognitions() {
        let urgent = UrgentGuard::enter();
        let waiting = tokio::spawn(wait_for_urgent(Duration::from_secs(5)));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!waiting.is_finished());
        drop(urgent);
        tokio::time::timeout(Duration::from_secs(1), waiting).await.unwrap().unwrap();
        let started = std::time::Instant::now();
        let _stuck = UrgentGuard::enter();
        wait_for_urgent(Duration::from_millis(100)).await;
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn pop_signature_matches_aliyun_documented_example() {
        let params: std::collections::BTreeMap<&str, String> = [
            ("AccessKeyId", "my_access_key_id"), ("Action", "CreateToken"), ("Format", "JSON"),
            ("RegionId", "cn-shanghai"), ("SignatureMethod", "HMAC-SHA1"),
            ("SignatureNonce", "b924c8c3-6d03-4c5d-ad36-d984d3116788"), ("SignatureVersion", "1.0"),
            ("Timestamp", "2019-04-18T08:32:31Z"), ("Version", "2019-02-28"),
        ].into_iter().map(|(k, v)| (k, v.to_string())).collect();
        let query = canonical_query(&params);
        assert_eq!(query, "AccessKeyId=my_access_key_id&Action=CreateToken&Format=JSON&RegionId=cn-shanghai&SignatureMethod=HMAC-SHA1&SignatureNonce=b924c8c3-6d03-4c5d-ad36-d984d3116788&SignatureVersion=1.0&Timestamp=2019-04-18T08%3A32%3A31Z&Version=2019-02-28");
        assert_eq!(pop_signature("my_access_key_secret", &query), "hHq4yNsPitlfDJ2L0nQPdugdEzM=");
    }

    #[test]
    fn shenzhen_first_and_a_paused_region_moves_last() {
        assert_eq!(region_order(), ["cn-shenzhen", "cn-shanghai", "cn-beijing"]);
        pause_region("cn-shenzhen", "test");
        assert_eq!(region_order(), ["cn-shanghai", "cn-beijing", "cn-shenzhen"]);
        *REGION_PAUSED_UNTIL.lock().unwrap() = [None; 3];
        assert_eq!(token_service().2, "cn-shanghai");
    }

    #[test]
    fn readiness_requires_app_key_and_a_credential() {
        let mut settings = AliyunAsrSettings { app_key: "abc".into(), ..Default::default() };
        assert!(!settings.ready());
        settings.token = "t".into();
        assert!(settings.ready());
        settings.token.clear();
        settings.access_key_id = "id".into();
        assert!(!settings.ready());
        settings.access_key_secret = "s".into();
        assert!(settings.ready());
        assert!(!settings.public().has_token);
    }
}
