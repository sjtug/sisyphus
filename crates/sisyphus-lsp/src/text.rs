//! UTF-8 byte offset <-> LSP UTF-16 `Position`/`Range` conversions and
//! `file://` URI <-> `PathBuf` helpers.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use lsp_types::{Position, Range, Uri};
use sisyphus_schema::inspect::ByteSpan;

/// Precomputed line start byte offsets for fast offset <-> LSP UTF-16 position conversion.
#[derive(Debug, Clone)]
pub struct LineIndex {
    line_starts: Vec<usize>,
    len: usize,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let mut line_starts = vec![0];
        for (idx, b) in text.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self {
            line_starts,
            len: text.len(),
        }
    }

    pub fn position(&self, text: &str, offset: usize) -> Position {
        let clamped = offset.min(self.len);
        let line_idx = match self.line_starts.binary_search(&clamped) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let line_start = self.line_starts[line_idx];
        let slice = text.get(line_start..clamped).unwrap_or("");
        let utf16_col: u32 = slice.chars().map(|c| c.len_utf16() as u32).sum();
        Position {
            line: line_idx as u32,
            character: utf16_col,
        }
    }

    pub fn range(&self, text: &str, span: ByteSpan) -> Range {
        Range {
            start: self.position(text, span.start),
            end: self.position(text, span.end),
        }
    }

    pub fn offset(&self, text: &str, pos: Position) -> usize {
        let line_idx = pos.line as usize;
        let Some(&line_start) = self.line_starts.get(line_idx) else {
            return self.len;
        };
        let line_end = self
            .line_starts
            .get(line_idx + 1)
            .copied()
            .unwrap_or(self.len);
        let line_slice = text.get(line_start..line_end).unwrap_or("");
        let mut utf16 = 0u32;
        for (rel, ch) in line_slice.char_indices() {
            if ch == '\n' || ch == '\r' || utf16 >= pos.character {
                return line_start + rel;
            }
            utf16 += ch.len_utf16() as u32;
        }
        line_start + line_slice.trim_end_matches(['\r', '\n']).len()
    }
}

/// Converts a `file://` LSP `Uri` into a local filesystem `PathBuf`.
pub fn uri_to_path(uri: &Uri) -> Option<PathBuf> {
    let raw = uri.as_str();
    let rest = raw.strip_prefix("file://")?;
    let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path_part.starts_with('/') {
        return None;
    }
    let decoded = percent_decode(path_part)?;
    Some(PathBuf::from(decoded))
}

/// Converts an absolute local `Path` into a `file://` LSP `Uri`.
pub fn path_to_uri(path: &Path) -> Option<Uri> {
    let s = path.to_str()?;
    let encoded = percent_encode_path(s);
    Uri::from_str(&format!("file://{encoded}")).ok()
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_encode_path(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        let keep =
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b':');
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_utf16_positions_with_multibyte_chars() {
        let text = "// 中文注释\n(rsync)repo \"alpine\"\n";
        let idx = LineIndex::new(text);
        let pos = idx.position(text, text.find("repo").unwrap());
        assert_eq!(pos, Position::new(1, 7));
        assert_eq!(idx.offset(text, pos), text.find("repo").unwrap());
    }

    #[test]
    fn roundtrips_file_uri_with_spaces() {
        let p = Path::new("/tmp/my repo/config.kdl");
        let u = path_to_uri(p).expect("uri");
        assert_eq!(u.as_str(), "file:///tmp/my%20repo/config.kdl");
        assert_eq!(uri_to_path(&u).as_deref(), Some(p));
    }
}
