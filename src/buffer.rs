use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// A single encoded media chunk with its caller-supplied capture timestamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub data: Vec<u8>,
    pub captured_at: Instant,
}

/// Deterministic in-memory ring buffer bounded by time window and total byte cap.
#[derive(Debug)]
pub struct ClipBuffer {
    max_duration: Duration,
    max_bytes: usize,
    chunks: VecDeque<Chunk>,
    total_bytes: usize,
}

impl ClipBuffer {
    /// Creates an empty ring buffer bounded by `max_duration` and `max_bytes`.
    pub fn new(max_duration: Duration, max_bytes: usize) -> Self {
        Self {
            max_duration,
            max_bytes,
            chunks: VecDeque::new(),
            total_bytes: 0,
        }
    }

    /// Appends a chunk and enforces time-window and byte-cap eviction.
    ///
    /// Empty chunks are ignored as a no-op. Chunks strictly older than
    /// `max_duration` relative to `chunk.captured_at` (using saturating
    /// subtraction for non-monotonic timestamps) are evicted first, followed by
    /// oldest-first byte-cap eviction so `total_bytes() <= max_bytes` always
    /// holds (even for an oversized single chunk).
    pub fn push(&mut self, chunk: Chunk) {
        if chunk.data.is_empty() {
            return;
        }

        let now = chunk.captured_at;
        self.total_bytes += chunk.data.len();
        self.chunks.push_back(chunk);

        while self.chunks.front().is_some_and(|front| {
            now.saturating_duration_since(front.captured_at) > self.max_duration
        }) {
            self.evict_front();
        }

        while self.total_bytes > self.max_bytes {
            if !self.evict_front() {
                break;
            }
        }
    }

