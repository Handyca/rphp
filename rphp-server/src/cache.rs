//! Simple in-memory response cache for anonymous GET requests.
//!
//! Cache key: (method, host, path+query). Only GET requests without
//! Authorization/Cookie headers are cached. Responses with Set-Cookie or
//! Cache-Control: private/no-store are not cached.
//!
//! Variants: a response carrying a `Vary` header is stored per variant; the
//! variant key is derived from the request headers named in `Vary`
//! (`variant_key`). Lookup recomputes the variant key from the incoming
//! request headers and only serves the stored variant that matches.
//!
//! Revalidation: `ETag` and `Last-Modified` validators are stored with the
//! cached response and honored on the next request via `If-None-Match` /
//! `If-Modified-Since` (`revalidate`), producing a 304 with no body when the
//! client's copy is still current.
//!
//! Stale serving: an expired response stays servable for `stale_window`
//! (default 60s beyond the TTL). `get()` returns the response together with a
//! staleness flag so the caller can attach `Warning: 110`. A stored
//! `Cache-Control: stale-while-revalidate[=N]` directive overrides the
//! default window per response (`must-revalidate` forbids stale serving).
//!
//! Fill coalescing: on a miss, `begin_fill` elects one caller as the leader
//! (the only one that fetches from the backend); concurrent callers for the
//! same key wait on the leader's shared slot for a bounded time and receive
//! the published response.
//!
//! Variant introspection: `get_with_meta` reports which variant was served
//! (`CacheHit::variant`), `variant_header_value` formats it for an
//! `X-Cache-Variant` response header, and `CachedResponse::vary` records the
//! normalized set of request headers the response varies on.
//!
//! Background revalidation: stale-while-revalidate callers take a per-key
//! ticket from `try_begin_revalidate` before re-fetching off-thread, so at
//! most one background refresh per key runs at a time (dropping the
//! [`RevalidateGuard`] releases the key).
//!
//! Tags: responses may carry cache tags (`put_with_tags`); `purge_by_tag`
//! invalidates every entry stored with a given tag.
//!
//! Generations: each key has a generation counter — a `put()` that publishes
//! content stamps it with the key's current generation, and a `put()` that
//! stores nothing advances it so older copies can never reappear. `purge()`
//! advances the global generation, which invalidates everything recorded
//! under an older generation.
//!
//! Private caching (per-user partitioning): with `private_mode` enabled
//! (`ServerConfig::cache_private`, `RPHP_CACHE_PRIVATE`), GET requests that
//! carry a `Cookie` header are cached too — but partitioned per user. Every
//! `get`/`put`/`begin_fill` computes an effective key of
//! `base_key + separator + cookie hash` (`cookie_partition`), so one user's
//! cached response is never served to another (or to anonymous) requests.
//! Anonymous requests stay under the plain base key. Requests carrying an
//! `Authorization` header are never cached, with or without private mode.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A cached HTTP response plus the validators used for conditional
/// revalidation.
#[derive(Clone)]
pub struct CachedResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub expires: Instant,
    /// `ETag` from the origin response (if any); matched by `If-None-Match`.
    pub etag: Option<String>,
    /// `Last-Modified` from the origin response (if any); matched by
    /// `If-Modified-Since`.
    pub last_modified: Option<String>,
    /// Normalized `Vary` field list from the origin response: the request
    /// headers this response varies on (`None` when it varies on nothing).
    /// Informational — variant partitioning itself is enforced by the
    /// per-entry variant keys (`variant_key`).
    pub vary: Option<String>,
    /// Cache tags for group invalidation via [`ResponseCache::purge_by_tag`].
    pub tags: Vec<String>,
    /// True when the response was stored under a per-user cookie partition
    /// (private caching): it must only ever be served to requests carrying
    /// the same cookie value. Informational: the partitioning itself is
    /// enforced by the effective key (`partitioned_key`).
    #[allow(dead_code)] // marker read by tests / future policy checks
    pub private: bool,
}

/// A successful cache lookup plus serving metadata: the staleness flag and
/// the variant that was served (see [`ResponseCache::get_with_meta`]).
///
/// The response is shared, not copied: a hit clones an `Arc` pointer instead
/// of the stored body and headers, so serving a cached response allocates
/// nothing for the payload itself.
pub struct CacheHit {
    pub response: Arc<CachedResponse>,
    /// `true` when the response is past its TTL but within the
    /// stale-while-revalidate window (caller adds `Warning: 110`).
    pub stale: bool,
    /// Variant key of the served variant when the entry carries a `Vary`
    /// header; `None` for entries stored without `Vary` (no variants).
    pub variant: Option<String>,
}

/// Outcome of [`ResponseCache::revalidate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Revalidation {
    /// Validators matched: send 304 Not Modified with no body.
    NotModified,
    /// Conditional headers absent or not matched: send the full response.
    Full,
}

/// Outcome of [`ResponseCache::begin_fill`] (in-flight fill coalescing).
pub enum Fill<'a> {
    /// A concurrent leader already filled this key: serve this response.
    Filled(CachedResponse),
    /// Caller is the designated filler: fetch from the backend, then either
    /// publish with [`FillGuard::complete`] or drop the guard to let waiters
    /// proceed on their own.
    Leader(FillGuard<'a>),
    /// Waiter timed out (or the leader vanished without publishing): fetch
    /// independently.
    Timeout,
}

/// Guard for the request elected to fill a cache miss. Registers the
/// in-flight slot; dropping it (with or without [`FillGuard::complete`])
/// releases the slot so subsequent callers can lead again.
pub struct FillGuard<'a> {
    cache: &'a ResponseCache,
    key: String,
    slot: Arc<Mutex<Option<CachedResponse>>>,
}

impl FillGuard<'_> {
    /// Publish the filled response to coalesced waiters and release the
    /// in-flight slot.
    pub fn complete(self, response: CachedResponse) {
        if let Ok(mut done) = self.slot.lock() {
            *done = Some(response);
        }
        // Dropping deregisters the slot (see Drop below).
    }
}

impl Drop for FillGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut map) = self.cache.inflight.lock() {
            if map.get(&self.key).map_or(false, |s| Arc::ptr_eq(s, &self.slot)) {
                map.remove(&self.key);
            }
        }
    }
}

/// RAII ticket for one in-flight background revalidation of a cache key.
/// Returned by [`ResponseCache::try_begin_revalidate`]; dropping it (on any
/// thread) releases the key for the next stale-while-revalidate cycle. Owns
/// its state, so it can be moved into a background thread.
pub struct RevalidateGuard {
    cache: Arc<ResponseCache>,
    key: String,
}

impl Drop for RevalidateGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.cache.revalidating.lock() {
            set.remove(&self.key);
        }
    }
}

/// One stored variant: the derived variant key plus the stored response.
#[derive(Clone)]
struct Variant {
    variant_key: String,
    /// The stored response, shared: a cache hit clones this `Arc` rather
    /// than copying the body and headers.
    response: Arc<CachedResponse>,
    /// Per-key generation this variant was published under. A variant whose
    /// generation no longer matches the entry's current generation is never
    /// served (a later `put()` stored nothing for the key — e.g. a
    /// non-cacheable reply — so the older copy must not reappear).
    generation: u64,
}

/// All variants cached under one base key (method:host:path).
#[derive(Default)]
struct CacheEntry {
    /// Raw `Vary` value of the stored response(s); `None` = no Vary.
    vary: Option<String>,
    variants: Vec<Variant>,
    /// Current generation of this key: advanced by every `put()` that does
    /// not publish a variant, invalidating previously stored copies.
    generation: u64,
    /// Global generation in force when this entry was last written. Entries
    /// stamped with an older global generation (published across a concurrent
    /// `purge()`) are never served.
    global_generation: u64,
}

/// Case-insensitive lookup of the first header `name`; trimmed value.
fn header_value(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim().to_string())
}

/// FNV-1a 64-bit hash. Dependency-free partitioning hash: two different
/// cookie values almost never collide, and the hash is stable across runs.
/// Not used for authentication — only to shard cache entries per user.
fn fnv1a64(data: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = OFFSET;
    for &b in data {
        h ^= u64::from(b);
        h = h.wrapping_mul(PRIME);
    }
    h
}

