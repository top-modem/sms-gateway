use std::future::Future;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tokio::sync::oneshot;
use tokio::time::Instant;

use super::core::Modem;
use super::manager::TranscribeConfig;
use crate::api::{sse_manager::CallEvent, SseManager};
use crate::db::Call;
use crate::transcribe::{VoiceOtpProgress, VoiceOtpSettings, VoicePrompt, CODE_LENGTH};

#[derive(Debug)]
struct VoiceCancelled;

impl std::fmt::Display for VoiceCancelled {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Incoming call ended or was cancelled")
    }
}

impl std::error::Error for VoiceCancelled {}

#[derive(Debug)]
struct RemoteCallEnded;

impl std::fmt::Display for RemoteCallEnded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Remote call ended")
    }
}

impl std::error::Error for RemoteCallEnded {}

struct VoiceCancellation {
    remote: Option<oneshot::Receiver<()>>,
    user: oneshot::Receiver<()>,
}

impl VoiceCancellation {
    #[cfg(test)]
    fn for_test(remote: oneshot::Receiver<()>) -> (oneshot::Sender<()>, Self) {
        let (sender, user) = oneshot::channel();
        (sender, Self { remote: Some(remote), user })
    }
}

trait CallIo: Sync {
    fn active(&self) -> impl Future<Output = Result<()>> + Send;
    fn prepare_audio(&self) -> impl Future<Output = Result<()>> + Send;
    fn record(&self, filename: &str) -> impl Future<Output = Result<()>> + Send;
    fn stop(&self) -> impl Future<Output = Result<()>> + Send;
    fn download(&self, filename: &str) -> impl Future<Output = Result<Vec<u8>>> + Send;
    fn delete(&self, filename: &str) -> impl Future<Output = ()> + Send;
    fn transcribe(&self, audio: &[u8], priority: crate::aliyun_asr::Priority) -> impl Future<Output = Result<String>> + Send;
    /// A second recognition of the same audio sent as WAV.
    fn transcribe_wav(&self, audio: &[u8]) -> impl Future<Output = Result<String>> + Send;
    /// A second recognition with English digit words boosted (English WeChat IVR).
    fn transcribe_english_digits(&self, audio: &[u8]) -> impl Future<Output = Result<String>> + Send;
    /// The English-model recognition (WeChat AppKey); `None` when no such AppKey is set.
    fn transcribe_english(&self, audio: &[u8], wav: bool) -> impl Future<Output = Result<Option<String>>> + Send;
    fn save_audio(&self, audio: &[u8], prompt: bool) -> impl Future<Output = Result<()>> + Send;
    fn progress(&self, progress: &VoiceOtpProgress) -> impl Future<Output = Result<()>> + Send;
    fn dtmf(&self, digit: char) -> impl Future<Output = Result<()>> + Send;
    fn hangup(&self) -> impl Future<Output = Result<()>> + Send;
    fn finish_remote_recording(&self) -> impl Future<Output = Result<()>> + Send;
    /// Call list, radio and concurrent voice calls, for the trace.
    fn diagnostics(&self) -> impl Future<Output = String> + Send;
    /// Speech parts of a recording, for the trace.
    fn speech(&self, audio: &[u8]) -> impl Future<Output = Option<String>> + Send;
}

