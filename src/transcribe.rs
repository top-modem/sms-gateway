use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::time::Duration;
use tokio::process::Command;
use uuid::Uuid;

fn hidden_command(exe: &str) -> Command {
    #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
    let mut cmd = Command::new(exe);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.as_std_mut().creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Recognition is Aliyun-only; obsolete saved keys (language, provider, otp_length) are ignored.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct VoiceOtpSettings {
    pub enabled: bool,
    pub com_port: String,
    pub prompt_seconds: u64,
    pub code_seconds: u64,
    pub deadline_seconds: u64,
}

/// WhatsApp and WeChat voice codes have 6 digits (UK: every WeChat call whose two readings agreed
/// gave 6; its 4- and 5-digit codes were readings that lost digits). Other apps' lengths come
/// from the items awaited on the number.
pub(crate) const CODE_LENGTH: usize = 6;

impl Default for VoiceOtpSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            com_port: "COM2".into(),
            prompt_seconds: 10,
            code_seconds: 10,
            deadline_seconds: 60,
        }
    }
}

impl VoiceOtpSettings {
    pub(crate) const MAX_PORTS: usize = 128;
    /// UK 12-15 COM124: a 6 s window cut the first reading after 4 digits and capped the repeat
    /// window too; the digit lost between the recordings was guessed (821818, a wrong code).
    pub(crate) const MIN_CODE_SECONDS: u64 = 10;

    /// `com_port` holds a comma-separated list such as `COM2,COM5`.
    pub(crate) fn ports(&self) -> impl Iterator<Item = &str> {
        self.com_port.split(',').map(str::trim).filter(|port| !port.is_empty())
    }

    pub(crate) fn handles(&self, com_port: &str) -> bool {
        self.enabled && self.ports().any(|port| port == com_port)
    }

    pub(crate) fn answer_delay_for(&self, com_port: &str, normal_delay: u64) -> u64 {
        if self.handles(com_port) { 0 } else { normal_delay }
    }

    pub fn validate(&self) -> Result<()> {
        let ports: Vec<&str> = self.ports().collect();
        if ports.is_empty() || ports.len() > Self::MAX_PORTS {
            bail!("Select between 1 and {} COM ports", Self::MAX_PORTS);
        }
        let mut seen = std::collections::HashSet::new();
        for port in &ports {
            let number = port.strip_prefix("COM").and_then(|value| value.parse::<u16>().ok());
            if !number.is_some_and(|number| (1..=128).contains(&number) && *port == format!("COM{}", number)) {
                bail!("Each port must be between COM1 and COM128");
            }
            if !seen.insert(*port) {
                bail!("{} is listed more than once", port);
            }
        }
        if !(3..=30).contains(&self.prompt_seconds) {
            bail!("Each recording window must be between 3 and 30 seconds");
        }
        if !(Self::MIN_CODE_SECONDS..=30).contains(&self.code_seconds) {
            bail!("The code window must be between {} and 30 seconds", Self::MIN_CODE_SECONDS);
        }
        if !(30..=240).contains(&self.deadline_seconds)
            || self.deadline_seconds < self.prompt_seconds + self.code_seconds + 10
        {
            bail!("Call deadline must allow both recordings and transcription (30-240 seconds)");
        }
        Ok(())
    }

    pub async fn load() -> Result<Self> {
        let mut settings: Self = match crate::db::AppSetting::get("voice_otp_local_settings").await? {
            Some(value) => serde_json::from_str(&value).context("Invalid saved voice OTP settings")?,
            None => Self::default(),
        };
        // Settings saved before the minimum existed still run.
        settings.code_seconds = settings.code_seconds.max(Self::MIN_CODE_SECONDS);
        settings.deadline_seconds = settings.deadline_seconds.max(settings.prompt_seconds + settings.code_seconds + 10);
        settings.validate()?;
        Ok(settings)
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct VoiceOtpProgress {
    pub state: String,
    pub provider: String,
    pub prompt_transcript: Option<String>,
    #[serde(default)]
    pub prompt_readings: Vec<char>,
    pub prompt_comparison: Option<String>,
    pub code_transcript: Option<String>,
    pub dtmf: Option<char>,
    pub otp: Option<String>,
    /// App named in the prompt, e.g. "WhatsApp".
    #[serde(default)]
    pub app: Option<String>,
    pub error: Option<String>,
    /// Timed events and call diagnostics, kept for investigating calls afterwards.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trace: Vec<String>,
    /// Code lengths of the items the platform waits for on this number (from their past SMS).
    #[serde(skip)]
    pub code_lengths: Vec<usize>,
}

pub(crate) fn resolve_local_file(configured: Option<&str>, bundled: &[&str]) -> Option<String> {
    if let Some(path) = configured.filter(|path| !path.trim().is_empty()) {
        if std::path::Path::new(path).is_file() {
            return Some(path.to_string());
        }
        if let Some(path) = std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths).map(|directory| directory.join(path)).find(|candidate| candidate.is_file())
        }) {
            return Some(path.to_string_lossy().into_owned());
        }
    }
    let roots = [std::env::current_dir().ok(), std::env::current_exe().ok().and_then(|path| path.parent().map(std::path::Path::to_path_buf))];
    for root in roots.into_iter().flatten() {
        for directory in root.ancestors().take(4) {
            for relative in bundled {
                let path = directory.join(relative);
                if path.is_file() {
                    return Some(path.to_string_lossy().into_owned());
                }
            }
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for relative in bundled {
            if !relative.contains('/') && !relative.contains('\\') {
                if let Some(found) = std::env::split_paths(&paths)
                    .map(|directory| directory.join(relative))
                    .find(|candidate| candidate.is_file())
                {
                    return Some(found.to_string_lossy().into_owned());
                }
            }
        }
    }
    None
}

struct TempAudioFiles(Vec<PathBuf>);

impl Drop for TempAudioFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum VoicePrompt {
    PressDigit(char),
    DirectOtp(String),
}

fn spoken_digit(token: &str) -> Option<char> {
    match token {
        "zero" | "oh" | "零" | "〇" => Some('0'),
        "one" | "一" => Some('1'),
        "two" | "二" | "两" => Some('2'),
        "three" | "三" => Some('3'),
        "four" | "四" => Some('4'),
        "five" | "五" => Some('5'),
        "six" | "六" => Some('6'),
        "seven" | "七" => Some('7'),
        "eight" | "八" => Some('8'),
        "nine" | "九" => Some('9'),
        _ if token.len() == 1 => token.chars().next().filter(char::is_ascii_digit),
        _ => None,
    }
}

pub(crate) fn voice_prompt_readings(text: &str) -> Result<Vec<char>> {
    static PRESS: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| {
        fancy_regex::Regex::new(r#"(?i)(?:\bpress(?:\s+(?:the|number|digit|key))*\s+["'“‘「『]?(zero|one|two|three|four|five|six|seven|eight|nine|[0-9])\b["'”’」』]?|(?:请)?按(?:下|键|第)?\s*[，,。.]?\s*["'“‘「『]?([0-9零〇一二两三四五六七八九])["'”’」』]?(?![0-9零〇一二两三四五六七八九]))"#)
            .expect("valid voice prompt pattern")
    });
    // UK: "请按11" (the key heard twice) names key 1.
    static DOUBLED: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| {
        fancy_regex::Regex::new(r"按([0-9])\1(?![0-9])").expect("valid doubled key pattern")
    });
    let mut lower = text.to_lowercase().replace('岸', "按");
    if lower.contains("验证码") || lower.contains("证码") || lower.contains("wha") {
        // UK WhatsApp: "验证码请按啊" (八 without its b), every reading of the call the same;
        // "验证码提案8" (请按 heard as 提案); "这是whaup in my提案。8。" (12-13 COM39: key found 9 s late).
        lower = lower.replace("按啊", "按八").replace("提案", "请按");
    }
    // UK 12-30: "请按" right after 码 heard as "C", "C2", "CI" or "起2": "证码CI4", "验码C20…验证码起20",
    // "up码C9" (six calls in one morning waited for a key and lost the code).
    static C_KEY: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| {
        fancy_regex::Regex::new(r"(?<=码)[，,\s]*(?:c|起)i?(?:2(?=[0-9]))?(?=[0-9])").expect("valid misheard press pattern")
    });
    let lower = C_KEY.replace_all(&lower, "请按").into_owned();
    let lower = DOUBLED.replace_all(&lower, "按$1").into_owned();
    let matches = PRESS.captures_iter(&lower).collect::<std::result::Result<Vec<_>, _>>()?;
    let mut readings = Vec::new();
    // A reading followed by another digit counts only when a clean reading names the same key
    // (UK 12-16 COM87: "请按4，3 whats app证码请按4" was dropped as multi-digit).
    let mut uncertain = Vec::new();
    for matched in &matches {
        let remainder = lower[matched.get(0).unwrap().end()..]
            .trim_start_matches(|character: char| character.is_whitespace() || character == ',');
        if ["or ", "and ", "或", "和"].iter().any(|prefix| remainder.starts_with(prefix)) {
            bail!("Prompt contains alternative or multiple digit choices");
        }
        let token = matched.get(1).or_else(|| matched.get(2)).unwrap().as_str();
        let digit = spoken_digit(token).context("invalid DTMF digit")?;
        if remainder.split_whitespace().next().is_some_and(|token| {
            let token = token.trim_matches(|character: char| character.is_ascii_punctuation()
                || matches!(character, '，' | '。' | '“' | '”' | '‘' | '’' | '「' | '」' | '『' | '』'));
            spoken_digit(token).is_some()
        })
            || remainder.chars().next().is_some_and(|character| spoken_digit(&character.to_string()).is_some())
        {
            uncertain.push(digit);
            continue;
        }
        readings.push(digit);
    }
    if !uncertain.is_empty() && (readings.is_empty() || uncertain.iter().any(|digit| !readings.contains(digit))) {
        bail!("Press instruction contains more than one digit");
    }
    Ok(readings)
}

