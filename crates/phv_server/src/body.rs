//! Response bodies, and the guard that drops connections whose writes stall.

use bytes::Bytes;
use hyper::body::{Body, Frame, SizeHint};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// The most of a body in memory handed to the connection at once. The
/// connection copies what it is given into its own buffer, so a client that
/// stops reading holds this much of it, while the rest stays shared (and
/// counted in the output total) until it is sent.
pub(crate) const FRAME: usize = 64 << 10;

/// A response body: in memory, or read from a file as it is sent (static files
/// and `response()->file()`), so large files never sit in memory whole.
pub enum RespBody {
    Full(Option<Bytes>),
    File {
        file: tokio::fs::File,
        left: u64,
        buf: Box<[u8]>,
    },
    /// Chunks sent as they come (Server-Sent Events), until the sender is
    /// dropped, or until the stream is cut (`Feed::cut`).
    Stream(Arc<Feed>),
    /// A page's output sent while it runs (`response()->flush()`). When the
    /// sender is dropped the body ends, or fails if `aborted` was set first
    /// (the page failed or stopped): the client sees a cut response, not a
    /// complete one. Each chunk is handed over in slices, as `Full` is.
    Chunks {
        rx: tokio::sync::mpsc::Receiver<Bytes>,
        aborted: Arc<std::sync::atomic::AtomicBool>,
        /// What is left of the chunk being sent.
        rest: Bytes,
        progress: Arc<Progress>,
    },
}

/// What an event stream has handed over and its connection has not taken:
/// the chunks waiting in the channel, and the rest of the one being sent,
/// handed to the connection a frame at a time. Shared with the stream, so
/// that cutting it frees them at once, without the connection: over HTTP/2
/// one connection carries other visitors' requests (found by the 22nd
/// assessment, A-5: behind a proxy speaking h2c, one visitor's unread event
/// stream dropped the connection, and every request on it). The connection
/// keeps at most the frame it took; the body fails at its next poll, which
/// resets the stream.
pub struct Feed {
    inner: Mutex<FeedInner>,
}

struct FeedInner {
    rx: Option<tokio::sync::mpsc::Receiver<Bytes>>,
    rest: Bytes,
    cut: bool,
    /// The connection's waker, to tell it of a cut while it waits for a chunk.
    waker: Option<std::task::Waker>,
}

impl Feed {
    pub fn new(rx: tokio::sync::mpsc::Receiver<Bytes>) -> Arc<Feed> {
        Arc::new(Feed { inner: Mutex::new(FeedInner { rx: Some(rx), rest: Bytes::new(), cut: false, waker: None }) })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FeedInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Drops what the stream holds here (its count goes with it), and makes
    /// the body fail when the connection asks for more.
    pub fn cut(&self) {
        let (rx, rest, waker) = {
            let mut f = self.lock();
            f.cut = true;
            (f.rx.take(), std::mem::take(&mut f.rest), f.waker.take())
        };
        drop((rx, rest));
        if let Some(w) = waker {
            w.wake();
        }
    }

    fn poll_frame(&self, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        let mut f = self.lock();
        if f.cut {
            return Poll::Ready(Some(Err(io::Error::new(io::ErrorKind::Interrupted, "the event stream was cut"))));
        }
        while f.rest.is_empty() {
            let Some(rx) = f.rx.as_mut() else { return Poll::Ready(None) };
            match rx.poll_recv(cx) {
                Poll::Ready(Some(b)) => f.rest = b,
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => {
                    f.waker = Some(cx.waker().clone());
                    return Poll::Pending;
                }
            }
        }
        // Events come in pieces of at most a frame, each counted until the
        // connection drops it (`counted_twice_within`).
        let n = f.rest.len().min(FRAME);
        Poll::Ready(Some(Ok(Frame::data(f.rest.split_to(n)))))
    }
}

/// When the connection last asked a streamed body for more (it had sent what
/// it had): a page waits for a client that keeps doing so, not for one that
/// stopped reading.
pub struct Progress {
    start: Instant,
    /// Milliseconds after `start`.
    at: std::sync::atomic::AtomicU64,
}

impl Progress {
    pub fn new() -> Arc<Progress> {
        Arc::new(Progress { start: Instant::now(), at: std::sync::atomic::AtomicU64::new(0) })
    }

