//! Strings and activation — the two things `combase.dll` is needed for.
//!
//! WinRT strings are `HSTRING`: immutable, reference-counted, UTF-16, and
//! allocated by the runtime. WinRT objects are reached through an *activation
//! factory*, asked for by class name, which is why the class names in
//! [`crate::iids::classes`] matter as much as the IIDs beside them.
//!
//! The UTF-16 conversion is ordinary Rust and is tested here; everything that
//! crosses into `combase` is not, and cannot be without Windows.

// An HSTRING is a handle, not something dereferenced here — it is passed
// straight back to combase, which is what validates it.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use crate::com::{succeeded, ComPtr, Hresult};
use crate::guid::Guid;
use std::ffi::c_void;

/// An `HSTRING`.
pub type HString = *mut c_void;

// These six live in `combase.dll` at runtime, but the Windows SDK ships no
// `combase.lib` to import them from — naming the DLL here fails the link with
// `LNK1181: cannot open input file 'combase.lib'` (and the lld-link spelling,
// `could not open 'combase.lib'`). `runtimeobject.lib` is the SDK import
// library that resolves the WinRT string and activation exports, so the lib
// name and the DLL name deliberately differ.
#[cfg(windows)]
#[link(name = "runtimeobject")]
unsafe extern "system" {
    fn WindowsCreateString(source: *const u16, length: u32, out: *mut HString) -> Hresult;
    fn WindowsDeleteString(string: HString) -> Hresult;
    fn WindowsGetStringRawBuffer(string: HString, length: *mut u32) -> *const u16;
    fn RoInitialize(kind: i32) -> Hresult;
    fn RoUninitialize();
    fn RoGetActivationFactory(
        class_id: HString,
        iid: *const Guid,
        factory: *mut *mut c_void,
    ) -> Hresult;
}

// `CoIncrementMTAUsage` is a COM export, not a WinRT one: `ole32.lib` is the
// SDK import library that carries it (Windows 8 and later).
#[cfg(windows)]
#[link(name = "ole32")]
unsafe extern "system" {
    fn CoIncrementMTAUsage(cookie: *mut *mut c_void) -> Hresult;
}

// Off Windows these are never called — the backend is `cfg`'d out — but the
// module still compiles so its conversions can be tested anywhere.
#[cfg(not(windows))]
#[allow(non_snake_case, unused_variables)]
mod stubs {
    use super::*;
    pub unsafe fn WindowsCreateString(_: *const u16, _: u32, _: *mut HString) -> Hresult {
        crate::com::E_NOINTERFACE
    }
    pub unsafe fn WindowsDeleteString(_: HString) -> Hresult {
        crate::com::S_OK
    }
    pub unsafe fn WindowsGetStringRawBuffer(_: HString, length: *mut u32) -> *const u16 {
        if !length.is_null() {
            unsafe { *length = 0 };
        }
        std::ptr::null()
    }
    pub unsafe fn RoInitialize(_: i32) -> Hresult {
        crate::com::E_NOINTERFACE
    }
    pub unsafe fn RoUninitialize() {}
    pub unsafe fn CoIncrementMTAUsage(_: *mut *mut c_void) -> Hresult {
        crate::com::E_NOINTERFACE
    }
    pub unsafe fn RoGetActivationFactory(
        _: HString,
        _: *const Guid,
        _: *mut *mut c_void,
    ) -> Hresult {
        crate::com::E_NOINTERFACE
    }
}
#[cfg(not(windows))]
use stubs::*;

/// `RO_INIT_MULTITHREADED`. Single-threaded apartments need a message pump, and
/// a library has no business installing one.
const RO_INIT_MULTITHREADED: i32 = 1;

/// An owned `HSTRING`, deleted on drop.
pub struct WinRtString(HString);

impl WinRtString {
    /// Copy a Rust string into the runtime.
    pub fn new(s: &str) -> Option<Self> {
        let utf16 = to_utf16(s);
        let mut out: HString = std::ptr::null_mut();
        // The length excludes the terminator, which the runtime adds.
        let hr = unsafe { WindowsCreateString(utf16.as_ptr(), (utf16.len() - 1) as u32, &mut out) };
        (succeeded(hr) && !out.is_null()).then_some(Self(out))
    }

    #[inline]
    pub fn as_raw(&self) -> HString {
        self.0
    }

