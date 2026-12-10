//! `cargo xtask nbd-serve`: a host NBD server that speaks exactly what the kernel's client
//! (`kernel/src/drivers/nbd.rs`, boot argument `nbd=<ip>:<port>[/<export>]`) speaks: newstyle
//! negotiation with the fixed handshake, `NBD_OPT_GO`, `NBD_REP_INFO` for the export size and
//! transmission flags plus the block-size constraints, then READ/WRITE/FLUSH/DISC with simple
//! replies. One client at a time; a new connection after a disconnect is accepted. Every
//! request is bounds-checked (offset+len within the image, payload at most 32 MiB) and
//! answered with an NBD error (EINVAL/EIO) instead of failing the server. FLUSH fsyncs the
//! file and a write carrying the FUA flag syncs before its reply. All connections share one
//! file, so the export advertises `NBD_FLAG_CAN_MULTI_CONN`: a flush after a reconnect really
//! covers the writes of the connection that was lost.
//!
//! The tests use `spawn` (a scratch image served on 127.0.0.1:0) and `e2e_boot`, which boots
//! the suite kernel with `test=diskfs_data_mount nbd=10.0.2.2:PORT/disk.img` so the kernel's
//! own `/data` test runs against this server over QEMU user networking.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use vibe_fs::host;

/// The only export name this server serves by default (`--export`).
const EXPORT: &str = "disk.img";
/// Default image size when it has to be created (`--size`, MiB).
const DEFAULT_SIZE_MIB: u64 = 64;

// ------------------------------------------------------------------------------------------
// The wire, as the kernel's client speaks it
// ------------------------------------------------------------------------------------------

const INIT_MAGIC: u64 = 0x4e42_444d_4147_4943; // "NBDMAGIC"
const OPTION_MAGIC: u64 = 0x4948_4156_454f_5054; // "IHAVEOPT"
const OPTION_REPLY_MAGIC: u64 = 0x0003_e889_0455_65a9;
const REQUEST_MAGIC: u32 = 0x2560_9513;
const SIMPLE_REPLY_MAGIC: u32 = 0x6744_6698;

/// Handshake flag: options one at a time, each answered (the only mode the client speaks).
const FLAG_FIXED_NEWSTYLE: u16 = 1;

const OPT_GO: u32 = 7;
const OPT_ABORT: u32 = 2;
const REP_ACK: u32 = 1;
const REP_INFO: u32 = 3;
/// Bit 31 of an option reply type: the server said no, the data is a message for humans.
const REP_ERR_BIT: u32 = 1 << 31;
const ERR_UNSUP: u32 = REP_ERR_BIT | 1;
const ERR_UNKNOWN: u32 = REP_ERR_BIT | 6;

const INFO_EXPORT: u16 = 0;
const INFO_BLOCK_SIZE: u16 = 3;

const CMD_READ: u16 = 0;
const CMD_WRITE: u16 = 1;
const CMD_DISC: u16 = 2;
const CMD_FLUSH: u16 = 3;
/// Per-request flag: the write must be on stable storage before the reply.
const CMD_FLAG_FUA: u16 = 1;

const FLAG_HAS_FLAGS: u16 = 1;
const FLAG_SEND_FLUSH: u16 = 1 << 2;
const FLAG_SEND_FUA: u16 = 1 << 3;
const FLAG_CAN_MULTI_CONN: u16 = 1 << 8;
/// What this server advertises: flush means fsync, FUA means sync before the reply, and all
/// connections share one file (so a flush after a reconnect covers the lost connection too).
const TRANSMISSION_FLAGS: u16 =
    FLAG_HAS_FLAGS | FLAG_SEND_FLUSH | FLAG_SEND_FUA | FLAG_CAN_MULTI_CONN;

const EINVAL: u32 = 22;
const EIO: u32 = 5;

/// The largest request payload accepted; larger ones get EINVAL (`nbd.rs` asks for at most
/// its 64 KiB chunk, so this only fences broken clients).
const MAX_PAYLOAD: u32 = 32 << 20;
/// Beyond this a write's payload is not even drained: the connection is closed instead of
/// reading a lie of a length.
const HARD_PAYLOAD_CAP: u32 = 256 << 20;

