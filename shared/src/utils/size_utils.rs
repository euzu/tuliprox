use std::str::FromStr;

#[inline]
pub const fn bytes_to_megabytes(bytes: u64) -> u64 { bytes / 1_048_576 }

pub fn parse_size_base_2(size_str: &str) -> Result<u64, String> {
    let units = [
        ("TB", 1_099_511_627_776u64),  // Terabytes
        ("TIB", 1_099_511_627_776u64), // Tebibytes (alias, same multiplier)
        ("GB", 1_073_741_824u64),      // Gigabytes
        ("GIB", 1_073_741_824u64),     // Gibibytes (alias)
        ("MB", 1_048_576u64),          // Megabytes
        ("MIB", 1_048_576u64),         // Mebibytes (alias)
        ("KB", 1_024u64),              // Kilobytes
        ("KIB", 1_024u64),             // Kibibytes (alias)
        ("B", 1u64),                   // Bytes
    ];

    let size_str = size_str.trim().to_uppercase();

    for (unit, multiplier) in &units {
        if size_str.ends_with(unit) {
            let number_part = size_str[..size_str.len() - unit.len()].trim();
            let value = u64::from_str(number_part).map_err(|_| format!("Invalid size: {number_part}"))?;
            return value.checked_mul(*multiplier).ok_or_else(|| format!("Size too large: {size_str}"));
        }
    }

    u64::from_str(&size_str).map_err(|_| format!("Invalid size: {size_str}"))
}

pub fn human_readable_byte_size(bytes: u64) -> String { human_readable(bytes, 1024.0, &["B", "KB", "MB", "GB", "TB"]) }

/// Formats `value` with two decimals in the largest unit it reaches.
///
/// A value just below a unit boundary (e.g. 1 MiB - 1 byte) would round to
/// "1024.00 KB" at two decimals, so promote it to the next unit whenever
/// the rounded display would reach the base.
fn human_readable(value: u64, base: f64, units: &[&str]) -> String {
    #[allow(clippy::cast_precision_loss)]
    let mut size = value as f64;
    let mut unit_index = 0;

    while unit_index + 1 < units.len() && size >= base - 0.005 {
        size /= base;
        unit_index += 1;
    }

    format!("{size:.2} {}", units[unit_index])
}

pub fn parse_to_kbps(input: &str) -> Result<u64, String> {
    // Conversion factors to kbps as (numerator, denominator) to avoid integer truncation (e.g. KiB/s = 8.192 kbps)
    let units: &[(&str, u64, u64)] = &[
        ("KB/s", 8, 1),         // Kilobytes per second to kbps
        ("MB/s", 8000, 1),      // Megabytes per second to kbps
        ("KiB/s", 8192, 1000),  // Kibibytes per second to kbps
        ("MiB/s", 8 * 1024, 1), // Mebibytes per second to kbps
        ("kbps", 1, 1),         // Kilobits per second (already in kbps)
        ("Kbps", 1, 1),         // Kilobits per second (already in kbps)
        ("mbps", 1000, 1),      // Megabits per second to kbps
        ("Mbps", 1000, 1),      // Megabits per second to kbps
        ("Mibps", 1024, 1),     // Mebibits per second to kbps
    ];

    let speed_str = input.trim();
    if speed_str.is_empty() {
        return Ok(0);
    }
    for (unit, numerator, denominator) in units {
        if let Some(speed_unit) = speed_str.strip_suffix(unit) {
            let number_part = speed_unit.trim();
            let value = u64::from_str(number_part).map_err(|_| format!("Invalid speed: {number_part}"))?;
            return value
                .checked_mul(*numerator)
                .map(|v| (v + denominator / 2) / denominator)
                .ok_or_else(|| format!("Speed too large: {speed_str}"));
        }
    }

    u64::from_str(speed_str)
        .map_err(|_| format!("Invalid speed: {speed_str}, supported units are {}", join_unit_names(units)))
}

