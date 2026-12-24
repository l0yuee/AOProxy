//! URL 的百分号编码与解码（RFC 3986 §2.1）。

/// 除字母、数字与 `keep` 里的字节外，其余都编码。
pub(crate) fn encode(s: &str, keep: &[u8]) -> String {
    s.bytes()
        .map(|b| match b {
            b if b.is_ascii_alphanumeric() || keep.contains(&b) => (b as char).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

/// 解码。`%` 后面不是两位十六进制数时返回 `None`。
pub(crate) fn decode_bytes(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b != b'%' {
            out.push(b);
            continue;
        }
        let hi = (bytes.next()? as char).to_digit(16)?;
        let lo = (bytes.next()? as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
    }
    Some(out)
}

/// 解码成文本；解出来不是 UTF-8 也返回 `None`。
pub fn decode(s: &str) -> Option<String> {
    String::from_utf8(decode_bytes(s)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes() {
        assert_eq!(encode("a b/例", b"/"), "a%20b/%E4%BE%8B");
        assert_eq!(decode("a%20b/%E4%BE%8B").as_deref(), Some("a b/例"));
        for bad in ["100%", "%4", "%zz", "%ff"] {
            assert_eq!(decode(bad), None, "{bad}");
        }
    }
}