/// Per-user partition suffix derived from the request's `Cookie` header:
/// a hash of the raw cookie value (first `Cookie` header, trimmed).
/// `None` when the request carries no (non-empty) Cookie header.
pub fn cookie_partition(headers: &[(String, String)]) -> Option<String> {
    let cookie = header_value(headers, "cookie")?;
    if cookie.is_empty() {
        return None;
    }
    Some(format!("cp={:016x}", fnv1a64(cookie.as_bytes())))
}

/// Approximate memory footprint of a cached response (body + header bytes +
/// validator + tag bytes).
fn response_size(r: &CachedResponse) -> usize {
    r.body.len()
        + r.headers.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>()
        + r.etag.as_deref().map_or(0, str::len)
        + r.last_modified.as_deref().map_or(0, str::len)
        + r.vary.as_deref().map_or(0, str::len)
        + r.tags.iter().map(|t| t.len() + 1).sum::<usize>()
}

/// Record `key` in the tag index for each of `tags`.
fn index_key_tags(idx: &mut HashMap<String, HashSet<String>>, key: &str, tags: &[String]) {
    for t in tags {
        idx.entry(t.clone()).or_default().insert(key.to_string());
    }
}

/// Remove `key` from the tag index sets of `tags` (dropping emptied sets).
fn unindex_key_tags(idx: &mut HashMap<String, HashSet<String>>, key: &str, tags: &[String]) {
    for t in tags {
        if let Some(set) = idx.get_mut(t) {
            set.remove(key);
            if set.is_empty() {
                idx.remove(t);
            }
        }
    }
}

const DAY_NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTH_NAMES: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Days since 1970-01-01 for a civil date (Hinnant's `days_from_civil`).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64; // [0, 399]
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64; // [0, 11]
    let doy = (153 * mp + 2) / 5 + d as u64 - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146097 + doe as i64 - 719468
}

/// Civil date for days since 1970-01-01 (Hinnant's `civil_from_days`).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Format unix seconds as an IMF-fixdate HTTP-date, e.g.
/// `Sun, 06 Nov 1994 08:49:37 GMT`.
pub fn http_date(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = (secs % 86_400) as u32;
    let (y, m, d) = civil_from_days(days);
    // 1970-01-01 was a Thursday; Sunday = index 0.
    let weekday = ((days.rem_euclid(7) + 4) % 7) as usize;
    let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        DAY_NAMES[weekday],
        d,
        MONTH_NAMES[(m as usize) - 1],
        y,
        hh,
        mm,
        ss
    )
}

/// Parse an HTTP-date into unix seconds. Supports the IMF-fixdate form
/// (`Sun, 06 Nov 1994 08:49:37 GMT`) and the obsolete RFC 850 form
/// (`Sunday, 06-Nov-94 08:49:37 GMT`). Returns `None` for anything else.
pub fn parse_http_date(s: &str) -> Option<u64> {
    let s = s.trim();
    let rest = match s.split_once(',') {
        Some((_, r)) => r.trim(),
        None => s,
    };
    let toks: Vec<&str> = rest.split_whitespace().collect();
    if toks.is_empty() {
        return None;
    }

    let (day, month, year, time_idx) = if toks[0].contains('-') {
        // Obsolete RFC 850: "06-Nov-94 08:49:37 GMT".
        let parts: Vec<&str> = toks[0].split('-').collect();
        if parts.len() != 3 || toks.len() < 2 {
            return None;
        }
        let day: u32 = parts[0].parse().ok()?;
        let month = MONTH_NAMES.iter().position(|m| m.eq_ignore_ascii_case(parts[1]))? as u32 + 1;
        let y2: i64 = parts[2].parse().ok()?;
        let year = if y2 < 100 {
            if y2 < 70 { 2000 + y2 } else { 1900 + y2 }
        } else {
            y2
        };
        (day, month, year, 1usize)
    } else {
        // IMF-fixdate: "06 Nov 1994 08:49:37 GMT".
        if toks.len() < 4 {
            return None;
        }
        let day: u32 = toks[0].parse().ok()?;
        let month = MONTH_NAMES.iter().position(|m| m.eq_ignore_ascii_case(toks[1]))? as u32 + 1;
        let year: i64 = toks[2].parse().ok()?;
        (day, month, year, 3usize)
    };

    let mut t = toks.get(time_idx)?.split(':');
    let h: u64 = t.next()?.parse().ok()?;
    let mi: u64 = t.next()?.parse().ok()?;
    let sec: u64 = t.next()?.parse().ok()?;
    if h > 23 || mi > 59 || sec > 60 || !(1..=31).contains(&day) || month > 12 {
        return None;
    }
    let total = days_from_civil(year, month, day) * 86_400 + (h * 3600 + mi * 60 + sec) as i64;
    if total < 0 {
        return None;
    }
    Some(total as u64)
}

/// How long a waiter for an in-flight fill polls the leader's slot between
/// checks.
const WAITER_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Default waiter timeout for in-flight fills.
const WAITER_TIMEOUT_DEFAULT: Duration = Duration::from_secs(5);

/// Default stale-while-revalidate window beyond the TTL.
const STALE_WINDOW_DEFAULT: Duration = Duration::from_secs(60);

pub struct ResponseCache {
    entries: Mutex<HashMap<String, CacheEntry>>,
    max_bytes: usize,
    current_bytes: Mutex<usize>,
    ttl: Duration,
    /// Extra time beyond the TTL an expired response stays servable (with a
    /// staleness flag). Overridden per response by a
    /// `Cache-Control: stale-while-revalidate[=N]` directive.
    stale_window: Duration,
    /// Global generation counter; advanced by `purge()`. Entries recorded
    /// under an older generation are never served.
    generation: AtomicU64,
    /// In-flight fill slots: one shared `Option<CachedResponse>` per key
    /// currently being fetched by a leader. Waiters poll the slot.
    inflight: Mutex<HashMap<String, Arc<Mutex<Option<CachedResponse>>>>>,
    /// Cache tags mapped to the base keys carrying them (`purge_by_tag`).
    tag_index: Mutex<HashMap<String, HashSet<String>>>,
    /// How long a waiter waits for the leader before fetching independently.
    waiter_timeout: Duration,
    /// Private caching: when enabled, requests carrying a `Cookie` header are
    /// cached under a per-user partition (hash of the cookie value) instead of
    /// being excluded from the cache entirely.
    private_mode: bool,
    /// Keys with a background revalidation currently in flight (per-key
    /// dedup of stale-while-revalidate refreshes; see
    /// `try_begin_revalidate`).
    revalidating: Mutex<HashSet<String>>,
}

impl ResponseCache {
    pub fn new(max_bytes: usize, ttl: Duration) -> Self {
        ResponseCache {
            entries: Mutex::new(HashMap::new()),
            max_bytes,
            current_bytes: Mutex::new(0),
            ttl,
            stale_window: STALE_WINDOW_DEFAULT,
            generation: AtomicU64::new(0),
            inflight: Mutex::new(HashMap::new()),
            tag_index: Mutex::new(HashMap::new()),
            waiter_timeout: WAITER_TIMEOUT_DEFAULT,
            private_mode: false,
            revalidating: Mutex::new(HashSet::new()),
        }
    }

    /// Override the stale-while-revalidate window (time beyond the TTL an
    /// expired response remains servable).
    pub fn with_stale_window(mut self, window: Duration) -> Self {
        self.stale_window = window;
        self
    }

    /// Enable private (per-user cookie-partitioned) caching. With this on,
    /// GET requests carrying a `Cookie` header are cacheable; their entries
    /// are partitioned by a hash of the cookie value.
    pub fn with_private_mode(mut self, enabled: bool) -> Self {
        self.private_mode = enabled;
        self
    }

    /// Request-level cacheability: `None` when the request must never be
    /// cached (an `Authorization` header, or a `Cookie` header while private
    /// mode is off). `Some(suffix)` when cacheable, where `suffix` is the
    /// per-user partition to append to the base key: empty for anonymous
    /// requests, the cookie-hash partition for private mode.
    pub fn is_request_cacheable(&self, request_headers: &[(String, String)]) -> Option<String> {
        if header_value(request_headers, "authorization").is_some() {
            return None;
        }
        match cookie_partition(request_headers) {
            Some(part) if self.private_mode => Some(part),
            Some(_) => None,
            None => Some(String::new()),
        }
    }

