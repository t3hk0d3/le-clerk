//! Linux: process facts from `/proc`, USB identity from sysfs.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::{NodeKind, OpenFile, ProcInfo, UsbId, UsbLookup};

/// Default sysfs mount point.
pub const DEFAULT_SYSFS: &str = "/sys";

/// The fields after the command name in the text of a `/proc/<pid>/stat`
/// file, starting with the state (field 3). The command name (field 2) is
/// in parentheses and may itself contain spaces and `)`, so the fields are
/// read after the last `)`.
fn after_comm(stat: &str) -> Option<&str> {
    Some(&stat[stat.rfind(')')? + 1..])
}

/// The process state (field 3) and start time (field 22, clock ticks since
/// boot) from the text of a `/proc/<pid>/stat` file.
fn parse_stat(stat: &str) -> Option<(char, u64)> {
    let mut fields = after_comm(stat)?.split_whitespace();
    let state = fields.next()?.chars().next()?;
    // Fields 4 to 21 lie between the state and the start time.
    let start_time = fields.nth(18)?.parse().ok()?;
    Some((state, start_time))
}

/// The start time in the text of a `/proc/<pid>/stat` file, or `None` when
/// it cannot be parsed.
fn start_from_stat(stat: &str) -> Option<u64> {
    parse_stat(stat).map(|(_, start)| start)
}

/// The parent pid (field 4) in the text of a `/proc/<pid>/stat` file.
fn parent_from_stat(stat: &str) -> Option<u32> {
    after_comm(stat)?.split_whitespace().nth(1)?.parse().ok()
}

/// `PF_KTHREAD` in the flags of `/proc/<pid>/stat`.
const PF_KTHREAD: u64 = 0x0020_0000;

/// Whether the text of a `/proc/<pid>/stat` file is a kernel thread's
/// (`PF_KTHREAD` in its flags, field 9); `None` when it cannot be parsed.
fn kernel_thread_from_stat(stat: &str) -> Option<bool> {
    // Fields 3 (state) to 8 lie before the flags.
    let flags: u64 = after_comm(stat)?.split_whitespace().nth(6)?.parse().ok()?;
    Some(flags & PF_KTHREAD != 0)
}

/// The command name (field 2, what `/proc/<pid>/comm` holds) in the text of
/// a `/proc/<pid>/stat` file: everything between the first `(` and the
/// last `)`.
fn command_from_stat(stat: &str) -> Option<&str> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    stat.get(open + 1..close)
}

/// The facts in the text of a `/proc/<pid>/stat` file.
fn info_from_stat(stat: &str) -> Option<ProcInfo> {
    let (state, start_time) = parse_stat(stat)?;
    Some(ProcInfo {
        parent: parent_from_stat(stat)?,
        start_time,
        command: command_from_stat(stat)?.trim().to_owned(),
        // A zombie (or a dying task) has exited; only its entry is left.
        zombie: matches!(state, 'Z' | 'X' | 'x'),
        kernel_thread: kernel_thread_from_stat(stat)?,
    })
}