    /// Returns a contiguous FIFO copy of all buffered chunks without draining.
    pub fn snapshot(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.total_bytes);
        for chunk in &self.chunks {
            bytes.extend_from_slice(&chunk.data);
        }
        bytes
    }

    /// Returns the total number of buffered bytes in O(1) time.
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Returns the number of chunks currently stored in the buffer.
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Returns `true` if the buffer contains no chunks.
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    fn evict_front(&mut self) -> bool {
        let Some(evicted) = self.chunks.pop_front() else {
            return false;
        };
        self.total_bytes -= evicted.data.len();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(bytes: &[u8], captured_at: Instant) -> Chunk {
        Chunk {
            data: bytes.to_vec(),
            captured_at,
        }
    }

    #[test]
    fn new_buffer_is_empty() {
        let buf = ClipBuffer::new(Duration::from_secs(30), 1024);

        assert!(buf.is_empty());
        assert_eq!(buf.chunk_count(), 0);
        assert_eq!(buf.total_bytes(), 0);
        assert!(buf.snapshot().is_empty());
    }

    #[test]
    fn push_and_snapshot_preserves_fifo_order() {
        let t0 = Instant::now();
        let mut buf = ClipBuffer::new(Duration::from_secs(30), 1024);

        buf.push(chunk(&[1, 2], t0));
        buf.push(chunk(&[3, 4, 5], t0 + Duration::from_secs(1)));
        buf.push(chunk(&[6], t0 + Duration::from_secs(2)));

        assert!(!buf.is_empty());
        assert_eq!(buf.chunk_count(), 3);
        assert_eq!(buf.total_bytes(), 6);
        assert_eq!(buf.snapshot(), vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn ignores_empty_chunk() {
        let t0 = Instant::now();
        let mut buf = ClipBuffer::new(Duration::from_secs(5), 1024);

        buf.push(chunk(&[], t0));
        assert!(buf.is_empty());
        assert_eq!(buf.chunk_count(), 0);
        assert_eq!(buf.total_bytes(), 0);

        buf.push(chunk(b"abc", t0));
        // Even with a timestamp far beyond max_duration, an empty chunk is a no-op.
        buf.push(chunk(&[], t0 + Duration::from_secs(60)));

        assert_eq!(buf.chunk_count(), 1);
        assert_eq!(buf.total_bytes(), 3);
        assert_eq!(buf.snapshot(), b"abc");
    }

    #[test]
    fn evicts_chunks_older_than_max_duration() {
        let t0 = Instant::now();
        let mut buf = ClipBuffer::new(Duration::from_secs(10), 1024);

        buf.push(chunk(b"aa", t0));
        buf.push(chunk(b"bb", t0 + Duration::from_secs(2)));
        buf.push(chunk(b"cc", t0 + Duration::from_secs(6)));
        // Expires both "aa" (age 13s) and "bb" (age 11s) in a single push.
        buf.push(chunk(b"dd", t0 + Duration::from_secs(13)));

        assert_eq!(buf.chunk_count(), 2);
        assert_eq!(buf.total_bytes(), 4);
        assert_eq!(buf.snapshot(), b"ccdd");
    }

    #[test]
    fn keeps_chunk_at_exact_max_duration_boundary() {
        let t0 = Instant::now();
        let mut buf = ClipBuffer::new(Duration::from_secs(10), 1024);

        buf.push(chunk(b"old", t0));
        buf.push(chunk(b"now", t0 + Duration::from_secs(10)));

        assert_eq!(buf.chunk_count(), 2);
        assert_eq!(buf.total_bytes(), 6);
        assert_eq!(buf.snapshot(), b"oldnow");

        // Strictly greater than max_duration evicts the oldest chunk.
        buf.push(chunk(
            b"!",
            t0 + Duration::from_secs(10) + Duration::from_nanos(1),
        ));

        assert_eq!(buf.chunk_count(), 2);
        assert_eq!(buf.total_bytes(), 4);
        assert_eq!(buf.snapshot(), b"now!");
    }

    #[test]
    fn evicts_oldest_chunks_when_exceeding_max_bytes() {
        let t0 = Instant::now();
        let mut buf = ClipBuffer::new(Duration::from_secs(30), 5);

        buf.push(chunk(b"aa", t0));
        buf.push(chunk(b"bbb", t0 + Duration::from_secs(1)));
        assert_eq!(buf.total_bytes(), 5);

        buf.push(chunk(b"cc", t0 + Duration::from_secs(2)));
        assert_eq!(buf.chunk_count(), 2);
        assert_eq!(buf.total_bytes(), 5);
        assert_eq!(buf.snapshot(), b"bbbcc");

        buf.push(chunk(b"dddd", t0 + Duration::from_secs(3)));
        assert_eq!(buf.chunk_count(), 1);
        assert_eq!(buf.total_bytes(), 4);
        assert_eq!(buf.snapshot(), b"dddd");
    }

    #[test]
    fn total_bytes_matches_sum_after_mixed_evictions() {
        let t0 = Instant::now();
        let mut buf = ClipBuffer::new(Duration::from_secs(10), 6);

        buf.push(chunk(b"aa", t0));
        buf.push(chunk(b"bbb", t0 + Duration::from_secs(6)));
        assert_eq!(buf.total_bytes(), buf.snapshot().len());

        // Time-evicts "aa" (age 12s > 10s), fits under byte cap (3 + 2 = 5 <= 6).
        buf.push(chunk(b"cc", t0 + Duration::from_secs(12)));
        assert_eq!(buf.chunk_count(), 2);
        assert_eq!(buf.total_bytes(), 5);
        assert_eq!(buf.snapshot(), b"bbbcc");
        assert_eq!(buf.total_bytes(), buf.snapshot().len());

        // Keeps "bbb" by time (age 9s <= 10s), then byte-evicts "bbb" (3 + 2 + 3 = 8 > 6).
        buf.push(chunk(b"ddd", t0 + Duration::from_secs(15)));
        assert_eq!(buf.chunk_count(), 2);
        assert_eq!(buf.total_bytes(), 5);
        assert_eq!(buf.snapshot(), b"ccddd");
        assert_eq!(buf.total_bytes(), buf.snapshot().len());

        // Time-evicts "cc" (age 11s > 10s), then byte-evicts "ddd" (3 + 4 = 7 > 6).
        buf.push(chunk(b"eeee", t0 + Duration::from_secs(23)));
        assert_eq!(buf.chunk_count(), 1);
        assert_eq!(buf.total_bytes(), 4);
        assert_eq!(buf.snapshot(), b"eeee");
        assert_eq!(buf.total_bytes(), buf.snapshot().len());
    }

    #[test]
    fn oversized_single_chunk_preserves_max_bytes_invariant() {
        let t0 = Instant::now();
        let max_bytes = 4;
        let mut buf = ClipBuffer::new(Duration::from_secs(30), max_bytes);

        buf.push(chunk(b"abc", t0));
        assert_eq!(buf.total_bytes(), 3);

        buf.push(chunk(b"12345", t0 + Duration::from_secs(1)));

        assert!(buf.is_empty());
        assert_eq!(buf.chunk_count(), 0);
        assert_eq!(buf.total_bytes(), 0);
        assert!(buf.total_bytes() <= max_bytes);
        assert!(buf.snapshot().is_empty());

        // Buffer stays usable after an oversized chunk clears it.
        buf.push(chunk(b"ok", t0 + Duration::from_secs(2)));
        assert_eq!(buf.chunk_count(), 1);
        assert_eq!(buf.total_bytes(), 2);
        assert_eq!(buf.snapshot(), b"ok");
    }

    #[test]
    fn snapshot_does_not_drain_buffer() {
        let t0 = Instant::now();
        let mut buf = ClipBuffer::new(Duration::from_secs(30), 1024);

        buf.push(chunk(b"hello", t0));
        buf.push(chunk(b"world", t0 + Duration::from_secs(1)));

        let first = buf.snapshot();
        let second = buf.snapshot();

        assert_eq!(first, b"helloworld");
        assert_eq!(second, b"helloworld");
        assert!(!buf.is_empty());
        assert_eq!(buf.chunk_count(), 2);
        assert_eq!(buf.total_bytes(), 10);
    }

    #[test]
    fn non_monotonic_timestamp_does_not_panic() {
        let t0 = Instant::now();
        let mut buf = ClipBuffer::new(Duration::from_secs(10), 1024);

        buf.push(chunk(b"first", t0 + Duration::from_secs(10)));
        buf.push(chunk(b"earlier", t0 + Duration::from_secs(5)));

        assert_eq!(buf.chunk_count(), 2);
        assert_eq!(buf.total_bytes(), 12);
        assert_eq!(buf.snapshot(), b"firstearlier");
    }
}
