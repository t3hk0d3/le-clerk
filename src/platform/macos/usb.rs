//! macOS: USB identity of serial device nodes from the I/O Registry.
//!
//! A serial node (`/dev/cu.X`, `/dev/tty.X`) belongs to an
//! `IOSerialBSDClient` service. Its ancestors in the service plane lead to
//! the USB interface (`bInterfaceNumber`) and then the USB device
//! (`idVendor`, `idProduct`, `USB Serial Number`).

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;
use std::ptr;

use crate::platform::{NodeKind, UsbId, UsbLookup};

type IoObjectT = u32;
type KernReturnT = c_int;
type CfTypeRef = *const c_void;
type CfIndex = isize;
type CfTypeId = usize;

const KERN_SUCCESS: KernReturnT = 0;
/// `kIOMainPortDefault` (`MACH_PORT_NULL`).
const IO_MAIN_PORT_DEFAULT: u32 = 0;
/// `kCFStringEncodingUTF8`.
const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
/// `kCFNumberSInt64Type`.
const CF_NUMBER_SINT64_TYPE: CfIndex = 4;
/// `kIOServicePlane`.
const SERVICE_PLANE: &CStr = c"IOService";
const SERIAL_CLIENT_CLASS: &CStr = c"IOSerialBSDClient";
/// USB interface classes: current, then the pre-10.11 driver stack's.
const INTERFACE_CLASSES: [&CStr; 2] = [c"IOUSBHostInterface", c"IOUSBInterface"];
/// USB device classes: current, then the pre-10.11 driver stack's.
const DEVICE_CLASSES: [&CStr; 2] = [c"IOUSBHostDevice", c"IOUSBDevice"];

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingServices(
        main_port: u32,
        matching: *mut c_void,
        existing: *mut IoObjectT,
    ) -> KernReturnT;
    fn IOIteratorNext(iterator: IoObjectT) -> IoObjectT;
    fn IORegistryEntryCreateCFProperty(
        entry: IoObjectT,
        key: CfTypeRef,
        allocator: CfTypeRef,
        options: u32,
    ) -> CfTypeRef;
    fn IORegistryEntryGetParentEntry(
        entry: IoObjectT,
        plane: *const c_char,
        parent: *mut IoObjectT,
    ) -> KernReturnT;
    fn IOObjectConformsTo(object: IoObjectT, class_name: *const c_char) -> c_int;
    fn IOObjectRelease(object: IoObjectT) -> KernReturnT;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: CfTypeRef);
    fn CFGetTypeID(cf: CfTypeRef) -> CfTypeId;
    fn CFStringGetTypeID() -> CfTypeId;
    fn CFNumberGetTypeID() -> CfTypeId;
    fn CFStringCreateWithCString(
        allocator: CfTypeRef,
        c_str: *const c_char,
        encoding: u32,
    ) -> CfTypeRef;
    fn CFStringGetLength(string: CfTypeRef) -> CfIndex;
    fn CFStringGetMaximumSizeForEncoding(length: CfIndex, encoding: u32) -> CfIndex;
    fn CFStringGetCString(
        string: CfTypeRef,
        buffer: *mut c_char,
        buffer_size: CfIndex,
        encoding: u32,
    ) -> u8;
    fn CFNumberGetValue(number: CfTypeRef, number_type: CfIndex, value: *mut c_void) -> u8;
}

/// An I/O Kit object reference, released when dropped.
struct IoObject(IoObjectT);

impl IoObject {
    /// Takes ownership of `raw`; `None` for the null object.
    fn new(raw: IoObjectT) -> Option<Self> {
        // Lazily: a guard built for null would release null when dropped.
        (raw != 0).then(|| Self(raw))
    }
}

impl Drop for IoObject {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a non-null object reference this guard owns
        // (returned retained by I/O Kit) and is released exactly once.
        unsafe { IOObjectRelease(self.0) };
    }
}

/// A Core Foundation object owned under the Create rule, released when
/// dropped.
struct CfObject(CfTypeRef);

impl CfObject {
    /// Takes ownership of `raw`; `None` for null.
    fn new(raw: CfTypeRef) -> Option<Self> {
        // Lazily: a guard built for null would release null when dropped.
        (!raw.is_null()).then(|| Self(raw))
    }

