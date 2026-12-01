//! Kernel command line (`/chosen/bootargs`, set with QEMU `-append`).
//! Whitespace-separated `flag` or `key=value` tokens.

use crate::sync::Once;

static ARGS: Once<&'static str> = Once::new();

pub fn init(args: &'static str) {
    let _ = ARGS.set(args);
}

pub fn get() -> &'static str {
    ARGS.get().copied().unwrap_or("")
}

/// True if `name` appears as a flag or as the key of `name=value`.
pub fn has(name: &str) -> bool {
    get()
        .split_whitespace()
        .any(|t| t == name || t.split_once('=').is_some_and(|(k, _)| k == name))
}

/// Value of `name=value`.
pub fn value(name: &str) -> Option<&'static str> {
    get().split_whitespace().find_map(|t| {
        t.split_once('=')
            .filter(|(k, _)| *k == name)
            .map(|(_, v)| v)
    })
}