    /// Effective storage/lookup key: the base key plus, in private mode, the
    /// request's cookie partition (never served across users).
    fn partitioned_key(&self, key: &str, request_headers: &[(String, String)]) -> String {
        if self.private_mode {
            if let Some(part) = cookie_partition(request_headers) {
                return format!("{}\u{1f}{}", key, part);
            }
        }
        key.to_string()
    }

    /// Cache key for a request target that may carry a query string.
    ///
    /// `target` is the raw request target (`/path?query`). The query is
    /// included verbatim, so different query strings are different cache
    /// entries.
    pub fn cache_key_for_target(method: &str, host: &str, target: &str) -> Option<String> {
        if method != "GET" {
            return None;
        }
        Some(format!("{}:{}:{}", method, host, target))
    }

    /// Check if response is cacheable.
    pub fn is_response_cacheable(status: u16, headers: &[(String, String)]) -> bool {
        if status != 200 {
            return false;
        }
        for (name, value) in headers {
            let lower = name.to_lowercase();
            if lower == "set-cookie" {
                return false;
            }
            if lower == "cache-control" {
                let v = value.to_lowercase();
                if v.contains("private") || v.contains("no-store") || v.contains("no-cache") {
                    return false;
                }
            }
        }
        true
    }

    /// Parse a `Vary` header value into lowercase field names. `*` is kept as
    /// `*`. Empty result for absent/blank values.
    pub(crate) fn parse_vary(vary: &str) -> Vec<String> {
        vary.split(',')
            .map(|f| f.trim().to_ascii_lowercase())
            .filter(|f| !f.is_empty())
            .collect()
    }

    /// Normalized, comparable form of a `Vary` header value: lowercase,
    /// deduplicated, sorted field names joined with commas. `None` when the
    /// value names no fields (no variants).
    fn normalize_vary(vary: &str) -> Option<String> {
        let mut fields = Self::parse_vary(vary);
        if fields.is_empty() {
            return None;
        }
        fields.sort();
        fields.dedup();
        Some(fields.join(","))
    }

    /// Normalized `Vary` field list carried by a response with these headers
    /// (which request headers the response varies on). `None` when the
    /// response varies on nothing.
    pub fn vary_of(headers: &[(String, String)]) -> Option<String> {
        Self::normalize_vary(&header_value(headers, "vary").unwrap_or_default())
    }

    /// Derive the variant key for a request from the response's `Vary` header.
    ///
    /// The key is built from the lowercase, deduplicated, sorted field names in
    /// `vary_header` paired with the values those fields carry in
    /// `request_headers` (empty when a field is absent). `Vary: *` yields the
    /// reserved key `*`, which is never served from cache. An empty/absent
    /// `Vary` yields the empty key shared by all non-variant responses.
    pub fn variant_key(request_headers: &[(String, String)], vary_header: &str) -> String {
        let mut fields = Self::parse_vary(vary_header);
        if fields.is_empty() {
            return String::new();
        }
        if fields.iter().any(|f| f == "*") {
            return "*".to_string();
        }
        fields.sort();
        fields.dedup();
        let mut key = String::new();
        for field in fields {
            key.push_str(&field);
            key.push('=');
            key.push_str(&header_value(request_headers, &field).unwrap_or_default());
            key.push('\u{1f}');
        }
        key
    }

    /// Readable value for an `X-Cache-Variant` response header: the
    /// `field=value` pairs of a variant key joined with `", "`. `None` when
    /// the key names no variant (no `Vary`) or is the reserved `*` key (never
    /// served, so never reported).
    pub fn variant_header_value(variant_key: &str) -> Option<String> {
        if variant_key.is_empty() || variant_key == "*" {
            return None;
        }
        Some(variant_key.trim_end_matches('\u{1f}').replace('\u{1f}', ", "))
    }

    /// Look up a cached response, honoring `Vary` variants. Returns `None`
    /// when not found, past the stale window, generation-checked out, or no
    /// stored variant matches the request headers. Variants stored under
    /// `Vary: *` are never served.
    ///
    /// On a hit, the bool reports whether the response is stale: fresh when
    /// `now <= expires`; stale (but servable, caller adds `Warning: 110`)
    /// while `now <= expires + stale window`.
    pub fn get(
        &self,
        key: &str,
        request_headers: &[(String, String)],
    ) -> Option<(Arc<CachedResponse>, bool)> {
        self.get_with_meta(key, request_headers).map(|hit| (hit.response, hit.stale))
    }

    /// Like [`ResponseCache::get`], additionally reporting which variant was
    /// served: `CacheHit::variant` is the variant key of the stored variant
    /// when the entry carries a `Vary` header, and `None` for entries stored
    /// without `Vary`. Format it for an `X-Cache-Variant` header with
    /// [`ResponseCache::variant_header_value`].
    pub fn get_with_meta(
        &self,
        key: &str,
        request_headers: &[(String, String)],
    ) -> Option<CacheHit> {
        // Private mode: look up under the request's own cookie partition so a
        // user never sees another user's (or the shared anonymous) copy.
        let key_owned = self.partitioned_key(key, request_headers);
        let key: &str = &key_owned;
        let entries = self.entries.lock().ok()?;
        let entry = entries.get(key)?;
        let vk = Self::variant_key(request_headers, entry.vary.as_deref().unwrap_or(""));
        let has_vary = entry.vary.is_some();
        let now = Instant::now();
        // Entries published under an older global generation (e.g. an in-flight
        // fill racing a purge) must not reappear.
        if entry.global_generation != self.generation.load(Ordering::SeqCst) {
            return None;
        }
        for v in &entry.variants {
            if v.variant_key == "*" {
                continue;
            }
            if v.variant_key != vk {
                continue;
            }
            // A later put() for this key stored nothing: the key's generation
            // advanced and this older copy is invalidated.
            if v.generation != entry.generation {
                continue;
            }
            if now <= v.response.expires {
                return Some(CacheHit {
                    response: v.response.clone(),
                    stale: false,
                    variant: has_vary.then(|| v.variant_key.clone()),
                });
            }
            let stale_until = v.response.expires + self.stale_window_for(&v.response);
            if now <= stale_until {
                return Some(CacheHit {
                    response: v.response.clone(),
                    stale: true,
                    variant: has_vary.then(|| v.variant_key.clone()),
                });
            }
        }
        None
    }

    /// Effective stale window for a stored response: an explicit
    /// `stale-while-revalidate=N` directive from the origin wins, a bare
    /// `stale-while-revalidate` falls back to the cache default,
    /// `must-revalidate` forbids stale serving entirely.
    fn stale_window_for(&self, r: &CachedResponse) -> Duration {
        let Some(cc) = header_value(&r.headers, "cache-control") else {
            return self.stale_window;
        };
        let lc = cc.to_ascii_lowercase();
        for part in lc.split(',') {
            let p = part.trim();
            if p == "must-revalidate" {
                return Duration::ZERO;
            }
            if let Some(rest) = p.strip_prefix("stale-while-revalidate") {
                let rest = rest.trim_start();
                if rest.is_empty() {
                    return self.stale_window;
                }
                if let Some(delta) = rest.strip_prefix('=') {
                    if let Ok(secs) = delta.trim().parse::<u64>() {
                        return Duration::from_secs(secs);
                    }
                }
            }
        }
        self.stale_window
    }

    /// Store a response in the cache. `request_headers` selects the `Vary`
    /// variant; `ETag`/`Last-Modified` validators are extracted from the
    /// response headers for later conditional revalidation.
    pub fn put(
        &self,
        key: String,
        request_headers: &[(String, String)],
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    ) {
        self.put_with_tags(key, request_headers, status, headers, body, &[]);
    }

