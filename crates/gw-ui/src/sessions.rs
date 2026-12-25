//! Who is signed in, and who has to wait before trying a password again. Both
//! are kept in memory: a restart signs everybody out.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::random;

/// A session ends this long after it began, however busy.
const LONGEST: Duration = Duration::from_secs(12 * 60 * 60);
/// The most sessions there are; beyond it the one unused longest goes.
const SESSIONS: usize = 256;
/// How many wrong passwords are free.
const FREE: u32 = 3;
/// The longest wait after wrong passwords.
const LONGEST_WAIT: Duration = Duration::from_secs(5 * 60);
/// Wrong passwords are forgotten this long after the last one.
const FORGOTTEN: Duration = Duration::from_secs(15 * 60);
/// The most addresses that are remembered.
const ADDRESSES: usize = 10_000;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone)]
pub struct Session {
    pub user: String,
    /// The hash of the password at the sign-in: a new password ends the
    /// session.
    pub password: String,
    /// What a request that changes something has to show.
    pub csrf: String,
    began: Instant,
    used: Instant,
}

pub struct Sessions {
    /// A session ends this long after its last request.
    idle: Duration,
    open: Mutex<HashMap<String, Session>>,
}

impl Sessions {
    pub fn new(idle: Duration) -> Self {
        Self {
            idle,
            open: Mutex::default(),
        }
    }

    fn holds(&self, session: &Session) -> bool {
        session.used.elapsed() < self.idle && session.began.elapsed() < LONGEST
    }

    /// Opens a session and returns the token that names it.
    pub fn open(&self, user: &str, password: &str) -> String {
        let mut open = lock(&self.open);
        open.retain(|_, session| self.holds(session));
        if open.len() >= SESSIONS {
            let unused = open.iter().min_by_key(|(_, session)| session.used);
            if let Some(token) = unused.map(|(token, _)| token.clone()) {
                open.remove(&token);
            }
        }
        let token = random::token();
        let now = Instant::now();
        let session = Session {
            user: user.to_owned(),
            password: password.to_owned(),
            csrf: random::token(),
            began: now,
            used: now,
        };
        open.insert(token.clone(), session);
        token
    }

    /// The session `token` names, if it has not ended.
    pub fn get(&self, token: &str) -> Option<Session> {
        let mut open = lock(&self.open);
        let session = open.get_mut(token)?;
        if !self.holds(session) {
            open.remove(token);
            return None;
        }
        session.used = Instant::now();
        Some(session.clone())
    }

    pub fn close(&self, token: &str) {
        lock(&self.open).remove(token);
    }
}

struct Tries {
    /// Wrong passwords, and those being looked at.
    failed: u32,
    last: Instant,
}

fn wait(failed: u32) -> Duration {
    match failed.checked_sub(FREE) {
        Some(beyond) => LONGEST_WAIT.min(Duration::from_secs(1 << beyond.min(16))),
        None => Duration::ZERO,
    }
}

/// Who an address belongs to, as far as it can be told: an IPv6 host has
/// a whole /64 to choose its addresses from.
pub fn caller(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(address) => {
            let network = u128::from(address) & !u128::from(u64::MAX);
            IpAddr::V6(Ipv6Addr::from(network))
        }
        address => address,
    }
}

/// Slows down whoever tries one password after another, by address.
#[derive(Default)]
pub struct Throttle(Mutex<HashMap<IpAddr, Tries>>);

impl Throttle {
    /// Counts an attempt from `address` as failed, until
    /// [`succeeded`](Self::succeeded) takes that back: many at once are no
    /// faster than one after another. An error says how long to wait first.
    pub fn attempt(&self, address: IpAddr) -> Result<(), Duration> {
        let mut tries = lock(&self.0);
        tries.retain(|_, each| each.last.elapsed() < FORGOTTEN);
        let address = caller(address);
        // So many at once: the one heard of longest ago is forgotten, so that
        // nobody can fill the table and keep everybody new out.
        if tries.len() >= ADDRESSES && !tries.contains_key(&address) {
            let oldest = tries.iter().min_by_key(|(_, each)| each.last);
            if let Some(oldest) = oldest.map(|(address, _)| *address) {
                tries.remove(&oldest);
            }
        }
        let now = Instant::now();
        let each = tries.entry(address).or_insert(Tries {
            failed: 0,
            last: now,
        });
        let left = wait(each.failed).saturating_sub(each.last.elapsed());
        if !left.is_zero() {
            return Err(left);
        }
        each.failed = each.failed.saturating_add(1);
        each.last = now;
        Ok(())
    }

    /// The attempt was wrong. The wait for the next one counts from now,
    /// however long it took to tell.
    pub fn failed(&self, address: IpAddr) {
        if let Some(each) = lock(&self.0).get_mut(&caller(address)) {
            each.last = Instant::now();
        }
    }

    /// The attempt was right. What failed before stays counted: who knows one
    /// password could else try others without end.
    pub fn succeeded(&self, address: IpAddr) {
        if let Some(each) = lock(&self.0).get_mut(&caller(address)) {
            each.failed = each.failed.saturating_sub(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;
    use std::time::Duration;

    use super::{Sessions, Throttle, wait};

    #[test]
    fn a_session_ends_when_unused_or_closed() {
        let sessions = Sessions::new(Duration::from_secs(60));
        let token = sessions.open("anna", "hash");
        assert_eq!(sessions.get(&token).unwrap().user, "anna");
        assert!(sessions.get("other").is_none());
        sessions.close(&token);
        assert!(sessions.get(&token).is_none());

        let sessions = Sessions::new(Duration::ZERO);
        let token = sessions.open("anna", "hash");
        assert!(sessions.get(&token).is_none());
    }

    #[test]
    fn wrong_passwords_make_the_next_attempt_wait_longer() {
        assert_eq!(wait(0), Duration::ZERO);
        assert_eq!(wait(3), Duration::from_secs(1));
        assert_eq!(wait(5), Duration::from_secs(4));
        assert_eq!(wait(1_000), Duration::from_secs(300));
        let throttle = Throttle::default();
        let address: IpAddr = "192.0.2.1".parse().unwrap();
        let other: IpAddr = "192.0.2.2".parse().unwrap();
        for _ in 0..3 {
            throttle.attempt(address).unwrap();
        }
        assert!(throttle.attempt(address).is_err());
        assert!(throttle.attempt(other).is_ok());
    }

    #[test]
    fn an_ipv6_network_is_one_caller_and_a_full_table_lets_others_in() {
        let throttle = Throttle::default();
        for host in 1..=3 {
            let address = format!("2001:db8::{host}").parse().unwrap();
            throttle.attempt(address).unwrap();
        }
        assert!(throttle.attempt("2001:db8::4".parse().unwrap()).is_err());
        assert!(throttle.attempt("2001:db8:0:1::4".parse().unwrap()).is_ok());
        for n in 0..10_001_u32 {
            let address = IpAddr::V4(n.into());
            assert!(throttle.attempt(address).is_ok(), "{address}");
        }
    }

    #[test]
    fn right_passwords_do_not_count() {
        let throttle = Throttle::default();
        let address: IpAddr = "192.0.2.1".parse().unwrap();
        for _ in 0..20 {
            throttle.attempt(address).unwrap();
            throttle.succeeded(address);
        }
    }
}
