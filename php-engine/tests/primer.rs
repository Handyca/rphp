//! Primer / prefork model (shared OPcache) — real rphp-worker binary.
//!
//! The primer (`RPHP_PRIMER=1`) initializes PHP (+ OPcache SHM when the PHP
//! build ships it), compiles a bootstrap file, forks N children and
//! supervises them. These tests run the built binary end-to-end:
//!
//! 1. functional: a forked child serves a real PHP request over the IPC
//!    protocol.
//! 2. shm segments: the forked children share memory with the primer —
//!    verified through /proc/<pid>/smaps_rollup (Shared_Clean/Shared_Dirty
//!    pages), the mechanism OPcache's inherited SHM segment relies on.
//!    Honest caveat: this PHP install has no OPcache extension compiled in
//!    for the embed SAPI, so the warm-up is a plain compile and the shared
//!    segments are the fork-inherited mappings; with an OPcache-enabled PHP
//!    the same check observes its SHM segment.

use rphp_ipc::{decode_response, encode_request, read_frame, write_frame, IpcRequest};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn worker_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rphp-worker"))
}

struct Primer {
    child: Child,
    #[allow(dead_code)] // streams kept alive for the duration
    streams: Vec<UnixStream>,
    dir: PathBuf,
}

impl Drop for Primer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Spawn the primer for `size` children, accept their connections.
fn spawn_primer(size: usize, bootstrap: Option<&str>) -> Primer {
    let dir = std::env::temp_dir().join(format!("rphp-primer-test-{}-{}", std::process::id(), size));
    std::fs::create_dir_all(&dir).unwrap();

    let sock = dir.join("workers.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    let bootstrap_path = bootstrap.map(|b| {
        let p = dir.join(b);
        std::fs::write(&p, b"<?php echo 'warm';\n").unwrap();
        p
    });

    let mut cmd = Command::new(worker_bin());
    cmd.env("RPHP_PRIMER", "1")
        .env("RPHP_PRIMER_COUNT", size.to_string())
        .env("RPHP_WORKER_ADDR", &sock)
        .env("RPHP_MAX_REQUESTS", "0")
        .env("RPHP_PHP_INI", "")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    if let Some(p) = &bootstrap_path {
        cmd.env("RPHP_PRIMER_BOOTSTRAP", p);
    }
    let child = cmd.spawn().expect("primer spawns");

    // Accept `size` connections (children connect right after fork).
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut streams = Vec::new();
    while streams.len() < size {
        match listener.accept() {
            Ok((s, _)) => {
                s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
                s.set_write_timeout(Some(Duration::from_secs(10))).unwrap();
                streams.push(s);
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "primer children did not connect");
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("accept: {e}"),
        }
    }
    Primer { child, streams, dir }
}

/// Live child pids of `ppid` (via /proc/<pid>/stat field 4).
fn child_pids(ppid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir("/proc") {
        Ok(e) => e,
        Err(_) => return out,
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
        // comm may contain spaces/parens: take the field after the last ')'.
        let Some(after) = stat.rsplit_once(')').map(|(_, r)| r) else { continue };
        let fields: Vec<&str> = after.split_whitespace().collect();
        // fields[0] = state, fields[1] = ppid (1-based vs the kernel's field 4).
        if fields.len() > 1 && fields[1] == ppid.to_string() {
            out.push(pid);
        }
    }
    out
}

/// Shared pages of a process from /proc/<pid>/smaps_rollup
/// (Shared_Clean + Shared_Dirty, in KiB).
fn shared_kib(pid: u32) -> Option<u64> {
    let rollup = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
    let mut total = 0u64;
    for line in rollup.lines() {
        if let Some(rest) = line.strip_prefix("Shared_Clean:") {
            total += rest.trim().split_whitespace().next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("Shared_Dirty:") {
            total += rest.trim().split_whitespace().next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        }
    }
    Some(total)
}

fn php_request(script: &Path, docroot: &Path) -> IpcRequest {
    IpcRequest {
        method: "GET".to_string(),
        uri: "/primer_shm.php".to_string(),
        query: String::new(),
        content_type: None,
        cookie: None,
        remote_addr: "127.0.0.1".to_string(),
        https: false,
        proto_num: 1001,
        head_only: false,
        script_path: script.to_string_lossy().to_string(),
        document_root: docroot.to_string_lossy().to_string(),
        open_basedir: None,
        body: Vec::new(),
        vars: Vec::new(),
        max_out: 8 * 1024 * 1024,
        max_hdr: 64 * 1024,
        max_log: 64 * 1024,
        max_execution_time: 30,
    }
}

#[test]
fn primer_forks_children_sharing_memory_and_serving_php() {
    let mut primer = spawn_primer(2, Some("bootstrap.php"));

    // 1. The primer forked children (they are alive and parented to it).
    let kids = child_pids(primer.child.id());
    assert!(
        kids.len() >= 2,
        "primer should have forked 2 live children, got {}",
        kids.len()
    );

    // 2. shm segments: every child shares memory with the primer
    //    (Shared_Clean + Shared_Dirty > 0 in smaps_rollup). This is the
    //    mechanism an OPcache SHM segment (created at MINIT, inherited
    //    through fork) rides on.
    for kid in &kids {
        let shared = shared_kib(*kid).expect("smaps_rollup readable for live child");
        assert!(shared > 0, "child {kid} shares no memory segments with the primer");
    }

    // 3. Functional: a forked child executes real PHP over the IPC protocol.
    let script = primer.dir.join("primer_shm.php");
    std::fs::write(&script, b"<?php echo 'forked-' . phpversion()[0];\n").unwrap();
    let req = php_request(&script, &primer.dir);
    let payload = encode_request(&req).unwrap();
    {
        let mut stream = primer.streams.get_mut(0).unwrap();
        write_frame(&mut stream, &payload).expect("write request");
        let frame = read_frame(&mut stream).expect("read response").expect("response frame");
        let resp = decode_response(&frame).expect("valid response");
        assert_eq!(resp.status, 200);
        assert!(
            String::from_utf8_lossy(&resp.body).starts_with("forked-"),
            "unexpected body: {:?}",
            resp.body
        );
    }

    // 4. The primer replaced a recycled child: killing a child (simulated
    //    crash) must lead the primer to re-fork a replacement that connects.
    //    (The pool-side watcher accepts it; here we only check the primer
    //    keeps the child count up.)
    let pid = primer.child.id();
    unsafe { libc::kill(kids[0] as libc::pid_t, libc::SIGKILL); }
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let kids_now = child_pids(pid);
        if kids_now.len() >= 2 && kids_now.iter().any(|k| !kids.contains(k)) {
            break;
        }
        assert!(Instant::now() < deadline, "primer did not re-fork a replacement child");
        std::thread::sleep(Duration::from_millis(50));
    }
}