    fn mark(&self) {
        self.at.store(self.start.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    /// The last time the connection asked for more.
    pub fn last(&self) -> Instant {
        self.start + Duration::from_millis(self.at.load(Ordering::Relaxed))
    }
}

impl RespBody {
    /// The body of a page that sends its output while it runs.
    pub fn chunks(
        rx: tokio::sync::mpsc::Receiver<Bytes>,
        aborted: Arc<std::sync::atomic::AtomicBool>,
        progress: Arc<Progress>,
    ) -> RespBody {
        RespBody::Chunks { rx, aborted, rest: Bytes::new(), progress }
    }
}

/// Output counted in a server-wide total until the last copy of its bytes is
/// dropped, that is, once the connection has written them (or is gone).
struct Counted {
    data: Vec<u8>,
    total: Arc<AtomicUsize>,
}

impl AsRef<[u8]> for Counted {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.total.fetch_sub(self.data.len(), Ordering::Relaxed);
    }
}

/// What one event stream holds unsent, and since when it has held any: a
/// client that reads keeps getting back to nothing held.
pub struct Held {
    state: Mutex<HeldState>,
}

struct HeldState {
    bytes: usize,
    since: Instant,
    /// Raised by `release`: pieces made before it are no longer counted.
    generation: u64,
}

impl Held {
    pub fn new() -> Arc<Held> {
        Arc::new(Held { state: Mutex::new(HeldState { bytes: 0, since: Instant::now(), generation: 0 }) })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HeldState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Counts `n` more bytes; the generation the piece belongs to.
    fn add(&self, n: usize) -> u64 {
        let mut s = self.lock();
        if s.bytes == 0 {
            s.since = Instant::now();
        }
        s.bytes += n;
        s.generation
    }

    /// A piece of `n` bytes is gone: counted no more, here and in `server`,
    /// unless `release` already let it go.
    fn sub(&self, n: usize, generation: u64, server: &AtomicUsize) {
        let mut s = self.lock();
        if s.generation == generation {
            s.bytes = s.bytes.saturating_sub(n);
            server.fetch_sub(n, Ordering::Relaxed);
        }
    }

    /// Stops counting what the stream still holds, here and in `server`:
    /// called when the stream is cut, after what waited in its body was
    /// dropped, for the pieces its connection holds. An HTTP/2 stream given no
    /// window keeps them until it ends, and they must not keep the events'
    /// budget full meanwhile (found by the tests of the 22nd assessment's
    /// fixes); there are at most a few of a frame each.
    pub fn release(&self, server: &AtomicUsize) {
        let mut s = self.lock();
        server.fetch_sub(s.bytes, Ordering::Relaxed);
        s.bytes = 0;
        s.generation += 1;
    }

    pub fn bytes(&self) -> usize {
        self.lock().bytes
    }

    /// How long it has held output without getting back to nothing (`None`
    /// while it holds nothing).
    pub fn held_for(&self) -> Option<Duration> {
        let s = self.lock();
        (s.bytes > 0).then(|| s.since.elapsed())
    }
}

/// Output counted in the server's total and in one stream's until its last
/// copy is dropped.
struct CountedTwice {
    data: Vec<u8>,
    server: Arc<AtomicUsize>,
    held: Arc<Held>,
    generation: u64,
}

impl AsRef<[u8]> for CountedTwice {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl Drop for CountedTwice {
    fn drop(&mut self) {
        self.held.sub(self.data.len(), self.generation, &self.server);
    }
}

/// `data` counted in both `server` and `held` until it has been sent, unless
/// that would take `server` past `cap`: then nothing is counted and `data` is
/// given back. The size is added before it is compared, so callers at once
/// pass `cap` by none. It comes in pieces of at most `FRAME` bytes, each
/// counted until it is dropped: a connection holds a piece at a time, so a
/// cut stream frees the rest at once while what the connection holds stays
/// counted (an HTTP/2 stream given no window keeps it until the stream ends).
pub fn counted_twice_within(
    data: Vec<u8>,
    server: &Arc<AtomicUsize>,
    held: &Arc<Held>,
    cap: usize,
) -> Result<Vec<Bytes>, Vec<u8>> {
    let len = data.len();
    if server.fetch_add(len, Ordering::Relaxed) + len > cap {
        server.fetch_sub(len, Ordering::Relaxed);
        return Err(data);
    }
    let generation = held.add(len);
    let piece = |data: Vec<u8>| {
        Bytes::from_owner(CountedTwice { data, server: server.clone(), held: held.clone(), generation })
    };
    if len <= FRAME {
        return Ok(vec![piece(data)]);
    }
    Ok(data.chunks(FRAME).map(|c| piece(c.to_vec())).collect())
}

/// `data` as bytes whose size counts in `total` until the last copy (or
/// slice) of them is dropped.
pub fn counted_bytes(data: Vec<u8>, total: &Arc<AtomicUsize>) -> Bytes {
    total.fetch_add(data.len(), Ordering::Relaxed);
    Bytes::from_owner(Counted { data, total: total.clone() })
}

impl RespBody {
    pub fn full(bytes: impl Into<Bytes>) -> RespBody {
        RespBody::Full(Some(bytes.into()))
    }

