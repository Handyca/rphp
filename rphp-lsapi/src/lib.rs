//! rphp-lsapi — LSAPI framing helpers (offline, bounded).
//!
//! Two codecs, honestly separated:
//! - root helpers (`encode_env_block`, u32-BE `read_frame`/`write_frame`):
//!   bounded legacy helpers for env blocks; NOT the LSAPI packet layout.
//! - `wire`: observed packet codec from strace capture
//!   (evidence packet-layout.md): `LS` magic, u16LE type, u32LE len,
//!   types 1/3/4/5/6, coalesced-body rule. Use this for real exchanges.
//! - `peer`: UDS bind (0700) + SO_PEERCRED identity, fail-closed.

#![deny(unsafe_code)]
//! NOTE: exactly one audited `#[allow(unsafe_code)]` scope exists (`peer`,
//! SO_PEERCRED FFI below). Everything else stays deny-by-default.

use std::fmt;
use std::io::{self, Read, Write};

pub const MAX_FRAME: usize = 1024 * 1024;
pub const MAX_FRAME_BYTES: usize = MAX_FRAME;
pub const MAX_FRAME_SIZE: usize = MAX_FRAME;
pub const MAX_ENV_PAIR: usize = 64 * 1024;
pub const MAX_ENV_PAIR_BYTES: usize = MAX_ENV_PAIR;
pub const MAX_PAIRS: usize = 128;
pub const MAX_ENV_PAIRS: usize = MAX_PAIRS;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    Io(String),
    FrameTooLarge { size: usize, max: usize },
    PairTooLarge { size: usize, max: usize },
    TooManyPairs { count: usize, max: usize },
    Truncated,
    InvalidUtf8,
    NulByte,
    Cr,
    Lf,
    EmptyKey,
    EqualsInKey,
    InvalidEnv,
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
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameError::Io(s) => write!(f, "io error: {}", s),
            FrameError::FrameTooLarge { size, max } => {
                write!(f, "frame too large: {} > {}", size, max)
            }
            FrameError::PairTooLarge { size, max } => {
                write!(f, "env pair too large: {} > {}", size, max)
            }
            FrameError::TooManyPairs { count, max } => {
                write!(f, "too many pairs: {} > {}", count, max)
            }
            FrameError::Truncated => write!(f, "truncated frame"),
            FrameError::InvalidUtf8 => write!(f, "invalid utf8"),
            FrameError::NulByte => write!(f, "nul byte"),
            FrameError::Cr => write!(f, "cr"),
            FrameError::Lf => write!(f, "lf"),
            FrameError::EmptyKey => write!(f, "empty key"),
            FrameError::EqualsInKey => write!(f, "equals in key"),
            FrameError::InvalidEnv => write!(f, "invalid env"),
            _ => write!(f, "frame error"),
        }
    }
}

impl std::error::Error for FrameError {}

fn io_err(e: io::Error) -> FrameError {
    if e.kind() == io::ErrorKind::UnexpectedEof {
        FrameError::Truncated
    } else {
        FrameError::Io(e.to_string())
    }
}

// ---- free functions ----

pub fn read_frame<R: Read>(reader: &mut R) -> Result<Vec<u8>, FrameError> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).map_err(io_err)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_FRAME {
        return Err(FrameError::FrameTooLarge {
            size: len,
            max: MAX_FRAME,
        });
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut payload).map_err(io_err)?;
    }
    Ok(payload)
}

pub fn write_frame<W: Write>(writer: &mut W, payload: &[u8]) -> Result<(), FrameError> {
    if payload.len() > MAX_FRAME {
        return Err(FrameError::FrameTooLarge {
            size: payload.len(),
            max: MAX_FRAME,
        });
    }
    let len = payload.len() as u32;
    writer.write_all(&len.to_be_bytes()).map_err(io_err)?;
    if !payload.is_empty() {
        writer.write_all(payload).map_err(io_err)?;
    }
    Ok(())
}

// byte-slice friendly variants (zero extra alloc beyond payload)
pub fn read_frame_bytes(input: &[u8]) -> Result<(&[u8], &[u8]), FrameError> {
    if input.len() < 4 {
        return Err(FrameError::Truncated);
    }
    let len = u32::from_be_bytes([input[0], input[1], input[2], input[3]]) as usize;
    if len > MAX_FRAME {
        return Err(FrameError::FrameTooLarge {
            size: len,
            max: MAX_FRAME,
        });
    }
    if input.len() < 4 + len {
        return Err(FrameError::Truncated);
    }
    Ok((&input[4..4 + len], &input[4 + len..]))
}

