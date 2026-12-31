//! Lengths of time as people write them, `6h` or `1h30m`.

const DAY: u64 = 24 * HOUR;
const HOUR: u64 = 60 * MINUTE;
const MINUTE: u64 = 60;

/// The seconds of `ever`. Nothing is longer, so a limit takes it like any other length, and a lease
/// of it ends at the end of time.
pub const EVER: u64 = u64::MAX;

/// The seconds in `text`: whole numbers, each with its unit out of d, h, m and s, or `ever`.
pub fn parse(text: &str) -> Result<u64, String> {
    let wrong =
        || format!("{text:?} is no length of time. write it like 6h, 90m, 2d or 1h30m, or ever");
    if text == "ever" {
        return Ok(EVER);
    }
    let mut total: u64 = 0;
    let mut rest = text;
    while !rest.is_empty() {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let count: u64 = rest[..digits].parse().map_err(|_| wrong())?;
        let unit = match rest.as_bytes().get(digits) {
            Some(b'd') => DAY,
            Some(b'h') => HOUR,
            Some(b'm') => MINUTE,
            Some(b's') => 1,
            _ => return Err(wrong()),
        };
        total = count
            .checked_mul(unit)
            .and_then(|seconds| total.checked_add(seconds))
            .ok_or_else(wrong)?;
        rest = &rest[digits + 1..];
    }
    match text {
        "" => Err(wrong()),
        _ => Ok(total),
    }
}

/// `seconds` in full, like `1h30m`. Days stay hours, as in `48h`.
pub fn exact(seconds: u64) -> String {
    if seconds == EVER {
        return "ever".to_owned();
    }
    let parts = [
        (seconds / HOUR, 'h'),
        (seconds % HOUR / MINUTE, 'm'),
        (seconds % MINUTE, 's'),
    ];
    let text: String = parts
        .iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, unit)| format!("{count}{unit}"))
        .collect();
    match text.is_empty() {
        true => "0s".to_owned(),
        false => text,
    }
}

/// The time left, as precise as it matters: `47h`, `5h52m`, `3m`, `40s`.
pub fn left(seconds: u64) -> String {
    exact(match seconds {
        EVER | 0..MINUTE => seconds,
        MINUTE..HOUR => seconds / MINUTE * MINUTE,
        _ if seconds < 10 * HOUR => seconds / MINUTE * MINUTE,
        _ => seconds / HOUR * HOUR,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_of_time_parse() {
        for (text, seconds) in [
            ("6h", 21_600),
            ("90m", 5_400),
            ("2d", 172_800),
            ("1h30m", 5_400),
            ("2s", 2),
            ("0h", 0),
            ("ever", EVER),
        ] {
            assert_eq!(parse(text), Ok(seconds), "{text}");
        }
    }

    #[test]
    fn anything_else_is_refused() {
        for text in [
            "",
            "6",
            "h",
            "6x",
            "-6h",
            "6 h",
            "1.5h",
            "6h30",
            "ever6h",
            "for ever",
            "6é",
            "99999999999999999999h",
            "999999999999999999d",
        ] {
            assert!(parse(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn the_time_left_is_as_precise_as_it_matters() {
        for (seconds, text) in [
            (172_799, "47h"),
            (36_000, "10h"),
            (21_120, "5h52m"),
            (18_000, "5h"),
            (3_600, "1h"),
            (3_599, "59m"),
            (200, "3m"),
            (40, "40s"),
            (0, "0s"),
            (EVER, "ever"),
        ] {
            assert_eq!(left(seconds), text);
        }
    }

    #[test]
    fn a_limit_reads_as_it_was_given() {
        assert_eq!(exact(172_800), "48h");
        assert_eq!(exact(5_400), "1h30m");
        assert_eq!(exact(2), "2s");
        assert_eq!(exact(EVER), "ever");
    }
}
