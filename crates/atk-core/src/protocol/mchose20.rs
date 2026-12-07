//! MCHOSE family - the 20-byte report used by MCHOSE (迈从) 2.4G mice.
//!
//! Found on a `3554:FA09` receiver (A7 V2 PRO). The vendor collection uses the
//! same usage pair as the Compx family, but the report is 20 bytes and carries
//! report ID `0x13`, so the 17-byte matcher skips the device entirely.
//!
//! Request (20 bytes, rest zero):
//!     13 05 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
//!
//! Reply captured at 55%:
//!     13 05 01 00 0A 02 00 00 00 00 37 00 01 00 00 00 00 00 00 5D
//!                              ^^                         ^^
//!                             55%                      checksum
//!
//! The receiver ignores whatever we put in the last byte - sending `0x00`,
//! `0xFF` or a computed value all return the same answer - so no request
//! checksum is needed. The reply closes with byte 19 equal to the sum of
//! bytes 0..18 modulo 256, which is enough to reject a stale or foreign frame.
//!
//! Only report ID `0x13` accepts a write; `0x03`..`0x07` return
//! ERROR_INVALID_FUNCTION and everything else returns ERROR_INVALID_PARAMETER.
//!
//! This command exposes no cell voltage, so `millivolts` is always `None`.

use crate::{Power, QueryError, Reading};

pub const USAGE_PAGE: u16 = 0xFF02;
pub const USAGE: u16 = 0x0002;
pub const REPORT_ID: u8 = 0x13;
pub const SUB_COMMAND: u8 = 0x05;
pub const LEN: usize = 20;
pub const PERCENT_INDEX: usize = 10;
pub const STATUS_INDEX: usize = 5;

pub fn request() -> [u8; LEN] {
    let mut r = [0u8; LEN];
    r[0] = REPORT_ID;
    r[1] = SUB_COMMAND;
    r
}

pub fn parse(res: &[u8]) -> Result<Reading, QueryError> {
    if res.len() < LEN {
        return Err(QueryError::ShortReply(res.len()));
    }
    if res[0] != REPORT_ID || res[1] != SUB_COMMAND {
        return Err(QueryError::ForeignReply);
    }

    let sum: u32 = res[..LEN - 1].iter().map(|&b| b as u32).sum();
    let got = (sum & 0xFF) as u8;
    if got != res[LEN - 1] {
        return Err(QueryError::BadChecksum { got });
    }

    let percent = res[PERCENT_INDEX];
    if percent > 100 {
        return Err(QueryError::OutOfRange(percent));
    }

    // Byte 5 is 0x02 while running on battery. The charging value is inferred
    // from the Compx layout and not yet observed on a real charger, so an
    // unexpected value stays Unknown rather than guessing wrong.
    let power = match res[STATUS_INDEX] {
        0x01 => Power::Charging,
        0x02 => Power::Discharging,
        _ => Power::Unknown,
    };

    Ok(Reading {
        percent,
        millivolts: None,
        power,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured from a real 3554:FA09 receiver.
    const CAPTURE: [u8; 20] = [
        0x13, 0x05, 0x01, 0x00, 0x0A, 0x02, 0x00, 0x00, 0x00, 0x00, 0x37, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x5D,
    ];

    #[test]
    fn request_has_no_checksum() {
        let r = request();
        assert_eq!(r[0], 0x13);
        assert_eq!(r[1], 0x05);
        assert!(r[2..].iter().all(|&b| b == 0));
    }

    #[test]
    fn parses_real_capture() {
        let r = parse(&CAPTURE).unwrap();
        assert_eq!(r.percent, 55);
        assert_eq!(r.millivolts, None);
        assert_eq!(r.power, Power::Discharging);
    }

    #[test]
    fn rejects_corrupted_checksum() {
        let mut bad = CAPTURE;
        bad[19] = 0x00;
        assert!(matches!(parse(&bad), Err(QueryError::BadChecksum { .. })));
    }

    #[test]
    fn rejects_reply_to_another_command() {
        let mut other = CAPTURE;
        other[1] = 0x04;
        other[19] = (other[..19].iter().map(|&b| b as u32).sum::<u32>() & 0xFF) as u8;
        assert!(matches!(parse(&other), Err(QueryError::ForeignReply)));
    }

    #[test]
    fn rejects_out_of_range_percent() {
        let mut bad = CAPTURE;
        bad[10] = 0xFF;
        bad[19] = (bad[..19].iter().map(|&b| b as u32).sum::<u32>() & 0xFF) as u8;
        assert!(matches!(parse(&bad), Err(QueryError::OutOfRange(255))));
    }
}
