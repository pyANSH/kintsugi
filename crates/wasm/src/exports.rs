//! The three functions the page calls. A text goes in through memory from `kz_alloc`; the reply is freed by the caller.
#![allow(unsafe_code)]
use crate::Lab;
use std::cell::RefCell;
use std::ptr::slice_from_raw_parts_mut;

thread_local!(static LAB: RefCell<Lab> = RefCell::default());

#[no_mangle]
pub extern "C" fn kz_alloc(len: usize) -> *mut u8 {
    let memory: Box<[u8]> = vec![0; len].into();
    Box::into_raw(memory).cast()
}

/// # Safety
/// `ptr` and `len` come from `kz_alloc` or from a reply, and are not used again.
#[no_mangle]
pub unsafe extern "C" fn kz_free(ptr: *mut u8, len: usize) {
    // SAFETY: both ways of handing out memory leak a boxed slice of exactly this length.
    drop(unsafe { Box::from_raw(slice_from_raw_parts_mut(ptr, len)) });
}

/// The reply as `ptr << 32 | len`, for the 32-bit addresses of wasm.
///
/// # Safety
/// `ptr` points at `len` bytes that stay as they are during the call.
#[no_mangle]
pub unsafe extern "C" fn kz_call(ptr: *const u8, len: usize) -> u64 {
    // SAFETY: that is what the caller promises.
    let call = unsafe { std::slice::from_raw_parts(ptr, len) };
    let reply = LAB.with_borrow_mut(|lab| lab.call(call)).into_bytes().into_boxed_slice();
    let len = reply.len() as u64;
    (Box::into_raw(reply).cast::<u8>() as u64) << 32 | len
}
