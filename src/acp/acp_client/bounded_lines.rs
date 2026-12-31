use std::io;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

/// Raw NDJSON framing. Partial lines and discard mode survive cancelled reads.
pub(super) struct BoundedLines<R> {
    reader: R,
    line: LineBuffer,
}

struct LineBuffer {
    bytes: Vec<u8>,
    pending_cr: bool,
    discarding: bool,
    limit: usize,
    source: &'static str,
}

impl<R: AsyncBufRead + Unpin> BoundedLines<R> {
    pub(super) fn new(reader: R, limit: usize, source: &'static str) -> Self {
        Self {
            reader,
            line: LineBuffer {
                bytes: Vec::new(),
                pending_cr: false,
                discarding: false,
                limit,
                source,
            },
        }
    }

    pub(super) async fn next_line(&mut self) -> io::Result<Option<String>> {
        loop {
            let available = self.reader.fill_buf().await?;
            if available.is_empty() {
                if self.line.pending_cr {
                    self.line.pending_cr = false;
                    self.line.append(b"\r");
                }
                return if self.line.discarding || self.line.bytes.is_empty() {
                    Ok(None)
                } else {
                    Ok(self.line.finish())
                };
            }
            let newline = available.iter().position(|byte| *byte == b'\n');
            let end = newline.unwrap_or(available.len());
            self.line.push(&available[..end]);
            self.reader.consume(end + usize::from(newline.is_some()));
            if newline.is_some() {
                self.line.pending_cr = false;
                if self.line.discarding {
                    self.line.discarding = false;
                } else if let Some(line) = self.line.finish() {
                    return Ok(Some(line));
                }
            }
        }
    }
}

impl LineBuffer {
    fn push(&mut self, chunk: &[u8]) {
        if self.discarding || chunk.is_empty() {
            return;
        }
        if self.pending_cr {
            self.pending_cr = false;
            self.append(b"\r");
        }
        let chunk = if let Some(content) = chunk.strip_suffix(b"\r") {
            self.pending_cr = true;
            content
        } else {
            chunk
        };
        self.append(chunk);
    }

    fn append(&mut self, chunk: &[u8]) {
        if self.discarding {
            return;
        }
        if chunk.len() > self.limit - self.bytes.len() {
            tracing::warn!(target: "acp.protocol", source = self.source, limit = self.limit,
                "discarding oversized ACP line");
            self.bytes.clear();
            self.pending_cr = false;
            self.discarding = true;
            return;
        }
        let needed = self.bytes.len() + chunk.len();
        if needed > self.bytes.capacity() {
            let capacity = needed
                .max(self.bytes.capacity().saturating_mul(2))
                .min(self.limit);
            self.bytes.reserve_exact(capacity - self.bytes.len());
        }
        self.bytes.extend_from_slice(chunk);
    }

    fn finish(&mut self) -> Option<String> {
        match String::from_utf8(std::mem::take(&mut self.bytes)) {
            Ok(line) => Some(line),
            Err(_) => {
                tracing::warn!(target: "acp.protocol", source = self.source,
                    "discarding ACP line with invalid UTF-8");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::task::Poll;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn byte_limit_excludes_only_lf_and_crlf_across_reads() {
        let cases: &[(&[u8], &[&str])] = &[
            (b"abcd\nok\n", &["abcd", "ok"]),
            (b"abcde\nok\n", &["ok"]),
            (b"abcd\r\nok\n", &["abcd", "ok"]),
            (b"abcde\r\nok\n", &["ok"]),
            (b"abcd", &["abcd"]),
            (b"abcde", &[]),
            (b"abc\r", &["abc\r"]),
            (b"abcd\r", &[]),
            (b"ab\rc\n", &["ab\rc"]),
            (b"\n\r\n", &["", ""]),
            (b"\xff\nok\n", &["ok"]),
            (b"\xff", &[]),
            ("\u{fffd}\nok\n".as_bytes(), &["\u{fffd}", "ok"]),
        ];
        for &(input, expected) in cases {
            for capacity in 1..=input.len() {
                let mut lines =
                    BoundedLines::new(BufReader::with_capacity(capacity, input), 4, "test");
                let mut actual = Vec::new();
                while let Some(line) = lines.next_line().await.unwrap() {
                    actual.push(line);
                    assert!(lines.line.bytes.capacity() <= 4);
                }
                assert_eq!(
                    actual, expected,
                    "input {input:?}, read capacity {capacity}"
                );
                assert!(lines.line.bytes.capacity() <= 4);
            }
        }
    }

    #[tokio::test]
    async fn legitimate_line_above_sixteen_megabytes_is_accepted() {
        let size = 17 * 1024 * 1024;
        let input = tokio::io::repeat(b'x').take(size).chain(b"\r\n".as_slice());
        let mut lines = BoundedLines::new(
            BufReader::new(input),
            crate::acp::control_protocol::MAX_AGENT_FRAME_BYTES,
            "test",
        );
        let line = lines.next_line().await.unwrap().unwrap();
        assert_eq!(line.len() as u64, size);
        assert!(line.bytes().all(|byte| byte == b'x'));
        assert!(lines.next_line().await.unwrap().is_none());
    }

    async fn cancel_pending<R: AsyncBufRead + Unpin>(lines: &mut BoundedLines<R>) {
        let mut read = Box::pin(lines.next_line());
        std::future::poll_fn(|cx| {
            assert!(read.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
    }

    #[tokio::test]
    async fn cancellation_preserves_partial_lines_and_oversize_draining() {
        for (prefix, suffix, expected) in [
            (b"ab".as_slice(), b"cd\n".as_slice(), "abcd"),
            (b"abcd\r", b"\n", "abcd"),
            (b"abcde", b"discard\nok\n", "ok"),
        ] {
            let (mut writer, reader) = tokio::io::duplex(64);
            let mut lines = BoundedLines::new(BufReader::new(reader), 4, "test");
            writer.write_all(prefix).await.unwrap();
            cancel_pending(&mut lines).await;
            writer.write_all(suffix).await.unwrap();
            let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                .await
                .expect("the cancelled read resumes")
                .unwrap();
            assert_eq!(line.as_deref(), Some(expected));
        }
    }
}
