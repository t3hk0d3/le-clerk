//! The OS-specific jobs: process facts, open files and USB identity of
//! device nodes. Every other module reads them through here; each OS file
//! exposes the same items with the same signatures.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
pub use linux::{
    DEFAULT_SYSFS, UsbSource, args, boot_id, canonical_device_path, cwd, environ, open_files, pids,
    process, self_start_time, twin,
};

#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "macos")]
pub use macos::{
    UsbSource, args, boot_id, canonical_device_path, cwd, environ, open_files, pids, process,
    self_start_time, twin,
};

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("Le Clerk runs on Linux and macOS only");

/// What the OS reports about one process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcInfo {
    /// Its parent's pid.
    pub parent: u32,
    /// When it started, in an OS-specific unit that only ever compares
    /// equal for the same process on the same boot.
    pub start_time: u64,
    /// Its command name.
    pub command: String,
    /// It has exited and waits to be reaped.
    pub zombie: bool,
    /// It is a kernel thread.
    pub kernel_thread: bool,
}

/// A file one process holds open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenFile {
    /// `st_dev` of the file.
    pub dev: u64,
    /// `st_ino` of the file.
    pub ino: u64,
    /// The device number, for character and block devices only.
    pub rdev: Option<u64>,
    /// Its path, when the OS reports one (macOS does; Linux has no twins
    /// to match by path, so it reads none).
    pub path: Option<PathBuf>,
}

/// USB vendor, product and serial of the device behind a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsbId {
    /// `idVendor`.
    pub vendor: String,
    /// `idProduct`.
    pub product: String,
    /// `serial`.
    pub serial: String,
    /// `bInterfaceNumber` of the USB interface the node hangs off, if any.
    pub interface: Option<String>,
}

/// File type of a device node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeKind {
    /// Character device.
    Char,
    /// Block device.
    Block,
}

/// What a USB lookup for a device node found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsbLookup {
    /// No USB device behind the node.
    NotUsb,
    /// A USB device with a serial.
    Usb(UsbId),
    /// A USB device without a serial.
    UsbWithoutSerial,
}
