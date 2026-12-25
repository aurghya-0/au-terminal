//! OSC 52 clipboard requests and the base64 helpers they use.
//!
//! `au-core` never touches the system clipboard: it decodes incoming OSC 52
//! payloads into [`ClipboardRequest`]s that `au-app` drains and applies under
//! its clipboard policy, and it encodes query answers back into responses.

/// Maximum decoded clipboard payload accepted from OSC 52 (bytes).
pub const MAX_CLIPBOARD_BYTES: usize = 256 * 1024;

/// Maximum base64 length accepted from OSC 52, including padding.
pub const MAX_CLIPBOARD_BASE64: usize = MAX_CLIPBOARD_BYTES.div_ceil(3) * 4;

/// Which clipboard an OSC 52 sequence targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardTarget {
    /// The system clipboard (`c`).
    Clipboard,
    /// The primary selection (`p`).
    Primary,
    /// The select selection (`s`).
    Select,
}

impl ClipboardTarget {
    /// Maps the `Pc` parameter to a target; empty defaults to clipboard.
    pub(crate) fn from_param(param: &[u8]) -> Option<Self> {
        if param.is_empty() || param.contains(&b'c') {
            Some(Self::Clipboard)
        } else if param.contains(&b'p') {
            Some(Self::Primary)
        } else if param.contains(&b's') {
            Some(Self::Select)
        } else {
            None
        }
    }

    /// The single-character `Pc` code used in responses.
    pub fn code(self) -> char {
        match self {
            Self::Clipboard => 'c',
            Self::Primary => 'p',
            Self::Select => 's',
        }
    }
}

/// A clipboard operation requested by an application through OSC 52.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardRequest {
    /// Copy `data` (already base64-decoded) to the target clipboard.
    Set {
        /// Which clipboard to write.
        target: ClipboardTarget,
        /// Decoded bytes (usually UTF-8 text).
        data: Vec<u8>,
    },
    /// Answer with the current contents of the target clipboard.
    Query {
        /// Which clipboard to read.
        target: ClipboardTarget,
    },
}

/// Decodes standard base64. Padding is optional and ASCII whitespace is
/// ignored; invalid characters or non-zero trailing bits return `None`.
pub fn decode_base64(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    let mut padded = false;
    for &byte in input {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            padded = true;
            continue;
        }
        if padded {
            return None;
        }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((buffer >> bits) & 0xff).ok()?);
            if bits == 0 {
                buffer = 0;
            } else {
                buffer &= (1 << bits) - 1;
            }
        }
    }
    if bits >= 6 || buffer != 0 {
        return None;
    }
    Some(out)
}

/// Encodes bytes as standard base64 with padding.
pub fn encode_base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let first = u32::from(chunk.first().copied().unwrap_or(0));
        let second = u32::from(chunk.get(1).copied().unwrap_or(0));
        let third = u32::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (first << 16) | (second << 8) | third;
        for shift in [18u32, 12, 6, 0] {
            if shift == 6 && chunk.len() < 2 || shift == 0 && chunk.len() < 3 {
                out.push('=');
            } else {
                let index = usize::try_from((triple >> shift) & 0x3f).unwrap_or(0);
                out.push(char::from(ALPHABET[index]));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{ClipboardTarget, decode_base64, encode_base64};

    #[test]
    fn base64_roundtrips_padding_and_binary() {
        for data in [
            &b""[..],
            b"f",
            b"fo",
            b"foo",
            b"foob",
            b"fooba",
            b"foobar",
            &[0, 1, 2, 253, 254, 255],
        ] {
            let encoded = encode_base64(data);
            assert_eq!(decode_base64(encoded.as_bytes()).as_deref(), Some(data));
        }
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(encode_base64(b"hi"), "aGk=");
    }

    #[test]
    fn base64_rejects_malformed_payloads() {
        assert_eq!(
            decode_base64(b"aGk"),
            Some(b"hi".to_vec()),
            "padding optional"
        );
        assert_eq!(decode_base64(b"aGk=\n"), Some(b"hi".to_vec()));
        assert_eq!(decode_base64(b"a"), None);
        assert_eq!(decode_base64(b"aGk*"), None);
        assert_eq!(decode_base64(b"aGk=x"), None);
        assert_eq!(decode_base64(b"aGm="), None, "non-zero trailing bits");
    }

    #[test]
    fn clipboard_target_parsing() {
        assert_eq!(
            ClipboardTarget::from_param(b""),
            Some(ClipboardTarget::Clipboard)
        );
        assert_eq!(
            ClipboardTarget::from_param(b"c"),
            Some(ClipboardTarget::Clipboard)
        );
        assert_eq!(
            ClipboardTarget::from_param(b"p"),
            Some(ClipboardTarget::Primary)
        );
        assert_eq!(
            ClipboardTarget::from_param(b"cp"),
            Some(ClipboardTarget::Clipboard)
        );
        assert_eq!(
            ClipboardTarget::from_param(b"s"),
            Some(ClipboardTarget::Select)
        );
        assert_eq!(ClipboardTarget::from_param(b"x"), None);
        assert_eq!(ClipboardTarget::Clipboard.code(), 'c');
        assert_eq!(ClipboardTarget::Primary.code(), 'p');
        assert_eq!(ClipboardTarget::Select.code(), 's');
    }
}
