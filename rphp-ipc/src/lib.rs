//! Shared IPC protocol types between rphp-server (front) and rphp-worker (child process).
//!
//! Framing: [4 bytes: payload length (u32 LE)][payload: binary]
//!
//! Binary format (all integers little-endian):
//!   String: [u32 len][bytes]
//!   Option<String>: [u8 present][string if present]
//!   Vec<u8>: [u32 len][bytes]
//!   Vec<(String,String)>: [u32 count][(string,string)...]
//!   bool: [u8]

use std::io::{Read, Write};

/// IPC request sent from front to worker.
#[derive(Debug, Clone)]
pub struct IpcRequest {
    pub method: String,
    pub uri: String,
    pub query: String,
    pub content_type: Option<String>,
    pub cookie: Option<String>,
    pub remote_addr: String,
    pub https: bool,
    pub proto_num: i32,
    pub head_only: bool,
    pub script_path: String,
    pub document_root: String,
    pub open_basedir: Option<String>,
    pub body: Vec<u8>,
    pub vars: Vec<(String, String)>,
    pub max_out: usize,
    pub max_hdr: usize,
    pub max_log: usize,
    pub max_execution_time: u32,
}

/// IPC response sent from worker to front.
#[derive(Debug, Clone)]
pub struct IpcResponse {
    pub flags: u32,
    pub status: i32,
    pub exit_status: i32,
    pub body: Vec<u8>,
    pub log: Vec<u8>,
    pub headers: Vec<(String, String)>,
}

// --- Binary serialization helpers ---

fn write_str(buf: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(bytes);
}

fn read_str(data: &[u8], pos: &mut usize) -> Result<String, String> {
    if *pos + 4 > data.len() { return Err("truncated string len".into()); }
    let len = u32::from_le_bytes(data[*pos..*pos+4].try_into().unwrap()) as usize;
    *pos += 4;
    if *pos + len > data.len() { return Err("truncated string data".into()); }
    let s = String::from_utf8(data[*pos..*pos+len].to_vec()).map_err(|_| "invalid utf8".to_string())?;
    *pos += len;
    Ok(s)
}

fn write_opt_str(buf: &mut Vec<u8>, s: &Option<String>) {
    match s {
        Some(v) => { buf.push(1); write_str(buf, v); }
        None => { buf.push(0); }
    }
}

fn read_opt_str(data: &[u8], pos: &mut usize) -> Result<Option<String>, String> {
    if *pos >= data.len() { return Err("truncated opt_str".into()); }
    let present = data[*pos];
    *pos += 1;
    if present == 0 { Ok(None) } else { Ok(Some(read_str(data, pos)?)) }
}

fn write_bytes(buf: &mut Vec<u8>, b: &[u8]) {
    buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
    buf.extend_from_slice(b);
}

fn read_bytes(data: &[u8], pos: &mut usize) -> Result<Vec<u8>, String> {
    if *pos + 4 > data.len() { return Err("truncated bytes len".into()); }
    let len = u32::from_le_bytes(data[*pos..*pos+4].try_into().unwrap()) as usize;
    *pos += 4;
    if *pos + len > data.len() { return Err("truncated bytes data".into()); }
    let b = data[*pos..*pos+len].to_vec();
    *pos += len;
    Ok(b)
}

fn write_kv_list(buf: &mut Vec<u8>, list: &[(String, String)]) {
    buf.extend_from_slice(&(list.len() as u32).to_le_bytes());
    for (k, v) in list {
        write_str(buf, k);
        write_str(buf, v);
    }
}

fn read_kv_list(data: &[u8], pos: &mut usize) -> Result<Vec<(String, String)>, String> {
    if *pos + 4 > data.len() { return Err("truncated kv count".into()); }
    let count = u32::from_le_bytes(data[*pos..*pos+4].try_into().unwrap()) as usize;
    *pos += 4;
    let mut list = Vec::with_capacity(count);
    for _ in 0..count {
        let k = read_str(data, pos)?;
        let v = read_str(data, pos)?;
        list.push((k, v));
    }
    Ok(list)
}

