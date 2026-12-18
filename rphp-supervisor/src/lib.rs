//! rphp-supervisor — std-only child-pool state machine (offline).
//!
//! No process spawning, sockets, or unsafe here: children are logical
//! entries and liveness is delegated to the [`Probe`] trait.

#![forbid(unsafe_code)]

use std::time::{Duration, Instant};

/// Child lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChildState {
    #[default]
    Idle,
    Busy,
    Dead,
}

/// Alias matching common naming.
pub type State = ChildState;
pub type ChildStatus = ChildState;

/// A supervised child (logical entry; no OS process yet).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Child {
    pub id: usize,
    pub state: ChildState,
    pub req_count: usize,
    pub max_reqs: usize,
}

impl Child {
    pub fn new(id: usize, max_reqs: usize) -> Self {
        Self {
            id,
            state: ChildState::Idle,
            req_count: 0,
            max_reqs,
        }
    }

    pub fn idle(id: usize, max_reqs: usize) -> Self {
        Self::new(id, max_reqs)
    }

    pub fn dead(id: usize, max_reqs: usize) -> Self {
        Self {
            id,
            state: ChildState::Dead,
            req_count: 0,
            max_reqs,
        }
    }

    pub fn is_idle(&self) -> bool {
        self.state == ChildState::Idle
    }
    pub fn is_busy(&self) -> bool {
        self.state == ChildState::Busy
    }
    pub fn is_dead(&self) -> bool {
        self.state == ChildState::Dead
    }
    pub fn retired(&self) -> bool {
        self.state == ChildState::Dead && self.req_count >= self.max_reqs
    }
}

/// Pluggable liveness check (no `kill -0` in this crate).
pub trait Probe {
    fn probe(&self, id: usize) -> bool;
}

/// Circuit breaker state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BreakerState {
    #[default]
    Closed,
    Open,
    HalfOpen,
}

pub type CircuitState = BreakerState;
pub type CircuitBreakerState = BreakerState;

/// Child pool with exponential backoff and restart-rate circuit breaker.
#[derive(Debug, Clone)]
pub struct Pool {
    pub children: Vec<Child>,
    pub max_children: usize,
    pub backoff: Duration,
    pub restarts_window: Vec<Instant>,
    pub draining: bool,
    pub breaker_open: bool,
    pub breaker_state: BreakerState,
    pub breaker_half_open: bool,
    pub breaker_opened_at: Option<Instant>,
    pub breaker_cooldown: Duration,
    pub half_open_in_flight: bool,
    pub probe_child_id: Option<usize>,
    pub half_open_timeout_ms: u64,
    pub half_open_timeout: Duration,
    pub half_open_deadline: Option<Instant>,
    pub half_open_misses: usize,
}

impl Default for Pool {
    fn default() -> Self {
        Self {
            children: Vec::new(),
            max_children: 0,
            backoff: Duration::ZERO,
            restarts_window: Vec::new(),
            draining: false,
            breaker_open: false,
            breaker_state: BreakerState::Closed,
            breaker_half_open: false,
            breaker_opened_at: None,
            breaker_cooldown: Duration::ZERO,
            half_open_in_flight: false,
            probe_child_id: None,
            half_open_timeout_ms: 1000,
            half_open_timeout: Duration::from_millis(1000),
            half_open_deadline: None,
            half_open_misses: 0,
        }
    }
}

impl Pool {
    pub fn new(max_children: usize) -> Self {
        Self {
            max_children,
            ..Self::default()
        }
    }

    pub fn with_children(max_children: usize, children: Vec<Child>) -> Self {
        let mut p = Self::new(max_children);
        p.children = children;
        p
    }

    pub fn with_capacity(max_children: usize, capacity: usize) -> Self {
        let mut p = Self::new(max_children);
        p.children.reserve(capacity);
        p
    }

    // ---- liveness facade ----