const REQUEST_LEN: usize = 28;
const REPLY_LEN: usize = 16;
const OPTION_HEADER_LEN: usize = 16;
const OPTION_REPLY_LEN: usize = 20;

fn proto(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn within(offset: u64, len: u32, size: u64) -> bool {
    offset.saturating_add(len as u64) <= size
}

/// Serves one client connection until `NBD_CMD_DISC`, stream EOF, or replacement by a newly
/// arrived peer while idle. Returns `(read_bytes, written, requests, replacement_stream)`.
fn serve_connection(
    listener: &TcpListener,
    stream: &mut TcpStream,
    file: &mut File,
    size: u64,
    export: &str,
) -> io::Result<(u64, u64, u64, Option<TcpStream>)> {
    let mut read_bytes = 0u64;
    let mut written = 0u64;
    let mut requests = 0u64;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));

    // Handshake: greeting with our handshake flags, then the client's (it must speak the
    // fixed newstyle, as the kernel's client does).
    let mut greeting = [0u8; 18];
    greeting[..8].copy_from_slice(&INIT_MAGIC.to_be_bytes());
    greeting[8..16].copy_from_slice(&OPTION_MAGIC.to_be_bytes());
    greeting[16..].copy_from_slice(&FLAG_FIXED_NEWSTYLE.to_be_bytes());
    stream.write_all(&greeting)?;
    let mut flags = [0u8; 4];
    stream.read_exact(&mut flags)?;
    if u32::from_be_bytes(flags) & 1 == 0 {
        return Err(proto("the client does not speak fixed newstyle"));
    }

    // Options, until `NBD_OPT_GO` names this server's export.
    loop {
        let Some((option, data)) = read_option(stream)? else {
            // The client hung up during the handshake; nothing was served.
            return Ok((0, 0, 0, None));
        };
        match option {
            OPT_GO => {
                // The data is the name-length-prefixed export name followed by the client's
                // list of wanted information (`NBD_REPLY_TYPE` u16s); the kernel's client
                // asks for INFO_EXPORT and INFO_BLOCK_SIZE. Only the name gates access here.
                let name = go_name(&data).ok_or_else(|| proto("malformed NBD_OPT_GO data"))?;
                if name != export.as_bytes() {
                    reply_option(stream, option, ERR_UNKNOWN, b"no such export")?;
                    continue;
                }
                let mut info = [0u8; 12];
                info[..2].copy_from_slice(&INFO_EXPORT.to_be_bytes());
                info[2..10].copy_from_slice(&size.to_be_bytes());
                info[10..].copy_from_slice(&TRANSMISSION_FLAGS.to_be_bytes());
                reply_option(stream, option, REP_INFO, &info)?;
                let mut sizes = [0u8; 14];
                sizes[..2].copy_from_slice(&INFO_BLOCK_SIZE.to_be_bytes());
                sizes[2..6].copy_from_slice(&1u32.to_be_bytes());
                sizes[6..10].copy_from_slice(&4096u32.to_be_bytes());
                sizes[10..].copy_from_slice(&MAX_PAYLOAD.to_be_bytes());
                reply_option(stream, option, REP_INFO, &sizes)?;
                reply_option(stream, option, REP_ACK, &[])?;
                break;
            }
            // The client gave up negotiating: acknowledge and end the session.
            OPT_ABORT => {
                reply_option(stream, option, REP_ACK, &[])?;
                return Ok((0, 0, 0, None));
            }
            _ => reply_option(stream, option, ERR_UNSUP, &[])?,
        }
    }

    // Transmission: one request at a time, each answered (simple replies only, like the
    // client sends). Poll with a short timeout between requests so a new boot replaces an
    // abruptly abandoned TCP peer instead of waiting forever on a silent socket.
    loop {
        let mut h = [0u8; REQUEST_LEN];
        let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
        loop {
            match stream.read(&mut h[..1]) {
                Ok(0) => return Ok((read_bytes, written, requests, None)),
                Ok(_) => break,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    match listener.accept() {
                        Ok((next, _)) => {
                            let _ = file.sync_all();
                            return Ok((read_bytes, written, requests, Some(next)));
                        }
                        Err(ae) if ae.kind() == io::ErrorKind::WouldBlock => continue,
                        Err(_) => continue,
                    }
                }
                Err(_) => return Ok((read_bytes, written, requests, None)),
            }
        }
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        if stream.read_exact(&mut h[1..]).is_err() {
            // The client is gone without a DISC (crash, reset): the session is over.
            return Ok((read_bytes, written, requests, None));
        }
        if h[..4] != REQUEST_MAGIC.to_be_bytes() {
            return Err(proto("bad magic in a request"));
        }
        let flags = u16::from_be_bytes([h[4], h[5]]);
        let cmd = u16::from_be_bytes([h[6], h[7]]);
        let handle = u64::from_be_bytes(h[8..16].try_into().expect("handle"));
        let offset = u64::from_be_bytes(h[16..24].try_into().expect("offset"));
        let length = u32::from_be_bytes(h[24..].try_into().expect("length"));
        requests += 1;
        match cmd {
            CMD_READ => {
                // A READ carries no payload, so an error reply cannot desynchronise the
                // stream: refuse and keep the connection.
                if length > MAX_PAYLOAD || !within(offset, length, size) {
                    reply(stream, EINVAL, handle, None)?;
                    continue;
                }
                let mut data = vec![0u8; length as usize];
                if seek_read(file, offset, &mut data).is_err() {
                    reply(stream, EIO, handle, None)?;
                    continue;
                }
                read_bytes += length as u64;
                reply(stream, 0, handle, Some(&data))?;
            }
            CMD_WRITE => {
                // The payload is consumed whatever we think of the request, so the error
                // reply leaves the connection in step. Past the hard cap the length cannot
                // be trusted at all: close instead of reading it.
                if length > HARD_PAYLOAD_CAP {
                    return Err(proto("a write whose length is beyond any sane payload"));
                }
                let mut data = vec![0u8; length as usize];
                stream.read_exact(&mut data)?;
                if length > MAX_PAYLOAD || !within(offset, length, size) {
                    reply(stream, EINVAL, handle, None)?;
                    continue;
                }
                if seek_write(file, offset, &data).is_err() {
                    reply(stream, EIO, handle, None)?;
                    continue;
                }
                written += length as u64;
                if flags & CMD_FLAG_FUA != 0 {
                    file.sync_data()?;
                }
                reply(stream, 0, handle, None)?;
            }
            CMD_FLUSH => {
                if file.sync_all().is_err() {
                    reply(stream, EIO, handle, None)?;
                    continue;
                }
                reply(stream, 0, handle, None)?;
            }
            // No reply, by the protocol; the summary goes out and the next client is accepted.
            CMD_DISC => return Ok((read_bytes, written, requests, None)),
            _ => reply(stream, EINVAL, handle, None)?,
        }
    }
}

