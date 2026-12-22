//! Response-side parsing: read the upstream response head and classify the
//! body length. The body length decides when the response is over (needed
//! to reuse the upstream connection); an unknown length means the body
//! must be relayed some other way (chunked framing) or until EOF
//! (connection cannot be pooled).

use std::time::Duration;

use tokio::io::AsyncReadExt;

use super::MAX_HEADERS;
use super::request::{HeadError, contains_token};

/// Upstream read window while waiting for a response head (see the loop).
const RESP_READ: usize = 16 * 1024;

pub struct ResponseHead {
    /// Bytes of the head inside the buffer it was parsed from; the rest of
    /// the buffer belongs to the body.
    pub raw_len: usize,
    /// HTTP status code (0 if unparsable). 1xx responses are not final —
    /// the pipeline forwards them and re-reads the real head.
    pub status: u16,
    pub content_length: Option<u64>,
    /// False when the response carries `Connection: close` or HTTP/1.0.
    pub keep_alive: bool,
    /// `Transfer-Encoding: chunked` (Content-Length is unreliable then).
    pub chunked: bool,
    /// 1xx/204/304-style responses that have no body regardless of headers.
    pub no_body_status: bool,
}

pub enum RespError {
    // The inner error is contextual (Io vs TooLarge vs Invalid variants);
    // callers only branch on Closed, the rest is logged/forwarded as-is.
    #[allow(dead_code)]
    Head(HeadError),
    /// Clean EOF with zero bytes read: pooled connection died while idle.
    Closed,
}

impl RespError {
    /// The idle timeout expired before the head was complete.
    pub(crate) fn is_timeout(&self) -> bool {
        matches!(self, RespError::Head(HeadError::Io(e)) if e.kind() == std::io::ErrorKind::TimedOut)
    }
}

/// A non-final 1xx response (101 Switching Protocols is final).
pub(crate) fn is_informational(status: u16) -> bool {
    (100..200).contains(&status) && status != 101
}

/// Rewrites the head at the start of `buf` to announce `Connection: close`
/// (any `Connection` / `Keep-Alive` header dropped), keeping the body bytes
/// read after it. `scratch` is the connection's rewrite buffer. Lines are
/// re-emitted with CRLF (an origin may end them with a bare LF).
pub(crate) fn force_close(buf: &mut Vec<u8>, head: &mut ResponseHead, scratch: &mut Vec<u8>) {
    scratch.clear();
    // Header lines, without the empty line that ends the head.
    let lines = buf[..head.raw_len].trim_ascii_end();
    for line in lines.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let name = line.split(|&b| b == b':').next().unwrap_or_default();
        if !name.eq_ignore_ascii_case(b"connection") && !name.eq_ignore_ascii_case(b"keep-alive") {
            scratch.extend_from_slice(line);
            scratch.extend_from_slice(b"\r\n");
        }
    }
    scratch.extend_from_slice(b"Connection: close\r\n\r\n");
    buf.splice(..head.raw_len, scratch.iter().copied());
    head.raw_len = scratch.len();
}

/// Reads one response head from `sock` into `buf` (clearing it first).
/// Same growth/read loop as the request-side `read_head`, but parses with
/// `httparse::Response`. A clean EOF before any byte returns
/// [`RespError::Closed`] — the signature of a stale pooled connection.
pub async fn read_response_head(
    sock: &mut (impl tokio::io::AsyncRead + Unpin),
    buf: &mut Vec<u8>,
    max_bytes: usize,
    idle: Duration,
    prefix: &[u8],
) -> Result<ResponseHead, RespError> {
    let mut timer = crate::relay::IdleTimer::new(idle);
    read_response_head_timed(sock, buf, max_bytes, &mut timer, prefix).await
}

