use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SizeParseError {
    pub input: String,
    pub reason: &'static str,
}

impl fmt::Display for SizeParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid byte size {:?}: {}", self.input, self.reason)
    }
}

impl std::error::Error for SizeParseError {}

/// Parses a human-readable byte size string (e.g. `"512MiB"`, `"2G"`, `"1024"`, `"1.5GiB"`).
///
/// Supports decimal SI units (`B`, `K`/`KB`, `M`/`MB`, `G`/`GB`, `T`/`TB`) as powers of 1000
/// and binary IEC units (`Ki`/`KiB`, `Mi`/`MiB`, `Gi`/`GiB`, `Ti`/`TiB`) as powers of 1024.
/// Rejects empty strings, zero, negative values, NUL bytes, unknown units, and `u64` overflow.
pub fn parse_human_size(input: &str) -> Result<u64, SizeParseError> {
    let err = |reason: &'static str| SizeParseError {
        input: input.to_owned(),
        reason,
    };

    if input.contains('\0') {
        return Err(err("must not contain NUL bytes"));
    }

    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(err("must not be empty"));
    }

    // Split leading numeric portion (ASCII digits and at most one '.') from unit suffix.
    let mut split_idx = 0;
    let mut seen_dot = false;
    let mut seen_digit = false;
    for (idx, ch) in trimmed.char_indices() {
        if ch.is_ascii_digit() {
            seen_digit = true;
            split_idx = idx + ch.len_utf8();
        } else if ch == '.' && !seen_dot {
            seen_dot = true;
            split_idx = idx + ch.len_utf8();
        } else {
            break;
        }
    }

    if !seen_digit {
        return Err(err("missing numeric value"));
    }

    let num_str = &trimmed[..split_idx];
    let unit_str = trimmed[split_idx..].trim();

    let multiplier: u64 = match unit_str.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" => 1_000,
        "ki" | "kib" => 1_024,
        "m" | "mb" => 1_000_000,
        "mi" | "mib" => 1_048_576,
        "g" | "gb" => 1_000_000_000,
        "gi" | "gib" => 1_073_741_824,
        "t" | "tb" => 1_000_000_000_000,
        "ti" | "tib" => 1_099_511_627_776,
        _ => return Err(err("unknown size unit")),
    };

    let bytes = if !seen_dot {
        let whole: u64 = num_str.parse().map_err(|_| err("integer overflow"))?;
        whole
            .checked_mul(multiplier)
            .ok_or_else(|| err("byte size overflow"))?
    } else {
        let value: f64 = num_str.parse().map_err(|_| err("invalid decimal number"))?;
        if !value.is_finite() || value < 0.0 {
            return Err(err("invalid decimal number"));
        }
        let scaled = value * (multiplier as f64);
        if !scaled.is_finite() || scaled < 0.0 || scaled >= (u64::MAX as f64) {
            return Err(err("byte size overflow"));
        }
        scaled.round() as u64
    };

    if bytes == 0 {
        return Err(err("size must be greater than zero"));
    }

    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_decimal_and_binary_units() {
        assert_eq!(parse_human_size("1").unwrap(), 1);
        assert_eq!(parse_human_size("512B").unwrap(), 512);
        assert_eq!(parse_human_size("10K").unwrap(), 10_000);
        assert_eq!(parse_human_size("10KB").unwrap(), 10_000);
        assert_eq!(parse_human_size("10KiB").unwrap(), 10_240);
        assert_eq!(parse_human_size("256M").unwrap(), 256_000_000);
        assert_eq!(parse_human_size("256MiB").unwrap(), 268_435_456);
        assert_eq!(parse_human_size("4G").unwrap(), 4_000_000_000);
        assert_eq!(parse_human_size("4GiB").unwrap(), 4_294_967_296);
        assert_eq!(parse_human_size("1T").unwrap(), 1_000_000_000_000);
        assert_eq!(parse_human_size("1TiB").unwrap(), 1_099_511_627_776);
        assert_eq!(parse_human_size(" 1.5 GiB ").unwrap(), 1_610_612_736);
        assert_eq!(parse_human_size("2mib").unwrap(), 2_097_152);
    }

    #[test]
    fn rejects_invalid_sizes() {
        for bad in [
            "",
            "   ",
            "0",
            "0B",
            "0MiB",
            "-10M",
            "MiB",
            "1.2.3M",
            "10XB",
            "10M\0",
            "99999999999999TiB",
        ] {
            assert!(parse_human_size(bad).is_err(), "expected error for {bad:?}");
        }
    }
}