pub(crate) fn parse_voice_prompt(text: &str, otp_length: usize) -> Result<VoicePrompt> {
    let readings = voice_prompt_readings(text)?;
    let digits: std::collections::BTreeSet<_> = readings.iter().copied().collect();
    if digits.len() == 1 {
        return Ok(VoicePrompt::PressDigit(digits.into_iter().next().unwrap()));
    }
    if readings.is_empty() {
        if let Some(digit) = misheard_whatsapp_key(text) {
            return Ok(VoicePrompt::PressDigit(digit));
        }
    }
    if !readings.is_empty() || text.to_lowercase().contains("press") || text.contains('按') {
        bail!("Prompt must identify one unambiguous single-digit press instruction");
    }
    if let Some(code) = repeated_voice_otp(text) {
        return Ok(VoicePrompt::DirectOtp(code));
    }
    Ok(VoicePrompt::DirectOtp(extract_voice_otp(text, otp_length)?))
}

/// The UK WhatsApp prompt "要接收WhatsApp验证码，请按七" often comes back with 按 heard as
/// "2": "Whats inc 27", "验证码是27", "Whats internet 24". In a WhatsApp prompt without any
/// 按/press, a lone two-digit number starting with 2 names the key in its second digit; all such
/// numbers must agree. Without one, a single digit said in both readings is the key (UK 12-15:
/// "WhatsApp验证码，八荣耀接收whats app证码8", "Whats up in 4主要机身，whats app t4").
fn misheard_whatsapp_key(text: &str) -> Option<char> {
    static NUMBER: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| {
        fancy_regex::Regex::new(r"(?<![0-9零〇一二两三四五六七八九])([0-9]+|[零〇一二两三四五六七八九])(?![0-9零〇一二两三四五六七八九])")
            .expect("valid misheard key pattern")
    });
    let lower = text.to_lowercase();
    // UK 12-30 "In mc 29除外是internet 29": WhatsApp heard as "internet".
    if detect_voice_app(text).as_deref() != Some("WhatsApp") && !lower.contains("app") && !lower.contains("wifi") && !lower.contains("internet") {
        return None;
    }
    let mut keys = std::collections::BTreeSet::new();
    let mut singles = Vec::new();
    for number in NUMBER.captures_iter(&lower).filter_map(|captures| captures.ok()?.get(1)) {
        // "请按20": 按 was heard, so its 2 is not a misheard 按 (UK 12-15/16: three calls pressed 0
        // and the IVR hung up).
        let before = lower[..number.start()]
            .trim_end_matches(|character: char| character.is_whitespace() || matches!(character, ',' | '，' | '。' | '.'));
        if before.ends_with('按') || before.ends_with('岸') || before.ends_with("提案") {
            continue;
        }
        let digits: Vec<char> = number.as_str().chars().collect();
        match digits.as_slice() {
            ['2', key] if key.is_ascii_digit() => { keys.insert(*key); }
            [single] => singles.extend(spoken_digit(&single.to_string())),
            _ => {}
        }
    }
    if !keys.is_empty() {
        return (keys.len() == 1).then(|| keys.into_iter().next().unwrap());
    }
    let distinct: std::collections::BTreeSet<char> = singles.iter().copied().collect();
    (distinct.len() == 1 && singles.len() >= 2).then(|| singles[0])
}

/// Aliyun hears "WhatsApp" in phone audio as "west up", "whats的", "wifi app" and the like;
/// a short w-word directly before 验证码 is restored to the brand name.
pub(crate) fn normalize_voice_brand(text: &str) -> String {
    static BRAND: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| {
        fancy_regex::Regex::new(r"(?i)(?<![a-z'])w[a-z']{0,7}(?:\s?[a-z']{1,4})?\s*的?\s*[，,。.]?\s*(?=验证码)")
            .expect("valid brand pattern")
    });
    BRAND.replace_all(text, "WhatsApp").into_owned()
}

/// App named in a voice prompt, so the code can be labelled with it.
pub(crate) fn detect_voice_app(text: &str) -> Option<String> {
    const APPS: [(&str, &str); 12] = [
        ("whatsapp", "WhatsApp"), ("telegram", "Telegram"), ("wechat", "WeChat"), ("微信", "微信"),
        ("google", "Google"), ("microsoft", "Microsoft"), ("facebook", "Facebook"), ("instagram", "Instagram"),
        ("tiktok", "TikTok"), ("signal", "Signal"), ("paypal", "PayPal"), ("uber", "Uber"),
    ];
    let lower = text.to_lowercase().replace(char::is_whitespace, "");
    if lower.contains("whats") || lower.contains("what's") {
        return Some("WhatsApp".to_string());
    }
    if is_english_wechat_ivr(text) {
        return Some("WeChat".to_string());
    }
    if is_vinted_ivr(text) {
        return Some("Vinted".to_string());
    }
    // The WeChat IVR names no app: "你好，你的验证码是…" (WhatsApp's Chinese IVR: "您的验证码为…").
    // UK 12-28: its 5-digit misreading 75096 went up as a Facebook code for a number awaiting both.
    if lower.contains("你的验证码是") || lower.contains("你的认证码是") || lower.contains("你好，你的") {
        return Some("WeChat".to_string());
    }
    APPS.iter().find(|(needle, _)| lower.contains(needle)).map(|(_, name)| name.to_string())
}

static WECHAT_GREETING: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| {
    fancy_regex::Regex::new(r"(?i)\b(?:hello|halo)\b.{0,40}?\b(?:code|current)\b").expect("valid WeChat greeting pattern")
});

/// The English WeChat IVR (UK since 12-29 21:10): "WeChat: Hello, your verification code is 5, 5,
/// 7, 6, 4, 6.", read twice. Recognition keeps "hello … code" but loses "WeChat" ("Chat with
/// hello", "For hello") and turns "verification" into "vacation", "universal" or "versa ation",
/// which made the calls look like Vinted's "activation code" and gave 4-digit codes.
pub(crate) fn is_english_wechat_ivr(text: &str) -> bool {
    let greetings = WECHAT_GREETING.find_iter(text).filter(|found| found.is_ok()).count();
    greetings >= 2 || (greetings == 1 && text.to_lowercase().contains("chat"))
}

/// Speech recognised as English words only, e.g. the English WeChat IVR.
pub(crate) fn is_english_speech(text: &str) -> bool {
    !text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
        && text.split(|c: char| !c.is_ascii_alphabetic()).filter(|word| word.len() >= 2).count() >= 3
}

fn tens_digit(token: &str) -> Option<char> {
    Some(match token {
        "twenty" => '2', "thirty" | "thirteen" => '3', "forty" | "fourteen" => '4', "fifty" | "fifteen" => '5',
        "sixty" | "sixteen" => '6', "seventy" | "seventeen" => '7', "eighty" | "eighteen" => '8', "ninety" | "nineteen" => '9',
        _ => return None,
    })
}

/// Each reading of the WeChat IVR as spoken digits; `None` is a word heard between two digits
/// in place of one ("nine and three, six, three, two").
fn wechat_readings(text: &str) -> Vec<Vec<Option<char>>> {
    static CHINESE: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| {
        fancy_regex::Regex::new(r"你的\s*[验认证码]{1,3}[为是]?\s*([0-9零〇一二两三四五六七八九]+)").expect("valid WeChat reading pattern")
    });
    let chinese: Vec<Vec<Option<char>>> = CHINESE.captures_iter(text).flatten()
        .map(|captures| captures[1].chars().filter_map(|c| spoken_digit(&c.to_string())).map(Some).collect())
        .collect();
    if !chinese.is_empty() {
        return chinese;
    }
    let lower = text.to_lowercase();
    let Some(Ok(greeting)) = WECHAT_GREETING.find_iter(&lower).next() else { return Vec::new() };
    let tokens: Vec<&str> = lower[greeting.start()..].split(|c: char| !c.is_alphanumeric()).filter(|token| !token.is_empty()).collect();
    let digits_of = |token: &str| -> Option<Vec<char>> {
        if token.chars().all(|c| c.is_ascii_digit()) { Some(token.chars().collect()) } else { spoken_digit(token).map(|digit| vec![digit]) }
    };
    let mut readings = Vec::new();
    let mut run: Vec<Option<char>> = Vec::new();
    let mut skip_next = false;
    for (position, token) in tokens.iter().enumerate() {
        if std::mem::take(&mut skip_next) {
            continue;
        }
        if let Some(digits) = digits_of(token) {
            run.extend(digits.into_iter().map(Some));
            continue;
        }
        // Two digits heard as one number (UK 01-01: "seven, three" as "seventy three", "nine,
        // three" as "ninety three"); a tens word alone is a digit and one not made out.
        if let Some(tens) = tens_digit(token) {
            let unit = tokens.get(position + 1).and_then(|next| spoken_digit(next)).filter(|digit| *digit != '0');
            run.push(Some(tens));
            run.push(unit);
            skip_next = unit.is_some();
            continue;
        }
        let between_digits = !run.is_empty() && tokens.get(position + 1).is_some_and(|next| digits_of(next).is_some());
        // English model (local test 01-01): "five zero then eight two one" for 507821.
        if between_digits && matches!(*token, "and" | "or" | "as" | "k" | "then" | "a") {
            run.push(None);
            continue;
        }
        if run.iter().flatten().count() >= 3 { readings.push(std::mem::take(&mut run)); }
        run.clear();
    }
    if run.iter().flatten().count() >= 3 { readings.push(run); }
    readings
}

