use std::path::Path;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

/// Best-effort success sound playback. Failures are logged and ignored.
pub fn play_sms_upload_success_sound() {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;

        let wav_path = Path::new("sound").join("sms.wav");
        if !wav_path.exists() {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| log::warn!("[Sound] SMS success sound file not found: {}", wav_path.display()));
            return;
        }

        let escaped = wav_path.to_string_lossy().replace('"', "\"\"");
        // PlaySync (not Play) is required: Play() starts playback on a background
        // thread and returns immediately, so the spawned powershell process would
        // exit and kill that thread before the sound finished (or even started).
        let ps_script = format!(
            "try {{ $p='{}'; $player = New-Object System.Media.SoundPlayer($p); $player.PlaySync(); }} catch {{ }}",
            escaped
        );

        let _ = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                &ps_script,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }

    #[cfg(target_os = "linux")]
    {
        let wav_path = Path::new("sound").join("sms.wav");
        if !wav_path.exists() {
            return;
        }
        let _ = std::process::Command::new("aplay")
            .arg("-q")
            .arg(&wav_path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}
