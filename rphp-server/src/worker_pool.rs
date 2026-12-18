//! Worker pool: supervised NTS PHP processes behind the Rust HTTP front.
//!
//! Each worker is a separate OS process running `rphp-worker`, communicating
//! over a Unix socketpair. One request per worker at a time. Pool manages
//! spawn, idle/busy state, crash recovery, and request-count recycling.
//!
//! Two spawn models:
//!
//! - **Exec model** (default): each slot is an independently spawned
//!   `rphp-worker` with its own socketpair fd; the pool owns the child and
//!   respawns it on exit/recycle.
//!
//! - **Primer / prefork model** (`WorkerPoolConfig::primer`, env
//!   `RPHP_OPCACHE_PRIMER=1`): the pool spawns ONE primer process that
//!   initializes PHP (+ any extension shared memory, notably OPcache),
//!   compiles a bootstrap file to warm the SHM, forks the worker children
//!   (each inheriting the shared memory segment), and supervises them. The
//!   children connect to a pool-owned Unix listener (`RPHP_WORKER_ADDR`)
//!   instead of receiving a socketpair; a watcher thread admits replacement
//!   children (the primer re-forks after a crash or recycle) and restarts a
//!   dead primer. The pool never kills individual children in this model:
//!   closing a slot's stream makes the child exit (EOF), the primer re-forks,
//!   and the replacement is assigned to the free slot.
//!
//! Enabled via feature `worker-pool`. Without it, this module is not compiled.

use rphp_ipc::{IpcRequest, IpcResponse};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Width of the lock-free idle bitmask: one bit per worker slot.
///
/// The mask is a single `u64`; a slot index at or beyond this width would
/// shift-overflow (panic in debug builds) or alias another slot's bit
/// (release builds), so `WorkerPool::new` rejects larger sizes rather than
/// expanding the representation.
pub(crate) const IDLE_MASK_BITS: usize = u64::BITS as usize;

/// Validate the configured pool size against the single-word idle mask.
///
/// A pool needs at least one worker, and at most the mask width. Shared with
/// the async front's PHP admission, so the configured execution bound and the
/// pool itself enforce the same authoritative limits (the `64` mask width lives
/// only here).
pub(crate) fn validate_pool_size(size: usize) -> Result<(), String> {
    if size == 0 {
        return Err("worker pool size must be at least 1, got 0".to_string());
    }
    if size > IDLE_MASK_BITS {
        return Err(format!(
            "worker pool size {} exceeds the {}-worker limit of the idle bitmask",
            size, IDLE_MASK_BITS
        ));
    }
    Ok(())
}

/// Configuration for a worker pool.
#[derive(Debug, Clone)]
pub struct WorkerPoolConfig {
    /// Number of worker processes.
    ///
    /// At least 1 and at most 64: each slot owns one bit of the lock-free idle
    /// mask. Invalid sizes are rejected by [`WorkerPool::new`] rather than
    /// aliasing another slot's bit (release builds), panicking on the shift
    /// (debug builds), or parking every request forever with no worker.
    pub size: usize,
    /// Path to the rphp-worker binary.
    pub worker_bin: String,
    /// PHP document root.
    pub docroot: String,
    /// Max requests per worker before recycling (0 = never).
    pub max_requests: u64,
    /// Wall-clock timeout per request (seconds).
    pub request_timeout: u32,
    /// Extra INI entries (newline-separated).
    pub ini_overrides: String,
    /// open_basedir confinement.
    pub open_basedir: Option<String>,
    /// Primer / prefork model (shared OPcache): spawn one primer process
    /// that initializes PHP + OPcache, compiles the bootstrap file
    /// (`RPHP_PRIMER_BOOTSTRAP`, read by the worker), forks `size` children
    /// and supervises them. Default off: the exec model spawns `size`
    /// independent workers.
    pub primer: bool,
}

impl Default for WorkerPoolConfig {
    fn default() -> Self {
        Self {
            size: 4,
            worker_bin: "rphp-worker".to_string(),
            docroot: "/tmp".to_string(),
            max_requests: 10000,
            request_timeout: 30,
            ini_overrides: String::new(),
            open_basedir: None,
            primer: false,
        }
    }
}

/// State of a single worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerState {
    Idle,
    Busy,
    Dead,
    Recycling,
}

/// A single worker process.
struct Worker {
    id: usize,
    child: Option<Child>,
    stream: Option<UnixStream>,
    state: WorkerState,
    request_count: u64,
}

impl Worker {
    fn spawn(id: usize, cfg: &WorkerPoolConfig) -> Result<Self, String> {
        let (parent_sock, child_sock) = UnixStream::pair()
            .map_err(|e| format!("socketpair: {}", e))?;

        // Make parent socket non-blocking for timeout handling
        parent_sock.set_read_timeout(Some(Duration::from_secs(cfg.request_timeout as u64 + 5))).ok();
        parent_sock.set_write_timeout(Some(Duration::from_secs(10))).ok();

        let child_fd = child_sock.as_raw_fd();

        let mut cmd = Command::new(&cfg.worker_bin);
        cmd.env("RPHP_WORKER_FD", child_fd.to_string())
            // The exec model is NOT the primer model. Set it explicitly so a
            // stray `RPHP_PRIMER=1` in the deployment's environment cannot
            // make the worker take the prefork path.
            .env("RPHP_PRIMER", "0")
            .env("RPHP_MAX_REQUESTS", cfg.max_requests.to_string())
            .env("RPHP_PHP_INI", &cfg.ini_overrides)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());

        if let Some(ref ob) = cfg.open_basedir {
            cmd.env("RPHP_OPEN_BASEDIR", ob);
        }

        // Clear close-on-exec on the child socket so it survives exec.
        // Then pass the original fd number via env.
        unsafe {
            let flags = libc::fcntl(child_fd, libc::F_GETFD);
            libc::fcntl(child_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
        }
        cmd.env("RPHP_WORKER_FD", child_fd.to_string());
        die_with_parent(&mut cmd);

        let child = cmd.spawn().map_err(|e| { eprintln!("spawn failed: {}", e); format!("spawn worker {}: {}", id, e) })?;

        // Close child socket in parent
        drop(child_sock);

        Ok(Worker {
            id,
            child: Some(child),
            stream: Some(parent_sock),
            state: WorkerState::Idle,
            request_count: 0,
        })
    }

    fn is_alive(&mut self) -> bool {
        if let Some(ref mut child) = self.child {
            match child.try_wait() {
                Ok(Some(_)) => {
                    self.state = WorkerState::Dead;
                    false
                }
                Ok(None) => true,
                Err(_) => {
                    self.state = WorkerState::Dead;
                    false
                }
            }
        } else {
            false
        }
    }

    fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.stream = None;
        self.state = WorkerState::Dead;
    }

    /// Transition to Dead, reaping the child process handle (kill + wait)
    /// so no zombie `Child` / live process is left behind in the slot.
    /// In primer mode `child` is `None` (pool never owns children), so this
    /// only closes the stream and marks the slot free for reassignment.
    fn mark_dead(&mut self) {
        self.kill();
    }
}

/// Primer-mode shared state: the primer child, the listener children connect
/// to, and the socket path. Held in an `Arc<Mutex<...>>` so the watcher
/// thread can respawn a dead primer while the pool is alive.
struct PrimerState {
    child: Option<Child>,
    /// Listened by the pool; children connect to `socket_path`.
    listener: UnixListener,
    socket_path: PathBuf,
}

/// Idle notification shared by dispatch waiters and the supervisor threads
/// (reaper / primer watcher).
///
/// Every event that frees exactly one worker slot — a request finishing, a
/// dead worker being respawned, a primer child being admitted — must set the
/// slot's idle-mask bit and then call [`Wakeups::notify_one`] once. A waiter
/// holds `generation`'s mutex while it re-checks its readiness predicate
/// (`idle_mask != 0`), so a release that races with a park cannot be lost:
///
/// * release before the waiter's check → the waiter sees the mask bit and
///   does not park;
/// * release after the check → the notifier blocks on the mutex until the
///   waiter is registered on the condvar (or has already re-acquired it),
///   so the notification reaches a wait that belongs to it.
///
/// Waking ONE waiter per freed slot is sufficient (and avoids a thundering
/// herd when N dispatchers queue on a busy pool): all waiters share the same
/// predicate, and a woken waiter can only find its slot gone if another
/// thread claimed it — that thread's own release sends the next
/// notification. A notification that finds no parked waiter is harmless
/// because a waiter evaluates `ready()` under the lock before parking, so it
/// still observes the mask bit.
///
/// `notify_one` may additionally release a waiter that is in the tiny window
/// between evaluating `ready()` and parking (its wait observes the
/// generation bump). That is harmless — the extra thread just re-checks the
/// mask — and a parked waiter is still woken whenever one exists.
///
/// `generation` distinguishes a real signal from a spurious condvar wakeup:
/// only a changed generation (or the deadline) ends the wait.
struct Wakeups {
    generation: Mutex<u64>,
    condvar: Condvar,
}

impl Wakeups {
    fn new() -> Self {
        Self {
            generation: Mutex::new(0),
            condvar: Condvar::new(),
        }
    }

    /// Wake one waiter: exactly one worker slot just became available.
    ///
    /// Call once per freed slot. Must not be called while holding a lock a
    /// waiter takes (waiters only read the idle mask), to keep the
    /// notification lock a leaf.
    fn notify_one(&self) {
        let mut generation = self.generation.lock().unwrap_or_else(|e| e.into_inner());
        *generation = generation.wrapping_add(1);
        self.condvar.notify_one();
    }

    /// Park until `ready()` holds, a release notifies, or `deadline` passes.
    ///
    /// Returns `true` when the caller must re-check the pool: `ready()` was
    /// already true, or a notification moved the generation. Returns `false`
    /// only when the deadline expired without a notification. `ready` is
    /// evaluated under the notification lock, which closes the
    /// check-then-park lost-wakeup window.
    fn wait_until(&self, deadline: Instant, ready: impl Fn() -> bool) -> bool {
        let mut generation = self.generation.lock().unwrap_or_else(|e| e.into_inner());
        if ready() {
            return true;
        }
        let snapshot = *generation;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, timeout) = self
                .condvar
                .wait_timeout(generation, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            generation = guard;
            if *generation != snapshot {
                // A release signalled the waiters: let the caller re-check.
                return true;
            }
            if timeout.timed_out() && Instant::now() >= deadline {
                return false;
            }
            // Spurious wakeup (or a marginally early timeout): keep waiting
            // for a real signal or the deadline.
        }
    }
}

/// Worker pool managing N PHP worker processes.
pub struct WorkerPool {
    config: WorkerPoolConfig,
    /// Per-worker mutexes: dispatch locks only the selected worker, not the
    /// whole pool. This eliminates the global lock contention that showed up
    /// as sched_yield (1.36/req) in the strace profile.
    workers: Arc<Vec<Mutex<Worker>>>,
    /// Bitmask of idle workers (bit i = worker i is idle). Lock-free read
    /// for dispatch's fast path; updated under the per-worker mutex.
    idle_mask: Arc<AtomicU64>,
    /// Primer model: the primer child + listener (exec model: `None`).
    primer: Arc<Mutex<Option<PrimerState>>>,
    /// Watcher thread run flag (primer model only).
    watcher_run: Option<Arc<AtomicBool>>,
    /// Reaper thread run flag (exec model only): periodically checks worker
    /// liveness so silently-crashed workers are respawned without a per-request
    /// cost.
    reaper_run: Option<Arc<AtomicBool>>,
    /// Round-robin cursor for idle-worker selection.
    dispatch_cursor: AtomicUsize,
    /// Wakes dispatch waiters whenever a worker may have become available.
    wake: Arc<Wakeups>,
}

impl WorkerPool {
    pub fn new(config: WorkerPoolConfig) -> Result<Self, String> {
        // Fail fast on a size the u64 idle mask cannot represent. Must run
        // before any slot is spawned and before the first `1 << index` shift:
        // a >64 pool would otherwise panic (debug) or silently alias bits and
        // hand requests to the wrong worker slot (release).
        validate_pool_size(config.size)?;
        if config.primer {
            Self::new_primer(config)
        } else {
            let mut workers: Vec<Mutex<Worker>> = Vec::with_capacity(config.size);
            let mut mask: u64 = 0;
            for i in 0..config.size {
                let w = match Worker::spawn(i, &config) {
                    Ok(w) => w,
                    Err(e) => {
                        // Reap already-spawned workers so a late spawn
                        // failure does not leak live children.
                        for w in &mut workers {
                            w.lock().unwrap_or_else(|e| e.into_inner()).kill();
                        }
                        return Err(e);
                    }
                };
                workers.push(Mutex::new(w));
                mask |= 1u64 << i;
            }
            let workers = Arc::new(workers);
            let idle_mask = Arc::new(AtomicU64::new(mask));
            let wake = Arc::new(Wakeups::new());
            // Background reaper
            let run = Arc::new(AtomicBool::new(true));
            let reaper_run = run.clone();
            let workers_handle = Arc::clone(&workers);
            let mask_handle = Arc::clone(&idle_mask);
            let wake_handle = Arc::clone(&wake);
            let cfg = config.clone();
            std::thread::Builder::new()
                .name("rphp-wp-reap".to_string())
                .spawn(move || reaper_loop(workers_handle, mask_handle, cfg, reaper_run, wake_handle))
                .map_err(|e| format!("spawn reaper thread: {}", e))?;
            Ok(WorkerPool {
                config,
                workers,
                idle_mask,
                primer: Arc::new(Mutex::new(None)),
                watcher_run: None,
                reaper_run: Some(run),
                dispatch_cursor: AtomicUsize::new(0),
                wake,
            })
        }
    }

