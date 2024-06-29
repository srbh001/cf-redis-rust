//! RESP framing, parsing and encoding.
//!
//! TCP delivers a byte stream, not messages: one `read()` can return half a
//! command, or three pipelined commands, or the tail of one and the head of
//! the next. So the parser never assumes it has a whole message. It works on
//! whatever bytes have arrived so far and returns either one complete frame
//! plus how many bytes it used, or `Ok(None)` meaning "need more bytes".
//!
//! Bulk strings are read by their length prefix, not by scanning for CRLF,
//! so values are binary-safe (they may contain `\r\n` or non-UTF-8 bytes).

use std::fmt;

/// Same as Redis' `proto-max-bulk-len` default.
const MAX_BULK_LEN: usize = 512 * 1024 * 1024;
/// Same as Redis' limit on multibulk length.
const MAX_ARRAY_LEN: usize = 1024 * 1024;
/// Clients only ever send flat arrays; this stops `*1\r\n*1\r\n...` from
/// recursing until the thread's stack overflows.
const MAX_DEPTH: usize = 32;
/// Longest header or inline-command line we accept without seeing CRLF.
/// Without it, a client that never sends CRLF grows our buffer forever.
const MAX_LINE_LEN: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    Simple(String),
    Error(String),
    Integer(i64),
    Bulk(Vec<u8>),
    Null,
    Array(Vec<Frame>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProtocolError(pub String);

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProtocolError {}

fn protocol_error<T>(msg: impl Into<String>) -> Result<T, ProtocolError> {
    Err(ProtocolError(msg.into()))
}

/// `Ok(Some((item, bytes_consumed)))`, `Ok(None)` if more bytes are needed,
/// or `Err` if the bytes can never become a valid frame.
pub type ParseResult<T> = Result<Option<(T, usize)>, ProtocolError>;

/// Parses one frame from the start of `buf`.
///
/// Anything that doesn't start with a RESP type byte is treated as an
/// inline command (`PING\r\n`, as typed into telnet or `nc`), like Redis does.
pub fn parse_frame(buf: &[u8]) -> ParseResult<Frame> {
    parse_at(buf, 0, 0)
}

/// Parses the RDB payload a master sends after `+FULLRESYNC`:
/// `$<len>\r\n<len bytes>`. Unlike a bulk string there is no trailing CRLF,
/// so `parse_frame` can't be used for it.
pub fn parse_rdb(buf: &[u8]) -> ParseResult<Vec<u8>> {
    if buf.is_empty() {
        return Ok(None);
    }
    if buf[0] != b'$' {
        return protocol_error("expected '$' before RDB payload");
    }
    let (line, pos) = match read_line(buf, 1)? {
        Some(found) => found,
        None => return Ok(None),
    };
    let len = parse_len(line, MAX_BULK_LEN)?;
    if buf.len() < pos + len {
        return Ok(None);
    }
    Ok(Some((buf[pos..pos + len].to_vec(), pos + len)))
}

fn parse_at(buf: &[u8], start: usize, depth: usize) -> Result<Option<(Frame, usize)>, ProtocolError> {
    let Some(&type_byte) = buf.get(start) else {
        return Ok(None);
    };

    if !matches!(type_byte, b'+' | b'-' | b':' | b'$' | b'*' | b'_') {
        if depth > 0 {
            return protocol_error(format!("unexpected byte '{}'", type_byte.escape_ascii()));
        }
        return parse_inline(buf, start);
    }

    let (line, pos) = match read_line(buf, start + 1)? {
        Some(found) => found,
        None => return Ok(None),
    };

    match type_byte {
        b'+' => Ok(Some((Frame::Simple(lossy(line)), pos))),
        b'-' => Ok(Some((Frame::Error(lossy(line)), pos))),
        b':' => Ok(Some((Frame::Integer(parse_int(line)?), pos))),
        b'_' => Ok(Some((Frame::Null, pos))),
        b'$' => {
            if line == b"-1" {
                return Ok(Some((Frame::Null, pos)));
            }
            let len = parse_len(line, MAX_BULK_LEN)?;
            // Need the payload plus its trailing CRLF.
            if buf.len() < pos + len + 2 {
                return Ok(None);
            }
            if &buf[pos + len..pos + len + 2] != b"\r\n" {
                return protocol_error("bulk string longer than its declared length");
            }
            Ok(Some((Frame::Bulk(buf[pos..pos + len].to_vec()), pos + len + 2)))
        }
        b'*' => {
            if line == b"-1" {
                return Ok(Some((Frame::Null, pos)));
            }
            if depth >= MAX_DEPTH {
                return protocol_error("arrays nested too deeply");
            }
            let count = parse_len(line, MAX_ARRAY_LEN)?;
            // Don't trust the declared count for allocation; it's attacker-controlled.
            let mut items = Vec::with_capacity(count.min(64));
            let mut pos = pos;
            for _ in 0..count {
                match parse_at(buf, pos, depth + 1)? {
                    Some((item, next)) => {
                        items.push(item);
                        pos = next;
                    }
                    None => return Ok(None),
                }
            }
            Ok(Some((Frame::Array(items), pos)))
        }
        _ => unreachable!("type byte checked above"),
    }
}

fn parse_inline(buf: &[u8], start: usize) -> Result<Option<(Frame, usize)>, ProtocolError> {
    let (line, pos) = match read_line_lf(buf, start)? {
        Some(found) => found,
        None => return Ok(None),
    };
    let words = line
        .split(|b| b.is_ascii_whitespace())
        .filter(|w| !w.is_empty())
        .map(|w| Frame::Bulk(w.to_vec()))
        .collect();
    Ok(Some((Frame::Array(words), pos)))
}

/// Returns the bytes from `start` up to (not including) the next CRLF, and
/// the position just past that CRLF.
fn read_line(buf: &[u8], start: usize) -> Result<Option<(&[u8], usize)>, ProtocolError> {
    let rest = &buf[start..];
    match rest.windows(2).position(|w| w == b"\r\n") {
        Some(i) => Ok(Some((&rest[..i], start + i + 2))),
        None if rest.len() > MAX_LINE_LEN => protocol_error("line too long"),
        None => Ok(None),
    }
}

/// Inline commands may end in a bare LF (that's what `nc` sends).
fn read_line_lf(buf: &[u8], start: usize) -> Result<Option<(&[u8], usize)>, ProtocolError> {
    let rest = &buf[start..];
    match rest.iter().position(|&b| b == b'\n') {
        Some(i) => {
            let line = rest[..i].strip_suffix(b"\r").unwrap_or(&rest[..i]);
            Ok(Some((line, start + i + 1)))
        }
        None if rest.len() > MAX_LINE_LEN => protocol_error("inline command too long"),
        None => Ok(None),
    }
}

fn parse_int(line: &[u8]) -> Result<i64, ProtocolError> {
    std::str::from_utf8(line)
        .ok()
        .and_then(|s| s.parse().ok())
        .map_or_else(|| protocol_error(format!("invalid integer '{}'", line.escape_ascii())), Ok)
}

fn parse_len(line: &[u8], max: usize) -> Result<usize, ProtocolError> {
    let n = parse_int(line)?;
    if n < 0 || n as u64 > max as u64 {
        return protocol_error(format!("invalid length {n}"));
    }
    Ok(n as usize)
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

impl Frame {
    /// Turns a client request into its arguments. Commands must be an array
    /// of strings; anything else is a protocol error.
    pub fn into_command(self) -> Result<Vec<Vec<u8>>, ProtocolError> {
        let Frame::Array(items) = self else {
            return protocol_error("expected an array of bulk strings");
        };
        items
            .into_iter()
            .map(|item| match item {
                Frame::Bulk(bytes) => Ok(bytes),
                Frame::Simple(s) => Ok(s.into_bytes()),
                _ => protocol_error("expected an array of bulk strings"),
            })
            .collect()
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(&mut out);
        out
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            // Simple strings/errors can't contain CR or LF; strip them so a
            // value can never inject an extra reply into the stream.
            Frame::Simple(s) => push_line(out, b'+', s),
            Frame::Error(s) => push_line(out, b'-', s),
            Frame::Integer(n) => out.extend_from_slice(format!(":{n}\r\n").as_bytes()),
            Frame::Bulk(bytes) => {
                out.extend_from_slice(format!("${}\r\n", bytes.len()).as_bytes());
                out.extend_from_slice(bytes);
                out.extend_from_slice(b"\r\n");
            }
            Frame::Null => out.extend_from_slice(b"$-1\r\n"),
            Frame::Array(items) => {
                out.extend_from_slice(format!("*{}\r\n", items.len()).as_bytes());
                for item in items {
                    item.encode_into(out);
                }
            }
        }
    }
}

fn push_line(out: &mut Vec<u8>, prefix: u8, s: &str) {
    out.push(prefix);
    out.extend(s.bytes().filter(|&b| b != b'\r' && b != b'\n'));
    out.extend_from_slice(b"\r\n");
}

/// Encodes a command (e.g. for the replica handshake) as an array of bulk strings.
pub fn encode_command(args: &[&[u8]]) -> Vec<u8> {
    Frame::Array(args.iter().map(|a| Frame::Bulk(a.to_vec())).collect()).encode()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bulk(s: &[u8]) -> Frame {
        Frame::Bulk(s.to_vec())
    }

    #[test]
    fn every_prefix_of_a_frame_is_incomplete_not_an_error() {
        let msg = b"*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$5\r\nhello\r\n";
        for cut in 0..msg.len() {
            assert_eq!(parse_frame(&msg[..cut]), Ok(None), "cut at {cut}");
        }
        let (frame, used) = parse_frame(msg).unwrap().unwrap();
        assert_eq!(used, msg.len());
        assert_eq!(frame, Frame::Array(vec![bulk(b"SET"), bulk(b"k"), bulk(b"hello")]));
    }

    #[test]
    fn pipelined_frames_are_parsed_one_at_a_time() {
        let msg = b"*1\r\n$4\r\nPING\r\n*2\r\n$4\r\nECHO\r\n$2\r\nhi\r\n";
        let (first, used) = parse_frame(msg).unwrap().unwrap();
        assert_eq!(first, Frame::Array(vec![bulk(b"PING")]));
        let (second, used2) = parse_frame(&msg[used..]).unwrap().unwrap();
        assert_eq!(second, Frame::Array(vec![bulk(b"ECHO"), bulk(b"hi")]));
        assert_eq!(used + used2, msg.len());
    }

    #[test]
    fn bulk_strings_are_binary_safe() {
        let msg = b"$6\r\na\r\nb\xff\x00\r\n";
        let (frame, _) = parse_frame(msg).unwrap().unwrap();
        assert_eq!(frame, bulk(b"a\r\nb\xff\x00"));
    }

    #[test]
    fn wrong_bulk_length_is_a_protocol_error() {
        assert!(parse_frame(b"$2\r\nhello\r\n").is_err());
        assert!(parse_frame(b"$-5\r\n").is_err());
        assert!(parse_frame(b"*x\r\n").is_err());
    }

    #[test]
    fn deep_nesting_is_rejected() {
        let msg = b"*1\r\n".repeat(MAX_DEPTH + 1);
        assert!(parse_frame(&msg).is_err());
    }

    #[test]
    fn line_without_crlf_is_bounded() {
        let msg = [b"$".as_slice(), &[b'1'; MAX_LINE_LEN + 1]].concat();
        assert!(parse_frame(&msg).is_err());
    }

    #[test]
    fn inline_commands() {
        let (frame, used) = parse_frame(b"SET  k v\nPING").unwrap().unwrap();
        assert_eq!(frame, Frame::Array(vec![bulk(b"SET"), bulk(b"k"), bulk(b"v")]));
        assert_eq!(used, 9);
    }

    #[test]
    fn rdb_payload_has_no_trailing_crlf() {
        let msg = b"$3\r\nabc*1\r\n$4\r\nPING\r\n";
        assert_eq!(parse_rdb(&msg[..6]), Ok(None));
        let (rdb, used) = parse_rdb(msg).unwrap().unwrap();
        assert_eq!(rdb, b"abc");
        // Bytes after the RDB are left for the command parser.
        assert_eq!(&msg[used..], b"*1\r\n$4\r\nPING\r\n");
    }

    #[test]
    fn simple_strings_cannot_inject_lines() {
        assert_eq!(Frame::Error("ERR a\r\n+OK".into()).encode(), b"-ERR a+OK\r\n");
    }
}
