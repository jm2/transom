// SPDX-License-Identifier: Apache-2.0
//! Windows: the connection to the helper as two pipes, one each way (ADR 0010), with
//! what the protocol's code uses of a Unix socket: reads, writes, `try_clone` and
//! `shutdown`.
//!
//! Shutting down a socket ends a read or write that another thread is blocked in; with
//! a pipe, nothing does: closing the handle waits for the blocked call (or worse, if
//! the handle's value is reused). So each end keeps a list of the threads in a read or
//! write on it. `shutdown` marks the end closed, then cancels those threads'
//! synchronous I/O (`CancelSynchronousIo`) until none is left, and only then closes the
//! handle. A cancel can arrive before the thread has entered its read, and be lost:
//! hence the loop. It cancels only threads that are on the list while it holds the
//! list, and a thread is on it only around its own read or write here, so no other I/O
//! of theirs is cancelled. After a shutdown, a read returns end-of-file and a write
//! fails with `BrokenPipe`, as on a socket.

use std::fs::File;
use std::io::{self, IoSlice, Read, Write};
use std::net::Shutdown;
use std::os::windows::io::OwnedHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use transom_view_win32::sandbox::{self, IoThread};

/// How large a pipe's buffer is: about a Unix socket's.
pub(crate) const BUFFER: u32 = 256 * 1024;
/// How long a shutdown waits for the threads in a read or write to leave it.
const LEAVE: Duration = Duration::from_secs(2);

thread_local! {
    /// The calling thread, for [`End::busy`].
    static THIS_THREAD: Option<Arc<IoThread>> = IoThread::current().ok().map(Arc::new);
}

/// One end: a pipe's read or write handle.
#[derive(Debug, Default)]
struct End {
    /// The handle, until the end is shut down. A read or write holds it shared.
    pipe: RwLock<Option<File>>,
    closed: AtomicBool,
    /// The threads in a read or write on it.
    busy: Mutex<Vec<Arc<IoThread>>>,
}

impl End {
    fn new(pipe: OwnedHandle) -> Self {
        Self {
            pipe: RwLock::new(Some(File::from(pipe))),
            ..Self::default()
        }
    }

    fn lock_busy(&self) -> std::sync::MutexGuard<'_, Vec<Arc<IoThread>>> {
        self.busy.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `f` on the pipe, or `closed()` once the end is shut down (before or during).
    fn io<T>(
        &self,
        f: impl FnOnce(&File) -> io::Result<T>,
        closed: impl Fn() -> io::Result<T>,
    ) -> io::Result<T> {
        let me = THIS_THREAD
            .with(Clone::clone)
            .ok_or_else(|| io::Error::other("can't get a handle to this thread"))?;
        self.lock_busy().push(me.clone());
        let r = (|| {
            if self.closed.load(Ordering::SeqCst) {
                return closed();
            }
            let pipe = self.pipe.read().unwrap_or_else(|e| e.into_inner());
            let Some(p) = pipe.as_ref() else {
                return closed();
            };
            match f(p) {
                Err(_) if self.closed.load(Ordering::SeqCst) => closed(),
                r => r,
            }
        })();
        let mut busy = self.lock_busy();
        if let Some(i) = busy.iter().position(|t| Arc::ptr_eq(t, &me)) {
            busy.swap_remove(i);
        }
        r
    }

    /// Mark the end closed, end the reads or writes in progress on it, and close the
    /// handle.
    fn shut(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + LEAVE;
        loop {
            if let Ok(mut pipe) = self.pipe.try_write() {
                pipe.take();
                return;
            }
            for t in self.lock_busy().iter() {
                let _ = t.cancel_io();
            }
            if Instant::now() >= deadline {
                tracing::warn!("a read or write on the helper's pipe didn't end; leaving it open");
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[derive(Debug)]
struct Ends {
    read: End,
    write: End,
}

/// A connection over two pipes: reads from one, writes to the other. Clones share the
/// pipes, as a socket's do.
#[derive(Debug, Clone)]
pub struct Stream(Arc<Ends>);

impl Stream {
    /// A connection that reads from the pipe `read` and writes to `write`.
    pub fn from_pipes(read: OwnedHandle, write: OwnedHandle) -> Self {
        Self(Arc::new(Ends {
            read: End::new(read),
            write: End::new(write),
        }))
    }

    /// Two connected ends, as `UnixStream::pair`.
    pub fn pair() -> io::Result<(Self, Self)> {
        let (a_r, b_w) = sandbox::pipe(BUFFER)?;
        let (b_r, a_w) = sandbox::pipe(BUFFER)?;
        Ok((Self::from_pipes(a_r, a_w), Self::from_pipes(b_r, b_w)))
    }

    /// Another handle to the same connection.
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(self.clone())
    }

    /// Close the read side, the write side, or both, ending a read or write in progress
    /// there. The other end reads end-of-file once every handle to its pipe's write side
    /// is closed (the helper's own copies stay open until it exits).
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        if matches!(how, Shutdown::Read | Shutdown::Both) {
            self.0.read.shut();
        }
        if matches!(how, Shutdown::Write | Shutdown::Both) {
            self.0.write.shut();
        }
        Ok(())
    }
}

impl Read for &Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read.io(
            |mut p| match p.read(buf) {
                // The writer is gone.
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(0),
                r => r,
            },
            || Ok(0),
        )
    }
}

impl Write for &Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write.io(|mut p| p.write(buf), broken)
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        self.0.write.io(|mut p| p.write_vectored(bufs), broken)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self).read(buf)
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self).write(buf)
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        (&*self).write_vectored(bufs)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn broken<T>() -> io::Result<T> {
    Err(io::Error::new(
        io::ErrorKind::BrokenPipe,
        "the connection is shut down",
    ))
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    #[test]
    fn what_one_end_writes_the_other_reads() {
        let (mut a, mut b) = Stream::pair().unwrap();
        a.write_all(b"hello").unwrap();
        let mut buf = [0u8; 5];
        b.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");
        b.write_all(b"back").unwrap();
        drop(b);
        let mut rest = Vec::new();
        a.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"back");
    }

    #[test]
    fn a_shutdown_ends_a_blocked_read() {
        let (a, _b) = Stream::pair().unwrap();
        let reader = a.try_clone().unwrap();
        let t = thread::spawn(move || {
            let mut buf = [0u8; 4];
            (&reader).read(&mut buf)
        });
        thread::sleep(Duration::from_millis(200));
        let started = Instant::now();
        a.shutdown(Shutdown::Read).unwrap();
        assert_eq!(
            t.join().unwrap().unwrap(),
            0,
            "end-of-file after a shutdown"
        );
        assert!(started.elapsed() < LEAVE, "the read ended at once");
    }

    #[test]
    fn a_shutdown_ends_a_blocked_write() {
        let (a, b) = Stream::pair().unwrap();
        let writer = a.try_clone().unwrap();
        let t = thread::spawn(move || {
            // Far more than the pipe holds, with nobody reading.
            (&writer).write_all(&vec![0u8; BUFFER as usize * 8])
        });
        thread::sleep(Duration::from_millis(200));
        a.shutdown(Shutdown::Write).unwrap();
        let err = t.join().unwrap().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "{err}");
        drop(b);
    }

    #[test]
    fn the_other_end_reads_end_of_file_after_a_shutdown() {
        let (a, mut b) = Stream::pair().unwrap();
        a.shutdown(Shutdown::Write).unwrap();
        let mut rest = Vec::new();
        assert_eq!(b.read_to_end(&mut rest).unwrap(), 0);
        let err = (&a).write(b"x").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }
}