    /// Like [`ResponseCache::put`], additionally tagging the stored response
    /// for group invalidation via [`ResponseCache::purge_by_tag`].
    ///
    /// Every `put()` affects the key's generation: a put that publishes a
    /// variant stamps it with the key's current generation, while a put that
    /// stores nothing (non-cacheable or over-size response) advances the
    /// generation so previously stored copies are invalidated and can never
    /// reappear.
    pub fn put_with_tags(
        &self,
        key: String,
        request_headers: &[(String, String)],
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        tags: &[String],
    ) {
        // Request-level gate: Authorization (always) and Cookie (without
        // private mode) requests are never stored — defense in depth for
        // callers that bypass `is_request_cacheable`. A storing-nothing put
        // advances the key's generation so older copies cannot reappear.
        if self.is_request_cacheable(request_headers).is_none() {
            let key_owned = self.partitioned_key(&key, request_headers);
            self.advance_key_generation(&key_owned);
            return;
        }
        if !Self::is_response_cacheable(status, &headers) {
            let key_owned = self.partitioned_key(&key, request_headers);
            self.advance_key_generation(&key_owned);
            return;
        }

        let etag = header_value(&headers, "etag");
        let last_modified = header_value(&headers, "last-modified");
        let vary_raw = header_value(&headers, "vary").unwrap_or_default();
        let vary = Self::vary_of(&headers);
        let vk = Self::variant_key(request_headers, &vary_raw);

        let response = Arc::new(CachedResponse {
            status,
            headers,
            body,
            expires: Instant::now() + self.ttl,
            etag,
            last_modified,
            vary: vary.clone(),
            tags: tags.to_vec(),
            private: self.private_mode && cookie_partition(request_headers).is_some(),
        });
        let entry_size = response_size(&response);
        if entry_size > self.max_bytes {
            let key_owned = self.partitioned_key(&key, request_headers);
            self.advance_key_generation(&key_owned);
            return;
        }

        // Private mode: store under the request's own cookie partition.
        let key = self.partitioned_key(&key, request_headers);

        // Lock discipline: never hold `entries`/`current_bytes` while locking
        // `tag_index` (invalidation path). Tag-index updates are deferred
        // until after those guards are dropped, so a concurrent
        // `purge_by_tag` holding `tag_index` cannot deadlock against a `put`
        // holding `entries`.
        let pending_unindex: Vec<(String, Vec<String>)>;
        let drained_unindex: Option<(String, Vec<String>)>;
        {
            let mut entries = match self.entries.lock() {
                Ok(e) => e,
                Err(_) => return,
            };
            let mut current = match self.current_bytes.lock() {
                Ok(c) => c,
                Err(_) => return,
            };

            // Evict whole entries (first-stored first) until the new variant fits.
            let mut evicted: Vec<(String, Vec<String>)> = Vec::new();
            while *current + entry_size > self.max_bytes && !entries.is_empty() {
                let victim = entries.keys().next().cloned();
                match victim {
                    Some(k) => {
                        if let Some(removed) = entries.remove(&k) {
                            let sz: usize =
                                removed.variants.iter().map(|v| response_size(&v.response)).sum();
                            *current = current.saturating_sub(sz);
                            let tags: Vec<String> = removed
                                .variants
                                .iter()
                                .flat_map(|v| v.response.tags.iter().cloned())
                                .collect();
                            evicted.push((k, tags));
                        }
                    }
                    None => break,
                }
            }
            pending_unindex = evicted;

            // Free bytes of a same-variant replacement; if the stored Vary changed,
            // previously stored variants are no longer comparable — drop them.
            let mut replaced = 0usize;
            let mut drained: Option<(String, Vec<String>)> = None;
            if let Some(entry) = entries.get_mut(&key) {
                if entry.vary == vary {
                    if let Some(i) = entry.variants.iter().position(|v| v.variant_key == vk) {
                        replaced = response_size(&entry.variants[i].response);
                        entry.variants.remove(i);
                    }
                } else {
                    let drained_tags: Vec<String> = entry
                        .variants
                        .drain(..)
                        .flat_map(|v| {
                            *current = current.saturating_sub(response_size(&v.response));
                            // The response is shared (Arc), so its tags are
                            // cloned rather than moved out.
                            v.response.tags.iter().cloned().collect::<Vec<_>>()
                        })
                        .collect();
                    drained = Some((key.clone(), drained_tags));
                }
            }
            drained_unindex = drained;
            *current = current.saturating_sub(replaced);

            let global_generation = self.generation.load(Ordering::SeqCst);
            let entry = entries.entry(key.clone()).or_default();
            entry.vary = vary;
            entry.global_generation = global_generation;
            entry.variants.push(Variant {
                variant_key: vk,
                generation: entry.generation,
                response,
            });
            *current += entry_size;
        } // `entries` + `current_bytes` released before touching `tag_index`.

        for (k, t) in &pending_unindex {
            if let Ok(mut idx) = self.tag_index.lock() {
                unindex_key_tags(&mut idx, k, t);
            }
        }
        if let Some((k, t)) = &drained_unindex {
            if let Ok(mut idx) = self.tag_index.lock() {
                unindex_key_tags(&mut idx, k, t);
            }
        }

        if !tags.is_empty() {
            if let Ok(mut idx) = self.tag_index.lock() {
                index_key_tags(&mut idx, &key, tags);
            }
        }
    }

    /// Advance a key's generation without storing anything, invalidating all
    /// previously stored variants for that key.
    fn advance_key_generation(&self, key: &str) {
        if let Ok(mut entries) = self.entries.lock() {
            if let Some(entry) = entries.get_mut(key) {
                entry.generation = entry.generation.wrapping_add(1);
            }
        }
    }

    /// Conditional revalidation of a cached response against request headers.
    ///
    /// Returns `None` when the request carries no usable conditional headers,
    /// [`Revalidation::NotModified`] when a 304 (no body) must be sent, and
    /// [`Revalidation::Full`] when the full cached response must be sent.
    ///
    /// `If-None-Match` takes precedence over `If-Modified-Since` (RFC 9110
    /// §13.1.2). ETag comparison is weak (the `W/` prefix is ignored), with
    /// comma-separated lists and `*` supported. Unparseable dates never 304.
    pub fn revalidate(
        cached: &CachedResponse,
        request_headers: &[(String, String)],
    ) -> Option<Revalidation> {
        if let Some(inm) = header_value(request_headers, "if-none-match") {
            let matched = inm.split(',').any(|candidate| {
                let c = candidate.trim();
                let c = c.strip_prefix("W/").unwrap_or(c);
                if c == "*" {
                    return true;
                }
                match cached.etag.as_deref() {
                    Some(etag) => {
                        let e = etag.strip_prefix("W/").unwrap_or(etag);
                        c == e
                    }
                    None => false,
                }
            });
            return Some(if matched {
                Revalidation::NotModified
            } else {
                Revalidation::Full
            });
        }
        let ims = header_value(request_headers, "if-modified-since")?;
        let lm = cached.last_modified.as_deref()?;
        let lm_secs = parse_http_date(lm)?;
        let ims_secs = parse_http_date(&ims)?;
        if lm_secs <= ims_secs {
            Some(Revalidation::NotModified)
        } else {
            Some(Revalidation::Full)
        }
    }

