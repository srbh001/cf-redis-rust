mod net_opts;
mod resp_parser;
mod storage;

use crate::resp_parser::{encode_command, Frame, ParseResult, ProtocolError};
use crate::storage::Storage;

use base64::prelude::*;
use std::{
    env, fmt,
    io::{self, ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    process,
    sync::{Arc, Mutex, MutexGuard},
    thread,
    time::Duration,
};

const EMPTY_RDB_BASE64: &str =
"UkVESVMwMDEx+glyZWRpcy12ZXIFNy4yLjD6CnJlZGlzLWJpdHPAQPoFY3RpbWXCbQi8ZfoIdXNlZC1tZW3CsMQQAPoIYW9mLWJhc2XAAP/wbjv+wP9aog==";

/// How much we ask the kernel for per `read()`. Frames can be larger; they
/// just take several reads to arrive.
const READ_CHUNK: usize = 16 * 1024;
/// Same as Redis' `client-query-buffer-limit`. Bytes a client has sent that
/// don't yet form a complete command can't grow past this.
const MAX_QUERY_BUFFER: usize = 1024 * 1024 * 1024;
/// Same as Redis' `tcp-keepalive` default.
const TCP_KEEPALIVE_IDLE: Duration = Duration::from_secs(300);
/// A master that stops answering mid-handshake shouldn't hang startup forever.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

type Db = Arc<Mutex<Storage<Vec<u8>, Vec<u8>>>>;
type SharedState = Arc<Mutex<ReplicationState>>;

#[derive(Debug, Clone, Copy)]
enum Role {
    Master,
    Slave,
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Role::Master => write!(f, "master"),
            Role::Slave => write!(f, "slave"),
        }
    }
}

#[derive(Debug)]
struct ReplicationState {
    role: Role,
    master_replid: String,
    master_repl_offset: u64,
}

/// Locks a mutex even if another thread panicked while holding it.
///
/// Before, one bad request (`GET` with no key) panicked while holding the
/// storage lock, which "poisoned" it, and every later GET/SET from every
/// client then panicked too. Request handling no longer panics on bad
/// input, and as a second line of defence we recover the data from a
/// poisoned lock: the store is a plain HashMap, which a panic can't leave
/// in a memory-unsafe state.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A TCP stream plus the bytes received on it that haven't been parsed yet.
struct Connection {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl Connection {
    fn new(stream: TcpStream) -> Self {
        Self { stream, buf: Vec::new() }
    }

    /// Appends whatever the kernel has (at least one byte) to the buffer.
    /// Returns `Ok(false)` when the peer has closed the connection.
    fn fill(&mut self) -> io::Result<bool> {
        let mut chunk = [0u8; READ_CHUNK];
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    return Ok(true);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Reads until `parse` yields one complete item, and removes exactly the
    /// bytes it used. Anything after it stays buffered for the next call.
    fn read_item<T>(&mut self, parse: impl Fn(&[u8]) -> ParseResult<T>) -> io::Result<T> {
        loop {
            if let Some((item, used)) = parse(&self.buf).map_err(invalid_data)? {
                self.buf.drain(..used);
                return Ok(item);
            }
            if !self.fill()? {
                return Err(io::Error::new(ErrorKind::UnexpectedEof, "connection closed mid-frame"));
            }
        }
    }
}

fn invalid_data(e: ProtocolError) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, e)
}

fn simple(s: &str) -> Vec<u8> {
    Frame::Simple(s.to_string()).encode()
}

fn error(msg: impl Into<String>) -> Vec<u8> {
    Frame::Error(msg.into()).encode()
}

fn bulk(bytes: &[u8]) -> Vec<u8> {
    Frame::Bulk(bytes.to_vec()).encode()
}

fn wrong_args(command: &str) -> Vec<u8> {
    error(format!("ERR wrong number of arguments for '{command}' command"))
}

fn upper(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).to_ascii_uppercase()
}

/// Runs one command and returns the encoded reply. Never panics on bad
/// input, and never holds a lock while doing I/O.
fn execute(args: &[Vec<u8>], db: &Db, state: &SharedState) -> Vec<u8> {
    let Some((name, rest)) = args.split_first() else {
        return Vec::new();
    };

    match upper(name).as_str() {
        "PING" => match rest {
            [] => simple("PONG"),
            [msg] => bulk(msg),
            _ => wrong_args("ping"),
        },
        "ECHO" => match rest {
            [msg] => bulk(msg),
            _ => wrong_args("echo"),
        },
        "SET" => cmd_set(rest, db),
        "GET" => match rest {
            // Copy the value out so the lock is released before we write
            // to the socket. Otherwise a client that stops reading (so our
            // write blocks) would stall every other client.
            [key] => match lock(db).get(key).cloned() {
                Some(value) => bulk(&value),
                None => Frame::Null.encode(),
            },
            _ => wrong_args("get"),
        },
        "INFO" => cmd_info(rest, state),
        "REPLCONF" => simple("OK"),
        "PSYNC" => cmd_psync(rest, state),
        _ => error(format!("ERR unknown command '{}'", String::from_utf8_lossy(name))),
    }
}

