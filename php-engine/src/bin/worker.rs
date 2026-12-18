//! rphp-worker: standalone PHP worker process.
//!
//! Two process models:
//!
//! 1. Exec model (default): rphp-server spawns one rphp-worker per slot with
//!    a Unix socketpair fd in `RPHP_WORKER_FD`. Each process initializes its
//!    own PHP runtime.
//!
//! 2. Primer / prefork model (`RPHP_PRIMER=1`, opted in server-side via
//!    `RPHP_OPCACHE_PRIMER=1`): the server spawns ONE rphp-worker as a
//!    "primer". The primer
//!       a. initializes PHP — and every extension that creates shared memory
//!          at module startup, notably OPcache (its SHM segment is created
//!          during MINIT and inherited through `fork`),
//!       b. compiles the bootstrap file (`RPHP_PRIMER_BOOTSTRAP`), warming
//!          the OPcache SHM,
//!       c. forks `RPHP_PRIMER_COUNT` children (`libc::fork`); each child
//!          connects to the server's listener (`RPHP_WORKER_ADDR`) and runs
//!          the worker loop against the inherited runtime,
//!       d. supervises the children, re-forking replacements when one exits
//!          (crash, recycle, or shutdown).
//!
//! All `fork`/`waitpid` unsafe code lives in this binary only. Fork-safety
//! notes: the primer initializes PHP on its single main thread and is
//! effectively single-threaded when forking (no PhpWorker thread is started
//! in primer mode), which avoids the classic held-lock fork hazards. Caveats
//! that remain: children inherit a *copy* of the post-MINIT PHP state —
//! extensions that spawn threads, keep thread-local state, or lock at
//! fork time may misbehave under prefork; and if the PHP build lacks
//! OPcache (the current one does not ship it for the embed SAPI), the
//! warm-up still compiles the bootstrap file but nothing is shared through
//! an SHM segment — the prefork memory sharing itself still holds.

use rphp_ipc::{read_frame, write_frame, IpcRequest, IpcResponse};
use r_php::{PhpWorker, RequestError, RequestInput, RequestLimits, RuntimeConfig};
use std::os::unix::io::{FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static SHUTDOWN: AtomicBool = AtomicBool::new(false);
static REQUEST_COUNT: AtomicU64 = AtomicU64::new(0);

extern "C" fn handle_signal(_sig: libc::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

/// Runtime configuration from the environment (same in both models).
fn worker_config_from_env() -> RuntimeConfig {
    RuntimeConfig {
        ini_overrides: std::env::var("RPHP_PHP_INI").unwrap_or_default(),
        max_output_bytes: 8 * 1024 * 1024,
        max_header_bytes: 64 * 1024,
        max_log_bytes: 64 * 1024,
        max_body_bytes: 1024 * 1024,
        max_execution_time: 30,
    }
}

fn main() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_signal as *const () as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }

    if std::env::var("RPHP_PRIMER").as_deref() == Ok("1") {
        primer_main();
    }

    exec_model_main();
}

/// Exec model: this process IS the worker; the socketpair fd comes from env.
fn exec_model_main() -> ! {
    let fd: RawFd = std::env::var("RPHP_WORKER_FD")
        .expect("RPHP_WORKER_FD not set")
        .parse()
        .expect("RPHP_WORKER_FD not a number");

    let fd = unsafe { libc::dup(fd) };
    if fd < 0 {
        eprintln!("worker: dup failed");
        std::process::exit(1);
    }

    let mut stream = unsafe { UnixStream::from_raw_fd(fd) };
    stream.set_read_timeout(Some(std::time::Duration::from_secs(300))).ok();
    stream.set_write_timeout(Some(std::time::Duration::from_secs(30))).ok();

    let max_requests: u64 = std::env::var("RPHP_MAX_REQUESTS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10000);

    let cfg = worker_config_from_env();

    let worker = match PhpWorker::spawn(cfg, 1) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("worker: failed to spawn PHP runtime: {}", e);
            std::process::exit(1);
        }
    };

    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            break;
        }

        if max_requests > 0 && REQUEST_COUNT.load(Ordering::SeqCst) >= max_requests {
            eprintln!("worker: reached max_requests ({}), recycling", max_requests);
            break;
        }

        let frame = match read_frame(&mut stream) {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                eprintln!("worker: read error: {}", e);
                break;
            }
        };

        let req: IpcRequest = match rphp_ipc::decode_request(&frame) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("worker: invalid request payload: {}", e);
                let resp = IpcResponse {
                    flags: 0,
                    status: 400,
                    exit_status: 0,
                    body: b"Bad Request".to_vec(),
                    log: Vec::new(),
                    headers: Vec::new(),
                };
                if let Ok(payload) = rphp_ipc::encode_response(&resp) {
                    let _ = write_frame(&mut stream, &payload);
                }
                continue;
            }
        };

        REQUEST_COUNT.fetch_add(1, Ordering::SeqCst);

        let resp = match worker.execute(ipc_to_input(req)) {
            Ok(r) => IpcResponse {
                flags: 0,
                status: r.status as i32,
                exit_status: r.exit_status,
                body: r.body,
                log: r.log,
                headers: r.headers,
            },
            Err(e) => error_response(&e),
        };

        match rphp_ipc::encode_response(&resp) {
            Ok(payload) => {
                if write_frame(&mut stream, &payload).is_err() {
                    eprintln!("worker: write error");
                    break;
                }
            }
            Err(e) => {
                eprintln!("worker: serialize error: {}", e);
                break;
            }
        }
    }

    drop(worker);
    let _ = stream.shutdown(std::net::Shutdown::Both);
    std::process::exit(0);
}

