//! Certificate validity times (RFC 5280 section 4.1.2.5).
//!
//! UTCTime is exactly `YYMMDDHHMMSSZ` (years 50..99 are 19xx, 00..49 are 20xx) and
//! GeneralizedTime exactly `YYYYMMDDHHMMSSZ`: seconds present, `Z`, no fractions, every field
//! in range (no leap second). RFC 5280 asks CAs to use UTCTime through 2049; like webpki and Go
//! we accept either form for any year (some long-lived roots use GeneralizedTime earlier),
//! which changes no instant. Results are seconds since the Unix epoch (negative before 1970).

use crate::der::{self, Error};

/// Days from 1970-01-01 to `y-m-d` (proleptic Gregorian; Hinnant's `days_from_civil`).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn digits(s: &[u8]) -> Result<i64, Error> {
    let mut v = 0i64;
    for &c in s {
        if !c.is_ascii_digit() {
            return Err(Error);
        }
        v = v * 10 + (c - b'0') as i64;
    }
    Ok(v)
}

fn leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

/// A `Time` (`UTCTime` or `GeneralizedTime` TLV) as Unix seconds.
pub fn parse(tag: u8, v: &[u8]) -> Result<i64, Error> {
    let (year, rest) = match (tag, v.len()) {
        (der::UTC_TIME, 13) => {
            let yy = digits(&v[..2])?;
            (if yy >= 50 { 1900 + yy } else { 2000 + yy }, &v[2..])
        }
        (der::GENERALIZED_TIME, 15) => (digits(&v[..4])?, &v[4..]),
        _ => return Err(Error),
    };
    if rest[10] != b'Z' {
        return Err(Error);
    }
    let mo = digits(&rest[0..2])?;
    let d = digits(&rest[2..4])?;
    let h = digits(&rest[4..6])?;
    let mi = digits(&rest[6..8])?;
    let s = digits(&rest[8..10])?;
    let mdays = match mo {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap(year) => 29,
        2 => 28,
        _ => return Err(Error),
    };
    if d < 1 || d > mdays || h > 23 || mi > 59 || s > 59 {
        return Err(Error);
    }
    Ok(days_from_civil(year, mo, d) * 86_400 + h * 3600 + mi * 60 + s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(parse(der::UTC_TIME, b"700101000000Z"), Ok(0));
        assert_eq!(parse(der::UTC_TIME, b"491231235959Z"), Ok(2_524_607_999));
        assert_eq!(parse(der::UTC_TIME, b"500101000000Z"), Ok(-631_152_000));
        assert_eq!(
            parse(der::GENERALIZED_TIME, b"20500101000000Z"),
            Ok(2_524_608_000)
        );
        assert_eq!(parse(der::UTC_TIME, b"240229120000Z"), Ok(1_709_208_000));
        assert!(parse(der::UTC_TIME, b"230229120000Z").is_err());
        assert!(parse(der::UTC_TIME, b"7001010000Z").is_err());
        assert!(parse(der::UTC_TIME, b"700101000000+0000").is_err());
        assert!(parse(der::UTC_TIME, b"700101000060Z").is_err());
        assert!(parse(der::UTC_TIME, b"7001010000000").is_err());
        assert!(parse(der::GENERALIZED_TIME, b"19700101000000z").is_err());
        assert!(parse(der::UTC_TIME, b"701301000000Z").is_err());
        assert!(parse(der::UTC_TIME, b"700100000000Z").is_err());
        assert!(parse(der::UTC_TIME, b"7001010000 0Z").is_err());
        assert!(parse(der::GENERALIZED_TIME, b"20500101000000.5Z").is_err());
        assert!(parse(der::GENERALIZED_TIME, b"205001010000Z").is_err());
        assert!(parse(der::OCTET_STRING, b"700101000000Z").is_err());
    }
}
