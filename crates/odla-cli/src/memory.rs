//! On macOS malloc keeps large request buffers resident long after a turn.
//! Map them directly so idle sessions give those pages back to the OS.
use std::alloc::{GlobalAlloc, Layout, System};
use std::os::unix::process::CommandExt;

use odla_core::paths;

/// Has malloc give back the pages of small buffers, too, instead of keeping more
/// of them than an idle session uses. Nothing that can be called later does that:
/// `malloc_zone_pressure_relief` gives back nothing. Apple doesn't document it.
pub const SPARING: &str = "MallocSpaceEfficient";

/// Start this process again with [`SPARING`], as malloc reads it only at the start.
/// Call it first: there must be no other threads yet.
pub fn spare() {
    if std::env::var_os(SPARING).is_some() {
        // Not for the commands that we run.
        // SAFETY: there are no other threads.
        unsafe { std::env::remove_var(SPARING) };
        return;
    }
    let Ok(binary) = paths::executable() else { return };
    let mut arguments = std::env::args_os();
    let mut command = std::process::Command::new(binary);
    if let Some(name) = arguments.next() {
        command.arg0(name);
    }
    // This returns only if it fails. Then it just takes more memory.
    let _ = command.args(arguments).env(SPARING, "1").exec();
}

#[global_allocator]
static ALLOCATOR: Allocator = Allocator;

struct Allocator;

const LARGE: usize = 32 * 1024;

fn mapped(layout: Layout) -> bool {
    layout.size() >= LARGE && layout.align() <= 4096
}

// SAFETY: mmap returns page-aligned memory (at least 4096 on macOS).
// The same layout selects the same allocator on deallocation.
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if !mapped(layout) {
            return unsafe { System.alloc(layout) };
        }
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                layout.size(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            std::ptr::null_mut()
        } else {
            ptr.cast()
        }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if mapped(layout) {
            // Anonymous pages are already zeroed. Don't fault them all in.
            unsafe { self.alloc(layout) }
        } else {
            unsafe { System.alloc_zeroed(layout) }
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if mapped(layout) {
            unsafe { libc::munmap(ptr.cast(), layout.size()) };
        } else {
            unsafe { System.dealloc(ptr, layout) };
        }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // Keep malloc's in-place resize for small buffers. Crossing the
        // threshold needs a copy, just like resizing a mapping.
        let next = unsafe { Layout::from_size_align_unchecked(size, layout.align()) };
        if !mapped(layout) && !mapped(next) {
            return unsafe { System.realloc(ptr, layout, size) };
        }
        let new = unsafe { self.alloc(next) };
        if !new.is_null() {
            unsafe {
                std::ptr::copy_nonoverlapping(ptr, new, size.min(layout.size()));
                self.dealloc(ptr, layout);
            }
        }
        new
    }
}

#[test]
fn resize_across_mapping_boundary() {
    let mut bytes = vec![7u8; LARGE - 1];
    bytes.push(8);
    bytes.resize(3 * LARGE, 9);
    assert_eq!(&bytes[LARGE - 2..=LARGE], &[7, 8, 9]);
    bytes.truncate(100);
    bytes.shrink_to_fit();
    assert_eq!(bytes, [7; 100]);
}
