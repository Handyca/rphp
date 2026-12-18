//! r-php: in-process PHP embedding (NTS embed SAPI) behind a single worker.
//!
//! Directory isolation: this crate lives at `rphp/php-engine` and its package
//! name is `r-php`. The earlier prototype at `rphp/archive/php-engine-prototype` is archived,
//! excluded from the workspace and must not be used or edited for this engine.
//! Staging copy (`embed-worker-recovery`) is oracle/review evidence only.
//!
//! Design:
//! - One process-wide runtime. `PhpWorker::spawn` may succeed once per process;
//!   a second spawn (even after shutdown) returns `Err`, because PHP module
//!   restart inside one process is not supported. Shared users call
//!   `shared_worker_with`/`shared_worker`, which spawn at most once.
//! - All PHP calls run on one dedicated OS thread (the runtime is NTS). Callers
//!   submit jobs through a bounded `sync_channel`; `try_send` gives an immediate
//!   `QueueFull` under pressure instead of blocking.
//! - Each request is a fresh PHP request (`request_startup` .. `request_shutdown`).
//!   Request state, functions, classes, globals and the status code do not leak.
//! - Script execution time is bounded by `max_execution_time` (default 30s,
//!   `ZEND_INI_SYSTEM`-locked so scripts cannot raise or disable it). PHP arms
//!   its SIGPROF itimer per request; SIGPROF is blocked on every thread that
//!   can be reached from this crate so it is only ever delivered to the worker.
//!   A timeout fails the request with `RequestError::Timeout` and does not
//!   poison the runtime.
//! - A fatal-class error (E_ERROR, E_USER_ERROR, core/compile/parse errors,
//!   uncaught exceptions) fails that request with `Fatal`. The runtime is then
//!   in "needs recovery" state: the next request attempts a full
//!   `php_request_startup`; if it completes cleanly the runtime is recovered
//!   (flagged `RPHP_F_RECOVERED` by the shim). After 3 consecutive fatals, or a
//!   startup/shutdown failure, the runtime is poisoned stickily and later jobs
//!   get `Poisoned` without touching PHP. Output, header caps and timeouts fail
//!   only the request that hit them; log truncation is informational.
//! - `multipart/form-data` bodies are parsed by PHP's rfc1867 handler
//!   (`file_uploads=1`); `$_FILES` and `$_POST` are populated during request
//!   startup. Bodies with an unregistered content type reach `php://input`.
//! - The C shim (`src/php_rust_shim.c`) owns every buffer PHP may read or write
//!   during a request and returns it as a result; no Rust callback is invoked
//!   from C, and every PHP call that can longjmp is inside `zend_try`.
//!
//! Known limitations (not fixed here):
//! - One NTS runtime thread: requests are serialized, not parallel.
//! - SIGPROF is blocked in the spawn caller and the worker only. Foreign threads
//!   created before `PhpWorker::spawn` (e.g. an existing HTTP pool) are outside
//!   this crate's reach; a SIGPROF delivered there while a request runs takes
//!   PHP's soft path (set VM interrupt flags) and the worker still aborts the
//!   script. PHP's hard-timeout last resort (2s past the soft timeout, default
//!   `hard_timeout` INI) terminates the process with `_exit(124)`, same as FPM.
//! - `max_input_time` stays disabled (`-1`): arming the timer at request startup
//!   already covers script execution in this single-worker setup.

use libc::{c_char, c_int, c_uint, size_t};
use std::ffi::CString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, OnceLock};
use std::thread;

/// INI that every embedded request runs under. Caller overrides come after it,
/// but the execution timer is re-appended after the overrides: the
/// `max_execution_time` config field is authoritative.
const BASE_INI: &str = "\
html_errors=0
register_argc_argv=0
implicit_flush=1
output_buffering=0
max_input_time=-1
display_errors=0
log_errors=1
ignore_user_abort=0
expose_php=0
variables_order=GPCS
enable_post_data_reading=1
file_uploads=1
zend_extension=opcache
opcache.enable=1
opcache.enable_cli=1
opcache.memory_consumption=128
opcache.max_accelerated_files=10000
";

// ---- C ABI (mirrors src/rphp_shim.h) ----

const RPHP_F_BAILOUT: c_uint = 0x01;
const RPHP_F_OUT_LIMIT: c_uint = 0x02;
const RPHP_F_HDR_LIMIT: c_uint = 0x04;
const RPHP_F_STARTUP_FAIL: c_uint = 0x10;
const RPHP_F_SHUTDOWN_FAIL: c_uint = 0x20;
const RPHP_F_FATAL_NONBAIL: c_uint = 0x40;
const RPHP_F_TIMEOUT: c_uint = 0x80;
#[allow(dead_code)] // informational only; recovery state is tracked from results
const RPHP_F_RECOVERED: c_uint = 0x100;
const RPHP_KIND_FILE: c_int = 0;
const RPHP_KIND_EVAL: c_int = 1;

