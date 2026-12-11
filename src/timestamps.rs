use anyhow::{Result, bail, ensure};
use jiff::Timestamp;
use jiff::fmt::strtime::BrokenDownTime;
use jiff::tz::Offset;
use serde::{Deserialize, Deserializer};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Profile {
    Rfc3339,
    Stored,
}

pub fn rfc3339(value: &str) -> Result<Timestamp> {
    parse(value, Profile::Rfc3339)
}

pub fn stored<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Timestamp, D::Error> {
    let value = String::deserialize(deserializer)?;
    parse(&value, Profile::Stored).map_err(serde::de::Error::custom)
}

pub fn stored_optional<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Timestamp>, D::Error> {
    Option::<String>::deserialize(deserializer)?
        .map(|value| parse(&value, Profile::Stored))
        .transpose()
        .map_err(serde::de::Error::custom)
}

fn parse(value: &str, profile: Profile) -> Result<Timestamp> {
    let value = match profile {
        Profile::Rfc3339 => value,
        Profile::Stored => value.trim(),
    };
    for separator in ['T', 't', ' '] {
        let prefix = match profile {
            Profile::Rfc3339 => format!("%Y-%m-%d{separator}%H:%M:"),
            Profile::Stored => {
                let year = if value.starts_with(['+', '-']) {
                    "%6Y"
                } else {
                    "%Y"
                };
                if separator == ' ' {
                    let (_, after_date) =
                        BrokenDownTime::parse_prefix(format!("{year} -%m -%d"), value)?;
                    if value.as_bytes().get(after_date) != Some(&b' ') {
                        continue;
                    }
                }
                format!("{year} -%m -%d{separator}%H :%M :")
            }
        };
        let Ok((before_seconds, seconds_at)) = BrokenDownTime::parse_prefix(&prefix, value) else {
            continue;
        };
        reject_leap_second(&value[seconds_at..])?;
        let body_format = format!("{prefix}%S%.f");
        let (mut body, offset_at) = BrokenDownTime::parse_prefix(&body_format, value)?;
        let offset = &value[offset_at..];
        body.set_offset(Some(parse_offset(offset, profile)?));
        if profile == Profile::Rfc3339 {
            ensure!(
                seconds_at == 17 && before_seconds.to_string(&prefix)? == value[..seconds_at],
                "unsupported RFC3339 component shape"
            );
            ensure!(
                value[seconds_at..].starts_with(&body.to_string("%S")?),
                "unsupported RFC3339 second shape"
            );
        }
        return Ok(body.to_timestamp()?);
    }
    bail!("unsupported timestamp format")
}

fn parse_offset(value: &str, profile: Profile) -> Result<Offset> {
    let value = match profile {
        Profile::Rfc3339 => value,
        Profile::Stored => value.trim(),
    };
    if value.eq_ignore_ascii_case("Z")
        || (profile == Profile::Stored && value.eq_ignore_ascii_case("UTC"))
    {
        return Ok(Offset::UTC);
    }
    for format in ["%:z", "%z"] {
        if profile == Profile::Rfc3339 && format == "%z" {
            continue;
        }
        let Ok(parsed) = BrokenDownTime::parse(format, value) else {
            continue;
        };
        let offset = parsed
            .offset()
            .expect("the offset parser supplies an offset");
        ensure!(
            offset.seconds().abs() < 86_400 && offset.seconds() % 60 == 0,
            "unsupported timestamp offset"
        );
        ensure!(
            parsed.to_string(format)? == value
                || (offset.is_zero() && matches!(value, "-00:00" | "-0000")),
            "unsupported timestamp offset shape"
        );
        return Ok(offset);
    }
    bail!("unsupported timestamp offset")
}

fn reject_leap_second(seconds: &str) -> Result<()> {
    // Jiff constrains leap seconds to 59 before exposing the parsed fields.
    ensure!(
        !seconds.trim_start().starts_with("60"),
        "leap-second timestamps are unsupported; retained state must remain unchanged"
    );
    Ok(())
}

pub fn birth(value: &str) -> Result<Timestamp> {
    let (_, seconds_at) = BrokenDownTime::parse_prefix("%a %b %d %H:%M:", value)?;
    reject_leap_second(&value[seconds_at..])?;
    let mut parsed = BrokenDownTime::parse("%a %b %d %H:%M:%S %Y", value)?;
    parsed.set_offset(Some(Offset::UTC));
    Ok(parsed.to_timestamp()?)
}

pub fn native_log(value: &str) -> Result<Timestamp> {
    let (_, seconds_at) = BrokenDownTime::parse_prefix("%Y-%m-%d %H:%M:", value)?;
    reject_leap_second(&value[seconds_at..])?;
    let (mut parsed, offset_at) = BrokenDownTime::parse_prefix("%Y-%m-%d %H:%M:%S%.f", value)?;
    ensure!(
        value[offset_at..].starts_with(['+', '-']),
        "unsupported native log offset"
    );
    parsed.set_offset(Some(parse_offset(&value[offset_at..], Profile::Stored)?));
    Ok(parsed.to_timestamp()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_wire_round_trips_preserve_nanoseconds_across_the_epoch_and_year_zero() {
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Stored {
            #[serde(deserialize_with = "stored")]
            timestamp: Timestamp,
        }
        for value in [
            "1969-12-31T23:59:59.999999999Z",
            "1970-01-01T00:00:00.000000001Z",
            "2026-12-10T12:34:56.100000000Z",
            "0000-01-01T00:00:00Z",
            "-000001-12-31T23:59:59.123456789Z",
        ] {
            let record: Stored =
                serde_json::from_value(serde_json::json!({"timestamp": value})).unwrap();
            let expected = value.parse::<Timestamp>().unwrap();
            assert_eq!(record.timestamp.as_nanosecond(), expected.as_nanosecond());
            let stored = serde_json::to_value(record).unwrap();
            let restored: Stored = serde_json::from_value(stored).unwrap();
            assert_eq!(restored.timestamp.as_nanosecond(), expected.as_nanosecond());
        }
    }

    #[test]
    fn profiles_preserve_instants_without_adding_temporal_grammar() {
        for value in [
            "2026-12-10T12:34:56.123456789Z",
            "2026-12-10t12:34:56.123456789z",
            "2026-12-10 07:34:56.123456789-05:00",
        ] {
            assert_eq!(
                rfc3339(value).unwrap(),
                "2026-12-10T12:34:56.123456789Z"
                    .parse::<Timestamp>()
                    .unwrap()
            );
        }
        assert_eq!(
            rfc3339("2026-12-10T12:34:56-00:00").unwrap(),
            rfc3339("2026-12-10T12:34:56Z").unwrap()
        );
        for value in [
            "2026-12-10T12:34Z",
            "2026-12-10T12:34:56+00",
            "2026-12-10T12:34:56Z[UTC]",
            "2026-12-10T12:34:56+00:00:00",
            "2026-12-10T12:34:56+25:00",
            "2016-12-31T23:59:60Z",
            "2026-12-1012:34:56Z",
            "2026-12-10\t12:34:56Z",
        ] {
            assert!(rfc3339(value).is_err(), "accepted unsupported {value}");
            assert!(parse(value, Profile::Stored).is_err());
        }
        for value in [
            "2026-12-10T12:34:56UTC",
            "2026-12-10T12:34:56+0000",
            "2026-12-10T12:34:56Z ",
            "2026-1-2T3:4:5Z",
        ] {
            assert!(rfc3339(value).is_err());
            assert!(
                parse(value, Profile::Stored).is_ok(),
                "refused legacy {value}"
            );
        }
    }
}
