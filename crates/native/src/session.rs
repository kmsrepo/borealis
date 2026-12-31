// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from gplayapi (session/SessionCache.kt, DefaultPlaySessions.kt), Copyright Aurora OSS.
//! The anonymous session: one checked-in device identity, shared by callers and kept on disk.
use crate::device::Profile;
use borealis_core::{Error, Locale, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

const LIFETIME_MS: u64 = 8 * 60 * 60 * 1000;

/// Deliberately without `Debug`: `gsf_id` identifies the checked-in device.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Session {
    pub gsf_id: u64,
    pub minted_at_ms: u64,
}

impl Session {
    /// A session from the future is stale too: the clock moved, so its age is unknown.
    fn is_fresh(&self, now_ms: u64) -> bool {
        now_ms
            .checked_sub(self.minted_at_ms)
            .is_some_and(|age| age < LIFETIME_MS)
    }
}

#[derive(Serialize, Deserialize)]
struct CacheFile {
    fingerprint: String,
    locale: String,
    #[serde(flatten)]
    session: Session,
}

#[derive(Default)]
struct State {
    session: Option<Session>,
    failure: Option<Error>,
}

/// Holds the session of one device and locale; both go into the check-in that mints it.
pub(crate) struct SessionStore {
    fingerprint: String,
    locale: String,
    file: Option<PathBuf>,
    state: Mutex<State>,
    /// Finished mints, so a caller that waited for one can tell it from an older one.
    mints: AtomicU64,
}

impl SessionStore {
    pub fn new(cache_dir: Option<&Path>, device: &Profile, locale: &Locale) -> Result<Self> {
        let (fingerprint, locale) = (device.fingerprint(), locale.underscored());
        let file = match cache_dir {
            Some(dir) => {
                create_private_dir(dir)?;
                Some(dir.join(format!("anonymous-{}-{locale}.json", &fingerprint[..16])))
            }
            None => None,
        };
        Ok(Self {
            fingerprint,
            locale,
            file,
            state: Mutex::default(),
            mints: AtomicU64::new(0),
        })
    }

    /// The current session, else a freshly minted one. The lock is held while minting, so callers
    /// that arrive meanwhile wait and share the outcome, a failure included.
    pub fn get(
        &self,
        clock: impl Fn() -> u64,
        mint: impl FnOnce() -> Result<Session>,
    ) -> Result<Session> {
        let seen = self.mints.load(Ordering::SeqCst);
        let mut state = self.lock();
        // Read after the wait: a session minted meanwhile would look like one from the future.
        let now = clock();
        let fresh = |s: &Session| s.is_fresh(now);
        let cached = state
            .session
            .filter(fresh)
            .or_else(|| self.read_file().filter(fresh));
        if let Some(session) = cached {
            state.session = Some(session);
            return Ok(session);
        }
        if self.mints.load(Ordering::SeqCst) != seen {
            if let Some(failure) = &state.failure {
                return Err(copy_of(failure));
            }
        }
        let minted = mint();
        self.mints.fetch_add(1, Ordering::SeqCst);
        match &minted {
            Ok(session) => {
                *state = State {
                    session: Some(*session),
                    failure: None,
                };
                // The session works without the file; losing it costs the next process a mint.
                let _ = self.write_file(session);
            }
            Err(e) => {
                *state = State {
                    session: None,
                    failure: Some(copy_of(e)),
                }
            }
        }
        minted
    }

