//! Process creation and the startup protocol.
//!
//! The main thread starts at the ELF entry with `x0` pointing to a `vibe_abi::StartupInfo`
//! placed at the top of its stack, followed by the handle array and the argument blob:
//!
//! ```text
//! stack top ->  [args blob (NUL separated)] [handles: u32 * n] [StartupInfo]  <- x0
//!               sp = x0 rounded down to 16, stack grows down from there
//! ```

use alloc::sync::Arc;
use alloc::vec::Vec;

use vibe_abi::{STARTUP_MAGIC, STARTUP_VERSION, StartupInfo, fs as vfs, limits, vm as prot};

use super::Process;
use super::elf;
use super::usercopy::{bytes_of, slice_bytes};
use crate::fs;
use crate::object::vmo::Vmo;
use crate::object::{Error, HandleEntry, KResult};

pub struct Request<'a> {
    /// Absolute path of the executable.
    pub path: &'a str,
    /// NUL-separated arguments.
    pub args: &'a [u8],
    /// Handles moved into the child, in order.
    pub handles: Vec<HandleEntry>,
    /// Process name (default: last path component).
    pub name: Option<&'a [u8]>,
    pub parent: u64,
    pub cpu: Option<usize>,
}

pub fn spawn(req: Request) -> KResult<Arc<Process>> {
    if req.args.len() > limits::ARGS_MAX || req.handles.len() > limits::SPAWN_HANDLES_MAX {
        return Err(Error::INVALID);
    }
    // Kept open while loading: replacing or deleting the file meanwhile does not free it.
    let node = fs::OpenNode::new(req.path)?;
    if node.kind() != vfs::KIND_FILE {
        return Err(Error::BAD_ELF);
    }
    let size = node.size() as usize;
    let default_name = req.path.rsplit('/').next().unwrap_or(req.path).as_bytes();
    let name = req.name.filter(|n| !n.is_empty()).unwrap_or(default_name);
    let p = Process::new(name, req.parent)?;

    let read = |off: usize, buf: &mut [u8]| -> KResult<()> {
        match node.read_at(off as u64, buf)? {
            n if n == buf.len() => Ok(()),
            _ => Err(Error::BAD_ELF),
        }
    };
    let img = elf::Image {
        data: &read,
        size,
        // Zero-copy only: other filesystems' VMOs are copies, the loader reads instead.
        vmo: if node.zero_copy() {
            node.vmo().ok().filter(|v| v.is_physical())
        } else {
            None
        },
    };
    let entry = elf::load(&p.vm, &img)?;

    // Main stack (lazily committed, guard gap below).
    let stack_size = limits::MAIN_STACK_SIZE;
    let stack = Vmo::new_anon(stack_size)?;
    let rw = prot::READ | prot::WRITE;
    let base = p.vm.map(stack.clone(), 0, stack_size, rw, rw, None, true)?;

    let mut values: Vec<u32> = Vec::with_capacity(req.handles.len());
    for h in req.handles {
        values.push(p.add_handle_entry(h)?);
    }
    let argc = if req.args.is_empty() {
        0
    } else {
        req.args.split(|&b| b == 0).count() as u32
    };

    let info_size = core::mem::size_of::<StartupInfo>();
    let handles_bytes = slice_bytes(&values);
    let total = (req.args.len() + handles_bytes.len() + info_size).next_multiple_of(16);
    let block_off = stack_size - total;
    let block = base + block_off;
    let handles_addr = block + info_size;
    let args_addr = handles_addr + handles_bytes.len();
    let info = StartupInfo {
        magic: STARTUP_MAGIC,
        version: STARTUP_VERSION,
        pid: p.pid(),
        args: args_addr as u64,
        args_len: req.args.len() as u64,
        argc,
        handle_count: values.len() as u32,
        handles: handles_addr as u64,
        stack_base: base as u64,
        stack_size: stack_size as u64,
    };
    stack.write(block_off, bytes_of(&info))?;
    stack.write(block_off + info_size, handles_bytes)?;
    stack.write(block_off + info_size + handles_bytes.len(), req.args)?;

    let sp = (block as u64) & !15;
    p.create_thread(entry as u64, sp, block as u64, req.cpu)?;
    Ok(p)
}