/// The one code of `length` digits that every reading can be: each reading lost, gained or
/// mistook at most a digit (UK WeChat "one, four, four, eight, four" + "one, two, four, four,
/// eight" → 124484; "five, seven, six, four, six" + "five, five and six, four, six" → 557646).
/// A reading two digits short only checks a complete one. Needs two readings.
pub(crate) fn merged_readings_code(readings: &[Vec<Option<char>>], length: usize) -> Option<String> {
    let wildcards = |reading: &[Option<char>]| reading.iter().filter(|digit| digit.is_none()).count();
    let mut usable: Vec<&Vec<Option<char>>> = readings.iter()
        .filter(|reading| reading.len() + 2 >= length && reading.len() <= length + 1 && wildcards(reading) <= 1)
        .collect();
    let base = (*usable.iter()
        .filter(|reading| reading.len() + 1 >= length)
        .min_by_key(|reading| (reading.len().abs_diff(length), wildcards(reading)))?).clone();
    if base.len() < length {
        usable.retain(|reading| reading.len() + 1 >= length);
    }
    if usable.len() < 2 {
        return None;
    }
    let mut patterns: Vec<Vec<Option<char>>> = Vec::new();
    if base.len() > length {
        for skip in 0..base.len() {
            patterns.push(base.iter().enumerate().filter(|(index, _)| *index != skip).map(|(_, digit)| *digit).collect());
        }
    } else if base.len() < length {
        for at in 0..=base.len() {
            let mut longer = base.clone();
            longer.insert(at, None);
            patterns.push(longer);
        }
    } else {
        patterns.push(base.clone());
    }
    fn fill(pattern: &[Option<char>], prefix: &mut String, out: &mut std::collections::BTreeSet<String>) {
        match pattern.split_first() {
            None => { out.insert(prefix.clone()); }
            Some((first, rest)) => {
                for digit in first.map(|digit| vec![digit]).unwrap_or_else(|| ('0'..='9').collect()) {
                    prefix.push(digit);
                    fill(rest, prefix, out);
                    prefix.pop();
                }
            }
        }
    }
    let mut candidates = std::collections::BTreeSet::new();
    for pattern in &patterns {
        fill(pattern, &mut String::new(), &mut candidates);
    }
    // A reading is a code that lost digits (subsequence of it) or gained one (contains it).
    fn within(shorter: &[Option<char>], longer: &[Option<char>]) -> bool {
        let mut rest = longer.iter();
        shorter.iter().all(|digit| rest.any(|other| digit.is_none() || other.is_none() || digit == other))
    }
    let fits: Vec<String> = candidates.into_iter().filter(|code| {
        let code: Vec<Option<char>> = code.chars().map(Some).collect();
        usable.iter().all(|reading| if reading.len() <= length { within(reading, &code) } else { within(&code, reading) })
    }).collect();
    (fits.len() == 1).then(|| fits.into_iter().next().unwrap())
}

/// The WeChat code its readings agree on, allowing for a lost, added or misheard digit in each.
pub(crate) fn wechat_code(text: &str) -> Option<String> {
    if detect_voice_app(text).as_deref() != Some("WeChat") {
        return None;
    }
    wechat_reading_code(text)
}

/// The code both readings of a recognition settle, for a call already known to be WeChat.
fn wechat_reading_code(text: &str) -> Option<String> {
    merged_readings_code(&wechat_readings(text), CODE_LENGTH)
}

/// The WeChat code from several recognitions of the same call: the one code that all readings
/// but at most one are within a digit of, closest overall. Two readings that do not settle it
/// alone often do with the two of a second recognition.
pub(crate) fn wechat_code_from(texts: &[&str]) -> Option<String> {
    if detect_voice_app(&texts.join(" ")).as_deref() != Some("WeChat") {
        return None;
    }
    let readings: Vec<Vec<Option<char>>> = texts.iter().flat_map(|text| wechat_readings(text)).collect();
    voted_code(&readings, CODE_LENGTH)
}

/// Edit distance between two readings; a word heard in place of a digit (`None`) matches any.
fn reading_distance(a: &[Option<char>], b: &[Option<char>]) -> usize {
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut current = vec![i + 1];
        for (j, y) in b.iter().enumerate() {
            let same = x.is_none() || y.is_none() || x == y;
            current.push((previous[j] + usize::from(!same)).min(previous[j + 1] + 1).min(current[j] + 1));
        }
        previous = current;
    }
    previous[b.len()]
}

fn voted_code(readings: &[Vec<Option<char>>], length: usize) -> Option<String> {
    let usable: Vec<&Vec<Option<char>>> = readings.iter()
        .filter(|reading| reading.len() + 2 >= length && reading.len() <= length + 1
            && reading.iter().filter(|digit| digit.is_none()).count() <= 1)
        .collect();
    if usable.len() < 3 {
        return None;
    }
    let mut patterns: Vec<Vec<Option<char>>> = Vec::new();
    for reading in usable.iter().filter(|reading| reading.len() + 1 >= length) {
        match reading.len().cmp(&length) {
            std::cmp::Ordering::Greater => patterns.extend((0..reading.len()).map(|skip| {
                reading.iter().enumerate().filter(|(index, _)| *index != skip).map(|(_, digit)| *digit).collect()
            })),
            std::cmp::Ordering::Less => patterns.extend((0..=reading.len()).map(|at| {
                let mut longer = reading.to_vec();
                longer.insert(at, None);
                longer
            })),
            std::cmp::Ordering::Equal => {
                patterns.push(reading.to_vec());
                patterns.extend((0..length).map(|at| {
                    let mut changed = reading.to_vec();
                    changed[at] = None;
                    changed
                }));
            }
        }
    }
    let mut candidates = std::collections::BTreeSet::new();
    for pattern in patterns.iter().filter(|pattern| pattern.iter().filter(|digit| digit.is_none()).count() <= 2) {
        let mut codes = vec![String::new()];
        for digit in pattern {
            codes = codes.into_iter().flat_map(|code| {
                digit.map(|digit| vec![digit]).unwrap_or_else(|| ('0'..='9').collect())
                    .into_iter().map(move |next| format!("{code}{next}"))
            }).collect();
        }
        candidates.extend(codes);
    }
    let mut scored: Vec<(usize, String)> = candidates.into_iter().filter_map(|code| {
        let code_digits: Vec<Option<char>> = code.chars().map(Some).collect();
        let mut within = 0;
        let mut total = 0;
        for reading in &usable {
            let distance = reading_distance(reading, &code_digits);
            if distance <= length.saturating_sub(reading.len()).max(1) {
                within += 1;
            }
            total += distance.min(3);
        }
        (within >= usable.len() - 1).then_some((total, code))
    }).collect();
    scored.sort();
    match scored.as_slice() {
        [(best, code), rest @ ..] if rest.first().is_none_or(|(next, _)| next > best) => Some(code.clone()),
        _ => None,
    }
}

/// The UK Vinted IVR: "Please enter your Vinted activation code 4 4 6 5. I repeat, 4 4 6 5, valid
/// for the next two minutes." Recognition mangles "Vinted activation" ("interactivity",
/// "inactivation", "interaction tivo", "organ activation") but keeps "...tivity/ation code".
/// Other IVRs say "verification/application/confirmation code" (UK: Dola calls were taken for
/// Vinted and their codes dropped), so those words do not count.
pub(crate) fn is_vinted_ivr(text: &str) -> bool {
    static VINTED: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| {
        fancy_regex::Regex::new(r"(?i)\bvinted\b|(?<!verific)(?<!applic)(?<!confirm)(?<!notific)(?<!registr)(?<!authentic)(?<!identific)(?:ation|tivity|tivo|tivy|tively|ival|val)\s+(?:code|tode|told|card)\b")
            .expect("valid Vinted pattern")
    });
    VINTED.is_match(text).unwrap_or(false) && !is_english_wechat_ivr(text)
}

/// Vinted reads its 4-digit code, then "I repeat" it followed by "valid for": recognition turns
/// "valid"/"for" into extra digits in the repeat far more often than in the first reading
/// (UK night: 15 calls failed on two different readings; where a later call or SMS told the
/// code, the first reading was right every time). So the first reading of exactly four digits is
/// the code; a 3-digit first reading takes the repeat that extends it.
pub(crate) fn vinted_code(text: &str) -> Option<String> {
    // The first digit is often heard as a word: "or/for six one seven", "x seven eight five", "the eight five one".
    static MISHEARD: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| {
        fancy_regex::Regex::new(r"(?i)\b(for|or|x|the)(?=[\s,]+(?:zero|oh|one|two|three|four|five|six|seven|eight|nine|[0-9])\b)")
            .expect("valid misheard digit pattern")
    });
    let text = MISHEARD.replace_all(text, |captures: &fancy_regex::Captures| {
        match captures[1].to_lowercase().as_str() {
            "x" => "six",
            "the" => "three",
            _ => "four",
        }.to_string()
    });
    let runs: Vec<String> = spoken_digit_runs(&text).ok()?.into_iter().filter(|digits| digits.len() >= 3).collect();
    let first = runs.first()?;
    let repeat = runs.get(1);
    match first.len() {
        4 => Some(first.clone()),
        3 => repeat.and_then(|repeat| match repeat.len() {
            4 if repeat.starts_with(first.as_str()) || repeat.ends_with(first.as_str()) => Some(repeat.clone()),
            // "in six, eight, zero, a repeat, nine, six, eight, zero, seven": the first digit lost
            // in the first reading, "valid" heard as a digit after the repeat → 9680.
            5 if repeat[1..4] == first[..] => Some(repeat[..4].to_string()),
            // Each reading lost a different end: "eight five one", "three eight five" → 3851.
            3 if repeat[1..] == first[..2] => Some(format!("{}{}", repeat, &first[2..])),
            3 if first[1..] == repeat[..2] => Some(format!("{}{}", first, &repeat[2..])),
            _ => None,
        }),
        // "one, one, seven, six, five, I repeat, one, one, seven, six, five": both readings agree on the first four.
        _ => repeat.filter(|repeat| repeat.len() >= 4 && repeat[..4] == first[..4]).map(|_| first[..4].to_string()),
    }
}

pub(crate) fn extract_voice_otp(text: &str, expected_length: usize) -> Result<String> {
    if !(4..=8).contains(&expected_length) {
        bail!("OTP length must be between 4 and 8 digits");
    }
    let mut candidates = std::collections::BTreeSet::new();
    for digits in spoken_digit_runs(text)? {
        if digits.len() == expected_length {
            candidates.insert(digits);
        } else if digits.len() > expected_length {
            // The IVR repeats the code; ASR may merge a full reading with a partial repeat.
            let code: Vec<char> = digits.chars().take(expected_length).collect();
            if digits.chars().enumerate().all(|(index, digit)| digit == code[index % expected_length]) {
                candidates.insert(code.into_iter().collect());
            }
        }
    }
    if candidates.len() != 1 {
        bail!("Transcript does not contain one unambiguous {}-digit code", expected_length);
    }
    Ok(candidates.into_iter().next().unwrap())
}