impl IpcRequest {
    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(256);
        write_str(&mut buf, &self.method);
        write_str(&mut buf, &self.uri);
        write_str(&mut buf, &self.query);
        write_opt_str(&mut buf, &self.content_type);
        write_opt_str(&mut buf, &self.cookie);
        write_str(&mut buf, &self.remote_addr);
        buf.push(if self.https { 1 } else { 0 });
        buf.extend_from_slice(&self.proto_num.to_le_bytes());
        buf.push(if self.head_only { 1 } else { 0 });
        write_str(&mut buf, &self.script_path);
        write_str(&mut buf, &self.document_root);
        write_opt_str(&mut buf, &self.open_basedir);
        write_bytes(&mut buf, &self.body);
        write_kv_list(&mut buf, &self.vars);
        buf.extend_from_slice(&(self.max_out as u64).to_le_bytes());
        buf.extend_from_slice(&(self.max_hdr as u64).to_le_bytes());
        buf.extend_from_slice(&(self.max_log as u64).to_le_bytes());
        buf.extend_from_slice(&self.max_execution_time.to_le_bytes());
        buf
    }

    pub fn decode(data: &[u8]) -> Result<Self, String> {
        let mut pos = 0;
        let method = read_str(data, &mut pos)?;
        let uri = read_str(data, &mut pos)?;
        let query = read_str(data, &mut pos)?;
        let content_type = read_opt_str(data, &mut pos)?;
        let cookie = read_opt_str(data, &mut pos)?;
        let remote_addr = read_str(data, &mut pos)?;
        if pos >= data.len() { return Err("truncated https".into()); }
        let https = data[pos] != 0;
        pos += 1;
        if pos + 4 > data.len() { return Err("truncated proto_num".into()); }
        let proto_num = i32::from_le_bytes(data[pos..pos+4].try_into().unwrap());
        pos += 4;
        if pos >= data.len() { return Err("truncated head_only".into()); }
        let head_only = data[pos] != 0;
        pos += 1;
        let script_path = read_str(data, &mut pos)?;
        let document_root = read_str(data, &mut pos)?;
        let open_basedir = read_opt_str(data, &mut pos)?;
        let body = read_bytes(data, &mut pos)?;
        let vars = read_kv_list(data, &mut pos)?;
        if pos + 8 > data.len() { return Err("truncated max_out".into()); }
        let max_out = u64::from_le_bytes(data[pos..pos+8].try_into().unwrap()) as usize;
        pos += 8;
        if pos + 8 > data.len() { return Err("truncated max_hdr".into()); }
        let max_hdr = u64::from_le_bytes(data[pos..pos+8].try_into().unwrap()) as usize;
        pos += 8;
        if pos + 8 > data.len() { return Err("truncated max_log".into()); }
        let max_log = u64::from_le_bytes(data[pos..pos+8].try_into().unwrap()) as usize;
        pos += 8;
        if pos + 4 > data.len() { return Err("truncated max_execution_time".into()); }
        let max_execution_time = u32::from_le_bytes(data[pos..pos+4].try_into().unwrap());

        Ok(IpcRequest {
            method, uri, query, content_type, cookie, remote_addr, https,
            proto_num, head_only, script_path, document_root, open_basedir,
            body, vars, max_out, max_hdr, max_log, max_execution_time,
        })
    }
}

impl IpcResponse {
    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(256 + self.body.len());
        buf.extend_from_slice(&self.flags.to_le_bytes());
        buf.extend_from_slice(&self.status.to_le_bytes());
        buf.extend_from_slice(&self.exit_status.to_le_bytes());
        write_bytes(&mut buf, &self.body);
        write_bytes(&mut buf, &self.log);
        write_kv_list(&mut buf, &self.headers);
        buf
    }

    pub fn decode(data: &[u8]) -> Result<Self, String> {
        let mut pos = 0;
        if pos + 4 > data.len() { return Err("truncated flags".into()); }
        let flags = u32::from_le_bytes(data[pos..pos+4].try_into().unwrap());
        pos += 4;
        if pos + 4 > data.len() { return Err("truncated status".into()); }
        let status = i32::from_le_bytes(data[pos..pos+4].try_into().unwrap());
        pos += 4;
        if pos + 4 > data.len() { return Err("truncated exit_status".into()); }
        let exit_status = i32::from_le_bytes(data[pos..pos+4].try_into().unwrap());
        pos += 4;
        let body = read_bytes(data, &mut pos)?;
        let log = read_bytes(data, &mut pos)?;
        let headers = read_kv_list(data, &mut pos)?;

        Ok(IpcResponse { flags, status, exit_status, body, log, headers })
    }
}

/// Write a length-prefixed frame.
pub fn write_frame<W: Write>(w: &mut W, payload: &[u8]) -> std::io::Result<()> {
    // Single write: length prefix + payload in one buffer, one syscall.
    // The previous two-write form cost an extra sendto/recv round-trip's
    // worth of kernel wake-ups on the read side.
    let len = payload.len() as u32;
    let mut buf = Vec::with_capacity(4 + payload.len());
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(payload);
    w.write_all(&buf)?;
    w.flush()?;
    Ok(())
}

/// Read a length-prefixed frame. Returns None on clean EOF.
pub fn read_frame<R: Read>(r: &mut R) -> std::io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > 64 * 1024 * 1024 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

/// Encode a request to binary payload.
pub fn encode_request(req: &IpcRequest) -> Result<Vec<u8>, String> {
    Ok(req.encode())
}

/// Decode a request from binary payload.
pub fn decode_request(data: &[u8]) -> Result<IpcRequest, String> {
    IpcRequest::decode(data)
}

/// Encode a response to binary payload.
pub fn encode_response(resp: &IpcResponse) -> Result<Vec<u8>, String> {
    Ok(resp.encode())
}

/// Decode a response from binary payload.
pub fn decode_response(data: &[u8]) -> Result<IpcResponse, String> {
    IpcResponse::decode(data)
}
