//! Guessing a user's password through `ALTER CURRENT USER SET PASSWORD FROM
//! ... TO ...` counts toward the same lockout as guessing it at login: after
//! the allowed number of wrong current passwords, the account is locked for
//! both, so a stolen session token cannot be used to try passwords without
//! limit.

#![cfg(feature = "password")]

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use drevo_auth::authn::Credentials;
use drevo_auth::catalog::MemoryStore;
use drevo_auth::users::{AuthManager, Clock, LoginError, NewUser};

#[derive(Default)]
struct TestClock(AtomicI64);

impl TestClock {
    fn advance(&self, d: Duration) {
        self.0
            .fetch_add(i64::try_from(d.as_millis()).unwrap(), Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

fn setup() -> (AuthManager, Arc<TestClock>) {
    let clock = Arc::new(TestClock::default());
    let m = AuthManager::open(Arc::new(MemoryStore::new()))
        .unwrap()
        .with_clock(clock.clone());
    m.create_user(NewUser::new("ann", "ann-password").change_required(false))
        .unwrap();
    (m, clock)
}

fn basic(user: &str, password: &str) -> Credentials {
    Credentials::Basic {
        username: user.into(),
        password: password.into(),
    }
}

#[test]
fn wrong_current_passwords_lock_the_account() {
    let (m, _) = setup();
    for guess in ["guess-1", "guess-2", "guess-3"] {
        assert!(m
            .change_own_password("ann", guess, "new-ann-password")
            .is_err());
    }
    assert!(
        matches!(
            m.authenticate(&basic("ann", "ann-password")),
            Err(LoginError::Locked { .. })
        ),
        "three wrong current passwords left the account unlocked"
    );
}

#[test]
fn a_locked_account_cannot_change_its_password() {
    let (m, clock) = setup();
    for guess in ["guess-1", "guess-2", "guess-3"] {
        assert!(m.authenticate(&basic("ann", guess)).is_err());
    }
    // Locked by the failed logins: even the right current password is
    // refused until the lock ends.
    assert!(
        m.change_own_password("ann", "ann-password", "new-ann-password")
            .is_err(),
        "a locked account changed its password"
    );
    clock.advance(Duration::from_secs(6));
    m.change_own_password("ann", "ann-password", "new-ann-password")
        .unwrap();
    assert!(m.authenticate(&basic("ann", "new-ann-password")).is_ok());
}