/// Reads one option: its 16-byte header and data. `None` for a clean end of stream at a
/// header boundary (the client hung up during the handshake).
fn read_option(stream: &mut TcpStream) -> io::Result<Option<(u32, Vec<u8>)>> {
    let mut h = [0u8; OPTION_HEADER_LEN];
    match stream.read_exact(&mut h) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    if h[..8] != OPTION_MAGIC.to_be_bytes() {
        return Err(proto("bad magic in an option"));
    }
    let option = u32::from_be_bytes(h[8..12].try_into().expect("option"));
    let len = u32::from_be_bytes(h[12..].try_into().expect("length")) as usize;
    if len > 64 * 1024 {
        // Not a name any client of ours would send; drain nothing, close.
        return Err(proto("option data far too large"));
    }
    let mut data = vec![0u8; len];
    stream.read_exact(&mut data)?;
    Ok(Some((option, data)))
}

fn reply_option(stream: &mut TcpStream, option: u32, reply: u32, data: &[u8]) -> io::Result<()> {
    let mut r = [0u8; OPTION_REPLY_LEN];
    r[..8].copy_from_slice(&OPTION_REPLY_MAGIC.to_be_bytes());
    // Every reply carries the option it answers; the kernel's client refuses one that does
    // not ("an option reply to something we did not ask for").
    r[8..12].copy_from_slice(&option.to_be_bytes());
    r[12..16].copy_from_slice(&reply.to_be_bytes());
    r[16..].copy_from_slice(&(data.len() as u32).to_be_bytes());
    stream.write_all(&r)?;
    stream.write_all(data)
}

