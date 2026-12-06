//! `vibe-rt`: the vibeOS userspace runtime (`#![no_std]` + `alloc`, target
//! `aarch64-unknown-none`).
//!
//! Provides the process entry point, a global allocator, `print!`/`println!`, a panic handler
//! (logs message + location, exits with `vibe_abi::EXIT_PANIC`) and safe, RAII wrappers around
//! every system call.
//!
//! | module | what |
//! |---|---|
//! | [`process`] | `Command` (spawn with args + handles), `Process` (wait/kill/info), `exit`, `args`, startup handles |
//! | [`thread`] | `spawn`, `Builder` (stack size, CPU pinning), `JoinHandle::join`, `yield_now`, `sleep` |
//! | [`sync`] | futex `Mutex`, `Condvar`, `Once` |
//! | [`handle`] | `Handle` (closes on drop), `wait_many`, `AsHandle` |
//! | [`channel`] | `Channel` (bytes + handles; typed `send`/`receive` via [`msg`]) |
//! | [`msg`] | tiny little-endian `Encoder`/`Decoder` + `Message` trait for protocols |
//! | [`service`] | `register(name) -> Listener`, `connect(name) -> Channel` |
//! | [`vmo`] | `Vmo` (anonymous / file memory), `Mapping` (unmaps on drop) |
//! | [`fs`] | std-like files: `File` (`open`/`create`/`options`, read/write/seek/`set_len`/`sync_all`/`metadata`), `read`, `read_to_string`, `write`, `append`, `copy`, `create_dir_all`, `remove_*`, `rename`, `metadata`, `read_dir`, `statfs`, `sync`, `BufReader`/`BufWriter`, `path` helpers; zero-copy `File::vmo` / `map_static` |
//! | [`display`] | `Display` (info, `map_framebuffer`, `present`, pacing, cursor), `Framebuffer` |
//! | [`input`] | `InputQueue` (`read`, `devices`), `InputEvent`, evdev codes, US keymap |
//! | [`time`] | `Instant`, `Duration`, `sleep`, wall clock (`wall_clock_ns`, `DateTime`) |
//! | [`sysinfo`] | `system()`, `processes()`, `threads()`, `Timer`, `poweroff` |
//! | [`io`] | `print!`, `println!`, `Stream` (byte stream over console / channel), `Read` / `Write` traits |
//! | [`random`] | cryptographically secure random bytes from the kernel CSPRNG (`fill`, `u64`, `available`; fails closed) |
//! | [`tls`] | TLS 1.3 client streams over TCP (`TlsStream`), the system trust store, `HttpsConnector` for `vibe_http` |
//! | [`net`] | std-like sockets: `TcpStream`, `TcpListener`, `UdpSocket`, `PingSocket`, addresses, `ToSocketAddrs`, DNS resolver, interface info |
//! | [`tty`] | terminal control channel: window size, Ctrl-C (`Control`, `Notice`) |
//! | [`session`] | the terminal side: run a program on streams + control channel (`Session`, `Child`), or to completion (`capture`) |
//! | [`env`] | working directory and environment variables, inherited by children (`current_dir`, `var`, ...) |
//! | [`lineedit`] | line editor state machine (keys in, edited line and terminal output out; history, completion) |
//! | [`cli`] | command-line programs: standard streams, buffered output, catching Ctrl-C |
//! | [`sys`] | raw syscalls |
//!
//! # Writing a program
//!
//! 1. `cargo new --vcs none user/hello` and set in `user/hello/Cargo.toml`:
//!    ```toml
//!    [package]
//!    name = "hello"
//!    version.workspace = true
//!    edition.workspace = true
//!
//!    [[bin]]
//!    name = "hello"
//!    test = false
//!    bench = false
//!
//!    [dependencies]
//!    vibe-rt = { workspace = true }
//!    ```
//! 2. `user/hello/src/main.rs`:
//!    ```ignore
//!    #![no_std]
//!    #![no_main]
//!    extern crate alloc;
//!    use vibe_rt::println;
//!
//!    vibe_rt::entry!(main);
//!
//!    fn main() {
//!        println!("hello from pid {}", vibe_rt::process::pid());
//!    }
//!    ```
//!    `main` may return `()`, `i32` (exit code) or `Result<(), E: Debug>`.
//! 3. That's it: every crate under `user/` is a workspace member, built by `cargo xtask build`
//!    for `aarch64-unknown-none` and installed as `/bin/<name>` in the system image. Run it
//!    with `Command::new("/bin/hello").spawn()`.
//!
//! The linker flags (static, page-separated segments so text is mapped zero-copy and W^X
//! holds) come from `.cargo/config.toml` for the `aarch64-unknown-none` target.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod channel;
pub mod cli;
pub mod display;
pub mod env;
pub mod error;
pub mod fs;
pub mod handle;
pub mod heap;
pub mod initctl;
pub mod input;
pub mod io;
pub mod lineedit;
pub mod msg;
pub mod net;
pub mod process;
pub mod random;
pub mod secret;
pub mod service;
pub mod session;
pub mod start;
pub mod sync;
pub mod sys;
pub mod sysinfo;
pub mod thread;
pub mod time;
pub mod tls;
pub mod tty;
pub mod vmo;

pub use error::{Error, Result};
pub use handle::{AsHandle, Handle};
pub use vibe_abi as abi;

/// Instruction capabilities shared by all CPUs (`abi::cpu_features` bits), cached
/// once per process. An unavailable topic or malformed reply conservatively selects
/// software. The kernel guarantees these bits remain valid after CPU migration.
pub fn cpu_features() -> u64 {
    static FEATURES: sync::Once<u64> = sync::Once::new();
    *FEATURES.get_or_init(|| {
        let mut bits = 0u64;
        match sys::sys_info(
            abi::info::CPU_FEATURES,
            &mut bits as *mut u64 as *mut u8,
            core::mem::size_of::<u64>(),
        ) {
            Ok(8) => bits,
            _ => 0,
        }
    })
}
