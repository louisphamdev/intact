//! The budget of sign-in attempts.
//!
//! The login takes a 6-digit TOTP code and nothing else, and three time windows are accepted, so one guess
//! matches with p = 3/10^6. The public budget admits 100 wrong codes a day, so 3000 in 30 days and p = 0.009 for
//! a caller that rotates its address. Every attempt is charged before the code is checked, so a concurrent
//! burst cannot pass the cap.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::time::Duration;

use tokio::time::Instant;

use super::http::Req;
use intact_core::util::Mutex;

struct Budget {
    max: usize,
    window: Duration,
}

const PER_IP: Budget = Budget { max: 5, window: Duration::from_secs(15 * 60) };
const PER_DEVICE: Budget = Budget { max: 10, window: Duration::from_secs(24 * 3600) };
const PUBLIC: Budget = Budget { max: 100, window: Duration::from_secs(24 * 3600) };

/// Marks a browser that signed in before. It grants no access.
pub const DEVICE_COOKIE: &str = "intact_device";

/// The one budget that pays for an attempt.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// A client on this machine that sends no forwarding header, and only when INTACT_OWNER_LOOPBACK=1. It is
    /// off by default: a front proxy that adds no forwarding header makes every internet caller look like it.
    Local,
    /// A browser that signed in before and kept its cookie.
    Device(String),
    /// Everything else, by its address.
    Public(String),
}

type Times = VecDeque<Instant>;

#[derive(Default)]
struct State {
    per_ip: HashMap<String, Times>,
    device: HashMap<String, Times>,
    public: Times,
}

pub struct LoginGuard {
    state: Mutex<State>,
    /// Set it only when every proxy in front of intact names the caller in a forwarding header.
    pub owner_loopback: bool,
}

impl Default for LoginGuard {
    fn default() -> Self {
        Self { state: Mutex::default(), owner_loopback: std::env::var("INTACT_OWNER_LOOPBACK").is_ok_and(|v| v == "1") }
    }
}

impl Budget {
    /// Drops the attempts that left the window, and says how long to wait when it is still full.
    fn check(&self, times: &mut Times, now: Instant) -> Result<(), Duration> {
        while times.front().is_some_and(|t| *t + self.window <= now) {
            times.pop_front();
        }
        match times.front() {
            Some(oldest) if times.len() >= self.max => Err(*oldest + self.window - now),
            _ => Ok(()),
        }
    }
}

impl LoginGuard {
    /// Charges one attempt before the code is checked. The error is the wait before a retry.
    pub fn reserve(&self, source: &Source) -> Result<(), Duration> {
        let now = Instant::now();
        let mut guard = self.state.lock();
        let state = &mut *guard;
        match source {
            Source::Local => {}
            Source::Device(id) => {
                let times = state.device.entry(id.clone()).or_default();
                PER_DEVICE.check(times, now)?;
                times.push_back(now);
            }
            Source::Public(ip) => {
                let times = state.per_ip.entry(ip.clone()).or_default();
                PER_IP.check(times, now)?;
                let public = PUBLIC.check(&mut state.public, now);
                if public.is_ok() {
                    times.push_back(now);
                    state.public.push_back(now);
                } else if times.is_empty() {
                    // A source that stopped trying does not stay in the map.
                    state.per_ip.remove(ip);
                }
                return public;
            }
        }
        Ok(())
    }

    /// Gives back the charge of a correct code. The public budget gives back one charge and not the whole
    /// window, so a stranger's failures stay counted.
    pub fn refund(&self, source: &Source) {
        let mut state = self.state.lock();
        match source {
            Source::Local => {}
            Source::Device(id) => {
                state.device.remove(id);
            }
            Source::Public(ip) => {
                state.per_ip.remove(ip);
                state.public.pop_back();
            }
        }
    }
}

