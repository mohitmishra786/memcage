//! Sizes, durations, and machine profiles on the command line.

use std::time::Duration;

use memcage_core::{MachineProfile, MemcageError, Result};

const MIB: u64 = 1024 * 1024;

fn invalid(what: &str, text: &str, examples: &str) -> MemcageError {
    MemcageError::InvalidOption(format!(
        "{what} {text:?}, expected something like {examples}"
    ))
}

/// Splits a whole number from its unit.
fn split(text: &str) -> Option<(u64, String)> {
    let digits = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(digits);
    Some((number.parse().ok()?, unit.to_ascii_lowercase()))
}

/// Parses a size in bytes, with an optional binary unit.
pub fn parse_bytes(text: &str) -> Result<u64> {
    let error = || invalid("size", text, "10g, 512m, or 1048576");
    let (number, unit) = split(text).ok_or_else(error)?;
    let shift = match unit.as_str() {
        "" | "b" => 0,
        "k" | "kb" | "kib" => 10,
        "m" | "mb" | "mib" => 20,
        "g" | "gb" | "gib" => 30,
        "t" | "tb" | "tib" => 40,
        _ => return Err(error()),
    };
    number.checked_mul(1 << shift).ok_or_else(error)
}

/// Parses an amount of memory to MiB.
pub fn parse_memory_mb(text: &str) -> Result<u64> {
    let megabytes = parse_bytes(text)? / MIB;
    if megabytes == 0 {
        return Err(invalid("memory size", text, "4g or 512m"));
    }
    Ok(megabytes)
}

/// Parses a duration. Without a unit, the number is in seconds.
pub fn parse_duration(text: &str) -> Result<Duration> {
    let error = || invalid("duration", text, "30m, 90s, or 100ms");
    let (number, unit) = split(text).ok_or_else(error)?;
    let seconds = match unit.as_str() {
        "ms" => return Ok(Duration::from_millis(number)),
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        _ => return Err(error()),
    };
    // Limits are stored in milliseconds.
    let milliseconds = number.checked_mul(seconds * 1000).ok_or_else(error)?;
    Ok(Duration::from_millis(milliseconds))
}

/// Parses the memory size of a machine to its profile.
pub fn parse_machine(text: &str) -> Result<MachineProfile> {
    parse_memory_mb(text).map(MachineProfile::from_total_mb)
}

/// Formats a size with one decimal.
#[expect(
    clippy::cast_precision_loss,
    reason = "one decimal needs less precision than that"
)]
pub fn format_bytes(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = "B";
    for larger in ["KiB", "MiB", "GiB", "TiB"] {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = larger;
    }
    if unit == "B" {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {unit}")
    }
}

/// Formats an amount of memory in MiB.
pub fn format_mb(megabytes: u64) -> String {
    format_bytes(megabytes.saturating_mul(MIB))
}

/// Formats an age with its two largest units.
pub fn format_age(seconds: u64) -> String {
    let (minutes, hours, days) = (seconds / 60, seconds / 3600, seconds / 86_400);
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{minutes}m{:02}s", seconds % 60),
        3600..86_400 => format!("{hours}h{:02}m", minutes % 60),
        _ => format!("{days}d{:02}h", hours % 24),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_use_binary_units() {
        for (text, bytes) in [
            ("0", 0),
            ("1048576", 1 << 20),
            ("512m", 512 << 20),
            ("4G", 4 << 30),
            ("4GiB", 4 << 30),
            ("1tb", 1 << 40),
        ] {
            assert_eq!(parse_bytes(text).unwrap(), bytes, "{text}");
        }
        for bad in ["", "g", "-1g", "1.5g", "4 g", "4x", "99999999999t"] {
            assert!(parse_bytes(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_forgotten_unit_of_memory_is_an_error() {
        assert_eq!(parse_memory_mb("4g").unwrap(), 4096);
        for bad in ["4", "4096", "0g"] {
            assert!(parse_memory_mb(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_machine("16g").unwrap(), MachineProfile::Ram16Gb);
        let custom = MachineProfile::Custom { total_mb: 24_576 };
        assert_eq!(parse_machine("24g").unwrap(), custom);
    }

    #[test]
    fn durations_have_units() {
        for (text, milliseconds) in [
            ("100ms", 100),
            ("90", 90_000),
            ("90s", 90_000),
            ("30m", 1_800_000),
            ("2h", 7_200_000),
        ] {
            let expected = Duration::from_millis(milliseconds);
            assert_eq!(parse_duration(text).unwrap(), expected, "{text}");
        }
        for bad in [
            "",
            "m",
            "1d",
            "-1",
            "18446744073709551615h",
            "18446744073709551615s",
        ] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn output_is_readable() {
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_mb(6554), "6.4 GiB");
        for (seconds, text) in [
            (59, "59s"),
            (61, "1m01s"),
            (3700, "1h01m"),
            (90_000, "1d01h"),
        ] {
            assert_eq!(format_age(seconds), text);
        }
    }
}
