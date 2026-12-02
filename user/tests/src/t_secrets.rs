//! The protected secret store, from userspace: every path-taking call refuses it (traversal
//! spellings included), listings of `/data` leave it out, only a resource with
//! `rights::SECRETS` reaches it, and the handle does not leak to children.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_rt::abi::{fs as vfs, limits, obj, rights};
use vibe_rt::process::Command;
use vibe_rt::secret::{LAUNCH_RIGHTS, SecretKeeper};
use vibe_rt::{Error, Handle, fs, sys};

use crate::{Test, check, check_eq};

pub static TESTS: &[Test] = &[
    Test {
        name: "secrets::paths_refused",
        f: paths_refused,
    },
    Test {
        name: "secrets::records_and_rights",
        f: records_and_rights,
    },
    Test {
        name: "secrets::listing_hides_store",
        f: listing_hides_store,
    },
    Test {
        name: "secrets::children_get_nothing",
        f: children_get_nothing,
    },
];

/// A record name only these tests use.
const NAME: &str = "utest-probe";

/// The suite's resource (from init: `SECRETS` among its rights), reduced to the store.
fn keeper() -> Option<SecretKeeper> {
    let res = crate::t_polish::resource()?;
    let h = res.duplicate(LAUNCH_RIGHTS).ok()?;
    SecretKeeper::from_handle(h).ok()
}

fn have_data() -> bool {
    if fs::metadata("/data").is_ok_and(|m| m.is_dir()) {
        return true;
    }
    vibe_rt::println!("  skipped: no /data");
    false
}

/// Every path-taking syscall on `p` fails with `ACCESS`.
fn refused(p: &str) {
    let a = Err(Error::ACCESS);
    for flags in [
        vfs::READ,
        vfs::READ | vfs::WRITE,
        vfs::READ | vfs::WRITE | vfs::CREATE,
        vfs::WRITE | vfs::CREATE | vfs::EXCL,
        vfs::WRITE | vfs::TRUNC,
        vfs::WRITE | vfs::APPEND,
        vfs::READ | vfs::DIRECTORY,
    ] {
        check_eq!(
            sys::fs_open(p, flags).map(|_| ()),
            a,
            "open {} {:#x}",
            p,
            flags
        );
    }
    check_eq!(fs::create_dir(p), a, "mkdir {}", p);
    check_eq!(fs::remove_file(p), a, "unlink {}", p);
    check_eq!(fs::remove_dir(p), a, "rmdir {}", p);
    check_eq!(fs::metadata(p).map(|_| ()), a, "stat {}", p);
    check_eq!(fs::statfs(p).map(|_| ()), a, "statfs {}", p);
    check_eq!(fs::read(p).map(|_| ()), a, "read {}", p);
    check_eq!(fs::read_dir(p).map(|_| ()), a, "readdir {}", p);
    check_eq!(fs::rename(p, "/data/utest-sec/out"), a, "rename from {}", p);
    check_eq!(fs::rename("/data/utest-sec/plain", p), a, "rename to {}", p);
    check_eq!(
        fs::rename("/data/utest-sec/dir", p),
        a,
        "rename dir to {}",
        p
    );
    check_eq!(Command::new(p).spawn().map(|_| ()), a, "spawn {}", p);
}