    /// A `CFString` holding `s`.
    fn string(s: &str) -> Option<Self> {
        let c = CString::new(s).ok()?;
        // SAFETY: `c` is NUL-terminated and outlives the call; a null
        // allocator is the default one. The result follows the Create rule.
        Self::new(unsafe {
            CFStringCreateWithCString(ptr::null(), c.as_ptr(), CF_STRING_ENCODING_UTF8)
        })
    }

    fn cf_type_id(&self) -> CfTypeId {
        // SAFETY: `self.0` is a valid, non-null CF object.
        unsafe { CFGetTypeID(self.0) }
    }

    /// Its text, if it is a `CFString`.
    fn to_text(&self) -> Option<String> {
        // SAFETY: no arguments; returns a constant.
        if self.cf_type_id() != unsafe { CFStringGetTypeID() } {
            return None;
        }
        // SAFETY: `self.0` is a valid CFString (type checked above).
        let length = unsafe { CFStringGetLength(self.0) };
        // SAFETY: plain arithmetic on a length and a valid encoding.
        let max = unsafe { CFStringGetMaximumSizeForEncoding(length, CF_STRING_ENCODING_UTF8) };
        let size = usize::try_from(max).ok()?.checked_add(1)?;
        let mut buf = vec![0u8; size];
        // SAFETY: `self.0` is a valid CFString; `buf` has `size` writable
        // bytes, the size passed, which fits the string plus its NUL.
        let ok = unsafe {
            CFStringGetCString(
                self.0,
                buf.as_mut_ptr().cast(),
                CfIndex::try_from(size).ok()?,
                CF_STRING_ENCODING_UTF8,
            )
        };
        if ok == 0 {
            return None;
        }
        let text = CStr::from_bytes_until_nul(&buf).ok()?;
        text.to_str().ok().map(str::to_owned)
    }

    /// Its value, if it is a `CFNumber` that fits an `i64`.
    fn to_number(&self) -> Option<i64> {
        // SAFETY: no arguments; returns a constant.
        if self.cf_type_id() != unsafe { CFNumberGetTypeID() } {
            return None;
        }
        let mut value: i64 = 0;
        // SAFETY: `self.0` is a valid CFNumber (type checked above) and
        // `value` is a writable i64, the size `kCFNumberSInt64Type` writes.
        let exact = unsafe {
            CFNumberGetValue(
                self.0,
                CF_NUMBER_SINT64_TYPE,
                ptr::from_mut(&mut value).cast(),
            )
        };
        (exact != 0).then_some(value)
    }
}

impl Drop for CfObject {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a non-null CF object this guard owns (Create
        // rule) and is released exactly once.
        unsafe { CFRelease(self.0) };
    }
}

/// The property `key` of `entry`.
fn property(entry: &IoObject, key: &str) -> Option<CfObject> {
    let key = CfObject::string(key)?;
    // SAFETY: `entry.0` is a live registry entry and `key` a valid CFString,
    // both held for the call; null is the default allocator, 0 no options.
    // The result follows the Create rule.
    CfObject::new(unsafe { IORegistryEntryCreateCFProperty(entry.0, key.0, ptr::null(), 0) })
}

fn text_property(entry: &IoObject, key: &str) -> Option<String> {
    property(entry, key)?.to_text()
}

fn number_property(entry: &IoObject, key: &str) -> Option<i64> {
    property(entry, key)?.to_number()
}

fn conforms_to_any(entry: &IoObject, classes: &[&CStr]) -> bool {
    classes.iter().any(|class| {
        // SAFETY: `entry.0` is a live object and `class` NUL-terminated.
        unsafe { IOObjectConformsTo(entry.0, class.as_ptr()) != 0 }
    })
}

/// The parent of `entry` in the service plane.
fn parent(entry: &IoObject) -> Option<IoObject> {
    let mut raw: IoObjectT = 0;
    // SAFETY: `entry.0` is a live registry entry, the plane name is
    // NUL-terminated and `raw` is writable. On success `raw` is retained
    // and handed to a guard.
    let status =
        unsafe { IORegistryEntryGetParentEntry(entry.0, SERVICE_PLANE.as_ptr(), &raw mut raw) };
    if status == KERN_SUCCESS {
        IoObject::new(raw)
    } else {
        None
    }
}