/// Decides which budget pays for an attempt, from the connection, the presence of the forwarding headers and
/// the signature of the device cookie. It never reads the code and never trusts the value of a header, so a
/// stranger cannot take the owner's lane and the owner cannot lose it.
pub fn source_of(r: &Req, device_id: impl Fn(&str) -> Option<String>, owner_loopback: bool) -> Source {
    let forwarded = !r.header("CF-Connecting-IP").is_empty() || !r.header("X-Forwarded-For").is_empty();
    if owner_loopback && !forwarded && loopback(r) {
        return Source::Local;
    }
    match r.cookie(DEVICE_COOKIE).and_then(|value| device_id(&value)) {
        Some(id) => Source::Device(id),
        None => Source::Public(client_ip(r)),
    }
}

fn remote(r: &Req) -> Option<IpAddr> {
    r.remote.map(|a| a.ip().to_canonical())
}

fn loopback(r: &Req) -> bool {
    remote(r).is_some_and(|ip| ip.is_loopback())
}

/// Behind the Cloudflare tunnel the real address is in CF-Connecting-IP, and cloudflared connects from this
/// machine, so a forwarding header counts only on a loopback connection. A caller that reaches the port
/// directly cannot choose its own bucket.
fn client_ip(r: &Req) -> String {
    let address = remote(r).map(|ip| ip.to_string()).unwrap_or_default();
    if !loopback(r) {
        return address;
    }
    let forwarded = [r.header("CF-Connecting-IP"), r.header("X-Forwarded-For").split(',').next().unwrap_or("").to_owned()];
    forwarded.iter().map(|ip| ip.trim()).find(|ip| !ip.is_empty()).map_or(address, str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::httpapi::ctx::Ctx;
    use intact_core::net::set_header;

    fn from(address: &str, headers: &[(&str, &str)]) -> Req {
        let mut r = Req::internal(Ctx::default(), "/login", "");
        r.remote = Some(address.parse().unwrap());
        for (name, value) in headers {
            set_header(&mut r.headers, name, value);
        }
        r
    }

    #[test]
    fn a_header_moves_nobody_to_another_budget() {
        let device = |v: &str| v.strip_prefix("good-").map(str::to_owned);
        let public = |ip: &str| Source::Public(ip.into());
        for (r, owner, want) in [
            (from("127.0.0.1:1", &[]), true, Source::Local),
            (from("127.0.0.1:1", &[]), false, public("127.0.0.1")),
            (from("127.0.0.1:1", &[("X-Forwarded-For", "9.9.9.9, 1.1.1.1")]), true, public("9.9.9.9")),
            (from("127.0.0.1:1", &[("CF-Connecting-IP", "8.8.8.8"), ("X-Forwarded-For", "9.9.9.9")]), true, public("8.8.8.8")),
            (from("7.7.7.7:1", &[("CF-Connecting-IP", "8.8.8.8")]), true, public("7.7.7.7")),
            (from("[::1]:1", &[("Cookie", "a=b; intact_device=good-7")]), false, Source::Device("7".into())),
            (from("[::1]:1", &[("Cookie", "intact_device=bad")]), true, Source::Local),
        ] {
            assert_eq!(source_of(&r, device, owner), want);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_attempt_is_charged_first_and_a_right_code_gives_it_back() {
        tokio::time::pause();
        let guard = LoginGuard { state: Mutex::default(), owner_loopback: false };
        let ip = |n: usize| Source::Public(format!("10.0.0.{n}"));
        for _ in 0..5 {
            assert!(guard.reserve(&ip(1)).is_ok());
        }
        assert_eq!(guard.reserve(&ip(1)), Err(PER_IP.window));
        guard.refund(&ip(1));
        assert!(guard.reserve(&ip(1)).is_ok());
        // 5 charges are left in the public budget: 4 of the first round, 1 after it.
        for n in 2..97 {
            assert!(guard.reserve(&ip(n)).is_ok(), "{n}");
        }
        assert_eq!(guard.reserve(&ip(200)), Err(PUBLIC.window));
        assert!(!guard.state.lock().per_ip.contains_key("10.0.0.200"));
        let device = Source::Device("d".into());
        for _ in 0..10 {
            assert!(guard.reserve(&device).is_ok());
        }
        assert!(guard.reserve(&device).is_err() && guard.reserve(&Source::Local).is_ok());
        tokio::time::advance(PUBLIC.window).await;
        assert!(guard.reserve(&ip(200)).is_ok() && guard.reserve(&device).is_ok());
    }
}