pub fn write_frame_bytes(payload: &[u8]) -> Result<Vec<u8>, FrameError> {
    if payload.len() > MAX_FRAME {
        return Err(FrameError::FrameTooLarge {
            size: payload.len(),
            max: MAX_FRAME,
        });
    }
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

// length aliases
pub fn read_framed<R: Read>(r: &mut R) -> Result<Vec<u8>, FrameError> {
    read_frame(r)
}
pub fn write_framed<W: Write>(w: &mut W, payload: &[u8]) -> Result<(), FrameError> {
    write_frame(w, payload)
}
pub fn decode_frame<R: Read>(r: &mut R) -> Result<Vec<u8>, FrameError> {
    read_frame(r)
}
pub fn encode_frame<W: Write>(w: &mut W, payload: &[u8]) -> Result<(), FrameError> {
    write_frame(w, payload)
}

// ---- io-trait wrappers ----

pub struct FrameReader<R> {
    inner: R,
}
impl<R> FrameReader<R> {
    pub fn new(inner: R) -> Self {
        Self { inner }
    }
    pub fn inner(&self) -> &R {
        &self.inner
    }
    pub fn inner_mut(&mut self) -> &mut R {
        &mut self.inner
    }
    pub fn into_inner(self) -> R {
        self.inner
    }
}
impl<R: Read> FrameReader<R> {
    pub fn read_frame(&mut self) -> Result<Vec<u8>, FrameError> {
        read_frame(&mut self.inner)
    }
}

pub struct FrameWriter<W> {
    inner: W,
}
impl<W> FrameWriter<W> {
    pub fn new(inner: W) -> Self {
        Self { inner }
    }
    pub fn inner(&self) -> &W {
        &self.inner
    }
    pub fn inner_mut(&mut self) -> &mut W {
        &mut self.inner
    }
    pub fn into_inner(self) -> W {
        self.inner
    }
}
impl<W: Write> FrameWriter<W> {
    pub fn write_frame(&mut self, payload: &[u8]) -> Result<(), FrameError> {
        write_frame(&mut self.inner, payload)
    }
}

// ---- env block helpers (key=value\0... ) with caps ----

pub fn validate_env_pairs(pairs: &[(Vec<u8>, Vec<u8>)]) -> Result<(), FrameError> {
    if pairs.len() > MAX_PAIRS {
        return Err(FrameError::TooManyPairs {
            count: pairs.len(),
            max: MAX_PAIRS,
        });
    }
    for (k, v) in pairs {
        if k.is_empty() {
            return Err(FrameError::EmptyKey);
        }
        if k.contains(&b'=') {
            return Err(FrameError::EqualsInKey);
        }
        if k.iter().any(|&b| b == 0) || v.iter().any(|&b| b == 0) {
            return Err(FrameError::NulByte);
        }
        if k.iter().any(|&b| b == b'\r') || v.iter().any(|&b| b == b'\r') {
            return Err(FrameError::Cr);
        }
        if k.iter().any(|&b| b == b'\n') || v.iter().any(|&b| b == b'\n') {
            return Err(FrameError::Lf);
        }
        // pair serialized form includes '=' and trailing NUL
        let size = k.len() + v.len() + 2;
        if size > MAX_ENV_PAIR {
            return Err(FrameError::PairTooLarge {
                size,
                max: MAX_ENV_PAIR,
            });
        }
    }
    Ok(())
}

pub fn encode_env_block(pairs: &[(Vec<u8>, Vec<u8>)]) -> Result<Vec<u8>, FrameError> {
    validate_env_pairs(pairs)?;
    let mut out = Vec::new();
    for (k, v) in pairs {
        out.extend_from_slice(k);
        out.push(b'=');
        out.extend_from_slice(v);
        out.push(0);
    }
    if out.len() > MAX_FRAME {
        return Err(FrameError::FrameTooLarge {
            size: out.len(),
            max: MAX_FRAME,
        });
    }
    Ok(out)
}

pub fn decode_env_block(payload: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, FrameError> {
    let mut pairs = Vec::new();
    // split on NUL; each chunk key=value
    let mut start = 0;
    // handle empty payload
    if payload.is_empty() {
        return Ok(pairs);
    }
    // iterate
    let mut i = 0;
    while i < payload.len() {
        if payload[i] == 0 {
            let chunk = &payload[start..i];
            if chunk.is_empty() {
                // skip trailing empties
                start = i + 1;
                i += 1;
                continue;
            }
            let eq = chunk.iter().position(|&b| b == b'=');
            let eq = match eq {
                Some(e) => e,
                None => return Err(FrameError::InvalidUtf8), // reuse
            };
            let key = chunk[..eq].to_vec();
            let value = chunk[eq + 1..].to_vec();
            if key.is_empty() {
                return Err(FrameError::EmptyKey);
            }
            if key.contains(&b'=') {
                return Err(FrameError::EqualsInKey);
            }
            if key.iter().any(|&b| b == 0) || value.iter().any(|&b| b == 0) {
                return Err(FrameError::NulByte);
            }
            if key.iter().any(|&b| b == b'\r') || value.iter().any(|&b| b == b'\r') {
                return Err(FrameError::Cr);
            }
            if key.iter().any(|&b| b == b'\n') || value.iter().any(|&b| b == b'\n') {
                return Err(FrameError::Lf);
            }
            let size = key.len() + value.len() + 2;
            if size > MAX_ENV_PAIR {
                return Err(FrameError::PairTooLarge {
                    size,
                    max: MAX_ENV_PAIR,
                });
            }
            pairs.push((key, value));
            if pairs.len() > MAX_PAIRS {
                return Err(FrameError::TooManyPairs {
                    count: pairs.len(),
                    max: MAX_PAIRS,
                });
            }
            start = i + 1;
            i += 1;
        } else {
            i += 1;
        }
    }
    // trailing without NUL? reject as truncated/invalid? treat as one pair if non-empty
    if start < payload.len() {
        let chunk = &payload[start..];
        if !chunk.is_empty() {
            let eq = chunk.iter().position(|&b| b == b'=');
            let eq = match eq {
                Some(e) => e,
                None => return Err(FrameError::InvalidUtf8),
            };
            let key = chunk[..eq].to_vec();
            let value = chunk[eq + 1..].to_vec();
            if key.is_empty() {
                return Err(FrameError::EmptyKey);
            }
            if key.contains(&b'=') {
                return Err(FrameError::EqualsInKey);
            }
            if key.iter().any(|&b| b == 0) || value.iter().any(|&b| b == 0) {
                return Err(FrameError::NulByte);
            }
            if key.iter().any(|&b| b == b'\r') || value.iter().any(|&b| b == b'\r') {
                return Err(FrameError::Cr);
            }
            if key.iter().any(|&b| b == b'\n') || value.iter().any(|&b| b == b'\n') {
                return Err(FrameError::Lf);
            }
            let size = key.len() + value.len() + 2;
            if size > MAX_ENV_PAIR {
                return Err(FrameError::PairTooLarge {
                    size,
                    max: MAX_ENV_PAIR,
                });
            }
            pairs.push((key, value));
            if pairs.len() > MAX_PAIRS {
                return Err(FrameError::TooManyPairs {
                    count: pairs.len(),
                    max: MAX_PAIRS,
                });
            }
        }
    }
    if payload.len() > MAX_FRAME {
        return Err(FrameError::FrameTooLarge {
            size: payload.len(),
            max: MAX_FRAME,
        });
    }
    Ok(pairs)
}

pub fn read_env_block<R: Read>(reader: &mut R) -> Result<Vec<(Vec<u8>, Vec<u8>)>, FrameError> {
    let payload = read_frame(reader)?;
    decode_env_block(&payload)
}

pub fn write_env_block<W: Write>(
    writer: &mut W,
    pairs: &[(Vec<u8>, Vec<u8>)],
) -> Result<(), FrameError> {
    let payload = encode_env_block(pairs)?;
    write_frame(writer, &payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn smoke() {
        assert!(true);
    }

    #[test]
    fn round_trip_raw() {
        let payload = b"hello rphp".to_vec();
        let mut buf = Vec::new();
        write_frame(&mut buf, &payload).unwrap();
        let mut cur = Cursor::new(buf);
        let got = read_frame(&mut cur).unwrap();
        assert_eq!(got, payload);
    }

    #[test]
    fn round_trip_bytes() {
        let payload = b"abc".to_vec();
        let framed = write_frame_bytes(&payload).unwrap();
        let (p, rest) = read_frame_bytes(&framed).unwrap();
        assert_eq!(p, payload.as_slice());
        assert!(rest.is_empty());
    }

    #[test]
    fn oversize_reject() {
        // length prefix > cap, no allocation of payload
        let bad = [0x00, 0x11, 0x00, 0x00]; // 1114112? actually 0x00110000 = 1114112 > 1MB
        let mut cur = Cursor::new(bad.to_vec());
        let err = read_frame(&mut cur).unwrap_err();
        assert!(matches!(err, FrameError::FrameTooLarge { .. }));
    }

    #[test]
    fn oversize_write_reject() {
        let big = vec![0u8; MAX_FRAME + 1];
        let mut buf = Vec::new();
        assert!(matches!(
            write_frame(&mut buf, &big).unwrap_err(),
            FrameError::FrameTooLarge { .. }
        ));
    }

    #[test]
    fn truncated_reject() {
        // says 5 bytes but only 2 present
        // len says 5 bytes but only 3 present
        let bad = [0, 0, 0, 5, 1, 2, 3]; // only 3 of 5
        let mut cur = Cursor::new(bad.to_vec());
        let err = read_frame(&mut cur).unwrap_err();
        assert!(matches!(err, FrameError::Truncated));
    }

    #[test]
    fn env_round_trip() {
        let pairs = vec![(b"k".to_vec(), b"v".to_vec())];
        let mut buf = Vec::new();
        write_env_block(&mut buf, &pairs).unwrap();
        let got = read_env_block(&mut Cursor::new(buf)).unwrap();
        assert_eq!(got, pairs);
    }

    #[test]
    fn pair_cap_reject() {
        let bigval = vec![b'a'; MAX_ENV_PAIR]; // pair size too large
        let pairs = vec![(b"k".to_vec(), bigval)];
        assert!(matches!(
            encode_env_block(&pairs).unwrap_err(),
            FrameError::PairTooLarge { .. }
        ));
    }

    #[test]
    fn pairs_cap_reject() {
        let pairs: Vec<_> = (0..=MAX_PAIRS)
            .map(|i| (format!("k{}", i).into_bytes(), b"v".to_vec()))
            .collect();
        assert!(matches!(
            encode_env_block(&pairs).unwrap_err(),
            FrameError::TooManyPairs { .. }
        ));
    }
}

/// UDS transport identity: SO_PEERCRED + 0700 socket dir. Fail-closed.
/// Single audited unsafe scope: raw FFI to getsockopt only.
#[allow(unsafe_code)]
pub mod peer {
    use std::io;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::os::unix::io::AsRawFd;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct UnixPeer { pub pid: i32, pub uid: u32, pub gid: u32 }

    #[derive(Debug)]
    pub enum PeerError { Io(String), Rejected { got_uid: u32, want_uid: u32 } }

    impl std::fmt::Display for PeerError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                PeerError::Io(s) => write!(f, "peer io: {}", s),
                PeerError::Rejected { got_uid, want_uid } => {
                    write!(f, "peer uid {} != expected {}", got_uid, want_uid)
                }
            }
        }
    }

    impl std::error::Error for PeerError {}

    /// SAFETY: plain-old-data ucred buffer filled by getsockopt; size-checked.
    fn peer_of(fd: std::os::unix::io::RawFd) -> io::Result<UnixPeer> {
        #[repr(C)]
        struct UCred { pid: i32, uid: u32, gid: u32 }
        let mut cred = UCred { pid: 0, uid: 0, gid: 0 };
        let mut len = std::mem::size_of::<UCred>() as libc::socklen_t;
        // SAFETY: cred points to valid stack memory of `len` bytes; kernel
        // writes at most `len` bytes for SO_PEERCRED on SOL_SOCKET.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                &mut cred as *mut UCred as *mut libc::c_void,
                &mut len,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        if len as usize != std::mem::size_of::<UCred>() {
            return Err(io::Error::new(io::ErrorKind::Other, "short ucred"));
        }
        Ok(UnixPeer { pid: cred.pid, uid: cred.uid, gid: cred.gid })
    }

    pub fn peer_of_stream(s: &UnixStream) -> io::Result<UnixPeer> {
        peer_of(s.as_raw_fd())
    }

    /// Fail-closed: mismatch is Err, never downgraded.
    pub fn check_peer(s: &UnixStream, want_uid: u32) -> Result<UnixPeer, PeerError> {
        let p = peer_of_stream(s).map_err(|e| PeerError::Io(e.to_string()))?;
        if p.uid != want_uid {
            return Err(PeerError::Rejected { got_uid: p.uid, want_uid });
        }
        Ok(p)
    }

    /// Bind UDS listener; parent dir created 0700, stale socket unlinked.
    pub fn bind_uds(dir: &std::path::Path, name: &str) -> io::Result<UnixListener> {
        std::fs::create_dir_all(dir)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        let path = dir.join(name);
        let _ = std::fs::remove_file(&path);
        UnixListener::bind(&path)
    }

    pub fn dir_mode_octal(dir: &std::path::Path) -> io::Result<u32> {
        use std::os::unix::fs::PermissionsExt;
        Ok(std::fs::metadata(dir)?.permissions().mode() & 0o777)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::net::UnixStream as US;

        #[test]
        fn peer_self_uid() {
            let (a, b) = US::pair().unwrap();
            let pa = peer_of_stream(&a).unwrap();
            let pb = peer_of_stream(&b).unwrap();
            assert_eq!(pa.uid, pb.uid);
            assert_eq!(pa.uid, unsafe { libc::geteuid() });
            assert!(check_peer(&a, pa.uid).is_ok());
        }

        #[test]
        fn peer_mismatch_reject() {
            let (a, _) = US::pair().unwrap();
            let me = unsafe { libc::geteuid() };
            let err = check_peer(&a, me.wrapping_add(1)).unwrap_err();
            assert!(matches!(err, PeerError::Rejected { .. }));
        }

        #[test]
        fn bind_0700_and_cleanup() {
            let dir = std::env::temp_dir().join(format!("rphp-uds-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let l = bind_uds(&dir, "lsapi.sock").unwrap();
            assert_eq!(dir_mode_octal(&dir).unwrap(), 0o700);
            assert!(dir.join("lsapi.sock").exists());
            drop(l);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// Observed LSAPI wire codec (evidence: packet-layout.md from strace capture).
/// Frame: magic `LS`, u16LE type, u32LE len, then payload.
/// App->server len covers body PLUS the next packet's coalesced 8-byte header
/// (observed: 76+8). Type 5 is a header-only end marker.
pub mod wire {
    pub const MAGIC: [u8; 2] = *b"LS";
    /// Server->app request (env + headers + body).
    pub const T_REQUEST: u16 = 1;
    /// App->server response headers (u32 count, u32 status, u16LE-len pairs).
    pub const T_RESP_HEADERS: u16 = 3;
    /// App->server response body.
    pub const T_RESP_BODY: u16 = 4;
    /// App->server end marker (header only).
    pub const T_END: u16 = 5;
    /// App->server child hello (payload contains "PID").
    pub const T_HELLO: u16 = 6;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum WireError {
        ShortHeader,
        BadMagic,
        ShortBody { want: usize, got: usize },
    }

    pub fn encode_frame(ptype: u16, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&ptype.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    /// Split one coalesced chunk: body = len-8, trailing 8 = next header.
    /// Returns (type, body, next_header_or_none).
    pub fn decode_coalesced(chunk: &[u8]) -> Result<(u16, Vec<u8>, Option<[u8; 8]>), WireError> {
        if chunk.len() < 8 {
            return Err(WireError::ShortHeader);
        }
        if chunk[0..2] != MAGIC {
            return Err(WireError::BadMagic);
        }
        let typ = u16::from_le_bytes([chunk[2], chunk[3]]);
        let len = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]) as usize;
        if typ == T_END {
            return Ok((typ, Vec::new(), None));
        }
        if len < 8 {
            return Err(WireError::ShortBody { want: 16, got: chunk.len() });
        }
        if chunk.len() < 8 + len {
            return Err(WireError::ShortBody { want: 8 + len, got: chunk.len() });
        }
        let body_len = len.saturating_sub(8);
        let body = chunk[8..8 + body_len].to_vec();
        let mut next = [0u8; 8];
        next.copy_from_slice(&chunk[8 + body_len..8 + body_len + 8]);
        Ok((typ, body, Some(next)))
    }

    /// Parse a type-3 body: u32 count, u32 status, then `count` u16LE lengths
    /// up front, then the NUL-terminated blobs (evidence: live bytes show the
    /// length table `19 00 27 00` before both header blobs).
    pub fn parse_resp_headers(body: &[u8]) -> Result<(u32, Vec<(String, String)>), WireError> {
        if body.len() < 8 {
            return Err(WireError::ShortBody { want: 8, got: body.len() });
        }
        let count = u32::from_le_bytes([body[0], body[1], body[2], body[3]]) as usize;
        let status = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
        if count > 512 {
            return Err(WireError::ShortBody { want: 8, got: body.len() });
        }
        let mut off = 8;
        let mut lens = Vec::with_capacity(count);
        for _ in 0..count {
            if off + 2 > body.len() {
                return Err(WireError::ShortBody { want: off + 2, got: body.len() });
            }
            lens.push(u16::from_le_bytes([body[off], body[off + 1]]) as usize);
            off += 2;
        }
        let mut out = Vec::with_capacity(count);
        for n in lens {
            if off + n > body.len() {
                return Err(WireError::ShortBody { want: off + n, got: body.len() });
            }
            let s = std::str::from_utf8(&body[off..off + n])
                .map_err(|_| WireError::ShortBody { want: off + n, got: off })?;
            off += n;
            let s = s.strip_suffix('\0').unwrap_or(s);
            match s.split_once(':') {
                Some((k, v)) => out.push((k.trim().to_string(), v.trim().to_string())),
                None => out.push((s.to_string(), String::new())),
            }
        }
        Ok((status, out))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

            /// Exact bytes from live capture (T4 response path): frame len covers
    /// body + coalesced next header (76+8); body has upfront u16 table.
    const T3_CHUNK: &[u8] = &[
        0x4c, 0x53, 0x03, 0x00, 0x54, 0x00, 0x00, 0x00, // LS type=3 len=84
        0x02, 0x00, 0x00, 0x00, 0xc8, 0x00, 0x00, 0x00, // count=2 status=200
        0x19, 0x00, 0x27, 0x00, // upfront table: 25, 39
        b'X', b'-', b'P', b'o', b'w', b'e', b'r', b'e', b'd', b'-', b'B', b'y', b':', b' ',
        b'P', b'H', b'P', b'/', b'8', b'.', b'3', b'.', b'3', b'1', 0x00,
        b'C', b'o', b'n', b't', b'e', b'n', b't', b'-', b't', b'y', b'p', b'e', b':', b' ',
        b't', b'e', b'x', b't', b'/', b'p', b'l', b'a', b'i', b'n', b';', b'c', b'h', b'a',
        b'r', b's', b'e', b't', b'=', b'U', b'T', b'F', b'-', b'8', 0x00,
        0x4c, 0x53, 0x04, 0x00, 0x54, 0x00, 0x00, 0x00, // coalesced type-4 header
    ];

#[test]
        fn decode_live_type3() {
            let (typ, body, next) = decode_coalesced(T3_CHUNK).unwrap();
            assert_eq!(typ, T_RESP_HEADERS);
            assert_eq!(body.len(), 76);
            let next = next.unwrap();
            assert_eq!(&next[0..2], b"LS");
            assert_eq!(u16::from_le_bytes([next[2], next[3]]), T_RESP_BODY);
            let (status, hdrs) = parse_resp_headers(&body).unwrap();
            assert_eq!(status, 200);
            assert_eq!(hdrs.len(), 2);
            assert!(hdrs[0].0 == "X-Powered-By" && hdrs[0].1.contains("PHP/8.3.31"));
        }

        #[test]
        fn rejects() {
            assert_eq!(decode_coalesced(&[]), Err(WireError::ShortHeader));
            assert_eq!(decode_coalesced(b"XX\x03\x00\x54\x00\x00\x00"), Err(WireError::BadMagic));
            // review vector: len<8 must not panic (old code sliced [8..16] of 8B)
            assert_eq!(
                decode_coalesced(b"LS\x03\x00\x00\x00\x00\x00"),
                Err(WireError::ShortBody { want: 16, got: 8 })
            );
            assert_eq!(
                decode_coalesced(&[0x4c, 0x53, 0x03, 0x00, 0x54, 0x00, 0x00, 0x00, 0x01]),
                Err(WireError::ShortBody { want: 92, got: 9 })
            );
        }

        #[test]
        fn encode_roundtrip() {
            let f = encode_frame(T_HELLO, b"\x00PIDy\x02\x00\x00\x00\x00");
            assert_eq!(&f[0..2], b"LS");
            assert_eq!(u16::from_le_bytes([f[2], f[3]]), T_HELLO);
        }
    }
}

/// Single-Cookie-line request synthesis (evidence: packet-layout.md + T4/baseline differentials).
/// Rule set (all observed, see req-*.bin fixtures):
/// - geometry: env_prefix (676 B, packet[8:684]) + raw tail; NO pre-block.
/// - frame len @4 = total; field0 @8 = raw_len + 4; flag @32 = 0.
/// - u16 @544 (prefix[536]) = len of the LAST Cookie header value.
/// - client-port digits @144 (prefix[136]) are advisory; left as-is.
/// Anything else (docroot paths, table offsets) stays template-verbatim:
/// caller must supply a prefix captured for the target docroot.
pub fn build_single_line_request(
    env_prefix: &[u8],
    raw_tail: &[u8],
    last_value_len: u16,
) -> Result<Vec<u8>, wire::WireError> {
    use wire::WireError;
    if env_prefix.len() != 676 {
        return Err(WireError::ShortBody { want: 676, got: env_prefix.len() });
    }
    let mut pkt = Vec::with_capacity(8 + 676 + raw_tail.len());
    pkt.extend_from_slice(&wire::MAGIC);
    pkt.extend_from_slice(&wire::T_REQUEST.to_le_bytes());
    pkt.extend_from_slice(&(8u32 + 676 + raw_tail.len() as u32).to_le_bytes());
    let mut prefix = env_prefix.to_vec();
    let off = 536usize; // u16 @ packet 544
    prefix[off] = (last_value_len & 0xff) as u8;
    prefix[off + 1] = (last_value_len >> 8) as u8;
    prefix[672..676].copy_from_slice(&[0, 0, 0, 0]); // clear two-line marker @680
    pkt.extend_from_slice(&prefix);
    pkt.extend_from_slice(raw_tail);
    // fix field0 (raw+4) and flag (single-line) inside the emitted packet
    let raw_len = raw_tail.len() as u32;
    pkt[8..12].copy_from_slice(&(raw_len + 4).to_le_bytes());
    pkt[32..36].copy_from_slice(&0u32.to_le_bytes());
    Ok(pkt)
}

#[cfg(test)]
mod synth_tests {
    /// Oracle test: rebuild baseline packet from its own parts; only the
    /// advisory client-port digits may differ.
    #[test]
    fn rebuild_baseline_identical() {
        let path = "/var/www/vhosts/universe-reverse/ols-live/req-1834.bin";
        let Ok(orig) = std::fs::read(path) else {
            eprintln!("SKIP: fixture absent");
            return;
        };
        let tail = b"GET /envdump.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\nCookie: session=abc\r\n\r\n";
        let built = crate::build_single_line_request(&orig[8..684], tail, 11).unwrap();
        let mut a = orig.clone();
        let mut b = built;
        for p in [144usize, 145, 146, 147] {
            a[p] = 0;
            b[p] = 0;
        }
        assert_eq!(a, b);
    }

    #[test]
    fn rebuild_arbitrary_value() {
        let path = "/var/www/vhosts/universe-reverse/ols-live/req-1834.bin";
        let Ok(orig) = std::fs::read(path) else {
            eprintln!("SKIP: fixture absent");
            return;
        };
        let tail = b"GET /envdump.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\nCookie: session=xyz\r\n\r\n";
        let built = crate::build_single_line_request(&orig[8..684], tail, 11).unwrap();
        assert_eq!(built.len(), 684 + tail.len());
        assert_eq!(&built[684..], tail);
        let len = u32::from_le_bytes(built[4..8].try_into().unwrap()) as usize;
        assert_eq!(len, built.len());
    }
}