    /// Primer / prefork model: spawn the primer, wait for its children to
    /// connect, then start the watcher that admits replacements.
    fn new_primer(config: WorkerPoolConfig) -> Result<Self, String> {
        let (listener, socket_path) = bind_worker_listener()?;
        let workers: Arc<Vec<Mutex<Worker>>> = Arc::new(
            (0..config.size)
                .map(|id| Mutex::new(Worker {
                    id,
                    child: None,
                    stream: None,
                    state: WorkerState::Dead,
                    request_count: 0,
                }))
                .collect(),
        );
        let idle_mask = Arc::new(AtomicU64::new(0)); // no idle workers initially
        let wake = Arc::new(Wakeups::new());
        let child = spawn_primer(&config, &socket_path)?;
        let primer = Arc::new(Mutex::new(Some(PrimerState {
            child: Some(child),
            listener,
            socket_path: socket_path.clone(),
        })));

        // Bounded wait for all children to connect (they fork+connect quickly;
        // the primer initializes PHP first, which on a loaded machine can take
        // a while). The deadline is a *stall* deadline: it is extended every
        // time a child connects, so a slow-but-progressing startup is not
        // mistaken for a failed one.
        let mut deadline = Instant::now() + Duration::from_secs(10 + config.size as u64);
        loop {
            let missing = workers
                .iter()
                .filter(|w| {
                    let w = w.lock().unwrap_or_else(|e| e.into_inner());
                    w.stream.is_none()
                })
                .count();
            if missing == 0 {
                break;
            }
            let assigned = assign_next_stream(
                &primer,
                &workers,
                &idle_mask,
                Duration::from_secs(config.request_timeout.max(1) as u64 + 5),
                &wake,
            )
            .unwrap_or(false);
            match assigned {
                true => {
                    // Progress: give the next child a fresh window.
                    deadline = Instant::now() + Duration::from_secs(10 + config.size as u64);
                    continue;
                }
                false => {
                    if Instant::now() >= deadline {
                        // Do not leak the primer (and its children) on failure.
                        if let Ok(mut p) = primer.lock() {
                            if let Some(mut st) = p.take() {
                                if let Some(mut c) = st.child.take() {
                                    let _ = c.kill();
                                    let _ = c.wait();
                                }
                                let _ = std::fs::remove_file(&st.socket_path);
                            }
                        }
                        return Err("primer workers did not connect in time".to_string());
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }

        let run = Arc::new(AtomicBool::new(true));
        let watcher_run = run.clone();
        let cfg = config.clone();
        let workers_handle = Arc::clone(&workers);
        let mask_handle = Arc::clone(&idle_mask);
        let primer_for_watch = Arc::clone(&primer);
        let wake_handle = Arc::clone(&wake);
        std::thread::Builder::new()
            .name("rphp-wp-watch".to_string())
            .spawn(move || watcher_loop(workers_handle, mask_handle, primer_for_watch, cfg, watcher_run, wake_handle))
            .map_err(|e| format!("spawn watcher thread: {}", e))?;

        Ok(WorkerPool {
            config,
            workers,
            idle_mask,
            primer,
            watcher_run: Some(run),
            reaper_run: None,
            dispatch_cursor: AtomicUsize::new(0),
            wake,
        })
    }

    /// Dispatch a request to an idle worker. Does NOT hold the pool lock during IPC.
    ///
    /// When every worker is busy the caller WAITS for one to free up (bounded
    /// by the request timeout) instead of failing. Failing here turned a
    /// burst larger than the pool into a wave of 502s.
    pub fn dispatch(&self, req: &IpcRequest) -> Result<IpcResponse, String> {
        let deadline = std::time::Instant::now()
            + std::time::Duration::from_secs(self.config.request_timeout.max(1) as u64);

        loop {
            // 1. Find a candidate idle worker via the lock-free idle mask.
            let mut candidate: Option<usize> = None;
            let mask = self.idle_mask.load(Ordering::Relaxed);
            if mask != 0 {
                let start = self.dispatch_cursor.load(Ordering::Relaxed);
                let n = self.workers.len();
                for k in 0..n {
                    let i = (start + k) % n;
                    if mask & (1u64 << i) != 0 {
                        candidate = Some(i);
                        self.dispatch_cursor.store((i + 1) % n, Ordering::Relaxed);
                        break;
                    }
                }
            }

            // 2. If a candidate exists, lock only that worker (not the whole pool).
            if let Some(idx) = candidate {
                let mut worker = self.workers[idx].lock().unwrap_or_else(|e| e.into_inner());

                // Double-check: another thread may have claimed it.
                if worker.state == WorkerState::Idle && worker.stream.is_some() {
                    // Primer-mode stale-socket release
                    if worker.state == WorkerState::Dead && worker.stream.is_some() {
                        worker.stream = None;
                    }
                    // Exec-mode respawn of dead workers happens in the reaper;
                    // here we just skip dead workers.
                    if worker.state == WorkerState::Dead {
                        drop(worker);
                        // Clear the stale bit
                        self.idle_mask.fetch_and(!(1u64 << idx), Ordering::Relaxed);
                        continue;
                    }

                    worker.state = WorkerState::Busy;
                    let mut stream = worker.stream.take().unwrap();
                    self.idle_mask.fetch_and(!(1u64 << idx), Ordering::Relaxed);
                    drop(worker); // unlock before IPC

                    // 3. Do IPC (no lock held)
                    let result = {
                        let send_result = (|| {
                            let payload = rphp_ipc::encode_request(req).map_err(|e| format!("encode error: {}", e))?;
                            rphp_ipc::write_frame(&mut stream, &payload).map_err(|e| format!("write error: {}", e))?;
                            Ok(())
                        })();

                        if let Err(e) = send_result {
                            let _ = stream.shutdown(std::net::Shutdown::Both);
                            let mut w = self.workers[idx].lock().unwrap_or_else(|e| e.into_inner());
                            w.mark_dead();
                            drop(w);
                            return Err(e);
                        }

                        let frame_result = rphp_ipc::read_frame(&mut stream);

                        match frame_result {
                            Ok(Some(data)) => {
                                match rphp_ipc::decode_response(&data) {
                                    Ok(resp) => {
                                        let mut w = self.workers[idx].lock().unwrap_or_else(|e| e.into_inner());
                                        w.stream = Some(stream);
                                        w.request_count += 1;
                                        let needs_recycle = self.config.max_requests > 0
                                            && w.request_count >= self.config.max_requests;
                                        let mut released = false;
                                        if needs_recycle {
                                            w.state = WorkerState::Recycling;
                                            if self.config.primer {
                                                // Drop closes the socket; shut down first so the
                                                // child sees EOF promptly, exits, and the primer
                                                // re-forks a replacement the watcher admits.
                                                if let Some(s) = w.stream.take() {
                                                    let _ = s.shutdown(std::net::Shutdown::Both);
                                                }
                                            } else {
                                                w.kill();
                                                let id = w.id;
                                                // Respawn inline for exec mode
                                                if let Ok(new_w) = Worker::spawn(id, &self.config) {
                                                    *w = new_w;
                                                    w.state = WorkerState::Idle;
                                                    self.idle_mask.fetch_or(1u64 << idx, Ordering::Relaxed);
                                                    released = true;
                                                } else {
                                                    w.state = WorkerState::Dead;
                                                }
                                            }
                                        } else {
                                            w.state = WorkerState::Idle;
                                            self.idle_mask.fetch_or(1u64 << idx, Ordering::Relaxed);
                                            released = true;
                                        }
                                        drop(w);
                                        // Wake one queued dispatch now that
                                        // this exact slot is reusable (primer
                                        // recycling has no slot yet: the
                                        // watcher notifies when the
                                        // replacement child is admitted).
                                        if released {
                                            self.wake.notify_one();
                                        }
                                        Ok(resp)
                                    }
                                    Err(e) => {
                                        let _ = stream.shutdown(std::net::Shutdown::Both);
                                        let mut w = self.workers[idx].lock().unwrap_or_else(|e| e.into_inner());
                                        w.mark_dead();
                                        drop(w);
                                        Err(format!("decode error: {}", e))
                                    }
                                }
                            }
                            Ok(None) => {
                                let _ = stream.shutdown(std::net::Shutdown::Both);
                                let mut w = self.workers[idx].lock().unwrap_or_else(|e| e.into_inner());
                                w.mark_dead();
                                drop(w);
                                Err("worker closed connection".to_string())
                            }
                            Err(e) => {
                                let _ = stream.shutdown(std::net::Shutdown::Both);
                                let mut w = self.workers[idx].lock().unwrap_or_else(|e| e.into_inner());
                                w.mark_dead();
                                drop(w);
                                Err(format!("read error: {}", e))
                            }
                        }
                    };

                    return result;
                }
                // Worker claimed by another thread; clear bit and retry
                self.idle_mask.fetch_and(!(1u64 << idx), Ordering::Relaxed);
                drop(worker);
                continue;
            }

            // 3. No idle worker available: park until one may be free
            // (bounded by the request deadline) instead of polling every
            // millisecond. `wait_until` re-checks the mask under the
            // notification lock, so a release between the read above and the
            // park is observed rather than slept through.
            if !self
                .wake
                .wait_until(deadline, || self.idle_mask.load(Ordering::Acquire) != 0)
            {
                return Err("no idle worker available".to_string());
            }
        }
    }

    /// Shutdown all workers gracefully.
    pub fn shutdown(&self) {
        // Stop the watcher/reaper first so they do not admit new workers mid-shutdown.
        if let Some(run) = &self.watcher_run {
            run.store(false, Ordering::SeqCst);
        }
        if let Some(run) = &self.reaper_run {
            run.store(false, Ordering::SeqCst);
        }
        // Primer model: kill the primer (its children orphan), then close the
        // slots — the orphans see EOF on their sockets and exit. Unlink the
        // listener socket. (Residual window: a child mid-request exits with a
        // truncated response; the exec model's kill() has the same property.)
        if let Ok(mut p) = self.primer.lock() {
            if let Some(mut st) = p.take() {
                if let Some(mut child) = st.child.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                let _ = std::fs::remove_file(&st.socket_path);
            }
        }
        for w in self.workers.iter() {
            let mut w = w.lock().unwrap_or_else(|e| e.into_inner());
            w.kill();
        }
    }

    /// Number of idle workers.
    pub fn idle_count(&self) -> usize {
        self.idle_mask.load(Ordering::Relaxed).count_ones() as usize
    }

    /// Total number of workers in the pool.
    pub fn total_count(&self) -> usize {
        self.workers.len()
    }
}

/// Bind the pool's worker listener at a unique path in the temp dir.
/// Best-effort `0600` on the socket file: only local same-uid processes may
/// connect (the exec model's socketpairs are anonymous fds, a strictly
/// smaller surface — noted as a primer-model tradeoff).
fn bind_worker_listener() -> Result<(UnixListener, PathBuf), String> {
    let dir = std::env::temp_dir();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    for attempt in 0..8u64 {
        let path = dir.join(format!("rphp-wp-{}-{}-{}.sock", std::process::id(), nanos, attempt));
        match UnixListener::bind(&path) {
            Ok(l) => {
                // The listener is NON-BLOCKING: `assign_next_stream` is called
                // from the watcher thread while it holds the workers lock, and
                // a blocking `accept()` there would starve every dispatch for
                // as long as no new child connected.
                l.set_nonblocking(true).ok();
                // SAFETY: chmod on the path we just bound; failure is ignored
                // (the pool still works, with the umask's permissions).
                unsafe {
                    if let Ok(c) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) {
                        libc::chmod(c.as_ptr(), 0o600);
                    }
                }
                return Ok((l, path));
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("bind worker listener: {}", e)),
        }
    }
    Err("could not bind a free worker listener path".to_string())
}

/// Make the child die when this process dies.
///
/// `WorkerPool::drop` calls `shutdown()`, but a `SIGKILL` never runs `Drop`, so
/// without this every PHP worker (and its OPcache) survived the server as an
/// orphan, holding memory and CPU across restarts. `PR_SET_PDEATHSIG` delivers
/// `SIGTERM` on parent death; the `getppid` re-check closes the race where the
/// parent dies between `fork` and the `prctl` call.
///
/// SAFETY: `pre_exec` runs in the forked child before `exec`. Only
/// async-signal-safe calls are made (`prctl`, `getppid`, `_exit`), no
/// allocation or locks.
fn die_with_parent(cmd: &mut Command) {
    let parent = std::process::id() as libc::pid_t;
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                libc::_exit(1);
            }
            Ok(())
        });
    }
}