#[repr(C)]
struct RphpKv {
    k: *const c_char,
    v: *const c_char,
    vlen: size_t,
}

#[repr(C)]
struct RphpReq {
    kind: c_int,
    script: *const c_char,
    script_len: size_t,
    method: *const c_char,
    uri: *const c_char,
    query: *const c_char,
    content_type: *const c_char,
    cookie: *const c_char,
    open_basedir: *const c_char,
    body: *const u8,
    body_len: size_t,
    head_only: c_int,
    proto_num: c_int,
    vars: *const RphpKv,
    nvars: size_t,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RphpLimits {
    max_out: size_t,
    max_hdr: size_t,
    max_log: size_t,
    max_execution_time: c_uint,
}

#[repr(C)]
struct RphpBytes {
    p: *mut u8,
    n: size_t,
}

#[repr(C)]
struct RphpResult {
    flags: c_uint,
    status: c_int,
    exit_status: c_int,
    out: *mut u8,
    out_len: size_t,
    log: *mut u8,
    log_len: size_t,
    hdrs: *mut RphpBytes,
    nhdrs: size_t,
}

extern "C" {
    fn rphp_module_init(ini_entries: *const c_char, executable_location: *const c_char) -> c_int;
    fn rphp_module_shutdown();
    fn rphp_execute(req: *const RphpReq, lim: *const RphpLimits, res: *mut RphpResult) -> c_int;
    fn rphp_result_free(res: *mut RphpResult);
}

// ---- public types ----

/// Runtime limits and INI for the singleton worker. Fixed at spawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeConfig {
    /// Response body cap per request (bytes). Exceeding it fails the request.
    pub max_output_bytes: usize,
    /// Sum of response header line bytes per request.
    pub max_header_bytes: usize,
    /// Log bytes kept per request; excess is truncated (informational flag).
    pub max_log_bytes: usize,
    /// Largest request body accepted by `execute`.
    pub max_body_bytes: usize,
    /// Script CPU-time budget in seconds (PHP `max_execution_time`,
    /// ITIMER_PROF/SIGPROF). 0 disables the limit. Locked as `ZEND_INI_SYSTEM`:
    /// scripts cannot raise or disable it. Clamped by PHP to 999999999.
    pub max_execution_time: u32,
    /// Extra INI lines. The execution timer value is re-appended after these,
    /// so `ini_overrides` cannot change `max_execution_time`.
    pub ini_overrides: String,
}

/// PHP rejects (disables) values above this in zend_set_timeout; refuse them
/// explicitly so a config typo cannot silently disable the limit.
const MAX_EXECUTION_TIME_LIMIT: u32 = 999_999_999;

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            max_output_bytes: 8 * 1024 * 1024,
            max_header_bytes: 64 * 1024,
            max_log_bytes: 64 * 1024,
            max_body_bytes: 1024 * 1024,
            max_execution_time: 30,
            ini_overrides: String::new(),
        }
    }
}

/// One request for the embedded runtime. Field semantics follow CGI:
/// `script_name` is the URL path of the script, `script_path` the absolute file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestInput {
    pub method: String,
    /// Raw request target (REQUEST_URI).
    pub uri: String,
    /// URL path of the script (SCRIPT_NAME).
    pub script_name: String,
    /// Query string without the leading '?'.
    pub query_string: String,
    /// Absolute path of the script file.
    pub script_path: PathBuf,
    /// Document root. When it is a directory, PHP's `open_basedir` is limited to it.
    pub document_root: PathBuf,
    pub content_type: Option<String>,
    /// Raw Cookie header value.
    pub cookie_raw: Option<String>,
    /// Raw request headers in received order (name, value).
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub remote_addr: String,
    /// "HTTP/1.0" or "HTTP/1.1".
    pub protocol: String,
    pub https: bool,
}

impl RequestInput {
    /// Minimal GET request for `script_path` under `document_root`.
    pub fn new(script_path: PathBuf, document_root: PathBuf) -> Self {
        let base = script_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Self {
            method: "GET".to_string(),
            uri: format!("/{}", base),
            script_name: format!("/{}", base),
            query_string: String::new(),
            script_path,
            document_root,
            content_type: None,
            cookie_raw: None,
            headers: Vec::new(),
            body: Vec::new(),
            remote_addr: String::new(),
            protocol: "HTTP/1.1".to_string(),
            https: false,
        }
    }
}