/// Every `IOSerialBSDClient` service.
fn serial_clients() -> Vec<IoObject> {
    // SAFETY: the class name is NUL-terminated. The returned dictionary is
    // consumed by `IOServiceGetMatchingServices` below, so it is not
    // released here.
    let matching = unsafe { IOServiceMatching(SERIAL_CLIENT_CLASS.as_ptr()) };
    if matching.is_null() {
        return Vec::new();
    }
    let mut raw: IoObjectT = 0;
    // SAFETY: `matching` is a valid matching dictionary (one reference,
    // consumed by this call on every path) and `raw` is writable. On
    // success `raw` is a retained iterator handed to a guard.
    let status =
        unsafe { IOServiceGetMatchingServices(IO_MAIN_PORT_DEFAULT, matching, &raw mut raw) };
    if status != KERN_SUCCESS {
        return Vec::new();
    }
    let Some(iterator) = IoObject::new(raw) else {
        return Vec::new();
    };
    // SAFETY: `iterator.0` is a live iterator; each object it yields is
    // retained and handed to a guard; 0 ends it.
    std::iter::from_fn(|| IoObject::new(unsafe { IOIteratorNext(iterator.0) })).collect()
}

/// The serial client whose callout (`cu`) or dial-in (`tty`) node is `node`.
fn serial_client_of(node: &str) -> Option<IoObject> {
    serial_clients().into_iter().find(|client| {
        ["IOCalloutDevice", "IODialinDevice"]
            .iter()
            .any(|key| text_property(client, key).as_deref() == Some(node))
    })
}

/// What an ancestor of a serial client is, for USB identity.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ancestor {
    /// A USB interface, with its `bInterfaceNumber`.
    Interface(Option<u8>),
    /// A USB device, with its `idVendor`, `idProduct` and
    /// `USB Serial Number`.
    Device {
        vendor: Option<u16>,
        product: Option<u16>,
        serial: Option<String>,
    },
    /// Anything else.
    Other,
}

fn classify(entry: &IoObject) -> Ancestor {
    if conforms_to_any(entry, &INTERFACE_CLASSES) {
        let number = number_property(entry, "bInterfaceNumber").and_then(|n| u8::try_from(n).ok());
        return Ancestor::Interface(number);
    }
    if conforms_to_any(entry, &DEVICE_CLASSES) {
        let id = |key| number_property(entry, key).and_then(|n| u16::try_from(n).ok());
        return Ancestor::Device {
            vendor: id("idVendor"),
            product: id("idProduct"),
            serial: text_property(entry, "USB Serial Number"),
        };
    }
    Ancestor::Other
}

/// The USB identity told by a serial client's ancestors, nearest first.
///
/// The first interface gives the interface number; the first device ends
/// the walk (a hub's serial further up must not be inherited). Without a
/// device the node is not USB; a device without a serial, or whose ids are
/// unreadable, has no usable identity.
fn lookup_from_ancestors(ancestors: impl IntoIterator<Item = Ancestor>) -> UsbLookup {
    let mut interface = None;
    for ancestor in ancestors {
        match ancestor {
            Ancestor::Interface(number) => {
                if interface.is_none() {
                    interface = number.map(|n| format!("{n:02x}"));
                }
            }
            Ancestor::Device {
                vendor: Some(vendor),
                product: Some(product),
                serial: Some(serial),
            } if !serial.is_empty() => {
                return UsbLookup::Usb(UsbId {
                    vendor: format!("{vendor:04x}"),
                    product: format!("{product:04x}"),
                    serial,
                    interface,
                });
            }
            Ancestor::Device { .. } => return UsbLookup::UsbWithoutSerial,
            Ancestor::Other => {}
        }
    }
    UsbLookup::NotUsb
}

/// Where USB identities of device nodes are read: the system's I/O
/// Registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbSource {
    _system: (),
}

impl UsbSource {
    /// The running system's.
    #[must_use]
    pub fn system() -> Self {
        Self { _system: () }
    }

