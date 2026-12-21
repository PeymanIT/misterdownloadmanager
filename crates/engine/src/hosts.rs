//! Learned per-host connection limits (beyond IDM, D-012): when a host refuses extra connections
//! while others to it are receiving data, it allows at least those — the most ever seen working
//! at a refusal is the cap (counting connections still connecting, or keeping the smallest
//! count, learned 1 for a host that allows 2: benchmark 2026-10-30). After two such observations the
//! cap applies — to this download and to later ones — instead of every extra connection using
//! up its retries (wasted time, and a risk of being banned). Forgotten after `DECAY`.
//!
//! The most connections seen receiving at once is kept from before the first refusal too, as
//! the floor of every refusal's count: a connection whose answer the server holds back before
//! its first byte isn't receiving, so two refusals then counted 1 on a host that had let 2
//! receive, and the cap of 1 retired the second connection for good (found by @Hitsuji-mememe
//! in #2590).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// How long a learned cap lasts without being seen again.
pub const DECAY: Duration = Duration::from_secs(10 * 60);
/// Observations before a cap applies (one refusal can be a hiccup).
const NEEDED: u32 = 2;

#[derive(Debug, Default)]
pub struct HostLimits {
    hosts: Mutex<HashMap<String, Learned>>,
}

#[derive(Debug, Clone, Copy)]
struct Learned {
    cap: u32,
    /// Refusals counted (the cap applies from `NEEDED`); 0: only `most` is known.
    seen: u32,
    at: Instant,
    /// The most connections seen receiving at once: the host allows at least these.
    most: u32,
}

impl Learned {
    fn fresh() -> Self {
        Learned {
            cap: 0,
            seen: 0,
            at: Instant::now(),
            most: 0,
        }
    }
}

impl HostLimits {
    /// The connections `host` is known to allow, if learned.
    pub fn cap(&self, host: &str) -> Option<u32> {
        let mut hosts = self.hosts.lock().unwrap();
        match hosts.get(host) {
            Some(l) if l.at.elapsed() >= DECAY => {
                hosts.remove(host);
                None
            }
            Some(l) if l.seen >= NEEDED => Some(l.cap),
            _ => None,
        }
    }

    /// An extra connection to `host` was refused while `working` others were receiving data.
    /// Returns the cap once it applies.
    pub fn refused(&self, host: &str, working: u32) -> Option<u32> {
        let mut hosts = self.hosts.lock().unwrap();
        let l = hosts.entry(host.to_owned()).or_insert_with(Learned::fresh);
        if l.at.elapsed() >= DECAY {
            *l = Learned::fresh();
        }
        l.cap = l.cap.max(working.max(1)).max(l.most);
        l.seen += 1;
        l.at = Instant::now();
        (l.seen >= NEEDED).then_some(l.cap)
    }

    /// `working` connections to `host` are receiving data at once: the host allows at least
    /// these. Kept before any refusal too, as the floor of the refusals to come; a learned cap
    /// below it was too low (refusals can arrive before an accepted connection's first byte) —
    /// raised.
    pub fn working(&self, host: &str, working: u32) {
        let mut hosts = self.hosts.lock().unwrap();
        let l = hosts.entry(host.to_owned()).or_insert_with(Learned::fresh);
        if l.at.elapsed() >= DECAY {
            *l = Learned::fresh();
        }
        if working > l.most {
            l.most = working;
            l.at = Instant::now();
        }
        l.cap = l.cap.max(working);
    }

    /// Everything learned, for display: (host, cap).
    pub fn learned(&self) -> Vec<(String, u32)> {
        let hosts = self.hosts.lock().unwrap();
        let mut v: Vec<(String, u32)> = hosts
            .iter()
            .filter(|(_, l)| l.seen >= NEEDED && l.at.elapsed() < DECAY)
            .map(|(h, l)| (h.clone(), l.cap))
            .collect();
        v.sort();
        v
    }
}

/// MDM's own connections open to each server (host and port) in this process, every download's
/// together (#2730). A server that allows each visitor only a few connections answers "busy"
/// (503) to one more; while some of those it is busy with are ours, the refused connection
/// waits for one of them to end instead of giving up. A connection counts from the server's
/// answer until its body ends (`download::receive`): a refused request never counts, so a
/// refusal never wakes another waiting connection.
static OWN: LazyLock<Mutex<HashMap<String, Arc<Own>>>> = LazyLock::new(Default::default);

#[derive(Debug, Default)]
struct Own {
    open: AtomicU32,
    /// One permit per connection that ends: one slot freed, one waiting connection tries.
    ended: Notify,
    rate_limit: Mutex<Option<RateLimit>>,
}

/// Shared by all downloads to this server after an HTTP 429. Requests resume one
/// at a time, with a gap between starts, while the server recovers.
#[derive(Debug)]
struct RateLimit {
    next: tokio::time::Instant,
    until: tokio::time::Instant,
}

const RATE_LIMIT_GAP: Duration = Duration::from_secs(1);
const RATE_LIMIT_RECOVERY: Duration = Duration::from_secs(60);