/// Ports with a voice flow running: port -> (call id, start).
fn running_voice_calls() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, (String, std::time::Instant)>> {
    static CALLS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, (String, std::time::Instant)>>> =
        std::sync::LazyLock::new(Default::default);
    CALLS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn compact_reply(reply: &str) -> String {
    reply.split("\r\n").map(str::trim).filter(|line| !line.is_empty() && *line != "OK").collect::<Vec<_>>().join(" ")
}

fn mark(progress: &mut VoiceOtpProgress, since: Instant, event: impl std::fmt::Display) {
    progress.trace.push(format!("{:.1}s {}", since.elapsed().as_secs_f32(), event));
}

struct LocalCall {
    modem: Arc<Modem>,
    call_id: String,
    sim_id: String,
    config: Arc<TranscribeConfig>,
    sse: Arc<SseManager>,
    started: std::time::Instant,
}

impl CallIo for LocalCall {
    async fn prepare_audio(&self) -> Result<()> {
        if let Err(error) = self.modem.quiet_voice_microphone(&self.call_id, &self.sim_id).await {
            log::warn!("[Voice {}] could not quiet the uplink microphone: {}", self.modem.com_port, error);
        }
        Ok(())
    }

    async fn active(&self) -> Result<()> {
        if self.modem.inbound_call_id.lock().await.as_deref() != Some(self.call_id.as_str())
            || self.modem.sim_id.read().await.as_deref() != Some(self.sim_id.as_str())
            || !self.modem.inbound_call_answered.load(Ordering::SeqCst)
        {
            bail!("The incoming call ended or its SIM identity changed");
        }
        Ok(())
    }

    async fn record(&self, filename: &str) -> Result<()> {
        self.modem.voice_call_command(&self.call_id, &self.sim_id,
            &format!("AT+QAUDRD=1,\"{}\",3,1\r\n", filename), false).await?;
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        self.modem.voice_call_command(&self.call_id, &self.sim_id, "AT+QAUDRD=0\r\n", false).await?;
        Ok(())
    }

    async fn download(&self, filename: &str) -> Result<Vec<u8>> {
        let audio = self.modem.download_file(filename).await?;
        if !(audio.starts_with(b"#!AMR\n") || audio.starts_with(b"#!AMR-WB\n")) || audio.len() < 12 {
            bail!("The modem returned an empty or invalid AMR recording");
        }
        Ok(audio)
    }

    async fn delete(&self, filename: &str) {
        let _ = self.modem.send_command(&format!("AT+QFDEL=\"{}\"\r\n", filename)).await;
    }

    async fn transcribe(&self, audio: &[u8], priority: crate::aliyun_asr::Priority) -> Result<String> {
        let started = std::time::Instant::now();
        let text = crate::aliyun_asr::transcribe(audio, &self.config.ffmpeg_exe, priority).await?;
        log::info!("[Voice {}] Aliyun recognition took {} ms for {} bytes: {:?}",
            self.modem.com_port, started.elapsed().as_millis(), audio.len(), text);
        Ok(crate::transcribe::normalize_voice_brand(&text))
    }

    async fn transcribe_wav(&self, audio: &[u8]) -> Result<String> {
        let started = std::time::Instant::now();
        let text = crate::aliyun_asr::transcribe_wav(audio, &self.config.ffmpeg_exe, crate::aliyun_asr::Priority::Urgent).await?;
        log::info!("[Voice {}] Aliyun WAV recognition took {} ms for {} bytes: {:?}",
            self.modem.com_port, started.elapsed().as_millis(), audio.len(), text);
        Ok(crate::transcribe::normalize_voice_brand(&text))
    }

    async fn transcribe_english_digits(&self, audio: &[u8]) -> Result<String> {
        let started = std::time::Instant::now();
        let text = crate::aliyun_asr::transcribe_english_digits(audio, &self.config.ffmpeg_exe, crate::aliyun_asr::Priority::Urgent).await?;
        log::info!("[Voice {}] Aliyun English-digit recognition took {} ms for {} bytes: {:?}",
            self.modem.com_port, started.elapsed().as_millis(), audio.len(), text);
        Ok(text)
    }

    async fn transcribe_english(&self, audio: &[u8], wav: bool) -> Result<Option<String>> {
        let started = std::time::Instant::now();
        let text = crate::aliyun_asr::transcribe_english(audio, &self.config.ffmpeg_exe, crate::aliyun_asr::Priority::Urgent, wav).await?;
        if let Some(text) = &text {
            log::info!("[Voice {}] Aliyun English-model recognition took {} ms for {} bytes: {:?}",
                self.modem.com_port, started.elapsed().as_millis(), audio.len(), text);
        }
        Ok(text.map(|text| crate::transcribe::normalize_voice_brand(&text)))
    }

    async fn save_audio(&self, audio: &[u8], prompt: bool) -> Result<()> {
        let saved = if prompt { Call::save_prompt_recording(&self.call_id, audio).await }
            else { Call::save_recording(&self.call_id, audio).await };
        // UK 12-30: "database is locked" here ended calls whose code was still being read.
        if let Err(error) = saved {
            log::warn!("[Voice {}] call={} recording not saved: {:#}", self.modem.com_port, self.call_id, error);
        }
        Ok(())
    }

    async fn progress(&self, progress: &VoiceOtpProgress) -> Result<()> {
        if let Err(error) = Call::save_voice_otp(&self.call_id, progress).await {
            log::warn!("[Voice {}] call={} progress not saved: {:#}", self.modem.com_port, self.call_id, error);
        }
        if progress.state == "completed" {
            if let Some(text) = progress.code_transcript.as_deref().or(progress.prompt_transcript.as_deref()) {
                if let Err(error) = Call::save_transcript(&self.call_id, text).await {
                    log::warn!("[Voice {}] call={} transcript not saved: {:#}", self.modem.com_port, self.call_id, error);
                }
            }
        }
        log::info!(
            "[Voice {}] call={} t={}ms state={} readings={:?} comparison={:?} dtmf={:?} otp={:?} prompt={:?} code={:?} error={:?}",
            self.modem.com_port, self.call_id, self.started.elapsed().as_millis(), progress.state,
            progress.prompt_readings, progress.prompt_comparison, progress.dtmf, progress.otp,
            progress.prompt_transcript, progress.code_transcript, progress.error,
        );
        self.sse.send_call_event(CallEvent {
            event_type: "voice_otp_progress".into(), sim_id: self.sim_id.clone(),
            call_id: self.call_id.clone(), phone: None, direction: "inbound".into(),
        });
        Ok(())
    }

    async fn dtmf(&self, digit: char) -> Result<()> {
        self.modem.send_voice_dtmf(&self.call_id, &self.sim_id, digit).await?;
        Ok(())
    }

    async fn hangup(&self) -> Result<()> {
        self.modem.voice_otp_finishing.store(true, Ordering::SeqCst);
        if let Err(error) = self.modem.voice_call_command(&self.call_id, &self.sim_id, "ATH\r\n", false).await {
            self.modem.voice_otp_finishing.store(false, Ordering::SeqCst);
            return Err(error.into());
        }
        self.modem.inject_urc(&format!("VOICE_OTP_END:{}", self.call_id));
        Ok(())
    }

    async fn finish_remote_recording(&self) -> Result<()> {
        self.modem.stop_ended_voice_recording(&self.call_id, &self.sim_id).await?;
        self.modem.voice_otp_finishing.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn diagnostics(&self) -> String {
        let mut parts = Vec::new();
        for command in ["AT+CLCC\r\n", "AT+QNWINFO\r\n", "AT+CSQ\r\n", "AT+QCFG=\"ims\"\r\n"] {
            match self.modem.voice_call_query(&self.call_id, &self.sim_id, command).await {
                Ok(reply) => parts.push(compact_reply(&reply)),
                Err(error) => parts.push(format!("{} failed: {}", command.trim(), error)),
            }
        }
        let others: Vec<String> = running_voice_calls().iter()
            .filter(|(port, _)| **port != self.modem.com_port)
            .map(|(port, (_, started))| format!("{}+{}s", port, started.elapsed().as_secs()))
            .collect();
        parts.push(format!("other voice calls: [{}]", others.join(",")));
        parts.join(" | ")
    }

    async fn speech(&self, audio: &[u8]) -> Option<String> {
        let segments = crate::transcribe::speech_segments(audio, &self.config.ffmpeg_exe).await.ok()?;
        Some(segments.iter().map(|(from, to)| format!("{:.1}-{:.1}", from, to)).collect::<Vec<_>>().join(" "))
    }
}

async fn cancellable<Output>(
    future: impl Future<Output = Result<Output>>,
    cancel: &mut VoiceCancellation,
    deadline: Instant,
) -> Result<Output> {
    if Instant::now() >= deadline { bail!("Voice-flow deadline exceeded"); }
    tokio::select! {
        biased;
        _ = &mut cancel.user => Err(VoiceCancelled.into()),
        _ = async {
            if let Some(receiver) = cancel.remote.as_mut() { let _ = receiver.await; }
            else { std::future::pending::<()>().await; }
        } => {
            cancel.remote = None;
            Err(RemoteCallEnded.into())
        },
        result = tokio::time::timeout_at(deadline, future) => result.context("Voice-flow deadline exceeded")?,
    }
}

async fn state(io: &impl CallIo, progress: &mut VoiceOtpProgress, value: &str) -> Result<()> {
    progress.state = value.into();
    io.progress(progress).await
}

/// Like `cancellable`, but the caller hanging up does not abort it: work on audio
/// that is already recorded must still finish after the call ends.
async fn survives_hangup<Output>(
    future: impl Future<Output = Result<Output>>,
    cancel: &mut VoiceCancellation,
    deadline: Instant,
) -> Result<Output> {
    if Instant::now() >= deadline { bail!("Voice-flow deadline exceeded"); }
    tokio::select! {
        biased;
        _ = &mut cancel.user => Err(VoiceCancelled.into()),
        result = tokio::time::timeout_at(deadline, future) => result.context("Voice-flow deadline exceeded")?,
    }
}

/// The IVR hangs up about 15 s after answering when no key is pressed (UK mobile-number callers:
/// about 10 s). Its first instruction lasts 4–5 s ("要接收WhatsApp验证码，请按一"; 4.5 s cut it
/// before the digit), so it is recognised on its own before later slices.
const FIRST_PROMPT_SEGMENT: Duration = Duration::from_millis(5000);
const PROMPT_SEGMENT: Duration = Duration::from_secs(3);
/// Next slice when the last one ended on "请按" before the digit: some IVRs hang up about 10 s
/// after answering (UK 08:57: key 1 sent at 10.1 s, hang-up 0.5 s later).
const CUT_KEY_SEGMENT: Duration = Duration::from_millis(1500);
/// Longest wait for an IVR that reads its code and its repeat (Viber hung up after 18 s).
const SPOKEN_CODE_LISTEN: Duration = Duration::from_secs(25);

fn prompt_segment_file(prompt_file: &str, index: usize) -> String {
    if index == 0 { return prompt_file.to_string(); }
    let stem = prompt_file.strip_suffix(".amr").unwrap_or(prompt_file);
    format!("{}_{}.amr", stem, index)
}

/// Joins AMR recordings by dropping the repeated file header of later slices.
fn append_amr(all: &mut Vec<u8>, slice: &[u8]) {
    let header: &[u8] = if slice.starts_with(b"#!AMR-WB\n") { b"#!AMR-WB\n" } else { b"#!AMR\n" };
    if all.is_empty() {
        all.extend_from_slice(slice);
    } else if all.starts_with(header) && slice.starts_with(header) {
        all.extend_from_slice(&slice[header.len()..]);
    } else {
        *all = slice.to_vec();
    }
}

fn record_prompt_readings(progress: &mut VoiceOtpProgress, text: &str) {
    progress.prompt_transcript = Some(text.to_string());
    progress.app = crate::transcribe::detect_voice_app(text);
    progress.prompt_readings = crate::transcribe::voice_prompt_readings(text).unwrap_or_default();
    progress.prompt_comparison = Some(match progress.prompt_readings.len() {
        0 => "incomplete",
        _ if progress.prompt_readings.iter().any(|digit| *digit != progress.prompt_readings[0]) => "conflicting",
        1 => "single",
        _ => "matched",
    }.into());
}

async fn run(
    io: &impl CallIo,
    settings: &VoiceOtpSettings,
    progress: &mut VoiceOtpProgress,
    cancel: &mut VoiceCancellation,
    prompt_file: &str,
    code_file: &str,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(settings.deadline_seconds);
    cancellable(async { Ok(()) }, cancel, deadline).await?;
    io.active().await?;
    io.prepare_audio().await?;
    state(io, progress, "recording_prompt").await?;
    let answered = Instant::now();
    let mut listen_until = answered + Duration::from_secs(settings.prompt_seconds);
    let mut segment_index = 0;
    let mut segment = prompt_segment_file(prompt_file, 0);
    let mut segment_started = Instant::now();
    io.record(&segment).await?;
    let mut prompt_audio = Vec::new();
    let mut remote_ended = false;
    let mut early_digit = None;
    let mut next_slice = PROMPT_SEGMENT;
    loop {
        let slice = if segment_index == 0 { FIRST_PROMPT_SEGMENT } else { next_slice };
        let wait = (segment_started + slice).min(listen_until).saturating_duration_since(Instant::now());
        match cancellable(async { tokio::time::sleep(wait).await; Ok(()) }, cancel, deadline).await {
            Ok(()) => io.stop().await?,
            Err(error) if error.is::<RemoteCallEnded>() => {
                remote_ended = true;
                io.finish_remote_recording().await?;
            }
            Err(error) => return Err(error),
        }
        let finished = segment.clone();
        let mut last = remote_ended || Instant::now() >= listen_until;
        if !last {
            // Keep listening while the finished slice is recognised.
            let next = prompt_segment_file(prompt_file, segment_index + 1);
            match io.record(&next).await {
                Ok(()) => {
                    segment_index += 1;
                    segment = next;
                    segment_started = Instant::now();
                }
                Err(error) => {
                    if io.active().await.is_ok() { return Err(error); }
                    remote_ended = true;
                    last = true;
                }
            }
        }
        if last { state(io, progress, "downloading_prompt").await?; }
        match io.download(&finished).await {
            Ok(audio) => append_amr(&mut prompt_audio, &audio),
            Err(error) if last && prompt_audio.is_empty() => return Err(error),
            Err(error) => log::warn!("Voice prompt slice {} could not be downloaded: {:#}", finished, error),
        }
        if finished != prompt_file { io.delete(&finished).await; }
        if last { break; }
        if prompt_audio.is_empty() { continue; }
        state(io, progress, "transcribing_prompt").await?;
        match survives_hangup(io.transcribe(&prompt_audio, crate::aliyun_asr::Priority::Urgent), cancel, deadline).await {
            Ok(text) => {
                if let Ok(VoicePrompt::PressDigit(digit)) = crate::transcribe::parse_voice_prompt(&text, CODE_LENGTH) {
                    record_prompt_readings(progress, &text);
                    mark(progress, answered, format_args!("key {} heard in slice {}", digit, segment_index));
                    early_digit = Some(digit);
                    break;
                }
                // An IVR that reads the code (Viber: 8 s in it was still at the 5th digit) is
                // recorded in one piece until it hangs up; key prompts are found in the first slices.
                if !asks_for_key(Some(&text)) {
                    listen_until = listen_until.max(answered + SPOKEN_CODE_LISTEN);
                }
                next_slice = if key_digit_cut_off(&text) { CUT_KEY_SEGMENT } else { PROMPT_SEGMENT };
            }
            Err(error) if error.is::<VoiceCancelled>() => return Err(error),
            Err(error) => log::warn!("Partial voice prompt recognition failed: {:#}", error),
        }
        state(io, progress, "recording_prompt").await?;
    }
    if early_digit.is_some() {
        // Starting the code recording also stops this slice, so a failure here is harmless.
        let _ = io.stop().await;
        io.delete(&segment).await;
    }
    io.save_audio(&prompt_audio, true).await?;
    // The Chinese model's text when the prompt was English and read again by the English model.
    let mut chinese_prompt = None;
    let instruction = if let Some(digit) = early_digit {
        state(io, progress, "checking_prompt").await?;
        Ok(VoicePrompt::PressDigit(digit))
    } else {
        state(io, progress, "transcribing_prompt").await?;
        let heard = survives_hangup(io.transcribe(&prompt_audio, crate::aliyun_asr::Priority::Urgent), cancel, deadline).await?;
        let prompt_text = match english_reading(io, &prompt_audio, &heard, cancel, deadline, progress, answered).await? {
            Some(english) => {
                chinese_prompt = Some(heard);
                english
            }
            None => heard,
        };
        record_prompt_readings(progress, &prompt_text);
        state(io, progress, "checking_prompt").await?;
        crate::transcribe::parse_voice_prompt(&prompt_text, CODE_LENGTH)
    };
    // A code-reading IVR: recognition often adds or drops a digit in one of the two readings;
    // the reading with the code length of an awaited item is the code.
    let vinted = progress.prompt_transcript.as_deref()
        .filter(|prompt| crate::transcribe::is_vinted_ivr(prompt))
        .and_then(crate::transcribe::vinted_code);
    let instruction = match (instruction, vinted) {
        (Ok(VoicePrompt::PressDigit(digit)), _) => Ok(VoicePrompt::PressDigit(digit)),
        (_, Some(code)) => Ok(VoicePrompt::DirectOtp(code)),
        (other, None) => other,
    };
    // WeChat reads its code twice and hangs up; recognition loses or changes a digit in one reading
    // or both (UK 01-01: 146 calls failed, 177 had 4, 5 or 7 digits). Unless both readings settle
    // the code, the audio is recognised again and all four readings vote.
    let prompt = progress.prompt_transcript.clone().unwrap_or_default();
    let instruction = if crate::transcribe::detect_voice_app(&prompt).as_deref() == Some("WeChat") {
        match crate::transcribe::wechat_code(&prompt) {
            Some(code) => Ok(VoicePrompt::DirectOtp(code)),
            None => {
                let english = crate::transcribe::is_english_wechat_ivr(&prompt);
                let (again, how) = if chinese_prompt.is_some() {
                    let again = survives_hangup(io.transcribe_english(&prompt_audio, true), cancel, deadline).await
                        .and_then(|text| text.context("no English-model AppKey"));
                    (again, " by the English model as WAV")
                } else if english {
                    (survives_hangup(io.transcribe_english_digits(&prompt_audio), cancel, deadline).await, " with English digits")
                } else {
                    (survives_hangup(io.transcribe_wav(&prompt_audio), cancel, deadline).await, " as WAV")
                };
                let mut texts = vec![prompt.as_str()];
                texts.extend(again.as_deref().ok());
                texts.extend(chinese_prompt.as_deref());
                let voted = (texts.len() > 1).then(|| crate::transcribe::wechat_code_from(&texts)).flatten();
                mark(progress, answered, format_args!("WeChat readings unsettled; recognised again{}: {:?} -> {:?}",
                    how, again.as_ref().map_err(|error| format!("{:#}", error)), voted));
                match voted {
                    Some(code) => Ok(VoicePrompt::DirectOtp(code)),
                    None => instruction,
                }
            }
        }
    } else {
        instruction
    };
    // A WeChat reading of another length lost or gained digits (UK 12-29: 7601 and 39385 for 6-digit codes).
    let instruction = match instruction {
        Ok(VoicePrompt::DirectOtp(code)) if code.len() != CODE_LENGTH
            && progress.prompt_transcript.as_deref().and_then(crate::transcribe::detect_voice_app).as_deref() == Some("WeChat") =>
            Err(anyhow::anyhow!("WeChat reading {} does not have {} digits", code, CODE_LENGTH)),
        other => other,
    };
    let instruction = match instruction {
        Err(error) if !asks_for_key(progress.prompt_transcript.as_deref()) => {
            let prompt = progress.prompt_transcript.clone().unwrap_or_default();
            // Once the IVR hung up, both readings are in the prompt; without a known length the
            // reading the other contains is the code (UK: 60 s waits ended in "No clear press instruction").
            let lengths = code_lengths_for(&prompt, &progress.code_lengths);
            let mut code = crate::transcribe::wechat_code(&prompt)
                .or_else(|| crate::transcribe::code_for_lengths(&prompt, &lengths))
                .or_else(|| crate::transcribe::trimmed_reading(&prompt, &lengths))
                .or_else(|| remote_ended.then(|| crate::transcribe::agreed_reading(&prompt)).flatten());
            if let Some(candidates) = crate::transcribe::disagreeing_codes(&prompt, &lengths) {
                let again = survives_hangup(io.transcribe_wav(&prompt_audio), cancel, deadline).await.ok();
                let settled = again.as_deref()
                    .and_then(|again| crate::transcribe::settled_code(again, &candidates, &lengths));
                mark(progress, answered, format_args!("readings disagree {:?}; recognised again as WAV: {:?} -> {:?}", candidates, again, settled));
                code = settled.or(code);
            }
            match code {
                Some(code) => Ok(VoicePrompt::DirectOtp(code)),
                None => Err(error),
            }
        }
        other => other,
    };
    let instruction = match instruction {
        Ok(instruction) => instruction,
        Err(error) if !remote_ended && !asks_for_key(progress.prompt_transcript.as_deref()) && io.active().await.is_ok() => {
            // Some IVRs (e.g. Viber) read the code instead of naming a key: record the repeat and read it.
            // A prompt-only fallback must have the full length: recognition drops digits (UK Viber:
            // "six six zero, seven five" for a 6-digit code).
            let prompt_digits = {
                let prompt = progress.prompt_transcript.as_deref().unwrap_or("");
                crate::transcribe::repeated_voice_otp(prompt).ok_or(()).or_else(|_| crate::transcribe::extract_voice_otp(prompt, CODE_LENGTH).map_err(|_| ()))
            };
            let code_text = async {
                state(io, progress, "recording_code").await?;
                io.record(code_file).await?;
                match cancellable(async { tokio::time::sleep(Duration::from_secs(settings.code_seconds)).await; Ok(()) }, cancel, deadline).await {
                    Ok(()) => {
                        io.stop().await?;
                        state(io, progress, "hanging_up").await?;
                        io.hangup().await?;
                    }
                    Err(error) if error.is::<RemoteCallEnded>() => io.finish_remote_recording().await?,
                    Err(error) => return Err(error),
                }
                state(io, progress, "downloading_code").await?;
                let code_audio = io.download(code_file).await?;
                io.save_audio(&code_audio, false).await?;
                state(io, progress, "transcribing_code").await?;
                let heard = survives_hangup(io.transcribe(&code_audio, crate::aliyun_asr::Priority::Urgent), cancel, deadline).await?;
                Ok(english_reading(io, &code_audio, &heard, cancel, deadline, progress, answered).await?.unwrap_or(heard))
            }.await;
            let code_text = match (code_text, prompt_digits) {
                (Ok(text), _) => text,
                (Err(error), _) if error.is::<VoiceCancelled>() => return Err(error),
                // UK Viber: the caller hung up during the repeat and the recording could not be
                // finalised, while the prompt already held the code ("six six zero, seven five").
                (Err(error), Ok(_)) => {
                    log::warn!("Voice code repeat unavailable ({:#}); using the code read in the prompt", error);
                    String::new()
                }
                (Err(error), Err(_)) => return Err(error),
            };
            progress.code_transcript = Some(code_text.clone()).filter(|text| !text.is_empty());
            let both = format!("{} {}", progress.prompt_transcript.as_deref().unwrap_or(""), code_text);
            let otp = crate::transcribe::is_vinted_ivr(&both).then(|| crate::transcribe::vinted_code(&both)).flatten()
                .or_else(|| crate::transcribe::repeated_voice_otp(&both))
                .or_else(|| crate::transcribe::code_for_lengths(&both, &code_lengths_for(&both, &progress.code_lengths)))
                .or_else(|| crate::transcribe::trimmed_reading(&both, &code_lengths_for(&both, &progress.code_lengths))).map(Ok)
                .unwrap_or_else(|| crate::transcribe::extract_voice_otp(&code_text, CODE_LENGTH))
                .or_else(|_| crate::transcribe::extract_voice_otp(&both, CODE_LENGTH))
                .or_else(|error| if code_text.is_empty() { Err(error) } else { spoken_code(&code_text, CODE_LENGTH) })
                .with_context(|| format!("No press instruction ({}) and no spoken code", error))?;
            progress.app = crate::transcribe::detect_voice_app(&both);
            progress.otp = Some(otp);
            return state(io, progress, "completed").await;
        }
        Err(error) => {
            let reason = format!("No clear press instruction: {}", error);
            progress.error = Some(reason.clone());
            if remote_ended {
                return Err(anyhow::anyhow!(reason));
            }
            state(io, progress, "awaiting_instruction").await?;
            return cancellable(std::future::pending::<Result<()>>(), cancel, deadline)
                .await.context(reason);
        }
    };
    if matches!(instruction, VoicePrompt::DirectOtp(_)) {
        progress.prompt_comparison = None;
    }
    match instruction {
        VoicePrompt::DirectOtp(code) => {
            if io.active().await.is_ok() {
                io.hangup().await?;
            }
            io.save_audio(&prompt_audio, false).await?;
            progress.otp = Some(code);
        }
        VoicePrompt::PressDigit(digit) => {
            if remote_ended { return Err(RemoteCallEnded.into()); }
            io.active().await?;
            state(io, progress, "recording_code").await?;
            io.record(code_file).await?;
            cancellable(async { Ok(()) }, cancel, deadline).await?;
            if let Err(error) = io.dtmf(digit).await {
                let diagnostics = io.diagnostics().await;
                mark(progress, answered, format_args!("dtmf {} failed: {:#} | {}", digit, error, diagnostics));
                return Err(error);
            }
            progress.dtmf = Some(digit);
            let dtmf_at = Instant::now();
            mark(progress, answered, format_args!("dtmf {}", digit));
            let diagnostics = io.diagnostics().await;
            if !diagnostics.is_empty() {
                mark(progress, answered, format_args!("after dtmf: {}", diagnostics));
            }
            io.progress(progress).await?;
            let repeat_file = repeat_code_file(code_file);
            let mut ended = false;
            let window = (dtmf_at + Duration::from_secs(settings.code_seconds)).saturating_duration_since(Instant::now());
            match cancellable(async { tokio::time::sleep(window).await; Ok(()) }, cancel, deadline).await {
                Ok(()) => {
                    if io.stop().await.is_err() && io.active().await.is_err() {
                        io.finish_remote_recording().await?;
                        mark(progress, answered, "caller hung up at the end of the code window");
                        ended = true;
                    } else {
                        mark(progress, answered, "code window end");
                        // Keep the repeat while the first window is recognised.
                        if io.record(&repeat_file).await.is_err() {
                            ended = true;
                            if io.active().await.is_ok() { let _ = io.hangup().await; }
                        }
                    }
                }
                Err(error) if error.is::<RemoteCallEnded>() => {
                    io.finish_remote_recording().await?;
                    mark(progress, answered, "caller hung up in code window");
                    ended = true;
                }
                Err(error) => return Err(error),
            }
            let repeat_started = Instant::now();
            state(io, progress, "downloading_code").await?;
            let mut code_audio = io.download(code_file).await?;
            io.save_audio(&code_audio, false).await?;
            if let Some(speech) = io.speech(&code_audio).await {
                mark(progress, answered, format_args!("code speech {}", speech));
            }
            state(io, progress, "transcribing_code").await?;
            let code_text = survives_hangup(io.transcribe(&code_audio, crate::aliyun_asr::Priority::Urgent), cancel, deadline).await?;
            note_foreign_speech(progress, answered, &code_text, CODE_LENGTH);
            progress.code_transcript = Some(code_text.clone());
            if progress.app.is_none() {
                // Only WhatsApp uses the two-step "press a key, then hear the code" call.
                progress.app = crate::transcribe::detect_voice_app(&code_text).or_else(|| Some("WhatsApp".to_string()));
            }
            let otp = match crate::transcribe::key_call_code(&code_text, CODE_LENGTH) {
                Ok(otp) => {
                    if !ended {
                        let _ = io.stop().await;
                        io.delete(&repeat_file).await;
                        if io.active().await.is_ok() {
                            state(io, progress, "hanging_up").await?;
                            // UK 17:02 COM87: the caller hung up first and the failed ATH lost code 251909.
                            if let Err(error) = io.hangup().await {
                                mark(progress, answered, format_args!("hang-up after the code failed: {:#}", error));
                            }
                        }
                    }
                    otp
                }
                Err(error) if ended => {
                    let again = if error.to_string().contains("disagree") {
                        survives_hangup(io.transcribe_wav(&code_audio), cancel, deadline).await.ok()
                    } else {
                        None
                    };
                    let settled = again.as_deref()
                        .and_then(|again| crate::transcribe::settle_disagreement(&code_text, again, CODE_LENGTH));
                    if let Some(again) = &again {
                        mark(progress, answered, format_args!("readings disagree; recognised again as WAV: {:?} -> {:?}", again, settled));
                    }
                    match settled {
                        Some(otp) => otp,
                        None => return Err(error),
                    }
                }
                Err(error) => {
                    // UK: an English sentence over the first Chinese reading left no clear code;
                    // the IVR repeats the code about every 4 s, so the next reading is read alone.
                    state(io, progress, "recording_code").await?;
                    let window = REPEAT_CODE_WINDOW.min(Duration::from_secs(settings.code_seconds));
                    let wait = (repeat_started + window).saturating_duration_since(Instant::now());
                    match cancellable(async { tokio::time::sleep(wait).await; Ok(()) }, cancel, deadline).await {
                        Ok(()) => {
                            if io.stop().await.is_err() && io.active().await.is_err() {
                                io.finish_remote_recording().await?;
                                mark(progress, answered, "caller hung up at the end of the repeat window");
                            } else {
                                mark(progress, answered, "repeat window end");
                                state(io, progress, "hanging_up").await?;
                                if let Err(error) = io.hangup().await {
                                    mark(progress, answered, format_args!("hang-up failed: {:#}", error));
                                }
                            }
                        }
                        Err(remote) if remote.is::<RemoteCallEnded>() => {
                            io.finish_remote_recording().await?;
                            mark(progress, answered, "caller hung up in repeat window");
                        }
                        Err(other) => return Err(other),
                    }
                    state(io, progress, "downloading_code").await?;
                    let repeat_audio = match io.download(&repeat_file).await {
                        Ok(audio) => audio,
                        Err(download_error) => {
                            log::warn!("Voice code repeat could not be downloaded: {:#}", download_error);
                            return Err(error);
                        }
                    };
                    io.delete(&repeat_file).await;
                    if let Some(speech) = io.speech(&repeat_audio).await {
                        mark(progress, answered, format_args!("repeat speech {}", speech));
                    }
                    append_amr(&mut code_audio, &repeat_audio);
                    io.save_audio(&code_audio, false).await?;
                    state(io, progress, "transcribing_code").await?;
                    let repeat_text = survives_hangup(io.transcribe(&repeat_audio, crate::aliyun_asr::Priority::Urgent), cancel, deadline).await?;
                    note_foreign_speech(progress, answered, &repeat_text, CODE_LENGTH);
                    let both = format!("{} {}", code_text, repeat_text);
                    progress.code_transcript = Some(both.clone());
                    let otp = crate::transcribe::key_call_code(&repeat_text, CODE_LENGTH)
                        .or_else(|_| crate::transcribe::key_call_code(&both, CODE_LENGTH));
                    match otp {
                        Ok(otp) => otp,
                        // UK 01:35 COM56 "127123，…127128。 3。": the window end cut the second
                        // reading's last digit in two; recognised as one recording it is whole.
                        Err(_) => {
                            let joined = survives_hangup(io.transcribe(&code_audio, crate::aliyun_asr::Priority::Urgent), cancel, deadline).await?;
                            let otp = crate::transcribe::key_call_code(&joined, CODE_LENGTH);
                            mark(progress, answered, format_args!("code and repeat recognised together: {:?}", joined));
                            match otp {
                                Ok(otp) if crate::transcribe::joined_code_supported(&code_text, &repeat_text, &otp) => {
                                    progress.code_transcript = Some(joined);
                                    otp
                                }
                                Ok(otp) => {
                                    mark(progress, answered, format_args!("joined code {} has digits neither recording heard; not used", otp));
                                    return Err(error);
                                }
                                Err(_) => return Err(error),
                            }
                        }
                    }
                }
            };
            // UK: "您的验证码为950570，您的验证码为95557" — the cut second reading disagrees with the
            // full one; a second recognition of the audio decides when its readings agree.
            let otp = if crate::transcribe::partial_reading_contradicts(&code_text, &otp) {
                let again = survives_hangup(io.transcribe_wav(&code_audio), cancel, deadline).await.ok();
                let settled = again.as_deref().and_then(|again| crate::transcribe::agreed_full_readings(again, CODE_LENGTH));
                mark(progress, answered, format_args!("partial reading contradicts {}; recognised again as WAV: {:?} -> {:?}", otp, again, settled));
                settled.unwrap_or(otp)
            } else {
                otp
            };
            progress.otp = Some(otp);
        }
    }
    state(io, progress, "completed").await
}

/// Second code window when the first held no clear code: one more full reading of the code.
const REPEAT_CODE_WINDOW: Duration = Duration::from_secs(9);

/// The WhatsApp project's model is Chinese: from UK 01-01 16:20 English IVRs came back as "Hello,
/// you restriction can is five to resist" (no WeChat code for 2 h). English speech is read again
/// by the English-model project when its AppKey is set.
async fn english_reading(
    io: &impl CallIo,
    audio: &[u8],
    heard: &str,
    cancel: &mut VoiceCancellation,
    deadline: Instant,
    progress: &mut VoiceOtpProgress,
    since: Instant,
) -> Result<Option<String>> {
    if !crate::transcribe::is_english_speech(heard) {
        return Ok(None);
    }
    match survives_hangup(io.transcribe_english(audio, false), cancel, deadline).await {
        Ok(Some(english)) => {
            mark(progress, since, format_args!("English speech; Chinese model heard {:?}", heard));
            Ok(Some(english))
        }
        Ok(None) => Ok(None),
        Err(error) if error.is::<VoiceCancelled>() => Err(error),
        Err(error) => {
            mark(progress, since, format_args!("English-model recognition failed: {:#}", error));
            Ok(None)
        }
    }
}

/// Vinted codes have 4 digits whatever else the number awaits (UK: "96807" was taken as a
/// Telegram-length code from "in six, eight, zero, a repeat, nine, six, eight, zero, seven").
fn code_lengths_for(text: &str, awaited: &[usize]) -> Vec<usize> {
    if crate::transcribe::is_vinted_ivr(text) {
        vec![4]
    } else if crate::transcribe::detect_voice_app(text).as_deref() == Some("WeChat") {
        vec![CODE_LENGTH]
    } else {
        awaited.to_vec()
    }
}

/// Marker of a code recording with English digits inside a Chinese reading (injected audio).
const FOREIGN_SPEECH: &str = "FOREIGN_SPEECH";

fn note_foreign_speech(progress: &mut VoiceOtpProgress, since: Instant, text: &str, length: usize) {
    let english = crate::transcribe::english_number_words(text);
    if english >= 3 && crate::transcribe::chinese_ivr_code(text, length).is_some() {
        mark(progress, since, format_args!("{}: {} English number words inside the Chinese reading", FOREIGN_SPEECH, english));
    }
}

fn repeat_code_file(code_file: &str) -> String {
    prompt_segment_file(code_file, 1)
}

/// How an answered call on a voice OTP port is handled, from what the platform waits for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum CallMode {
    /// The platform waits for the number: press the key the IVR names (WhatsApp) or read the
    /// code it speaks. WhatsApp also calls numbers awaited for other items (UK: Instagram).
    VoiceOtp,
    /// Not on the waiting list: transcribe only.
    TranscribeOnly,
}

/// Callers the platform is not waiting on: record the first seconds, hang up and transcribe,
/// without pressing any key.
const LISTEN_ONLY: Duration = Duration::from_secs(10);

/// A prompt that names no key is an IVR reading out the code, not asking to press one.
fn asks_for_key(prompt: Option<&str>) -> bool {
    let prompt = prompt.unwrap_or("").to_lowercase();
    prompt.trim().is_empty() || prompt.contains("press") || prompt.contains('按')
}

/// "说起验证码，请按。": the slice ended between the instruction and its digit.
fn key_digit_cut_off(text: &str) -> bool {
    let tail = text.trim_end_matches(|c: char| c.is_whitespace() || c.is_ascii_punctuation() || "。，？！、".contains(c)).to_lowercase();
    tail.ends_with('按') || tail.ends_with('岸') || tail.ends_with("press")
}

/// Spoken codes differ in length between apps; WhatsApp's and WeChat's 6 digits are preferred.
fn spoken_code(text: &str, preferred: usize) -> Result<String> {
    crate::transcribe::extract_voice_otp(text, preferred).or_else(|error| {
        (4..=8).filter(|length| *length != preferred)
            .find_map(|length| crate::transcribe::extract_voice_otp(text, length).ok())
            .ok_or(error)
    })
}

async fn listen(
    io: &impl CallIo,
    settings: &VoiceOtpSettings,
    progress: &mut VoiceOtpProgress,
    cancel: &mut VoiceCancellation,
    file: &str,
    record_for: Duration,
    read_code: bool,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(settings.deadline_seconds);
    cancellable(async { Ok(()) }, cancel, deadline).await?;
    io.active().await?;
    io.prepare_audio().await?;
    state(io, progress, "recording_prompt").await?;
    io.record(file).await?;
    match cancellable(async { tokio::time::sleep(record_for).await; Ok(()) }, cancel, deadline).await {
        Ok(()) => {
            io.stop().await?;
            state(io, progress, "hanging_up").await?;
            io.hangup().await?;
        }
        Err(error) if error.is::<RemoteCallEnded>() => io.finish_remote_recording().await?,
        Err(error) => return Err(error),
    }
    state(io, progress, "downloading_prompt").await?;
    let audio = io.download(file).await?;
    io.save_audio(&audio, true).await?;
    state(io, progress, "transcribing_prompt").await?;
    let text = survives_hangup(io.transcribe(&audio, crate::aliyun_asr::Priority::Background), cancel, deadline).await?;
    progress.app = crate::transcribe::detect_voice_app(&text);
    progress.prompt_transcript = Some(text.clone());
    if read_code {
        progress.otp = Some(spoken_code(&text, CODE_LENGTH)?);
    }
    state(io, progress, "completed").await
}

pub(super) async fn maybe_start(
    modem: Arc<Modem>, call_id: String, sim_id: String,
    config: Option<Arc<TranscribeConfig>>, sse: Arc<SseManager>, mode: CallMode,
) -> Result<bool> {
    let settings = VoiceOtpSettings::load().await?;
    if !settings.handles(&modem.com_port) {
        return Ok(false);
    }
    let config = config.context("ffmpeg is unavailable for converting call audio")?;
    if !crate::aliyun_asr::AliyunAsrSettings::load().await?.ready() {
        bail!("Aliyun speech recognition is not configured");
    }
    static ADMISSION: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(VoiceOtpSettings::MAX_PORTS);
    let permit = ADMISSION.try_acquire().context("Too many voice-flow calls are already running")?;
    let mut owned_call = modem.voice_otp_call_id.lock().await;
    if owned_call.is_some() { bail!("The previous voice-flow job is still finishing"); }
    *owned_call = Some(call_id.clone());
    modem.voice_otp_finishing.store(false, Ordering::SeqCst);
    modem.voice_otp_dtmf_sent.store(false, Ordering::SeqCst);
    let (cancel_tx, cancel_rx) = oneshot::channel();
    *modem.inbound_recording_cancel_tx.lock().await = Some(cancel_tx);
    let (user_cancel_tx, user_cancel_rx) = oneshot::channel();
    *modem.voice_otp_cancel_tx.lock().await = Some(user_cancel_tx);
    let mut cancellation = VoiceCancellation { remote: Some(cancel_rx), user: user_cancel_rx };
    drop(owned_call);
    let io = LocalCall { modem: modem.clone(), call_id: call_id.clone(), sim_id, config, sse, started: std::time::Instant::now() };
    let token: String = call_id.chars().filter(char::is_ascii_alphanumeric).take(12).collect();
    let prompt_file = format!("vp{}.amr", token);
    let code_file = format!("vc{}.amr", token);
    tokio::spawn(async move {
        let _permit = permit;
        running_voice_calls().insert(modem.com_port.clone(), (call_id.clone(), std::time::Instant::now()));
        let awaited = awaited_items(&io.sim_id).await;
        let mut progress = VoiceOtpProgress { provider: "aliyun".into(), ..Default::default() };
        progress.code_lengths = awaited.iter().filter_map(|(_, length)| *length).collect();
        let outcome = match mode {
            CallMode::VoiceOtp => run(&io, &settings, &mut progress, &mut cancellation, &prompt_file, &code_file).await,
            CallMode::TranscribeOnly => listen(&io, &settings, &mut progress, &mut cancellation, &prompt_file,
                LISTEN_ONLY, false).await,
        };
        if !progress.trace.is_empty() {
            let caller = Call::phone_of(&call_id).await.ok().flatten().unwrap_or_default();
            let trace = progress.trace.join(" | ");
            if trace.contains(FOREIGN_SPEECH) {
                log::warn!("[Voice {}] call={} from {} has foreign speech in the code audio; trace: {}", modem.com_port, call_id, caller, trace);
            } else {
                log::info!("[Voice {}] call={} from {} trace: {}", modem.com_port, call_id, caller, trace);
            }
        }
        if progress.dtmf.is_some() || (progress.otp.is_some() && !matches!(progress.app.as_deref(), Some("Vinted" | "Viber"))) {
            if let Some(caller) = Call::phone_of(&call_id).await.ok().flatten().filter(|phone| !phone.trim().is_empty())
                .filter(|phone| !super::flash_call::is_vinted_caller(phone))
            {
                if let Err(error) = crate::db::remember_voice_ivr_caller(&caller, progress.app.as_deref()).await {
                    log::warn!("[Voice {}] cannot remember IVR caller {}: {}", modem.com_port, caller, error);
                }
            }
        }
        // A WeChat code always has 6 digits; a shorter or longer one lost or gained digits.
        if progress.app.as_deref() == Some("WeChat") && progress.otp.as_ref().is_some_and(|otp| otp.len() != CODE_LENGTH) {
            let otp = progress.otp.take().unwrap_or_default();
            log::info!("[Voice {}] call={} WeChat code {} does not have {} digits; not delivered", modem.com_port, call_id, otp, CODE_LENGTH);
            progress.state = "failed".into();
            progress.error = Some(format!("WeChat reading {} does not have {} digits", otp, CODE_LENGTH));
            let _ = io.progress(&progress).await;
        }
        if let (Ok(()), Some(otp)) = (&outcome, progress.otp.clone()) {
            // Only orders waiting when the call came: one listed later belongs to a newer request,
            // not to this call (UK 12-31 22:00: a code went to an order 28 s younger than the call).
            let label = code_label(progress.app.as_deref(), &otp, &awaited);
            log::info!("[Voice {}] call={} code {} heard as app {:?}; awaited {:?}; labelled {:?}",
                modem.com_port, call_id, otp, progress.app, awaited, label);
            // A WhatsApp call to a number awaited only for Ticketmaster is not that order's code.
            // RedLine FAE: the platforms take no Vinted voice codes ("Code kind not accepted").
            // UK: a 5-digit "Dola voice code" (one digit not heard) was uploaded for a 6-digit Dola order.
            let length_fits = awaited.iter()
                .filter(|(item, _)| label.as_ref().is_none_or(|label| item == label))
                .any(|(_, length)| length.is_none_or(|length| length == otp.len()));
            let upload = !awaited.is_empty() && (label.is_some() || progress.app.is_none())
                && progress.app.as_deref() != Some("Vinted") && length_fits
                && !(progress.app.as_deref() == Some("WeChat") && otp.len() != CODE_LENGTH);
            tokio::spawn(deliver_as_sms(modem.clone(), io.sim_id.clone(), call_id.clone(),
                label.or(progress.app.clone()), otp, io.sse.clone(), upload));
        } else if progress.app.is_none() && awaited.iter().any(|(label, _)| is_viber(label))
            && io.started.elapsed() < VIBER_FLASH_MAX
            && progress.prompt_transcript.as_deref().unwrap_or("").chars().filter(|c| c.is_alphanumeric()).count() < 4
        {
            // Nothing was said and the caller hung up at once: a Viber flash call, whose code is the caller number.
            let caller = Call::phone_of(&call_id).await.ok().flatten().filter(|phone| !phone.trim().is_empty());
            let known_ivr = match caller.as_deref() {
                Some(caller) => crate::db::is_voice_ivr_caller(caller).await.unwrap_or(false),
                None => false,
            };
            if let Some((caller, code)) = caller.filter(|_| !known_ivr).and_then(|caller| super::flash_call::viber_code(&caller).map(|code| (caller, code))) {
                log::info!("[Voice {}] call={} carried no code while Viber is awaited: flash call from {}", modem.com_port, call_id, caller);
                tokio::spawn(super::flash_call::deliver_viber_code(modem.clone(), io.sim_id.clone(), call_id.clone(),
                    caller, code, io.sse.clone()));
            }
        }
        if let Err(error) = outcome {
            progress.state = if error.is::<VoiceCancelled>() || error.is::<RemoteCallEnded>()
                || (!modem.voice_otp_finishing.load(Ordering::SeqCst) && io.active().await.is_err())
                { "cancelled" } else { "failed" }.into();
            progress.error = Some(format!("{:#}", error));
            if let Err(persist_error) = io.progress(&progress).await {
                log::error!("[Voice {}] cannot save failure: {}", modem.com_port, persist_error);
            }
            if io.active().await.is_ok() {
                let _ = io.stop().await;
                log::warn!("[Voice {}] call={} failed, keeping the call connected: {:#}", modem.com_port, call_id, error);
                let wait_until = Instant::now() + Duration::from_secs(settings.deadline_seconds);
                let ended = cancellable(std::future::pending::<Result<()>>(), &mut cancellation, wait_until).await;
                if ended.as_ref().is_err_and(|error| !error.is::<RemoteCallEnded>()) && io.active().await.is_ok() {
                    let _ = io.hangup().await;
                }
            }
        }
        if modem.inbound_call_id.lock().await.as_deref().is_none_or(|current| current == call_id) {
            if modem.stop_ended_voice_recording(&call_id, &io.sim_id).await.is_ok() {
                for filename in [prompt_file.clone(), code_file.clone(), repeat_code_file(&code_file)] {
                    let _ = modem.send_command(&format!("AT+QFDEL=\"{}\"\r\n", filename)).await;
                }
            }
        }
        let mut owned_call = modem.voice_otp_call_id.lock().await;
        if owned_call.as_deref() == Some(call_id.as_str()) {
            modem.inbound_recording_cancel_tx.lock().await.take();
            modem.voice_otp_cancel_tx.lock().await.take();
            *owned_call = None;
        }
        drop(owned_call);
        let mut running = running_voice_calls();
        if running.get(&modem.com_port).is_some_and(|(id, _)| *id == call_id) {
            running.remove(&modem.com_port);
        }
    });
    Ok(true)
}

/// Items the platform waits for on the SIM's number now: (label, usual code length).
async fn awaited_items(sim_id: &str) -> Vec<(String, Option<usize>)> {
    let phone = crate::db::SimCard::find_by_conditions(Some(sim_id), None, None, None).await.ok()
        .and_then(|cards| cards.into_iter().next())
        .and_then(|card| card.phone_number)
        .filter(|phone| !phone.trim().is_empty());
    let Some(phone) = phone else { return Vec::new() };
    let mut items = Vec::new();
    for (platform, item_id, name) in super::flash_call::waiting_items(&phone).await {
        let label = crate::db::item_label(name.as_deref().unwrap_or(&item_id));
        let length = crate::db::item_code_length(&platform, &item_id).await.ok().flatten();
        if !items.iter().any(|(existing, _)| *existing == label) {
            items.push((label, length));
        }
    }
    items
}

/// A Viber flash call ends within seconds of being answered; IVRs talk for 15 s or more.
const VIBER_FLASH_MAX: Duration = Duration::from_secs(10);

fn is_viber(label: &str) -> bool {
    label.to_lowercase().contains("viber")
}

/// The awaited item a voice code belongs to: the app the call named if it is awaited, else the
/// only awaited item with this code length, else the only awaited item. Never a guessed app:
/// "[Viber] WhatsApp voice code" told the platform two different things. Never Viber: its code
/// is the caller number (来电号码转短信), not a spoken one.
fn code_label(app: Option<&str>, otp: &str, awaited: &[(String, Option<usize>)]) -> Option<String> {
    let awaited: Vec<_> = awaited.iter().filter(|(label, _)| !is_viber(label)).cloned().collect();
    let awaited = awaited.as_slice();
    if let Some(app) = app {
        let app = app.to_lowercase();
        if let Some((label, _)) = awaited.iter().find(|(label, _)| label.to_lowercase().contains(&app) || app.contains(&label.to_lowercase())) {
            return Some(label.clone());
        }
        // The call named its app and that app is not awaited: not this number's order.
        return None;
    }
    let same_length: Vec<_> = awaited.iter().filter(|(_, length)| *length == Some(otp.len())).collect();
    match (same_length.as_slice(), awaited) {
        ([(label, _)], _) => Some(label.clone()),
        (_, [(label, length)]) if length.is_none_or(|length| length == otp.len()) => Some(label.clone()),
        _ => None,
    }
}

fn voice_otp_message(label: Option<&str>, otp: &str) -> String {
    match label {
        Some(label) => format!("{} voice code {}", label, otp),
        None => format!("Voice code {}", otp),
    }
}

async fn deliver_as_sms(modem: Arc<Modem>, sim_id: String, call_id: String, app: Option<String>, otp: String, sse: Arc<SseManager>, upload: bool) {
    let caller = Call::phone_of(&call_id).await.ok().flatten()
        .filter(|phone| !phone.trim().is_empty())
        .unwrap_or_else(|| "Voice OTP".to_string());
    let message = voice_otp_message(app.as_deref(), &otp);
    if !upload {
        log::info!("[Voice {}] call={} {:?}: no awaited item is that app; kept locally, not uploaded", modem.com_port, call_id, message);
        if let Err(error) = crate::db::ModemSMS::bulk_insert(&[crate::db::ModemSMS {
            contact: caller, timestamp: chrono::Local::now().naive_local(), message, send: false, sim_id,
        }]).await {
            log::error!("[Voice {}] call={} cannot store the code as SMS: {}", modem.com_port, call_id, error);
        }
        return;
    }
    deliver_code_sms(modem, sim_id, call_id, caller, message, sse).await;
}

/// Stores a code received by call as an incoming SMS so it is shown, counted and uploaded
/// to the platform exactly like a received SMS.
pub(super) async fn deliver_code_sms(modem: Arc<Modem>, sim_id: String, call_id: String, contact: String, message: String, sse: Arc<SseManager>) {
    let sms = crate::db::ModemSMS {
        contact,
        timestamp: chrono::Local::now().naive_local(),
        message,
        send: false,
        sim_id,
    };
    match crate::db::ModemSMS::bulk_insert(std::slice::from_ref(&sms)).await {
        Ok(contact_ids) => {
            if let Ok(conversations) = crate::db::Conversation::query_by_contact_ids(&contact_ids).await {
                sse.send(conversations);
            }
        }
        Err(error) => {
            log::error!("[Voice {}] call={} cannot store the code as SMS: {}", modem.com_port, call_id, error);
            return;
        }
    }
    log::info!("[Voice {}] call={} code stored as SMS {:?}; uploading to the platform", modem.com_port, call_id, sms.message);
    modem.upload_incoming_sms(std::slice::from_ref(&sms)).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_otp_is_uploaded_as_an_sms_naming_the_awaited_item() {
        assert!(key_digit_cut_off("说起验证码，请按。"));
        assert!(key_digit_cut_off("To receive your code, press"));
        assert!(!key_digit_cut_off("WhatsApp验证码，请按1。"));
        assert_eq!(voice_otp_message(Some("WhatsApp"), "734606"), "WhatsApp voice code 734606");
        assert_eq!(voice_otp_message(None, "844889"), "Voice code 844889");
        let awaited = vec![("Instagram".to_string(), Some(6)), ("Ticketmaster".to_string(), Some(6)), ("Vinted".to_string(), Some(4))];
        assert_eq!(code_label(None, "1299", &awaited).as_deref(), Some("Vinted"));
        // UK 16:18: "Vici code three, eight, two, two, nine" is not a 6-digit Dola code.
        assert_eq!(code_label(None, "38229", &[("Dola".to_string(), Some(6))]), None);
        assert_eq!(code_label(None, "382291", &[("Dola".to_string(), Some(6))]).as_deref(), Some("Dola"));
        // WhatsApp IVR on a number awaited for Instagram/Ticketmaster: no item can be named.
        assert_eq!(code_label(Some("WhatsApp"), "871456", &awaited), None);
        let awaited = vec![("WhatsApp".to_string(), Some(6)), ("Ticketmaster".to_string(), Some(6))];
        assert_eq!(code_label(Some("WhatsApp"), "871456", &awaited).as_deref(), Some("WhatsApp"));
        // UK 09:00: a Vinted call after the Vinted order got its SMS was labelled Ticketmaster.
        let awaited = vec![("Ticketmaster".to_string(), Some(6))];
        assert_eq!(code_label(Some("Vinted"), "4465", &awaited), None);
        // Viber codes are the caller number, never a spoken "Viber voice code".
        let awaited = vec![("Viber".to_string(), None)];
        assert_eq!(code_label(None, "4465", &awaited), None);
        let awaited = vec![("Viber".to_string(), None), ("Vinted".to_string(), Some(4))];
        assert_eq!(code_label(None, "4465", &awaited).as_deref(), Some("Vinted"));
    }
    use std::collections::VecDeque;
    use std::sync::Mutex;

    struct FakeCall {
        events: Mutex<Vec<String>>,
        transcripts: Mutex<VecDeque<String>>,
        ended: std::sync::atomic::AtomicBool,
        end_after_dtmf: Mutex<Option<oneshot::Sender<()>>>,
        dtmf_notify: Mutex<Option<oneshot::Sender<()>>>,
        cancel_on_code_download: Mutex<Option<oneshot::Sender<()>>>,
        english_model: std::sync::atomic::AtomicBool,
    }

    impl FakeCall {
        fn new(transcripts: &[&str]) -> Self {
            Self { events: Mutex::new(Vec::new()), transcripts: Mutex::new(transcripts.iter().map(|text| text.to_string()).collect()),
                ended: std::sync::atomic::AtomicBool::new(false), end_after_dtmf: Mutex::new(None),
                dtmf_notify: Mutex::new(None), cancel_on_code_download: Mutex::new(None),
                english_model: std::sync::atomic::AtomicBool::new(false) }
        }
        fn note(&self, event: String) { self.events.lock().unwrap().push(event); }
    }

    impl CallIo for FakeCall {
        async fn prepare_audio(&self) -> Result<()> { self.note("prepare_microphone".into()); Ok(()) }
        async fn active(&self) -> Result<()> {
            if self.ended.load(Ordering::SeqCst) { bail!("Fake remote call ended"); }
            Ok(())
        }
        async fn record(&self, filename: &str) -> Result<()> { self.note(format!("record:{filename}")); Ok(()) }
        async fn stop(&self) -> Result<()> { self.note("stop".into()); Ok(()) }
        async fn download(&self, filename: &str) -> Result<Vec<u8>> {
            self.note(format!("download:{filename}"));
            if filename == "code.amr" {
                if let Some(sender) = self.cancel_on_code_download.lock().unwrap().take() {
                    let _ = sender.send(());
                }
            }
            Ok(vec![1])
        }
        async fn delete(&self, filename: &str) { self.note(format!("delete:{filename}")); }
        async fn transcribe(&self, _audio: &[u8], _priority: crate::aliyun_asr::Priority) -> Result<String> { self.note("transcribe".into()); self.transcripts.lock().unwrap().pop_front().context("missing fake transcript") }
        async fn transcribe_wav(&self, _audio: &[u8]) -> Result<String> { self.note("transcribe_wav".into()); self.transcripts.lock().unwrap().pop_front().context("missing fake transcript") }
        async fn transcribe_english_digits(&self, _audio: &[u8]) -> Result<String> { self.note("transcribe_english_digits".into()); self.transcripts.lock().unwrap().pop_front().context("missing fake transcript") }
        async fn transcribe_english(&self, _audio: &[u8], wav: bool) -> Result<Option<String>> {
            if !self.english_model.load(Ordering::SeqCst) { return Ok(None); }
            self.note(format!("transcribe_english{}", if wav { "_wav" } else { "" }));
            self.transcripts.lock().unwrap().pop_front().context("missing fake transcript").map(Some)
        }
        async fn save_audio(&self, _audio: &[u8], _prompt: bool) -> Result<()> { Ok(()) }
        async fn progress(&self, _progress: &VoiceOtpProgress) -> Result<()> { Ok(()) }
        async fn dtmf(&self, digit: char) -> Result<()> {
            self.note(format!("dtmf:{digit}"));
            if let Some(sender) = self.dtmf_notify.lock().unwrap().take() {
                let _ = sender.send(());
            }
            if let Some(sender) = self.end_after_dtmf.lock().unwrap().take() {
                self.ended.store(true, Ordering::SeqCst);
                let _ = sender.send(());
            }
            Ok(())
        }
        async fn hangup(&self) -> Result<()> { self.note("hangup".into()); Ok(()) }
        async fn finish_remote_recording(&self) -> Result<()> { self.note("stop_after_remote_end".into()); Ok(()) }
        async fn diagnostics(&self) -> String { String::new() }
        async fn speech(&self, _audio: &[u8]) -> Option<String> { None }
    }

    fn settings() -> VoiceOtpSettings {
        VoiceOtpSettings { prompt_seconds: 0, code_seconds: 0, ..Default::default() }
    }

    /// UK 01-01 16:20 on: the Chinese model no longer heard "WeChat" or "code" in the English IVR.
    #[tokio::test]
    async fn english_wechat_ivr_is_read_by_the_english_model() {
        let io = FakeCall::new(&[
            "Hello, you restriction can is five to resist. Reaction on your restriction can is poto request.",
            "Hello, your verification code is eight two zero six six WeChat. The Hello, your vacation code is eight one two zero six six.",
        ]);
        io.english_model.store(true, Ordering::SeqCst);
        let (_sender, receiver) = oneshot::channel();
        let (_user_sender, mut cancellation) = VoiceCancellation::for_test(receiver);
        let mut progress = VoiceOtpProgress::default();
        run(&io, &settings(), &mut progress, &mut cancellation, "prompt.amr", "code.amr").await.unwrap();
        assert_eq!(progress.otp.as_deref(), Some("812066"));
        assert_eq!(progress.app.as_deref(), Some("WeChat"));
        assert!(io.events.lock().unwrap().iter().any(|event| event == "transcribe_english"));
        assert!(progress.trace.iter().any(|line| line.contains("Chinese model heard")));
    }

    #[tokio::test]
    async fn unsettled_english_model_readings_are_read_again_as_wav() {
        let io = FakeCall::new(&[
            "Hello, you restriction can is five to resist.",
            "Hello, your verification code is five zero seven eight two one WeChat. The Hello verification code is five zero seven three two one.",
            "Hello, your verification code is five zero seven eight two one WeChat. The Hello verification code is five zero seven eight two one.",
        ]);
        io.english_model.store(true, Ordering::SeqCst);
        let (_sender, receiver) = oneshot::channel();
        let (_user_sender, mut cancellation) = VoiceCancellation::for_test(receiver);
        let mut progress = VoiceOtpProgress::default();
        run(&io, &settings(), &mut progress, &mut cancellation, "prompt.amr", "code.amr").await.unwrap();
        assert_eq!(progress.otp.as_deref(), Some("507821"));
        assert!(io.events.lock().unwrap().iter().any(|event| event == "transcribe_english_wav"));
    }

    #[tokio::test]
    async fn voice_otp_records_before_dtmf_and_transcribes_after_hangup() {
        let io = FakeCall::new(&["To hear your code, press five. To hear your code, press five.", "Your code is zero zero five eight six one."]);
        let (_sender, receiver) = oneshot::channel();
        let (_user_sender, mut cancellation) = VoiceCancellation::for_test(receiver);
        let mut progress = VoiceOtpProgress::default();
        run(&io, &settings(), &mut progress, &mut cancellation, "prompt.amr", "code.amr").await.unwrap();
        assert_eq!(progress.otp.as_deref(), Some("005861"));
        assert_eq!(progress.state, "completed");
        assert_eq!(progress.app.as_deref(), Some("WhatsApp"));
        assert_eq!(progress.prompt_readings, vec!['5', '5']);
        assert_eq!(progress.prompt_comparison.as_deref(), Some("matched"));
        let events = io.events.lock().unwrap();
        assert!(events.iter().position(|event| event == "prepare_microphone").unwrap()
            < events.iter().position(|event| event == "download:prompt.amr").unwrap());
        assert_eq!(events.iter().filter(|event| event.starts_with("dtmf:")).count(), 1);
        assert!(events.iter().position(|event| event == "record:code.amr").unwrap() < events.iter().position(|event| event == "dtmf:5").unwrap());
        assert!(events.iter().position(|event| event == "record:code_1.amr").unwrap() < events.iter().position(|event| event == "download:code.amr").unwrap());
        assert!(events.iter().position(|event| event == "download:code.amr").unwrap() < events.iter().position(|event| event == "hangup").unwrap());
        assert!(!events.iter().any(|event| event == "download:code_1.amr"));
    }

    #[tokio::test]
    async fn unclear_first_code_window_is_read_again_from_the_repeat() {
        let io = FakeCall::new(&[
            "WhatsApp验证码，请按6。",
            "您的验证码为7 novation total three，three, three one, seven thousand 4227。您的月。",
            "您的验证码为742271。您的验证码为742。",
        ]);
        let (_sender, receiver) = oneshot::channel();
        let (_user_sender, mut cancellation) = VoiceCancellation::for_test(receiver);
        let mut progress = VoiceOtpProgress::default();
        run(&io, &settings(), &mut progress, &mut cancellation, "prompt.amr", "code.amr").await.unwrap();
        assert_eq!(progress.otp.as_deref(), Some("742271"));
        assert!(progress.trace.iter().any(|event| event.ends_with("dtmf 6")));
        assert!(progress.trace.iter().any(|event| event.contains(FOREIGN_SPEECH)));
        let events = io.events.lock().unwrap();
        let position = |name: &str| events.iter().position(|event| event == name).unwrap();
        assert!(position("download:code.amr") < position("hangup"));
        assert!(position("hangup") < position("download:code_1.amr"));
    }

    #[tokio::test]
    async fn reading_cut_by_the_code_window_end_is_read_from_both_recordings_together() {
        let io = FakeCall::new(&[
            "WhatsApp验证码，请按2。",
            "2、您的验证码为127123，您的验证码为127128。",
            "3。",
            "您的验证码为127123，您的验证码为127123。",
        ]);
        let (_sender, receiver) = oneshot::channel();
        let (_user_sender, mut cancellation) = VoiceCancellation::for_test(receiver);
        let mut progress = VoiceOtpProgress::default();
        run(&io, &settings(), &mut progress, &mut cancellation, "prompt.amr", "code.amr").await.unwrap();
        assert_eq!(progress.otp.as_deref(), Some("127123"));
        assert!(progress.trace.iter().any(|event| event.contains("recognised together")));
    }

    #[tokio::test]
    async fn spoken_code_without_key_is_read_from_the_repeat() {
        let io = FakeCall::new(&[
            "Please send your inactivation code for three zero two I.",
            "I repeat, four, three, zero, two. I repeat.",
        ]);
        let (_sender, receiver) = oneshot::channel();
        let (_user_sender, mut cancellation) = VoiceCancellation::for_test(receiver);
        let mut progress = VoiceOtpProgress::default();
        run(&io, &settings(), &mut progress, &mut cancellation, "prompt.amr", "code.amr").await.unwrap();
        assert_eq!(progress.otp.as_deref(), Some("4302"));
        assert_eq!(progress.state, "completed");
        let events = io.events.lock().unwrap();
        assert!(events.iter().all(|event| !event.starts_with("dtmf:")));
        // "for three zero two" is Vinted's "four three zero two": no repeat is needed.
        assert!(!events.iter().any(|event| event == "record:code.amr"));
    }

    #[tokio::test]
    async fn voice_otp_direct_code_skips_dtmf_and_second_recording() {
        let io = FakeCall::new(&["Your code is 005861."]);
        let (_sender, receiver) = oneshot::channel();
        let (_user_sender, mut cancellation) = VoiceCancellation::for_test(receiver);
        let mut progress = VoiceOtpProgress::default();
        run(&io, &settings(), &mut progress, &mut cancellation, "prompt.amr", "code.amr").await.unwrap();
        assert_eq!(progress.otp.as_deref(), Some("005861"));
        assert_eq!(progress.app, None);
        assert!(io.events.lock().unwrap().iter().all(|event| !event.starts_with("dtmf:") && event != "record:code.amr"));
    }

    #[tokio::test]
    async fn voice_otp_direct_code_survives_remote_hangup_during_prompt() {
        let io = Arc::new(FakeCall::new(&["Your WhatsApp code is 256490. Your WhatsApp code is 256490."]));
        let (sender, receiver) = oneshot::channel();
        let (_user_sender, mut cancellation) = VoiceCancellation::for_test(receiver);
        let ender = io.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            ender.ended.store(true, Ordering::SeqCst);
            let _ = sender.send(());
        });
        let mut config = settings();
        config.prompt_seconds = 5;
        let mut progress = VoiceOtpProgress::default();
        run(io.as_ref(), &config, &mut progress, &mut cancellation, "prompt.amr", "code.amr").await.unwrap();
        assert_eq!(progress.otp.as_deref(), Some("256490"));
        assert_eq!(progress.state, "completed");
        let events = io.events.lock().unwrap();
        assert!(events.iter().any(|event| event == "stop_after_remote_end"));
        assert!(events.iter().any(|event| event == "transcribe"));
        assert!(!events.iter().any(|event| event == "hangup"));
    }

    #[tokio::test]
    async fn voice_otp_unclear_prompt_keeps_the_call_connected_without_guessing_dtmf() {
        let io = Arc::new(FakeCall::new(&["今天我在电这么忙请按"]));
        let (_sender, receiver) = oneshot::channel();
        let (user_sender, mut cancellation) = VoiceCancellation::for_test(receiver);
        let worker_io = io.clone();
        let mut worker = tokio::spawn(async move {
            let mut progress = VoiceOtpProgress::default();
            let result = run(worker_io.as_ref(), &settings(), &mut progress, &mut cancellation, "prompt.amr", "code.amr").await;
            (result, progress)
        });
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut worker).await.is_err());
        assert!(io.events.lock().unwrap().iter().all(|event| !event.starts_with("dtmf:") && event != "hangup"));
        user_sender.send(()).unwrap();
        let (result, progress) = worker.await.unwrap();
        assert!(result.unwrap_err().is::<VoiceCancelled>());
        assert_eq!(progress.state, "awaiting_instruction");
        assert!(progress.error.as_deref().unwrap().contains("No clear press instruction"));
    }

    #[tokio::test]
    async fn voice_otp_conflicting_instruction_still_respects_call_deadline() {
        let io = FakeCall::new(&["Press five or press six."]);
        let (_sender, receiver) = oneshot::channel();
        let (_user_sender, mut cancellation) = VoiceCancellation::for_test(receiver);
        let mut progress = VoiceOtpProgress::default();
        let mut config = settings();
        config.deadline_seconds = 1;
        assert!(run(&io, &config, &mut progress, &mut cancellation, "prompt.amr", "code.amr").await.is_err());
        assert_eq!(progress.state, "awaiting_instruction");
        assert!(io.events.lock().unwrap().iter().all(|event| !event.starts_with("dtmf:")));
    }

    #[tokio::test]
    async fn unknown_caller_is_recorded_and_transcribed_without_pressing_a_key() {
        let io = FakeCall::new(&["Hello, this is your delivery driver."]);
        let (_sender, receiver) = oneshot::channel();
        let (_user_sender, mut cancellation) = VoiceCancellation::for_test(receiver);
        let mut progress = VoiceOtpProgress::default();
        listen(&io, &settings(), &mut progress, &mut cancellation, "listen.amr", Duration::ZERO, false).await.unwrap();
        assert_eq!(progress.state, "completed");
        assert_eq!(progress.prompt_transcript.as_deref(), Some("Hello, this is your delivery driver."));
        assert_eq!(progress.otp, None);
        let events = io.events.lock().unwrap();
        let position = |name: &str| events.iter().position(|event| event == name).unwrap();
        assert!(events.iter().all(|event| !event.starts_with("dtmf:")));
        assert!(position("record:listen.amr") < position("hangup"));
        assert!(position("hangup") < position("download:listen.amr"));
    }

    #[tokio::test]
    async fn spoken_code_of_another_app_is_read_without_pressing_a_key() {
        let io = FakeCall::new(&["Your Telegram code is 4 8 2 1. Your Telegram code is 4 8 2 1."]);
        let (_sender, receiver) = oneshot::channel();
        let (_user_sender, mut cancellation) = VoiceCancellation::for_test(receiver);
        let mut progress = VoiceOtpProgress::default();
        listen(&io, &settings(), &mut progress, &mut cancellation, "code.amr", Duration::ZERO, true).await.unwrap();
        assert_eq!(progress.otp.as_deref(), Some("4821"));
        assert_eq!(progress.app.as_deref(), Some("Telegram"));
        assert!(io.events.lock().unwrap().iter().all(|event| !event.starts_with("dtmf:")));
    }

    #[test]
    fn dtmf_is_sent_without_a_duration_like_the_quectel_manuals() {
        assert_eq!(Modem::voice_dtmf_command('9').unwrap(), "AT+VTS=\"9\"\r\n");
        assert!(Modem::voice_dtmf_command('*').is_err());
    }

    #[test]
    fn voice_otp_microphone_state_must_be_verified_before_muting() {
        assert!(!Modem::parse_voice_microphone_state("\r\n+CMUT: 0\r\nOK\r\n").unwrap());
        assert!(Modem::parse_voice_microphone_state("\r\n+CMUT: 1\r\nOK\r\n").unwrap());
        for reply in ["ERROR\r\n", "+CMUT: 2\r\nOK\r\n", "OK\r\n"] {
            assert!(Modem::parse_voice_microphone_state(reply).is_err());
        }
    }

    #[tokio::test]
    async fn voice_otp_sends_dtmf_after_the_first_prompt_slice_names_a_key() {
        let io = FakeCall::new(&["好，验证码请按一主要接收", "你的验证码是256490。"]);
        let (_sender, receiver) = oneshot::channel();
        let (_user_sender, mut cancellation) = VoiceCancellation::for_test(receiver);
        let mut config = settings();
        config.prompt_seconds = 20;
        let started = std::time::Instant::now();
        let mut progress = VoiceOtpProgress::default();
        run(&io, &config, &mut progress, &mut cancellation, "prompt.amr", "code.amr").await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(progress.otp.as_deref(), Some("256490"));
        assert_eq!(progress.dtmf, Some('1'));
        assert_eq!(progress.prompt_comparison.as_deref(), Some("single"));
        let events = io.events.lock().unwrap();
        let position = |name: &str| events.iter().position(|event| event == name).unwrap();
        assert!(position("record:prompt_1.amr") < position("download:prompt.amr"));
        assert!(position("download:prompt.amr") < position("dtmf:1"));
        assert!(position("delete:prompt_1.amr") < position("record:code.amr"));
        assert!(position("record:code.amr") < position("dtmf:1"));
    }

    #[test]
    fn voice_otp_prompt_slices_join_without_repeating_the_amr_header() {
        let mut audio = Vec::new();
        append_amr(&mut audio, b"#!AMR\nAB");
        append_amr(&mut audio, b"#!AMR\nCD");
        assert_eq!(audio, b"#!AMR\nABCD");
        assert_eq!(prompt_segment_file("vpabc.amr", 0), "vpabc.amr");
        assert_eq!(prompt_segment_file("vpabc.amr", 2), "vpabc_2.amr");
    }

    #[tokio::test]
    async fn voice_otp_cancelled_call_never_sends_dtmf() {
        let io = FakeCall::new(&["Press five."]);
        let (sender, receiver) = oneshot::channel();
        let (_user_sender, mut cancellation) = VoiceCancellation::for_test(receiver);
        sender.send(()).unwrap();
        let mut progress = VoiceOtpProgress::default();
        assert!(run(&io, &settings(), &mut progress, &mut cancellation, "prompt.amr", "code.amr").await.is_err());
        assert!(io.events.lock().unwrap().iter().all(|event| !event.starts_with("dtmf:")));
    }

    #[tokio::test]
    async fn voice_otp_expired_deadline_never_starts_recording_or_dtmf() {
        let io = FakeCall::new(&["Press five."]);
        let (_sender, receiver) = oneshot::channel();
        let (_user_sender, mut cancellation) = VoiceCancellation::for_test(receiver);
        let mut progress = VoiceOtpProgress::default();
        let mut config = settings();
        config.deadline_seconds = 0;
        assert!(run(&io, &config, &mut progress, &mut cancellation, "prompt.amr", "code.amr").await.is_err());
        assert!(io.events.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn voice_otp_remote_end_after_dtmf_still_saves_and_transcribes_code() {
        let io = FakeCall::new(&["Press nine. Press nine.", "Your code is 005861."]);
        let (sender, receiver) = oneshot::channel();
        *io.end_after_dtmf.lock().unwrap() = Some(sender);
        let (_user_sender, mut cancellation) = VoiceCancellation::for_test(receiver);
        let mut progress = VoiceOtpProgress::default();
        run(&io, &settings(), &mut progress, &mut cancellation, "prompt.amr", "code.amr").await.unwrap();
        assert_eq!(progress.otp.as_deref(), Some("005861"));
        let events = io.events.lock().unwrap();
        assert!(events.iter().any(|event| event == "stop_after_remote_end"));
        assert!(!events.iter().any(|event| event == "hangup"));
        assert!(events.iter().any(|event| event == "download:code.amr"));
    }

    #[tokio::test]
    async fn voice_otp_explicit_user_cancel_is_not_remote_completion() {
        let io = FakeCall::new(&["Press nine. Press nine.", "Your code is 005861."]);
        let (_sender, receiver) = oneshot::channel();
        let (user_sender, mut cancellation) = VoiceCancellation::for_test(receiver);
        user_sender.send(()).unwrap();
        let mut progress = VoiceOtpProgress::default();
        let error = run(&io, &settings(), &mut progress, &mut cancellation, "prompt.amr", "code.amr").await.unwrap_err();
        assert!(error.is::<VoiceCancelled>());
        assert!(io.events.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn voice_otp_keeps_call_connected_for_the_post_dtmf_window() {
        let io = Arc::new(FakeCall::new(&["Press nine. Press nine.", "Your code is 005861."]));
        let (notify, notified) = oneshot::channel();
        *io.dtmf_notify.lock().unwrap() = Some(notify);
        let (remote_sender, receiver) = oneshot::channel();
        let (user_sender, mut cancellation) = VoiceCancellation::for_test(receiver);
        let worker_io = io.clone();
        let mut worker = tokio::spawn(async move {
            let _remote_sender = remote_sender;
            let _user_sender = user_sender;
            let mut config = settings();
            config.code_seconds = 1;
            let mut progress = VoiceOtpProgress::default();
            run(worker_io.as_ref(), &config, &mut progress, &mut cancellation, "prompt.amr", "code.amr").await.unwrap();
            progress
        });
        notified.await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut worker).await.is_err());
        assert!(!io.events.lock().unwrap().iter().any(|event| event == "hangup"));
        let progress = worker.await.unwrap();
        assert_eq!(progress.otp.as_deref(), Some("005861"));
        assert!(io.events.lock().unwrap().iter().any(|event| event == "hangup"));
    }

    #[tokio::test]
    async fn voice_otp_user_can_cancel_code_processing_after_remote_hangup() {
        let io = FakeCall::new(&["Press nine. Press nine.", "Your code is 005861."]);
        let (remote_sender, receiver) = oneshot::channel();
        *io.end_after_dtmf.lock().unwrap() = Some(remote_sender);
        let (user_sender, mut cancellation) = VoiceCancellation::for_test(receiver);
        *io.cancel_on_code_download.lock().unwrap() = Some(user_sender);
        let mut progress = VoiceOtpProgress::default();
        let error = run(&io, &settings(), &mut progress, &mut cancellation, "prompt.amr", "code.amr").await.unwrap_err();
        assert!(error.is::<VoiceCancelled>());
        assert!(progress.otp.is_none());
        assert!(!io.events.lock().unwrap().iter().any(|event| event == "hangup"));
    }
}