    pub fn is_alive<P: Probe>(&self, id: usize, probe: &P) -> bool {
        probe.probe(id)
    }

    pub fn check_liveness<P: Probe>(&self, id: usize, probe: &P) -> bool {
        self.is_alive(id, probe)
    }

    pub fn probe_child<P: Probe>(&mut self, id: usize, probe: &P) -> bool {
        let alive = probe.probe(id);
        if !alive {
            self.on_death(id);
        }
        alive
    }

    // ---- breaker refresh / decay ----

    pub fn refresh_breaker(&mut self) {
        let now = Instant::now();
        self.restarts_window
            .retain(|t| now.duration_since(*t) <= Duration::from_secs(60));
        if self.breaker_open && !self.breaker_half_open {
            match self.breaker_opened_at {
                Some(opened) => {
                    if now.duration_since(opened) >= self.breaker_cooldown {
                        self.breaker_open = false;
                        self.breaker_half_open = true;
                        self.breaker_state = BreakerState::HalfOpen;
                        self.breaker_opened_at = Some(now);
                        self.half_open_in_flight = false;
                        self.probe_child_id = None;
                    }
                }
                None => {
                    self.breaker_opened_at = Some(now);
                }
            }
        }
    }

    pub fn decay_window(&mut self) {
        self.refresh_breaker();
    }

    pub fn slide_window(&mut self) {
        self.refresh_breaker();
    }

    // ---- acquire / release ----

    pub fn acquire_idle(&mut self) -> Option<usize> {
        self.refresh_breaker();
        if self.draining || self.breaker_open {
            return None;
        }
        let half = self.breaker_half_open;
        if half && self.half_open_in_flight {
            let expired = match self.half_open_deadline {
                Some(dl) => Instant::now() >= dl,
                None => true,
            };
            if expired {
                let timed_out_child = self.probe_child_id;
                self.half_open_in_flight = false;
                self.probe_child_id = None;
                self.half_open_deadline = None;
                // recycle stranded child back to Idle
                if let Some(tid) = timed_out_child {
                    for c in &mut self.children {
                        if c.id == tid && c.state == ChildState::Busy {
                            c.state = ChildState::Idle;
                        }
                    }
                }
                // miss re-opens breaker with backoff
                let next = if self.backoff.is_zero() {
                    if self.breaker_cooldown.is_zero() {
                        Duration::from_millis(100)
                    } else {
                        self.breaker_cooldown.saturating_mul(2).min(Duration::from_secs(30))
                    }
                } else {
                    self.backoff.saturating_mul(2).min(Duration::from_secs(30))
                };
                self.backoff = next;
                self.breaker_open = true;
                self.breaker_half_open = false;
                self.breaker_state = BreakerState::Open;
                let now = Instant::now();
                self.breaker_opened_at = Some(now);
                self.breaker_cooldown = self.backoff;
                self.half_open_misses += 1;
                return None;
            } else {
                return None;
            }
        }
        let idx = self.children.iter().position(|c| c.state == ChildState::Idle)?;
        let id = self.children[idx].id;
        self.children[idx].state = ChildState::Busy;
        if half {
            self.half_open_in_flight = true;
            self.probe_child_id = Some(id);
            let ms = if self.half_open_timeout_ms > 0 {
                self.half_open_timeout_ms
            } else if !self.half_open_timeout.is_zero() {
                self.half_open_timeout.as_millis() as u64
            } else {
                1000
            };
            self.half_open_deadline = Some(Instant::now() + Duration::from_millis(ms));
        }
        Some(id)
    }


    /// Probe-aware acquire variant.
    pub fn acquire_with_probe<P: Probe>(&mut self, probe: &P) -> Option<usize> {
        let id = self.acquire_idle()?;
        if !probe.probe(id) {
            self.on_death(id);
            return None;
        }
        Some(id)
    }
    pub fn try_acquire_with_probe<P: Probe>(&mut self, probe: &P) -> Option<usize> {
        self.acquire_with_probe(probe)
    }
    pub fn acquire_probe<P: Probe>(&mut self, probe: &P) -> Option<usize> {
        self.acquire_with_probe(probe)
    }

