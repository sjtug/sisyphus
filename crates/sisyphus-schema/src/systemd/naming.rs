use std::fmt;

/// Maximum length of a systemd unit name in bytes (`UNIT_NAME_MAX - 1`).
pub const MAX_UNIT_NAME_LEN: usize = 255;

const TEMPLATE_SUFFIX: &str = "@.service";
const UNIT_SUFFIX: &str = ".service";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamingError {
    EmptyInstance,
    InvalidTemplate(String),
    UnitNameTooLong { len: usize, max: usize },
    UnitMismatch { unit: String, template: String },
    InvalidChar { byte: u8, pos: usize },
    MalformedEscape { pos: usize },
    NonCanonicalEscape { pos: usize },
    InvalidUtf8,
}

impl fmt::Display for NamingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyInstance => write!(f, "systemd instance name must not be empty"),
            Self::InvalidTemplate(t) => write!(f, "invalid systemd service template: {t:?}"),
            Self::UnitNameTooLong { len, max } => {
                write!(
                    f,
                    "systemd unit name length {len} exceeds maximum {max} bytes"
                )
            }
            Self::UnitMismatch { unit, template } => {
                write!(f, "unit {unit:?} does not match template {template:?}")
            }
            Self::InvalidChar { byte, pos } => {
                write!(
                    f,
                    "invalid byte 0x{byte:02x} in encoded instance at offset {pos}"
                )
            }
            Self::MalformedEscape { pos } => {
                write!(
                    f,
                    "malformed escape sequence in encoded instance at offset {pos}"
                )
            }
            Self::NonCanonicalEscape { pos } => {
                write!(
                    f,
                    "non-canonical escape sequence in encoded instance at offset {pos}"
                )
            }
            Self::InvalidUtf8 => write!(f, "decoded instance bytes are not valid UTF-8"),
        }
    }
}

impl std::error::Error for NamingError {}

#[inline]
const fn is_passthrough_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'.' || b == b'-'
}

#[inline]
const fn is_template_prefix_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'_' | b'-')
}

#[inline]
const fn from_lower_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

#[inline]
const fn is_upper_hex(b: u8) -> bool {
    matches!(b, b'A'..=b'F')
}

/// Validates a systemd template service name (e.g. `"sisyphus-sync@.service"`) and returns its prefix
/// before `"@.service"`.
pub fn validate_template(template: &str) -> Result<&str, NamingError> {
    let Some(prefix) = template.strip_suffix(TEMPLATE_SUFFIX) else {
        return Err(NamingError::InvalidTemplate(template.to_owned()));
    };
    if prefix.is_empty() || !prefix.bytes().all(is_template_prefix_byte) {
        return Err(NamingError::InvalidTemplate(template.to_owned()));
    }
    if template.len() > MAX_UNIT_NAME_LEN {
        return Err(NamingError::UnitNameTooLong {
            len: template.len(),
            max: MAX_UNIT_NAME_LEN,
        });
    }
    Ok(prefix)
}