/// Result of one embedded request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhpResponse {
    pub status: u16,
    /// Headers in send order. Duplicates (e.g. several Set-Cookie) are kept.
    pub headers: Vec<(String, String)>,
    /// Raw body bytes (binary-safe).
    pub body: Vec<u8>,
    /// Log output (PHP error log), truncated at `max_log_bytes`.
    pub log: Vec<u8>,
    pub exit_status: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestError {
    /// The runtime was poisoned (3 consecutive fatals, or a failed startup/
    /// shutdown). Sticky; later jobs fail without touching PHP.
    Poisoned,
    /// Work queue is full (bounded). Retry later.
    QueueFull,
    /// Worker thread is gone.
    QueueClosed,
    /// Body larger than `max_body_bytes`; carries the rejected length.
    BodyTooLarge(usize),
    /// Input cannot be executed (NUL bytes, missing script, ...).
    InvalidInput(String),
    /// Request startup failed (poisons the runtime).
    StartupFailed,
    /// Request shutdown bailed out (poisons the runtime).
    ShutdownFailed,
    /// Output, header cap exceeded for this request (runtime stays healthy).
    LimitExceeded,
    /// `max_execution_time` reached during this request (HTTP: 504). The
    /// runtime runs request shutdown and stays usable.
    Timeout,
    /// Fatal error or uncaught bailout during the request. The next request
    /// attempts recovery; after 3 consecutive fatals the runtime is poisoned.
    Fatal,
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RequestError::Poisoned => write!(f, "php runtime poisoned"),
            RequestError::QueueFull => write!(f, "php queue full"),
            RequestError::QueueClosed => write!(f, "php worker closed"),
            RequestError::BodyTooLarge(n) => write!(f, "request body too large ({} bytes)", n),
            RequestError::InvalidInput(why) => write!(f, "invalid php request: {}", why),
            RequestError::StartupFailed => write!(f, "php request startup failed"),
            RequestError::ShutdownFailed => write!(f, "php request shutdown failed"),
            RequestError::LimitExceeded => write!(f, "php output limit exceeded"),
            RequestError::Timeout => write!(f, "php script exceeded max_execution_time"),
            RequestError::Fatal => write!(f, "php fatal error"),
        }
    }
}

impl std::error::Error for RequestError {}

// ---- worker ----

enum Work {
    Request(RequestInput),
    Eval(String),
}

struct Job {
    work: Work,
    reply: SyncSender<Result<PhpResponse, RequestError>>,
}

/// Handle to the singleton PHP worker. Cheap to clone; all clones share one
/// thread, one queue and one poison flag.
#[derive(Clone)]
pub struct PhpWorker {
    tx: SyncSender<Job>,
    poisoned: Arc<AtomicBool>,
    /// Jobs accepted into the queue and not yet taken by the worker thread.
    pending: Arc<AtomicUsize>,
    max_body: usize,
}

/// Process-wide: the runtime may be initialized at most once per process.
static STARTED: AtomicBool = AtomicBool::new(false);

/// Block or unblock SIGPROF on the calling thread. PHP arms a process-wide
/// `ITIMER_PROF` while a script runs; the signal must only ever be delivered
/// to the one thread that runs PHP, where `EG(bailout)` is valid. Returns
/// false when the OS call failed (best effort; nothing else uses SIGPROF).
fn sigprof_mask(how: c_int) -> bool {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        if libc::sigemptyset(&mut set) != 0 {
            return false;
        }
        if libc::sigaddset(&mut set, libc::SIGPROF) != 0 {
            return false;
        }
        libc::pthread_sigmask(how, &set, std::ptr::null_mut()) == 0
    }
}