/// The export name in `NBD_OPT_GO`'s data: a 32-bit name length, the name, then the client's
/// wanted-information list (which this server does not gate access on).
fn go_name(data: &[u8]) -> Option<&[u8]> {
    if data.len() < 4 {
        return None;
    }
    let len = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if len > data.len() - 4 {
        return None;
    }
    Some(&data[4..4 + len])
}

fn reply(stream: &mut TcpStream, error: u32, handle: u64, data: Option<&[u8]>) -> io::Result<()> {
    let mut r = [0u8; REPLY_LEN];
    r[..4].copy_from_slice(&SIMPLE_REPLY_MAGIC.to_be_bytes());
    r[4..8].copy_from_slice(&error.to_be_bytes());
    r[8..].copy_from_slice(&handle.to_be_bytes());
    stream.write_all(&r)?;
    if let Some(data) = data {
        stream.write_all(data)?;
    }
    Ok(())
}

fn seek_read(file: &mut File, offset: u64, out: &mut [u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(out)
}

fn seek_write(file: &mut File, offset: u64, data: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(data)
}

/// Opens the image to serve, creating and formatting it with vibe-fs when missing (the way
/// `run`'s default disk and the scratch images are made). Returns the raw file, its size in
/// bytes and whether it was created now.
fn prepare_image(path: &Path, bytes: u64) -> io::Result<(File, u64, bool)> {
    let mut created = false;
    if !path.exists() {
        created = true;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut fs = host::create_image(path, bytes)
            .map_err(|e| io::Error::other(format!("{}: {e}", path.display())))?;
        fs.sync()
            .map_err(|e| io::Error::other(format!("{}: {e}", path.display())))?;
        drop(fs);
    }
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    let size = file.metadata()?.len();
    Ok((file, size, created))
}

/// Serves `image` (created and formatted when missing) on 127.0.0.1 in a background thread,
/// one client at a time. Returns the port it listens on.
pub(crate) fn spawn(image: &Path, bytes: u64, export: &str) -> Result<u16, String> {
    let (file, size, created) =
        prepare_image(image, bytes).map_err(|e| format!("{}: {e}", image.display()))?;
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let export = export.to_string();
    eprintln!(
        "nbd-serve: {} ({} MiB{}, {}), export {export:?} on 127.0.0.1:{port}",
        image.display(),
        size >> 20,
        if created {
            ", created and formatted"
        } else {
            ""
        },
        if size == bytes {
            "as asked"
        } else {
            "existing size kept"
        },
    );
    std::thread::Builder::new()
        .name("nbd-serve".into())
        .spawn(move || accept_loop(listener, file, size, &export))
        .map_err(|e| e.to_string())?;
    Ok(port)
}

/// Accepts clients one at a time until the listener is gone (the process ends).
fn accept_loop(listener: TcpListener, file: File, size: u64, export: &str) {
    let mut pending: Option<TcpStream> = None;
    loop {
        let mut s = match pending.take() {
            Some(s) => s,
            None => {
                let _ = listener.set_nonblocking(false);
                let Ok((s, _)) = listener.accept() else {
                    continue;
                };
                s
            }
        };
        let _ = s.set_nonblocking(false);
        let peer = s
            .peer_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| "?".into());
        // Each connection gets its own file handle so the seek cursors stay independent.
        let mut f = match file.try_clone() {
            Ok(f) => f,
            Err(e) => {
                eprintln!("nbd-serve: {peer}: {e}");
                continue;
            }
        };
        eprintln!("nbd-serve: {peer}: connected");
        let _ = listener.set_nonblocking(true);
        match serve_connection(&listener, &mut s, &mut f, size, export) {
            Ok((r, w, n, next)) => {
                let reason = if next.is_some() {
                    "replaced by new connection"
                } else {
                    "disconnected"
                };
                eprintln!(
                    "nbd-serve: {peer}: {reason}: {r} bytes read, {w} bytes written, {n} requests"
                );
                pending = next;
            }
            Err(e) => eprintln!("nbd-serve: {peer}: {e}"),
        }
    }
}

