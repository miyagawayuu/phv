//! Request counters shared by every request in the process, for
//! `rate_limit()` and the server's per-client limit. Each (key, window) pair
//! counts hits in a fixed window. The table is bounded; when it is full, a
//! tenth of it is freed: expired windows go first, then the windows with the
//! fewest hits; at as many hits those not at their limit (a flood of fresh
//! keys does not lift a limit of one), then those that end soonest. No key
//! is ever refused for lack of room.
//!
//! Giving up a window gives its visitor back the hits it counted, whether it
//! was at its limit or not, so the windows that count least go first. A
//! flood's keys have a hit each: to push out a window that counted four
//! guesses, a flood has to bring about nine tenths of the table (90,000
//! windows) to four hits or more, about 360,000 requests for four guesses.
//! Before, windows not at their limit went first, the oldest of them (found
//! by the 22nd assessment, G-4: a count one short of its limit went at the
//! next eviction, so four guesses, 10,001 fresh keys and four more guesses
//! got past a limit of five), and the first fix, which took those by how
//! far they were from their limit, still did when the flood's keys were at
//! a limit of one (the re-attack of its fixes).
//!
//! Among windows of as many hits, the one that ends soonest lifts the least.
//! Which limited windows go first is a choice between two attackers: the
//! oldest first (before 1.2.1) let a flood lift a limit set before it, at the
//! price of a table's worth of keys; the newest first (1.2.1 to 1.3.2, the
//! 18th audit) kept every limit set before a flood, and gave up a limit just
//! reached in a full table for the next key, a tenth of the table's worth of
//! keys for each limit lifted (found by the re-attack of the 21st
//! assessment's fixes, which had copied the rule to the shared store: there
//! it cost one request). Among windows of one length the soonest end is the
//! oldest, and a flood through a short window gives up its own.
//!
//! The table is split by key into `SHARDS` maps, each under a lock of its
//! own, so requests with different keys do not wait for one another. The
//! bound and the eviction are those of the whole table: the number of windows
//! is counted across the shards, and making room locks them all and chooses
//! what goes over all of them together, so the table refuses exactly what one
//! map would.
//!
//! With `[security] rate_limit_store`, the counters live on a Redis server
//! instead, shared by every server process (`hit_shared`, `reset_shared`).

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const MAX_KEYS: usize = 100_000;

/// The maps the table is split into.
const SHARDS: usize = 32;

struct Window {
    start: Instant,
    length: Duration,
    hits: u32,
    max: u32,
}

impl Window {
    fn expired(&self) -> bool {
        self.start.elapsed() >= self.length
    }
}

/// A table key: the caller's key (`base_of`) and the window length in
/// milliseconds, so a per-minute and a per-day limit on the same key count
/// separately. The two are kept apart, so `reset` forgets the windows of its
/// own key only (found by the 1.2.0 audit: a key and its window were one
/// string, and resetting `k` also reset every key that starts with `k\0`).
type TableKey = (String, u128);

type Map = HashMap<TableKey, Window>;

/// The table: its shards, and the number of windows in all of them.
struct Table {
    shards: Vec<Mutex<Map>>,
    /// Exact: a window is counted under its shard's lock, before it is
    /// inserted (`reserve`), and the count is set again under every lock when
    /// room is made.
    len: AtomicUsize,
    /// Chooses a key's shard (keyed at random, like the maps, so a flood of
    /// keys cannot be aimed at one shard).
    hasher: RandomState,
}

static TABLE: LazyLock<Table> = LazyLock::new(|| Table {
    shards: (0..SHARDS).map(|_| Mutex::new(HashMap::new())).collect(),
    len: AtomicUsize::new(0),
    hasher: RandomState::new(),
});

impl Table {
    /// The shard of the windows of a key (every window of one key is in the
    /// same shard, so `reset` looks in one).
    fn shard_of(&self, base: &str) -> usize {
        (self.hasher.hash_one(base) % SHARDS as u64) as usize
    }