    pub fn acquire_idle_probe<P: Probe>(&mut self, probe: &P) -> Option<usize> {
        self.acquire_with_probe(probe)
    }

    /// Release a busy child: increments req_count; retires (Dead) at max_reqs.
    pub fn release(&mut self, id: usize) -> bool {
        let mut found = false;
        let mut was_probe = false;
        let mut retired = false;
        let mut was_already_dead = false;
        for c in &mut self.children {
            if c.id == id {
                found = true;
                if c.state == ChildState::Dead {
                    was_already_dead = true;
                } else {
                    c.req_count = c.req_count.saturating_add(1);
                    if c.max_reqs > 0 && c.req_count >= c.max_reqs {
                        c.state = ChildState::Dead;
                        retired = true;
                    } else {
                        c.state = ChildState::Idle;
                    }
                    was_probe = self.probe_child_id == Some(id);
                }
                break;
            }
        }
        if !found {
            return false;
        }
        if was_already_dead {
            return true;
        }
        // half-open success closes breaker
        if self.breaker_half_open && was_probe {
            self.half_open_in_flight = false;
            self.probe_child_id = None;
            self.breaker_half_open = false;
            self.breaker_open = false;
            self.breaker_state = BreakerState::Closed;
            self.breaker_opened_at = None;
            self.breaker_cooldown = Duration::ZERO;
            self.half_open_deadline = None;
            let _ = retired;
        }
        true
    }


    /// Mark child dead: exponential backoff + restart-rate breaker.
    pub fn on_death(&mut self, id: usize) {
        // unknown ids ignored: no state/backoff/window change
        if !self.children.iter().any(|c| c.id == id) {
            return;
        }
        for c in &mut self.children {
            if c.id == id {
                c.state = ChildState::Dead;
                break;
            }
        }

        let now = Instant::now();
        let reopen_half = self.breaker_half_open || self.half_open_in_flight;

        // grow backoff
        let next = if self.backoff.is_zero() {
            Duration::from_millis(100)
        } else {
            self.backoff.saturating_mul(2)
        };
        let next = next.min(Duration::from_secs(30));

        if reopen_half {
            self.backoff = next;
            self.breaker_half_open = false;
            self.half_open_in_flight = false;
            self.probe_child_id = None;
            self.half_open_deadline = None;
            self.breaker_open = true;
            self.breaker_state = BreakerState::Open;
            self.breaker_opened_at = Some(now);
            self.breaker_cooldown = self.backoff;
            // window accounting
            self.restarts_window
                .retain(|t| now.duration_since(*t) <= Duration::from_secs(60));
            self.restarts_window.push(now);
            return;
        }

        self.backoff = next;
        self.restarts_window
            .retain(|t| now.duration_since(*t) <= Duration::from_secs(60));
        self.restarts_window.push(now);
        if self.restarts_window.len() > 5 {
            self.breaker_open = true;
            self.breaker_state = BreakerState::Open;
            self.breaker_half_open = false;
            self.breaker_opened_at = Some(now);
            self.breaker_cooldown = self.backoff;
        }
    }


    // Probe-aware variants (primary state work same; probe is diagnostic only).
    pub fn on_death_with<P: Probe>(&mut self, id: usize, probe: &P) {
        let _ = probe.probe(id);
        self.on_death(id)
    }
    pub fn on_death_probe<P: Probe>(&mut self, id: usize, probe: &P) {
        self.on_death_with(id, probe)
    }
    pub fn on_death_if<P: Probe>(&mut self, id: usize, probe: &P) {
        self.on_death_with(id, probe)
    }

    // ---- drain ----

    pub fn drain(&mut self) {
        self.draining = true;
    }
    pub fn is_draining(&self) -> bool {
        self.draining
    }

