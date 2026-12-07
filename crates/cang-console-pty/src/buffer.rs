//! One direction's byte queue: appended at the back, consumed from the front by a
//! cursor, compacted only when the consumed prefix is worth copying.
//!
//! Both halves of the console-port transport queue bytes this way - the worker's
//! relay (client <-> port) and the guest's port (frames <-> the device node) - so
//! the invariant lives in one place: `as_slice` is the bytes not yet consumed, and
//! that is all it ever returns.
//!
//! The shape it replaces is `Vec::drain(..n)`, which shifts everything still queued
//! on every hand-over, so its cost grows exactly when a backlog exists. A console
//! port accepts at most 32 KiB per write (`virtio_console.c:858`), so forwarding one
//! 256 KiB frame out of the queue copied 224 KiB, then 192 KiB, then 160 KiB, and so
//! on - about 900 KiB of memmove per frame, and nothing at all for a keystroke.
//! Interactively that is invisible; under the burst a multiplexer of TUI apps
//! presents, it is the only cost on this path that scales with the burst.

use std::io::Write;

#[derive(Default)]
pub(crate) struct ByteQueue {
    pub(crate) buf: Vec<u8>,
    /// Bytes at the front already handed to the far side.
    pub(crate) off: usize,
}

/// Compact once the consumed prefix reaches this many bytes: below it, a copy would
/// cost more than the space it reclaims.
const COMPACT_AT: usize = 64 * 1024;

impl ByteQueue {
    pub(crate) fn len(&self) -> usize {
        self.buf.len() - self.off
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How much may still be appended under `limit`.
    pub(crate) fn room(&self, limit: usize) -> usize {
        limit.saturating_sub(self.len())
    }

    pub(crate) fn push(&mut self, data: &[u8]) {
        // An append must land *after* the bytes still pending, and the free space in
        // this queue is the consumed *prefix* at the front - so appending into it
        // would put new bytes ahead of unconsumed ones. (An earlier version tried
        // exactly that: it wrote the new bytes over the tail of the pending region and
        // reduced `off`, which reads back as the old bytes repeated where the new ones
        // should be. Its test could not see it because the consumed and the pending
        // bytes were the same byte.) The append below is therefore the only shape that
        // preserves order, and [`COMPACT_AT`] is what bounds the waste: at most that
        // many consumed bytes sit in front of the pending ones, and consuming the
        // whole queue resets both.
        if self.off >= COMPACT_AT {
            self.compact();
        }
        self.buf.extend_from_slice(data);
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.buf[self.off..]
    }

    pub(crate) fn consumed(&mut self, n: usize) {
        self.off += n;
        if self.off >= self.buf.len() {
            self.buf.clear();
            self.off = 0;
        } else if self.off >= COMPACT_AT {
            self.compact();
        }
    }

    pub(crate) fn clear(&mut self) {
        self.buf.clear();
        self.off = 0;
    }

    fn compact(&mut self) {
        self.buf.drain(..self.off);
        self.off = 0;
    }
}

/// Appending is the whole of a write: the queue is already a buffer, so encoding a
/// frame straight into it costs one copy instead of a temporary `Vec` and a copy.
impl Write for ByteQueue {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.push(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_consumes_without_copying_the_queue_behind_it() {
        let mut queue = ByteQueue::default();
        queue.push(&[b'a'; 4096]);
        queue.consumed(1024);
        assert_eq!(queue.len(), 3072);
        assert_eq!(queue.as_slice().len(), 3072);
        // Room is measured against what is still pending, not against the bytes
        // already handed over: the cursor makes the front cheap, the limit still
        // counts only unconsumed bytes.
        assert_eq!(queue.room(3072), 0);
        assert_eq!(queue.room(3072 + 1024), 1024);
    }

    /// Bytes appended while an earlier frame is still partly unconsumed come *after*
    /// what is already pending. This is the invariant an in-place prefix reuse broke:
    /// a keystroke arriving mid-burst was written over the tail of the burst, so the
    /// far side saw the earlier bytes again where the keystroke's should have been.
    #[test]
    fn an_append_lands_after_the_bytes_still_pending() {
        let mut queue = ByteQueue::default();
        queue.push(&[1u8; 4096]);
        queue.consumed(2048); // half handed over, half still pending
        queue.push(&[2u8; 512]);
        let pending = queue.as_slice();
        assert_eq!(pending.len(), 2048 + 512);
        assert_eq!(&pending[..2048], &[1u8; 2048], "the pending bytes first");
        assert_eq!(&pending[2048..], &[2u8; 512], "the new bytes last");
        assert_eq!(queue.len(), pending.len());
    }

    /// Consuming everything starts the queue over, which is what keeps the tolerated
    /// consumed prefix from accumulating across a session.
    #[test]
    fn a_fully_consumed_queue_releases_its_buffer() {
        let mut queue = ByteQueue::default();
        queue.push(&[b'a'; 4096]);
        queue.consumed(4096);
        assert_eq!(queue.buf.len(), 0);
        queue.push(&[b'b'; 64]);
        assert_eq!(queue.as_slice().len(), 64);
        assert_eq!(queue.as_slice(), &[b'b'; 64]);
    }

    #[test]
    fn consuming_everything_starts_the_queue_over() {
        let mut queue = ByteQueue::default();
        queue.push(&[b'a'; 4096]);
        queue.consumed(4096);
        assert!(queue.is_empty());
        assert_eq!(queue.buf.len(), 0, "an empty queue holds no allocation");
    }

    /// Encoding straight into the queue is what removes a temporary `Vec` and a
    /// full-payload copy per frame from the guest's output path.
    #[test]
    fn the_protocol_can_encode_straight_into_the_queue() {
        let mut queue = ByteQueue::default();
        cang_attach_protocol::write_frame(
            &mut queue,
            &cang_attach_protocol::Frame::Data(b"hi".to_vec()),
        )
        .expect("encode into the queue");
        assert_eq!(
            queue.as_slice(),
            b"\x03\x00\x00\x00\x02hi",
            "tag, big-endian length, payload"
        );
    }
}
