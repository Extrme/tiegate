//! What can be made to go wrong.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::watch;

/// What goes wrong on every connection until it is changed. Requests are
/// counted on each connection on its own.
#[derive(Debug, Clone, Default)]
pub struct Faults {
    /// A connection is closed as soon as it is there.
    pub refuse: bool,
    /// A connection is cut at the request after this many.
    pub cut_after: Option<usize>,
    /// Requests past this many stay without an answer.
    pub silent_after: Option<usize>,
    /// Every answer comes this much later.
    pub delay: Duration,
    /// Every report is sent this many more times.
    pub repeats: usize,
}

/// A stream that damages the next bytes written after it is told to: all from
/// a given place on are inverted.
pub(crate) struct Wire<S> {
    stream: S,
    damage: watch::Receiver<usize>,
}

impl<S> Wire<S> {
    pub(crate) fn new(stream: S, damage: watch::Receiver<usize>) -> Self {
        Self { stream, damage }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Wire<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buffer)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Wire<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        if !self.damage.has_changed().unwrap_or(false) {
            return Pin::new(&mut self.stream).poll_write(cx, buffer);
        }
        let from = *self.damage.borrow();
        let mut broken = buffer.to_vec();
        for byte in broken.iter_mut().skip(from) {
            *byte = !*byte;
        }
        let written = Pin::new(&mut self.stream).poll_write(cx, &broken);
        if written.is_ready() {
            self.damage.mark_unchanged();
        }
        written
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}