    /// Read an `HSTRING` back, borrowed. An empty string is a null handle, not
    /// a pointer to nothing — which is why this is not simply a null check.
    pub fn read(handle: HString) -> String {
        if handle.is_null() {
            return String::new();
        }
        let mut length = 0u32;
        let buffer = unsafe { WindowsGetStringRawBuffer(handle, &mut length) };
        if buffer.is_null() || length == 0 {
            return String::new();
        }
        let slice = unsafe { std::slice::from_raw_parts(buffer, length as usize) };
        String::from_utf16_lossy(slice)
    }
}

impl Drop for WinRtString {
    fn drop(&mut self) {
        unsafe { WindowsDeleteString(self.0) };
    }
}

/// Release an `HSTRING` obtained from a property getter.
///
/// # Safety
/// `handle` must be an `HSTRING` this process owns and has not already deleted.
pub unsafe fn delete_string(handle: HString) {
    unsafe { WindowsDeleteString(handle) };
}

/// UTF-16, NUL-terminated.
///
/// Windows wants sixteen-bit units with a terminator; Rust strings are UTF-8
/// with neither. Astral characters become surrogate pairs, which `encode_utf16`
/// handles and a naive cast would not.
pub fn to_utf16(s: &str) -> Vec<u16> {
    let mut out: Vec<u16> = s.encode_utf16().collect();
    out.push(0);
    out
}

/// Keep the multi-threaded apartment alive for the whole process.
///
/// A thread that never joined an apartment is *implicitly* in the MTA, but
/// only while the MTA exists — while some thread is explicitly in it, or a
/// usage count is held. Joining it on one thread was not enough: the async
/// executors this crate runs under poll on whatever thread they like, so a
/// connect could land on a thread with no apartment after the one that
/// joined had exited, or when that one was a UI thread that had joined a
/// single-threaded apartment instead (`RPC_E_CHANGED_MODE`). Every
/// activation there failed with `CO_E_NOTINITIALIZED` before any radio
/// traffic — a Muse found by a scan and then refused within a millisecond.
///
/// One usage count, never released, makes every such thread a legal caller
/// for the life of the process. It is what `windows-rs` does on
/// `CO_E_NOTINITIALIZED` (and so `btleplug`), and SimpleBLE gets the same by
/// running every call on one MTA thread of its own.
pub fn ensure_mta() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let mut cookie: *mut c_void = std::ptr::null_mut();
        // The cookie is the release handle; it is dropped on purpose.
        let _ = unsafe { CoIncrementMTAUsage(&mut cookie) };
    });
}

/// Join the multi-threaded apartment for this thread, and keep it alive for
/// every other ([`ensure_mta`]).
///
/// It is refcounted, so calling twice is fine as long as each is balanced.
pub fn initialize() -> bool {
    ensure_mta();
    // RPC_E_CHANGED_MODE means the thread is already in a single-threaded
    // apartment — someone else's, and workable.
    const RPC_E_CHANGED_MODE: Hresult = -2147417850;
    let hr = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    succeeded(hr) || hr == RPC_E_CHANGED_MODE
}

pub fn uninitialize() {
    unsafe { RoUninitialize() };
}

/// The activation factory for a runtime class.
///
/// Every WinRT object begins here: `BluetoothLEDevice` has no constructor, only
/// static methods on a factory reached by name.
pub fn activation_factory(class_name: &str, iid: Guid) -> Option<ComPtr> {
    activation_factory_hr(class_name, iid).ok()
}

/// [`activation_factory`], keeping the `HRESULT` it failed with — the one
/// thing that says *why* (`CO_E_NOTINITIALIZED` reads very differently from
/// `REGDB_E_CLASSNOTREG`).
pub fn activation_factory_hr(class_name: &str, iid: Guid) -> Result<ComPtr, Hresult> {
    // Cheap after the first call; makes this thread a legal caller if it has
    // no apartment of its own.
    ensure_mta();
    const E_OUTOFMEMORY: Hresult = 0x8007_000E_u32 as Hresult;
    let name = WinRtString::new(class_name).ok_or(E_OUTOFMEMORY)?;
    let mut factory: *mut c_void = std::ptr::null_mut();
    let hr = unsafe { RoGetActivationFactory(name.as_raw(), &iid, &mut factory) };
    if !succeeded(hr) {
        return Err(hr);
    }
    // SAFETY: the factory arrives at +1.
    unsafe { ComPtr::adopt(factory) }.ok_or(crate::com::E_POINTER)
}

