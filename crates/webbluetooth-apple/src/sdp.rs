//! SDP queries over IOBluetooth. **macOS only**, behind `apple-classic`.
//!
//! `performSDPQuery:` connects to the device, fetches every service record it
//! publishes into the `IOBluetoothDevice`, and disconnects. The records are
//! then read back off the device and converted, so a caller gets the same
//! [`SdpServiceRecord`]s the Linux query returns, filtered the way an SDP
//! service search filters: a record matches if the UUID appears anywhere in it.
//!
//! **The completion callback is not delivered on current macOS.** The query is
//! documented to end with the target's `sdpQueryComplete:status:`, but
//! IOBluetooth now runs it through CoreBluetooth's `CBClassicManager` and logs
//! `This currently won't trigger SDP delegate` as it starts one; the records
//! arrive and the callback never comes (macOS 27.2). So the end of the query is
//! read off the link instead: the device connects for it and disconnects once
//! the records are in. The callback is still listened for, for a macOS that
//! delivers it.

use crate::classic::{find_device, Target};
use crate::objc::{self, ClassBuilder, Id, Retained};
use core::ffi::c_void;
use futures_channel::oneshot;
use std::collections::HashMap;
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use webbluetooth_core::{BluetoothUuid, SdpDataElement, SdpServiceRecord};

type CFStringRef = *const c_void;

unsafe extern "C" {
    fn CFRunLoopRunInMode(mode: CFStringRef, seconds: f64, return_after_source: bool) -> i32;
    static kCFRunLoopDefaultMode: CFStringRef;
}

/// Paging an idle device can take several seconds before SDP itself starts.
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long records keep arriving after the link drops: the disconnect and the
/// records reach the process in the same millisecond, in either order.
const SETTLE: Duration = Duration::from_millis(500);
/// With the device already connected there is no disconnect to wait for, so
/// the query is given this long and the records read as they then are.
const CONNECTED_QUERY: Duration = Duration::from_secs(3);

/// Query the service records of a Classic device that mention `service`.
///
/// Runs on a thread of its own, since the query blocks until the device has
/// answered.
pub async fn query(
    target: Target,
    service: BluetoothUuid,
) -> webbluetooth_core::Result<Vec<SdpServiceRecord>> {
    use webbluetooth_core::Error;

    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("webbluetooth-sdp".into())
        .spawn(move || {
            let _ = tx.send(query_blocking(&target, service));
        })
        .map_err(|e| Error::Network(format!("could not start the SDP thread: {e}")))?;
    rx.await
        .map_err(|_| Error::Network("the SDP query thread stopped".into()))?
        .map_err(Error::Network)
}

/// [`query`], on the calling thread.
pub fn query_blocking(
    target: &Target,
    service: BluetoothUuid,
) -> Result<Vec<SdpServiceRecord>, String> {
    let _pool = objc::AutoreleasePool::new();
    let device = unsafe { find_device(target)? };
    let notifier = unsafe {
        let object: Id = crate::msg_send![notifier_class(), alloc];
        Retained::adopt(crate::msg_send![object, init])
            .ok_or("could not create the SDP query target")?
    };
    let (tx, rx) = mpsc::channel();
    waiters().lock().unwrap().insert(notifier.key(), tx);
    let already_connected = unsafe { is_connected(&device) };
    let started =
        unsafe { crate::msg_send_t![i32; device.as_ptr(), performSDPQuery: notifier.as_ptr()] };
    let status = if started != 0 {
        Err(format!(
            "could not start an SDP query of {target:?} (IOReturn 0x{:08x})",
            started as u32
        ))
    } else {
        wait(&rx, target, &device, already_connected)
    };
    waiters().lock().unwrap().remove(&notifier.key());
    match status? {
        0 => {}
        status => {
            return Err(format!(
                "SDP query of {target:?} failed (IOReturn 0x{:08x}); \
                 is the device in range and connectable?",
                status as u32
            ))
        }
    }

    let services: Id = unsafe { crate::msg_send![device.as_ptr(), services] };
    let records = unsafe { objc::array_map(services, |record| service_record(record)) };
    Ok(records
        .into_iter()
        .filter(|record| {
            record
                .attributes()
                .any(|(_, value)| mentions(value, service))
        })
        .collect())
}