    fn lock(&self, shard: usize) -> MutexGuard<'_, Map> {
        self.shards[shard].lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Counts one more window, unless the table is full.
    fn reserve(&self) -> bool {
        reserve(&self.len, MAX_KEYS)
    }

    /// Makes room for more keys, in amortized O(1): each pass frees a tenth.
    /// Expired windows go first, then the oldest windows that are not at
    /// their limit, then the limited ones that end soonest, chosen over
    /// every shard together (see the module doc).
    fn make_room(&self) {
        let mut shards: Vec<MutexGuard<'_, Map>> = (0..SHARDS).map(|i| self.lock(i)).collect();
        for t in shards.iter_mut() {
            t.retain(|_, w| !w.expired());
        }
        let len: usize = shards.iter().map(|t| t.len()).sum();
        let target = MAX_KEYS * 9 / 10;
        if len > target {
            // The fewest hits first (what giving one up gives back); at as
            // many, those not at their limit, then the soonest end.
            let mut order: Vec<(u32, bool, Instant, TableKey)> = shards
                .iter()
                .flat_map(|t| {
                    t.iter().map(|(k, w)| {
                        let end = w.start.checked_add(w.length).unwrap_or(w.start);
                        (w.hits, w.hits >= w.max, end, k.clone())
                    })
                })
                .collect();
            order.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
            for (_, _, _, k) in order.into_iter().take(len - target) {
                shards[self.shard_of(&k.0)].remove(&k);
            }
        }
        self.len.store(shards.iter().map(|t| t.len()).sum(), Ordering::SeqCst);
    }
}

/// Counts one more in `n`, unless it is at `max` already.
fn reserve(n: &AtomicUsize, max: usize) -> bool {
    let mut current = n.load(Ordering::SeqCst);
    loop {
        if current >= max {
            return false;
        }
        match n.compare_exchange(current, current + 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(seen) => current = seen,
        }
    }
}

fn key_of(key: &str, window: Duration) -> TableKey {
    (base_of(key), window.as_millis())
}

/// The caller's key as the table holds it. Long keys are hashed so the
/// table's memory stays bounded; the first character tells the two kinds
/// apart, so a short key cannot be written as the hash of a long one.
fn base_of(key: &str) -> String {
    if key.len() <= 128 {
        format!("={key}")
    } else {
        use sha2::{Digest, Sha256};
        format!("#{:x}", Sha256::digest(key.as_bytes()))
    }
}

/// Counts a hit in `w` (a window of `window`, at `now`), unless `max` hits
/// have already happened in it.
fn count(w: &mut Window, now: Instant, max: u32, window: Duration) -> bool {
    if w.expired() {
        *w = Window { start: now, length: window, hits: 0, max };
    }
    w.max = max;
    if w.hits >= max {
        return false;
    }
    w.hits += 1;
    true
}

/// Counts a hit for `key`. Returns false (and does not count) when `max`
/// hits have already happened in the current window of `window`.
pub fn hit(key: &str, max: u32, window: Duration) -> bool {
    let key = key_of(key, window);
    let shard = TABLE.shard_of(&key.0);
    loop {
        let mut t = TABLE.lock(shard);
        let now = Instant::now();
        if let Some(w) = t.get_mut(&key) {
            return count(w, now, max, window);
        }
        if TABLE.reserve() {
            let w = t.entry(key).or_insert(Window { start: now, length: window, hits: 0, max });
            return count(w, now, max, window);
        }
        // The table is full: room is made under every shard's lock, so this
        // one is let go first.
        drop(t);
        TABLE.make_room();
    }
}

/// Seconds until the window of `key` ends (0 if it has none).
pub fn retry_after(key: &str, window: Duration) -> u64 {
    let key = key_of(key, window);
    let t = TABLE.lock(TABLE.shard_of(&key.0));
    t.get(&key).map(|w| w.length.saturating_sub(w.start.elapsed()).as_secs() + 1).unwrap_or(0)
}

