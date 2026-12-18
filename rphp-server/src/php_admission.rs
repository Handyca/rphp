//! Bounded async admission/backpressure for PHP dispatch.
//!
//! The async front buffers a request body and then runs a blocking PHP
//! backend. Both steps need a bound of their own:
//!
//! - Buffering a body without a bound lets any number of connections pin any
//!   number of bodies in memory, independent of how many PHP executors exist.
//! - Dispatching a blocking backend without a bound lets a flood of requests
//!   occupy an unbounded number of Tokio blocking threads, even though the
//!   embedded runtime is a singleton and a worker pool has a fixed size.
//!
//! [`PhpAdmission`] therefore owns two independent FIFO resources of the same
//! capacity N: **body slots** (one per body being buffered) and **execution
//! slots** (one per blocking PHP dispatch). A request with a body takes a body
//! slot *before* the first body byte is read, then takes an execution slot
//! once the body is complete. A request with no body skips the body resource,
//! so a slow upload cannot pin an execution slot. GET/zero-body requests still
//! wait for execution capacity (the actual PHP concurrency bound) — they just
//! never consume upload capacity.
//!
//! Both resources are Tokio [`Semaphore`]s (documented FIFO), so waiters are
//! served in arrival order. Waiting is bounded by the separate queue deadline
//! [`ServerConfig::php_admit_timeout`] (`RPHP_PHP_ADMIT_TIMEOUT_MS`, default
//! 5s); execution time is bounded elsewhere
//! (`php_embed_timeout` / `php_worker_pool_timeout`) and is never reused here.
//!
//! # Ticket lifetime
//!
//! Admission permits are owned ([`OwnedSemaphorePermit`]) so the returned
//! [`PhpTicket`] can be moved into the `spawn_blocking` closure. Dropping the
//! async future (client disconnect, task cancellation, a timeout on the
//! blocking join) does **not** release the execution permit early: the closure
//! owns the ticket and releases it only when the blocking PHP dispatch has
//! returned. That is the property that keeps the number of live blocking PHP
//! dispatches at or below the configured capacity.
//!
//! Capacity is derived from the selected backend: 1 for the singleton embedded
//! runtime, `php_worker_pool_size` for the worker pool. The worker-pool cap is
//! validated with the pool's own authoritative limit/validator
//! ([`crate::worker_pool::validate_pool_size`]); no second `64` literal exists
//! here. Startup (`async_http::serve_async` / `serve_listener`) turns a
//! validation failure into `InvalidInput` before accepting any request;
//! `WorkerPool::new` stays independently guarded.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::ServerConfig;

/// Why a slot could not be reserved within the queue deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdmitError {
    /// Every slot of the requested resource stayed busy for the whole
    /// queue deadline. The front maps this to 503 + `Retry-After: 1`.
    Timeout,
    /// The semaphore was closed. `PhpAdmission` never closes its semaphores,
    /// so this is not reachable in practice; it exists instead of unwrapping
    /// so a future close cannot panic a request.
    Closed,
}

/// The two bounded resources shared by every async connection on a `Server`.
#[derive(Clone)]
pub(crate) struct PhpAdmission {
    /// Queue deadline for one acquisition.
    queue_timeout: Duration,
    /// One permit per request body currently being buffered.
    body_slots: Arc<Semaphore>,
    /// One permit per blocking PHP dispatch currently running.
    execution_slots: Arc<Semaphore>,
}

impl PhpAdmission {
    /// Build admission for the configured PHP backend.
    ///
    /// Embedded PHP is a singleton (capacity 1); the worker pool uses its
    /// configured size and the pool's own validator (including the max-64
    /// idle-mask limit). With no PHP backend configured the capacity is 1:
    /// admission is inert but still well-defined, and PHP requests fail closed
    /// on their own.
    pub(crate) fn for_config(config: &ServerConfig) -> Result<Self, String> {
        if config.php_embed {
            return Self::new(1, config.php_admit_timeout);
        }
        #[cfg(feature = "worker-pool")]
        if config.php_worker_pool {
            return Self::new(config.php_worker_pool_size, config.php_admit_timeout);
        }
        Self::new(1, config.php_admit_timeout)
    }