fn cmd_set(args: &[Vec<u8>], db: &Db) -> Vec<u8> {
    let [key, value, options @ ..] = args else {
        return wrong_args("set");
    };

    let ttl = match options {
        [] => None,
        [unit, amount] => {
            let amount = match std::str::from_utf8(amount).ok().and_then(|s| s.parse::<i64>().ok()) {
                Some(n) if n > 0 => n as u64,
                Some(_) => return error("ERR invalid expire time in 'set' command"),
                None => return error("ERR value is not an integer or out of range"),
            };
            match upper(unit).as_str() {
                "PX" => Some(Duration::from_millis(amount)),
                "EX" => Some(Duration::from_secs(amount)),
                _ => return error("ERR syntax error"),
            }
        }
        _ => return error("ERR syntax error"),
    };

    lock(db).set(key.clone(), value.clone(), ttl);
    simple("OK")
}

fn cmd_info(args: &[Vec<u8>], state: &SharedState) -> Vec<u8> {
    let section = args.first().map(|s| upper(s));
    match section.as_deref() {
        None | Some("REPLICATION") | Some("ALL") | Some("EVERYTHING") => {
            let state = lock(state);
            let content = format!(
                "# Replication\r\nrole:{}\r\nmaster_replid:{}\r\nmaster_repl_offset:{}\r\n",
                state.role, state.master_replid, state.master_repl_offset
            );
            bulk(content.as_bytes())
        }
        // Real Redis returns an empty string for sections it has no data for.
        Some(_) => bulk(b""),
    }
}

fn cmd_psync(args: &[Vec<u8>], state: &SharedState) -> Vec<u8> {
    if args.len() != 2 {
        return wrong_args("psync");
    }
    // There's no replication backlog, so every PSYNC is a full resync.
    let mut reply = {
        let state = lock(state);
        simple(&format!("FULLRESYNC {} {}", state.master_replid, state.master_repl_offset))
    };
    let rdb = BASE64_STANDARD.decode(EMPTY_RDB_BASE64).expect("embedded RDB is valid base64");
    // Length-prefixed like a bulk string, but with no trailing CRLF.
    reply.extend_from_slice(format!("${}\r\n", rdb.len()).as_bytes());
    reply.extend_from_slice(&rdb);
    reply
}

/// Reads commands from `conn` and executes them until the peer disconnects.
///
/// Each `read()` may hold part of a command, or several pipelined ones. We
/// execute every complete command in the buffer, keep any trailing partial
/// command for the next read, and send all the replies in one `write()`.
///
/// `send_replies` is false on a replica's link to its master: the master
/// streams writes to us and doesn't expect answers.
fn serve(conn: &mut Connection, db: &Db, state: &SharedState, send_replies: bool) -> io::Result<()> {
    loop {
        // Commands can already be buffered (e.g. sent by the master in the
        // same packet as the RDB), so parse before reading more.
        let mut replies = Vec::new();
        let mut consumed = 0;
        let mut failure = None;

        while consumed < conn.buf.len() {
            match resp_parser::parse_frame(&conn.buf[consumed..]) {
                Ok(Some((frame, used))) => {
                    consumed += used;
                    match frame.into_command() {
                        Ok(args) => replies.extend(execute(&args, db, state)),
                        Err(e) => {
                            failure = Some(e);
                            break;
                        }
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    failure = Some(e);
                    break;
                }
            }
        }
        // Drain once per batch rather than once per command.
        conn.buf.drain(..consumed);

        if failure.is_none() && conn.buf.len() > MAX_QUERY_BUFFER {
            failure = Some(ProtocolError("query buffer limit exceeded".into()));
        }

        if send_replies {
            if let Some(e) = &failure {
                // Like Redis: report the protocol error, then hang up, since
                // we can no longer tell where the next command starts.
                replies.extend(error(format!("ERR Protocol error: {e}")));
            }
            if !replies.is_empty() {
                conn.stream.write_all(&replies)?;
            }
        }
        if let Some(e) = failure {
            return Err(invalid_data(e));
        }

        if !conn.fill()? {
            if !conn.buf.is_empty() {
                println!(
                    "[INFO] : peer closed with an incomplete command; dropped {} bytes",
                    conn.buf.len()
                );
            }
            return Ok(());
        }
    }
}

fn handle_client(stream: TcpStream, db: Db, state: SharedState) {
    let peer = stream
        .peer_addr()
        .map(|addr| addr.to_string())
        .unwrap_or_else(|_| "unknown peer".into());
    println!("[INFO] : {peer} connected");

    if let Err(e) = net_opts::enable_keepalive(&stream, TCP_KEEPALIVE_IDLE) {
        println!("[WARN] : {peer}: could not enable TCP keepalive: {e}");
    }

    let mut conn = Connection::new(stream);
    match serve(&mut conn, &db, &state, true) {
        Ok(()) => println!("[INFO] : {peer} disconnected"),
        // Covers resets, broken pipes, keepalive timeouts and protocol errors.
        // Only this connection's thread ends; nothing else is affected.
        Err(e) => println!("[INFO] : {peer} dropped: {e}"),
    }
}

/// Expects a single simple-string reply to `command`, e.g. `+PONG`.
fn request(conn: &mut Connection, command: &[&[u8]], expected: &str) -> io::Result<()> {
    conn.stream.write_all(&encode_command(command))?;
    match conn.read_item(resp_parser::parse_frame)? {
        Frame::Simple(s) if s.eq_ignore_ascii_case(expected) => Ok(()),
        other => Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("expected +{expected}, master replied {other:?}"),
        )),
    }
}