pub(crate) fn rate_limited(server: &str, after: Option<Duration>) {
    let own = own(server);
    let mut limit = own.rate_limit.lock().unwrap();
    let now = tokio::time::Instant::now();
    let delay = after
        .unwrap_or(Duration::from_secs(5))
        .max(Duration::from_secs(3));
    let next = now.checked_add(delay).unwrap_or(now + RATE_LIMIT_RECOVERY);
    let next = limit.as_ref().map_or(next, |old| old.next.max(next));
    *limit = Some(RateLimit {
        next,
        until: next.checked_add(RATE_LIMIT_RECOVERY).unwrap_or(next),
    });
}

pub(crate) async fn wait_rate_limit(server: &str) {
    let own = own(server);
    loop {
        let until = {
            let mut limit = own.rate_limit.lock().unwrap();
            let Some(rate) = limit.as_mut() else { return };
            let now = tokio::time::Instant::now();
            if now >= rate.until {
                *limit = None;
                return;
            }
            if now >= rate.next {
                rate.next = now + RATE_LIMIT_GAP;
                return;
            }
            rate.next
        };
        tokio::time::sleep_until(until).await;
    }
}

fn own(server: &str) -> Arc<Own> {
    OWN.lock()
        .unwrap()
        .entry(server.to_owned())
        .or_default()
        .clone()
}

/// The server `url` is on, as [`OwnConnection`]s count it: its host and port.
pub(crate) fn server_of(url: &url::Url) -> String {
    format!(
        "{}:{}",
        url.host_str().unwrap_or(""),
        url.port_or_known_default().unwrap_or(0)
    )
}

/// One of our connections receiving from a server, counted until dropped.
#[derive(Debug)]
pub(crate) struct OwnConnection(Arc<Own>);

impl OwnConnection {
    pub(crate) fn open(server: &str) -> Self {
        let o = own(server);
        o.open.fetch_add(1, Ordering::SeqCst);
        OwnConnection(o)
    }
}

impl Drop for OwnConnection {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::SeqCst);
        self.0.ended.notify_one();
    }
}

/// How many of our connections are receiving from `server` now.
pub(crate) fn own_open(server: &str) -> u32 {
    OWN.lock()
        .unwrap()
        .get(server)
        .map_or(0, |o| o.open.load(Ordering::SeqCst))
}

/// Waits `most`, or less if one of our connections to `server` ends first (true then).
pub(crate) async fn own_connection_ends(server: &str, most: Duration) -> bool {
    let o = own(server);
    tokio::time::timeout(most, o.ended.notified()).await.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_429_pauses_the_server_and_spaces_its_next_requests() {
        let server = "rate-limit-test.invalid:443";
        let began = tokio::time::Instant::now();
        rate_limited(server, Some(Duration::from_secs(7)));
        wait_rate_limit("other-server.invalid:443").await;
        assert_eq!(began.elapsed(), Duration::ZERO);
        wait_rate_limit(server).await;
        assert_eq!(began.elapsed(), Duration::from_secs(7));
        wait_rate_limit(server).await;
        assert_eq!(began.elapsed(), Duration::from_secs(8));
        rate_limited(server, Some(Duration::from_secs(12)));
        wait_rate_limit(server).await;
        assert_eq!(began.elapsed(), Duration::from_secs(20));
    }

    #[test]
    fn refusals_teach_the_most_that_worked() {
        let h = HostLimits::default();
        assert_eq!(h.refused("x.org", 1), None, "one refusal can be a hiccup");
        assert_eq!(h.cap("x.org"), None);
        // A refusal while only one other was receiving doesn't hide that two worked before.
        assert_eq!(h.refused("x.org", 2), Some(2));
        assert_eq!(h.refused("x.org", 1), Some(2));
        assert_eq!(h.cap("x.org"), Some(2));
        // More seen working later raises it; fewer never lowers it.
        h.working("x.org", 3);
        h.working("x.org", 1);
        assert_eq!(h.cap("x.org"), Some(3));
        h.working("y.org", 5);
        assert_eq!(h.cap("y.org"), None, "nothing refused there: no cap");
        assert_eq!(h.cap("other.org"), None);
        assert_eq!(h.learned(), vec![("x.org".to_owned(), 3)]);
    }

    /// Found by @Hitsuji-mememe (#2590): two connections received at once before anything was
    /// refused; then the first one's answer was held back before its first byte (it reconnected
    /// from a stalled path), so the two refusals that followed each saw one connection
    /// receiving. The host allows 2, and 2 is what it is learned to allow.
    #[test]
    fn two_seen_receiving_before_the_first_refusal_stay_the_floor() {
        let h = HostLimits::default();
        h.working("x.org", 1);
        h.working("x.org", 2);
        assert_eq!(h.cap("x.org"), None, "nothing refused yet: no cap");
        assert_eq!(h.learned(), vec![]);
        // One connection parked, the other receiving: the refusals each count 1.
        assert_eq!(h.refused("x.org", 1), None);
        assert_eq!(h.refused("x.org", 1), Some(2));
        assert_eq!(h.cap("x.org"), Some(2));
        // A host never seen receiving more than one is still learned as 1.
        h.working("y.org", 1);
        h.refused("y.org", 1);
        assert_eq!(h.refused("y.org", 1), Some(1));
    }
}
