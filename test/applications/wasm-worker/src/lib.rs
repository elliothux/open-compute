#![no_std]

use core::arch::wasm32;
use core::panic::PanicInfo;

#[panic_handler]
fn panic(_info: &PanicInfo<'_>) -> ! {
    wasm32::unreachable()
}

#[link(wasm_import_module = "env")]
unsafe extern "C" {
    fn host_scale(value: i32) -> i32;
    fn host_record(value: i32);
}

static mut SCRATCH: [u8; 4096] = [0; 4096];

#[unsafe(no_mangle)]
pub extern "C" fn add(a: i32, b: i32) -> i32 {
    a.wrapping_add(b)
}

#[unsafe(no_mangle)]
pub extern "C" fn scaled_sum(a: i32, b: i32) -> i32 {
    let sum = a.wrapping_add(b);
    let scaled = unsafe { host_scale(sum) };
    unsafe { host_record(scaled) };
    scaled
}

#[unsafe(no_mangle)]
pub extern "C" fn scratch_ptr() -> *mut u8 {
    core::ptr::addr_of_mut!(SCRATCH).cast::<u8>()
}

#[unsafe(no_mangle)]
pub extern "C" fn scratch_len() -> usize {
    4096
}

#[unsafe(no_mangle)]
pub extern "C" fn fnv1a_checksum(ptr: *const u8, len: usize) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    let bytes = unsafe { core::slice::from_raw_parts(ptr, len) };
    for &byte in bytes {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

#[unsafe(no_mangle)]
pub extern "C" fn grow_pages(pages: u32) -> i32 {
    let prev = wasm32::memory_grow::<0>(pages as usize);
    if prev == usize::MAX { -1 } else { prev as i32 }
}

#[unsafe(no_mangle)]
pub extern "C" fn trigger_trap() -> ! {
    wasm32::unreachable()
}
