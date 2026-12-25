//! How a waiting `reeve heavy` sleeps: in one `poll` on a pipe, so it costs no CPU until another
//! process, a signal or a lock it waits for rings.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// The bell a signal rings, -1 for none.
static ON_SIGNAL: AtomicI32 = AtomicI32::new(-1);

pub struct Bell {
    hear: File,
    /// Kept open even when only others ring, so the pipe never reads as closed.
    ring: File,
}

impl Bell {
    /// A bell only this process can ring.
    pub fn new() -> io::Result<Bell> {
        let (hear, ring) = io::pipe()?;
        Ok(Bell {
            hear: OwnedFd::from(hear).into(),
            ring: OwnedFd::from(ring).into(),
        })
    }

    /// A bell at `path`, a new FIFO, which any process can [`ring`].
    pub fn at(path: &Path) -> io::Result<Bell> {
        let c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        if unsafe { libc::mkfifo(c.as_ptr(), 0o600) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let open = |o: &mut OpenOptions| o.custom_flags(libc::O_NONBLOCK).open(path);
        // The reading end first: opening the other one fails while nobody reads.
        Ok(Bell {
            hear: open(OpenOptions::new().read(true))?,
            ring: open(OpenOptions::new().write(true))?,
        })
    }

    /// Sleeps until it rings, or for `up_to`. A ring before the call counts.
    pub fn wait(&self, up_to: Duration) {
        let mut fd = libc::pollfd {
            fd: self.hear.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut fd, 1, up_to.as_millis() as libc::c_int) } > 0 {
            let _ = (&self.hear).read(&mut [0; 64]);
        }
    }

    /// Has [`signalled`] ring this bell for as long as it lives.
    pub fn on_signal(&self) {
        ON_SIGNAL.store(self.ring.as_raw_fd(), Ordering::SeqCst);
    }

    /// Queues for the lock on `file` on a thread, which blocks in the kernel, and rings once it
    /// has it.
    pub fn lock(&self, file: File, shared: bool) -> io::Result<Pending> {
        let (state, mut ring) = (Arc::new(Mutex::new(Lock::Blocked)), self.ring.try_clone()?);
        let theirs = state.clone();
        let wait = move || {
            loop {
                match if shared {
                    file.lock_shared()
                } else {
                    file.lock()
                } {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => return,
                    Ok(()) => break,
                }
            }
            let mut s = hold(&theirs);
            if matches!(*s, Lock::Blocked) {
                *s = Lock::Held(file);
                drop(s);
                let _ = ring.write_all(&[1]);
            }
        };
        // The thread takes no signals: they are for whoever waits on the bell.
        let mut old = unsafe { std::mem::zeroed() };
        unsafe {
            let mut all = std::mem::zeroed();
            libc::sigfillset(&mut all);
            libc::pthread_sigmask(libc::SIG_BLOCK, &all, &mut old);
        }
        let started = std::thread::Builder::new().stack_size(64 << 10).spawn(wait);
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut()) };
        started.map(|_| Pending { state })
    }
}

impl Drop for Bell {
    fn drop(&mut self) {
        let fd = self.ring.as_raw_fd();
        let _ = ON_SIGNAL.compare_exchange(fd, -1, Ordering::SeqCst, Ordering::SeqCst);
    }
}

/// Rings the bell another process has at `path`, if it still listens.
pub fn ring(path: &Path) {
    let open = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path);
    if let Ok(mut f) = open {
        let _ = f.write_all(&[1]);
    }
}

/// For a signal handler: only async-signal-safe calls, and errno stays as it was.
pub fn signalled() {
    let fd = ON_SIGNAL.load(Ordering::SeqCst);
    if fd >= 0 {
        let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
        unsafe {
            libc::write(fd, [1u8].as_ptr().cast(), 1);
            #[cfg(target_os = "macos")]
            let at = libc::__error();
            #[cfg(not(target_os = "macos"))]
            let at = libc::__errno_location();
            *at = errno;
        }
    }
}

enum Lock {
    Blocked,
    Held(File),
    /// Taken over by the caller, or no longer wanted: the thread lets go of it at once.
    Gone,
}

/// A lock [`Bell::lock`] waits for. Dropping it lets go of the lock, had or still to come.
pub struct Pending {
    state: Arc<Mutex<Lock>>,
}

fn hold(state: &Mutex<Lock>) -> MutexGuard<'_, Lock> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

impl Pending {
    pub fn held(&self) -> bool {
        matches!(*hold(&self.state), Lock::Held(_))
    }

    /// The locked file, once.
    pub fn take(&self) -> Option<File> {
        let mut s = hold(&self.state);
        if !matches!(*s, Lock::Held(_)) {
            return None;
        }
        match std::mem::replace(&mut *s, Lock::Gone) {
            Lock::Held(f) => Some(f),
            _ => None,
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        *hold(&self.state) = Lock::Gone;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    const LONG: Duration = Duration::from_secs(20);

    fn lock_file(d: &tempfile::TempDir) -> File {
        File::create(d.path().join("lock")).unwrap()
    }

    #[test]
    fn a_ring_from_anywhere_ends_the_wait_even_one_that_came_first() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("bell");
        let bell = Bell::at(&path).unwrap();
        let t = Instant::now();
        ring(&path);
        bell.wait(LONG);
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                ring(&path);
            });
            bell.wait(LONG);
        });
        assert!(t.elapsed() < LONG);
        let t = Instant::now();
        bell.wait(Duration::from_millis(60));
        assert!(
            t.elapsed() >= Duration::from_millis(55),
            "a ring counts once"
        );
        // Whoever listened there is gone: nothing blocks and nothing fails.
        drop(bell);
        ring(&path);
        ring(&d.path().join("missing"));
    }

    #[test]
    fn a_lock_rings_once_it_is_free_and_is_let_go_when_dropped() {
        let d = tempfile::tempdir().unwrap();
        let holder = lock_file(&d);
        holder.lock().unwrap();
        let bell = Bell::new().unwrap();
        let p = bell.lock(lock_file(&d), false).unwrap();
        bell.wait(Duration::from_millis(50));
        assert!(!p.held());
        holder.unlock().unwrap();
        let t = Instant::now();
        bell.wait(LONG);
        assert!(p.held() && t.elapsed() < LONG);
        assert!(lock_file(&d).try_lock().is_err());
        drop(p);
        lock_file(&d).try_lock().unwrap();
    }

    #[test]
    fn a_lock_given_up_while_it_waited_passes_to_the_next() {
        let d = tempfile::tempdir().unwrap();
        let holder = lock_file(&d);
        holder.lock().unwrap();
        let (first, second) = (Bell::new().unwrap(), Bell::new().unwrap());
        let gone = first.lock(lock_file(&d), false).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let next = second.lock(lock_file(&d), false).unwrap();
        drop(gone);
        holder.unlock().unwrap();
        let t = Instant::now();
        while !next.held() && t.elapsed() < LONG {
            second.wait(Duration::from_millis(100));
        }
        let file = next.take().unwrap();
        assert!(!next.held() && next.take().is_none());
        drop(next);
        assert!(lock_file(&d).try_lock().is_err(), "taken, so it is ours");
        drop(file);
        lock_file(&d).try_lock().unwrap();
    }
}