/// Spawn the primer process for `size` children connecting to `addr`.
fn spawn_primer(config: &WorkerPoolConfig, addr: &std::path::Path) -> Result<Child, String> {
    let mut cmd = Command::new(&config.worker_bin);
    cmd.env("RPHP_PRIMER", "1")
        .env("RPHP_PRIMER_COUNT", config.size.to_string())
        .env("RPHP_WORKER_ADDR", addr)
        .env("RPHP_MAX_REQUESTS", config.max_requests.to_string())
        .env("RPHP_PHP_INI", &config.ini_overrides)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    if let Some(ref ob) = config.open_basedir {
        cmd.env("RPHP_OPEN_BASEDIR", ob);
    }
    die_with_parent(&mut cmd);
    cmd.spawn().map_err(|e| format!("spawn primer: {}", e))
}

/// Accept one connection (nonblocking listener) and assign it to the first
/// free slot. `Ok(true)` = assigned, `Ok(false)` = nothing pending / no slot.
fn assign_next_stream(
    primer: &Mutex<Option<PrimerState>>,
    workers: &[Mutex<Worker>],
    idle_mask: &AtomicU64,
    read_timeout: Duration,
    wake: &Wakeups,
) -> Result<bool, String> {
    let mut p = primer.lock().unwrap_or_else(|e| e.into_inner());
    let Some(st) = p.as_mut() else { return Err("primer state gone".to_string()) };
    // The parent's read timeout bounds how long it waits for the CHILD's
    // response, so it must cover a full PHP request (cold start + script
    // execution). It used to be a flat 5 s, which cut requests short and
    // killed the worker. It now follows the pool's request timeout, the same
    // bound the exec model uses.
    //
    // The child's own read timeout (300 s) is separate: it bounds how long the
    // child waits for the NEXT request. The two live on different ends of the
    // socket — `SO_RCVTIMEO` is per-endpoint, not shared (verified with a
    // standalone probe).
    let write_timeout = Duration::from_secs(30);
    match st.listener.accept() {
        // The listener is non-blocking: no child is waiting to connect right
        // now. This is the common case, and it must NOT block the caller
        // (the watcher thread calls this while holding the workers lock).
        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
        Ok((stream, _)) => {
            // A dead worker's slot can take a new connection: close the stale
            // stream (drop closes the fd; shutdown first so the old child
            // sees EOF promptly and exits for the primer to re-fork).
            for w in workers.iter() {
                let mut w = w.lock().unwrap_or_else(|e| e.into_inner());
                if w.state == WorkerState::Dead {
                    if let Some(s) = w.stream.take() {
                        let _ = s.shutdown(std::net::Shutdown::Both);
                    }
                }
            }
            // Find a free slot
            let mut found = None;
            for (i, w) in workers.iter().enumerate() {
                let w = w.lock().unwrap_or_else(|e| e.into_inner());
                if w.stream.is_none() && w.state != WorkerState::Busy {
                    found = Some(i);
                    drop(w);
                    break;
                }
                drop(w);
            }
            if let Some(i) = found {
                let mut w = workers[i].lock().unwrap_or_else(|e| e.into_inner());
                stream.set_read_timeout(Some(read_timeout)).ok();
                stream.set_write_timeout(Some(write_timeout)).ok();
                w.stream = Some(stream);
                w.state = WorkerState::Idle;
                w.request_count = 0;
                drop(w);
                idle_mask.fetch_or(1u64 << i, Ordering::Relaxed);
                // A replacement child just became dispatchable: wake one
                // queued request waiting on a killed/recycled worker.
                wake.notify_one();
                Ok(true)
            } else {
                // Unexpected connection with no free slot: drop it (the child
                // sees EOF, exits, and the primer re-forks).
                drop(stream);
                Ok(false)
            }
        }
        Err(e) => Err(format!("accept worker connection: {}", e)),
    }
}

