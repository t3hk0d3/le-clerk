//! Device identity: canonical path, device number, inode and USB triple.

use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{Match, Signal};
use crate::platform::{self, NodeKind, UsbId, UsbLookup, UsbSource};

/// Identity of a device node (or any filesystem path).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceIdentity {
    /// Symlink-resolved path; the given path when it does not exist.
    pub canonical_path: PathBuf,
    /// Device number, for character and block devices only.
    pub rdev: Option<u64>,
    /// File type behind `rdev`.
    pub node_kind: Option<NodeKind>,
    /// `(st_dev, st_ino)`; `None` when the path does not exist.
    pub inode: Option<(u64, u64)>,
    /// USB identity found through `usb`, if any.
    pub usb: Option<UsbId>,
}

/// The kind of device node `meta` describes; `None` for any other file.
fn node_kind(meta: &fs::Metadata) -> Option<NodeKind> {
    let ft = meta.file_type();
    if ft.is_char_device() {
        Some(NodeKind::Char)
    } else if ft.is_block_device() {
        Some(NodeKind::Block)
    } else {
        None
    }
}

impl DeviceIdentity {
    /// Extracts the identity of `path`, looking up USB data from `usb`.
    /// Infallible: a missing path or USB entry yields `None` fields, and a
    /// missing path keeps itself as `canonical_path` (an unplugged board may
    /// still be registered).
    #[must_use]
    pub fn from_settings(path: &Path, usb: &UsbSource) -> Self {
        let canonical_path = platform::canonical_device_path(path);
        let Ok(meta) = fs::metadata(&canonical_path) else {
            return Self {
                canonical_path,
                rdev: None,
                node_kind: None,
                inode: None,
                usb: None,
            };
        };
        let node_kind = node_kind(&meta);
        let rdev = node_kind.map(|_| meta.rdev());
        let usb =
            node_kind
                .zip(rdev)
                .and_then(|(kind, r)| match usb.lookup(&canonical_path, kind, r) {
                    UsbLookup::Usb(id) => Some(id),
                    UsbLookup::NotUsb | UsbLookup::UsbWithoutSerial => None,
                });
        Self {
            canonical_path,
            rdev,
            node_kind,
            inode: Some((meta.dev(), meta.ino())),
            usb,
        }
    }
}

/// Whether `path` is a device node of a USB device that has no serial number
/// (as `usb` finds it). A missing path, a non-device file or a node without
/// a USB device is not.
#[must_use]
pub fn is_usb_without_serial(path: &Path, usb: &UsbSource) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    let Some(kind) = node_kind(&meta) else {
        return false;
    };
    matches!(
        usb.lookup(path, kind, meta.rdev()),
        UsbLookup::UsbWithoutSerial
    )
}

/// Signals in priority order: USB id (vendor, product, serial, interface), device number, inode, path.
///
/// Two USB identities that differ are two devices, whatever else matches:
/// node numbers and paths are reassigned when boards are replugged, so a
/// board on another board's old node must not look like it.
///
/// Inode and device number are compared only when both sides have one (device
/// numbers also only for the same node kind), so two
/// missing paths cannot match through absent data. Canonical paths are always
/// compared; for a missing path that is its given path, i.e. a literal
/// comparison.
pub(super) fn matches(a: &DeviceIdentity, b: &DeviceIdentity) -> Match {
    if let (Some(x), Some(y)) = (&a.usb, &b.usb) {
        return if x == y {
            Match::Hit(Signal::UsbSerial)
        } else {
            Match::None
        };
    }
    if a.rdev.is_some() && a.rdev == b.rdev && a.node_kind == b.node_kind {
        return Match::Hit(Signal::Rdev);
    }
    if a.inode.is_some() && a.inode == b.inode {
        return Match::Hit(Signal::Inode);
    }
    if a.canonical_path == b.canonical_path {
        return Match::Hit(Signal::CanonicalPath);
    }
    Match::None
}