/// # Safety
/// `device` must be an `IOBluetoothDevice`.
unsafe fn is_connected(device: &Retained) -> bool {
    unsafe { crate::msg_send_t![bool; device.as_ptr(), isConnected] }
}

/// Wait for the query to end: the callback if it comes, else the link the
/// query brought up going down again. Turns this thread's run loop meanwhile,
/// in case a macOS that does call back does it here.
fn wait(
    rx: &mpsc::Receiver<i32>,
    target: &Target,
    device: &Retained,
    already_connected: bool,
) -> Result<i32, String> {
    let started = Instant::now();
    let mut linked = false;
    let mut done_at = already_connected.then(|| started + CONNECTED_QUERY);
    loop {
        match rx.try_recv() {
            Ok(status) => return Ok(status),
            Err(mpsc::TryRecvError::Disconnected) => {
                return Err("the SDP query target went away".into())
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        let now = Instant::now();
        if done_at.is_some_and(|at| now >= at) {
            return Ok(0);
        }
        if done_at.is_none() {
            if unsafe { is_connected(device) } {
                linked = true;
            } else if linked {
                done_at = Some(now + SETTLE);
            }
        }
        if now >= started + QUERY_TIMEOUT {
            return Err(format!(
                "SDP query of {target:?} got no answer in {} s; is the device in range and \
                 connectable?",
                QUERY_TIMEOUT.as_secs()
            ));
        }
        // With no source of its own the run loop returns at once, so the
        // pause comes from the sleep.
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.0, true) };
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whether `uuid` appears anywhere in `element`, as an SDP service search
/// matches.
fn mentions(element: &SdpDataElement, uuid: BluetoothUuid) -> bool {
    match element {
        SdpDataElement::Uuid(value) => *value == uuid,
        SdpDataElement::Sequence(values) | SdpDataElement::Alternative(values) => {
            values.iter().any(|value| mentions(value, uuid))
        }
        _ => false,
    }
}

// ── IOBluetoothSDPServiceRecord → SdpServiceRecord ──────────────────────────

/// # Safety
/// `record` must be an `IOBluetoothSDPServiceRecord`.
unsafe fn service_record(record: Id) -> SdpServiceRecord {
    unsafe {
        let attributes: Id = crate::msg_send![record, attributes];
        let keys = objc::dict_keys(attributes);
        objc::array_map(keys, |key| {
            let id = u16::try_from(objc::number_i64(key)?).ok()?;
            Some((id, data_element(objc::dict_get(attributes, key))?))
        })
        .into_iter()
        .flatten()
        .collect()
    }
}

/// Convert one `IOBluetoothSDPDataElement`. `None` for what has no
/// [`SdpDataElement`] form: a 128-bit integer, or a malformed element.
///
/// # Safety
/// `element` must be null or an `IOBluetoothSDPDataElement`.
unsafe fn data_element(element: Id) -> Option<SdpDataElement> {
    if element.is_null() {
        return None;
    }
    unsafe {
        let kind = crate::msg_send_t![u8; element, getTypeDescriptor];
        let size = crate::msg_send_t![u8; element, getSizeDescriptor];
        let number = || crate::msg_send![element, getNumberValue];
        let text = || {
            let string: Id = crate::msg_send![element, getStringValue];
            objc::to_string(string).map(String::into_bytes)
        };
        let list = || {
            let array: Id = crate::msg_send![element, getArrayValue];
            objc::array_map(array, |item| data_element(item))
                .into_iter()
                .collect::<Option<Vec<_>>>()
        };
        Some(match kind {
            0 => SdpDataElement::Nil,
            // Size descriptor 4 is a 16-byte integer, which IOBluetooth hands
            // over as data rather than a number.
            1 | 2 if size >= 4 => return None,
            1 => SdpDataElement::Uint(crate::msg_send_t![u64; number(), unsignedLongLongValue]),
            2 => SdpDataElement::Int(crate::msg_send_t![i64; number(), longLongValue]),
            3 => SdpDataElement::Uuid(uuid(crate::msg_send![element, getUUIDValue])?),
            4 => SdpDataElement::Text(text()?),
            5 => SdpDataElement::Bool(objc::number_bool(number())?),
            6 => SdpDataElement::Sequence(list()?),
            7 => SdpDataElement::Alternative(list()?),
            8 => SdpDataElement::Url(text()?),
            _ => return None,
        })
    }
}

/// An `IOBluetoothSDPUUID`, an `NSData` of 2, 4 or 16 big-endian bytes.
///
/// # Safety
/// `value` must be null or an `IOBluetoothSDPUUID`.
unsafe fn uuid(value: Id) -> Option<BluetoothUuid> {
    let bytes = unsafe { objc::data_bytes(value) }?;
    Some(match bytes.len() {
        2 => BluetoothUuid::from_u16(u16::from_be_bytes(bytes.try_into().ok()?)),
        4 => BluetoothUuid::from_u32(u32::from_be_bytes(bytes.try_into().ok()?)),
        16 => BluetoothUuid::from_u128(u128::from_be_bytes(bytes.try_into().ok()?)),
        _ => return None,
    })
}

// ── The query target, synthesised ───────────────────────────────────────────

static WAITERS: OnceLock<Mutex<HashMap<usize, mpsc::Sender<i32>>>> = OnceLock::new();

fn waiters() -> &'static Mutex<HashMap<usize, mpsc::Sender<i32>>> {
    WAITERS.get_or_init(|| Mutex::new(HashMap::new()))
}

static NOTIFIER_CLASS: OnceLock<usize> = OnceLock::new();

fn notifier_class() -> Id {
    *NOTIFIER_CLASS.get_or_init(|| {
        for attempt in 0..64u32 {
            let name = if attempt == 0 {
                c"WBRustSDPQueryTarget".to_owned()
            } else {
                std::ffi::CString::new(format!("WBRustSDPQueryTarget{attempt}"))
                    .expect("class name")
            };
            let Some(builder) = (unsafe { ClassBuilder::new(c"NSObject", &name) }) else {
                continue;
            };
            // SAFETY: the implementation matches its encoding, an object and
            // an `IOReturn`.
            return unsafe {
                builder
                    .method(
                        c"sdpQueryComplete:status:",
                        on_complete as *const c_void,
                        c"v@:@i",
                    )
                    .method(
                        c"remoteNameRequestComplete:status:",
                        ignore_status as *const c_void,
                        c"v@:@i",
                    )
                    .method(
                        c"connectionComplete:status:",
                        ignore_status as *const c_void,
                        c"v@:@i",
                    )
                    .conforms(c"IOBluetoothDeviceAsyncCallbacks")
                    .register()
            } as usize;
        }
        panic!("could not register an SDP query target class after 64 attempts");
    }) as Id
}

unsafe extern "C" fn ignore_status(_this: Id, _cmd: *const c_void, _device: Id, _status: i32) {}

unsafe extern "C" fn on_complete(this: Id, _cmd: *const c_void, _device: Id, status: i32) {
    if let Some(tx) = waiters().lock().unwrap().get(&(this as usize)) {
        let _ = tx.send(status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_search_matches_a_uuid_anywhere_in_a_record() {
        let spp = BluetoothUuid::from_u16(0x1101);
        let nested = SdpDataElement::Sequence(vec![SdpDataElement::Sequence(vec![
            SdpDataElement::Uuid(BluetoothUuid::from_u16(0x0100)),
            SdpDataElement::Uuid(spp),
        ])]);
        assert!(mentions(&nested, spp));
        assert!(!mentions(&nested, BluetoothUuid::from_u16(0x1102)));
        assert!(!mentions(&SdpDataElement::Uint(0x1101), spp));
    }
}
