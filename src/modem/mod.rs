pub mod core;
pub mod ftp_uploader;
#[cfg(not(feature = "mock-data"))]
pub mod manager;
#[cfg(feature = "mock-data")]
pub mod mock_manager;
pub mod pdu;
pub mod types;
#[cfg(not(feature = "mock-data"))]
mod voice_otp;
#[cfg(not(feature = "mock-data"))]
mod flash_call;

#[cfg(not(feature = "mock-data"))]
pub use manager::ModemManager;
#[cfg(feature = "mock-data")]
pub use mock_manager::ModemManager;
pub use types::{ModemInfo, NetworkRegistrationStatus, OperatorInfo, SignalQuality, SmsType};
#[cfg(feature = "mock-data")]
pub use types::SmsSendMode;

fn port_restarts() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, std::time::Instant>> {
    static RESTARTS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>> =
        std::sync::OnceLock::new();
    RESTARTS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// Called when a module restart (manual or automatic) is sent on the port.
pub fn note_port_restart(com_port: &str) {
    port_restarts().insert(com_port.to_ascii_uppercase(), std::time::Instant::now());
}

pub fn last_port_restart(com_port: &str) -> Option<std::time::Instant> {
    port_restarts().get(&com_port.to_ascii_uppercase()).copied()
}
