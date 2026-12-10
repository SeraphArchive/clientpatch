//! Shared Win32 FFI helpers for the native hook modules: resolve an export by
//! name (for `transmute` to a fn pointer) and ensure a DLL is loaded. Used by
//! every `#[cfg(windows)] mod hooks` block.
use core::ffi::c_void;
use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress, LoadLibraryA};

/// `GetProcAddress` + cast to a raw pointer, ready to `transmute` into a fn type.
///
/// # Safety
/// `module` must be a valid module handle; the returned pointer is only sound to
/// call after transmuting to the export's true signature.
pub(crate) unsafe fn export(module: HMODULE, name: &str) -> Option<*const c_void> {
    let c = std::ffi::CString::new(name).ok()?;
    GetProcAddress(module, c.as_ptr() as *const u8).map(|f| f as *const c_void)
}

/// Handle for an already-loaded DLL, loading it if necessary. Returns null only
/// if the DLL is neither loaded nor loadable.
pub(crate) fn ensure_module(name: &str) -> HMODULE {
    let c = std::ffi::CString::new(name).unwrap();
    unsafe {
        let h = GetModuleHandleA(c.as_ptr() as *const u8);
        if !h.is_null() {
            return h;
        }
        LoadLibraryA(c.as_ptr() as *const u8)
    }
}

/// `ntdll!RtlIsThreadWithinLoaderCallout`, resolved at run time. Wine's ntdll does
/// not export it: a static import becomes a stub that aborts the process on the
/// first call. Without the export, report whether this thread owns the loader lock
/// (`PEB.LoaderLock`), which is held for every DllMain/TLS callout. Allocation-free:
/// callers run under the loader lock.
pub(crate) fn within_loader_callout() -> bool {
    use std::sync::atomic::{AtomicUsize, Ordering};
    const UNRESOLVED: usize = 0;
    const ABSENT: usize = 1;
    static NATIVE: AtomicUsize = AtomicUsize::new(UNRESOLVED);
    let mut native = NATIVE.load(Ordering::Acquire);
    if native == UNRESOLVED {
        native = unsafe {
            let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr() as *const u8);
            match GetProcAddress(ntdll, c"RtlIsThreadWithinLoaderCallout".as_ptr() as *const u8) {
                Some(f) if !ntdll.is_null() => f as usize,
                _ => ABSENT,
            }
        };
        NATIVE.store(native, Ordering::Release);
    }
    if native != ABSENT {
        let f: unsafe extern "system" fn() -> u8 = unsafe { core::mem::transmute(native) };
        return unsafe { f() } != 0;
    }
    owns_loader_lock()
}

/// x64 PEB.LoaderLock is at 0x110; CRITICAL_SECTION.OwningThread (a thread id) at 0x10.
fn owns_loader_lock() -> bool {
    const PEB_LOADER_LOCK: usize = 0x110;
    const CS_OWNING_THREAD: usize = 0x10;
    unsafe {
        let peb: *const u8;
        core::arch::asm!("mov {}, gs:[0x60]", out(reg) peb, options(nostack, readonly, preserves_flags));
        if peb.is_null() {
            return false;
        }
        let lock = *(peb.add(PEB_LOADER_LOCK) as *const *const u8);
        if lock.is_null() {
            return false;
        }
        let owner = core::ptr::read_volatile(lock.add(CS_OWNING_THREAD) as *const usize);
        owner == windows_sys::Win32::System::Threading::GetCurrentThreadId() as usize
    }
}