// ---- primer / prefork model ----

/// Primer process: init PHP (+OPcache SHM), warm it with the bootstrap file,
/// fork the worker children, then supervise them forever.
fn primer_main() -> ! {
    let count: usize = std::env::var("RPHP_PRIMER_COUNT")
        .ok()
        .and_then(|s| s.parse().ok())
        .map(|n: usize| n.max(1))
        .unwrap_or(1);
    let addr = match std::env::var("RPHP_WORKER_ADDR") {
        Ok(a) if !a.is_empty() => a,
        _ => {
            eprintln!("primer: RPHP_WORKER_ADDR not set");
            std::process::exit(1);
        }
    };
    let cfg = worker_config_from_env();

    // 1. Initialize PHP + OPcache on this (single) thread, before any fork.
    if let Err(e) = r_php::module_init_inline(&cfg) {
        eprintln!("primer: php module init failed: {}", e);
        std::process::exit(1);
    }

    // 2. Compile the bootstrap file: with OPcache enabled the compiled
    // opcodes land in the SHM segment every forked child inherits. When the
    // PHP build has no OPcache this still runs (a plain compile) — it can
    // never make the children slower.
    if let Some(bs) = std::env::var("RPHP_PRIMER_BOOTSTRAP").ok().filter(|s| !s.is_empty()) {
        let path = PathBuf::from(&bs);
        let docroot = path.parent().map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"));
        let input = RequestInput::new(path, docroot);
        match r_php::execute_inherited(input, RequestLimits::from(&cfg)) {
            Ok(_) => eprintln!("primer: bootstrap compiled (warm-up complete)"),
            Err(e) => eprintln!("primer: bootstrap failed (continuing): {:?}", e),
        }
    }

    // 3. Fork the children; each inherits the initialized PHP state and the
    // OPcache SHM mapping.
    let mut pids: Vec<libc::pid_t> = Vec::with_capacity(count);
    for slot in 0..count {
        pids.push(fork_worker_child(&addr, slot));
    }

    // 4. Supervise: reap exits, re-fork replacements, honor shutdown.
    let mut status: libc::c_int = 0;
    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            for (slot, pid) in pids.iter().enumerate() {
                if *pid > 0 {
                    eprintln!("primer: shutdown, killing child {} (slot {})", pid, slot);
                    unsafe { libc::kill(*pid, libc::SIGKILL); }
                }
            }
            for pid in pids.iter() {
                if *pid > 0 {
                    unsafe { libc::waitpid(*pid, &mut status, 0); }
                }
            }
            std::process::exit(0);
        }
        let mut reaped = false;
        for (slot, pid) in pids.iter_mut().enumerate() {
            if *pid <= 0 {
                // Fork failed earlier (or never ran): refill the slot.
                *pid = fork_worker_child(&addr, slot);
                continue;
            }
            let r = unsafe { libc::waitpid(*pid, &mut status, libc::WNOHANG) };
            if r == *pid {
                eprintln!("primer: child {} (slot {}) exited, re-forking", pid, slot);
                *pid = fork_worker_child(&addr, slot);
                reaped = true;
            } else if r < 0 {
                // Child vanished without being reaped by us: refill.
                eprintln!("primer: waitpid({}) failed, re-forking slot {}", pid, slot);
                *pid = fork_worker_child(&addr, slot);
                reaped = true;
            }
        }
        if !reaped {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
}

/// Fork one worker child. In the child this runs the worker loop and never
/// returns (exits the process). Returns the child pid in the primer; `0`
/// signals a failed fork (the supervisor refills the slot later).
///
/// SAFETY: `fork` is called on the primer's single main thread after PHP
/// module init. No other thread exists at this point (primer mode never
/// starts the `PhpWorker` thread), so no thread-held locks can be copied in
/// a locked state. Everything after `fork() == 0` runs in the child only.
fn fork_worker_child(addr: &str, slot: usize) -> libc::pid_t {
    let addr = addr.to_string();
    unsafe {
        match libc::fork() {
            0 => child_worker_loop(&addr, slot),
            -1 => {
                eprintln!("primer: fork failed for slot {}: {}", slot, std::io::Error::last_os_error());
                0
            }
            pid => pid,
        }
    }
}