fn handshake_with_master(host: &str, master_port: u16, own_port: u16) -> io::Result<Connection> {
    let stream = TcpStream::connect((host, master_port))?;
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    net_opts::enable_keepalive(&stream, TCP_KEEPALIVE_IDLE)?;
    let mut conn = Connection::new(stream);

    request(&mut conn, &[b"PING"], "PONG")?;
    println!("[INFO] : handshake 1/3: PING ok");

    let own_port = own_port.to_string();
    request(&mut conn, &[b"REPLCONF", b"listening-port", own_port.as_bytes()], "OK")?;
    request(&mut conn, &[b"REPLCONF", b"capa", b"psync2"], "OK")?;
    println!("[INFO] : handshake 2/3: REPLCONF ok");

    conn.stream.write_all(&encode_command(&[b"PSYNC", b"?", b"-1"]))?;
    match conn.read_item(resp_parser::parse_frame)? {
        Frame::Simple(s) if s.to_ascii_uppercase().starts_with("FULLRESYNC") => {}
        other => {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("expected +FULLRESYNC, master replied {other:?}"),
            ))
        }
    }
    let rdb = conn.read_item(resp_parser::parse_rdb)?;
    println!("[INFO] : handshake 3/3: received {}-byte RDB", rdb.len());

    // From here on the master streams commands at its own pace.
    conn.stream.set_read_timeout(None)?;
    Ok(conn)
}

struct Config {
    port: u16,
    replicaof: Option<(String, u16)>,
}

fn parse_args() -> Result<Config, String> {
    let mut config = Config { port: 6379, replicaof: None };
    let mut args = env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => {
                let value = args.next().ok_or("--port needs a value")?;
                config.port = value.parse().map_err(|_| format!("invalid port '{value}'"))?;
            }
            "--replicaof" => {
                let value = args.next().ok_or("--replicaof needs \"<host> <port>\"")?;
                let mut parts = value.split_whitespace();
                let (Some(host), Some(port), None) = (parts.next(), parts.next(), parts.next()) else {
                    return Err(format!("--replicaof expects \"<host> <port>\", got '{value}'"));
                };
                let port = port.parse().map_err(|_| format!("invalid master port '{port}'"))?;
                config.replicaof = Some((host.to_string(), port));
            }
            other => println!("[WARN] : ignoring unknown argument '{other}'"),
        }
    }
    Ok(config)
}

fn main() {
    let config = parse_args().unwrap_or_else(|e| {
        eprintln!("[ERROR] : {e}");
        process::exit(1);
    });

    let db: Db = Arc::new(Mutex::new(Storage::new()));
    let state: SharedState = Arc::new(Mutex::new(ReplicationState {
        role: Role::Master,
        master_replid: String::from("8371b4fb1155b71f4a04d3e1bc3e18c4a990aeeb"),
        master_repl_offset: 0,
    }));

    if let Some((host, master_port)) = &config.replicaof {
        lock(&state).role = Role::Slave;
        println!("[INFO] : replicating from {host}:{master_port}");

        match handshake_with_master(host, *master_port, config.port) {
            Ok(mut conn) => {
                // Keep the link open (before, it was dropped right after the
                // handshake) and apply what the master streams to us.
                let (db, state) = (Arc::clone(&db), Arc::clone(&state));
                thread::spawn(move || match serve(&mut conn, &db, &state, false) {
                    Ok(()) => println!("[INFO] : master closed the replication link"),
                    Err(e) => println!("[ERROR] : replication link dropped: {e}"),
                });
            }
            Err(e) => println!("[ERROR] : handshake with master failed: {e}"),
        }
    }

    let listener = TcpListener::bind(("127.0.0.1", config.port)).unwrap_or_else(|e| {
        eprintln!("[ERROR] : could not bind port {}: {e}", config.port);
        process::exit(1);
    });
    println!("[INFO] : listening on port {}", config.port);

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let (db, state) = (Arc::clone(&db), Arc::clone(&state));
                thread::spawn(move || handle_client(stream, db, state));
            }
            Err(e) => {
                println!("[ERROR] : accept failed: {e}");
                // E.g. out of file descriptors (EMFILE): back off instead of
                // spinning on accept() at 100% CPU.
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}
