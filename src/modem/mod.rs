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