/// Exec-model reaper: periodically checks worker liveness on a slow interval
/// (100 ms) so silently-crashed workers are respawned without paying N
/// `try_wait` syscalls on every dispatch.
fn reaper_loop(
    workers: Arc<Vec<Mutex<Worker>>>,
    idle_mask: Arc<AtomicU64>,
    config: WorkerPoolConfig,
    run: Arc<AtomicBool>,
    wake: Arc<Wakeups>,
) {
    while run.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(100));
        if !run.load(Ordering::SeqCst) {
            break;
        }
        for (i, w) in workers.iter().enumerate() {
            let mut respawned = false;
            {
                let mut w = match w.try_lock() {
                    Ok(w) => w,
                    Err(_) => continue,
                };
                if w.state != WorkerState::Busy {
                    // Respawn idle-but-dead slots (I/O failures mark Dead and
                    // clear the idle bit; only the reaper brings them back).
                    if w.state == WorkerState::Dead || !w.is_alive() {
                        let id = w.id;
                        // Reap the old handle/stream before replacing so no
                        // zombie Child or fd leaks across the respawn.
                        w.kill();
                        match Worker::spawn(id, &config) {
                            Ok(new_w) => {
                                *w = new_w;
                                w.state = WorkerState::Idle;
                                idle_mask.fetch_or(1u64 << i, Ordering::Relaxed);
                                respawned = true;
                            }
                            Err(e) => eprintln!("worker-pool reaper: respawn {} failed: {}", id, e),
                        }
                    }
                }
            }
            // Wake one queued dispatch now that a replacement worker is idle.
            if respawned {
                wake.notify_one();
            }
        }
    }
}