    /// The USB identity of the device node `node`.
    ///
    /// Finds the `IOSerialBSDClient` whose callout or dial-in node is
    /// `node` and walks its ancestors in the service plane to the USB
    /// interface and device. `kind` and `rdev` are not needed here: the
    /// registry is searched by path.
    #[must_use]
    pub fn lookup(&self, node: &Path, _kind: NodeKind, _rdev: u64) -> UsbLookup {
        let Some(client) = node.to_str().and_then(serial_client_of) else {
            return UsbLookup::NotUsb;
        };
        let chain = std::iter::successors(parent(&client), parent);
        lookup_from_ancestors(chain.map(|entry| classify(&entry)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(serial: Option<&str>) -> Ancestor {
        Ancestor::Device {
            vendor: Some(0x1a86),
            product: Some(0x7523),
            serial: serial.map(str::to_owned),
        }
    }

    #[test]
    fn reads_all_four_parts_through_interface_and_device() {
        let chain = [
            Ancestor::Other,
            Ancestor::Interface(Some(2)),
            Ancestor::Other,
            device(Some("A50285BI")),
        ];
        assert_eq!(
            lookup_from_ancestors(chain),
            UsbLookup::Usb(UsbId {
                vendor: "1a86".into(),
                product: "7523".into(),
                serial: "A50285BI".into(),
                interface: Some("02".into()),
            })
        );
    }

    #[test]
    fn keeps_the_nearest_interface() {
        let chain = [
            Ancestor::Interface(Some(1)),
            Ancestor::Interface(Some(3)),
            device(Some("s")),
        ];
        let UsbLookup::Usb(id) = lookup_from_ancestors(chain) else {
            panic!("expected Usb");
        };
        assert_eq!(id.interface.as_deref(), Some("01"));
    }

    #[test]
    fn device_without_interface_has_no_interface_number() {
        let UsbLookup::Usb(id) = lookup_from_ancestors([device(Some("s"))]) else {
            panic!("expected Usb");
        };
        assert_eq!(id.interface, None);
    }

    #[test]
    fn device_without_serial_is_usb_without_serial() {
        for serial in [None, Some("")] {
            let chain = [Ancestor::Interface(Some(0)), device(serial)];
            assert_eq!(lookup_from_ancestors(chain), UsbLookup::UsbWithoutSerial);
        }
    }

    #[test]
    fn stops_at_the_first_device_and_ignores_a_hub_serial_above() {
        let chain = [device(None), device(Some("hub-serial"))];
        assert_eq!(lookup_from_ancestors(chain), UsbLookup::UsbWithoutSerial);
    }

    #[test]
    fn no_device_is_not_usb() {
        let chain = [
            Ancestor::Other,
            Ancestor::Interface(Some(0)),
            Ancestor::Other,
        ];
        assert_eq!(lookup_from_ancestors(chain), UsbLookup::NotUsb);
    }

    /// A missing property comes back as a null reference: it must give
    /// `None` without releasing null (`CFRelease(NULL)` aborts).
    #[test]
    fn a_null_cf_reference_is_none() {
        assert!(CfObject::new(ptr::null()).is_none());
    }

    #[test]
    fn the_null_io_object_is_none() {
        assert!(IoObject::new(0).is_none());
    }

    #[test]
    fn cf_string_round_trips() {
        let s = CfObject::string("cu.usbserial-1420 é").unwrap();
        assert_eq!(s.to_text().as_deref(), Some("cu.usbserial-1420 é"));
        assert_eq!(s.to_number(), None);
    }

    #[test]
    fn unknown_node_is_not_usb() {
        let usb = UsbSource::system();
        assert_eq!(
            usb.lookup(Path::new("/dev/cu.no-such-node"), NodeKind::Char, 0),
            UsbLookup::NotUsb
        );
    }

    /// Exercises the whole walk on whatever serial ports this machine has
    /// (none, Bluetooth or USB); only checks it completes.
    #[test]
    fn walks_every_serial_client_on_this_machine() {
        let usb = UsbSource::system();
        for client in serial_clients() {
            for key in ["IOCalloutDevice", "IODialinDevice"] {
                if let Some(node) = text_property(&client, key) {
                    let found = usb.lookup(Path::new(&node), NodeKind::Char, 0);
                    eprintln!("{node}: {found:?}");
                }
            }
        }
    }
}
