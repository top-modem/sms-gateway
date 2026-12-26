use serde::{Deserialize, Serialize};
use std::io;

#[derive(Debug, Clone, Copy)]
pub enum SmsType {
    RecUnread,
    RecRead,
    StoUnsent,
    StoSent,
    All,
}

#[cfg(feature = "mock-data")]
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SmsSendMode {
    #[default]
    Pdu,
    Text,
}

impl SmsType {
    pub fn to_at_command_pdu(&self) -> u8 {
        match self {
            SmsType::RecUnread => 0,
            SmsType::RecRead => 1,
            SmsType::StoUnsent => 2,
            SmsType::StoSent => 3,
            SmsType::All => 4,
        }
    }
}

/// Hardware family of a port, detected with the vendor `ath?` command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MachineType {
    Normal,
    Esim,
    Msim,
    Unknown,
}

impl MachineType {
    pub fn as_str(&self) -> &'static str {
        match self {
            MachineType::Normal => "normal",
            MachineType::Esim => "esim",
            MachineType::Msim => "msim",
            MachineType::Unknown => "unknown",
        }
    }

    pub fn from_db(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "normal" => MachineType::Normal,
            "esim" => MachineType::Esim,
            "msim" => MachineType::Msim,
            _ => MachineType::Unknown,
        }
    }

    /// Classify an `ath?` reply: `ESIM`, `MSIM`, or `ERROR` on a normal machine.
    pub fn from_type_reply(reply: &str) -> Self {
        let upper = reply.to_ascii_uppercase();
        if upper.contains("MSIM") {
            MachineType::Msim
        } else if upper.contains("ESIM") {
            MachineType::Esim
        } else if upper.contains("ERROR") {
            MachineType::Normal
        } else {
            MachineType::Unknown
        }
    }
}

#[cfg(test)]
mod machine_type_tests {
    use super::MachineType;

    #[test]
    fn classifies_type_replies() {
        assert_eq!(MachineType::from_type_reply("\r\nESIM\r\n"), MachineType::Esim);
        assert_eq!(MachineType::from_type_reply("\r\nMSIM"), MachineType::Msim);
        assert_eq!(MachineType::from_type_reply("\r\nERROR\r\n"), MachineType::Normal);
        assert_eq!(MachineType::from_type_reply("\r\nOK\r\n"), MachineType::Unknown);
        assert_eq!(MachineType::from_type_reply(""), MachineType::Unknown);
    }

    #[test]
    fn round_trips_db_values() {
        for t in [MachineType::Normal, MachineType::Esim, MachineType::Msim, MachineType::Unknown] {
            assert_eq!(MachineType::from_db(t.as_str()), t);
        }
    }
}

#[cfg(test)]
mod registration_tests {
    use super::NetworkRegistrationStatus;

    fn parse(line: &str) -> (String, Option<String>, Option<String>) {
        let status = NetworkRegistrationStatus::from_line(line).expect(line);
        let (lac, ci) = status.location();
        (status.status_code().to_string(), lac.map(str::to_string), ci.map(str::to_string))
    }

    #[test]
    fn reads_answers_and_reports() {
        let some = |s: &str| Some(s.to_string());
        assert_eq!(parse("+CREG: 0,1"), ("1".into(), None, None));
        assert_eq!(parse("+CREG: 2,5,\"1A2B\",\"01C2D3E4\",0"), ("5".into(), some("1A2B"), some("01C2D3E4")));
        assert_eq!(parse("+CREG: 2,0"), ("0".into(), None, None));
        assert_eq!(parse("+CREG: 1,\"1A2B\",\"01C2D3E4\",0"), ("1".into(), some("1A2B"), some("01C2D3E4")));
        assert_eq!(parse("+CEREG: 1,\"0A1B\",\"01C2D3E4\",7"), ("1".into(), some("0A1B"), some("01C2D3E4")));
        assert_eq!(parse("+CEREG: 2"), ("2".into(), None, None));
        assert!(NetworkRegistrationStatus::from_line("+CREG: 1,\"1A2B\"").unwrap().is_registered());
        assert!(!NetworkRegistrationStatus::from_line("+CEREG: 0,0").unwrap().is_registered());
    }

    #[test]
    fn reads_signal_reports() {
        let signal = super::SignalQuality::from_qind("+QIND: \"csq\",23,99").unwrap();
        assert_eq!(signal.rssi(), 23);
        assert!(super::SignalQuality::from_qind("+QIND: \"act\",\"LTE\"").is_none());
        assert!(super::SignalQuality::from_qind("+QIND: SMS DONE").is_none());
    }
}

#[derive(Debug)]
pub struct ATCommand {
    pub command: String,
    pub response_tx: tokio::sync::oneshot::Sender<Result<String, io::Error>>,
    pub _priority: u8,
    pub retries: u32,
    /// True if this command's dispatch incremented the owning `Modem`'s
    /// `pending_commands` backlog counter (via `send_command_priority`), meaning
    /// `command_processor` must decrement it once this command finishes. Commands
    /// constructed directly elsewhere (e.g. `is_responsive`, `send_cops_command`,
    /// `send_command_outer_timeout`) never increment the counter, so this is
    /// `false` for those and they must NOT trigger a decrement.
    pub counted: bool,
}