/// The one spoken number whose length is a code length of an awaited item. UK Vinted calls:
/// "one, two, nine, nine. I repeat, one, two, three, nine, nine" → 1299 (Vinted codes have 4).
pub(crate) fn code_for_lengths(text: &str, lengths: &[usize]) -> Option<String> {
    let candidates: std::collections::BTreeSet<_> = spoken_digit_runs(text).ok()?
        .into_iter()
        .filter(|digits| lengths.contains(&digits.len()))
        .collect();
    (candidates.len() == 1).then(|| candidates.into_iter().next().unwrap())
}

/// No reading has an awaited length: recognition added digits after one reading and dropped one
/// from the other (UK 12-28 WeChat "验证码是87752112。…验证码是77521", code 877521; 8 of 57 WeChat
/// codes were lost as 5 or 8 digits). The code is a longer reading's first digits that hold the other.
pub(crate) fn trimmed_reading(text: &str, lengths: &[usize]) -> Option<String> {
    let runs = spoken_digit_runs(text).ok()?;
    let mut codes = std::collections::BTreeSet::new();
    for &length in lengths {
        for long in runs.iter().filter(|run| run.len() > length) {
            let head = &long[..length];
            let backed = runs.iter().any(|other| {
                other.len() + 1 >= length && other.len() <= length && head.contains(other.as_str())
            });
            if backed {
                codes.insert(head.to_string());
            }
        }
    }
    (codes.len() == 1).then(|| codes.into_iter().next().unwrap())
}

/// The codes the readings stand for when they differ inside the code: each reading of at least
/// the code length gives its first digits (UK 12-28 WeChat "验证码是8158457。…验证码是815848": 815845 or
/// 815848, about 1 call in 11). `None` when they agree.
pub(crate) fn disagreeing_codes(text: &str, lengths: &[usize]) -> Option<std::collections::BTreeSet<String>> {
    let runs = spoken_digit_runs(text).ok()?;
    lengths.iter().find_map(|&length| {
        let codes: std::collections::BTreeSet<String> = runs.iter()
            .filter(|run| run.len() >= length)
            .map(|run| run[..length].to_string())
            .collect();
        (codes.len() > 1).then_some(codes)
    })
}

/// The one of `candidates` that every full reading of a second recognition gives.
pub(crate) fn settled_code(again: &str, candidates: &std::collections::BTreeSet<String>, lengths: &[usize]) -> Option<String> {
    let runs = spoken_digit_runs(again).ok()?;
    lengths.iter().find_map(|&length| {
        let codes: std::collections::BTreeSet<String> = runs.iter()
            .filter(|run| run.len() >= length)
            .map(|run| run[..length].to_string())
            .collect();
        (codes.len() == 1).then(|| codes.into_iter().next().unwrap()).filter(|code| candidates.contains(code))
    })
}

/// Without a known code length: the reading the other reading contains, as recognition tends to
/// add digits to one of them ("three, one, eight, five, I repeat, three, one, eight, five, seven"
/// → 3185), or the only 4–8 digit number when the IVR read it once.
pub(crate) fn agreed_reading(text: &str) -> Option<String> {
    let runs: Vec<String> = spoken_digit_runs(text).ok()?.into_iter().filter(|digits| (4..=8).contains(&digits.len())).collect();
    fn contains_in_order(longer: &str, shorter: &str) -> bool {
        let mut rest = longer.chars();
        shorter.chars().all(|digit| rest.any(|other| other == digit))
    }
    let agreed: std::collections::BTreeSet<_> = runs.iter()
        .filter(|digits| runs.iter().any(|other| other.len() > digits.len() && contains_in_order(other, digits)))
        .cloned()
        .collect();
    match (agreed.len(), runs.len()) {
        (1, _) => agreed.into_iter().next(),
        (0, 1) => runs.into_iter().next(),
        _ => None,
    }
}

/// A code the IVR reads twice the same way ("five, eight, two, one, I repeat, five, eight, two,
/// one"), whatever its length: two matching readings beat a length guess.
pub(crate) fn repeated_voice_otp(text: &str) -> Option<String> {
    let runs = spoken_digit_runs(text).ok()?;
    let repeated: std::collections::BTreeSet<_> = runs.iter()
        .filter(|digits| (4..=8).contains(&digits.len()) && runs.iter().filter(|other| other == digits).count() >= 2)
        .cloned()
        .collect();
    (repeated.len() == 1).then(|| repeated.into_iter().next().unwrap())
}

/// The code a Chinese IVR reads after "验证码为" ("您的验证码为135540。您的验证码为135"); `None`
/// when the text has no such reading. Other digits are not the code: UK WhatsApp calls carried a
/// fixed English clip "...verification code is three, three, three, one, seven, five" over the
/// middle digits, and joining what was left of the reading gave a wrong code.
pub(crate) fn chinese_ivr_code(text: &str, expected_length: usize) -> Option<Result<String>> {
    let codes: std::collections::BTreeSet<String> = chinese_ivr_readings(text, expected_length)?.into_iter().collect();
    Some(match codes.len() {
        1 => Ok(codes.into_iter().next().unwrap()),
        0 => Err(anyhow::anyhow!("No complete {}-digit reading after 验证码为", expected_length)),
        _ => Err(anyhow::anyhow!("Readings after 验证码为 disagree: {:?}", codes)),
    })
}

/// The two readings of a call differ in one digit (UK 12-18 COM121: 198037 / 158037) and the
/// caller has hung up: a second recognition of the same audio settles it only when all its
/// readings (at least two) agree on one of the two.
pub(crate) fn settle_disagreement(first: &str, again: &str, expected_length: usize) -> Option<String> {
    let candidates: std::collections::BTreeSet<String> = chinese_ivr_readings(first, expected_length)?.into_iter().collect();
    if candidates.len() != 2 {
        return None;
    }
    let readings = chinese_ivr_readings(again, expected_length)?;
    let code = readings.first()?;
    (readings.len() >= 2 && readings.iter().all(|reading| reading == code) && candidates.contains(code)).then(|| code.clone())
}

/// The complete readings after "验证码为" in order; `None` when the text has no such reading.
fn chinese_ivr_readings(text: &str, expected_length: usize) -> Option<Vec<String>> {
    static READING: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| {
        fancy_regex::Regex::new(r"验证码[为是][\s:：]*([0-9零〇一二两三四五六七八九][0-9零〇一二两三四五六七八九\s,，、-]*)?")
            .expect("valid Chinese IVR reading pattern")
    });
    let mut found = false;
    let mut codes = Vec::new();
    for captures in READING.captures_iter(text).flatten() {
        found = true;
        let digits: String = captures.get(1).map_or("", |reading| reading.as_str()).chars()
            .filter_map(|character| if character.is_ascii_digit() { Some(character) } else { spoken_digit(&character.to_string()) })
            .collect();
        if digits.len() == expected_length {
            codes.push(digits);
        } else if digits.len() > expected_length
            && digits.bytes().enumerate().all(|(index, digit)| digit == digits.as_bytes()[index % expected_length])
        {
            codes.push(digits[..expected_length].to_string());
        } else if digits.len() >= expected_length + 4 && digits[..expected_length].starts_with(&digits[expected_length + 1..]) {
            // The repeat's "为" heard as a digit: "验证码为6197760619。 776" → 619776.
            codes.push(digits[..expected_length].to_string());
        }
    }
    found.then_some(codes)
}

/// The code of a "press a key, then hear the code" call (WhatsApp).
pub(crate) fn key_call_code(text: &str, expected_length: usize) -> Result<String> {
    chinese_ivr_code(text, expected_length).unwrap_or_else(|| extract_voice_otp(text, expected_length))
}

/// A cut reading after "验证码为" (3 digits or more, shorter than the code) whose digits are not
/// all in the code in order: one of the two readings was misheard.
pub(crate) fn partial_reading_contradicts(text: &str, code: &str) -> bool {
    READING.captures_iter(text).flatten().any(|captures| {
        let digits = reading_digits(captures.get(1).map_or("", |reading| reading.as_str()));
        let mut rest = code.chars();
        (3..code.len()).contains(&digits.len()) && !digits.chars().all(|digit| rest.any(|other| other == digit))
    })
}

/// The code when a recognition holds at least two complete readings and all of them agree.
pub(crate) fn agreed_full_readings(text: &str, expected_length: usize) -> Option<String> {
    let readings = chinese_ivr_readings(text, expected_length)?;
    let code = readings.first()?;
    (readings.len() >= 2 && readings.iter().all(|reading| reading == code)).then(|| code.clone())
}

static READING: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| {
    fancy_regex::Regex::new(r"验证码[为是][\s:：]*([0-9零〇一二两三四五六七八九][0-9零〇一二两三四五六七八九\s,，、-]*)?")
        .expect("valid Chinese IVR reading pattern")
});

fn reading_digits(reading: &str) -> String {
    reading.chars()
        .filter_map(|character| if character.is_ascii_digit() { Some(character) } else { spoken_digit(&character.to_string()) })
        .collect()
}