pub(crate) async fn read_response_head_timed(
    sock: &mut (impl tokio::io::AsyncRead + Unpin),
    buf: &mut Vec<u8>,
    max_bytes: usize,
    timer: &mut crate::relay::IdleTimer,
    prefix: &[u8],
) -> Result<ResponseHead, RespError> {
    buf.clear();
    buf.extend_from_slice(prefix);
    loop {
        let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut resp = httparse::Response::new(&mut headers);
        let parsed = match resp.parse(buf) {
            Ok(httparse::Status::Complete(len)) => Some(len),
            Ok(httparse::Status::Partial) => None,
            Err(_) => return Err(RespError::Head(HeadError::Invalid)),
        };
        if let Some(len) = parsed {
            // Same cap whether the head took one read or several.
            if len > max_bytes {
                return Err(RespError::Head(HeadError::TooLarge));
            }
            let mut content_length = None;
            let mut close = false;
            let mut chunked = false;
            for h in resp.headers.iter() {
                if h.name.eq_ignore_ascii_case("content-length") {
                    if let Some(v) = std::str::from_utf8(h.value)
                        .ok()
                        .and_then(|s| s.trim().parse::<u64>().ok())
                    {
                        content_length = Some(v);
                    }
                } else if h.name.eq_ignore_ascii_case("connection")
                    && contains_token(h.value, "close")
                {
                    close = true;
                } else if h.name.eq_ignore_ascii_case("transfer-encoding")
                    && contains_token(h.value, "chunked")
                {
                    chunked = true;
                }
            }
            let status = resp.code.unwrap_or(0);
            let version11 = resp.version == Some(1);
            let no_body_status: bool = status == 204 || status == 304 || status == 101;
            return Ok(ResponseHead {
                raw_len: len,
                status,
                content_length: if chunked { None } else { content_length },
                // Framing must be declared for a clean reuse boundary:
                // HTTP/1.1 without Content-Length/chunked means "until
                // EOF" — such a connection can never be pooled (B8).
                keep_alive: version11
                    && !close
                    && (chunked || content_length.is_some() || no_body_status),
                chunked,
                no_body_status,
            });
        }
        if buf.len() >= max_bytes {
            return Err(RespError::Head(HeadError::TooLarge));
        }
        // Read window: `buf` is the connection's scratch, so its capacity
        // persists — a 2 KB window split a 10 KB response into two
        // read+write rounds; 16 KB takes head + small bodies in one.
        if buf.capacity() - buf.len() < 2048 {
            buf.reserve(RESP_READ);
        }
        let n = match timer.park(sock.read_buf(buf)).await {
            Some(Ok(n)) => n,
            Some(Err(e)) => return Err(RespError::Head(HeadError::Io(e))),
            None => return Err(RespError::Head(HeadError::Io(err_timedout()))),
        };
        timer.reset();
        if n == 0 {
            // Clean EOF with zero bytes: stale pooled connection.
            return Err(RespError::Closed);
        }
    }
}

fn err_timedout() -> std::io::Error {
    std::io::Error::from(std::io::ErrorKind::TimedOut)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn force_close_replaces_connection_headers_and_keeps_the_body() {
        let mut buf = b"HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nContent-Length: 4\r\nKeep-Alive: timeout=5\r\n\r\nbody".to_vec();
        let raw_len = buf.len() - 4;
        let mut head = ResponseHead {
            raw_len,
            status: 200,
            content_length: Some(4),
            keep_alive: true,
            chunked: false,
            no_body_status: false,
        };
        let mut scratch = Vec::new();
        force_close(&mut buf, &mut head, &mut scratch);
        assert_eq!(
            buf,
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbody"
        );
        assert_eq!(head.raw_len, buf.len() - 4);
    }

    #[test]
    fn force_close_handles_bare_lf_heads() {
        let mut buf =
            b"HTTP/1.1 200 OK\nContent-Length: 4\nConnection: keep-alive\n\nbody".to_vec();
        let mut head = ResponseHead {
            raw_len: buf.len() - 4,
            status: 200,
            content_length: Some(4),
            keep_alive: true,
            chunked: false,
            no_body_status: false,
        };
        force_close(&mut buf, &mut head, &mut Vec::new());
        assert_eq!(
            buf,
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbody"
        );
        assert_eq!(head.raw_len, buf.len() - 4);
    }

    #[tokio::test]
    async fn head_over_the_cap_is_refused_even_in_one_read() {
        use tokio::io::AsyncWriteExt;
        let head = format!(
            "HTTP/1.1 200 OK\r\nX-Pad: {}\r\nContent-Length: 0\r\n\r\n",
            "p".repeat(70_000)
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut origin = tokio::net::TcpStream::connect(l.local_addr().unwrap())
            .await
            .unwrap();
        let (mut proxy, _) = l.accept().await.unwrap();
        origin.write_all(head.as_bytes()).await.unwrap();
        // Let the whole head reach the receive queue: one read gets it.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut buf = Vec::with_capacity(128 * 1024);
        let r = read_response_head(&mut proxy, &mut buf, 65_536, Duration::from_secs(1), &[]).await;
        assert!(matches!(r, Err(RespError::Head(HeadError::TooLarge))));
    }
}