/// What `/proc/<pid>/stat` says about process `pid`; `None` when it has no
/// readable entry. The start time is in clock ticks since boot.
#[must_use]
pub fn process(pid: u32) -> Option<ProcInfo> {
    info_from_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// The start time of the current process; `None` when `/proc/self/stat`
/// cannot be read or parsed.
#[must_use]
pub fn self_start_time() -> Option<u64> {
    start_from_stat(&fs::read_to_string("/proc/self/stat").ok()?)
}

/// This boot's id (`/proc/sys/kernel/random/boot_id`), read once; `None`
/// when it cannot be read.
#[must_use]
pub fn boot_id() -> Option<String> {
    static BOOT_ID: OnceLock<Option<String>> = OnceLock::new();
    BOOT_ID
        .get_or_init(|| {
            let text = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
            Some(text.trim().to_owned()).filter(|id| !id.is_empty())
        })
        .clone()
}

/// The environment of process `pid` (`/proc/<pid>/environ`), NUL-separated
/// `KEY=value` entries; `None` when it cannot be read (another user's
/// process, one gone).
#[must_use]
pub fn environ(pid: u32) -> Option<Vec<u8>> {
    fs::read(format!("/proc/{pid}/environ")).ok()
}

/// The arguments of process `pid` (`/proc/<pid>/cmdline`), the program
/// first; `None` when they cannot be read.
#[must_use]
pub fn args(pid: u32) -> Option<Vec<OsString>> {
    let cmdline = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let mut args: Vec<OsString> = cmdline
        .split(|b| *b == 0)
        .map(|arg| OsStr::from_bytes(arg).to_owned())
        .collect();
    // Each argument ends with a NUL, so the split leaves an empty last piece
    // (the only piece when there are no arguments, as for a zombie).
    if cmdline.is_empty() || cmdline.ends_with(b"\0") {
        args.pop();
    }
    Some(args)
}

/// The working directory of process `pid` (the `/proc/<pid>/cwd` link);
/// `None` when it cannot be read.
#[must_use]
pub fn cwd(pid: u32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

/// Every pid listed in `/proc`.
///
/// # Errors
/// [`io::Error`] when `/proc` cannot be listed.
pub fn pids() -> io::Result<Vec<u32>> {
    Ok(fs::read_dir("/proc")?
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect())
}

/// The files process `pid` holds open (`/proc/<pid>/fd/*`), read as the
/// iterator advances so a caller can stop at the first match; `None` when
/// its fd directory cannot be read (another user's process, one gone). An
/// fd whose file cannot be stat'ed is left out. Paths are not read: Linux
/// has no twins to match by path.
#[must_use]
pub fn open_files(pid: u32) -> Option<impl Iterator<Item = OpenFile>> {
    let fds = fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    Some(fds.flatten().filter_map(|fd| {
        let meta = fs::metadata(fd.path()).ok()?;
        let ft = meta.file_type();
        Some(OpenFile {
            dev: meta.dev(),
            ino: meta.ino(),
            rdev: (ft.is_char_device() || ft.is_block_device()).then(|| meta.rdev()),
            path: None,
        })
    }))
}

/// The other name of the same device node. Linux has none.
#[must_use]
pub fn twin(_path: &Path) -> Option<PathBuf> {
    None
}

/// The path duplicate detection compares: `path` with symlinks resolved,
/// or `path` itself when it does not exist.
#[must_use]
pub fn canonical_device_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Where USB identities of device nodes are read: a sysfs tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbSource {
    root: PathBuf,
}

impl UsbSource {
    /// The system's sysfs, at [`DEFAULT_SYSFS`].
    #[must_use]
    pub fn system() -> Self {
        Self::sysfs(DEFAULT_SYSFS)
    }

    /// A sysfs tree mounted at `root` (for tests).
    #[must_use]
    pub fn sysfs(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The USB identity of the device node of `kind` numbered `rdev`.
    ///
    /// Walks up from `<sysfs>/dev/{char,block}/<major>:<minor>`, never leaving
    /// the sysfs root. The first ancestor with `bInterfaceNumber` gives the
    /// interface; the first ancestor with both `idVendor` and `idProduct` is
    /// the USB device and ends the walk. Without a `serial` there, the device
    /// has none (a hub's serial further up must not be inherited). The node's
    /// path is not needed here.
    #[must_use]
    pub fn lookup(&self, _node: &Path, kind: NodeKind, rdev: u64) -> UsbLookup {
        let (major, minor) = (libc::major(rdev), libc::minor(rdev));
        let sub = match kind {
            NodeKind::Char => "char",
            NodeKind::Block => "block",
        };
        let link = self.root.join(format!("dev/{sub}/{major}:{minor}"));
        let (Ok(mut dir), Ok(root)) = (fs::canonicalize(link), fs::canonicalize(&self.root)) else {
            return UsbLookup::NotUsb;
        };
        let mut interface = None;
        while dir.starts_with(&root) && dir != root {
            let read = |name: &str| {
                fs::read_to_string(dir.join(name))
                    .ok()
                    .map(|s| s.trim().to_owned())
            };
            if interface.is_none() {
                interface = read("bInterfaceNumber");
            }
            if let (Some(vendor), Some(product)) = (read("idVendor"), read("idProduct")) {
                return match read("serial") {
                    Some(serial) => UsbLookup::Usb(UsbId {
                        vendor,
                        product,
                        serial,
                        interface,
                    }),
                    None => UsbLookup::UsbWithoutSerial,
                };
            }
            if !dir.pop() {
                break;
            }
        }
        UsbLookup::NotUsb
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stat line with fields 3..=22 numbered by position, so field 22
    /// reads 22.
    fn stat_with_comm(comm: &str) -> String {
        let tail: Vec<String> = (4..=52).map(|n| n.to_string()).collect();
        format!("1234 ({comm}) S {}", tail.join(" "))
    }

    #[test]
    fn reads_state_and_start_time() {
        assert_eq!(parse_stat(&stat_with_comm("sleep")), Some(('S', 22)));
    }

    #[test]
    fn comm_with_spaces_and_parens_is_skipped_whole() {
        assert_eq!(parse_stat(&stat_with_comm("a) (b c) 7")), Some(('S', 22)));
    }

    #[test]
    fn start_time_of_an_unparsable_stat_is_none() {
        assert_eq!(start_from_stat(""), None);
        assert_eq!(start_from_stat("1234 (sleep) S 1 2 3"), None);
        assert_eq!(start_from_stat("1234 (sleep) S x"), None);
        assert_eq!(start_from_stat(&stat_with_comm("sleep")), Some(22));
    }

    /// A stat line whose flags (field 9) are `flags`.
    fn stat_with_flags(flags: u32) -> String {
        format!("1234 (kworker/0:1) I 2 0 0 0 -1 {flags} 0 0 0 0 0 0 0 0 20 0 1 0 22 0 0")
    }

    #[test]
    fn a_kernel_threads_stat_says_so() {
        assert_eq!(
            kernel_thread_from_stat(&stat_with_flags(0x0020_8040)),
            Some(true)
        );
    }

    #[test]
    fn a_user_process_stat_is_no_kernel_thread() {
        assert_eq!(
            kernel_thread_from_stat(&stat_with_flags(0x0040_0100)),
            Some(false)
        );
        assert_eq!(kernel_thread_from_stat("garbage"), None);
    }

    #[test]
    fn truncated_stat_is_unreadable() {
        assert_eq!(parse_stat("1234 (sleep) S 1 2 3"), None);
        assert_eq!(parse_stat("garbage"), None);
    }

    #[test]
    fn parent_is_read_after_a_command_with_spaces_and_parens() {
        assert_eq!(parent_from_stat("42 (a) (b c) 7) S 17 42 42 0"), Some(17));
        assert_eq!(parent_from_stat("42 (sleep) S"), None);
    }

    #[test]
    fn command_is_everything_between_the_outer_parens() {
        assert_eq!(
            command_from_stat(&stat_with_comm("a) (b c")),
            Some("a) (b c")
        );
        assert_eq!(command_from_stat("garbage"), None);
    }

    #[test]
    fn a_zombies_stat_says_zombie() {
        let stat = stat_with_comm("sleep").replacen(") S ", ") Z ", 1);
        assert!(info_from_stat(&stat).unwrap().zombie);
        assert!(!info_from_stat(&stat_with_comm("sleep")).unwrap().zombie);
    }
}