impl PhpWorker {
    /// Start the embedded runtime on a dedicated thread. `queue_depth` bounds
    /// waiting jobs (>= 1). Fails if this process already started a runtime.
    ///
    /// As a process-wide safety measure, SIGPROF is blocked on the calling
    /// thread: threads created by the caller afterwards inherit that mask and
    /// can never receive PHP's timeout signal. Threads that already existed
    /// are outside this crate's reach (see the crate docs for the impact).
    pub fn spawn(cfg: RuntimeConfig, queue_depth: usize) -> Result<Self, String> {
        if queue_depth == 0 {
            return Err("queue_depth must be at least 1".to_string());
        }
        if cfg.max_output_bytes == 0 || cfg.max_header_bytes == 0 || cfg.max_log_bytes == 0 {
            return Err("runtime caps must be nonzero".to_string());
        }
        if cfg.max_execution_time > MAX_EXECUTION_TIME_LIMIT {
            return Err(format!(
                "max_execution_time {} exceeds the PHP limit of {}",
                cfg.max_execution_time, MAX_EXECUTION_TIME_LIMIT
            ));
        }
        if cfg.ini_overrides.contains('\0') {
            return Err("ini_overrides contains NUL".to_string());
        }
        if STARTED.swap(true, Ordering::SeqCst) {
            return Err("php runtime already started in this process".to_string());
        }
        // The worker thread inherits this mask and unblocks SIGPROF itself.
        sigprof_mask(libc::SIG_BLOCK);
        let max_body = cfg.max_body_bytes;
        let (tx, rx) = sync_channel::<Job>(queue_depth);
        let (ready_tx, ready_rx) = sync_channel::<Result<(), String>>(1);
        let poisoned = Arc::new(AtomicBool::new(false));
        let pending = Arc::new(AtomicUsize::new(0));
        let worker_poison = poisoned.clone();
        let worker_pending = pending.clone();
        thread::Builder::new()
            .name("r-php".to_string())
            .spawn(move || {
                // Only this thread may observe SIGPROF: EG(bailout) is valid here.
                sigprof_mask(libc::SIG_UNBLOCK);
                let panic_poison = worker_poison.clone();
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    worker_main(cfg, rx, ready_tx, worker_poison, worker_pending)
                })).is_err() {
                    panic_poison.store(true, Ordering::SeqCst);
                }
            })
            .map_err(|e| format!("spawn php worker thread: {}", e))?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(PhpWorker { tx, poisoned, pending, max_body }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("php worker exited during startup".to_string()),
        }
    }

    /// Jobs queued but not yet started by the worker (diagnostic; racy snapshot).
    pub fn pending_jobs(&self) -> usize {
        self.pending.load(Ordering::SeqCst)
    }

    /// True once the runtime is unrecoverable: 3 consecutive fatal requests,
    /// a failed request startup/shutdown, or a worker panic. While only "needs
    /// recovery" (up to 2 consecutive fatals), requests still run and a clean
    /// one restores the runtime.
    pub fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::SeqCst)
    }

    /// Run one request. Validation runs on the caller thread; the PHP work runs
    /// on the worker. No lock is held while waiting for the result.
    pub fn execute(&self, input: RequestInput) -> Result<PhpResponse, RequestError> {
        if self.is_poisoned() {
            return Err(RequestError::Poisoned);
        }
        validate_input(&input, self.max_body)?;
        self.submit(Work::Request(input))
    }

    /// Evaluate PHP code in a fresh request. Returns the captured output.
    pub fn eval_code(&self, code: &str) -> Result<PhpResponse, RequestError> {
        if self.is_poisoned() {
            return Err(RequestError::Poisoned);
        }
        if code.contains('\0') {
            return Err(RequestError::InvalidInput("code contains NUL".to_string()));
        }
        self.submit(Work::Eval(code.to_string()))
    }

    fn submit(&self, work: Work) -> Result<PhpResponse, RequestError> {
        let (reply_tx, reply_rx) = sync_channel(1);
        self.pending.fetch_add(1, Ordering::SeqCst);
        match self.tx.try_send(Job { work, reply: reply_tx }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.pending.fetch_sub(1, Ordering::SeqCst);
                return Err(RequestError::QueueFull);
            }
            Err(TrySendError::Disconnected(_)) => {
                self.pending.fetch_sub(1, Ordering::SeqCst);
                return Err(RequestError::QueueClosed);
            }
        }
        reply_rx.recv().unwrap_or(Err(RequestError::QueueClosed))
    }
}

// ---- primer / prefork model (shared OPcache) ----

/// Per-request limits for [`execute_inherited`] (the primer/prefork model
/// runs without a `PhpWorker` queue, so limits are passed explicitly).
/// Mirrors [`RuntimeConfig`] minus the INI overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestLimits {
    pub max_output_bytes: usize,
    pub max_header_bytes: usize,
    pub max_log_bytes: usize,
    pub max_body_bytes: usize,
    pub max_execution_time: u32,
}

impl From<&RuntimeConfig> for RequestLimits {
    fn from(cfg: &RuntimeConfig) -> Self {
        RequestLimits {
            max_output_bytes: cfg.max_output_bytes,
            max_header_bytes: cfg.max_header_bytes,
            max_log_bytes: cfg.max_log_bytes,
            max_body_bytes: cfg.max_body_bytes,
            max_execution_time: cfg.max_execution_time,
        }
    }
}

/// The process-wide INI text: base INI, caller overrides, then the execution
/// timer re-appended (so `ini_overrides` cannot change it). Shared by the
/// queued worker (`worker_main`) and the primer model (`module_init_inline`).
fn process_ini_text(cfg: &RuntimeConfig) -> String {
    format!(
        "{}{}\nmax_execution_time={}\nmax_input_time=-1\n",
        BASE_INI, cfg.ini_overrides, cfg.max_execution_time
    )
}