/// Whether a code recognised from the code and repeat recordings joined together is backed by each
/// recording alone: the first recording's last reading starts the code, and the repeat's cut-off head
/// (before its own "您的验证码") holds a sound for every digit still missing. UK 12-15 COM124: "为8218"
/// and "8、您的验证码为821" joined into 821818 although one digit was lost between the recordings.
pub(crate) fn joined_code_supported(first: &str, repeat: &str, code: &str) -> bool {
    static READING: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| {
        fancy_regex::Regex::new(r"验证码[为是][\s:：]*([0-9零〇一二两三四五六七八九][0-9零〇一二两三四五六七八九\s,，、-]*)?")
            .expect("valid Chinese IVR reading pattern")
    });
    // Only the Chinese IVR reads "验证码为" before the code; other calls keep the joined reading.
    let Some(last) = READING.captures_iter(first).flatten().last() else { return true };
    let read: String = last.get(1).map_or("", |reading| reading.as_str()).chars()
        .filter_map(|character| if character.is_ascii_digit() { Some(character) } else { spoken_digit(&character.to_string()) })
        .collect();
    // A full-length reading cut by the window end can garble its last digit ("127123" read as "127128").
    let certain = if read.len() >= code.len() { &read[..code.len() - 1] } else { &read[..] };
    if !code.starts_with(certain) {
        return false;
    }
    let head_end = ["您的", "验证码"].iter().filter_map(|marker| repeat.find(marker)).min().unwrap_or(repeat.len());
    // Lost digits come back as other syllables too ("是" for 4, "嗯" for 5).
    let sounds = repeat[..head_end].chars()
        .filter(|character| character.is_ascii_digit() || ('\u{4e00}'..='\u{9fff}').contains(character))
        .count();
    read.len() + sounds >= code.len()
}

fn spoken_digit_runs(text: &str) -> Result<Vec<String>> {
    static RUN: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| {
        fancy_regex::Regex::new(r"(?i)(?<![A-Za-z0-9])(?:[0-9]+|zero\b|oh\b|one\b|two\b|three\b|four\b|five\b|six\b|seven\b|eight\b|nine\b|[零〇一二两三四五六七八九]+)(?:[\s,，-]+(?:[0-9]+|zero\b|oh\b|one\b|two\b|three\b|four\b|five\b|six\b|seven\b|eight\b|nine\b|[零〇一二两三四五六七八九]+))*(?![A-Za-z0-9])")
            .expect("valid voice OTP pattern")
    });
    let lower = text.to_lowercase();
    let mut runs = Vec::new();
    for matched in RUN.find_iter(&lower) {
        let matched = matched?;
        let mut digits = String::new();
        for token in matched.as_str().split(|character: char| character.is_whitespace() || matches!(character, ',' | '，' | '-')) {
            if token.chars().all(|character| character.is_ascii_digit()) {
                digits.push_str(token);
            } else if let Some(digit) = spoken_digit(token) {
                digits.push(digit);
            } else {
                for character in token.chars() {
                    digits.push(spoken_digit(&character.to_string()).context("invalid spoken digit")?);
                }
            }
        }
        runs.push(digits);
    }
    Ok(runs)
}