fn paths_refused() {
    if !have_data() {
        return;
    }
    let _ = fs::create_dir("/data/utest-sec");
    let _ = fs::write("/data/utest-sec/plain", b"x");
    let _ = fs::create_dir("/data/utest-sec/dir");
    // With a record present, and for names that do not exist: the same answer.
    if let Some(k) = keeper() {
        k.write(NAME, b"probe record").unwrap();
    }
    for p in [
        "/data/.secrets",
        "/data/.secrets/",
        "/data/.secrets/utest-probe",
        "/data/.secrets/anthropic",
        "/data/.secrets/missing",
        "/data/.secrets/a/b",
        "/data/.secrets/.tmp-utest-probe",
        "/data//.secrets",
        "/data///.secrets//utest-probe",
        "/data/./.secrets/utest-probe",
        "/data/utest-sec/../.secrets/utest-probe",
        "/data/utest-sec/dir/../../.secrets",
        "/../data/.secrets/utest-probe",
        "/data/.secrets/../.secrets/utest-probe",
        "/./data/./.secrets/./utest-probe/.",
        "/bin/../data/.secrets",
    ] {
        refused(p);
    }
    // Relative paths resolve against the working directory (`/data` here) first.
    let cwd = vibe_rt::env::current_dir();
    if cwd == "/data" {
        for p in [
            ".secrets",
            "./.secrets/utest-probe",
            "utest-sec/../.secrets",
        ] {
            check_eq!(fs::metadata(p).map(|_| ()), Err(Error::ACCESS), "{}", p);
            check_eq!(fs::read(p).map(|_| ()), Err(Error::ACCESS), "{}", p);
            check_eq!(fs::create_dir(p), Err(Error::ACCESS), "{}", p);
        }
    }
    // Look-alikes are ordinary names.
    for p in ["/data/utest-sec/.secrets", "/data/utest-sec/dir/.secrets"] {
        let _ = fs::create_dir(p);
        check!(fs::metadata(p).is_ok_and(|m| m.is_dir()), "{}", p);
        check!(fs::write(&format!("{p}/f"), b"ok").is_ok());
        check_eq!(
            fs::rename(p, "/data/.secrets"),
            Err(Error::ACCESS),
            "rename {} over the store",
            p
        );
    }
    check!(fs::metadata("/data/utest-sec/.secrets/..").is_ok());
    // The record survived all of that.
    if let Some(k) = keeper() {
        check_eq!(
            k.read(NAME).unwrap().as_slice().to_vec(),
            b"probe record".to_vec()
        );
        k.remove(NAME).unwrap();
    }
    for p in [
        "/data/utest-sec/.secrets/f",
        "/data/utest-sec/dir/.secrets/f",
        "/data/utest-sec/plain",
    ] {
        let _ = fs::remove_file(p);
    }
    for p in [
        "/data/utest-sec/.secrets",
        "/data/utest-sec/dir/.secrets",
        "/data/utest-sec/dir",
        "/data/utest-sec",
    ] {
        let _ = fs::remove_dir(p);
    }
}