/// Initialize the embedded runtime on the CALLING thread, without the
/// `PhpWorker` queue/thread machinery. This is the entry point for the
/// rphp-worker *primer* (prefork) model: PHP — and every extension that
/// creates shared memory at module startup, notably OPcache — is initialized
/// once BEFORE `fork`, so each forked child inherits the initialized state
/// and the shared memory segment. May be called at most once per process
/// (like [`PhpWorker::spawn`]); after it, `PhpWorker::spawn` fails and the
/// primer child must serve requests through [`execute_inherited`].
///
/// Fork-safety contract: call this on the thread that will later `fork`, and
/// keep the primer effectively single-threaded until forking is done.
pub fn module_init_inline(cfg: &RuntimeConfig) -> Result<(), String> {
    if cfg.max_output_bytes == 0 || cfg.max_header_bytes == 0 || cfg.max_log_bytes == 0 {
        return Err("runtime caps must be nonzero".to_string());
    }
    if cfg.max_execution_time > MAX_EXECUTION_TIME_LIMIT {
        return Err(format!(
            "max_execution_time {} exceeds the PHP limit of {}",
            cfg.max_execution_time, MAX_EXECUTION_TIME_LIMIT
        ));
    }
    if cfg.ini_overrides.contains('\0') {
        return Err("ini_overrides contains NUL".to_string());
    }
    if STARTED.swap(true, Ordering::SeqCst) {
        return Err("php runtime already started in this process".to_string());
    }
    // Storage must outlive the runtime: PHP keeps the INI text and executable
    // location for the whole process, so they are leaked once (same as
    // `worker_main`).
    let ini: &'static std::ffi::CStr = match CString::new(process_ini_text(cfg)) {
        Ok(s) => Box::leak(s.into_boxed_c_str()),
        Err(_) => return Err("ini contains NUL".to_string()),
    };
    let exe: &'static std::ffi::CStr = Box::leak(CString::new("rphp").unwrap().into_boxed_c_str());
    // SAFETY: called exactly once, on this thread, before any request.
    let rc = unsafe { rphp_module_init(ini.as_ptr(), exe.as_ptr()) };
    if rc != 0 {
        return Err("php module startup failed".to_string());
    }
    Ok(())
}

/// Run one request on the CALLING thread against a runtime already
/// initialized in this process (via [`module_init_inline`], or inherited
/// through `fork` from a process that used it). No queue, no worker thread:
/// the caller must guarantee it is the only thread executing PHP.
///
/// Unlike [`PhpWorker::execute`] there is no poison tracking here; the
/// primer child maps error kinds to recovery decisions itself.
pub fn execute_inherited(
    input: RequestInput,
    limits: RequestLimits,
) -> Result<PhpResponse, RequestError> {
    validate_input(&input, limits.max_body_bytes)?;
    let rphp_limits = RphpLimits {
        max_out: limits.max_output_bytes,
        max_hdr: limits.max_header_bytes,
        max_log: limits.max_log_bytes,
        max_execution_time: limits.max_execution_time,
    };
    run_request(&input, &rphp_limits)
}

fn worker_main(
    cfg: RuntimeConfig,
    rx: Receiver<Job>,
    ready: SyncSender<Result<(), String>>,
    poisoned: Arc<AtomicBool>,
    pending: Arc<AtomicUsize>,
) {
    // Storage must outlive the runtime: INI and executable path are kept by PHP
    // for the whole process, so they are leaked once and never freed.
    // These are host-safety constraints, not caller-overridable defaults. The
    // timer value is re-appended after the overrides so `ini_overrides` cannot
    // change it; the shim re-asserts it per request from rphp_limits anyway.
    let ini: &'static std::ffi::CStr = match CString::new(process_ini_text(&cfg)) {
        Ok(s) => Box::leak(s.into_boxed_c_str()),
        Err(_) => {
            let _ = ready.send(Err("ini contains NUL".to_string()));
            return;
        }
    };
    let exe: &'static std::ffi::CStr = Box::leak(CString::new("rphp").unwrap().into_boxed_c_str());

    // SAFETY: called exactly once, on this thread, before any request.
    let rc = unsafe { rphp_module_init(ini.as_ptr(), exe.as_ptr()) };
    if rc != 0 {
        poisoned.store(true, Ordering::SeqCst);
        let _ = ready.send(Err("php module startup failed".to_string()));
        return;
    }
    let _ = ready.send(Ok(()));

    let limits = RphpLimits {
        max_out: cfg.max_output_bytes,
        max_hdr: cfg.max_header_bytes,
        max_log: cfg.max_log_bytes,
        max_execution_time: cfg.max_execution_time,
    };

    // Fatal recovery state. A fatal fails its own request; the runtime stays
    // "needs recovery" (`consecutive_fatal > 0`) and the NEXT request attempts
    // a full request startup — every request here runs startup..shutdown, so
    // serving the next job IS the recovery attempt. A clean request (or any
    // non-fatal per-request failure such as a timeout, which proves
    // startup+exec+shutdown ran) clears the state. After MAX_CONSECUTIVE_FATALS
    // fatals in a row the runtime is assumed corrupted and poisoned instead of
    // being retried forever.
    const MAX_CONSECUTIVE_FATALS: usize = 3;
    let mut consecutive_fatal: usize = 0;

    for job in rx.iter() {
        pending.fetch_sub(1, Ordering::SeqCst);
        if poisoned.load(Ordering::SeqCst) {
            let _ = job.reply.send(Err(RequestError::Poisoned));
            continue;
        }
        let result = match job.work {
            Work::Request(input) => run_request(&input, &limits),
            Work::Eval(code) => run_eval(&code, &limits),
        };
        match &result {
            Ok(_) | Err(RequestError::LimitExceeded) | Err(RequestError::Timeout) => {
                // The request ran startup..shutdown cleanly enough; the runtime
                // is usable and any pending recovery has succeeded.
                consecutive_fatal = 0;
            }
            Err(RequestError::Fatal) => {
                consecutive_fatal += 1;
                if consecutive_fatal >= MAX_CONSECUTIVE_FATALS {
                    poisoned.store(true, Ordering::SeqCst);
                }
            }
            // A failed request startup/shutdown leaves the engine unusable.
            Err(RequestError::StartupFailed) | Err(RequestError::ShutdownFailed) => {
                poisoned.store(true, Ordering::SeqCst);
            }
            // Validation-only errors never reach this loop; be conservative
            // and leave the recovery state untouched.
            Err(_) => {}
        }
        let _ = job.reply.send(result);
    }
    // All handles dropped. A poisoned runtime is left as is; a healthy one
    // (including one only "needs recovery") shuts down: request shutdown is
    // what makes the runtime recoverable, so it must run here.
    if !poisoned.load(Ordering::SeqCst) {
        // SAFETY: no request is running (this thread is the only PHP caller).
        unsafe { rphp_module_shutdown() };
    }
}