#[derive(Debug, Clone)]
pub enum ConnectionState {
    Connected,
    Disconnected,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignalQuality {
    rssi: i32,
    ber: i32,
}

impl SignalQuality {
    /// `+QIND: "csq",<rssi>,<ber>` report.
    pub fn from_qind(line: &str) -> Option<Self> {
        let mut fields = line.trim().strip_prefix("+QIND:")?.split(',').map(str::trim);
        if fields.next()? != "\"csq\"" {
            return None;
        }
        Some(SignalQuality { rssi: fields.next()?.parse().ok()?, ber: fields.next()?.parse().ok()? })
    }

    pub fn from_response(response: &str) -> Option<Self> {
        response
            .lines()
            .find(|line| line.trim().starts_with("+CSQ:"))
            .and_then(|line| {
                let data = line.split(':').nth(1)?;
                let parts: Vec<&str> = data.split(',').collect();

                if parts.len() >= 2 {
                    Some(SignalQuality {
                        rssi: parts[0].trim().parse().ok()?,
                        ber: parts[1].trim().parse().ok()?,
                    })
                } else {
                    None
                }
            })
    }

    pub fn rssi(&self) -> i32 {
        self.rssi
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkRegistrationStatus {
    status: String,
    location_area_code: Option<String>,
    cell_id: Option<String>,
}

impl NetworkRegistrationStatus {
    /// Answer `+CREG: <n>,<stat>[,<lac>,<ci>[,<act>]]` or report `+CREG: <stat>[,<lac>,<ci>[,<act>]]`
    /// (also `+CEREG`); a report's second field is the quoted area code.
    fn parse_from_line(line: &str) -> Option<Self> {
        let data = line.split_once(':')?.1;
        let parts: Vec<&str> = data.split(',').map(str::trim).collect();
        let clean = |value: &&str| value.trim_matches('"').to_string();
        let report = parts.len() == 1 || parts.get(1).is_some_and(|field| field.starts_with('"'));
        let (status, rest) = if report { (parts.first()?, &parts[1..]) } else { (parts.get(1)?, &parts[2..]) };
        if status.is_empty() {
            return None;
        }
        Some(NetworkRegistrationStatus {
            status: clean(status),
            location_area_code: rest.first().map(clean),
            cell_id: rest.get(1).map(clean),
        })
    }

    /// One `+CREG:` / `+CEREG:` line, answer or unsolicited report.
    pub fn from_line(line: &str) -> Option<Self> {
        Self::parse_from_line(line)
    }

    /// Parse AT+CREG? response (CS domain — 2G/3G)
    pub fn from_response(response: &str) -> Option<Self> {
        response
            .lines()
            .find(|line| line.trim().starts_with("+CREG:"))
            .and_then(|line| Self::parse_from_line(line))
    }

    /// Parse AT+CEREG? response (EPS domain — LTE)
    pub fn from_cereg_response(response: &str) -> Option<Self> {
        response
            .lines()
            .find(|line| line.trim().starts_with("+CEREG:"))
            .and_then(|line| Self::parse_from_line(line))
    }

    pub fn status_code(&self) -> &str {
        self.status.as_str()
    }

    pub fn is_roaming(&self) -> bool {
        self.status.trim() == "5"
    }

    pub fn is_registered(&self) -> bool {
        matches!(self.status.trim(), "1" | "5")
    }

    pub fn location(&self) -> (Option<&str>, Option<&str>) {
        (self.location_area_code.as_deref(), self.cell_id.as_deref())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperatorInfo {
    operator_name: String,
    operator_id: String,
    registration_status: String,
}

impl OperatorInfo {
    pub fn from_response(response: &str) -> Option<Self> {
        response
            .lines()
            .find(|line| line.trim().starts_with("+COPS:"))
            .and_then(|line| {
                let data = line.split(':').nth(1)?;
                let parts: Vec<&str> = data.split(',').collect();

                if parts.len() >= 3 {
                    let operator = parts[2].trim().trim_matches('"').to_string();
                    Some(OperatorInfo {
                        registration_status: parts[0].trim().to_string(),
                        operator_name: operator.clone(),
                        // +COPS: <mode>,<format>,<oper>[,<AcT>]
                        // <oper> is at parts[2]; parts[3] is access technology (e.g. 7), not operator ID.
                        operator_id: operator,
                    })
                } else {
                    None
                }
            })
    }

    pub fn operator_id(&self) -> &str {
        self.operator_id.as_str()
    }

    pub fn is_operator(&self, operator_id: &str) -> bool {
        self.operator_id.trim() == operator_id
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModemInfo {
    model: String,
}

impl ModemInfo {
    /// Parse an `ATI` reply, e.g.:
    /// ```text
    /// Quectel
    /// EC25
    /// Revision: EC25EFAR06A06M4G
    /// OK
    /// ```
    /// The model is the informative line immediately before the `Revision:` line;
    /// falls back to the first informative line for single-line replies (e.g. mock data).
    pub fn from_response(response: &str) -> Option<Self> {
        let lines: Vec<&str> = response
            .lines()
            .map(|l| l.trim())
            .filter(|l| {
                !l.is_empty()
                    && !l.starts_with("AT+")
                    && !l.starts_with("ATI")
                    && !l.starts_with("OK")
                    && !l.starts_with("ERROR")
                    && !l.contains("+CME ERROR")
                    && !l.contains("+CMS ERROR")
            })
            .collect();

        let model = lines
            .iter()
            .position(|l| l.to_ascii_uppercase().starts_with("REVISION"))
            .and_then(|idx| idx.checked_sub(1))
            .and_then(|idx| lines.get(idx))
            .or_else(|| lines.first())?
            .to_string();

        if !model.is_empty() {
            Some(ModemInfo { model })
        } else {
            None
        }
    }
}