/// Runs ffmpeg at start and every 10 min. The first ffmpeg run after the gateway started took
/// 7.1 s (12-31, new machine: the 100 MB exe loaded and scanned), and the Three IVR hung up
/// before the key it had named was recognised; later runs take about 0.2 s.
pub(crate) async fn keep_ffmpeg_warm(ffmpeg_exe: String) {
    let mut first = true;
    loop {
        let started = std::time::Instant::now();
        let run = hidden_command(&ffmpeg_exe)
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "anullsrc=r=16000:cl=mono",
                "-t", "0.2", "-c:a", "libopus", "-f", "null", "-"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .status();
        match tokio::time::timeout(Duration::from_secs(60), run).await {
            Ok(Ok(_)) if first || started.elapsed() > Duration::from_secs(1) => {
                log::info!("ffmpeg warm-up took {} ms", started.elapsed().as_millis());
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => log::warn!("ffmpeg warm-up failed: {}", error),
            Err(_) => log::warn!("ffmpeg warm-up timed out"),
        }
        first = false;
        tokio::time::sleep(Duration::from_secs(600)).await;
    }
}

/// Speech parts of an AMR recording in seconds, from ffmpeg's silence detection.
pub(crate) async fn speech_segments(amr_bytes: &[u8], ffmpeg_exe: &str) -> Result<Vec<(f32, f32)>> {
    let path = std::env::temp_dir().join(format!("{}.amr", Uuid::new_v4()));
    let _temp_files = TempAudioFiles(vec![path.clone()]);
    tokio::fs::write(&path, amr_bytes).await.context("failed to write temp AMR file")?;
    let child = hidden_command(ffmpeg_exe)
        .args(["-hide_banner", "-nostats", "-i", path.to_str().unwrap(), "-af", "silencedetect=noise=-35dB:d=0.25", "-f", "null", "-"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("failed to launch ffmpeg")?;
    let output = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output()).await
        .context("ffmpeg timed out")?.context("ffmpeg error")?;
    Ok(parse_speech_segments(&String::from_utf8_lossy(&output.stderr)))
}

fn parse_speech_segments(log: &str) -> Vec<(f32, f32)> {
    let seconds = |text: &str| text.trim().split(|c: char| !(c.is_ascii_digit() || c == '.')).next().and_then(|v| v.parse::<f32>().ok());
    let duration = log.split("Duration: ").nth(1).and_then(|rest| {
        let mut parts = rest.split(',').next()?.trim().split(':');
        let (h, m, s) = (parts.next()?.parse::<f32>().ok()?, parts.next()?.parse::<f32>().ok()?, parts.next()?.parse::<f32>().ok()?);
        Some(h * 3600.0 + m * 60.0 + s)
    });
    let mut segments = Vec::new();
    let mut speech_from = Some(0.0_f32);
    for line in log.lines() {
        if let Some(at) = line.split("silence_start: ").nth(1).and_then(seconds) {
            if let Some(from) = speech_from.take() {
                if at > from { segments.push((from, at)); }
            }
        } else if let Some(at) = line.split("silence_end: ").nth(1).and_then(seconds) {
            speech_from = Some(at);
        }
    }
    if let (Some(from), Some(end)) = (speech_from, duration) {
        if end > from + 0.05 { segments.push((from, end)); }
    }
    segments
}

/// English number words in a transcript ("three, three, one, seven thousand").
pub(crate) fn english_number_words(text: &str) -> usize {
    text.split(|c: char| !c.is_ascii_alphabetic())
        .filter(|word| matches!(word.to_ascii_lowercase().as_str(),
            "zero" | "oh" | "one" | "two" | "three" | "four" | "five" | "six" | "seven" | "eight" | "nine" | "thousand" | "hundred"))
        .count()
}

/// Convert an AMR recording to mono 16-bit WAV at `sample_rate` for cloud recognition.
pub(crate) async fn convert_to_wav(amr_bytes: &[u8], ffmpeg_exe: &str, sample_rate: u32) -> Result<Vec<u8>> {
    convert_audio(amr_bytes, ffmpeg_exe, sample_rate, false).await
}

/// Convert an AMR recording to mono OGG-Opus: about 16x smaller than WAV for slow uplinks.
pub(crate) async fn convert_to_opus(amr_bytes: &[u8], ffmpeg_exe: &str, sample_rate: u32) -> Result<Vec<u8>> {
    convert_audio(amr_bytes, ffmpeg_exe, sample_rate, true).await
}

async fn convert_audio(amr_bytes: &[u8], ffmpeg_exe: &str, sample_rate: u32, opus: bool) -> Result<Vec<u8>> {
    if amr_bytes.is_empty() || amr_bytes.len() > 5 * 1024 * 1024 {
        bail!("Recording must contain between 1 byte and 5 MB of audio");
    }
    let id = Uuid::new_v4().to_string();
    let amr_path = std::env::temp_dir().join(format!("{}.amr", id));
    let out_path = std::env::temp_dir().join(format!("{}.{}", id, if opus { "ogg" } else { "wav" }));
    let _temp_files = TempAudioFiles(vec![amr_path.clone(), out_path.clone()]);
    tokio::fs::write(&amr_path, amr_bytes).await.context("failed to write temp AMR file")?;
    let rate = sample_rate.to_string();
    let codec: &[&str] = if opus {
        &["-c:a", "libopus", "-b:a", "16k", "-application", "voip", "-f", "ogg"]
    } else {
        &["-c:a", "pcm_s16le"]
    };
    let child = hidden_command(ffmpeg_exe)
        .args(["-y", "-i", amr_path.to_str().unwrap(), "-ar", &rate, "-ac", "1"])
        .args(codec)
        .arg(out_path.to_str().unwrap())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("failed to launch ffmpeg")?;
    let output = match tokio::time::timeout(Duration::from_secs(60), child.wait_with_output()).await {
        Ok(result) => result.context("ffmpeg error")?,
        Err(_) => bail!("ffmpeg timed out after 60s"),
    };
    if !output.status.success() {
        bail!("ffmpeg failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    tokio::fs::read(&out_path).await.context("failed to read converted audio")
}

#[cfg(test)]
mod voice_otp_tests {
    use super::*;

    #[test]
    fn voice_otp_immediate_answer_is_limited_to_the_enabled_port() {
        let mut settings = VoiceOtpSettings::default();
        assert_eq!(settings.answer_delay_for("COM2", 2), 2);
        settings.enabled = true;
        assert_eq!(settings.answer_delay_for("COM2", 2), 0);
        assert_eq!(settings.answer_delay_for("COM1", 2), 2);
        settings.enabled = false;
        assert_eq!(settings.answer_delay_for("COM2", 2), 2);
    }

    #[test]
    fn voice_otp_defaults_are_opt_in_and_windows_are_independent() {
        let mut settings = VoiceOtpSettings::default();
        assert!(!settings.enabled);
        assert_eq!(settings.com_port, "COM2");
        settings.prompt_seconds = 3;
        settings.code_seconds = 20;
        assert!(settings.validate().is_ok());
        settings.code_seconds = 31;
        assert!(settings.validate().is_err());
        settings.code_seconds = 10;
        settings.com_port = "COM2\r\nATH".into();
        assert!(settings.validate().is_err());
    }

    #[test]
    fn voice_otp_accepts_every_port_from_com1_to_com128() {
        let mut settings = VoiceOtpSettings { enabled: true, com_port: "COM2, COM5".into(), ..Default::default() };
        assert!(settings.validate().is_ok());
        assert!(settings.handles("COM5") && settings.handles("COM2") && !settings.handles("COM3"));
        assert_eq!(settings.answer_delay_for("COM5", 2), 0);
        settings.com_port = (1..=128).map(|n| format!("COM{n}")).collect::<Vec<_>>().join(",");
        assert!(settings.validate().is_ok());
        settings.com_port.push_str(",COM129");
        assert!(settings.validate().is_err());
        for invalid in ["COM2,COM2", "", "COM2,,ATH", "COM02"] {
            settings.com_port = invalid.into();
            assert!(settings.validate().is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn voice_otp_accepts_explicit_press_instructions() {
        for prompt in ["To hear your code, press five.", "Please press the number 5.", "请按五收听验证码"] {
            assert_eq!(parse_voice_prompt(prompt, 6).unwrap(), VoicePrompt::PressDigit('5'));
        }
        for prompt in ["要接听whatsapp 验证码请按9", "要接聽 WhatsApp 驗證碼，請按九。", "要接听What's that? 验证吗?请按9要接听"] {
            assert_eq!(parse_voice_prompt(prompt, 6).unwrap(), VoicePrompt::PressDigit('9'));
        }
    }

    #[test]
    fn voice_otp_accepts_quoted_and_repeated_identical_instructions() {
        for prompt in [
            "接听我次的验证码请按\"9\"接听我次的验证码请按\"9\"",
            "请按“9”。请按“9”。",
            "To hear your code, press 'nine'. Please press 'nine'.",
        ] {
            assert_eq!(parse_voice_prompt(prompt, 6).unwrap(), VoicePrompt::PressDigit('9'));
        }
        assert_eq!(parse_voice_prompt("Press five. Press five.", 6).unwrap(), VoicePrompt::PressDigit('5'));
    }

    #[test]
    fn voice_otp_detects_the_app_named_in_the_prompt() {
        assert_eq!(detect_voice_app("听说WhatsApp验证码，请按2。").as_deref(), Some("WhatsApp"));
        assert_eq!(detect_voice_app("验证码请按9，除了接收whats up。验证码请按9。").as_deref(), Some("WhatsApp"));
        assert_eq!(detect_voice_app("Your Telegram code is 12345").as_deref(), Some("Telegram"));
        assert_eq!(detect_voice_app("您的验证码为951782。"), None);
    }

    #[test]
    fn voice_otp_restores_whatsapp_before_the_code_word() {
        for (heard, expected) in [
            ("听说west up验证码，请按2。", "听说WhatsApp验证码，请按2。"),
            ("听说whats up，验证码请按2。", "听说WhatsApp验证码请按2。"),
            ("就说whats的验证码请按2。", "就说WhatsApp验证码请按2。"),
            ("接收wh a验证码，请按2。", "接收WhatsApp验证码，请按2。"),
            ("支收wifi up验证码，按一主要支撑wifi f验证码按一。", "支收WhatsApp验证码，按一主要支撑WhatsApp验证码按一。"),
            ("输出word p验证码请按2。", "输出WhatsApp验证码请按2。"),
        ] {
            assert_eq!(normalize_voice_brand(heard), expected);
        }
        for unchanged in ["您的验证码为951782。", "Telegram验证码请按2", "微信验证码"] {
            assert_eq!(normalize_voice_brand(unchanged), unchanged);
        }
    }

    #[test]
    fn voice_otp_compares_both_prompt_repetitions() {
        let prompt = "要接听WhatsApp验证码请按九。要接听WhatsApp验证码请按9。";
        assert_eq!(voice_prompt_readings(prompt).unwrap(), vec!['9', '9']);
        assert_eq!(parse_voice_prompt(prompt, 6).unwrap(), VoicePrompt::PressDigit('9'));
        assert!(parse_voice_prompt("请按9。请按6。", 6).is_err());
        assert_eq!(parse_voice_prompt("请按9。要接听WhatsApp验证码请按", 6).unwrap(), VoicePrompt::PressDigit('9'));
        assert!(parse_voice_prompt("噪声，没有完整按键指令", 6).is_err());
        assert_eq!(parse_voice_prompt("Your code is 005861.", 6).unwrap(), VoicePrompt::DirectOtp("005861".into()));
    }

    #[test]
    fn awaited_item_code_length_picks_the_reading() {
        let lengths = [6, 4];
        for (text, code) in [
            ("Please send to your interactivity code, one, two, nine, nine. I repeat, one, two, three, nine, nine, valid the next two minute.", "1299"),
            ("Please enter your inactivation code, three, one, eight, five, I repeat, three, one, eight, five, seven, the next two minutes.", "3185"),
            ("Please enter your inactivation code nine, two, six, five. I repeat, nine, two, four, six, five, seven, six, two.", "9265"),
        ] {
            assert_eq!(code_for_lengths(text, &lengths).as_deref(), Some(code), "{}", text);
        }
        assert_eq!(code_for_lengths("code one two three four, I repeat one two three four five", &[4, 5]), None);
        for (text, code) in [
            ("Please send to your interactivity code, one, two, nine, nine. I repeat, one, two, three, nine, nine, valid the next two minute.", "1299"),
            ("Please enter your inactivation code, three, one, eight, five, I repeat, three, one, eight, five, seven, the next two minutes.", "3185"),
            ("Please send me your interactivity code five, four, nine, four are pet.", "5494"),
        ] {
            assert_eq!(agreed_reading(text).as_deref(), Some(code), "{}", text);
        }
    }

    #[test]
    fn wechat_reading_with_extra_digits_is_cut_to_the_awaited_length() {
        for (text, code) in [
            ("你好，你的认证码是87752112。你好，你的认证码是77521。", "877521"),
            ("你好，你的验证码是7394417。你好，你的验证码是73944。", "739441"),
            ("一千你好，你的验证码是48762711。你好的，验证码是487627。", "487627"),
        ] {
            assert_eq!(code_for_lengths(text, &[6]).or_else(|| trimmed_reading(text, &[6])).as_deref(), Some(code), "{}", text);
        }
        assert_eq!(trimmed_reading("验证码是8716152。验证码是87161", &[6]).as_deref(), Some("871615"));
        // Readings that differ inside the code, or a single reading, settle nothing.
        assert_eq!(trimmed_reading("验证码是8716152。验证码是87261", &[6]), None);
        assert_eq!(trimmed_reading("验证码是87752112。", &[6]), None);
    }

    #[test]
    fn wechat_readings_that_differ_inside_the_code_are_settled_by_a_second_recognition() {
        let first = "你好，你的验证码是8158457。你好，你的验证码是815848。";
        let candidates = disagreeing_codes(first, &[6]).unwrap();
        assert_eq!(candidates.iter().cloned().collect::<Vec<_>>(), ["815845", "815848"]);
        assert_eq!(settled_code("验证码是815848。验证码是81584817", &candidates, &[6]).as_deref(), Some("815848"));
        assert_eq!(settled_code("验证码是815845。验证码是815848", &candidates, &[6]), None);
        assert_eq!(settled_code("验证码是915848", &candidates, &[6]), None);
        assert_eq!(disagreeing_codes("验证码是68770917。验证码是687709", &[6]), None);
    }

    #[test]
    fn wechat_ivr_is_recognised_by_its_wording() {
        assert_eq!(detect_voice_app("你好，你的验证码是907866。你好，你的验码是907866。").as_deref(), Some("WeChat"));
        assert_eq!(detect_voice_app("哎，你好，你的认证码是829454。").as_deref(), Some("WeChat"));
        assert_eq!(detect_voice_app("您的验证码为610487。您的验证码为610487。"), None);
    }

    /// UK 12-29/30 English WeChat IVR transcripts, all read twice.
    #[test]
    fn english_wechat_ivr_is_not_vinted_and_its_readings_are_merged() {
        for (text, code) in [
            ("Chat with hello. Your verification code is one, four, four, eight, four. Chat for hello, your verbal code is one, two, four, four, eight.", Some("124484")),
            ("Chat the hello, universal code is five, nine, five, three, eight. Rha. The hello, first fiction code is eight, five, five, three, eight.", Some("859538")),
            ("Chat the halo universe code is five, seven, six, four, six. We chat for hello. Merok code is five, five and six, four, six.", Some("557646")),
            ("The hello, your versa code is nine and three, six, three, two. Each chat. The hello, your vaccine is nine, nine, three, three, two.", Some("993632")),
            ("We chat the hello. Your vacation code is in three, nine, three, eight, five. We chat the hello. Adversarial code is seven, three and three, eight, five.", Some("739385")),
            ("The hello, your verification code is seven, one, nine, five, four. Yes. Hello, your vacation code is seven, six, one, nine, four.", Some("761954")),
            ("For hello, your verse ation code is six zero zero six six four. We chat hello, your versa code is six zero zero six four.", Some("600664")),
            ("For hello, your vacation code is zero as two, nine, nine, five reached with hello there. Okay, code is there. Seven, nine, nine, five.", Some("072995")),
            // Readings that do not fit one code, or a code that could be two, give none.
            ("Chat with hello, universal code is full. Seven, six, zero one. We chat to hello, thick code is four, three secs zero one.", None),
            ("Chat for hello. Your verification code is sick. One, two, zero, eight, three. Chat. Hello, this fiction code is five, six, one, zero, eight.", None),
            ("Chat with hello. Your versa code is eight, zero, three, four, six, zero, three. Chat the hello, this okay. Code is eight, zero, four, six, zero.", None),
        ] {
            assert_eq!(detect_voice_app(text).as_deref(), Some("WeChat"), "{text}");
            assert!(!is_vinted_ivr(text), "{text}");
            assert_eq!(wechat_code(text).as_deref(), code, "{text}");
        }
        // A reading two digits short does not complete one that is short too.
        assert_eq!(wechat_code("Chat the hello, your vertical code is thirty eight, one, eight, nine. We chat the hello. Your edication code is seven, seven, eight, eight, nine."), None);
        // Chinese WeChat readings: one lost a digit.
        assert_eq!(wechat_code("一千你好，你的验证码是44523。一千。你好，你的验证码是44502。").as_deref(), Some("445023"));
        assert_eq!(wechat_code("哎，你好，你的验证码是328567。你好，你的验证码是32857。").as_deref(), Some("328567"));
        assert_eq!(wechat_code("你好，你的验证码是242667。你好，你的验证码是242668。"), None);
        assert_eq!(wechat_code("你好，你的验证码是82345V你好，你的验证码是82345。"), None);
        // Vinted still reads its 4 digits.
        assert!(is_vinted_ivr("Please enter your inactivation code, eight, four, seven, eight, I repeat."));
    }

    /// UK 01-01: two spoken digits heard as one number ("seven, three" as "seventy three").
    #[test]
    fn english_wechat_tens_words_are_two_digits() {
        for (text, code) in [
            ("What, hello, your versa code is seventy three, one, six, three. Chat with hello, your vacation code is seven, seven, three, one, six.", "773163"),
            ("The hello, your versa code is nine, eight, three, five, three, rha. Hello, lisa. Code is nine, two, eighty five, three.", "928353"),
            ("The hello, your verification code is nine or eight, seven, two, two. Chat. The hello, your variation code is nine, four, eight, seventy two.", "948722"),
            ("Chat the hello, universal code is sixty, three, eight, nine, three. Chat the hello, you can code is six, three, seven, eight, nine.", "637893"),
        ] {
            assert_eq!(wechat_code(text).as_deref(), Some(code), "{text}");
        }
    }

    /// UK 01-01 05:38 COM23: "six, zero, three, four, nine" and "six, three, zero, four, nine" fit
    /// 603049 and 630349 alike; a second recognition's readings decide.
    #[test]
    fn wechat_readings_of_a_second_recognition_vote() {
        let first = "At the hello, your vacation code is six, zero, three, four, nine. We chat the hello. Your diction code is six, three, zero, four, nine.";
        assert_eq!(wechat_code(first), None);
        let again = "At the hello, your verification code is six, zero, three, zero, four, nine. We chat the hello. Your code is six, zero, three, zero, four nine.";
        assert_eq!(wechat_code_from(&[first, again]).as_deref(), Some("603049"));
        // A second recognition as split as the first settles nothing.
        let split = "At the hello, your code is six, zero, three, four, nine. We chat the hello. Your code is six, three, zero, four, nine.";
        assert_eq!(wechat_code_from(&[first, split]), None);
        // One reading of the second recognition wrong: the other three still agree.
        let one_off = "At the hello, your code is six, zero, three, zero, four, nine. We chat the hello. Your code is one, two, three.";
        assert_eq!(wechat_code_from(&[first, one_off]).as_deref(), Some("603049"));
        assert_eq!(wechat_code_from(&["您的验证码为603049", "您的验证码为603049"]), None);
    }

    /// Local test 01-01: the English-model project (WeChat AppKey) on four UK WeChat prompts.
    #[test]
    fn english_model_wechat_readings_settle_the_code() {
        for (text, code) in [
            ("Hello, your verification code is eight two zero six six WeChat. The Hello, your vacation code is eight one two zero six six.", "812066"),
            ("WeChat, the hello. Your verification code is a nine zero eight five nine WeChat. The Hello. Your verification code is four nine zero eight five nine.", "490859"),
            ("At the hello, your verification code is three six nine one zero. WeChat Hello verification code is three four six nine one zero.", "346910"),
            ("At the hello, your verification code is five zero seven eight two one WeChat. The Hello verification code is five zero then eight two one.", "507821"),
        ] {
            assert_eq!(wechat_reading_code(text).as_deref(), Some(code), "{text}");
        }
    }

    /// UK 12-31 16:58 COM38: the full reading was taken while the cut one disagreed with it.
    #[test]
    fn whatsapp_partial_reading_that_disagrees_is_noticed() {
        assert!(partial_reading_contradicts("2、您的验证码为950570，您的验证码为95557。", "950570"));
        assert!(partial_reading_contradicts("72，您的验证码为852635，您的验证码为25263。", "852635"));
        assert!(!partial_reading_contradicts("你们的验证码为295396，您的验证码为29539。", "295396"));
        assert!(!partial_reading_contradicts("您的验证码为41615。您的验证码为441615。", "441615"));
        assert!(!partial_reading_contradicts("您的验证码为883720。您的验证码为883720。", "883720"));
        assert_eq!(agreed_full_readings("您的验证码为950570，您的验证码为950570。", 6).as_deref(), Some("950570"));
        assert_eq!(agreed_full_readings("您的验证码为950570，您的验证码为955570。", 6), None);
        assert_eq!(agreed_full_readings("您的验证码为950570。", 6), None);
    }

    /// Replays UK WeChat prompts: WECHAT_PROMPTS=<state\tfinal\tprompt per line> cargo test -- --ignored --nocapture
    #[test]
    #[ignore]
    fn replay_wechat_prompts() {
        let Ok(path) = std::env::var("WECHAT_PROMPTS") else { return };
        let mut counts = std::collections::BTreeMap::new();
        for line in std::fs::read_to_string(path).unwrap().lines() {
            let mut parts = line.splitn(3, '\t');
            let (state, old, prompt) = (parts.next().unwrap(), parts.next().unwrap(), parts.next().unwrap_or(""));
            let new = wechat_code(prompt);
            let key = format!("old {} {} -> new {}", state, if old == "None" { "none".into() } else { format!("len{}", old.len()) },
                match &new { Some(code) if code == old => "same", Some(_) => "other 6-digit", None => "none" });
            *counts.entry(key).or_insert(0) += 1;
            if new.as_deref().is_some_and(|code| code != old) {
                println!("{old} -> {:?} | {prompt}", new);
            }
        }
        for (key, count) in counts {
            println!("{count:5} {key}");
        }
    }

    /// English-model readings of saved prompts: ENGLISH_SAMPLES=<id\topus text\twav text per line> cargo test -- --ignored --nocapture
    #[test]
    #[ignore]
    fn replay_english_samples() {
        let Ok(path) = std::env::var("ENGLISH_SAMPLES") else { return };
        for line in std::fs::read_to_string(path).unwrap().lines() {
            let mut parts = line.splitn(3, '\t');
            let (id, opus, wav) = (parts.next().unwrap(), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            println!("{id} first {:?} voted {:?}", wechat_code(opus), wechat_code_from(&[opus, wav]));
        }
    }

    #[test]
    fn whatsapp_press_heard_as_c_after_the_code_word() {
        for (prompt, key) in [
            ("证码CI4，荣耀今天wep证码CI4。", '4'),
            ("验码C20主要运销网验证码起20。", '0'),
            ("九要接收up码C9。", '9'),
            ("Up验证码C29荣耀up验证码C29。", '9'),
            ("In mc 29除外是internet 29。", '9'),
        ] {
            assert_eq!(parse_voice_prompt(prompt, CODE_LENGTH).unwrap(), VoicePrompt::PressDigit(key), "{}", prompt);
        }
    }

    #[test]
    fn viber_reads_the_code_and_its_repeat() {
        let prompt = "Please enter your interactivity code six six zero, seven five two. I repeat, six six zero, seven five two.";
        assert_eq!(parse_voice_prompt(prompt, 6).unwrap(), VoicePrompt::DirectOtp("660752".into()));
        // UK 19:06: a 4-digit code read twice; a 6-digit guess must not glue the readings together.
        let prompt = "Please enter your index tivy code five, eight, two, one by repeat, five, eight, two, one, valid the next two minutes.";
        assert_eq!(parse_voice_prompt(prompt, 6).unwrap(), VoicePrompt::DirectOtp("5821".into()));
    }

    #[test]
    fn uk_whatsapp_prompts_with_misheard_press() {
        for (prompt, key) in [
            ("Whats internet 27娱乐之声。Whats inc 27。", '7'),
            ("WhatsApp验证码是27，荣耀今生whats app c27。", '7'),
            ("Whats internet 24，除了接收whats app mp。", '4'),
            ("What's apin ma水岸四主要接收wifi up in ma水岸4。", '4'),
            ("WhatsApp验证码，八荣耀接收whats app证码8。", '8'),
            ("Whats up in 4主要机身，whats app t4。", '4'),
            ("Interact c29娱乐之声，wifi app c29。", '9'),
        ] {
            assert_eq!(parse_voice_prompt(prompt, 6).unwrap(), VoicePrompt::PressDigit(key), "{}", prompt);
        }
        assert!(misheard_whatsapp_key("Whats 27, whats 24").is_none());
        assert!(misheard_whatsapp_key("Your code 27").is_none());
        assert!(misheard_whatsapp_key("Whats app 8用车。Whats app.").is_none());
        assert!(misheard_whatsapp_key("Whats app 8，whats app 3。").is_none());
        // UK 12-15/16: 按 heard, then "20"; pressing 0 made the IVR hang up.
        for prompt in ["WhatsApp验证码，请按20 whats app证码，请按。", "WhatsApp验证码请按20万，就说。", "WhatsApp验证码请按20。"] {
            assert!(parse_voice_prompt(prompt, 6).is_err(), "{}", prompt);
        }
    }

    #[test]
    fn uncertain_press_reading_counts_when_a_clean_one_agrees() {
        assert_eq!(parse_voice_prompt("WhatsApp验证码请按4，3 whats app证码请按4。", 6).unwrap(), VoicePrompt::PressDigit('4'));
        assert!(parse_voice_prompt("WhatsApp验证码请按4，3 whats app证码请按5。", 6).is_err());
        assert!(parse_voice_prompt("WhatsApp验证码请按4，3。", 6).is_err());
    }

    #[test]
    fn uk_vinted_ivr_first_reading_wins() {
        for (text, code) in [
            ("Please enter organ activation code four, four, six, five, I repeat, four, six, five, one of the next two minutes.", Some("4465")),
            ("Please send your interactivity code six, nine, four, nine. I repeat, six, nine, nine, one of the next two minutes.", Some("6949")),
            ("Please send me your indecent vs code, one six one six ap at one six six value next two.", Some("1616")),
            ("Please enter the accent val code, one, six, one six, I repeat, one, six, six, five, the next.", Some("1616")),
            ("Clear entire interactivity code for one, one one, I repeat for one, one, one valued the next two minutes.", Some("4111")),
            ("Please enter your inactivation code zero nine four six, I repeat, zero, nine, four, six, seven, nine, minutes.", Some("0946")),
            ("Please send me your interactivity code six, two, five. I repeat, six, two, five, one, the next two.", Some("6251")),
            ("Please enter your inactivation code for one, five eight. I repeat, four, one, five, eight, five, the next.", Some("4158")),
            ("Please enter your inactivation code, eight, four, seven, eight, I repeat.", Some("8478")),
            ("Please send me your inactivation code seven, eight, five. I repeat, seven, eight, five, valid the next two.", None),
            // UK afternoon: the first digit heard as a word or lost in one reading.
            ("Please send the organ the activation code x seven, eight, five, and repeat x seven, eight, five events the next two minutes.", Some("6785")),
            ("Please send you a interactivity code or six one seven, I repeat, for six one, seven, valid next two minutes.", Some("4617")),
            ("Please enter inactivation code, the eight, five, one, I repeat, eight, five and valid the next two minutes.", Some("3851")),
            ("Please enter interactive tivo code eight, five one, I repeat three, eight, five and valid. The max s. Two minutes.", Some("3851")),
            ("Please send your interactivity code in six, eight, zero, a repeat, nine, six, eight, zero, seven, the next two minutes.", Some("9680")),
            ("Please send your interactivity code and five, three, two. I repeat, five, three, valid the next two minutes.", None),
        ] {
            assert_eq!(vinted_code(text).as_deref(), code, "{}", text);
        }
        assert!(is_vinted_ivr("Please send your interactivity code six, nine, four, nine."));
        assert!(is_vinted_ivr("Please enter the accent val code, one, six"));
        assert_eq!(detect_voice_app("Please enter your inactivation code, eight, four, seven, eight").as_deref(), Some("Vinted"));
        assert!(!is_vinted_ivr("要接收WhatsApp验证码，请按一"));
        // UK: Dola / other IVRs.
        assert!(!is_vinted_ivr("Verification code zero three eight, eight, two."));
        assert!(!is_vinted_ivr("Their application code zero of three, two, eight, nine."));
        assert!(!is_vinted_ivr("Your confirmation code is four, six, three."));
        assert!(is_vinted_ivr("Please enter organ activation code four, four, six, five"));
    }

    #[test]
    fn whatsapp_chinese_code_is_only_read_after_yanzhengma_wei() {
        for (text, code) in [
            ("您的验证码为135540。您的验证码为。", "135540"),
            ("一、您的验证码为312078，您的验证码为三。", "312078"),
            ("S mac, 您的验证码为634385 ，您的验证码为634。", "634385"),
            ("您的验证码为781920。您的验证码为7819。", "781920"),
            ("2、您的验证码为742271。您的验证码为742271。", "742271"),
            ("验证您的验证码为6197760619。 776。", "619776"),
        ] {
            assert_eq!(key_call_code(text, 6).unwrap(), code, "{text}");
        }
        // UK 2026-12-10: a fixed English clip over the middle digits must never become the code.
        for text in [
            "您的验证码为7 novation total three，three, three one, seven thousand 4227。您的月。",
            "2、您的验证码为401 verification code in three，three, three one seven five 231，您的验证码。",
            "72，您的验证码为66，vivo code is three, three, three one, seven thousand 7782。您的业。",
            "哎，您的验证码为233，verification code is three, three, three, one, seven, five。您的验证码。",
            "您的验证码为135540。您的验证码为135541。",
            "您的验证码为6197761234。",
        ] {
            assert!(key_call_code(text, 6).is_err(), "{text}");
        }
        assert_eq!(key_call_code("Your WhatsApp code is 1 2 3 4 5 6.", 6).unwrap(), "123456");
        assert_eq!(english_number_words("您的验证码为233，verification code is three, three, one seven thousand 02"), 5);
        assert_eq!(english_number_words("您的验证码为135540。"), 0);
    }

    #[test]
    fn disagreeing_readings_are_settled_only_by_an_agreeing_second_recognition() {
        let first = "验证您的验证码为198037，您的验证码为158037。";
        assert_eq!(settle_disagreement(first, "您的验证码为158037，您的验证码为158037。", 6).as_deref(), Some("158037"));
        // One reading only, a third code, or a split second recognition settle nothing.
        assert_eq!(settle_disagreement(first, "您的验证码为158037。", 6), None);
        assert_eq!(settle_disagreement(first, "您的验证码为138037，您的验证码为138037。", 6), None);
        assert_eq!(settle_disagreement(first, "您的验证码为158037，您的验证码为198037。", 6), None);
        assert_eq!(settle_disagreement("您的验证码为158037。", "您的验证码为158037，您的验证码为158037。", 6), None);
    }

    #[test]
    fn joined_code_needs_a_sound_for_every_digit() {
        for (first, repeat, code) in [
            ("验证码，您的验证码为1402。", "六是您的验证码为14。", "140264"),
            ("嗯，您的验证码为13199是您的验证码为131。", "讲讲是。", "131994"),
            ("您的验证码为556啊您的验证码为55。", "9929。", "556929"),
            ("2、您的验证码为127123，您的验证码为127128。", "3。", "127123"),
            ("您的验证码为43007。", "5、您的验证码为43007。", "430075"),
        ] {
            assert!(joined_code_supported(first, repeat, code), "{first} + {repeat}");
        }
        // UK 12-15 COM124: one digit was lost between the recordings and 821818 was a wrong code.
        assert!(!joined_code_supported("请按您的验证码为8218。", "8、您的验证码为821。", "821818"));
        assert!(!joined_code_supported("验证码，您的验证码为449。", "87，您的验证码为四。", "449287"));
        assert!(!joined_code_supported("您的验证码为4560。", "47，您的验证码为？", "456147"));
    }

    #[test]
    fn speech_segments_are_the_gaps_between_silences() {
        let log = "  Duration: 00:00:11.03, start: 0.000000, bitrate: 8 kb/s\n\
            [silencedetect @ 0x1] silence_start: 2.17\n[silencedetect @ 0x1] silence_end: 2.47 | silence_duration: 0.3\n\
            [silencedetect @ 0x1] silence_start: 9.23\n[silencedetect @ 0x1] silence_end: 9.84 | silence_duration: 0.61\n";
        assert_eq!(parse_speech_segments(log), vec![(0.0, 2.17), (2.47, 9.23), (9.84, 11.03)]);
    }

    #[test]
    fn uk_whatsapp_prompts_name_the_key() {
        for (prompt, key) in [
            ("Whats验证码，请按七荣耀接收。Whats up验证码请按7。", '7'),
            ("Whats app验码，请按4主要接收。Whats app请按4。", '4'),
            ("Whats up, 验证码请按零主要接收。Whats up验证码请按0。", '0'),
            ("Whats验证码请按啊，听说whats app请按啊。", '8'),
            ("Whats app验证码，请按啊接收。Whats app验证码请按啊。", '8'),
            ("WhatsApp验证码提案8 whats app证码提案8。", '8'),
            // UK 12-13: punctuation between 请按 and the key, "按第一", the key heard twice.
            ("这是whaup in my提案。8。", '8'),
            ("接收whats app码提案。八要接收whats app ma水岸。", '8'),
            ("Up验证码请按第一输入，whats up验证码请按。", '1'),
            ("口验证码请按11。", '1'),
        ] {
            assert_eq!(parse_voice_prompt(prompt, 6).unwrap(), VoicePrompt::PressDigit(key), "{}", prompt);
        }
    }

    #[test]
    fn voice_otp_recognises_the_instructions_heard_in_the_user_prompt_clip() {
        // Aliyun results for the first 4-5 s of a real WhatsApp prompt.
        for text in ["接收wifi验证码按一。", "接收whaup验证码，按一主客。", "接收whaup验证码，按一点要支收。"] {
            assert_eq!(parse_voice_prompt(text, 6).unwrap(), VoicePrompt::PressDigit('1'), "{text}");
        }
        assert!(parse_voice_prompt("就是wifi up验证码。", 6).is_err());
    }

    #[test]
    fn voice_otp_rejects_ambiguous_or_guessed_dtmf() {
        for prompt in ["Press five or press six.", "Press five or six.", "请按五或六", "Press 56.", "Press 5 6.", "Press five six.", "请按\"9\"。请按\"6\"。", "Press star.", "Please wait.", "六傑廷 摩托艾驗證嗎請按九六傑廷"] {
            assert!(parse_voice_prompt(prompt, 6).is_err(), "unexpected instruction: {prompt}");
        }
    }

    #[test]
    fn voice_otp_preserves_leading_zeroes_and_spoken_digits() {
        for transcript in ["Your code is 005861.", "Your code is zero zero five eight six one.", "验证码是零零五八六一"] {
            assert_eq!(extract_voice_otp(transcript, 6).unwrap(), "005861");
        }
        assert_eq!(parse_voice_prompt("Your code is 58861.", 5).unwrap(), VoicePrompt::DirectOtp("58861".into()));
    }

    #[test]
    fn voice_otp_accepts_a_full_code_followed_by_its_repeat() {
        for transcript in ["557 632557", "557632 557632", "557632557632", "Your code is 557632. 557632."] {
            assert_eq!(extract_voice_otp(transcript, 6).unwrap(), "557632", "transcript: {transcript}");
        }
        for transcript in ["557632558", "557 632 991", "557632 123456"] {
            assert!(extract_voice_otp(transcript, 6).is_err(), "unexpected code: {transcript}");
        }
    }

    #[test]
    fn voice_otp_does_not_join_unrelated_groups_or_truncate_codes() {
        for transcript in ["Your code is 123. Another number is 456.", "Codes 123456 and 654321.", "Your code is 1234567.", "Silence."] {
            assert!(extract_voice_otp(transcript, 6).is_err(), "unexpected code: {transcript}");
        }
    }
}
