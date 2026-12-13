//! Bounded stream capture with head+tail retention and line/byte accounting.
//!
//! Both terminal streams and registry output logs are captured here. Memory use is bounded by
//! the configured cap *while reading*: bytes past the head window displace older tail bytes,
//! and no full copy of the stream is ever kept. The rendered string inserts an explicit
//! truncation marker between the head and tail so a consumer can never mistake a capped result
//! for a complete one.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

/// Default per-stream cap used by [`crate::terminal::TerminalSpec::new`].
pub const DEFAULT_OUTPUT_LIMIT_BYTES: usize = 64 * 1024;

/// Accounting for one captured stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamStats {
    /// Bytes seen on the stream, including bytes omitted from retention.
    pub total_bytes: u64,
    /// Complete lines plus a final unterminated line. An empty stream has zero lines.
    pub lines: u64,
    /// Bytes currently retained (head + tail).
    pub retained_bytes: usize,
    /// True when `total_bytes` exceeded the cap and retained bytes omit the middle.
    pub truncated: bool,
    /// Bytes that appear in neither the head nor the tail.
    pub omitted_bytes: u64,
}

/// Bounded head+tail capture for one byte stream.
#[derive(Debug)]
pub struct BoundedCapture {
    limit: usize,
    head_cap: usize,
    tail_cap: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total_bytes: u64,
    newlines: u64,
    last_byte: Option<u8>,
}

impl BoundedCapture {
    /// Create a capture retaining at most `limit` bytes (minimum 1).
    pub fn new(limit: usize) -> Self {
        let limit = limit.max(1);
        // Half the window for each end keeps output from both the beginning and the end.
        let head_cap = limit / 2 + limit % 2;
        let tail_cap = limit - head_cap;
        Self {
            limit,
            head_cap,
            tail_cap,
            head: Vec::with_capacity(head_cap.min(8 * 1024)),
            tail: VecDeque::with_capacity(tail_cap.min(8 * 1024)),
            total_bytes: 0,
            newlines: 0,
            last_byte: None,
        }
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Account and retain a chunk without ever buffering beyond the cap.
    pub fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(chunk.len() as u64);
        self.newlines = self
            .newlines
            .saturating_add(chunk.iter().filter(|byte| **byte == b'\n').count() as u64);
        self.last_byte = chunk.last().copied();

        let head_room = self.head_cap.saturating_sub(self.head.len());
        let take = head_room.min(chunk.len());
        if take > 0 {
            self.head.extend_from_slice(&chunk[..take]);
        }
        if self.tail_cap > 0 {
            for byte in &chunk[take..] {
                if self.tail.len() == self.tail_cap {
                    self.tail.pop_front();
                }
                self.tail.push_back(*byte);
            }
        }
    }

    pub fn stats(&self) -> StreamStats {
        let retained_bytes = self.head.len() + self.tail.len();
        let truncated = self.total_bytes > self.limit as u64;
        StreamStats {
            total_bytes: self.total_bytes,
            lines: self.lines(),
            retained_bytes,
            truncated,
            omitted_bytes: self.total_bytes.saturating_sub(retained_bytes as u64),
        }
    }

    fn lines(&self) -> u64 {
        match (self.total_bytes, self.last_byte) {
            (0, _) => 0,
            (_, Some(b'\n')) => self.newlines,
            _ => self.newlines.saturating_add(1),
        }
    }

    /// Render the retained bytes. Truncated streams carry a marker naming the omitted byte count.
    pub fn render(&self) -> String {
        let mut bytes = Vec::with_capacity(self.head.len() + self.tail.len() + 64);
        bytes.extend_from_slice(&self.head);
        if self.total_bytes > self.limit as u64 {
            let omitted = self
                .total_bytes
                .saturating_sub((self.head.len() + self.tail.len()) as u64);
            bytes.extend_from_slice(
                format!("\n[... {omitted} bytes truncated; head and tail retained ...]\n")
                    .as_bytes(),
            );
        }
        bytes.extend(self.tail.iter().copied());
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// Lock a mutex even if a reader panicked; stream capture must not cascade a panic.
pub(crate) fn lock_mutex<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Read `reader` to EOF into `capture` on a dedicated thread.
///
/// The produced handle finishes on EOF or on a terminal pipe error, which is what a killed
/// process group causes.
pub(crate) fn spawn_reader<R: Read + Send + 'static>(
    mut reader: R,
    capture: Arc<Mutex<BoundedCapture>>,
    name: String,
) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new().name(name).spawn(move || {
        let mut buffer = [0u8; 16 * 1024];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => lock_mutex(&capture).push(&buffer[..read]),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_full_output_under_the_limit() {
        let mut capture = BoundedCapture::new(16);
        capture.push(b"hello\n");
        capture.push(b"world");
        assert_eq!(capture.render(), "hello\nworld");
        let stats = capture.stats();
        assert_eq!(stats.total_bytes, 11);
        assert_eq!(stats.lines, 2);
        assert!(!stats.truncated);
        assert_eq!(stats.omitted_bytes, 0);
    }

    #[test]
    fn keeps_head_and_tail_and_reports_counts() {
        let mut capture = BoundedCapture::new(10);
        capture.push(b"abcdefghij");
        capture.push(b"klmnopqrst");
        let stats = capture.stats();
        assert_eq!(stats.total_bytes, 20);
        assert_eq!(stats.retained_bytes, 10);
        assert_eq!(stats.omitted_bytes, 10);
        assert!(stats.truncated);
        let rendered = capture.render();
        assert!(rendered.starts_with("abcde"), "{rendered:?}");
        assert!(rendered.ends_with("pqrst"), "{rendered:?}");
        assert!(rendered.contains("10 bytes truncated"), "{rendered:?}");
    }

    #[test]
    fn counts_a_final_unterminated_line() {
        let mut capture = BoundedCapture::new(8);
        capture.push(b"one\ntwo");
        assert_eq!(capture.stats().lines, 2);
        let mut empty = BoundedCapture::new(8);
        assert_eq!(empty.stats().lines, 0);
        empty.push(b"\n");
        assert_eq!(empty.stats().lines, 1);
    }
}