const HELP: &str = "\
cargo xtask nbd-serve [options]

Serves a disk image over NBD for a boot with `nbd=<ip>:<port>/<export>`: the newstyle
fixed handshake the kernel's client speaks, READ/WRITE/FLUSH (fsync)/DISC, one client at
a time, every request bounds-checked. The image is created and formatted with vibe-fs
when missing.

  --disk FILE         image to serve (default target/vibeos/disk.img; created 64 MiB)
  --listen ADDR:PORT  address to listen on (default 0.0.0.0:10809)
  --export NAME       the one export name served (default disk.img)
  --size MiB          image size when it has to be created (default 64)
";

/// `cargo xtask nbd-serve`: serves until killed.
pub fn main(args: &[String]) -> Result<ExitCode, String> {
    let mut disk = String::from("target/vibeos/disk.img");
    let mut listen = String::from("0.0.0.0:10809");
    let mut export = EXPORT.to_string();
    let mut size_mib = DEFAULT_SIZE_MIB;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--disk" => disk = it.next().ok_or("--disk needs a file")?.clone(),
            "--listen" => listen = it.next().ok_or("--listen needs ADDR:PORT")?.clone(),
            "--export" => export = it.next().ok_or("--export needs a name")?.clone(),
            "--size" => {
                size_mib = it
                    .next()
                    .ok_or("--size needs a size in MiB")?
                    .parse()
                    .map_err(|_| "bad --size")?;
            }
            "--help" | "-h" => {
                print!("{HELP}");
                return Ok(ExitCode::SUCCESS);
            }
            other => return Err(format!("unknown nbd-serve option '{other}' (see --help)")),
        }
    }
    let path = PathBuf::from(&disk);
    let (file, size, created) =
        prepare_image(&path, size_mib << 20).map_err(|e| format!("{}: {e}", path.display()))?;
    let listener = TcpListener::bind(&listen).map_err(|e| format!("{listen}: {e}"))?;
    eprintln!(
        "nbd-serve: export {export:?} of {} MiB from {} ({}) on {listen}; one client at a time",
        size >> 20,
        path.display(),
        if created {
            "created and formatted"
        } else {
            "existing image kept"
        },
    );
    accept_loop(listener, file, size, &export);
    Ok(ExitCode::SUCCESS)
}

/// The suite's end-to-end boot: the kernel's own `/data` test (`diskfs_data_mount`) against
/// this server, reached over QEMU user networking as `10.0.2.2:PORT`. Skipped by the caller
/// when there is no network or the boot is a filtered single-test run.
pub(crate) fn e2e_boot(o: &crate::Opts) -> Result<(), String> {
    let image = crate::root().join("target/vibeos/nbd-e2e.img");
    let port = spawn(&image, DEFAULT_SIZE_MIB << 20, EXPORT)?;
    eprintln!(
        "xtask: nbd-serve e2e: server on 127.0.0.1:{port}, booting the /data test against it"
    );
    let mut o2 = o.clone();
    o2.no_disk = true;
    o2.disk = None;
    o2.timeout = Some(o2.timeout.unwrap_or(120).max(120));
    let so = crate::screenshot::SessionOpts {
        append: format!("test=diskfs_data_mount nbd=10.0.2.2:{port}/{EXPORT}"),
        common: o2,
        ready: String::from("VIBEOS-TEST: PASS"),
        quiet: true,
    };
    let s = crate::screenshot::Session::start(&so)
        .map_err(|e| format!("the boot with nbd= did not pass: {e}"))?;
    let connected = s.find_serial("nbd0: connected");
    s.quit();
    match connected {
        Some(line) => {
            eprintln!("xtask: nbd-serve e2e: {line}");
            Ok(())
        }
        None => Err("the /data test passed but no nbd0 connection was logged".into()),
    }
}