// ---- request marshalling ----

/// Every CString and key/value the shim reads during one call. Heap buffers are
/// stable (no mutation after creation), so the pointers taken from them stay valid.
struct Owned {
    method: CString,
    uri: CString,
    query: CString,
    content_type: Option<CString>,
    cookie: Option<CString>,
    script: CString,
    open_basedir: Option<CString>,
    _names: Vec<CString>,
    _values: Vec<CString>,
    kvs: Vec<RphpKv>,
}

fn cstr(s: &str) -> Result<CString, RequestError> {
    CString::new(s).map_err(|_| RequestError::InvalidInput("NUL byte in field".to_string()))
}

fn validate_input(input: &RequestInput, max_body: usize) -> Result<(), RequestError> {
    if input.body.len() > max_body {
        return Err(RequestError::BodyTooLarge(input.body.len()));
    }
    let mut checked: Vec<&str> = vec![
        &input.method,
        &input.uri,
        &input.script_name,
        &input.query_string,
        &input.remote_addr,
        &input.protocol,
    ];
    if let Some(ct) = &input.content_type {
        checked.push(ct);
    }
    if let Some(c) = &input.cookie_raw {
        checked.push(c);
    }
    for (k, v) in &input.headers {
        checked.push(k);
        checked.push(v);
    }
    for s in checked {
        if s.contains('\0') {
            return Err(RequestError::InvalidInput("NUL byte in request field".to_string()));
        }
    }
    if input.method.is_empty() {
        return Err(RequestError::InvalidInput("empty method".to_string()));
    }
    if !input.script_path.is_absolute() {
        return Err(RequestError::InvalidInput("script path must be absolute".to_string()));
    }
    if input.script_path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(RequestError::InvalidInput("NUL byte in script path".to_string()));
    }
    if !input.script_path.is_file() {
        return Err(RequestError::InvalidInput("script is not a regular file".to_string()));
    }
    Ok(())
}