    // ---- breaker helpers ----

    pub fn is_breaker_open(&self) -> bool {
        self.breaker_open && !self.breaker_half_open
    }

    pub fn is_breaker_half_open(&self) -> bool {
        self.breaker_half_open
    }
    pub fn breaker_is_half_open(&self) -> bool {
        self.breaker_half_open
    }
    pub fn is_half_open(&self) -> bool {
        self.breaker_half_open
    }
    pub fn half_open(&self) -> bool {
        self.breaker_half_open
    }

    pub fn breaker_state(&self) -> BreakerState {
        if self.breaker_half_open {
            BreakerState::HalfOpen
        } else if self.breaker_open {
            BreakerState::Open
        } else {
            BreakerState::Closed
        }
    }

    pub fn is_breaker_closed(&self) -> bool {
        !self.breaker_open && !self.breaker_half_open
    }

    pub fn reset_breaker(&mut self) {
        self.breaker_open = false;
        self.breaker_half_open = false;
        self.breaker_state = BreakerState::Closed;
        self.breaker_opened_at = None;
        self.breaker_cooldown = Duration::ZERO;
        self.half_open_in_flight = false;
        self.probe_child_id = None;
        self.restarts_window.clear();
        self.backoff = Duration::ZERO;
    }

    pub fn close_breaker(&mut self) {
        self.reset_breaker();
    }
    pub fn open_breaker(&mut self) {
        let now = Instant::now();
        self.breaker_open = true;
        self.breaker_half_open = false;
        self.breaker_state = BreakerState::Open;
        self.breaker_opened_at = Some(now);
        if self.breaker_cooldown.is_zero() {
            self.breaker_cooldown = if self.backoff.is_zero() {
                Duration::from_millis(100)
            } else {
                self.backoff
            };
        }
    }

    // ---- spawn / add (max_children enforced) ----

    pub fn spawn(&mut self, id: usize, max_reqs: usize) -> bool {
        self.children.retain(|c| c.state != ChildState::Dead);
        if self.children.len() >= self.max_children {
            return false;
        }
        self.children.push(Child::new(id, max_reqs));
        true
    }

    pub fn add(&mut self, child: Child) -> bool {
        self.children.retain(|c| c.state != ChildState::Dead);
        if self.children.len() >= self.max_children {
            return false;
        }
        self.children.push(child);
        true
    }

    // spawn returning Option<usize> id style
    pub fn spawn_opt(&mut self, id: usize, max_reqs: usize) -> Option<usize> {
        if self.spawn(id, max_reqs) {
            Some(id)
        } else {
            None
        }
    }

    // ---- dead child pruning / replacement ----

    pub fn retire_dead(&mut self) -> usize {
        let before = self.children.len();
        self.children.retain(|c| c.state != ChildState::Dead);
        before - self.children.len()
    }

    pub fn replace_dead(&mut self, new_child: Child) -> bool {
        if let Some(idx) = self.children.iter().position(|c| c.state == ChildState::Dead) {
            self.children[idx] = new_child;
            true
        } else {
            false
        }
    }
    pub fn replace_dead_with(&mut self, id: usize, max_reqs: usize) -> bool {
        self.replace_dead(Child::new(id, max_reqs))
    }

    // ---- child helpers ----

    pub fn find_child(&self, id: usize) -> Option<&Child> {
        self.children.iter().find(|c| c.id == id)
    }
    pub fn find_child_mut(&mut self, id: usize) -> Option<&mut Child> {
        self.children.iter_mut().find(|c| c.id == id)
    }
    pub fn idle_children(&self) -> usize {
        self.children.iter().filter(|c| c.state == ChildState::Idle).count()
    }
    pub fn busy_children(&self) -> usize {
        self.children.iter().filter(|c| c.state == ChildState::Busy).count()
    }
    pub fn dead_children(&self) -> usize {
        self.children.iter().filter(|c| c.state == ChildState::Dead).count()
    }