fn join_unit_names(units: &[(&str, u64, u64)]) -> String {
    let mut result = String::new();
    for (idx, (unit, _, _)) in units.iter().enumerate() {
        if idx > 0 {
            result.push(',');
        }
        result.push_str(unit);
    }
    result
}

pub fn human_readable_kbps(kbps: u64) -> String { human_readable(kbps, 1000.0, &["kbps", "Mbps", "Gbps", "Tbps"]) }

#[cfg(test)]
mod tests {
    use crate::utils::{human_readable_byte_size, human_readable_kbps, parse_size_base_2, parse_to_kbps};

    #[test]
    fn human_readable_promotes_when_rounding_reaches_next_unit() {
        // Just below 1 MiB / 1 Gbps: formatting with two decimals would
        // otherwise print "1024.00 KB" / "1000.00 Mbps".
        assert_eq!(human_readable_byte_size(1_048_575), "1.00 MB");
        assert_eq!(human_readable_byte_size(1_073_741_823), "1.00 GB");
        assert_eq!(human_readable_kbps(999_999), "1.00 Gbps");
        // Exact promotion threshold and non-promoting values.
        assert_eq!(human_readable_byte_size(0), "0.00 B");
        assert_eq!(human_readable_byte_size(1023), "1023.00 B");
        assert_eq!(human_readable_byte_size(1024), "1.00 KB");
        assert_eq!(human_readable_byte_size(1_048_570), "1023.99 KB");
        assert_eq!(human_readable_byte_size(1_048_571), "1.00 MB");
        assert_eq!(human_readable_byte_size(1_048_576), "1.00 MB");
        assert_eq!(human_readable_byte_size(1024_u64.pow(5)), "1024.00 TB");
        assert_eq!(human_readable_kbps(0), "0.00 kbps");
        assert_eq!(human_readable_kbps(999), "999.00 kbps");
        assert_eq!(human_readable_kbps(1000), "1.00 Mbps");
        assert_eq!(human_readable_kbps(999_994), "999.99 Mbps");
        assert_eq!(human_readable_kbps(999_995), "1.00 Gbps");
        assert_eq!(human_readable_kbps(1000_u64.pow(4)), "1000.00 Tbps");
    }

    #[test]
    fn test_parse_kpbs() {
        assert_eq!(parse_to_kbps("1KB/s").unwrap(), 8);
        assert_eq!(parse_to_kbps("1MB/s").unwrap(), 8000);
        assert_eq!(parse_to_kbps("1KiB/s").unwrap(), 8 * 1024 / 1000);
        assert_eq!(parse_to_kbps("3KiB/s").unwrap(), 25); // 24.576 rounds up, truncation would give 24
        assert_eq!(parse_to_kbps("8KiB/s").unwrap(), 66); // 65.536 rounds up, truncation would give 65
        assert_eq!(parse_to_kbps("1MiB/s").unwrap(), 8 * 1024);
        assert_eq!(parse_to_kbps("1kbps").unwrap(), 1);
        assert_eq!(parse_to_kbps("1mbps").unwrap(), 1000);
        assert_eq!(parse_to_kbps("1Kbps").unwrap(), 1);
        assert_eq!(parse_to_kbps("1Mbps").unwrap(), 1000);
        assert_eq!(parse_to_kbps("1Mibps").unwrap(), 1024);
    }

    #[test]
    fn test_parse_size_base_2_accepts_kib_mib_gib_aliases() {
        assert_eq!(parse_size_base_2("1KiB").unwrap(), 1024);
        assert_eq!(parse_size_base_2("1MiB").unwrap(), 1024 * 1024);
        assert_eq!(parse_size_base_2("1GiB").unwrap(), 1024_u64.pow(3));
        assert_eq!(parse_size_base_2("1TiB").unwrap(), 1024_u64.pow(4));
        assert_eq!(parse_size_base_2("2gib").unwrap(), 2 * 1024_u64.pow(3)); // case-insensitive
    }
}