/// Primer-model watcher: admit replacement children, restart a dead primer.
/// Exits when `run` flips false.
fn watcher_loop(
    workers: Arc<Vec<Mutex<Worker>>>,
    idle_mask: Arc<AtomicU64>,
    primer: Arc<Mutex<Option<PrimerState>>>,
    config: WorkerPoolConfig,
    run: Arc<AtomicBool>,
    wake: Arc<Wakeups>,
) {
    while run.load(Ordering::SeqCst) {
        // Restart a dead primer (children reconnect to the same listener).
        // Lock primer, check, release before locking workers.
        let needs_respawn = {
            if let Ok(mut p) = primer.try_lock() {
                if let Some(st) = p.as_mut() {
                    st.child.as_mut()
                        .map(|c| matches!(c.try_wait(), Ok(Some(_)) | Err(_)))
                        .unwrap_or(true)
                } else {
                    false
                }
            } else {
                false
            }
        };
        if needs_respawn {
            if let Ok(mut p) = primer.lock() {
                if let Some(st) = p.as_mut() {
                    eprintln!("worker-pool: primer exited; respawning");
                    match spawn_primer(&config, &st.socket_path) {
                        Ok(c) => st.child = Some(c),
                        Err(e) => eprintln!("worker-pool: primer respawn failed: {}", e),
                    }
                }
            }
        }
        // Admit any pending connection (lock workers, then primer inside assign_next_stream).
        // assign_next_stream needs &Vec<Mutex<Worker>>; pass the arc's deref
        let _ = assign_next_stream(
            &primer,
            &workers,
            &idle_mask,
            Duration::from_secs(config.request_timeout.max(1) as u64 + 5),
            &wake,
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(all(test, feature = "worker-pool"))]
mod tests {
    use super::*;

    /// Locate the built rphp-worker binary (same workspace target dir).
    ///
    /// The **debug** build is preferred — it is the profile the primer test
    /// was validated against — with the release build as a fallback.
    fn worker_bin() -> Option<PathBuf> {
        let mut candidates = Vec::new();
        if let Ok(dir) = std::env::var("CARGO_TARGET_DIR") {
            let dir = PathBuf::from(dir);
            candidates.push(dir.join("debug").join("rphp-worker"));
            candidates.push(dir.join("release").join("rphp-worker"));
        }
        // rphp-server/src -> workspace target dir is one level up from the
        // crate directory (the crate lives at <workspace>/rphp-server).
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        candidates.push(manifest.join("../target/debug/rphp-worker"));
        candidates.push(manifest.join("../target/release/rphp-worker"));
        candidates.into_iter().find(|p| p.is_file())
    }

    fn php_fixture(dir: &std::path::Path) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let script = dir.join("primer_e2e.php");
        std::fs::write(&script, b"<?php echo 'primer-ok-' . PHP_INT_SIZE;\n").unwrap();
        script
    }

    fn e2e_request(script: &std::path::Path, docroot: &std::path::Path) -> IpcRequest {
        IpcRequest {
            method: "GET".to_string(),
            uri: "/primer_e2e.php".to_string(),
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

    /// Primer/prefork model end-to-end through the pool: the primer process
    /// initializes PHP, forks `size` children (which inherit the initialized
    /// runtime and any OPcache SHM), each child connects to the pool's
    /// listener, and a dispatch round-trip executes real PHP in a forked
    /// child. Requires the built rphp-worker binary (skipped otherwise).
    #[test]
    fn primer_pool_e2e_dispatch() {
        let Some(bin) = worker_bin() else {
            eprintln!("skipping: rphp-worker binary not built");
            return;
        };
        let dir = std::env::temp_dir().join(format!("rphp-primer-e2e-{}", std::process::id()));
        let script = php_fixture(&dir);
        let cfg = WorkerPoolConfig {
            size: 2,
            worker_bin: bin.to_string_lossy().to_string(),
            docroot: dir.to_string_lossy().to_string(),
            max_requests: 0,
            request_timeout: 30,
            ini_overrides: String::new(),
            open_basedir: None,
            primer: true,
        };
        let pool = WorkerPool::new(cfg).expect("primer pool starts");
        assert_eq!(pool.total_count(), 2);
        assert_eq!(pool.idle_count(), 2);

        // Two sequential requests (round-robin across the forked children).
        for i in 0..2 {
            let resp = pool
                .dispatch(&e2e_request(&script, &dir))
                .unwrap_or_else(|e| panic!("dispatch {i} failed: {e}"));
            assert_eq!(resp.status, 200, "dispatch {i} status");
            assert_eq!(resp.body, b"primer-ok-8".to_vec(), "dispatch {i} body");
        }
        assert_eq!(pool.idle_count(), 2, "workers return to idle after dispatch");
        pool.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A burst larger than the pool must NOT fail.
    ///
    /// The pool used to answer "no idle worker available" as soon as every
    /// worker was busy, so a burst of concurrent requests turned into a wave
    /// of 502s. It must now WAIT for a worker to free up.
    #[test]
    fn pool_waits_for_a_worker_instead_of_failing() {
        let Some(bin) = worker_bin() else {
            eprintln!("skipping: rphp-worker binary not built");
            return;
        };
        let dir = std::env::temp_dir().join(format!("rphp-pool-burst-{}", std::process::id()));
        // A script that occupies the worker long enough for the burst to pile
        // up: without the wait, the extra requests would find no free worker.
        let script = dir.join("burst.php");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&script, b"<?php usleep(300000); echo 'burst-ok';\n").unwrap();

        let cfg = WorkerPoolConfig {
            size: 1, // ONE worker: every request after the first must queue
            worker_bin: bin.to_string_lossy().to_string(),
            docroot: dir.to_string_lossy().to_string(),
            max_requests: 0,
            request_timeout: 30,
            ini_overrides: String::new(),
            open_basedir: None,
            primer: false,
        };
        let pool = std::sync::Arc::new(WorkerPool::new(cfg).expect("pool starts"));

        // 4 concurrent requests through a 1-worker pool: they must all
        // succeed (serialized, ~1.2 s) rather than 3 of them failing.
        let mut handles = Vec::new();
        for _ in 0..4 {
            let pool = pool.clone();
            let script = script.clone();
            let dir = dir.clone();
            handles.push(std::thread::spawn(move || {
                let req = e2e_request(&script, &dir);
                pool.dispatch(&req).map(|r| r.status)
            }));
        }
        for (i, h) in handles.into_iter().enumerate() {
            let status = h.join().expect("thread joined");
            assert_eq!(
                status,
                Ok(200),
                "request {i} must queue for a worker, not fail"
            );
        }
        pool.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression test for the idle-wait notification itself (no PHP needed).
    ///
    /// The waiter's readiness check and its park are separated by a window: a
    /// release landing there must not be lost. The notification lock is held
    /// across the check, so the notifier cannot signal before the waiter is
    /// registered (or has already re-checked). A naive `if !ready { wait() }`
    /// sleeps the whole deadline here.
    #[test]
    fn wait_until_observes_a_release_that_races_the_park() {
        let wake = Arc::new(Wakeups::new());
        let ready = Arc::new(AtomicBool::new(false));
        let checked = Arc::new(AtomicBool::new(false));
        let deadline = Instant::now() + Duration::from_secs(30);

        let waiter = {
            let wake = Arc::clone(&wake);
            let ready = Arc::clone(&ready);
            let checked = Arc::clone(&checked);
            std::thread::spawn(move || {
                wake.wait_until(deadline, || {
                    // Runs under the notification lock: publication of this
                    // flag is the moment the park window opens.
                    checked.store(true, Ordering::Release);
                    ready.load(Ordering::Acquire)
                })
            })
        };

        // Wait for the first readiness check, then publish the release. Both
        // orders (before/after the actual park) must wake promptly.
        let spin_deadline = Instant::now() + Duration::from_secs(5);
        while !checked.load(Ordering::Acquire) {
            assert!(Instant::now() < spin_deadline, "waiter never checked readiness");
            std::thread::yield_now();
        }
        ready.store(true, Ordering::Release);
        let t0 = Instant::now();
        wake.notify_one();

        assert!(
            waiter.join().expect("waiter thread joined"),
            "wait_until returned false although the release landed"
        );
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "waiter took {:?} to observe the release",
            t0.elapsed()
        );
    }

    /// Wait (bounded) for an `AtomicUsize` counter to reach `target`.
    fn wait_for_count(counter: &AtomicUsize, target: usize, timeout: Duration) -> bool {
        let start = Instant::now();
        while counter.load(Ordering::Acquire) < target {
            if start.elapsed() > timeout {
                return false;
            }
            std::thread::yield_now();
        }
        true
    }

    /// One release frees one slot, so it must wake a waiter without waking the
    /// whole queue (`notify_all` thundering-herds a saturated pool), and each
    /// further release must wake the rest promptly.
    ///
    /// A single `notify_one` may release the futex target *plus* a waiter that
    /// had just evaluated its predicate but not yet parked (its wait observes
    /// the generation bump), so this asserts "at least one, not all" rather
    /// than exactly one. With `notify_all` the "not all" bound fails.
    #[test]
    fn one_release_wakes_one_waiter_without_a_herd() {
        const WAITERS: usize = 8;
        let wake = Arc::new(Wakeups::new());
        let checked = Arc::new(AtomicUsize::new(0));
        let woke = Arc::new(AtomicUsize::new(0));
        // Short enough that a stranded waiter fails the test quickly instead
        // of blocking it for the production-length timeout.
        let deadline = Instant::now() + Duration::from_secs(10);

        let waiters: Vec<_> = (0..WAITERS)
            .map(|_| {
                let wake = Arc::clone(&wake);
                let checked = Arc::clone(&checked);
                let woke = Arc::clone(&woke);
                std::thread::spawn(move || {
                    // Predicate stays false: only a notification can end the
                    // wait. `woke` counts released waiters.
                    let signalled = wake.wait_until(deadline, || {
                        checked.fetch_add(1, Ordering::AcqRel);
                        false
                    });
                    if signalled {
                        woke.fetch_add(1, Ordering::AcqRel);
                    }
                    signalled
                })
            })
            .collect();

        // Every waiter has evaluated the predicate at least once: from here a
        // release is either seen by the parked waiter or delivered to one
        // still finishing its check, because the notifier needs the same lock.
        assert!(
            wait_for_count(&checked, WAITERS, Duration::from_secs(5)),
            "waiters never reached the readiness check"
        );
        assert_eq!(woke.load(Ordering::Acquire), 0, "no release → no wake");

        // Let any waiter that is still between its readiness check and its
        // park settle, so the first release lands on a fully parked queue.
        std::thread::sleep(Duration::from_millis(50));

        let t0 = Instant::now();
        wake.notify_one();
        assert!(
            wait_for_count(&woke, 1, Duration::from_secs(2)),
            "one release did not wake a waiter promptly"
        );
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "waiter woke after {:?}",
            t0.elapsed()
        );

        // Settle: a herd (`notify_all`) would release every waiter at once.
        std::thread::sleep(Duration::from_millis(200));
        let woken_by_one = woke.load(Ordering::Acquire);
        assert!(
            woken_by_one < WAITERS,
            "one release woke all {WAITERS} waiters: notify_all/thundering herd"
        );

        // One notification per remaining waiter: each must release at least
        // one parked waiter, so all leave well before their deadline.
        for _ in 0..WAITERS {
            wake.notify_one();
        }
        for w in waiters {
            assert!(w.join().expect("waiter joined"), "waiter timed out");
        }
        assert_eq!(
            woke.load(Ordering::Acquire),
            WAITERS,
            "every release must eventually wake a waiter"
        );
    }

    /// A waiter that leaves at its deadline must not consume a wakeup meant
    /// for a still-parked waiter: the timeout path and the release path race
    /// on the same notification lock.
    #[test]
    fn timed_out_waiter_does_not_steal_a_later_release() {
        let wake = Arc::new(Wakeups::new());
        let ready = Arc::new(AtomicBool::new(false));
        let checked = Arc::new(AtomicUsize::new(0));
        let short_deadline = Instant::now() + Duration::from_millis(100);
        let long_deadline = Instant::now() + Duration::from_secs(30);

        let short = {
            let wake = Arc::clone(&wake);
            std::thread::spawn(move || wake.wait_until(short_deadline, || false))
        };
        let long = {
            let wake = Arc::clone(&wake);
            let ready = Arc::clone(&ready);
            let checked = Arc::clone(&checked);
            std::thread::spawn(move || {
                wake.wait_until(long_deadline, || {
                    checked.fetch_add(1, Ordering::AcqRel);
                    ready.load(Ordering::Acquire)
                })
            })
        };

        assert!(
            !short.join().expect("short waiter joined"),
            "the deadline must end the wait"
        );
        assert!(
            wait_for_count(&checked, 1, Duration::from_secs(5)),
            "long waiter never checked readiness"
        );

        // The timed-out waiter is gone; this release must reach the survivor
        // promptly instead of being swallowed by the expired waiter.
        ready.store(true, Ordering::Release);
        let t0 = Instant::now();
        wake.notify_one();
        assert!(
            long.join().expect("long waiter joined"),
            "release lost after a peer timed out"
        );
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "survivor woke after {:?}",
            t0.elapsed()
        );
    }

    /// The request deadline still bounds the wait: with no worker that can ever
    /// become idle, dispatch must fail at ~request_timeout instead of parking
    /// forever (no PHP binary needed). The pool is built directly with zero
    /// live workers: a zero *configured* size is now invalid and covered by
    /// `pool_size_zero_is_rejected_before_spawn`.
    #[test]
    fn dispatch_times_out_when_no_worker_is_ever_available() {
        let cfg = WorkerPoolConfig {
            size: 1,
            worker_bin: "unused".to_string(),
            docroot: "/tmp".to_string(),
            max_requests: 0,
            request_timeout: 1,
            ini_overrides: String::new(),
            open_basedir: None,
            primer: false,
        };
        let pool = WorkerPool {
            config: cfg,
            workers: Arc::new(Vec::new()),
            idle_mask: Arc::new(AtomicU64::new(0)),
            primer: Arc::new(Mutex::new(None)),
            watcher_run: None,
            reaper_run: None,
            dispatch_cursor: AtomicUsize::new(0),
            wake: Arc::new(Wakeups::new()),
        };
        let req = e2e_request(
            std::path::Path::new("/nonexistent.php"),
            std::path::Path::new("/tmp"),
        );

        let t0 = Instant::now();
        let err = match pool.dispatch(&req) {
            Ok(_) => panic!("dispatch must fail when no worker exists"),
            Err(e) => e,
        };
        let elapsed = t0.elapsed();
        assert_eq!(err, "no idle worker available");
        assert!(
            elapsed >= Duration::from_secs(1),
            "dispatch gave up before the deadline: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "dispatch did not honour the deadline: {elapsed:?}"
        );
        pool.shutdown();
    }

    /// A pool larger than the idle-mask width must be rejected loudly.
    ///
    /// The mask is one `u64`, so slot index 64 would shift-overflow (panic in
    /// debug builds) or alias slot 0 (release builds), silently dispatching
    /// requests to the wrong worker and clearing another slot's bit. `new`
    /// must fail before spawning anything or evaluating the shift, so the
    /// async PHP path turns it into a logged init error + 503 instead of
    /// accepting requests into a broken pool.
    #[test]
    fn pool_size_above_idle_mask_width_is_rejected_before_spawn() {
        assert_eq!(IDLE_MASK_BITS, 64);
        let err = validate_pool_size(0).expect_err("0 slots must be rejected");
        assert!(
            err.contains("at least 1"),
            "zero-size error should name the lower bound: {err}"
        );
        assert!(validate_pool_size(1).is_ok());
        assert!(validate_pool_size(IDLE_MASK_BITS).is_ok());
        let err = validate_pool_size(IDLE_MASK_BITS + 1).expect_err("65 slots must be rejected");
        assert!(err.contains("64"), "error should name the mask width: {err}");
        assert!(validate_pool_size(usize::MAX).is_err());

        for primer in [false, true] {
            let cfg = WorkerPoolConfig {
                size: IDLE_MASK_BITS + 1,
                // Deliberately not a real binary: the guard must fire before
                // spawn, otherwise this test would pass on a spawn error
                // instead of proving the size check.
                worker_bin: "definitely-not-a-worker-binary".to_string(),
                docroot: "/tmp".to_string(),
                max_requests: 0,
                request_timeout: 1,
                ini_overrides: String::new(),
                open_basedir: None,
                primer,
            };
            let err = match WorkerPool::new(cfg) {
                Ok(_) => panic!(
                    "a {}-worker pool must not be constructed",
                    IDLE_MASK_BITS + 1
                ),
                Err(e) => e,
            };
            assert!(
                err.contains("limit") && !err.contains("spawn"),
                "size guard must fire before spawn (primer={primer}): {err}"
            );
        }
    }

    /// Zero workers are not a valid pool either: sync programmatic configs
    /// must fail the same way async admission does, before spawning/blocking.
    #[test]
    fn pool_size_zero_is_rejected_before_spawn() {
        for primer in [false, true] {
            let cfg = WorkerPoolConfig {
                size: 0,
                worker_bin: "definitely-not-a-worker-binary".to_string(),
                docroot: "/tmp".to_string(),
                max_requests: 0,
                request_timeout: 1,
                ini_overrides: String::new(),
                open_basedir: None,
                primer,
            };
            let err = match WorkerPool::new(cfg) {
                Ok(_) => panic!("a zero-worker pool must not be constructed (primer={primer})"),
                Err(e) => e,
            };
            assert!(
                err.contains("at least 1") && !err.contains("spawn"),
                "zero-size guard must fire before spawn (primer={primer}): {err}"
            );
        }
    }

    /// A queued request must be served promptly after the worker it waits for
    /// is released — not after a poll interval and not after the request
    /// deadline. A lost wakeup shows up here as a ~request_timeout stall.
    #[test]
    fn queued_request_is_served_promptly_after_worker_release() {
        let Some(bin) = worker_bin() else {
            eprintln!("skipping: rphp-worker binary not built");
            return;
        };
        let dir = std::env::temp_dir().join(format!("rphp-pool-wake-{}", std::process::id()));
        let script = dir.join("slow.php");
        std::fs::create_dir_all(&dir).unwrap();
        let script_body = b"<?php usleep(400000); echo 'wake-ok';\n";
        std::fs::write(&script, script_body).unwrap();
        let script_time = Duration::from_millis(400);

        let cfg = WorkerPoolConfig {
            size: 1, // one worker: the second request can only queue
            worker_bin: bin.to_string_lossy().to_string(),
            docroot: dir.to_string_lossy().to_string(),
            max_requests: 0,
            request_timeout: 30,
            ini_overrides: String::new(),
            open_basedir: None,
            primer: false,
        };
        let pool = std::sync::Arc::new(WorkerPool::new(cfg).expect("pool starts"));

        // Occupy the only worker.
        let first = {
            let pool = pool.clone();
            let script = script.clone();
            let dir = dir.clone();
            std::thread::spawn(move || pool.dispatch(&e2e_request(&script, &dir)).map(|r| r.status))
        };
        let spin_deadline = Instant::now() + Duration::from_secs(10);
        while pool.idle_count() != 0 {
            assert!(Instant::now() < spin_deadline, "worker was never claimed");
            std::thread::yield_now();
        }

        // Queue the second request behind the busy worker.
        let queued_at = Instant::now();
        let second = {
            let pool = pool.clone();
            let script = script.clone();
            let dir = dir.clone();
            std::thread::spawn(move || pool.dispatch(&e2e_request(&script, &dir)).map(|r| r.status))
        };

        assert_eq!(first.join().expect("first joined"), Ok(200));
        // The worker is idle again from here on; the queued request should be
        // dispatched immediately.
        let released_at = Instant::now();
        assert_eq!(second.join().expect("second joined"), Ok(200));
        let after_release = released_at.elapsed();

        // One script run (+ PHP startup): if the wake were lost, the queued
        // request would only be retried at the 30 s deadline.
        assert!(
            after_release < script_time + Duration::from_secs(2),
            "queued request finished {after_release:?} after the release; expected ≈{script_time:?}"
        );
        assert!(
            queued_at.elapsed() < script_time * 2 + Duration::from_secs(2),
            "queued request took {:?} end to end",
            queued_at.elapsed()
        );
        pool.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The pool must dispatch CONCURRENTLY.
    ///
    /// The server held the pool lock across the whole dispatch, which
    /// serialized every PHP request in the process and defeated the point of
    /// a pool of N workers. With `size` workers, `size` slow requests must
    /// overlap in time.
    #[test]
    fn pool_dispatches_concurrently() {
        let Some(bin) = worker_bin() else {
            eprintln!("skipping: rphp-worker binary not built");
            return;
        };
        let dir = std::env::temp_dir().join(format!("rphp-pool-par-{}", std::process::id()));
        let script = dir.join("slow.php");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&script, b"<?php usleep(400000); echo 'slow-ok';\n").unwrap();

        let cfg = WorkerPoolConfig {
            size: 2,
            worker_bin: bin.to_string_lossy().to_string(),
            docroot: dir.to_string_lossy().to_string(),
            max_requests: 0,
            request_timeout: 30,
            ini_overrides: String::new(),
            open_basedir: None,
            primer: false,
        };
        let pool = std::sync::Arc::new(WorkerPool::new(cfg).expect("pool starts"));

        // Two 400 ms requests through a 2-worker pool: serialized would be
        // ~800 ms, concurrent ~400 ms.
        let mut handles = Vec::new();
        for _ in 0..2 {
            let pool = pool.clone();
            let script = script.clone();
            let dir = dir.clone();
            handles.push(std::thread::spawn(move || {
                let req = e2e_request(&script, &dir);
                pool.dispatch(&req).map(|r| r.status)
            }));
        }
        let t0 = std::time::Instant::now();
        for h in handles {
            assert_eq!(h.join().expect("thread joined"), Ok(200));
        }
        let elapsed = t0.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(700),
            "two 400 ms requests through a 2-worker pool took {elapsed:?}; they were serialized"
        );
        pool.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