/// Encodes a non-empty UTF-8 repository name into a strictly canonical systemd instance string.
///
/// Encoding rules:
/// - `[a-zA-Z0-9.-]` pass through unchanged.
/// - `_` -> `__`
/// - `/` -> `_s`
/// - any other UTF-8 byte `b` -> `_x{:02x}` (lowercase hex)
pub fn encode_instance(repo: &str) -> Result<String, NamingError> {
    if repo.is_empty() {
        return Err(NamingError::EmptyInstance);
    }

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(repo.len());
    for b in repo.bytes() {
        if is_passthrough_byte(b) {
            out.push(b as char);
        } else if b == b'_' {
            out.push_str("__");
        } else if b == b'/' {
            out.push_str("_s");
        } else {
            out.push_str("_x");
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    Ok(out)
}

/// Decodes a strictly canonical encoded systemd instance string back into the original UTF-8
/// repository name.
///
/// Rejects empty strings, unescaped characters outside `[a-zA-Z0-9.-]`, malformed escapes,
/// non-canonical escapes (such as uppercase hex or `_x` for bytes that have shorter canonical
/// forms), and invalid UTF-8 byte sequences.
pub fn decode_instance(instance: &str) -> Result<String, NamingError> {
    if instance.is_empty() {
        return Err(NamingError::EmptyInstance);
    }

    let bytes = instance.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if is_passthrough_byte(b) {
            out.push(b);
            i += 1;
        } else if b == b'_' {
            let esc_pos = i;
            i += 1;
            if i >= bytes.len() {
                return Err(NamingError::MalformedEscape { pos: esc_pos });
            }
            match bytes[i] {
                b'_' => {
                    out.push(b'_');
                    i += 1;
                }
                b's' => {
                    out.push(b'/');
                    i += 1;
                }
                b'x' => {
                    if i + 2 >= bytes.len() {
                        return Err(NamingError::MalformedEscape { pos: esc_pos });
                    }
                    let hi_b = bytes[i + 1];
                    let lo_b = bytes[i + 2];
                    let (Some(hi), Some(lo)) = (from_lower_hex(hi_b), from_lower_hex(lo_b)) else {
                        if (hi_b.is_ascii_hexdigit() && lo_b.is_ascii_hexdigit())
                            && (is_upper_hex(hi_b) || is_upper_hex(lo_b))
                        {
                            return Err(NamingError::NonCanonicalEscape { pos: esc_pos });
                        }
                        return Err(NamingError::MalformedEscape { pos: esc_pos });
                    };
                    let decoded = (hi << 4) | lo;
                    if is_passthrough_byte(decoded) || decoded == b'_' || decoded == b'/' {
                        return Err(NamingError::NonCanonicalEscape { pos: esc_pos });
                    }
                    out.push(decoded);
                    i += 3;
                }
                _ => return Err(NamingError::MalformedEscape { pos: esc_pos }),
            }
        } else {
            return Err(NamingError::InvalidChar { byte: b, pos: i });
        }
    }

    String::from_utf8(out).map_err(|_| NamingError::InvalidUtf8)
}

/// Builds a validated systemd instance unit name (e.g. `"sisyphus-sync@a_s__b.service"`).
pub fn unit_name(template: &str, repo: &str) -> Result<String, NamingError> {
    let prefix = validate_template(template)?;
    let encoded = encode_instance(repo)?;
    let total_len = prefix.len() + 1 + encoded.len() + UNIT_SUFFIX.len();
    if total_len > MAX_UNIT_NAME_LEN {
        return Err(NamingError::UnitNameTooLong {
            len: total_len,
            max: MAX_UNIT_NAME_LEN,
        });
    }
    let mut unit = String::with_capacity(total_len);
    unit.push_str(prefix);
    unit.push('@');
    unit.push_str(&encoded);
    unit.push_str(UNIT_SUFFIX);
    Ok(unit)
}

/// Builds a validated systemd glob pattern for listing template instances
/// (e.g. `"sisyphus-sync@*.service"`).
pub fn unit_list_pattern(template: &str) -> Result<String, NamingError> {
    let prefix = validate_template(template)?;
    let total_len = prefix.len() + 2 + UNIT_SUFFIX.len();
    if total_len > MAX_UNIT_NAME_LEN {
        return Err(NamingError::UnitNameTooLong {
            len: total_len,
            max: MAX_UNIT_NAME_LEN,
        });
    }
    let mut pattern = String::with_capacity(total_len);
    pattern.push_str(prefix);
    pattern.push_str("@*.service");
    Ok(pattern)
}

/// Extracts and decodes the repository name from a systemd unit name matching `template`.
pub fn repo_from_unit_name(template: &str, unit: &str) -> Result<String, NamingError> {
    let prefix = validate_template(template)?;
    if unit.len() > MAX_UNIT_NAME_LEN {
        return Err(NamingError::UnitNameTooLong {
            len: unit.len(),
            max: MAX_UNIT_NAME_LEN,
        });
    }

    let Some(rest) = unit.strip_prefix(prefix) else {
        return Err(NamingError::UnitMismatch {
            unit: unit.to_owned(),
            template: template.to_owned(),
        });
    };
    let Some(rest) = rest.strip_prefix('@') else {
        return Err(NamingError::UnitMismatch {
            unit: unit.to_owned(),
            template: template.to_owned(),
        });
    };
    let Some(encoded) = rest.strip_suffix(UNIT_SUFFIX) else {
        return Err(NamingError::UnitMismatch {
            unit: unit.to_owned(),
            template: template.to_owned(),
        });
    };

    decode_instance(encoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    const TEMPLATE: &str = "sisyphus-sync@.service";

    #[test]
    fn roundtrip_common_and_tricky_names() {
        let cases = [
            ("kali", "kali"),
            ("kali-images", "kali-images"),
            ("crates.io", "crates.io"),
            (".mirrorz", ".mirrorz"),
            ("flutter_infra", "flutter__infra"),
            ("dragonflybsd/dports", "dragonflybsd_sdports"),
            (
                "git/lean4-packages/mathlib4",
                "git_slean4-packages_smathlib4",
            ),
            ("a/_b", "a_s__b"),
            ("a_/b", "a___sb"),
            ("a__b", "a____b"),
            ("a_sb", "a__sb"),
            ("a_xb", "a__xb"),
            ("a_x20b", "a__x20b"),
            ("a b:c@d+e", "a_x20b_x3ac_x40d_x2be"),
            (
                "mirror/中文/テスト",
                "mirror_s_xe4_xb8_xad_xe6_x96_x87_s_xe3_x83_x86_xe3_x82_xb9_xe3_x83_x88",
            ),
        ];

        for (repo, expected_encoded) in cases {
            let encoded = encode_instance(repo).unwrap();
            assert_eq!(encoded, expected_encoded, "encode({repo:?})");
            let decoded = decode_instance(&encoded).unwrap();
            assert_eq!(decoded, repo, "decode({encoded:?})");

            let unit = unit_name(TEMPLATE, repo).unwrap();
            assert_eq!(unit, format!("sisyphus-sync@{expected_encoded}.service"));
            assert_eq!(repo_from_unit_name(TEMPLATE, &unit).unwrap(), repo);
        }
    }

    #[test]
    fn collision_freedom_for_similar_inputs() {
        let inputs = [
            "a/_b", "a_/b", "a__b", "a_sb", "a_xb", "a_s__b", "a___sb", "a/", "a_", "a_s", "a__",
            "a_x20", "a ", "/", "_", "_s", "__", "_x2f", "_x5f",
        ];

        let mut seen = HashSet::new();
        for input in inputs {
            let encoded = encode_instance(input).unwrap();
            assert!(
                seen.insert(encoded.clone()),
                "collision for input {input:?} -> {encoded:?}"
            );
            assert_eq!(decode_instance(&encoded).unwrap(), input);
        }
    }

    #[test]
    fn exhaustive_ascii_bytes_roundtrip_and_canonical() {
        let mut seen = HashSet::new();
        for b in 0u8..=127 {
            let buf = [b];
            let s = std::str::from_utf8(&buf).unwrap();
            let encoded = encode_instance(s).unwrap();
            assert!(
                encoded
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-')),
                "encoded byte 0x{b:02x} produced invalid char in {encoded:?}"
            );
            assert!(seen.insert(encoded.clone()), "collision for byte 0x{b:02x}");
            assert_eq!(decode_instance(&encoded).unwrap(), s);

            // Any _xHH encoding of passthrough, '_', or '/' must be rejected as non-canonical.
            let hex_form = format!("_x{b:02x}");
            if is_passthrough_byte(b) || b == b'_' || b == b'/' {
                assert_eq!(
                    decode_instance(&hex_form),
                    Err(NamingError::NonCanonicalEscape { pos: 0 }),
                    "hex form {hex_form:?} should be rejected as non-canonical"
                );
            } else {
                assert_eq!(encoded, hex_form);
            }
        }
    }

    #[test]
    fn unit_list_pattern_valid_and_invalid() {
        assert_eq!(
            unit_list_pattern(TEMPLATE).unwrap(),
            "sisyphus-sync@*.service"
        );
        assert_eq!(
            unit_list_pattern("sjtug.sisyphus:sync_1@.service").unwrap(),
            "sjtug.sisyphus:sync_1@*.service"
        );
    }

    #[test]
    fn rejects_empty_instance() {
        assert_eq!(encode_instance(""), Err(NamingError::EmptyInstance));
        assert_eq!(decode_instance(""), Err(NamingError::EmptyInstance));
        assert_eq!(unit_name(TEMPLATE, ""), Err(NamingError::EmptyInstance));
        assert_eq!(
            repo_from_unit_name(TEMPLATE, "sisyphus-sync@.service"),
            Err(NamingError::EmptyInstance)
        );
    }

    #[test]
    fn rejects_invalid_templates() {
        let bad_templates = [
            "",
            "@.service",
            "sisyphus-sync.service",
            "sisyphus-sync@.socket",
            "sisyphus-sync@foo.service",
            "sisyphus@sync@.service",
            "sisyphus-%s@.service",
            "sisyphus-sync%i@.service",
            "sisyphus sync@.service",
            "sisyphus/sync@.service",
            "sisyphus*@.service",
            "sisyphus-中文@.service",
        ];

        for tmpl in bad_templates {
            assert!(
                matches!(
                    validate_template(tmpl),
                    Err(NamingError::InvalidTemplate(_))
                ),
                "expected InvalidTemplate for {tmpl:?}"
            );
            assert!(
                matches!(
                    unit_name(tmpl, "kali"),
                    Err(NamingError::InvalidTemplate(_))
                ),
                "unit_name should reject {tmpl:?}"
            );
            assert!(
                matches!(
                    unit_list_pattern(tmpl),
                    Err(NamingError::InvalidTemplate(_))
                ),
                "unit_list_pattern should reject {tmpl:?}"
            );
            assert!(
                matches!(
                    repo_from_unit_name(tmpl, "sisyphus-sync@kali.service"),
                    Err(NamingError::InvalidTemplate(_))
                ),
                "repo_from_unit_name should reject {tmpl:?}"
            );
        }
    }

    #[test]
    fn rejects_unit_mismatch() {
        let mismatches = [
            "other@kali.service",
            "sisyphus-sync@kali.socket",
            "sisyphus-sync-kali.service",
            "sisyphus-sync@kali",
        ];
        for unit in mismatches {
            assert!(
                matches!(
                    repo_from_unit_name(TEMPLATE, unit),
                    Err(NamingError::UnitMismatch { .. })
                ),
                "expected UnitMismatch for {unit:?}"
            );
        }
    }

    #[test]
    fn rejects_malformed_noncanonical_and_invalid_utf8_escapes() {
        // Malformed escapes
        for bad in [
            "_", "a_", "_a", "_S", "_X20", "_x", "_x2", "a_x2", "_xzz", "_x2g",
        ] {
            assert!(
                matches!(
                    decode_instance(bad),
                    Err(NamingError::MalformedEscape { .. })
                ),
                "expected MalformedEscape for {bad:?}"
            );
        }

        // Invalid raw characters outside [a-zA-Z0-9._-]
        for bad in ["a/b", "a b", "a@b", "a:b", "a+b", "中文", "a\0b"] {
            assert!(
                matches!(decode_instance(bad), Err(NamingError::InvalidChar { .. })),
                "expected InvalidChar for {bad:?}"
            );
        }

        // Non-canonical escapes: uppercase hex or _x for bytes with canonical forms
        for bad in [
            "_x2A", // uppercase hex for '*'
            "_x2F", // uppercase hex for '/'
            "_x3A", // uppercase hex for ':'
            "_x61", // 'a' (passthrough)
            "_x41", // 'A' (passthrough)
            "_x30", // '0' (passthrough)
            "_x2e", // '.' (passthrough)
            "_x2d", // '-' (passthrough)
            "_x5f", // '_' (must be __)
            "_x2f", // '/' (must be _s)
        ] {
            assert!(
                matches!(
                    decode_instance(bad),
                    Err(NamingError::NonCanonicalEscape { .. })
                ),
                "expected NonCanonicalEscape for {bad:?}"
            );
        }

        // Invalid UTF-8 sequences
        for bad in ["_xff", "_x80", "_xc3_x28", "ok_xfe"] {
            assert_eq!(
                decode_instance(bad),
                Err(NamingError::InvalidUtf8),
                "expected InvalidUtf8 for {bad:?}"
            );
        }
    }

    #[test]
    fn enforces_systemd_255_byte_unit_name_limit() {
        // "sisyphus-sync@.service" is 22 bytes -> max encoded instance length is 233 bytes.
        let max_instance = "a".repeat(MAX_UNIT_NAME_LEN - TEMPLATE.len());
        let ok_unit = unit_name(TEMPLATE, &max_instance).unwrap();
        assert_eq!(ok_unit.len(), MAX_UNIT_NAME_LEN);
        assert_eq!(
            repo_from_unit_name(TEMPLATE, &ok_unit).unwrap(),
            max_instance
        );

        let too_long_instance = "a".repeat(MAX_UNIT_NAME_LEN - TEMPLATE.len() + 1);
        assert_eq!(
            unit_name(TEMPLATE, &too_long_instance),
            Err(NamingError::UnitNameTooLong {
                len: MAX_UNIT_NAME_LEN + 1,
                max: MAX_UNIT_NAME_LEN,
            })
        );

        let too_long_unit = format!("sisyphus-sync@{too_long_instance}.service");
        assert_eq!(
            repo_from_unit_name(TEMPLATE, &too_long_unit),
            Err(NamingError::UnitNameTooLong {
                len: MAX_UNIT_NAME_LEN + 1,
                max: MAX_UNIT_NAME_LEN,
            })
        );

        // Escaped expansion can push a shorter repo over 255 bytes:
        // 60 spaces -> 60 * 4 = 240 encoded bytes -> 257-byte unit name.
        let expanded_too_long = " ".repeat(60);
        assert_eq!(
            unit_name(TEMPLATE, &expanded_too_long),
            Err(NamingError::UnitNameTooLong {
                len: TEMPLATE.len() + 240,
                max: MAX_UNIT_NAME_LEN,
            })
        );

        // Template length boundary:
        // 245-byte prefix + "@.service" (9) = 254 bytes -> pattern is 255 bytes, 1-byte repo -> 255 bytes.
        let tmpl_254 = format!(
            "{}@.service",
            "p".repeat(MAX_UNIT_NAME_LEN - TEMPLATE_SUFFIX.len() - 1)
        );
        assert_eq!(tmpl_254.len(), MAX_UNIT_NAME_LEN - 1);
        assert_eq!(
            unit_list_pattern(&tmpl_254).unwrap().len(),
            MAX_UNIT_NAME_LEN
        );
        assert_eq!(unit_name(&tmpl_254, "x").unwrap().len(), MAX_UNIT_NAME_LEN);
        assert_eq!(
            unit_name(&tmpl_254, "xy"),
            Err(NamingError::UnitNameTooLong {
                len: MAX_UNIT_NAME_LEN + 1,
                max: MAX_UNIT_NAME_LEN,
            })
        );

        // 255-byte template -> pattern would be 256 bytes, any non-empty instance >= 256 bytes.
        let tmpl_255 = format!(
            "{}@.service",
            "p".repeat(MAX_UNIT_NAME_LEN - TEMPLATE_SUFFIX.len())
        );
        assert_eq!(tmpl_255.len(), MAX_UNIT_NAME_LEN);
        assert_eq!(
            unit_list_pattern(&tmpl_255),
            Err(NamingError::UnitNameTooLong {
                len: MAX_UNIT_NAME_LEN + 1,
                max: MAX_UNIT_NAME_LEN,
            })
        );
        assert_eq!(
            unit_name(&tmpl_255, "x"),
            Err(NamingError::UnitNameTooLong {
                len: MAX_UNIT_NAME_LEN + 1,
                max: MAX_UNIT_NAME_LEN,
            })
        );

        // 256-byte template itself rejected.
        let tmpl_256 = format!(
            "{}@.service",
            "p".repeat(MAX_UNIT_NAME_LEN - TEMPLATE_SUFFIX.len() + 1)
        );
        assert_eq!(
            validate_template(&tmpl_256),
            Err(NamingError::UnitNameTooLong {
                len: MAX_UNIT_NAME_LEN + 1,
                max: MAX_UNIT_NAME_LEN,
            })
        );
    }
}