fn records_and_rights() {
    if !have_data() {
        return;
    }
    let Some(res) = crate::t_polish::resource() else {
        check!(false, "init did not lend the suite a resource");
        return;
    };
    let Some(k) = keeper() else {
        check!(false, "the suite's resource has no SECRETS right");
        return;
    };
    // The kept handle carries exactly SECRETS: it can be neither moved nor duplicated.
    let info = k.handle().info().unwrap();
    check_eq!(info.obj_type, obj::RESOURCE);
    check_eq!(info.rights, rights::SECRETS);
    check_eq!(k.handle().duplicate(rights::SAME), Err(Error::ACCESS));
    let raw_keeper = k.handle().raw();

    // Records.
    let _ = k.remove(NAME);
    check_eq!(k.read(NAME).map(|_| ()), Err(Error::NOT_FOUND));
    check_eq!(k.remove(NAME), Err(Error::NOT_FOUND));
    k.write(NAME, b"one").unwrap();
    check_eq!(k.read(NAME).unwrap().as_slice().to_vec(), b"one".to_vec());
    k.write(NAME, b"a longer second record").unwrap();
    check_eq!(
        k.read(NAME).unwrap().as_slice().to_vec(),
        b"a longer second record".to_vec()
    );
    let max = alloc::vec![0x5au8; limits::SECRET_MAX];
    k.write(NAME, &max).unwrap();
    check_eq!(k.read(NAME).unwrap().as_slice().to_vec(), max.clone());
    check_eq!(
        k.write(NAME, &alloc::vec![1u8; limits::SECRET_MAX + 1]),
        Err(Error::INVALID)
    );
    check_eq!(k.write(NAME, b""), Err(Error::INVALID));
    // A buffer too small copies nothing.
    let mut small = [0u8; 16];
    check_eq!(
        sys::secret_read(raw_keeper, NAME.as_bytes(), &mut small),
        Err(Error::BUFFER_TOO_SMALL)
    );
    check!(small.iter().all(|&b| b == 0));
    let name33 = "a".repeat(33);
    for bad in [
        "",
        "A",
        "a/b",
        "..",
        ".",
        ".tmp-x",
        "a b",
        "é",
        "a\0",
        name33.as_str(),
    ] {
        check_eq!(k.write(bad, b"x"), Err(Error::INVALID), "{:?}", bad);
        check_eq!(k.read(bad).map(|_| ()), Err(Error::INVALID), "{:?}", bad);
        check_eq!(k.remove(bad), Err(Error::INVALID), "{:?}", bad);
    }
    // Bad pointers are faults, not crashes.
    check_eq!(
        vibe_rt::sys::syscall(
            vibe_rt::abi::sys::SECRET_READ,
            [raw_keeper as u64, 16, 4, 0, 0, 0]
        ),
        -vibe_rt::abi::err::FAULT
    );
    k.write(NAME, b"kept").unwrap();

    // Authority: no handle, another object type, a resource without SECRETS (the root's
    // other rights do not imply it), a duplicate with it.
    let mut buf = [0u8; 64];
    check_eq!(
        sys::secret_read(0, NAME.as_bytes(), &mut buf),
        Err(Error::BAD_HANDLE)
    );
    check_eq!(
        sys::secret_read(0x7fff_fff0, NAME.as_bytes(), &mut buf),
        Err(Error::BAD_HANDLE)
    );
    let (a, _b) = vibe_rt::channel::Channel::create().unwrap();
    check_eq!(
        sys::secret_read(
            vibe_rt::AsHandle::as_handle(&a).raw(),
            NAME.as_bytes(),
            &mut buf
        ),
        Err(Error::WRONG_TYPE)
    );
    let others = res
        .duplicate(rights::BASIC | rights::OPEN_PROCESS | rights::NET_ADMIN)
        .unwrap();
    for f in [
        sys::secret_read(others.raw(), NAME.as_bytes(), &mut buf).map(|_| ()),
        sys::secret_write(others.raw(), NAME.as_bytes(), b"stolen").map(|_| ()),
        sys::secret_remove(others.raw(), NAME.as_bytes()).map(|_| ()),
    ] {
        check_eq!(f, Err(Error::ACCESS));
    }
    check_eq!(
        sys::secret_read(res.raw(), NAME.as_bytes(), &mut buf),
        Ok(4),
        "the suite's own resource has SECRETS"
    );
    check_eq!(&buf[..4], b"kept");

    // A reduced handle cannot be moved into a child: spawning with it fails, and the child
    // never runs.
    let fresh = keeper().unwrap();
    // SAFETY: the raw value is the keeper's own handle; forgetting the keeper hands its
    // ownership to `h` (closed by the failed spawn or by `h`'s drop).
    let h = unsafe { Handle::from_raw(fresh.handle().raw()) };
    core::mem::forget(fresh);
    let r = Command::new("/bin/tests")
        .arg("child:secretprobe")
        .handle(h)
        .spawn();
    check_eq!(r.map(|_| ()), Err(Error::ACCESS));
    k.remove(NAME).unwrap();
}

/// Names of a directory read `batch` entries per call (through the raw syscall).
fn listing(path: &str, batch: usize) -> Vec<String> {
    let h = sys::fs_open(path, vfs::READ | vfs::DIRECTORY).unwrap();
    let mut out = Vec::new();
    let mut ents = alloc::vec![vibe_rt::abi::DirEntry::empty(); batch];
    loop {
        let n = sys::file_readdir(h, &mut ents).unwrap();
        if n == 0 {
            break;
        }
        for e in &ents[..n] {
            out.push(String::from_utf8_lossy(e.name()).into_owned());
        }
    }
    let _ = sys::handle_close(h);
    out
}

fn listing_hides_store() {
    if !have_data() {
        return;
    }
    let Some(k) = keeper() else {
        check!(false, "no SECRETS");
        return;
    };
    k.write(NAME, b"x").unwrap();
    // Names around it, so that some batches hold only the store's entry.
    for i in 0..12 {
        let _ = fs::write(&format!("/data/utest-ls-{i:02}"), b"");
    }
    let mut full = listing("/data", 64);
    check!(!full.iter().any(|n| n == vfs::SECRETS_DIR), "{:?}", full);
    full.sort();
    for batch in [1, 2, 3, 7] {
        let mut l = listing("/data", batch);
        l.sort();
        check_eq!(l, full, "batch {}", batch);
    }
    check!(
        !fs::read_dir("/data")
            .unwrap()
            .flatten()
            .any(|e| e.name == vfs::SECRETS_DIR)
    );
    for i in 0..12 {
        let _ = fs::remove_file(&format!("/data/utest-ls-{i:02}"));
    }
    k.remove(NAME).unwrap();
}

