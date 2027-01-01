//! One plain GET. pprof is reached on this machine or through a port-forward,
//! so this needs no TLS, no redirects and no client library.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use crate::PprofError;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The body of a `200` from an `http://` URL. `limit` is the longest silence:
/// a CPU profile sends nothing until it is done.
pub fn get(url: &str, limit: Duration) -> Result<Vec<u8>, PprofError> {
    let (status, body) = fetch(url, limit).map_err(|source| PprofError::Get { url: url.to_string(), source })?;
    if status.split(' ').next() != Some("200") {
        // pprof says why in one line, e.g. that another profile is running.
        let body = String::from_utf8_lossy(&body).lines().next().unwrap_or_default().to_string();
        return Err(PprofError::Status { url: url.to_string(), status, body });
    }
    Ok(body)
}

fn fetch(url: &str, limit: Duration) -> io::Result<(String, Vec<u8>)> {
    let rest = url.strip_prefix("http://").ok_or_else(|| io::Error::other("not an http:// url"))?;
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let has_port = authority.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok());
    let address = if has_port { authority.to_string() } else { format!("{authority}:80") };
    let mut last = io::Error::other("no address");
    let connected = address.to_socket_addrs()?.find_map(|a| match TcpStream::connect_timeout(&a, CONNECT_TIMEOUT) {
        Ok(s) => Some(s),
        Err(e) => {
            last = e;
            None
        }
    });
    let Some(mut stream) = connected else { return Err(last) };
    stream.set_read_timeout(Some(limit))?;
    // HTTP/1.0: the answer is not chunked and ends with the connection.
    write!(stream, "GET {path} HTTP/1.0\r\nHost: {authority}\r\n\r\n")?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    parse(&raw)
}

fn parse(raw: &[u8]) -> io::Result<(String, Vec<u8>)> {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or(io::ErrorKind::UnexpectedEof)?;
    let head = String::from_utf8_lossy(&raw[..end]);
    let mut lines = head.split("\r\n");
    let status = lines.next().and_then(|l| l.split_once(' ')).map(|(_, s)| s.to_string());
    let status = status.ok_or(io::ErrorKind::InvalidData)?;
    let body = raw[end + 4..].to_vec();
    let length = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok());
    if length.is_some_and(|l| l != body.len()) {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok((status, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_that_was_cut_short_is_an_error() {
        let (status, body) = parse(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap();
        assert_eq!((status.as_str(), body.as_slice()), ("200 OK", b"ok".as_slice()));
        for cut in [&b""[..], b"HTTP/1.0 200 OK\r\n", b"HTTP/1.0 200 OK\r\ncontent-length: 3\r\n\r\nok"] {
            assert!(parse(cut).is_err(), "{}", String::from_utf8_lossy(cut));
        }
    }
}