// ------------------------------------------------------------------------------------------
// Tests: the server against a small client speaking the same handshake
// ------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// One request and its reply on the wire. `Ok(data)` on success (a READ's data
    /// included), `Err(code)` for an NBD error reply.
    type WireResult = Result<Vec<u8>, u32>;

    static HANDLES: AtomicU32 = AtomicU32::new(1);

    fn handle() -> u64 {
        HANDLES.fetch_add(1, Ordering::Relaxed) as u64
    }

    /// A fresh image served on an ephemeral port.
    fn server(name: &str, mib: u64) -> (u16, PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "vibeos-nbd-serve-{}-{name}.img",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let port = spawn(&path, mib << 20, "disk.img").expect("server starts");
        (port, path)
    }

    /// The pattern of a block: says where each byte sits.
    fn pattern(len: u32, salt: u8) -> Vec<u8> {
        (0..len)
            .map(|i| ((i * 31 + (i >> 8)) as u8) ^ salt)
            .collect()
    }

    #[derive(Debug)]
    struct Client {
        s: TcpStream,
        size: u64,
        flags: u16,
    }

    impl Client {
        /// Handshake with the server: greeting, client flags, `NBD_OPT_GO` with `export`,
        /// collecting the export size and flags from the INFO replies. `Err(code)` when the
        /// server refuses the export.
        fn connect(port: u16, export: &str) -> io::Result<Result<Client, u32>> {
            let s = TcpStream::connect(("127.0.0.1", port))?;
            let mut c = Client {
                s,
                size: 0,
                flags: 0,
            };
            let mut greeting = [0u8; 18];
            c.s.read_exact(&mut greeting)?;
            assert_eq!(&greeting[..8], &INIT_MAGIC.to_be_bytes());
            assert_eq!(&greeting[8..16], &OPTION_MAGIC.to_be_bytes());
            assert_ne!(
                u16::from_be_bytes([greeting[16], greeting[17]]) & 1,
                0,
                "the server must offer the fixed newstyle"
            );
            // Client flags: fixed newstyle, like the kernel's client sends.
            c.s.write_all(&1u32.to_be_bytes())?;
            // NBD_OPT_GO exactly as the kernel's client sends it: name length, name, then
            // the two wanted information types (INFO_EXPORT, INFO_BLOCK_SIZE).
            c.s.write_all(&OPTION_MAGIC.to_be_bytes())?;
            c.s.write_all(&OPT_GO.to_be_bytes())?;
            let data_len = (4 + export.len() + 6) as u32;
            c.s.write_all(&data_len.to_be_bytes())?;
            c.s.write_all(&(export.len() as u32).to_be_bytes())?;
            c.s.write_all(export.as_bytes())?;
            c.s.write_all(&2u16.to_be_bytes())?;
            c.s.write_all(&INFO_EXPORT.to_be_bytes())?;
            c.s.write_all(&INFO_BLOCK_SIZE.to_be_bytes())?;
            loop {
                let (reply, data) = c.option_reply()?;
                if reply & REP_ERR_BIT != 0 {
                    return Ok(Err(reply));
                }
                match reply {
                    REP_INFO if data.len() >= 12 && be16(&data) == INFO_EXPORT => {
                        c.size = be64(&data[2..10]);
                        c.flags = be16(&data[10..12]);
                    }
                    REP_INFO => {
                        // The block-size constraints: min 1, preferred 4096, max 32 MiB.
                        assert_eq!(be16(&data), INFO_BLOCK_SIZE);
                        assert_eq!(be32(&data[2..6]), 1);
                        assert_eq!(be32(&data[6..10]), 4096);
                        assert_eq!(be32(&data[10..14]), MAX_PAYLOAD);
                    }
                    REP_ACK => break,
                    other => panic!("unexpected option reply {other:#x}"),
                }
            }
            Ok(Ok(c))
        }

        fn option_reply(&mut self) -> io::Result<(u32, Vec<u8>)> {
            let mut h = [0u8; OPTION_REPLY_LEN];
            self.s.read_exact(&mut h)?;
            assert_eq!(&h[..8], &OPTION_REPLY_MAGIC.to_be_bytes());
            // Every reply names the option it answers (the kernel refuses one that does not).
            assert_eq!(be32(&h[8..12]), OPT_GO);
            let reply = u32::from_be_bytes(h[12..16].try_into().expect("reply"));
            let len = u32::from_be_bytes(h[16..].try_into().expect("length")) as usize;
            let mut data = vec![0u8; len];
            self.s.read_exact(&mut data)?;
            Ok((reply, data))
        }

        /// One request; `payload` is a WRITE's data, `len` a READ's size. `Ok(Ok(data))` for
        /// a success (a READ's data included), `Ok(Err(code))` for an error reply.
        fn request(
            &mut self,
            cmd: u16,
            fua: bool,
            handle: u64,
            offset: u64,
            payload: &[u8],
            len: u32,
        ) -> io::Result<WireResult> {
            let mut h = [0u8; REQUEST_LEN];
            h[..4].copy_from_slice(&REQUEST_MAGIC.to_be_bytes());
            h[4..6].copy_from_slice(&(if fua { CMD_FLAG_FUA } else { 0 }).to_be_bytes());
            h[6..8].copy_from_slice(&cmd.to_be_bytes());
            h[8..16].copy_from_slice(&handle.to_be_bytes());
            h[16..24].copy_from_slice(&offset.to_be_bytes());
            h[24..].copy_from_slice(&len.to_be_bytes());
            self.s.write_all(&h)?;
            if cmd == CMD_WRITE {
                self.s.write_all(payload)?;
            }
            if cmd == CMD_DISC {
                return Ok(Ok(Vec::new())); // no reply, by the protocol
            }
            let mut r = [0u8; REPLY_LEN];
            self.s.read_exact(&mut r)?;
            assert_eq!(&r[..4], &SIMPLE_REPLY_MAGIC.to_be_bytes());
            assert_eq!(&r[8..], &handle.to_be_bytes(), "the reply's handle");
            let error = u32::from_be_bytes([r[4], r[5], r[6], r[7]]);
            if error != 0 {
                return Ok(Err(error));
            }
            let mut out = Vec::new();
            if cmd == CMD_READ {
                out.resize(len as usize, 0);
                self.s.read_exact(&mut out)?;
            }
            Ok(Ok(out))
        }

        fn read(&mut self, offset: u64, len: u32) -> io::Result<WireResult> {
            self.request(CMD_READ, false, handle(), offset, &[], len)
        }

        fn write(&mut self, offset: u64, data: &[u8]) -> io::Result<WireResult> {
            let len = data.len() as u32;
            self.request(CMD_WRITE, false, handle(), offset, data, len)
        }

        fn flush(&mut self) -> io::Result<WireResult> {
            self.request(CMD_FLUSH, false, handle(), 0, &[], 0)
        }

        fn disc(&mut self) -> io::Result<WireResult> {
            self.request(CMD_DISC, false, handle(), 0, &[], 0)
        }
    }

    fn be16(b: &[u8]) -> u16 {
        u16::from_be_bytes([b[0], b[1]])
    }

    fn be32(b: &[u8]) -> u32 {
        u32::from_be_bytes([b[0], b[1], b[2], b[3]])
    }

    fn be64(b: &[u8]) -> u64 {
        b.iter().fold(0u64, |v, &x| (v << 8) | x as u64)
    }

    #[test]
    fn read_write_flush_round_trip() {
        let (port, image) = server("roundtrip", 8);
        let mut c = Client::connect(port, "disk.img").unwrap().unwrap();
        assert_eq!(c.size, 8 << 20, "the size from NBD_INFO_EXPORT");
        assert_ne!(c.flags & FLAG_HAS_FLAGS, 0);
        assert_ne!(c.flags & FLAG_SEND_FLUSH, 0);
        assert_ne!(c.flags & FLAG_SEND_FUA, 0);

        // Written through NBD, flushed (fsynced) and read back through NBD: byte for byte.
        let pat = pattern(8192, 7);
        c.write(1 << 20, &pat).unwrap().unwrap();
        c.flush().unwrap().unwrap();
        let back = c.read(1 << 20, pat.len() as u32).unwrap().unwrap();
        assert_eq!(back, pat);

        // A block that was never written reads as zeroes.
        let zeros = c.read(4 << 20, 512).unwrap().unwrap();
        assert!(zeros.iter().all(|&b| b == 0));

        // The flush reached the host file: the bytes are there without the server.
        let raw = std::fs::read(&image).unwrap();
        let at = (1 << 20) as usize;
        assert_eq!(&raw[at..at + pat.len()], &pat);
        let _ = std::fs::remove_file(&image);
    }

    #[test]
    fn fua_write_is_on_storage_before_its_reply() {
        let (port, image) = server("fua", 4);
        let mut c = Client::connect(port, "disk.img").unwrap().unwrap();
        let pat = pattern(4096, 9);
        // FUA: the server syncs before replying, so the file has it the moment we are told.
        c.request(CMD_WRITE, true, handle(), 0, &pat, pat.len() as u32)
            .unwrap()
            .unwrap();
        let raw = std::fs::read(&image).unwrap();
        assert_eq!(&raw[..pat.len()], &pat);
        let _ = std::fs::remove_file(&image);
    }

    #[test]
    fn out_of_range_and_oversized_requests_get_einval() {
        let (port, _) = server("range", 4);
        let mut c = Client::connect(port, "disk.img").unwrap().unwrap();
        let size = c.size;
        // Past the end, reading and writing.
        assert_eq!(
            c.read(size - 100, 200).unwrap(),
            Err(EINVAL),
            "a read past the end"
        );
        assert_eq!(
            c.write(size - 100, &[0u8; 200]).unwrap(),
            Err(EINVAL),
            "a write past the end"
        );
        // Larger than the server accepts at all (and the protocol's own 32 MiB fence).
        assert_eq!(c.read(0, MAX_PAYLOAD + 1).unwrap(), Err(EINVAL));
        // The connection is still usable after the refusals.
        let back = c.read(0, 512).unwrap().unwrap();
        assert_eq!(back.len(), 512);
    }

    #[test]
    fn disconnect_then_reconnect_serves_the_same_image() {
        let (port, _) = server("reconnect", 4);
        let mut c = Client::connect(port, "disk.img").unwrap().unwrap();
        c.write(4096, b"before the break").unwrap().unwrap();
        // A polite disconnect: no reply, and the server goes back to accepting.
        let _ = c.disc().unwrap();
        drop(c);
        // A new client finds everything the last one wrote (one shared file).
        let mut c2 = Client::connect(port, "disk.img").unwrap().unwrap();
        let back = c2.read(4096, 16).unwrap().unwrap();
        assert_eq!(&back, b"before the break");
    }

    #[test]
    fn a_wrong_export_is_refused_with_the_server_saying_so() {
        let (port, _) = server("wrongexport", 4);
        let r = Client::connect(port, "no-such-export").unwrap();
        assert_eq!(r.unwrap_err(), ERR_UNKNOWN);
    }

    #[test]
    fn stale_idle_client_is_replaced_by_new_connection() {
        let (port, image) = server("stale-replace", 4);
        let mut stale = Client::connect(port, "disk.img").unwrap().unwrap();
        stale.write(4096, b"from-first-boot").unwrap().unwrap();
        // Keep `stale` open and silent (simulating a hard phone reset without TCP FIN).
        let mut next = Client::connect(port, "disk.img").unwrap().unwrap();
        next.s
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let back = next.read(4096, 15).unwrap().unwrap();
        assert_eq!(&back, b"from-first-boot");
        drop(next);
        drop(stale);
        let _ = std::fs::remove_file(&image);
    }
}