/// Worker-child loop (prefork child): connect to the server's listener and
/// serve requests with the runtime inherited from the primer. Never returns.
fn child_worker_loop(addr: &str, slot: usize) -> ! {
    // Die with the primer. The pool sets PR_SET_PDEATHSIG on the primer, but a
    // forked child is reparented to init when the primer dies, so it needs its
    // own parent-death signal or it outlives the server as an orphan.
    //
    // SAFETY: `prctl` is async-signal-safe and this runs on the child's only
    // thread immediately after fork.
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
    }

    let mut stream = match UnixStream::connect(addr) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("worker child {}: connect to {}: {}", slot, addr, e);
            std::process::exit(1);
        }
    };
    stream.set_read_timeout(Some(std::time::Duration::from_secs(300))).ok();
    stream.set_write_timeout(Some(std::time::Duration::from_secs(30))).ok();

    let max_requests: u64 = std::env::var("RPHP_MAX_REQUESTS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10000);
    let limits = RequestLimits::from(&worker_config_from_env());

    // Same consecutive-fatal policy as the engine's queued worker: fatals
    // fail their request, three in a row means the inherited runtime is
    // corrupted — exit so the primer re-forks a clean child.
    const MAX_CONSECUTIVE_FATALS: usize = 3;
    let mut consecutive_fatal: usize = 0;

    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            break;
        }
        if max_requests > 0 && REQUEST_COUNT.load(Ordering::SeqCst) >= max_requests {
            eprintln!("worker child {}: reached max_requests ({}), recycling", slot, max_requests);
            break;
        }
        let frame = match read_frame(&mut stream) {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                eprintln!("worker child {}: read error: {}", slot, e);
                break;
            }
        };
        let req: IpcRequest = match rphp_ipc::decode_request(&frame) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("worker child {}: invalid request: {}", slot, e);
                let resp = IpcResponse {
                    flags: 0,
                    status: 400,
                    exit_status: 0,
                    body: b"Bad Request".to_vec(),
                    log: Vec::new(),
                    headers: Vec::new(),
                };
                if let Ok(payload) = rphp_ipc::encode_response(&resp) {
                    let _ = write_frame(&mut stream, &payload);
                }
                continue;
            }
        };

        REQUEST_COUNT.fetch_add(1, Ordering::SeqCst);

        let resp = match r_php::execute_inherited(ipc_to_input(req), limits) {
            Ok(r) => {
                consecutive_fatal = 0;
                IpcResponse {
                    flags: 0,
                    status: r.status as i32,
                    exit_status: r.exit_status,
                    body: r.body,
                    log: r.log,
                    headers: r.headers,
                }
            }
            Err(e) => {
                match e {
                    RequestError::Fatal => {
                        consecutive_fatal += 1;
                        if consecutive_fatal >= MAX_CONSECUTIVE_FATALS {
                            eprintln!("worker child {}: runtime corrupted ({} consecutive fatals), exiting", slot, consecutive_fatal);
                            std::process::exit(1);
                        }
                    }
                    RequestError::StartupFailed | RequestError::ShutdownFailed => {
                        eprintln!("worker child {}: runtime startup/shutdown failed, exiting", slot);
                        std::process::exit(1);
                    }
                    _ => {}
                }
                error_response(&e)
            }
        };

        match rphp_ipc::encode_response(&resp) {
            Ok(payload) => {
                if write_frame(&mut stream, &payload).is_err() {
                    eprintln!("worker child {}: write error", slot);
                    break;
                }
            }
            Err(e) => {
                eprintln!("worker child {}: serialize error: {}", slot, e);
                break;
            }
        }
    }

    let _ = stream.shutdown(std::net::Shutdown::Both);
    std::process::exit(0);
}

/// IPC request -> engine input (shared by both models).
fn ipc_to_input(req: IpcRequest) -> RequestInput {
    let script_path = PathBuf::from(&req.script_path);
    let document_root = PathBuf::from(&req.document_root);
    let mut input = RequestInput::new(script_path, document_root);
    input.method = req.method;
    input.uri = req.uri;
    input.query_string = req.query;
    input.content_type = req.content_type;
    input.cookie_raw = req.cookie;
    input.body = req.body;
    input.remote_addr = req.remote_addr;
    input.protocol = if req.proto_num == 1000 { "HTTP/1.0".to_string() } else { "HTTP/1.1".to_string() };
    input.https = req.https;
    for (k, v) in &req.vars {
        input.headers.push((k.clone(), v.clone()));
    }
    input
}

/// RequestError -> IPC response (same mapping as the exec model).
fn error_response(e: &RequestError) -> IpcResponse {
    let (flags, status) = match e {
        RequestError::Poisoned => (0x01u32, 503),
        RequestError::QueueFull => (0x01u32, 503),
        RequestError::QueueClosed => (0x01u32, 503),
        RequestError::BodyTooLarge(_) => (0u32, 413),
        RequestError::InvalidInput(_) => (0u32, 400),
        RequestError::StartupFailed => (0x10u32, 503),
        RequestError::ShutdownFailed => (0x20u32, 503),
        RequestError::LimitExceeded => (0x02u32, 500),
        RequestError::Fatal => (0x01u32 | 0x40u32, 500),
        RequestError::Timeout => (0x80u32, 504),
    };
    IpcResponse {
        flags,
        status,
        exit_status: 0,
        body: Vec::new(),
        log: Vec::new(),
        headers: Vec::new(),
    }
}