    /// Build admission with explicit capacity and queue deadline.
    ///
    /// `0` is rejected: a zero-capacity admission would deadlock every PHP
    /// request instead of rejecting it. Under `worker-pool` the size is also
    /// passed through the pool's authoritative validator, so a >64 pool fails
    /// here exactly as `WorkerPool::new` would fail.
    pub(crate) fn new(capacity: usize, queue_timeout: Duration) -> Result<Self, String> {
        if capacity == 0 {
            return Err("php admission capacity must be at least 1".to_string());
        }
        #[cfg(feature = "worker-pool")]
        crate::worker_pool::validate_pool_size(capacity)?;
        Ok(Self::with_capacity(capacity, queue_timeout))
    }

    /// Infallible single-slot admission.
    ///
    /// Used by constructors that cannot return an error (e.g. `Server::new`
    /// for the sync front, where admission is never used). Request-serving
    /// entry points validate the configured capacity first.
    pub(crate) fn single(queue_timeout: Duration) -> Self {
        Self::with_capacity(1, queue_timeout)
    }

    fn with_capacity(capacity: usize, queue_timeout: Duration) -> Self {
        Self {
            queue_timeout,
            body_slots: Arc::new(Semaphore::new(capacity)),
            execution_slots: Arc::new(Semaphore::new(capacity)),
        }
    }

    #[cfg(test)]
    pub(crate) fn queue_timeout(&self) -> Duration {
        self.queue_timeout
    }

    /// Reserve a body slot before reading the first body byte.
    ///
    /// The slot is held while buffering and, through
    /// [`BodyTicket::into_execution`], while waiting for an execution slot, so
    /// at most N request bodies are buffered at once.
    pub(crate) async fn acquire_body(&self) -> Result<BodyTicket, AdmitError> {
        // One absolute deadline for this body request: time spent waiting for
        // the body slot counts against the execution-slot wait too. Otherwise
        // a POST could queue for 2x php_admit_timeout before it is rejected.
        let deadline = tokio::time::Instant::now() + self.queue_timeout;
        let body = acquire_until(&self.body_slots, deadline).await?;
        Ok(BodyTicket {
            _body: body,
            execution_slots: Arc::clone(&self.execution_slots),
            deadline,
        })
    }

    /// Reserve an execution slot for a request with no body (GET/HEAD, or a
    /// zero-length Content-Length). The body resource is left untouched.
    pub(crate) async fn acquire_execution(&self) -> Result<PhpTicket, AdmitError> {
        let execution = acquire(&self.execution_slots, self.queue_timeout).await?;
        Ok(PhpTicket {
            _body: None,
            _execution: execution,
        })
    }

    /// Remaining body slots. Test/diagnostic only.
    #[cfg(test)]
    pub(crate) fn idle_body_slots(&self) -> usize {
        self.body_slots.available_permits()
    }

    /// Remaining execution slots. Test/diagnostic only.
    #[cfg(test)]
    pub(crate) fn idle_execution_slots(&self) -> usize {
        self.execution_slots.available_permits()
    }
}

/// A reserved body slot. Must stay alive until the body is fully buffered, then
/// be upgraded to a [`PhpTicket`] with [`BodyTicket::into_execution`].
#[derive(Debug)]
pub(crate) struct BodyTicket {
    _body: OwnedSemaphorePermit,
    execution_slots: Arc<Semaphore>,
    /// Absolute admission deadline shared with the execution-slot acquisition.
    deadline: tokio::time::Instant,
}

impl BodyTicket {
    /// Acquire an execution slot while still holding the body slot. Keeping
    /// both until the dispatch finishes is what bounds the number of buffered
    /// bodies and blocking PHP dispatches to N each.
    ///
    /// The wait uses the remaining time of the deadline taken in
    /// [`PhpAdmission::acquire_body`], not a fresh full timeout.
    ///
    /// On timeout the body slot is released as this ticket is dropped, so the
    /// next upload can proceed even though the caller will answer 503.
    pub(crate) async fn into_execution(self) -> Result<PhpTicket, AdmitError> {
        let execution_slots = Arc::clone(&self.execution_slots);
        let execution = acquire_until(&execution_slots, self.deadline).await?;
        Ok(PhpTicket {
            _body: Some(self._body),
            _execution: execution,
        })
    }
}

/// Both permits for one request. Move this into the `spawn_blocking` closure:
/// dropping the async dispatch future then cannot release the slots before the
/// blocking PHP work has actually ended.
#[derive(Debug)]
pub(crate) struct PhpTicket {
    _body: Option<OwnedSemaphorePermit>,
    _execution: OwnedSemaphorePermit,
}