/// An `HRESULT` as a log line can use: hex, with its name when it is one a
/// Bluetooth call is known to fail with.
pub fn describe_hresult(hr: Hresult) -> String {
    let name = match hr as u32 {
        0x8004_01F0 => "CO_E_NOTINITIALIZED: this thread has no COM apartment",
        0x8004_0154 => "REGDB_E_CLASSNOTREG: the class is not registered",
        0x8000_4002 => "E_NOINTERFACE",
        0x8000_4003 => "E_POINTER",
        0x8000_4005 => "E_FAIL",
        0x8007_0005 => "E_ACCESSDENIED: access is denied",
        0x8007_000E => "E_OUTOFMEMORY",
        0x8007_0057 => "E_INVALIDARG",
        0x8000_000E => "E_ILLEGAL_METHOD_CALL",
        0x8000_0013 => "RO_E_CLOSED: the object was closed",
        0x8007_048F => "ERROR_DEVICE_NOT_CONNECTED: the device is not connected",
        0x8007_0490 => "ERROR_NOT_FOUND: element not found",
        0x8007_045D => "ERROR_IO_DEVICE: the radio reported an I/O error",
        0x8007_04C7 => "ERROR_CANCELLED: the operation was cancelled",
        0x8007_1392 => "ERROR_OBJECT_ALREADY_EXISTS",
        0x8007_0015 => "ERROR_NOT_READY: the device is not ready",
        0x8065_0003 => "E_BLUETOOTH_ATT_READ_NOT_PERMITTED",
        0x8065_0005 => "E_BLUETOOTH_ATT_INSUFFICIENT_AUTHENTICATION",
        _ => "",
    };
    if name.is_empty() {
        format!("HRESULT 0x{:08X}", hr as u32)
    } else {
        format!("HRESULT 0x{:08X} ({name})", hr as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_hresults_are_named() {
        let s = describe_hresult(0x8004_01F0_u32 as Hresult);
        assert!(s.starts_with("HRESULT 0x800401F0"), "{s}");
        assert!(s.contains("CO_E_NOTINITIALIZED"), "{s}");
        assert_eq!(describe_hresult(0x8123_4567_u32 as Hresult), "HRESULT 0x81234567");
    }

    /// The bug behind NeuroSkill-com/skill#112, without a radio: a thread that
    /// never joined an apartment, in a process where none has, asks for a
    /// Bluetooth factory. Before `ensure_mta` that failed with
    /// `CO_E_NOTINITIALIZED` — every connect from an executor thread did.
    /// Activation needs no adapter, so this runs on a CI runner without one.
    #[cfg(windows)]
    #[test]
    fn activation_works_on_a_thread_with_no_apartment() {
        let result = std::thread::spawn(|| {
            activation_factory_hr(
                crate::iids::classes::BLUETOOTH_LE_DEVICE.0,
                crate::iids::interfaces::I_BLUETOOTH_LE_DEVICE_STATICS,
            )
            .map(|_| ())
            .map_err(describe_hresult)
        })
        .join()
        .unwrap();
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn utf16_is_terminated() {
        assert_eq!(to_utf16(""), vec![0]);
        assert_eq!(to_utf16("ab"), vec![0x61, 0x62, 0]);
        assert_eq!(*to_utf16("anything").last().unwrap(), 0);
    }

    #[test]
    fn astral_characters_become_surrogate_pairs() {
        // A naive byte-to-u16 cast would mangle these; encode_utf16 does not.
        let coffee = to_utf16("☕");
        assert_eq!(coffee, vec![0x2615, 0]);

        let emoji = to_utf16("🦀");
        assert_eq!(emoji.len(), 3, "one pair plus the terminator");
        assert_eq!(emoji, vec![0xD83E, 0xDD80, 0]);
    }

    #[test]
    fn the_length_passed_to_windows_excludes_the_terminator() {
        // WindowsCreateString takes the character count, not the buffer length;
        // passing the latter creates a string with a stray NUL inside it.
        for s in ["", "a", "hello", "☕", "🦀"] {
            let utf16 = to_utf16(s);
            assert_eq!(utf16.len() - 1, s.encode_utf16().count());
        }
    }

    #[test]
    fn reading_a_null_handle_gives_an_empty_string() {
        // WinRT represents the empty string as a null HSTRING, so this is a
        // normal value rather than a failure.
        assert_eq!(WinRtString::read(std::ptr::null_mut()), "");
    }

    #[test]
    fn class_names_round_trip_through_utf16() {
        let name = "Windows.Devices.Bluetooth.BluetoothLEDevice";
        let utf16 = to_utf16(name);
        assert_eq!(String::from_utf16_lossy(&utf16[..utf16.len() - 1]), name);
    }
}