    /// Drops `rejected` from memory and disk, but never a session that has already replaced it.
    pub fn invalidate(&self, rejected: &Session) {
        let mut state = self.lock();
        if state.session.as_ref() == Some(rejected) {
            state.session = None;
        }
        if self.read_file().as_ref() == Some(rejected) {
            if let Some(file) = &self.file {
                let _ = fs::remove_file(file);
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// An unreadable or foreign file is a cache miss.
    fn read_file(&self) -> Option<Session> {
        let bytes = fs::read(self.file.as_ref()?).ok()?;
        let cached: CacheFile = serde_json::from_slice(&bytes).ok()?;
        let ours = cached.fingerprint == self.fingerprint && cached.locale == self.locale;
        (ours && cached.session.gsf_id != 0).then_some(cached.session)
    }

    /// Writes a private temporary file and renames it over the old one.
    fn write_file(&self, session: &Session) -> std::io::Result<()> {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let Some(file) = &self.file else {
            return Ok(());
        };
        let json = serde_json::to_vec(&CacheFile {
            fingerprint: self.fingerprint.clone(),
            locale: self.locale.clone(),
            session: *session,
        })?;
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        let temp = file.with_extension(format!("{}-{serial}.tmp", std::process::id()));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let written = options
            .open(&temp)
            .and_then(|mut f| f.write_all(&json).and_then(|()| f.sync_all()))
            .and_then(|()| fs::rename(&temp, file));
        if written.is_err() {
            let _ = fs::remove_file(&temp);
        }
        written
    }
}

/// Creates `dir` as 0700. An existing directory keeps its mode; the file in it is 0600 anyway.
fn create_private_dir(dir: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir).map_err(|e| {
        let message = format!("cannot create session cache {}: {e}", dir.display());
        Error::Io(std::io::Error::new(e.kind(), message))
    })
}

/// [`Error`] is not `Clone`, because of its `Io` variant, which a mint never returns.
fn copy_of(e: &Error) -> Error {
    match e {
        Error::Unauthorized(m) => Error::Unauthorized(m.clone()),
        Error::RateLimited(m) => Error::RateLimited(m.clone()),
        Error::Server { code, message } => Error::Server {
            code: *code,
            message: message.clone(),
        },
        Error::Network(m) => Error::Network(m.clone()),
        Error::Parse(m) => Error::Parse(m.clone()),
        other => Error::Parse(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::DEFAULT_DEVICE;
    use crate::wire::now_ms;
    use std::sync::Barrier;
    use std::time::Duration;

    const NOW: u64 = 1_800_000_000_000;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("borealis-native-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn store(dir: Option<&Path>) -> SessionStore {
        let device = Profile::load(DEFAULT_DEVICE).unwrap();
        SessionStore::new(dir, &device, &Locale::default()).unwrap()
    }

    fn session(gsf_id: u64) -> Session {
        Session {
            gsf_id,
            minted_at_ms: NOW,
        }
    }

    fn cached(store: &SessionStore, now: u64) -> bool {
        store
            .get(|| now, || Err(Error::Network("minted".into())))
            .is_ok()
    }

    #[test]
    fn a_session_lives_eight_hours() {
        let s = session(1);
        assert!(s.is_fresh(NOW) && s.is_fresh(NOW + LIFETIME_MS - 1));
        assert!(!s.is_fresh(NOW + LIFETIME_MS));
        assert!(!s.is_fresh(NOW - 1));
    }

    #[test]
    fn the_file_outlives_the_store_and_expires() {
        let dir = TempDir::new("expiry");
        assert!(store(Some(&dir.0)).get(|| NOW, || Ok(session(7))).is_ok());

        let reused = store(Some(&dir.0))
            .get(|| NOW + 1, || panic!("minted"))
            .unwrap();
        assert_eq!(reused.gsf_id, 7);
        assert!(!cached(&store(Some(&dir.0)), NOW + LIFETIME_MS));
        assert_eq!(
            fs::read_dir(&dir.0).unwrap().count(),
            1,
            "no temporary file is left"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_cache_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("modes");
        let nested = dir.0.join("a/b");
        let store = store(Some(&nested));
        store.get(|| NOW, || Ok(session(7))).ok().unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&nested), 0o700);
        assert_eq!(mode(store.file.as_ref().unwrap()), 0o600);
    }

    #[test]
    fn another_locale_or_a_damaged_file_is_a_miss() {
        let dir = TempDir::new("miss");
        let first = store(Some(&dir.0));
        first.get(|| NOW, || Ok(session(7))).ok().unwrap();

        let device = Profile::load(DEFAULT_DEVICE).unwrap();
        let korean = Locale::parse("ko-KR").unwrap();
        let other = SessionStore::new(Some(&dir.0), &device, &korean).unwrap();
        assert!(!cached(&other, NOW));

        fs::write(first.file.as_ref().unwrap(), b"{not json").unwrap();
        assert!(!cached(&store(Some(&dir.0)), NOW));
    }

    #[test]
    fn invalidate_spares_a_newer_session() {
        let dir = TempDir::new("invalidate");
        let store = store(Some(&dir.0));
        let old = store.get(|| NOW, || Ok(session(1))).ok().unwrap();
        store.invalidate(&old);
        assert!(!store.file.as_ref().unwrap().exists());

        store.get(|| NOW, || Ok(session(2))).ok().unwrap();
        store.invalidate(&old);
        assert_eq!(
            store.get(|| NOW, || panic!("minted")).ok().unwrap().gsf_id,
            2
        );
    }

    /// Eight callers on a cold cache, once with a mint that works and once with one that fails.
    #[test]
    fn concurrent_callers_share_one_mint() {
        for ok in [true, false] {
            let (store, minted) = (store(None), AtomicU64::new(0));
            let barrier = Barrier::new(8);
            let mint = || {
                minted.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(300));
                if ok {
                    Ok(Session {
                        gsf_id: 9,
                        minted_at_ms: now_ms(),
                    })
                } else {
                    Err(Error::RateLimited("slow down".into()))
                }
            };
            std::thread::scope(|scope| {
                let caller = || {
                    barrier.wait();
                    store.get(now_ms, mint)
                };
                let callers: Vec<_> = (0..8).map(|_| scope.spawn(caller)).collect();
                for result in callers.into_iter().map(|c| c.join().unwrap()) {
                    match result {
                        Ok(s) => assert!(ok && s.gsf_id == 9),
                        Err(e) => assert!(!ok && matches!(e, Error::RateLimited(_))),
                    }
                }
            });
            assert_eq!(minted.load(Ordering::SeqCst), 1);
        }
    }
}