/// CGI server variables derived from the request.
fn server_vars(input: &RequestInput) -> Vec<(String, String)> {
    let mut vars: Vec<(String, String)> = vec![
        ("REQUEST_METHOD".into(), input.method.clone()),
        ("REQUEST_URI".into(), input.uri.clone()),
        ("QUERY_STRING".into(), input.query_string.clone()),
        ("SCRIPT_NAME".into(), input.script_name.clone()),
        ("PHP_SELF".into(), input.script_name.clone()),
        ("SCRIPT_FILENAME".into(), input.script_path.to_string_lossy().into_owned()),
        ("PATH_TRANSLATED".into(), input.script_path.to_string_lossy().into_owned()),
        ("DOCUMENT_ROOT".into(), input.document_root.to_string_lossy().into_owned()),
        ("SERVER_PROTOCOL".into(), input.protocol.clone()),
        ("SERVER_SOFTWARE".into(), "r-php".into()),
        ("GATEWAY_INTERFACE".into(), "CGI/1.1".into()),
        ("REMOTE_ADDR".into(), input.remote_addr.clone()),
        ("REQUEST_SCHEME".into(), if input.https { "https" } else { "http" }.into()),
    ];
    if input.https {
        vars.push(("HTTPS".into(), "on".into()));
    }
    if let Some(ct) = &input.content_type {
        vars.push(("CONTENT_TYPE".into(), ct.clone()));
    }
    if !input.body.is_empty() || input.method.eq_ignore_ascii_case("POST") {
        vars.push(("CONTENT_LENGTH".into(), input.body.len().to_string()));
    }
    if let Some(c) = &input.cookie_raw {
        vars.push(("HTTP_COOKIE".into(), c.clone()));
    }
    for (name, value) in &input.headers {
        let lower = name.to_ascii_lowercase();
        if matches!(lower.as_str(), "content-type" | "content-length" | "cookie") {
            continue;
        }
        let mut key = String::from("HTTP_");
        for c in name.chars() {
            key.push(if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' });
        }
        match vars.iter_mut().find(|(k, _)| *k == key) {
            // repeated header lines join with ", " (RFC 9110 field combination)
            Some((_, v)) => {
                v.push_str(", ");
                v.push_str(value);
            }
            None => vars.push((key, value.clone())),
        }
    }
    vars
}

fn build_owned(input: &RequestInput) -> Result<Owned, RequestError> {
    let vars = server_vars(input);
    let mut names = Vec::with_capacity(vars.len());
    let mut values = Vec::with_capacity(vars.len());
    for (k, v) in &vars {
        names.push(cstr(k)?);
        values.push(cstr(v)?);
    }
    let kvs: Vec<RphpKv> = names
        .iter()
        .zip(values.iter())
        .map(|(k, v)| RphpKv {
            k: k.as_ptr(),
            v: v.as_ptr(),
            vlen: v.as_bytes().len(),
        })
        .collect();
    // A POST without Content-Type still needs a body reader (php://input).
    let content_type = match (&input.content_type, input.method.eq_ignore_ascii_case("POST")) {
        (Some(ct), _) => Some(cstr(ct)?),
        (None, true) if !input.body.is_empty() => Some(cstr("application/octet-stream")?),
        _ => None,
    };
    let open_basedir = if input.document_root.is_dir() {
        Some(cstr(&input.document_root.to_string_lossy())?)
    } else {
        None
    };
    Ok(Owned {
        method: cstr(&input.method)?,
        uri: cstr(&input.uri)?,
        query: cstr(&input.query_string)?,
        content_type,
        cookie: match &input.cookie_raw {
            Some(c) => Some(cstr(c)?),
            None => None,
        },
        script: cstr(&input.script_path.to_string_lossy())?,
        open_basedir,
        _names: names,
        _values: values,
        kvs,
    })
}

fn run_request(input: &RequestInput, limits: &RphpLimits) -> Result<PhpResponse, RequestError> {
    let owned = build_owned(input)?;
    let req = RphpReq {
        kind: RPHP_KIND_FILE,
        script: owned.script.as_ptr(),
        script_len: 0,
        method: owned.method.as_ptr(),
        uri: owned.uri.as_ptr(),
        query: owned.query.as_ptr(),
        content_type: owned.content_type.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
        cookie: owned.cookie.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
        open_basedir: owned.open_basedir.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
        body: if input.body.is_empty() { std::ptr::null() } else { input.body.as_ptr() },
        body_len: input.body.len(),
        head_only: input.method.eq_ignore_ascii_case("HEAD") as c_int,
        proto_num: if input.protocol == "HTTP/1.0" { 1000 } else { 1001 },
        vars: owned.kvs.as_ptr(),
        nvars: owned.kvs.len(),
    };
    call_shim(&req, limits)
}

fn run_eval(code: &str, limits: &RphpLimits) -> Result<PhpResponse, RequestError> {
    let method = cstr("GET")?;
    let uri = cstr("/")?;
    let query = cstr("")?;
    let req = RphpReq {
        kind: RPHP_KIND_EVAL,
        script: code.as_ptr() as *const c_char,
        script_len: code.len(),
        method: method.as_ptr(),
        uri: uri.as_ptr(),
        query: query.as_ptr(),
        content_type: std::ptr::null(),
        cookie: std::ptr::null(),
        open_basedir: std::ptr::null(),
        body: std::ptr::null(),
        body_len: 0,
        head_only: 0,
        proto_num: 1001,
        vars: std::ptr::null(),
        nvars: 0,
    };
    call_shim(&req, limits)
}

fn call_shim(req: &RphpReq, limits: &RphpLimits) -> Result<PhpResponse, RequestError> {
    let mut res = RphpResult {
        flags: 0,
        status: 0,
        exit_status: 0,
        out: std::ptr::null_mut(),
        out_len: 0,
        log: std::ptr::null_mut(),
        log_len: 0,
        hdrs: std::ptr::null_mut(),
        nhdrs: 0,
    };
    // SAFETY: `req` and everything it points to are alive for this call; `limits`
    // is a valid struct; `res` is zeroed and owned by us until rphp_result_free.
    let rc = unsafe { rphp_execute(req, limits, &mut res) };
    if rc != 0 {
        return Err(RequestError::InvalidInput("shim rejected request".to_string()));
    }
    let copy = |p: *mut u8, n: size_t| -> Vec<u8> {
        if p.is_null() || n == 0 {
            Vec::new()
        } else {
            // SAFETY: shim guarantees p points to n bytes until rphp_result_free.
            unsafe { std::slice::from_raw_parts(p, n) }.to_vec()
        }
    };
    let body = copy(res.out, res.out_len);
    let log = copy(res.log, res.log_len);
    let mut headers = Vec::new();
    if !res.hdrs.is_null() {
        // SAFETY: nhdrs entries, valid until rphp_result_free.
        let entries = unsafe { std::slice::from_raw_parts(res.hdrs, res.nhdrs) };
        for e in entries {
            let line = copy(e.p, e.n);
            let text = String::from_utf8_lossy(&line).into_owned();
            if let Some((name, value)) = text.split_once(':') {
                headers.push((name.trim().to_string(), value.trim_start().to_string()));
            }
        }
    }
    let flags = res.flags;
    let status = res.status;
    let exit_status = res.exit_status;
    // SAFETY: res was filled by rphp_execute; this releases every buffer once.
    unsafe { rphp_result_free(&mut res) };

    // A timeout bailout fails only this request (HTTP 504); the runtime ran a
    // full request shutdown and stays usable. Checked before the fatal mapping,
    // because a timeout also raises the ordinary bailout flag.
    if flags & RPHP_F_TIMEOUT != 0 {
        return Err(RequestError::Timeout);
    }
    // Fatal-class errors (bailing or not, including uncaught exceptions) fail
    // the request. The runtime enters "needs recovery"; see worker_main.
    if flags & (RPHP_F_BAILOUT | RPHP_F_FATAL_NONBAIL) != 0 {
        return Err(RequestError::Fatal);
    }
    if flags & RPHP_F_STARTUP_FAIL != 0 {
        return Err(RequestError::StartupFailed);
    }
    if flags & RPHP_F_SHUTDOWN_FAIL != 0 {
        return Err(RequestError::ShutdownFailed);
    }
    if flags & (RPHP_F_OUT_LIMIT | RPHP_F_HDR_LIMIT) != 0 {
        return Err(RequestError::LimitExceeded);
    }
    Ok(PhpResponse {
        status: u16::try_from(status).unwrap_or(502),
        headers,
        body,
        log,
        exit_status,
    })
}

// ---- compatibility adapter ----

static SHARED: OnceLock<Result<PhpWorker, String>> = OnceLock::new();

/// Process-wide worker. The first call decides the configuration and queue depth;
/// later calls return the same handle (their arguments are ignored). A startup
/// failure is cached and returned to every later caller. Never spawns twice.
pub fn shared_worker_with(cfg: RuntimeConfig, queue_depth: usize) -> Result<PhpWorker, String> {
    SHARED
        .get_or_init(|| PhpWorker::spawn(cfg, queue_depth))
        .clone()
}

/// Process-wide default worker (default limits, queue depth 16).
pub fn shared_worker() -> Result<PhpWorker, String> {
    shared_worker_with(RuntimeConfig::default(), 16)
}

/// Compatibility handle over the singleton worker. Each `eval`/`run_file` is a
/// fresh request; no state is shared between calls except the process runtime.
pub struct PhpContext {
    worker: PhpWorker,
}

impl PhpContext {
    pub fn new() -> Result<Self, String> {
        Ok(Self { worker: shared_worker()? })
    }

    /// Evaluate a PHP snippet and return captured stdout.
    pub fn eval(&mut self, code: &str) -> Result<String, String> {
        let resp = self.worker.eval_code(code).map_err(|e| e.to_string())?;
        Ok(String::from_utf8_lossy(&resp.body).into_owned())
    }

    /// Execute a PHP file as a request and return its output.
    /// The file is run by PHP's script executor; its path is never embedded in source.
    pub fn run_file(&mut self, path: &Path) -> Result<String, String> {
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/"));
        let input = RequestInput::new(path.to_path_buf(), dir);
        let resp = self.worker.execute(input).map_err(|e| e.to_string())?;
        Ok(String::from_utf8_lossy(&resp.body).into_owned())
    }
}

// Compile-time guarantee: handles are shareable across threads.
#[allow(dead_code)]
fn _assert_send_sync() {
    fn check<T: Send + Sync>() {}
    check::<PhpWorker>();
    check::<PhpResponse>();
    check::<RequestError>();
}