    /// A body whose size counts in `total` until it has been sent.
    pub fn counted(data: Vec<u8>, total: &Arc<AtomicUsize>) -> RespBody {
        RespBody::full(counted_bytes(data, total))
    }

    /// The bytes of a body held in memory (taken out of it), to replace them.
    pub fn take_bytes(&mut self) -> Option<Bytes> {
        match self {
            RespBody::Full(b) => b.take(),
            RespBody::File { .. } | RespBody::Stream(_) | RespBody::Chunks { .. } => None,
        }
    }

    pub fn file(file: tokio::fs::File, len: u64) -> RespBody {
        // 16 KB: an HTTP/2 connection may send several files at once.
        RespBody::File { file, left: len, buf: vec![0u8; 16 << 10].into_boxed_slice() }
    }
}

impl Body for RespBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        match &mut *self {
            RespBody::Full(b) => {
                let Some(rest) = b.as_mut().filter(|b| !b.is_empty()) else {
                    *b = None;
                    return Poll::Ready(None);
                };
                // A slice keeps the whole body (and its count) alive until it is sent.
                let part = rest.split_to(rest.len().min(FRAME));
                if rest.is_empty() {
                    *b = None;
                }
                Poll::Ready(Some(Ok(Frame::data(part))))
            }
            RespBody::File { file, left, buf } => {
                if *left == 0 {
                    return Poll::Ready(None);
                }
                let want = buf.len().min(*left as usize);
                let mut rb = ReadBuf::new(&mut buf[..want]);
                match Pin::new(file).poll_read(cx, &mut rb) {
                    Poll::Ready(Ok(())) => {
                        let n = rb.filled().len();
                        if n == 0 {
                            // The file got shorter after its length was sent.
                            return Poll::Ready(Some(Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "file truncated",
                            ))));
                        }
                        *left -= n as u64;
                        Poll::Ready(Some(Ok(Frame::data(Bytes::copy_from_slice(rb.filled())))))
                    }
                    Poll::Ready(Err(e)) => Poll::Ready(Some(Err(e))),
                    Poll::Pending => Poll::Pending,
                }
            }
            RespBody::Stream(feed) => feed.poll_frame(cx),
            RespBody::Chunks { rx, aborted, rest, progress } => {
                progress.mark();
                while rest.is_empty() {
                    match rx.poll_recv(cx) {
                        Poll::Ready(Some(b)) => *rest = b,
                        Poll::Ready(None) if aborted.load(Ordering::Acquire) => {
                            return Poll::Ready(Some(Err(io::Error::new(
                                io::ErrorKind::Interrupted,
                                "the page stopped",
                            ))))
                        }
                        Poll::Ready(None) => return Poll::Ready(None),
                        Poll::Pending => return Poll::Pending,
                    }
                }
                // Slices of at most `FRAME`, so the chunk stays counted (in the output
                // total) until it is written, not handed whole to the connection and
                // the system's buffers (found by the 1.2 audit).
                let part = rest.split_to(rest.len().min(FRAME));
                Poll::Ready(Some(Ok(Frame::data(part))))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            RespBody::Full(b) => b.as_ref().is_none_or(|b| b.is_empty()),
            RespBody::File { left, .. } => *left == 0,
            RespBody::Stream(_) | RespBody::Chunks { .. } => false,
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            RespBody::Full(b) => SizeHint::with_exact(b.as_ref().map_or(0, |b| b.len() as u64)),
            RespBody::File { left, .. } => SizeHint::with_exact(*left),
            RespBody::Stream(_) | RespBody::Chunks { .. } => SizeHint::default(),
        }
    }
}

/// A connection whose writes fail when no progress is made for `limit`: a
/// client that stops reading cannot hold a connection (and its response) forever.
pub struct StallGuard<S> {
    inner: S,
    limit: Duration,
    timer: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<S> StallGuard<S> {
    pub fn new(inner: S, limit: Duration) -> StallGuard<S> {
        StallGuard { inner, limit, timer: None }
    }

    /// Called when a write must wait: true once it has waited `limit`.
    fn stalled(&mut self, cx: &mut Context<'_>) -> bool {
        let limit = self.limit;
        let timer = self.timer.get_or_insert_with(|| Box::pin(tokio::time::sleep(limit)));
        timer.as_mut().poll(cx).is_ready()
    }
}

fn stall_error() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "the client stopped reading")
}