    /// Headers to send when serving a full cached response: the stored headers
    /// plus `Cache-Control: max-age=<remaining seconds>` when not already
    /// present.
    pub fn serve_headers(cached: &CachedResponse) -> Vec<(String, String)> {
        let mut headers = cached.headers.clone();
        if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("cache-control")) {
            let remaining =
                cached.expires.saturating_duration_since(Instant::now()).as_secs();
            headers.push(("Cache-Control".to_string(), format!("max-age={}", remaining)));
        }
        headers
    }

    /// Headers for a 304 reply: the stored validators plus
    /// `Cache-Control: max-age=<remaining seconds>`.
    pub fn not_modified_headers(cached: &CachedResponse) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if let Some(e) = &cached.etag {
            out.push(("ETag".to_string(), e.clone()));
        }
        if let Some(lm) = &cached.last_modified {
            out.push(("Last-Modified".to_string(), lm.clone()));
        }
        let remaining = cached.expires.saturating_duration_since(Instant::now()).as_secs();
        out.push(("Cache-Control".to_string(), format!("max-age={}", remaining)));
        out
    }

    /// Purge all entries (simple invalidation). Advances the global
    /// generation so entries published by a fill racing this purge are
    /// rejected by `get()` instead of reappearing.
    pub fn purge(&self) {
        // Advance the generation first: any entry not yet removed is
        // generation-checked out of service immediately.
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut entries) = self.entries.lock() {
            entries.clear();
        }
        if let Ok(mut idx) = self.tag_index.lock() {
            idx.clear();
        }
        if let Ok(mut current) = self.current_bytes.lock() {
            *current = 0;
        }
    }

    /// Purge every entry stored with `tag` (see [`ResponseCache::put_with_tags`]).
    /// Variants without the tag survive; entries left without variants are
    /// removed whole.
    pub fn purge_by_tag(&self, tag: &str) {
        let keys: Vec<String> = match self.tag_index.lock() {
            Ok(mut idx) => idx.remove(tag).map(|set| set.into_iter().collect()).unwrap_or_default(),
            Err(_) => return,
        };
        if keys.is_empty() {
            return;
        }
        // Same lock order as put(): entries, then current_bytes — and never
        // hold either while locking `tag_index` (see `put_with_tags`).
        // Collect tag-index cleanup and apply it after the guards drop.
        let cleanups: Vec<(String, Vec<String>, HashSet<String>)> = {
            let mut entries = match self.entries.lock() {
                Ok(e) => e,
                Err(_) => return,
            };
            let mut current = match self.current_bytes.lock() {
                Ok(c) => c,
                Err(_) => return,
            };
            let mut out = Vec::new();
            for key in &keys {
                let Some(entry) = entries.get_mut(key) else { continue };
                let mut removed_tags: Vec<String> = Vec::new();
                let mut kept: Vec<Variant> = Vec::new();
                for v in entry.variants.drain(..) {
                    if v.response.tags.iter().any(|t| t == tag) {
                        removed_tags.extend(v.response.tags.iter().cloned());
                        *current = current.saturating_sub(response_size(&v.response));
                    } else {
                        kept.push(v);
                    }
                }
                if kept.is_empty() {
                    entries.remove(key);
                } else {
                    entry.variants = kept;
                }
                // Tags of removed variants other than the purged one may no longer
                // apply — drop the key from their index sets when nothing remains.
                let remaining: HashSet<String> = entries
                    .get(key)
                    .map(|e| e.variants.iter().flat_map(|v| v.response.tags.iter().cloned()).collect())
                    .unwrap_or_default();
                removed_tags.sort();
                removed_tags.dedup();
                out.push((key.clone(), removed_tags, remaining));
            }
            out
        }; // `entries` + `current_bytes` released before touching `tag_index`.
        if let Ok(mut idx) = self.tag_index.lock() {
            for (key, removed_tags, remaining) in &cleanups {
                for t in removed_tags {
                    if !remaining.contains(t) {
                        unindex_key_tags(&mut idx, key, std::slice::from_ref(t));
                    }
                }
            }
        }
    }

    /// Elect the caller filling a cache miss: the first caller for `key`
    /// becomes the [`Fill::Leader`] (it alone fetches from the backend and
    /// publishes via [`FillGuard::complete`]); concurrent callers block as
    /// waiters for up to the waiter timeout and receive the leader's
    /// published response ([`Fill::Filled`]), then proceed with an
    /// independent fetch ([`Fill::Timeout`]) — either on timeout or when the
    /// leader finished without publishing.
    pub fn begin_fill(&self, key: &str, _request_headers: &[(String, String)]) -> Fill<'_> {
        // Private mode: coalesce per cookie partition, never across users
        // (a waiter must not receive another user's in-flight response).
        let key_owned = self.partitioned_key(key, _request_headers);
        let key: &str = &key_owned;
        let slot = {
            let mut map = match self.inflight.lock() {
                Ok(m) => m,
                // Poisoned bookkeeping must never take the cache down: the
                // caller fetches independently.
                Err(_) => return Fill::Timeout,
            };
            match map.get(key) {
                Some(existing) => existing.clone(),
                None => {
                    let slot = Arc::new(Mutex::new(None));
                    map.insert(key.to_string(), slot.clone());
                    return Fill::Leader(FillGuard {
                        cache: self,
                        key: key.to_string(),
                        slot,
                    });
                }
            }
        };
        // Waiter path: poll the leader's shared slot until it publishes, the
        // leader disappears, or the waiter timeout elapses.
        let deadline = Instant::now() + self.waiter_timeout;
        loop {
            if let Ok(done) = slot.lock() {
                if let Some(resp) = done.as_ref() {
                    return Fill::Filled(resp.clone());
                }
            }
            if Instant::now() >= deadline {
                return Fill::Timeout;
            }
            let registered = match self.inflight.lock() {
                Ok(map) => map.get(key).map_or(false, |s| Arc::ptr_eq(s, &slot)),
                Err(_) => false,
            };
            if !registered {
                // Leader finished without publishing (or was dropped): fetch
                // independently rather than wait out the clock.
                return Fill::Timeout;
            }
            std::thread::sleep(WAITER_POLL_INTERVAL);
        }
    }

    /// Take a per-key ticket for one background revalidation (the refresh
    /// half of stale-while-revalidate). `None` when a revalidation for the
    /// key is already running, so concurrent stale hits spawn at most one
    /// background fetch. The ticket is released when its
    /// [`RevalidateGuard`] is dropped (on any thread).
    ///
    /// Partitioned like `begin_fill`: in private mode the ticket is scoped to
    /// the request's cookie partition, so one user's refresh never blocks
    /// another's.
    pub fn try_begin_revalidate(
        self: &Arc<Self>,
        key: &str,
        request_headers: &[(String, String)],
    ) -> Option<RevalidateGuard> {
        let key = self.partitioned_key(key, request_headers);
        let mut set = self.revalidating.lock().ok()?;
        if !set.insert(key.clone()) {
            return None;
        }
        Some(RevalidateGuard { cache: Arc::clone(self), key })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cached_with(etag: Option<&str>, last_modified: Option<&str>) -> CachedResponse {
        CachedResponse {
            status: 200,
            headers: Vec::new(),
            body: b"x".to_vec(),
            expires: Instant::now() + Duration::from_secs(60),
            etag: etag.map(|s| s.to_string()),
            last_modified: last_modified.map(|s| s.to_string()),
            vary: None,
            tags: Vec::new(),
            private: false,
        }
    }

    #[test]
    fn variant_key_shape() {
        let headers = vec![
            ("Host".to_string(), "h".to_string()),
            ("Accept-Encoding".to_string(), "gzip".to_string()),
        ];
        // No Vary -> empty key (shared with all non-variant responses).
        assert_eq!(ResponseCache::variant_key(&headers, ""), "");
        // Vary names + request value are both encoded.
        let k = ResponseCache::variant_key(&headers, "Accept-Encoding");
        assert!(k.contains("accept-encoding=gzip"), "got: {k}");
        // Different request header value -> different variant key.
        let other = vec![("Accept-Encoding".to_string(), "br".to_string())];
        assert_ne!(ResponseCache::variant_key(&other, "Accept-Encoding"), k);
        // Absent request header -> empty value component.
        assert_eq!(ResponseCache::variant_key(&[], "Accept-Encoding"), "accept-encoding=\u{1f}");
        // Field order in the Vary header does not matter.
        assert_eq!(
            ResponseCache::variant_key(&headers, "A, B"),
            ResponseCache::variant_key(&headers, "b ,a")
        );
        assert_eq!(ResponseCache::variant_key(&headers, "*"), "*");
    }

    #[test]
    fn variants_store_and_lookup() {
        let cache = ResponseCache::new(1 << 20, Duration::from_secs(60));
        let req_gzip = vec![("Accept-Encoding".to_string(), "gzip".to_string())];
        let req_br = vec![("Accept-Encoding".to_string(), "br".to_string())];
        let vary_headers = vec![
            ("Content-Type".to_string(), "text/plain".to_string()),
            ("Vary".to_string(), "Accept-Encoding".to_string()),
        ];
        cache.put("k".to_string(), &req_gzip, 200, vary_headers.clone(), b"gzip-body".to_vec());
        cache.put(
            "k".to_string(),
            &req_br,
            200,
            vec![
                ("Content-Type".to_string(), "text/plain".to_string()),
                ("Vary".to_string(), "accept-encoding".to_string()),
            ],
            b"br-body".to_vec(),
        );
        // Each request header value sees its own stored variant.
        assert_eq!(cache.get("k", &req_gzip).unwrap().0.body, b"gzip-body".to_vec());
        assert_eq!(cache.get("k", &req_br).unwrap().0.body, b"br-body".to_vec());
        // No matching variant -> miss.
        assert!(cache.get("k", &[]).is_none());
        assert!(cache.get("k", &[("Accept-Encoding".to_string(), "zstd".to_string())]).is_none());
        // A response stored without Vary matches regardless of request headers.
        cache.put("plain".to_string(), &req_gzip, 200, vec![], b"plain".to_vec());
        assert_eq!(cache.get("plain", &req_br).unwrap().0.body, b"plain".to_vec());
    }

    #[test]
    fn get_with_meta_reports_variant_and_staleness() {
        let cache = ResponseCache::new(1 << 20, Duration::from_secs(60));
        let req_gzip = vec![("Accept-Encoding".to_string(), "gzip".to_string())];
        let vary_headers = vec![
            ("Content-Type".to_string(), "text/plain".to_string()),
            ("Vary".to_string(), "Accept-Encoding".to_string()),
        ];
        cache.put("v".to_string(), &req_gzip, 200, vary_headers.clone(), b"gzip".to_vec());
        // Variant entries report the served variant key.
        let hit = cache.get_with_meta("v", &req_gzip).expect("stored variant");
        assert!(!hit.stale);
        assert!(hit.variant.as_deref().is_some_and(|k| k.starts_with("accept-encoding=gzip")));
        // Entries stored without Vary report no variant.
        cache.put("plain".to_string(), &req_gzip, 200, vec![], b"plain".to_vec());
        let hit = cache.get_with_meta("plain", &req_gzip).expect("stored plain entry");
        assert!(!hit.stale);
        assert_eq!(hit.variant, None);
        // Stale hits keep the variant report (variant served, just expired).
        let stale_cache = ResponseCache::new(1 << 20, Duration::from_secs(0));
        stale_cache.put("s".to_string(), &req_gzip, 200, vary_headers.clone(), b"old".to_vec());
        let hit = stale_cache.get_with_meta("s", &req_gzip).expect("stale window hit");
        assert!(hit.stale);
        assert!(hit.variant.is_some());
        // The stored response records which headers it varies on.
        assert_eq!(cache.get("v", &req_gzip).unwrap().0.vary.as_deref(), Some("accept-encoding"));
        assert_eq!(cache.get("plain", &req_gzip).unwrap().0.vary, None);
        // Vary: * entries are never served, so never reported.
        let star_headers = vec![("Vary".to_string(), "*".to_string())];
        stale_cache.put("star".to_string(), &req_gzip, 200, star_headers, b"x".to_vec());
        assert!(stale_cache.get_with_meta("star", &req_gzip).is_none());
    }

    /// A cache hit must SHARE the stored response, not copy it: the payload
    /// (body + headers) is cloned on every hit otherwise, which is the single
    /// largest allocation on the cache-hit path.
    #[test]
    fn cache_hit_shares_the_stored_response() {
        let cache = ResponseCache::new(1 << 20, Duration::from_secs(60));
        let req = vec![("Host".to_string(), "x".to_string())];
        let body = vec![b'z'; 4096];
        // `put` takes the body by value, so the cache stores THIS allocation.
        let body_ptr = body.as_ptr();
        cache.put(
            "shared".to_string(),
            &req,
            200,
            vec![("Content-Type".to_string(), "text/plain".to_string())],
            body,
        );

        let hit = cache.get_with_meta("shared", &req).expect("stored entry");
        // The hit hands back the SAME allocation, not a copy of it.
        assert!(
            std::ptr::eq(hit.response.body.as_ptr(), body_ptr),
            "a cache hit must share the stored body, not copy it"
        );
        // A second hit shares it too (the Arc is refcounted, not reallocated).
        let hit2 = cache.get_with_meta("shared", &req).expect("stored entry");
        assert!(std::ptr::eq(hit.response.body.as_ptr(), hit2.response.body.as_ptr()));
        // And the stored entry is unchanged.
        assert_eq!(hit.response.body.len(), 4096);
    }

    #[test]
    fn variant_header_value_formats_readable_pairs() {
        // No variant (absent Vary) and the reserved `*` key: no header value.
        assert_eq!(ResponseCache::variant_header_value(""), None);
        assert_eq!(ResponseCache::variant_header_value("*"), None);
        // Single field: trailing separator trimmed.
        assert_eq!(
            ResponseCache::variant_header_value("accept-encoding=gzip\u{1f}"),
            Some("accept-encoding=gzip".to_string())
        );
        // Multiple fields: separators become ", ".
        assert_eq!(
            ResponseCache::variant_header_value("accept-encoding=gzip\u{1f}accept-language=en\u{1f}"),
            Some("accept-encoding=gzip, accept-language=en".to_string())
        );
    }

    #[test]
    fn revalidate_tickets_dedup_per_key_and_partition() {
        let cache = Arc::new(ResponseCache::new(1 << 20, Duration::from_secs(60)));
        // First ticket for a key wins; a second concurrent one is refused.
        let guard = cache.try_begin_revalidate("k", &[]).expect("first ticket");
        assert!(cache.try_begin_revalidate("k", &[]).is_none(), "in-flight revalidation must dedup");
        // Other keys (and other partitions of the same key in private mode)
        // are independent.
        assert!(cache.try_begin_revalidate("j", &[]).is_some());
        // The guard owns its state and releases the key from any thread.
        let handle = std::thread::spawn(move || drop(guard));
        handle.join().unwrap();
        assert!(cache.try_begin_revalidate("k", &[]).is_some(), "dropped ticket must free the key");
        // Private mode: tickets are scoped per cookie partition.
        let private = Arc::new(ResponseCache::new(1 << 20, Duration::from_secs(60)).with_private_mode(true));
        let user_a = vec![("Cookie".to_string(), "sid=aaa".to_string())];
        let user_b = vec![("Cookie".to_string(), "sid=bbb".to_string())];
        let g_a = private.try_begin_revalidate("p", &user_a).expect("user A ticket");
        assert!(private.try_begin_revalidate("p", &user_a).is_none(), "same partition dedups");
        assert!(private.try_begin_revalidate("p", &user_b).is_some(), "other partition is independent");
        drop(g_a);
        assert!(private.try_begin_revalidate("p", &user_a).is_some(), "A's key freed after drop");
    }

    #[test]
    fn revalidation_etag_if_none_match() {
        let cached = cached_with(Some("\"v1\""), None);
        let hit = vec![("If-None-Match".to_string(), "\"v1\"".to_string())];
        assert_eq!(ResponseCache::revalidate(&cached, &hit), Some(Revalidation::NotModified));
        let miss = vec![("If-None-Match".to_string(), "\"v2\"".to_string())];
        assert_eq!(ResponseCache::revalidate(&cached, &miss), Some(Revalidation::Full));
        // Weak comparison, lists, and star.
        let weak = vec![("If-None-Match".to_string(), "W/\"v1\"".to_string())];
        assert_eq!(ResponseCache::revalidate(&cached, &weak), Some(Revalidation::NotModified));
        let list = vec![("If-None-Match".to_string(), "\"a\", \"v1\"".to_string())];
        assert_eq!(ResponseCache::revalidate(&cached, &list), Some(Revalidation::NotModified));
        let star = vec![("If-None-Match".to_string(), "*".to_string())];
        assert_eq!(ResponseCache::revalidate(&cached, &star), Some(Revalidation::NotModified));
        // No conditional headers -> nothing to revalidate.
        assert_eq!(ResponseCache::revalidate(&cached, &[]), None);
        // If-None-Match present but no stored ETag -> full response, never 304.
        let no_etag = cached_with(None, Some("Thu, 01 Jan 1970 00:00:00 GMT"));
        assert_eq!(ResponseCache::revalidate(&no_etag, &hit), Some(Revalidation::Full));
    }

    #[test]
    fn revalidation_if_modified_since() {
        let lm = "Sun, 06 Nov 1994 08:49:37 GMT";
        let cached = cached_with(None, Some(lm));
        // Same date -> not modified.
        let same = vec![("If-Modified-Since".to_string(), lm.to_string())];
        assert_eq!(ResponseCache::revalidate(&cached, &same), Some(Revalidation::NotModified));
        // Later date -> not modified.
        let later = vec![("If-Modified-Since".to_string(), "Mon, 07 Nov 1994 00:00:00 GMT".to_string())];
        assert_eq!(ResponseCache::revalidate(&cached, &later), Some(Revalidation::NotModified));
        // Earlier date -> modified, full response.
        let earlier = vec![("If-Modified-Since".to_string(), "Sat, 05 Nov 1994 00:00:00 GMT".to_string())];
        assert_eq!(ResponseCache::revalidate(&cached, &earlier), Some(Revalidation::Full));
        // If-None-Match takes precedence over If-Modified-Since.
        let both = vec![
            ("If-None-Match".to_string(), "\"other\"".to_string()),
            ("If-Modified-Since".to_string(), lm.to_string()),
        ];
        assert_eq!(ResponseCache::revalidate(&cached, &both), Some(Revalidation::Full));
        // Garbage dates are ignored (no 304 without a reliable comparison).
        let garbage = vec![("If-Modified-Since".to_string(), "not a date".to_string())];
        assert_eq!(ResponseCache::revalidate(&cached, &garbage), None);
        // Conditional headers with no stored validator -> nothing to revalidate.
        let bare = cached_with(None, None);
        assert_eq!(ResponseCache::revalidate(&bare, &same), None);
    }

    #[test]
    fn http_date_roundtrip() {
        assert_eq!(http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
        let s = "Sun, 06 Nov 1994 08:49:37 GMT";
        assert_eq!(parse_http_date(s), Some(784_111_777));
        assert_eq!(http_date(784_111_777), s);
        // Obsolete RFC 850 form parses to the same instant.
        assert_eq!(parse_http_date("Sunday, 06-Nov-94 08:49:37 GMT"), Some(784_111_777));
        assert_eq!(parse_http_date("nonsense"), None);
        assert_eq!(parse_http_date("99 Zzz 1994 08:49:37 GMT"), None);
        for secs in [0u64, 1, 86_399, 86_400, 784_111_777, 1_700_000_000, 4_102_444_800] {
            assert_eq!(parse_http_date(&http_date(secs)), Some(secs), "secs={secs}");
        }
    }

    #[test]
    fn served_headers_carry_max_age_and_validators() {
        let mut cached = cached_with(Some("\"e\""), Some("Thu, 01 Jan 1970 00:00:00 GMT"));
        cached.headers.push(("Content-Type".to_string(), "text/plain".to_string()));
        let served = ResponseCache::serve_headers(&cached);
        assert!(served.iter().any(|(k, v)| k == "Cache-Control" && v.starts_with("max-age=")));
        // Existing Cache-Control is preserved, never duplicated.
        let mut with_cc = cached.clone();
        with_cc.headers.push(("Cache-Control".to_string(), "public, max-age=5".to_string()));
        assert_eq!(
            ResponseCache::serve_headers(&with_cc)
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("cache-control"))
                .count(),
            1
        );
        // 304 headers carry the validators and a max-age.
        let n304 = ResponseCache::not_modified_headers(&cached);
        assert!(n304.iter().any(|(k, v)| k == "ETag" && v == "\"e\""));
        assert!(n304.iter().any(|(k, _)| k == "Last-Modified"));
        assert!(n304.iter().any(|(k, v)| k == "Cache-Control" && v.starts_with("max-age=")));
    }

    fn filled_response(body: &[u8]) -> CachedResponse {
        CachedResponse {
            status: 200,
            headers: Vec::new(),
            body: body.to_vec(),
            expires: Instant::now() + Duration::from_secs(60),
            etag: None,
            last_modified: None,
            vary: None,
            tags: Vec::new(),
            private: false,
        }
    }

    #[test]
    fn inflight_coalescing_waiter_gets_filler_response() {
        let cache = Arc::new(ResponseCache::new(1 << 20, Duration::from_secs(60)));
        let leader = match cache.begin_fill("k", &[]) {
            Fill::Leader(g) => g,
            _ => panic!("first caller for a key should lead the fill"),
        };
        // Waiter registration is observable via the slot's strong count
        // (map + leader guard + this test's clone + waiter).
        let slot = leader.slot.clone();
        let handle = {
            let cache = Arc::clone(&cache);
            std::thread::spawn(move || match cache.begin_fill("k", &[]) {
                Fill::Filled(r) => r.body,
                _ => Vec::new(),
            })
        };
        let mut registered = false;
        for _ in 0..500 {
            if Arc::strong_count(&slot) >= 4 {
                registered = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(registered, "waiter never joined the in-flight slot");
        leader.complete(filled_response(b"filled"));
        assert_eq!(handle.join().unwrap(), b"filled".to_vec());
        // The slot was released: a fresh caller leads again (no stale memo).
        match cache.begin_fill("k", &[]) {
            Fill::Leader(g) => drop(g),
            _ => panic!("completed slot should be reusable as a new leader"),
        }
    }

    #[test]
    fn inflight_leader_failure_releases_waiters() {
        let cache = ResponseCache::new(1 << 20, Duration::from_secs(60));
        let leader = match cache.begin_fill("k", &[]) {
            Fill::Leader(g) => g,
            _ => panic!("first caller should lead"),
        };
        // Leader dropped without publishing: registration must be released.
        drop(leader);
        match cache.begin_fill("k", &[]) {
            Fill::Leader(g) => drop(g),
            _ => panic!("failed fill should not keep the slot occupied"),
        }
    }

    #[test]
    fn inflight_waiter_times_out_and_fetches_independently() {
        // Shrink the waiter timeout so the test does not wait 5 seconds.
        let mut inner = ResponseCache::new(1 << 20, Duration::from_secs(60));
        inner.waiter_timeout = Duration::from_millis(80);
        let cache = Arc::new(inner);
        let leader = match cache.begin_fill("k", &[]) {
            Fill::Leader(g) => g,
            _ => panic!("first caller should lead"),
        };
        let started = Instant::now();
        let handle = {
            let cache = Arc::clone(&cache);
            std::thread::spawn(move || matches!(cache.begin_fill("k", &[]), Fill::Timeout))
        };
        assert!(handle.join().unwrap(), "waiter should time out into an independent fetch");
        assert!(started.elapsed() >= Duration::from_millis(80));
        drop(leader);
    }

    #[test]
    fn stale_served_within_window_with_flag() {
        // TTL 0: the response expires immediately but stays within the
        // default 60s stale window.
        let mut cache = ResponseCache::new(1 << 20, Duration::from_secs(0));
        cache.put("k".to_string(), &[], 200, vec![], b"stale".to_vec());
        let (r, is_stale) = cache.get("k", &[]).expect("expired response within stale window");
        assert!(is_stale);
        assert_eq!(r.body, b"stale".to_vec());
        // Beyond the stale window: miss again.
        cache.stale_window = Duration::ZERO;
        assert!(cache.get("k", &[]).is_none());
        // Fresh entries (positive TTL) are never flagged stale.
        let fresh = ResponseCache::new(1 << 20, Duration::from_secs(60));
        fresh.put("f".to_string(), &[], 200, vec![], b"f".to_vec());
        assert!(fresh.get("f", &[]).is_some_and(|(_, stale)| !stale));
    }

    #[test]
    fn stale_while_revalidate_directive_controls_window() {
        // TTL 0 with the cache default window off; the origin directive
        // alone decides.
        let cache =
            ResponseCache::new(1 << 20, Duration::from_secs(0)).with_stale_window(Duration::ZERO);
        let swr = vec![(
            "Cache-Control".to_string(),
            "public, stale-while-revalidate=30".to_string(),
        )];
        cache.put("k".to_string(), &[], 200, swr, b"swr".to_vec());
        let (r, is_stale) = cache.get("k", &[]).expect("directive should extend the window");
        assert!(is_stale);
        assert_eq!(r.body, b"swr".to_vec());
        // must-revalidate forbids stale serving outright.
        let mr = vec![("Cache-Control".to_string(), "must-revalidate".to_string())];
        cache.put("m".to_string(), &[], 200, mr, b"mr".to_vec());
        assert!(cache.get("m", &[]).is_none(), "must-revalidate must not serve stale");
    }

    #[test]
    fn purge_by_tag_removes_only_tagged_entries() {
        let cache = ResponseCache::new(1 << 20, Duration::from_secs(60));
        cache.put_with_tags(
            "a".to_string(),
            &[],
            200,
            vec![],
            b"a".to_vec(),
            &["news".to_string(), "home".to_string()],
        );
        cache.put_with_tags("b".to_string(), &[], 200, vec![], b"b".to_vec(), &["news".to_string()]);
        cache.put("c".to_string(), &[], 200, vec![], b"c".to_vec());
        assert!(cache.get("a", &[]).is_some());
        assert!(cache.get("b", &[]).is_some());
        assert!(cache.get("c", &[]).is_some());

        cache.purge_by_tag("news");
        assert!(cache.get("a", &[]).is_none(), "entry tagged `news` must be purged");
        assert!(cache.get("b", &[]).is_none(), "entry tagged `news` must be purged");
        assert!(cache.get("c", &[]).is_some(), "untagged entry must survive");

        // The remaining tag index stays consistent: `home` still finds key a.
        cache.purge_by_tag("home");
        assert!(cache.get("a", &[]).is_none());
        // Purging an unknown tag is a no-op.
        cache.purge_by_tag("missing");
        assert!(cache.get("c", &[]).is_some());
    }

    #[test]
    fn generation_checks_prevent_stale_reappearing() {
        let cache = ResponseCache::new(1 << 20, Duration::from_secs(60));
        cache.put("k".to_string(), &[], 200, vec![], b"v1".to_vec());
        assert_eq!(cache.get("k", &[]).unwrap().0.body, b"v1".to_vec());
        // A put() that stores nothing (non-cacheable reply) advances the
        // key's generation: the older copy must not reappear.
        cache.put("k".to_string(), &[], 500, vec![], b"err".to_vec());
        assert!(cache.get("k", &[]).is_none(), "invalidated copy must not be served");
        // Fresh publication is servable again.
        cache.put("k".to_string(), &[], 200, vec![], b"v2".to_vec());
        assert_eq!(cache.get("k", &[]).unwrap().0.body, b"v2".to_vec());
        // purge() advances the global generation: nothing old reappears.
        cache.purge();
        assert!(cache.get("k", &[]).is_none());
    }

    fn cookie_headers(value: &str) -> Vec<(String, String)> {
        vec![("Cookie".to_string(), value.to_string())]
    }

    #[test]
    fn cookie_partition_hashes_stably_and_distinctly() {
        // No cookie header -> no partition.
        assert_eq!(cookie_partition(&[]), None);
        assert_eq!(cookie_partition(&[("X-Other".to_string(), "v".to_string())]), None);
        assert_eq!(cookie_partition(&[("Cookie".to_string(), "  ".to_string())]), None);

        let a = cookie_partition(&cookie_headers("sid=abc"));
        let a_again = cookie_partition(&[("cookie".to_string(), "sid=abc".to_string())]);
        let b = cookie_partition(&cookie_headers("sid=xyz"));
        // Case-insensitive header name, stable hash for the same value,
        // different hash for a different value.
        assert_eq!(a, a_again);
        assert_ne!(a, b);
        let part = a.clone().expect("cookie header yields a partition");
        assert!(part.starts_with("cp="), "partition shape, got: {part}");
        // Hash covers the whole value, not a prefix of it.
        assert_ne!(a, cookie_partition(&cookie_headers("sid=abcd")));
    }

    #[test]
    fn is_request_cacheable_gates_by_private_mode() {
        let shared = ResponseCache::new(1 << 20, Duration::from_secs(60));
        let private = ResponseCache::new(1 << 20, Duration::from_secs(60)).with_private_mode(true);
        let with_cookie = cookie_headers("sid=abc");
        let with_auth = vec![
            ("Authorization".to_string(), "Bearer x".to_string()),
        ];
        // Without private mode: cookie requests are not cacheable.
        assert_eq!(shared.is_request_cacheable(&with_cookie), None);
        // With private mode: cacheable, partitioned by the cookie value.
        let part = private.is_request_cacheable(&with_cookie).expect("private mode caches cookie requests");
        assert!(!part.is_empty(), "cookie request must carry a non-empty partition");
        // Anonymous requests are cacheable under both modes (empty partition).
        assert_eq!(shared.is_request_cacheable(&[]), Some(String::new()));
        assert_eq!(private.is_request_cacheable(&[]), Some(String::new()));
        // Authorization is never cacheable, with or without private mode.
        assert_eq!(shared.is_request_cacheable(&with_auth), None);
        assert_eq!(private.is_request_cacheable(&with_auth), None);
    }

    #[test]
    fn private_caching_partitions_by_cookie_value() {
        let cache = ResponseCache::new(1 << 20, Duration::from_secs(60)).with_private_mode(true);
        let user_a = cookie_headers("sid=aaa");
        let user_b = cookie_headers("sid=bbb");
        cache.put("GET:h:/p".to_string(), &user_a, 200, vec![], b"for-a".to_vec());

        // Same cookie value: hit. Different user or anonymous: miss.
        assert_eq!(cache.get("GET:h:/p", &user_a).unwrap().0.body, b"for-a".to_vec());
        assert!(cache.get("GET:h:/p", &user_b).is_none(), "user B must not see user A's entry");
        assert!(cache.get("GET:h:/p", &[]).is_none(), "anonymous must not see a user-partitioned entry");

        // The stored response is flagged private.
        let (stored, _) = cache.get("GET:h:/p", &user_a).unwrap();
        assert!(stored.private);
        assert!(!stored.body.is_empty());

        // Anonymous requests cache under the base key, separate from any user.
        cache.put("GET:h:/p".to_string(), &[], 200, vec![], b"anon".to_vec());
        assert_eq!(cache.get("GET:h:/p", &[]).unwrap().0.body, b"anon".to_vec());
        assert_eq!(cache.get("GET:h:/p", &user_a).unwrap().0.body, b"for-a".to_vec());
        // User B still has no entry of their own (partitions are exclusive).
        assert!(cache.get("GET:h:/p", &user_b).is_none());

        // The same path in a non-private cache stays unreachable for cookies.
        let shared = ResponseCache::new(1 << 20, Duration::from_secs(60));
        shared.put("k".to_string(), &user_a, 200, vec![], b"nope".to_vec());
        assert!(shared.get("k", &user_a).is_none(), "non-private mode must not serve cookie requests");
    }

    #[test]
    fn private_fill_coalescing_never_crosses_users() {
        let cache = Arc::new(ResponseCache::new(1 << 20, Duration::from_secs(60)).with_private_mode(true));
        let user_a = cookie_headers("sid=aaa");
        // User A leads the fill; the guard must be scoped to A's partition.
        let leader = match cache.begin_fill("k", &user_a) {
            Fill::Leader(g) => g,
            _ => panic!("first caller for a partition should lead"),
        };
        // A second user A request coalesces onto A's slot (waiter registered).
        let slot = leader.slot.clone();
        let cache2 = Arc::clone(&cache);
        let user_a2 = cookie_headers("sid=aaa");
        let handle = std::thread::spawn(move || match cache2.begin_fill("k", &user_a2) {
            Fill::Filled(r) => r.body,
            _ => Vec::new(),
        });
        // Wait for the waiter to join the in-flight slot (map + leader guard
        // + this test's clone + waiter).
        let mut registered = false;
        for _ in 0..500 {
            if Arc::strong_count(&slot) >= 4 {
                registered = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(registered, "waiter never joined user A's in-flight slot");
        // A different user must NOT join A's fill: they lead their own slot.
        match cache.begin_fill("k", &cookie_headers("sid=bbb")) {
            Fill::Leader(_) => {}
            _ => panic!("different cookie must partition into its own fill slot"),
        }
        leader.complete(filled_response(b"for-a"));
        assert_eq!(handle.join().unwrap(), b"for-a".to_vec());
        // User B's slot was a fresh leader; dropping it releases it.
        drop(cache.begin_fill("k", &cookie_headers("sid=bbb")));
    }
}
