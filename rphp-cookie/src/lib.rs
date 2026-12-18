//! rphp-cookie — LSAPI cookie parsing (offline, defensive only).
//!
//! Only this crate parses cookies. Downstream crates receive `RawHeader`
//! and must call `parse()`; no `Deref` is provided.

#![forbid(unsafe_code)]

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cookie<'a> {
    pub name: &'a str,
    pub value: &'a str,
}

/// Opaque wrapper over a raw cookie header. No `Deref`; callers must use
/// `RawHeader::parse` to obtain `RequestCookies`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RawHeader<'a>(&'a str);

impl<'a> fmt::Debug for RawHeader<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RawHeader([REDACTED])")
    }
}

impl<'a> RawHeader<'a> {
    pub fn new(header: &'a str) -> Self {
        Self(header)
    }

    /// Byte entrypoint: explicit UTF-8 validation, never lossy.
    pub fn from_bytes(raw: &'a [u8]) -> Result<Self, ParseError> {
        std::str::from_utf8(raw).map(Self).map_err(|_| ParseError::InvalidEncoding)
    }

    pub fn parse(&self) -> Result<RequestCookies<'a>, ParseError> {
        RequestCookies::parse(self.0)
    }

    pub fn as_str(&self) -> &'a str {
        self.0
    }

    pub fn as_bytes(&self) -> &'a [u8] {
        self.0.as_bytes()
    }
}

impl<'a> From<&'a str> for RawHeader<'a> {
    fn from(value: &'a str) -> Self {
        Self::new(value)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct RequestCookies<'a> {
    /// Append order retained, duplicates included.
    pub ordered: Vec<Cookie<'a>>,
    /// Deduplicated first-wins view (single canonical view for audit).
    pub canonical: Vec<Cookie<'a>>,
    pub raw: RawHeader<'a>,
}

impl<'a> fmt::Debug for RequestCookies<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestCookies")
            .field("ordered", &format!("[REDACTED; {}]", self.ordered.len()))
            .field("canonical", &format!("[REDACTED; {}]", self.canonical.len()))
            .field("raw", &self.raw)
            .finish()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ParseError {
    MissingEquals,
    EmptyName,
    TooMany,
    NulByte,
    Cr,
    Lf,
    Crlf,
    UnsafeName,
    UnsafeValue,
    EqualsInName,
    EmptyKey,
    EnvUnsafe,
    InvalidName,
    InvalidValue,
    InvalidKey,
    InvalidPair,
    BadName,
    BadValue,
    UnsafePair,
    NulInName,
    NulInValue,
    CrInName,
    CrInValue,
    LfInName,
    LfInValue,
    InvalidEncoding,
    TooLarge,
}