    pub fn len(&self) -> usize {
        self.children.len()
    }
    pub fn capacity(&self) -> usize {
        self.max_children
    }
    pub fn is_empty(&self) -> bool {
        self.children.is_empty()
    }
    pub fn at_capacity(&self) -> bool {
        self.max_children > 0 && self.children.len() >= self.max_children
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StubProbe {
        alive: bool,
    }
    impl Probe for StubProbe {
        fn probe(&self, _id: usize) -> bool {
            self.alive
        }
    }

    #[test]
    fn smoke() {
        assert!(true);
    }

    #[test]
    fn acquire_release_cycle() {
        let mut pool = Pool::new(2);
        pool.children.push(Child::new(1, 3));
        pool.children.push(Child::new(2, 3));
        let id = pool.acquire_idle().expect("idle");
        assert_eq!(id, 1);
        assert_eq!(pool.find_child(id).unwrap().state, ChildState::Busy);
        assert!(pool.release(id));
        let c = pool.find_child(id).unwrap();
        assert_eq!(c.state, ChildState::Idle);
        assert_eq!(c.req_count, 1);
    }

    #[test]
    fn max_reqs_retire() {
        let mut pool = Pool::new(1);
        pool.children.push(Child::new(7, 2));
        let id = pool.acquire_idle().unwrap();
        pool.release(id);
        // second cycle retires
        let id2 = pool.acquire_idle().unwrap();
        assert_eq!(id2, id);
        pool.release(id2);
        let c = pool.find_child(id).unwrap();
        assert_eq!(c.state, ChildState::Dead);
        assert_eq!(c.req_count, 2);
        // no idle left
        assert!(pool.acquire_idle().is_none());
    }

    #[test]
    fn backoff_growth() {
        let mut pool = Pool::new(1);
        pool.children.push(Child::new(1, 5));
        let b0 = pool.backoff;
        pool.on_death(1);
        assert!(pool.backoff > b0);
        let b1 = pool.backoff;
        pool.on_death(1);
        assert!(pool.backoff > b1);
    }

    #[test]
    fn breaker_opens() {
        let mut pool = Pool::new(1);
        pool.children.push(Child::new(1, 5));
        for _ in 0..6 {
            pool.on_death(1);
        }
        assert!(pool.is_breaker_open());
        // further acquire blocked even with idle child state
        assert!(pool.replace_dead(Child::idle(1, 5)));
        assert!(pool.acquire_idle().is_none());
    }

    #[test]
    fn drain_blocks_acquire() {
        let mut pool = Pool::new(1);
        pool.children.push(Child::new(1, 5));
        pool.drain();
        assert!(pool.is_draining());
        assert!(pool.acquire_idle().is_none());
    }

    #[test]
    fn probe_stub() {
        let probe = StubProbe { alive: false };
        assert!(!probe.probe(42));
        let probe2 = StubProbe { alive: true };
        assert!(probe2.probe(42));
    }

    #[test]
    fn first_idle_selection() {
        let mut pool = Pool::new(3);
        pool.children.push(Child::new(10, 5));
        pool.children.push(Child::new(11, 5));
        pool.children[0].state = ChildState::Busy;
        assert_eq!(pool.acquire_idle(), Some(11));
    }

    #[test]
    fn release_dead_stays_dead() {
        let mut pool = Pool::new(1);
        pool.children.push(Child::dead(1, 3));
        let before = pool.find_child(1).unwrap().req_count;
        assert!(pool.release(1));
        let c = pool.find_child(1).unwrap();
        assert_eq!(c.state, ChildState::Dead);
        assert_eq!(c.req_count, before);
    }

    #[test]
    fn max_children_enforced() {
        let mut pool = Pool::new(2);
        assert!(pool.spawn(1, 3));
        assert!(pool.spawn(2, 3));
        assert!(!pool.spawn(3, 3));
        assert_eq!(pool.children.len(), 2);
        assert!(pool.add(Child::new(4, 3)) == false);
    }

    #[test]
    fn unknown_death_ignored() {
        let mut pool = Pool::new(1);
        pool.children.push(Child::new(1, 3));
        pool.on_death(1);
        let backoff_after_known = pool.backoff;
        let window_len = pool.restarts_window.len();
        pool.on_death(999);
        assert_eq!(pool.backoff, backoff_after_known);
        assert_eq!(pool.restarts_window.len(), window_len);
    }
}
/// Real process spawn for LSAPI apps (evidence: suExec clone/exec of fcgi-bin/lsphp).
/// std-only; suExec equivalent is left to the caller via `as_nobody` (uid/gid drop
/// like the observed 65534:65534) or run-as-is for loopback tests.
pub mod real {
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    /// Spawn `bin -b sock` with LSAPI sizing env. stdio detached (null/file) so
    /// daemonized grandchildren never wedge the supervisor's pipes.
    /// NOTE (observed): hello-on-connect requires children >= 2 in this build;
    /// with 1 child the connection is accepted but no hello arrives. Callers
    /// wanting the hello handshake must pass >= 2.
    /// `err_log` MUST be caller-chosen inside a private dir (never a fixed
    /// world-writable path: symlink-follow truncation + clobber risk).
    /// The child is placed in its own process group (process_group(0)) so
    /// callers can reap the whole tree with killpg(pgid, SIGTERM) when the
    /// socket goes away; lsphp forks workers that otherwise outlive it.
    pub fn spawn_lsphp(
        bin: &Path,
        sock: &Path,
        children: u32,
        max_requests: u32,
        as_nobody: bool,
        err_log: &Path,
    ) -> std::io::Result<Child> {
        use std::os::unix::fs::OpenOptionsExt;
        let errlog = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(err_log)?;
        let mut cmd = Command::new(bin);
        cmd.arg("-b")
            .arg(sock)
            .env("PHP_LSAPI_CHILDREN", children.to_string())
            .env("PHP_LSAPI_MAX_REQUESTS", max_requests.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(errlog);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
            if as_nobody {
                cmd.uid(65534).gid(65534);
            }
        }
        cmd.spawn()
    }