/// Forgets the hits of `key` in every window (e.g. after a successful login).
pub fn reset(key: &str) {
    let base = base_of(key);
    let mut t = TABLE.lock(TABLE.shard_of(&base));
    let before = t.len();
    t.retain(|(k, _), _| *k != base);
    TABLE.len.fetch_sub(before - t.len(), Ordering::SeqCst);
}

/// For the tests: the number of windows in the table, checked against the
/// count the shards keep (under every lock, so nothing changes meanwhile).
#[cfg(test)]
fn exact_len() -> usize {
    let shards: Vec<MutexGuard<'_, Map>> = (0..SHARDS).map(|i| TABLE.lock(i)).collect();
    let len: usize = shards.iter().map(|t| t.len()).sum();
    assert_eq!(len, TABLE.len.load(Ordering::SeqCst), "the count of windows is exact");
    len
}

/// For the tests: empties the table.
#[cfg(test)]
fn clear() {
    let mut shards: Vec<MutexGuard<'_, Map>> = (0..SHARDS).map(|i| TABLE.lock(i)).collect();
    for t in shards.iter_mut() {
        t.clear();
    }
    TABLE.len.store(0, Ordering::SeqCst);
}

/// Counts a hit in the store phv.toml names: the Redis database of
/// `[security] rate_limit_store`, or this process. Returns whether the hit is
/// allowed and the seconds until the window ends. When the Redis server cannot
/// be reached, the error says why.
/// A key in the shared store: in this site's namespace when it has one.
/// A namespace (32 hex digits) is never empty and has no NUL, so a key in one
/// starts with a character other than NUL and has one. A key without a
/// namespace stays as it is unless it has a NUL: then it starts with one, so
/// it cannot be any site's key (found by the 1.1.1 audit: `"{ns}\0login:x"`
/// from a site without a namespace counted as that site's `login:x`).
fn shared_key(host: &phv_vm::Host, key: &str) -> String {
    match &host.store_namespace {
        Some(ns) => format!("{ns}\0{key}"),
        None if key.contains('\0') => format!("\0{key}"),
        None => key.to_string(),
    }
}

pub fn hit_shared(
    host: &phv_vm::Host,
    key: &str,
    max: u32,
    window: Duration,
    until: Instant,
) -> Result<(bool, u64), String> {
    match store(host)? {
        Some(spec) => crate::netdb::redis_hit(spec, &shared_key(host, key), max, window, until),
        None => Ok((hit(key, max, window), retry_after(key, window))),
    }
}

/// Forgets the hits of `key` in the store phv.toml names (see `hit_shared`).
pub fn reset_shared(host: &phv_vm::Host, key: &str, until: Instant) -> Result<(), String> {
    match store(host)? {
        Some(spec) => crate::netdb::redis_reset(spec, &shared_key(host, key), until),
        None => {
            reset(key);
            Ok(())
        }
    }
}

fn store(host: &phv_vm::Host) -> Result<Option<&phv_vm::DatabaseSpec>, String> {
    let Some(name) = &host.rate_limit_store else { return Ok(None) };
    host.databases.get(name).map(Some).ok_or_else(|| format!("no database named \"{name}\""))
}

/// The address a client is limited by: IPv6 clients usually control a whole
/// /64, so they are grouped by it.
pub fn client_key(ip: std::net::IpAddr) -> String {
    match ip.to_canonical() {
        std::net::IpAddr::V6(v6) => {
            let s = v6.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
        v4 => v4.to_string(),
    }
}

/// For the tests (also those of the shared store, which counts here when a
/// site is full): the table is one per process, so a test that floods it, or
/// whose windows must stay, takes this and starts with an empty table. (A
/// flood of limited windows left behind would otherwise fill the next test's
/// table: see the module doc.)
#[cfg(test)]
pub(crate) fn serial_for_tests() -> MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    clear();
    guard
}

#[cfg(test)]
mod tests {
    use super::*;