impl<S: AsyncRead + Unpin> AsyncRead for StallGuard<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for StallGuard<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        match Pin::new(&mut this.inner).poll_write(cx, data) {
            Poll::Pending if this.stalled(cx) => Poll::Ready(Err(stall_error())),
            Poll::Pending => Poll::Pending,
            ready => {
                this.timer = None;
                ready
            }
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        match Pin::new(&mut this.inner).poll_flush(cx) {
            Poll::Pending if this.stalled(cx) => Poll::Ready(Err(stall_error())),
            Poll::Pending => Poll::Pending,
            ready => {
                this.timer = None;
                ready
            }
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    // Vectored writes let the connection queue the body's slices instead of
    // copying them, so the shared bytes stay counted until they are written.
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        match Pin::new(&mut this.inner).poll_write_vectored(cx, bufs) {
            Poll::Pending if this.stalled(cx) => Poll::Ready(Err(stall_error())),
            Poll::Pending => Poll::Pending,
            ready => {
                this.timer = None;
                ready
            }
        }
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A body in memory is handed over in slices of at most 64 KB, each keeping
    /// the whole body counted until the last one is dropped.
    #[test]
    fn bodies_are_sent_in_counted_slices() {
        use std::task::Waker;
        let total = Arc::new(AtomicUsize::new(0));
        let mut body = RespBody::counted(vec![b'x'; 200_000], &total);
        let mut cx = Context::from_waker(Waker::noop());
        let mut parts = Vec::new();
        while let Poll::Ready(Some(Ok(f))) = Pin::new(&mut body).poll_frame(&mut cx) {
            parts.push(f.into_data().unwrap());
        }
        assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), [65536, 65536, 65536, 3392]);
        drop(body);
        assert_eq!(total.load(Ordering::Relaxed), 200_000);
        parts.truncate(1);
        assert_eq!(total.load(Ordering::Relaxed), 200_000);
        parts.clear();
        assert_eq!(total.load(Ordering::Relaxed), 0);
    }

    /// A streamed page's chunks are handed over in slices too, and each chunk
    /// stays counted until its last slice is dropped (found by the 1.2 audit:
    /// they were handed over whole, so the system's buffers took them uncounted).
    #[test]
    fn streamed_chunks_are_sent_in_counted_slices() {
        use std::task::Waker;
        let total = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        let progress = Progress::new();
        let mut body = RespBody::chunks(rx, Default::default(), progress.clone());
        tx.try_send(counted_bytes(vec![b'x'; 150_000], &total)).unwrap();
        tx.try_send(counted_bytes(vec![b'y'; 10], &total)).unwrap();
        drop(tx);
        let mut cx = Context::from_waker(Waker::noop());
        let mut parts = Vec::new();
        while let Poll::Ready(Some(Ok(f))) = Pin::new(&mut body).poll_frame(&mut cx) {
            parts.push(f.into_data().unwrap());
        }
        assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), [65536, 65536, 18928, 10]);
        assert_eq!(total.load(Ordering::Relaxed), 150_010);
        parts.remove(0);
        parts.remove(0);
        assert_eq!(total.load(Ordering::Relaxed), 150_010);
        parts.remove(0);
        assert_eq!(total.load(Ordering::Relaxed), 10);
        assert!(progress.last().elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn counted_output_is_released_with_its_last_copy() {
        let total = Arc::new(AtomicUsize::new(0));
        let mut body = RespBody::counted(vec![b'x'; 1000], &total);
        assert_eq!(total.load(Ordering::Relaxed), 1000);
        let RespBody::Full(bytes) = &mut body else { panic!("not in memory") };
        let sent = bytes.take().unwrap();
        drop(body);
        // The connection still holds the bytes it has not written yet.
        assert_eq!(total.load(Ordering::Relaxed), 1000);
        let part = sent.slice(500..);
        drop(sent);
        assert_eq!(total.load(Ordering::Relaxed), 1000);
        drop(part);
        assert_eq!(total.load(Ordering::Relaxed), 0);
    }
}
