//! Private prompt transport foundation. The launcher will pass an inherited socket
//! endpoint to the session; no filesystem listener or secret command-line arguments.
//! This module does not yet connect to the authentication callbacks.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

const MAX_FRAME: usize = 16 * 1024;
const VERSION: u8 = 1;

/// Send a bounded, versioned frame. The caller owns the socket and its lifetime.
/// On any error the caller must discard the connection, not retry a partial frame.
pub(crate) fn send(stream: &mut UnixStream, kind: u8, payload: &[u8], timeout: Duration) -> io::Result<()> {
    if payload.len() > MAX_FRAME || kind == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid prompt frame"));
    }
    let deadline = Instant::now().checked_add(timeout).ok_or_else(timed_out)?;
    let len = (payload.len() as u32).to_be_bytes();
    let header = [VERSION, kind, len[0], len[1], len[2], len[3]];
    write_until(stream, &header, deadline)?;
    write_until(stream, payload, deadline)
}

/// Receive a frame of the expected kind; reject unknown versions, unexpected kinds
/// and oversized lengths before allocation. Payload storage is wiped on drop.
pub(crate) fn receive(stream: &mut UnixStream, expected: u8, timeout: Duration) -> io::Result<Zeroizing<Vec<u8>>> {
    let deadline = Instant::now().checked_add(timeout).ok_or_else(timed_out)?;
    let mut header = [0; 6];
    read_until(stream, &mut header, deadline)?;
    let len = u32::from_be_bytes([header[2], header[3], header[4], header[5]]) as usize;
    if header[0] != VERSION || expected == 0 || header[1] != expected || len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid prompt frame"));
    }
    let mut payload = Zeroizing::new(vec![0; len]);
    read_until(stream, &mut payload, deadline)?;
    Ok(payload)
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "prompt transport deadline exceeded")
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() { Err(timed_out()) } else { Ok(left) }
}

fn write_until(stream: &mut UnixStream, mut bytes: &[u8], deadline: Instant) -> io::Result<()> {
    while !bytes.is_empty() {
        stream.set_write_timeout(Some(remaining(deadline)?))?;
        match stream.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read_until(stream: &mut UnixStream, mut bytes: &mut [u8], deadline: Instant) -> io::Result<()> {
    while !bytes.is_empty() {
        stream.set_read_timeout(Some(remaining(deadline)?))?;
        match stream.read(bytes) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => { let (_, rest) = bytes.split_at_mut(n); bytes = rest; }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const WAIT: Duration = Duration::from_secs(1);

    #[test]
    fn round_trip() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        send(&mut a, 1, b"test payload", WAIT).unwrap();
        assert_eq!(receive(&mut b, 1, WAIT).unwrap().as_slice(), b"test payload");
    }

    #[test]
    fn rejects_oversized_and_wrong_kind() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        assert!(send(&mut a, 1, &vec![0; MAX_FRAME + 1], WAIT).is_err());
        a.write_all(&[VERSION, 1, 0xff, 0xff, 0xff, 0xff]).unwrap();
        assert_eq!(receive(&mut b, 1, WAIT).unwrap_err().kind(), io::ErrorKind::InvalidData);
        let (mut a, mut b) = UnixStream::pair().unwrap();
        send(&mut a, 2, b"", WAIT).unwrap();
        assert_eq!(receive(&mut b, 1, WAIT).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_truncation_and_timeout() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        a.write_all(&[VERSION, 1, 0, 0, 0, 4, 1]).unwrap();
        drop(a);
        assert_eq!(receive(&mut b, 1, WAIT).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        let (_a, mut b) = UnixStream::pair().unwrap();
        assert!(receive(&mut b, 1, Duration::from_millis(20)).is_err());
    }
}