fn is_ws(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

fn trim_bytes(s: &[u8]) -> &[u8] {
    let mut a = 0;
    let mut b = s.len();
    while a < b && is_ws(s[a]) { a += 1; }
    while b > a && is_ws(s[b - 1]) { b -= 1; }
    &s[a..b]
}

fn has_ctl(bytes: &[u8]) -> bool {
    bytes.iter().any(|&b| b < 0x20 || b == 0x7f)
}

fn is_env_safe_byte(b: u8) -> bool {
    b != 0 && b != b'\r' && b != b'\n'
}

impl<'a> RequestCookies<'a> {
    /// Zero-copy parse; splits ';' , trims ASCII spaces once, requires '='.
    /// Delegates to the byte core so `&str` and `&[u8]` share one validator.
    pub fn parse(header: &'a str) -> Result<Self, ParseError> {
        Self::parse_bytes(header.as_bytes()).map(|mut rc| {
            rc.raw = RawHeader::new(header);
            rc
        })
    }

    /// Byte-level core: explicit UTF-8 (never lossy), caps: total ≤32KiB,
    /// pairs ≤64, value ≤8KiB; rejects NUL/CR/LF/CTL in names+values.
    pub fn parse_bytes(raw: &'a [u8]) -> Result<Self, ParseError> {
        if raw.len() > 32 * 1024 {
            return Err(ParseError::TooLarge);
        }
        let header = std::str::from_utf8(raw).map_err(|_| ParseError::InvalidEncoding)?;
        let mut ordered = Vec::new();
        if trim_bytes(raw).is_empty() {
            return Err(ParseError::MissingEquals);
        }
        for tok in raw.split(|&b| b == b';') {
            let p = trim_bytes(tok);
            if p.is_empty() {
                continue;
            }
            let eq = p.iter().position(|&b| b == b'=').ok_or(ParseError::MissingEquals)?;
            let name_b = trim_bytes(&p[..eq]);
            let value_b = trim_bytes(&p[eq + 1..]);
            if name_b.is_empty() {
                return Err(ParseError::EmptyName);
            }
            if value_b.len() > 8 * 1024 {
                return Err(ParseError::TooLarge);
            }
            if has_ctl(name_b) {
                return Err(ParseError::InvalidName);
            }
            if has_ctl(value_b) {
                return Err(ParseError::InvalidValue);
            }
            if ordered.len() >= 64 {
                return Err(ParseError::TooMany);
            }
            let name = std::str::from_utf8(name_b).map_err(|_| ParseError::InvalidEncoding)?;
            let value = std::str::from_utf8(value_b).map_err(|_| ParseError::InvalidEncoding)?;
            ordered.push(Cookie { name, value });
        }
        if ordered.is_empty() {
            return Err(ParseError::MissingEquals);
        }
        // canonical: first-wins dedup by byte-exact name
        let mut canonical = Vec::new();
        for c in &ordered {
            if !canonical.iter().any(|x: &Cookie<'a>| x.name == c.name) {
                canonical.push(c.clone());
            }
        }
        let _ = header;
        Ok(RequestCookies {
            ordered,
            canonical,
            raw: RawHeader::new(
                std::str::from_utf8(raw).map_err(|_| ParseError::InvalidEncoding)?,
            ),
        })
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.ordered
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.value)
    }

    pub fn foreach<F: FnMut(usize, &str, &str)>(&self, mut cb: F) {
        for (i, c) in self.ordered.iter().enumerate() {
            cb(i, c.name, c.value);
        }
    }

    #[deprecated(since = "0.1.0", note = "use classify instead")]
    pub fn cookie_classify(name: &str) -> u8 {
        Self::classify(name)
    }

    pub fn classify(name: &str) -> u8 {
        match name {
            "session" | "sessionid" | "auth" | "token" => 0,
            "theme" | "lang" | "prefs" => 1,
            _ => 2,
        }
    }

    pub fn env_block(&self) -> Result<Vec<u8>, ParseError> {
        let mut buf = Vec::new();
        for c in &self.ordered {
            if c.name.is_empty() {
                return Err(ParseError::EmptyKey);
            }
            if c.name.contains('=') {
                return Err(ParseError::EqualsInName);
            }
            if !c.name.bytes().all(is_env_safe_byte) {
                if c.name.bytes().any(|b| b == 0) {
                    return Err(ParseError::NulByte);
                }
                if c.name.bytes().any(|b| b == b'\r') {
                    return Err(ParseError::Cr);
                }
                if c.name.bytes().any(|b| b == b'\n') {
                    return Err(ParseError::Lf);
                }
                return Err(ParseError::UnsafeName);
            }
            if !c.value.bytes().all(is_env_safe_byte) {
                if c.value.bytes().any(|b| b == 0) {
                    return Err(ParseError::NulByte);
                }
                if c.value.bytes().any(|b| b == b'\r') {
                    return Err(ParseError::Cr);
                }
                if c.value.bytes().any(|b| b == b'\n') {
                    return Err(ParseError::Lf);
                }
                return Err(ParseError::UnsafeValue);
            }
            buf.extend_from_slice(c.name.as_bytes());
            buf.push(b'=');
            buf.extend_from_slice(c.value.as_bytes());
            buf.push(0);
        }
        Ok(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_retained_first_wins() {
        let l = RequestCookies::parse("session=abc123; theme=light; session=def456").unwrap();
        assert_eq!(l.ordered.len(), 3); // append-order, leftover retained
        assert_eq!(l.get("session"), Some("abc123")); // first-wins
        assert_eq!(
            l.ordered[2],
            Cookie {
                name: "session",
                value: "def456",
            }
        );
    }

    #[test]
    fn strict_reject_missing_equals() {
        assert_eq!(
            RequestCookies::parse("badcookie-without-equals").unwrap_err(),
            ParseError::MissingEquals
        );
        assert_eq!(RequestCookies::parse("").unwrap_err(), ParseError::MissingEquals);
    }

    #[test]
    fn trim_and_classify() {
        let l = RequestCookies::parse("  session = x ; theme=y ").unwrap();
        assert_eq!(l.ordered.len(), 2);
        assert_eq!(RequestCookies::classify("session"), 0);
        assert_eq!(RequestCookies::classify("theme"), 1);
        assert_eq!(RequestCookies::classify("other"), 2);
    }

    #[test]
    fn env_block_first_wins_layout() {
        let l = RequestCookies::parse("a=1; b=2").unwrap();
        assert_eq!(l.env_block().unwrap(), b"a=1\0b=2\0");
    }

    #[test]
    fn empty_name_rejected() {
        assert_eq!(
            RequestCookies::parse("=nope").unwrap_err(),
            ParseError::EmptyName
        );
    }

    fn first_linear_scan<'a>(rc: &RequestCookies<'a>, name: &str) -> Option<&'a str> {
        rc.ordered.iter().find(|c| c.name == name).map(|c| c.value)
    }

    fn manual_env_block(rc: &RequestCookies<'_>) -> Vec<u8> {
        let mut buf = Vec::new();
        for c in &rc.ordered {
            buf.extend_from_slice(c.name.as_bytes());
            buf.push(b'=');
            buf.extend_from_slice(c.value.as_bytes());
            buf.push(0);
        }
        buf
    }

    #[test]
    fn differential_seeded_corpus() {
        let mut large = String::from("x=");
        large.push_str(&"a".repeat(8192));
        let seeds: Vec<String> = vec![
            String::new(),
            "   ".to_string(),
            "a=1".to_string(),
            "  session = x ; theme=y  ".to_string(),
            "a=1;".to_string(),
            r#"a="b;c"; d=e"#.to_string(),
            "a=\0b".to_string(),
            large,
            "session=abc; theme=light; session=def".to_string(),
            "Session=A; session=B; SESSION=C".to_string(),
            "name=\t value \t".to_string(),
            "p=;q=".to_string(),
        ];
        for (si, seed) in seeds.iter().enumerate() {
            let parsed = RequestCookies::parse(seed);
            match parsed {
                Ok(rc) => {
                    assert_eq!(rc.raw.as_bytes(), seed.as_bytes(), "seed {}", si);
                    assert_eq!(rc.raw.as_str(), seed.as_str(), "seed {}", si);
                    assert!(rc.canonical.len() <= rc.ordered.len(), "seed {}", si);
                    for cand in ["session", "theme", "a", "Session", "SESSION", "name", "p", "q", "x", "d"] {
                        assert_eq!(rc.get(cand), first_linear_scan(&rc, cand), "seed {}", si);
                    }
                    // raw forwarding env may reject unsafe seeds
                    if rc.env_block().is_ok() {
                        assert_eq!(rc.env_block().unwrap(), manual_env_block(&rc), "seed {}", si);
                    }
                }
                Err(_) => {}
            }
        }
    }

    #[test]
    fn differential_duplicates_case() {
        let l = RequestCookies::parse("A=1; a=2; A=3").unwrap();
        assert_eq!(l.ordered.len(), 3);
        assert_eq!(l.get("A"), Some("1"));
        assert_eq!(l.get("a"), Some("2"));
        assert_eq!(l.canonical.len(), 2);
        assert!(l.canonical.len() <= l.ordered.len());
    }

    #[test]
    fn nul_in_value() {
        // production-strict: NUL rejected at parse (CTL class), never reaches env
        assert_eq!(
            RequestCookies::parse("k=a\0b").unwrap_err(),
            ParseError::InvalidValue
        );
    }

    #[test]
    fn non_utf8_rejected_explicitly() {
        assert_eq!(
            RequestCookies::parse_bytes(b"a=\xff\xfe").unwrap_err(),
            ParseError::InvalidEncoding
        );
        assert!(RawHeader::from_bytes(b"a=\xff").is_err());
    }

    #[test]
    fn aggregate_and_value_caps() {
        let big = vec![b'a'; 32 * 1024 + 1];
        assert_eq!(
            RequestCookies::parse_bytes(&big).unwrap_err(),
            ParseError::TooLarge
        );
        let mut v = vec![b'x', b'='];
        v.extend(std::iter::repeat(b'a').take(8 * 1024 + 1));
        assert_eq!(
            RequestCookies::parse_bytes(&v).unwrap_err(),
            ParseError::TooLarge
        );
    }

    #[test]
    fn ctl_bytes_rejected() {
        assert_eq!(
            RequestCookies::parse("a=b\x01c").unwrap_err(),
            ParseError::InvalidValue
        );
        assert_eq!(
            RequestCookies::parse("a\x7fb=1").unwrap_err(),
            ParseError::InvalidName
        );
    }

    #[test]
    fn bytes_str_parity() {
        for s in ["a=1; b=2", "session=x; session=y", "  n = v ; "] {
            let a = RequestCookies::parse(s).unwrap();
            let b = RequestCookies::parse_bytes(s.as_bytes()).unwrap();
            assert_eq!(a.ordered, b.ordered);
            assert_eq!(a.get("session"), b.get("session"));
        }
    }
}
