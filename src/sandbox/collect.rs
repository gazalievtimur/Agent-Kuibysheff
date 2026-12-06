//! Bounded stdout/stderr collectors: truncate for callers, keep draining the pipe.

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt};

/// Truncates UTF-8 text to `max_chars`, returning whether truncation occurred.
#[must_use]
pub fn truncate_utf8_chars(text: &str, max_chars: usize) -> (String, bool) {
    let total = text.chars().count();
    if total > max_chars {
        (text.chars().take(max_chars).collect(), true)
    } else {
        (text.to_owned(), false)
    }
}

/// Reads `reader` to EOF, keeping at most `max_chars` UTF-8 characters for the returned string.
///
/// Bytes beyond the limit are discarded, but the pipe continues to be drained so producers
/// cannot deadlock on a full buffer.
///
/// # Errors
///
/// Returns I/O errors from the underlying reader.
pub async fn collect_utf8_bounded<R>(mut reader: R, max_chars: usize) -> io::Result<(String, bool)>
where
    R: AsyncRead + Unpin,
{
    let mut kept = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 8_192];

    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        if truncated {
            continue;
        }

        kept.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&kept);
        let count = text.chars().count();
        if count > max_chars {
            let trimmed: String = text.chars().take(max_chars).collect();
            kept = trimmed.into_bytes();
            truncated = true;
        }
    }

    let text = String::from_utf8_lossy(&kept).into_owned();
    let (text, also_truncated) = truncate_utf8_chars(&text, max_chars);
    Ok((text, truncated || also_truncated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::ReadBuf;

    struct ChunkedReader {
        data: Vec<u8>,
        pos: usize,
        chunk_size: usize,
    }

    impl ChunkedReader {
        fn new(data: impl Into<Vec<u8>>, chunk_size: usize) -> Self {
            Self {
                data: data.into(),
                pos: 0,
                chunk_size,
            }
        }

        fn fully_drained(&self) -> bool {
            self.pos == self.data.len()
        }
    }

    impl AsyncRead for ChunkedReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if self.pos >= self.data.len() {
                return Poll::Ready(Ok(()));
            }
            let end = (self.pos + self.chunk_size).min(self.data.len());
            let slice = &self.data[self.pos..end];
            buf.put_slice(slice);
            self.pos += slice.len();
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn collect_truncates_but_drains_remainder() {
        let payload = "abcdefghij";
        let mut reader = ChunkedReader::new(payload.as_bytes(), 2);
        let (text, truncated) = collect_utf8_bounded(&mut reader, 4).await.expect("collect");
        assert_eq!(text, "abcd");
        assert!(truncated);
        assert!(
            reader.fully_drained(),
            "must read past truncation cap to EOF (pos={}, len={})",
            reader.pos,
            reader.data.len()
        );
    }

    #[test]
    fn truncate_utf8_chars_handles_multibyte() {
        let (text, truncated) = truncate_utf8_chars("яяяя", 2);
        assert_eq!(text, "яя");
        assert!(truncated);
    }
}