/// Acquire one owned permit, bounded by `timeout`.
async fn acquire(
    semaphore: &Arc<Semaphore>,
    timeout: Duration,
) -> Result<OwnedSemaphorePermit, AdmitError> {
    acquire_until(semaphore, tokio::time::Instant::now() + timeout).await
}

/// Acquire one owned permit, bounded by an absolute deadline.
async fn acquire_until(
    semaphore: &Arc<Semaphore>,
    deadline: tokio::time::Instant,
) -> Result<OwnedSemaphorePermit, AdmitError> {
    match tokio::time::timeout_at(deadline, Arc::clone(semaphore).acquire_owned()).await {
        Ok(Ok(permit)) => Ok(permit),
        Ok(Err(_)) => Err(AdmitError::Closed),
        Err(_) => Err(AdmitError::Timeout),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn capacity_follows_active_backend_and_rejects_oversized_pool() {
        let cfg = ServerConfig {
            php_embed: true,
            php_admit_timeout: Duration::from_millis(123),
            ..ServerConfig::default()
        };
        let admission = PhpAdmission::for_config(&cfg).expect("embed capacity is valid");
        assert_eq!(
            admission.idle_body_slots(),
            1,
            "embedded PHP is a singleton"
        );
        assert_eq!(admission.idle_execution_slots(), 1);
        assert_eq!(admission.queue_timeout(), Duration::from_millis(123));

        #[cfg(feature = "worker-pool")]
        {
            let cfg = ServerConfig {
                php_worker_pool: true,
                php_worker_pool_size: 3,
                ..ServerConfig::default()
            };
            let admission = PhpAdmission::for_config(&cfg).expect("3 workers is valid");
            assert_eq!(admission.idle_body_slots(), 3);
            assert_eq!(admission.idle_execution_slots(), 3);

            // The pool's exact max is accepted (not treated as off-by-one).
            let cfg = ServerConfig {
                php_worker_pool: true,
                php_worker_pool_size: crate::worker_pool::IDLE_MASK_BITS,
                ..ServerConfig::default()
            };
            let admission = PhpAdmission::for_config(&cfg).expect("64 workers is valid");
            assert_eq!(admission.idle_body_slots(), crate::worker_pool::IDLE_MASK_BITS);
            assert_eq!(
                admission.idle_execution_slots(),
                crate::worker_pool::IDLE_MASK_BITS
            );

            let cfg = ServerConfig {
                php_worker_pool: true,
                php_worker_pool_size: crate::worker_pool::IDLE_MASK_BITS + 1,
                ..ServerConfig::default()
            };
            let err = match PhpAdmission::for_config(&cfg) {
                Ok(_) => panic!("65 workers must be rejected"),
                Err(e) => e,
            };
            assert!(err.contains("64"), "validator must name its limit: {err}");
        }
    }

    #[test]
    fn embedded_backend_wins_when_both_are_configured() {
        let cfg = ServerConfig {
            php_embed: true,
            php_worker_pool: true,
            php_worker_pool_size: 3,
            ..ServerConfig::default()
        };
        let admission = PhpAdmission::for_config(&cfg).expect("embed capacity is valid");
        assert_eq!(admission.idle_body_slots(), 1);
        assert_eq!(admission.idle_execution_slots(), 1);
    }

    /// Without the worker-pool feature there is no pool backend to size;
    /// admission stays at the singleton capacity even if the config flag and a
    /// larger (irrelevant) size are set.
    #[test]
    #[cfg(not(feature = "worker-pool"))]
    fn worker_pool_flag_without_feature_uses_capacity_one() {
        let cfg = ServerConfig {
            php_embed: false,
            php_worker_pool: true,
            php_worker_pool_size: 8,
            ..ServerConfig::default()
        };
        let admission = PhpAdmission::for_config(&cfg).expect("singleton capacity");
        assert_eq!(admission.idle_body_slots(), 1);
        assert_eq!(admission.idle_execution_slots(), 1);
    }

    #[test]
    fn zero_capacity_is_rejected_not_deadlocked() {
        let err = match PhpAdmission::new(0, Duration::from_millis(1)) {
            Ok(_) => panic!("zero slots must be invalid"),
            Err(e) => e,
        };
        assert!(err.contains("at least 1"), "{err}");
    }

    #[test]
    fn body_and_execution_slots_are_independent() {
        block_on(async {
            let admission = PhpAdmission::new(2, Duration::from_secs(1)).unwrap();

            // Zero-body path: an execution slot is taken without touching the
            // body resource (a GET must never wait for upload capacity).
            let execution = admission.acquire_execution().await.unwrap();
            assert_eq!(admission.idle_body_slots(), 2);
            assert_eq!(admission.idle_execution_slots(), 1);
            drop(execution);
            assert_eq!(admission.idle_execution_slots(), 2);

            // Bodies can be buffered without pinning execution slots: two body
            // slots are held while all execution slots stay available.
            let body1 = admission.acquire_body().await.unwrap();
            let body2 = admission.acquire_body().await.unwrap();
            assert_eq!(admission.idle_body_slots(), 0);
            assert_eq!(admission.idle_execution_slots(), 2);
            let execution = admission.acquire_execution().await.unwrap();
            assert_eq!(admission.idle_execution_slots(), 1);
            drop(execution);
            drop(body2);
            drop(body1);
            assert_eq!(admission.idle_body_slots(), 2);
        });
    }

    #[test]
    fn dropping_a_ticket_returns_both_permits() {
        block_on(async {
            let admission = PhpAdmission::new(2, Duration::from_secs(1)).unwrap();
            let ticket = admission
                .acquire_body()
                .await
                .unwrap()
                .into_execution()
                .await
                .unwrap();
            assert_eq!(admission.idle_body_slots(), 1);
            assert_eq!(admission.idle_execution_slots(), 1);
            drop(ticket);
            assert_eq!(admission.idle_body_slots(), 2);
            assert_eq!(admission.idle_execution_slots(), 2);
        });
    }

    #[test]
    fn queue_deadline_bounds_waits_and_releases_body_permit() {
        block_on(async {
            let admission = PhpAdmission::new(1, Duration::from_millis(40)).unwrap();

            // Body-slot deadline.
            let held_body = admission.acquire_body().await.unwrap();
            let start = std::time::Instant::now();
            assert_eq!(
                admission.acquire_body().await.unwrap_err(),
                AdmitError::Timeout
            );
            let waited = start.elapsed();
            assert!(
                waited >= Duration::from_millis(30),
                "timeout fired too early: {waited:?}"
            );
            assert!(
                waited < Duration::from_secs(2),
                "timeout was not bounded: {waited:?}"
            );
            drop(held_body);

            // Execution-slot deadline after a body is buffered. The body slot
            // must be released on timeout (the caller answers 503 and drops the
            // buffer), otherwise one failed request would leak upload capacity.
            let held_execution = admission.acquire_execution().await.unwrap();
            let body_ticket = admission.acquire_body().await.unwrap();
            let start = std::time::Instant::now();
            assert_eq!(
                body_ticket.into_execution().await.unwrap_err(),
                AdmitError::Timeout
            );
            assert!(start.elapsed() >= Duration::from_millis(30));
            assert_eq!(
                admission.idle_body_slots(),
                1,
                "timed-out upgrade must release its body slot"
            );
            assert_eq!(
                admission.idle_execution_slots(),
                0,
                "the running execution slot must stay held"
            );
            drop(held_execution);
            let execution = admission.acquire_execution().await.unwrap();
            drop(execution);
        });
    }

    /// Body-slot and execution-slot waits share one absolute deadline: a POST
    /// that waited for upload capacity cannot then wait a second full timeout
    /// for execution capacity.
    #[test]
    fn body_request_uses_one_absolute_admission_deadline() {
        block_on(async {
            let admission = PhpAdmission::new(1, Duration::from_millis(200)).unwrap();

            // Execution is busy, so the upgrade below must actually wait.
            let held_execution = admission.acquire_execution().await.unwrap();
            let start = std::time::Instant::now();
            let body_ticket = admission.acquire_body().await.unwrap();
            // Spend part of the budget before asking for execution.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let err = body_ticket.into_execution().await.unwrap_err();
            let total = start.elapsed();
            assert_eq!(err, AdmitError::Timeout);
            assert!(
                total >= Duration::from_millis(180),
                "shared deadline fired too early: {total:?}"
            );
            assert!(
                total < Duration::from_millis(280),
                "upgrade used a fresh full timeout instead of the remaining time: {total:?}"
            );
            drop(held_execution);

            // An already-expired deadline must not start a new full timeout.
            let held_execution = admission.acquire_execution().await.unwrap();
            let body_ticket = admission.acquire_body().await.unwrap();
            tokio::time::sleep(Duration::from_millis(250)).await;
            let started_upgrade = std::time::Instant::now();
            assert_eq!(
                body_ticket.into_execution().await.unwrap_err(),
                AdmitError::Timeout
            );
            assert!(
                started_upgrade.elapsed() < Duration::from_millis(100),
                "expired shared deadline should reject immediately"
            );
            drop(held_execution);
        });
    }

    /// The shared deadline also covers a wait for the body slot itself: time
    /// spent queued for upload capacity is not refunded to the execution wait.
    #[test]
    fn body_slot_then_execution_wait_share_one_deadline() {
        block_on(async {
            let admission = Arc::new(PhpAdmission::new(1, Duration::from_millis(200)).unwrap());
            let held_body = admission.acquire_body().await.unwrap();
            let held_execution = admission.acquire_execution().await.unwrap();

            let waiter = {
                let admission = Arc::clone(&admission);
                tokio::spawn(async move {
                    let start = std::time::Instant::now();
                    let body = admission.acquire_body().await.unwrap();
                    let err = body.into_execution().await.unwrap_err();
                    (start.elapsed(), err)
                })
            };
            // Let the waiter block on the body slot, then release it with half
            // the admission budget already spent.
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(held_body);

            let (total, err) = waiter.await.unwrap();
            assert_eq!(err, AdmitError::Timeout);
            assert!(
                total >= Duration::from_millis(180),
                "shared deadline fired too early: {total:?}"
            );
            assert!(
                total < Duration::from_millis(280),
                "execution wait was given a fresh timeout after the body-slot wait: {total:?}"
            );
            drop(held_execution);
        });
    }

    #[test]
    fn waiters_wake_fifoish_and_promptly() {
        block_on(async {
            let admission = Arc::new(PhpAdmission::new(1, Duration::from_secs(2)).unwrap());
            let held = admission.acquire_execution().await.unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

            let first = {
                let admission = Arc::clone(&admission);
                let tx = tx.clone();
                tokio::spawn(async move {
                    let ticket = admission.acquire_execution().await.unwrap();
                    tx.send("first").unwrap();
                    drop(ticket);
                })
            };
            // Let the first waiter enqueue before spawning the second: Tokio's
            // semaphore is FIFO, so this also fixes the expected wake order.
            tokio::time::sleep(Duration::from_millis(20)).await;
            let second = {
                let admission = Arc::clone(&admission);
                let tx = tx.clone();
                tokio::spawn(async move {
                    let ticket = admission.acquire_execution().await.unwrap();
                    tx.send("second").unwrap();
                    drop(ticket);
                })
            };
            tokio::time::sleep(Duration::from_millis(20)).await;
            drop(held);

            let woke = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("release must wake a waiter promptly");
            assert_eq!(woke, Some("first"));
            let woke = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("second waiter must follow");
            assert_eq!(woke, Some("second"));
            first.await.unwrap();
            second.await.unwrap();
        });
    }

    /// The ticket is moved into the blocking closure, exactly as the async
    /// front does. Aborting the async task (disconnect/cancellation) must not
    /// release the execution slot while the closure is still running.
    #[test]
    fn cancellation_keeps_slot_until_blocking_closure_returns() {
        block_on(async {
            let admission = Arc::new(PhpAdmission::new(1, Duration::from_millis(100)).unwrap());
            let ticket = admission.acquire_execution().await.unwrap();

            let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
            let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel();
            let task = tokio::spawn(async move {
                let _ = tokio::task::spawn_blocking(move || {
                    started_tx.send(()).unwrap();
                    std::thread::sleep(Duration::from_millis(400));
                    // Release only after the "backend work" ends.
                    drop(ticket);
                    done_tx.send(()).unwrap();
                })
                .await;
            });

            tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
                .await
                .expect("blocking closure must start")
                .expect("started channel");
            task.abort();

            // The async task is gone, but the closure still owns the permit:
            // an acquisition attempt must hit the queue deadline.
            let start = std::time::Instant::now();
            assert_eq!(
                admission.acquire_execution().await.unwrap_err(),
                AdmitError::Timeout
            );
            assert!(start.elapsed() >= Duration::from_millis(80));

            tokio::time::timeout(Duration::from_secs(2), done_rx.recv())
                .await
                .expect("blocking closure must finish")
                .expect("done channel");
            // Only now is the slot available again.
            let after = tokio::time::timeout(
                Duration::from_millis(500),
                admission.acquire_execution(),
            )
            .await
            .expect("slot must be released once the blocking closure ends")
            .unwrap();
            drop(after);
        });
    }
}
