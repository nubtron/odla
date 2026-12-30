//! Waits in the place of an idle odla. The waiting itself is Unix-only:
//! it takes over the process and its open files, which Windows has no
//! equivalent of, so there the ghost only says so.

#[cfg(unix)]
#[path = "odla-ghost/unix.rs"]
mod unix;

#[cfg(unix)]
fn main() {
    unix::main()
}

#[cfg(not(unix))]
fn main() {
    eprintln!("odla-ghost is not supported on Windows: sleep needs a Unix process replacement.");
    std::process::exit(2);
}