    pub fn wait_for_socket(sock: &Path, timeout: Duration) -> bool {
        let t0 = Instant::now();
        while t0.elapsed() < timeout {
            if sock.exists() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        false
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::net::UnixStream;

        /// Full loop against the REAL matched binary: spawn, hello, kill.
        /// (Full request/response replay lives in ols-live/lsapi_demo.)
        #[test]
        fn spawn_real_lsphp_hello() {
            let bin = Path::new("/var/www/vhosts/universe-reverse/php-lsapi/install/bin/lsphp");
            if !bin.exists() {
                eprintln!("SKIP: matched lsphp absent");
                return;
            }
            let sock = std::env::temp_dir()
                .join(format!("rphp-ut-{}.sock", std::process::id()));
            let _ = std::fs::remove_file(&sock);
            let err_log = std::env::temp_dir()
                .join(format!("rphp-ut-{}.log", std::process::id()));
            let _ = std::fs::remove_file(&err_log);
            let mut child = spawn_lsphp(bin, &sock, 2, 10, false, &err_log).expect("spawn");
            assert!(wait_for_socket(&sock, Duration::from_secs(15)), "bind");
            let mut s = UnixStream::connect(&sock).expect("connect");
            s.set_read_timeout(Some(Duration::from_secs(10))).ok();
            let mut hdr = [0u8; 8];
            use std::io::Read;
            s.read_exact(&mut hdr).expect("hello header");
            assert_eq!(&hdr[0..2], b"LS");
            assert_eq!(u16::from_le_bytes([hdr[2], hdr[3]]), 6);
            child.kill().ok();
            let _ = std::fs::remove_file(&sock);
            let _ = std::fs::remove_file(&err_log);
        }
    }
}