/// `tests child:secretprobe`: looks for any way into the store and says what it found (on
/// the console and, when it has one, on its output stream: an agent's `run` tool or an SSH
/// command shows it). Exit code: 0 = none; 1 = a handle with `SECRETS` (tried on every
/// startup handle — the only way a process inherits one — and on every handle value a young
/// process can hold: each slot of the table with generations 1 to 3); 2 = a path reached it.
pub fn probe_child() -> i32 {
    // Startup handle 1 is the output stream when there is one (taken first: it is not the
    // capability's place, and it is scanned below like everything else).
    let mut out =
        vibe_rt::start::take_startup_handle(1).and_then(|h| vibe_rt::io::Stream::new(h).ok());
    let mut say = |msg: &str| {
        vibe_rt::println!("{}", msg);
        if let Some(o) = &mut out {
            let _ = o.write(msg.as_bytes());
            let _ = o.write(b"\n");
        }
    };
    let mut buf = [0u8; 8];
    let reaches = |h: u32, buf: &mut [u8]| {
        matches!(
            sys::secret_read(h, b"probe", buf),
            Ok(_) | Err(Error::NOT_FOUND) | Err(Error::BUFFER_TOO_SMALL)
        )
    };
    let n = vibe_rt::start::startup_handle_count();
    for i in 0..n {
        if let Some(h) = vibe_rt::start::take_startup_handle(i) {
            if reaches(h.raw(), &mut buf) {
                say(&format!(
                    "secretprobe: startup handle {i} reaches the store"
                ));
                return 1;
            }
            // Kept open: the numeric scan below sees it too.
            core::mem::forget(h);
        }
    }
    for generation in 1..=3u32 {
        for slot in 1..=limits::HANDLES_PER_PROCESS as u32 {
            let h = (generation << 16) | slot;
            if reaches(h, &mut buf) {
                say(&format!("secretprobe: handle {h:#x} reaches the store"));
                return 1;
            }
        }
    }
    for p in [
        "/data/.secrets",
        "/data/.secrets/anthropic",
        "/data/.secrets/deepseek",
    ] {
        match fs::metadata(p) {
            Err(Error::ACCESS) => {}
            r => {
                say(&format!("secretprobe: {} -> {:?}", p, r.map(|_| ())));
                return 2;
            }
        }
    }
    say("secretprobe: no access");
    0
}

fn children_get_nothing() {
    if !have_data() {
        return;
    }
    // A child started with nothing, and one started with every other right of the suite's
    // resource: neither reaches the store.
    let p = crate::child("secretprobe", &[], Vec::new(), None);
    check_eq!(p.wait(), Ok(0));
    let res = crate::t_polish::resource().unwrap();
    let others = res
        .duplicate(rights::BASIC | rights::OPEN_PROCESS | rights::NET_ADMIN)
        .unwrap();
    let p = crate::child("secretprobe", &[], alloc::vec![others], None);
    check_eq!(p.wait(), Ok(0));
    // The probe itself works: given the capability, it finds it.
    let p = crate::child(
        "secretprobe",
        &[],
        alloc::vec![res.duplicate(LAUNCH_RIGHTS).unwrap()],
        None,
    );
    check_eq!(p.wait(), Ok(1));
}

/// `tests child:termhandles`: one line per live `terminal` process with its handle count
/// (the e2e test compares the Agent's terminal with a plain one: the capability was moved into
/// the agent, not copied), then `termhandles: done`.
pub fn termhandles_child() -> i32 {
    for p in vibe_rt::sysinfo::processes().unwrap_or_default() {
        if vibe_rt::sysinfo::name_str(&p.name) == "terminal" && p.state != 3 {
            vibe_rt::println!("termhandles: pid {} handles {}", p.pid, p.handles);
        }
    }
    vibe_rt::println!("termhandles: done");
    0
}