    fn serial() -> MutexGuard<'static, ()> {
        serial_for_tests()
    }

    #[test]
    fn limits_and_resets() {
        let _serial = serial();
        let k = "test:limits_and_resets";
        let minute = Duration::from_secs(60);
        for _ in 0..3 {
            assert!(hit(k, 3, minute));
        }
        assert!(!hit(k, 3, minute));
        assert!(retry_after(k, minute) > 0);
        // Another window on the same key counts separately and does not reset this one.
        assert!(hit(k, 100, Duration::from_secs(3600)));
        assert!(!hit(k, 3, minute));
        reset(k);
        assert!(hit(k, 3, minute));
        let short = "test:window_ends";
        assert!(hit(short, 1, Duration::from_millis(20)));
        assert!(!hit(short, 1, Duration::from_millis(20)));
        std::thread::sleep(Duration::from_millis(30));
        assert!(hit(short, 1, Duration::from_millis(20)));
    }

    /// Resetting a key leaves the keys that start with it alone (found by the
    /// 1.2.0 audit: `reset("login:a")` also reset `"login:a\0b"`).
    #[test]
    fn reset_clears_only_its_own_key() {
        let _serial = serial();
        let minute = Duration::from_secs(60);
        let long = format!("test:reset-own:{}", "x".repeat(200));
        let others =
            ["test:reset-own\0b", "test:reset-own\0", "test:reset-own\u{0}60000", "test:reset-ownb", long.as_str()];
        for k in others {
            assert!(hit(k, 1, minute));
            assert!(!hit(k, 1, minute));
        }
        assert!(hit("test:reset-own", 1, minute));
        reset("test:reset-own");
        assert!(hit("test:reset-own", 1, minute), "its own window is forgotten");
        for k in others {
            assert!(!hit(k, 1, minute), "{k:?} is still limited");
        }
        // A short key cannot name the hashed form of a long one.
        use sha2::{Digest, Sha256};
        let hashed = format!("#{:x}", Sha256::digest(long.as_bytes()));
        assert!(hit(&hashed, 1, minute));
        reset(&hashed);
        assert!(!hit(&long, 1, minute));
    }

    #[test]
    fn a_flood_of_keys_does_not_lift_a_limit() {
        let _serial = serial();
        let day = Duration::from_secs(86_400);
        assert!(hit("test:flood-victim", 1, day));
        assert!(!hit("test:flood-victim", 1, day));
        for i in 0..MAX_KEYS + 10 {
            hit(&format!("test:flood-{i}"), 5, day);
        }
        assert!(!hit("test:flood-victim", 1, day), "still limited after the flood");
        // The table never holds more than its bound, counted over every shard.
        assert!(exact_len() <= MAX_KEYS);
    }

    /// A limit reached while the table is full of limited windows is not
    /// given up for the keys that come next: among limited windows those
    /// that end soonest go first, and it ends last (found by the re-attack
    /// of the 21st assessment's fixes: the newest limited windows went
    /// first, so a visitor who had filled the table reached a limit, sent
    /// new keys, and had the limit back for a tenth of the table's worth of
    /// keys each time). It takes about nine tenths of the table in limited
    /// windows that end after it to lift it.
    #[test]
    fn a_limit_reached_in_a_full_table_is_not_given_up_for_new_keys() {
        let _serial = serial();
        let day = Duration::from_secs(86_400);
        let key = |i: usize| format!("test:full-table-{i}");
        for i in 0..MAX_KEYS - 1 {
            assert!(hit(&key(i), 1, day));
        }
        let target = "test:full-table-target";
        assert!(hit(target, 1, day));
        assert!(!hit(target, 1, day), "the target is limited");
        assert_eq!(exact_len(), MAX_KEYS);
        // New keys, each taken to its limit: none is refused, and the table
        // gives up its oldest limits, a tenth at a time.
        let fresh = |i: usize| format!("test:full-table-fresh-{i}");
        for i in 0..MAX_KEYS / 2 {
            assert!(hit(&fresh(i), 1, day), "a new key was refused");
            assert!(!hit(&fresh(i), 1, day));
        }
        assert!(exact_len() <= MAX_KEYS);
        assert!(!hit(target, 1, day), "a limit reached in a full table was lifted by new keys");
        assert_eq!(retry_after(&key(0), day), 0, "the limits that end soonest go first");
        assert!(retry_after(&fresh(MAX_KEYS / 2 - 1), day) > 0);
        // A flood through a short window gives up its own windows, not the
        // day-long limits that end after them.
        let minute = Duration::from_secs(60);
        for i in 0..MAX_KEYS / 2 {
            assert!(hit(&format!("test:full-table-short-{i}"), 1, minute));
        }
        assert!(!hit(target, 1, day), "a flood through a short window lifted a longer limit");
        // What the bound means: the limit is lost once about nine tenths of
        // the table are limited windows that end after it.
        for i in MAX_KEYS / 2..MAX_KEYS + MAX_KEYS / 5 {
            assert!(hit(&fresh(i), 1, day));
        }
        assert_eq!(retry_after(target, day), 0, "the bound of the table");
    }

    /// A count short of its limit is not given up before the windows with
    /// fewer of their hits (found by the 22nd assessment, G-4: four guesses
    /// of five, 10,001 fresh keys, and the next eviction dropped the count,
    /// so four more guesses were allowed).
    #[test]
    fn a_count_near_its_limit_outlasts_a_flood_of_fresh_keys() {
        let _serial = serial();
        let day = Duration::from_secs(86_400);
        let victim = "test:near-limit-victim";
        for _ in 0..4 {
            assert!(hit(victim, 5, day));
        }
        // Two tables' worth of fresh keys, each with one hit of five.
        for i in 0..2 * MAX_KEYS {
            hit(&format!("test:near-limit-fresh-{i}"), 5, day);
        }
        assert!(exact_len() <= MAX_KEYS);
        assert!(hit(victim, 5, day), "the fifth guess");
        assert!(!hit(victim, 5, day), "a count one short of its limit was dropped by fresh keys");
        // The same through keys at a limit of one, at their limit at once
        // (the re-attack of the first fix: the count was then the only window
        // not at its limit, and went first).
        let other = "test:near-limit-other";
        for _ in 0..4 {
            assert!(hit(other, 5, day));
        }
        for i in 0..2 * MAX_KEYS {
            hit(&format!("test:near-limit-one-{i}"), 1, day);
        }
        assert!(exact_len() <= MAX_KEYS);
        assert!(hit(other, 5, day), "the fifth guess");
        assert!(!hit(other, 5, day), "a count one short of its limit was dropped by keys at a limit of one");
    }

    /// A limit set before a flood of limited windows outlasts the first
    /// tenth of the table the flood pushes out (the windows that are not at
    /// their limit, then its own that end first), not the whole flood: see
    /// the module doc for the choice.
    #[test]
    fn a_flood_of_limited_windows_first_gives_up_what_is_not_limited() {
        let _serial = serial();
        let day = Duration::from_secs(86_400);
        assert!(hit("test:limited-flood-victim", 1, day));
        assert!(!hit("test:limited-flood-victim", 1, day), "the victim is limited");
        for i in 0..MAX_KEYS / 2 {
            hit(&format!("test:limited-flood-open-{i}"), 5, day);
        }
        // The table is full after half a table of limited windows: the
        // not-limited half makes room for as many more.
        for i in 0..MAX_KEYS - 1000 {
            assert!(hit(&format!("test:limited-flood-{i}"), 1, day));
        }
        assert!(exact_len() <= MAX_KEYS);
        assert!(!hit("test:limited-flood-victim", 1, day), "limited windows went while others were not limited");
    }

    /// The bound and the eviction are those of the whole table, not of a
    /// shard: a flood past the bound keeps every limited window of the
    /// victims (there is room for them among the not-limited ones that go
    /// first), and a reset takes its windows out of the count.
    #[test]
    fn the_bound_is_counted_over_every_shard() {
        let _serial = serial();
        let day = Duration::from_secs(86_400);
        let victims: Vec<String> = (0..500).map(|i| format!("test:shard-victim-{i}")).collect();
        for v in &victims {
            assert!(hit(v, 1, day));
            assert!(!hit(v, 1, day));
        }
        for i in 0..MAX_KEYS + 10 {
            hit(&format!("test:shard-flood-{i}"), 5, day);
        }
        assert!(exact_len() <= MAX_KEYS);
        for v in &victims {
            assert!(!hit(v, 1, day), "{v} is still limited after the flood");
        }
        // A reset takes the key's windows out of the table (and the count stays
        // exact; other tests add keys meanwhile, so only that is checked).
        assert!(retry_after(&victims[0], day) > 0);
        reset(&victims[0]);
        assert_eq!(retry_after(&victims[0], day), 0);
        assert!(exact_len() <= MAX_KEYS);
        assert!(hit(&victims[0], 1, day));
        assert!(exact_len() <= MAX_KEYS);
    }

    /// Hits on one key from many threads at once: exactly `max` of them count.
    #[test]
    fn concurrent_hits_on_one_key_count_exactly() {
        let _serial = serial();
        let minute = Duration::from_secs(60);
        let allowed = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..1000 {
                        if hit("test:concurrent", 2500, minute) {
                            allowed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        assert_eq!(allowed.load(Ordering::Relaxed), 2500);
        assert!(!hit("test:concurrent", 2500, minute));
        assert!(retry_after("test:concurrent", minute) > 0);
    }

    /// Sites with a namespace count apart in a shared store (found by the 1.1
    /// audit: one site's login tries limited another's).
    #[test]
    fn namespaces_keep_sites_apart() {
        let plain = phv_vm::Host::default();
        let a = phv_vm::Host { store_namespace: Some("a".into()), ..phv_vm::Host::default() };
        let b = phv_vm::Host { store_namespace: Some("b".into()), ..phv_vm::Host::default() };
        assert_eq!(shared_key(&plain, "login:x"), "login:x");
        assert_ne!(shared_key(&a, "login:x"), shared_key(&b, "login:x"));
        assert_ne!(shared_key(&a, "login:x"), "login:x");
        // A site without a namespace cannot name another site's key (1.1.1 audit).
        assert_ne!(shared_key(&plain, "a\0login:x"), shared_key(&a, "login:x"));
        let ns_a = a.store_namespace.clone().unwrap();
        assert_ne!(shared_key(&plain, &format!("{ns_a}\0login:x")), shared_key(&a, "login:x"));
        // Keys without a NUL are unchanged.
        assert_eq!(shared_key(&plain, "login:a\u{1}b"), "login:a\u{1}b");
    }

    /// A store that cannot be reached is not asked again for a few seconds:
    /// the next hits fail at once, with the same error.
    #[test]
    fn an_unreachable_store_is_not_waited_for_again() {
        let spec =
            phv_vm::DatabaseSpec { url: Some("redis://127.0.0.1:1".into()), url_env: None, tls: None, pool_size: 2 };
        let host = phv_vm::Host {
            databases: std::collections::BTreeMap::from([("limits".to_string(), spec)]),
            rate_limit_store: Some("limits".into()),
            ..phv_vm::Host::default()
        };
        let until = || Instant::now() + Duration::from_secs(5);
        let first = hit_shared(&host, "test:down", 3, Duration::from_secs(60), until()).unwrap_err();
        let start = Instant::now();
        for _ in 0..20 {
            assert_eq!(hit_shared(&host, "test:down", 3, Duration::from_secs(60), until()).unwrap_err(), first);
        }
        assert_eq!(reset_shared(&host, "test:down", until()).unwrap_err(), first);
        assert!(start.elapsed() < Duration::from_millis(500), "took {:?}", start.elapsed());
    }

    #[test]
    fn groups_ipv6_by_prefix() {
        let a: std::net::IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap();
        let b: std::net::IpAddr = "2001:db8:1:2:bbbb::2".parse().unwrap();
        assert_eq!(client_key(a), client_key(b));
        assert_eq!(client_key("::ffff:10.0.0.1".parse().unwrap()), "10.0.0.1");
    }
}
