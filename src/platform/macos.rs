//! macOS: process facts from `sysctl` and `libproc`; USB identity from
//! the I/O Registry (`usb`).

use std::ffi::{CString, OsStr, OsString, c_char, c_int, c_void};
use std::fs;
use std::io;
use std::mem::{MaybeUninit, size_of};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::OnceLock;

use super::{OpenFile, ProcInfo};

mod usb;

pub use usb::UsbSource;

/// `struct extern_proc` from `<sys/proc.h>`, as `KERN_PROC` returns it.
/// Pointers are kept only as placeholders for the layout.
#[repr(C)]
#[allow(
    dead_code,
    clippy::struct_field_names,
    reason = "a layout mirror with the C names: the kernel writes every field, only some are read"
)]
struct ExternProc {
    /// `p_un.__p_starttime` (the union's other arm is two pointers of the
    /// same size).
    p_starttime: libc::timeval,
    p_vmspace: *mut c_void,
    p_sigacts: *mut c_void,
    p_flag: c_int,
    p_stat: u8,
    p_pid: libc::pid_t,
    p_oppid: libc::pid_t,
    p_dupfd: c_int,
    user_stack: *mut c_char,
    exit_thread: *mut c_void,
    p_debugger: c_int,
    sigwait: c_int,
    p_estcpu: u32,
    p_cpticks: c_int,
    p_pctcpu: u32,
    p_wchan: *mut c_void,
    p_wmesg: *mut c_char,
    p_swtime: u32,
    p_slptime: u32,
    p_realtimer: libc::itimerval,
    p_rtime: libc::timeval,
    p_uticks: u64,
    p_sticks: u64,
    p_iticks: u64,
    p_traceflag: c_int,
    p_tracep: *mut c_void,
    p_siglist: c_int,
    p_textvp: *mut c_void,
    p_holdcnt: c_int,
    p_sigmask: u32,
    p_sigignore: u32,
    p_sigcatch: u32,
    p_priority: u8,
    p_usrpri: u8,
    p_nice: u8,
    /// `MAXCOMLEN + 1` bytes, NUL-terminated.
    p_comm: [u8; 17],
    p_pgrp: *mut c_void,
    p_addr: *mut c_void,
    p_xstat: u16,
    p_acflag: u16,
    p_ru: *mut c_void,
}

/// `struct _pcred` from `<sys/sysctl.h>`.
#[repr(C)]
#[allow(
    dead_code,
    clippy::struct_field_names,
    reason = "a layout mirror with the C names: the kernel writes every field, only some are read"
)]
struct Pcred {
    pc_lock: [u8; 72],
    pc_ucred: *mut c_void,
    p_ruid: libc::uid_t,
    p_svuid: libc::uid_t,
    p_rgid: libc::gid_t,
    p_svgid: libc::gid_t,
    p_refcnt: c_int,
}

/// `struct _ucred` from `<sys/sysctl.h>`.
#[repr(C)]
#[allow(
    dead_code,
    clippy::struct_field_names,
    reason = "a layout mirror with the C names: the kernel writes every field, only some are read"
)]
struct Ucred {
    cr_ref: i32,
    cr_uid: libc::uid_t,
    cr_ngroups: i16,
    /// `NGROUPS` (16) groups.
    cr_groups: [libc::gid_t; 16],
}

/// `struct vmspace` from `<sys/vm.h>` (placeholders only).
#[repr(C)]
#[allow(
    dead_code,
    clippy::struct_field_names,
    reason = "a layout mirror with the C names: the kernel writes every field, only some are read"
)]
struct Vmspace {
    dummy: i32,
    dummy2: *mut c_char,
    dummy3: [i32; 5],
    dummy4: [*mut c_char; 3],
}

/// `struct eproc` from `<sys/sysctl.h>`.
#[repr(C)]
#[allow(
    dead_code,
    clippy::struct_field_names,
    reason = "a layout mirror with the C names: the kernel writes every field, only some are read"
)]
struct Eproc {
    e_paddr: *mut c_void,
    e_sess: *mut c_void,
    e_pcred: Pcred,
    e_ucred: Ucred,
    e_vm: Vmspace,
    e_ppid: libc::pid_t,
    e_pgid: libc::pid_t,
    e_jobc: i16,
    e_tdev: libc::dev_t,
    e_tpgid: libc::pid_t,
    e_tsess: *mut c_void,
    /// `WMESGLEN + 1` bytes.
    e_wmesg: [u8; 8],
    e_xsize: i32,
    e_xrssize: i16,
    e_xccount: i16,
    e_xswrss: i16,
    e_flag: i32,
    /// `COMAPAT_MAXLOGNAME` bytes.
    e_login: [u8; 12],
    e_spare: [i32; 4],
}

/// `struct kinfo_proc` from `<sys/sysctl.h>`; `libc` has no definition.
#[repr(C)]
struct KinfoProc {
    kp_proc: ExternProc,
    kp_eproc: Eproc,
}

const _: () = assert!(size_of::<ExternProc>() == 296);
const _: () = assert!(size_of::<Eproc>() == 352);
const _: () = assert!(size_of::<KinfoProc>() == 648);

/// `struct proc_fileinfo` from `<sys/proc_info.h>`.
#[repr(C)]
#[allow(
    dead_code,
    clippy::struct_field_names,
    reason = "a layout mirror with the C names: the kernel writes every field, only some are read"
)]
struct ProcFileinfo {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: libc::off_t,
    fi_type: i32,
    fi_guardflags: u32,
}

/// `struct vnode_fdinfowithpath` from `<sys/proc_info.h>`; `libc` has no
/// definition.
#[repr(C)]
struct VnodeFdinfoWithPath {
    pfi: ProcFileinfo,
    pvip: libc::vnode_info_path,
}

const _: () = assert!(size_of::<ProcFileinfo>() == 24);
const _: () = assert!(size_of::<libc::vnode_info_path>() == 1176);
const _: () = assert!(size_of::<VnodeFdinfoWithPath>() == 1200);

/// `PROC_PIDFDVNODEPATHINFO` from `<sys/proc_info.h>`; `libc` has no
/// definition.
const PROC_PIDFDVNODEPATHINFO: c_int = 2;

/// `size_of::<T>()` as the `c_int` the `libproc` calls take.
fn c_size<T>() -> c_int {
    // Only called for the `libproc` structs above, each a few KiB at most.
    c_int::try_from(size_of::<T>()).expect("FFI struct sizes fit in c_int")
}

/// The bytes of a C string field, up to its first NUL.
fn c_bytes(chars: &[c_char]) -> Vec<u8> {
    chars
        .iter()
        .map(|c| u8::from_ne_bytes(c.to_ne_bytes()))
        .take_while(|b| *b != 0)
        .collect()
}

/// A `vnode_info_path`'s path; `None` when it is empty.
fn vnode_path(info: &libc::vnode_info_path) -> Option<PathBuf> {
    let bytes = c_bytes(info.vip_path.as_flattened());
    (!bytes.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(&bytes)))
}

/// A device number from `libproc` (an unsigned 32 bits) widened the way
/// `std::os::unix::fs::MetadataExt` widens `dev_t` (a signed 32 bits on
/// macOS), so the two compare equal.
fn dev_number(raw: u32) -> u64 {
    i64::from(raw.cast_signed()).cast_unsigned()
}

/// `sysctl(mib)` into `buf`; the number of bytes it wrote, or `None` when
/// it fails.
fn sysctl(mib: &mut [c_int], buf: *mut c_void, len: usize) -> Option<usize> {
    let mut size = len;
    let depth = u32::try_from(mib.len()).ok()?;
    // SAFETY: `mib` is a valid array of `depth` ints, `buf` points to at
    // least `len` writable bytes (the callers own such a buffer), and
    // `size` tells the kernel that bound; no new value is set.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            depth,
            buf,
            &raw mut size,
            ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then_some(size)
}

/// The `kinfo_proc` of process `pid`; `None` when there is no such process.
fn kinfo(pid: u32) -> Option<KinfoProc> {
    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROC,
        libc::KERN_PROC_PID,
        c_int::try_from(pid).ok()?,
    ];
    let mut info = MaybeUninit::<KinfoProc>::zeroed();
    let len = sysctl(&mut mib, info.as_mut_ptr().cast(), size_of::<KinfoProc>())?;
    // A missing process gives success with nothing written.
    if len != size_of::<KinfoProc>() {
        return None;
    }
    // SAFETY: the kernel filled the whole struct, and every bit pattern is
    // valid for its integer, array and raw pointer fields.
    Some(unsafe { info.assume_init() })
}

/// The facts in a `kinfo_proc`.
fn info_from_kinfo(kp: &KinfoProc) -> Option<ProcInfo> {
    let started = kp.kp_proc.p_starttime;
    let start_time = u64::try_from(started.tv_sec)
        .ok()?
        .checked_mul(1_000_000)?
        .checked_add(u64::try_from(started.tv_usec).ok()?)?;
    let command: Vec<u8> = kp
        .kp_proc
        .p_comm
        .iter()
        .copied()
        .take_while(|b| *b != 0)
        .collect();
    Some(ProcInfo {
        parent: u32::try_from(kp.kp_eproc.e_ppid).ok()?,
        start_time,
        command: String::from_utf8_lossy(&command).into_owned(),
        zombie: u32::from(kp.kp_proc.p_stat) == libc::SZOMB,
        kernel_thread: false,
    })
}

/// What `sysctl` `KERN_PROC_PID` says about process `pid` (any user's);
/// `None` when there is no such process. The start time is in
/// microseconds since the epoch.
#[must_use]
pub fn process(pid: u32) -> Option<ProcInfo> {
    info_from_kinfo(&kinfo(pid)?)
}

/// The start time of the current process; `None` when it cannot be read.
#[must_use]
pub fn self_start_time() -> Option<u64> {
    process(std::process::id()).map(|p| p.start_time)
}

/// This boot's id (`kern.bootsessionuuid`), read once; `None` when it
/// cannot be read.
#[must_use]
pub fn boot_id() -> Option<String> {
    static BOOT_ID: OnceLock<Option<String>> = OnceLock::new();
    BOOT_ID.get_or_init(read_boot_id).clone()
}

fn read_boot_id() -> Option<String> {
    let name = CString::new("kern.bootsessionuuid").ok()?;
    let mut buf = [0u8; 64];
    let mut size = buf.len();
    // SAFETY: `name` is NUL-terminated, `buf` has `size` writable bytes,
    // and no new value is set.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &raw mut size,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    let text = buf.get(..size)?;
    let text = text.split(|b| *b == 0).next()?;
    let id = String::from_utf8_lossy(text).trim().to_owned();
    (!id.is_empty()).then_some(id)
}

/// The largest argument and environment area (`KERN_ARGMAX`).
fn arg_max() -> Option<usize> {
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    let mut max: c_int = 0;
    let len = sysctl(&mut mib, (&raw mut max).cast(), size_of::<c_int>())?;
    if len != size_of::<c_int>() {
        return None;
    }
    usize::try_from(max).ok()
}

/// The `KERN_PROCARGS2` area of process `pid`; `None` when it cannot be
/// read (another user's process, one gone, a zombie).
fn procargs(pid: u32) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; arg_max()?];
    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROCARGS2,
        c_int::try_from(pid).ok()?,
    ];
    let len = sysctl(&mut mib, buf.as_mut_ptr().cast(), buf.len())?;
    buf.truncate(len);
    Some(buf)
}

/// Arguments and environment parsed from a `KERN_PROCARGS2` area.
#[derive(Debug, PartialEq, Eq)]
struct ProcArgs<'a> {
    args: Vec<&'a [u8]>,
    env: Vec<&'a [u8]>,
}

/// Parses a `KERN_PROCARGS2` area: `argc` (a native-endian `i32`), the
/// executable path and its NUL padding, `argc` NUL-terminated arguments,
/// then NUL-terminated strings to the end. The environment is every
/// non-empty string after the arguments that holds a `=`. `None` when the
/// area is too short to hold `argc` or `argc` is negative. An area that
/// ends before `argc` arguments gives the ones it holds (the last kept as
/// read, even without its NUL) and no environment.
///
/// XNU (`exec_extract_strings`, `exec_add_apple_strings`) lays out the
/// environment, NUL padding to pointer alignment (possibly none), then
/// the `apple[]` strings (`pfz=`, `stack_guard=`, `ptr_munge=`, ...), and
/// the area does not say where the environment ends. An empty string is
/// no boundary: `execve` accepts empty environment entries, and the
/// padding may be absent. So the `apple[]` strings are kept with the
/// environment. They come after it, so a first-match lookup sees the
/// process's own value first, and their lowercase keys are not variables
/// the clerk reads.
fn parse_procargs(area: &[u8]) -> Option<ProcArgs<'_>> {
    let (argc, rest) = area.split_first_chunk::<4>()?;
    let argc = usize::try_from(i32::from_ne_bytes(*argc)).ok()?;
    // Skip the executable path, then the NULs after it.
    let after_path = rest.iter().position(|b| *b == 0).unwrap_or(rest.len());
    let rest = &rest[after_path..];
    let first = rest.iter().position(|b| *b != 0).unwrap_or(rest.len());
    let body = &rest[first..];
    // The last string's NUL ends it; it starts no further (empty) string.
    let body = body.strip_suffix(&[0]).unwrap_or(body);
    let mut strings = (!body.is_empty())
        .then(|| body.split(|b| *b == 0))
        .into_iter()
        .flatten();
    let arguments = strings.by_ref().take(argc).collect();
    let env = strings
        .filter(|s| !s.is_empty() && s.contains(&b'='))
        .collect();
    Some(ProcArgs {
        args: arguments,
        env,
    })
}

/// The environment of process `pid`, NUL-separated `KEY=value` entries
/// (each ending with a NUL) followed by the kernel's `apple[]` strings,
/// which cannot be told apart from it (see `parse_procargs`); `None` when
/// it cannot be read (another user's process, one gone).
#[must_use]
pub fn environ(pid: u32) -> Option<Vec<u8>> {
    let area = procargs(pid)?;
    let parsed = parse_procargs(&area)?;
    let mut environ = Vec::new();
    for entry in parsed.env {
        environ.extend_from_slice(entry);
        environ.push(0);
    }
    Some(environ)
}

/// The arguments of process `pid`, the program first; `None` when they
/// cannot be read.
#[must_use]
pub fn args(pid: u32) -> Option<Vec<OsString>> {
    let area = procargs(pid)?;
    Some(
        parse_procargs(&area)?
            .args
            .into_iter()
            .map(|arg| OsStr::from_bytes(arg).to_owned())
            .collect(),
    )
}

/// The working directory of process `pid` (`PROC_PIDVNODEPATHINFO`);
/// `None` when it cannot be read.
#[must_use]
pub fn cwd(pid: u32) -> Option<PathBuf> {
    let pid = c_int::try_from(pid).ok()?;
    let mut info = MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    let size = c_size::<libc::proc_vnodepathinfo>();
    // SAFETY: `info` has `size` writable bytes, the size passed.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    // SAFETY: the kernel filled the whole struct; it holds only integers
    // and byte arrays, valid for any bit pattern.
    let info = unsafe { info.assume_init() };
    vnode_path(&info.pvi_cdir)
}

/// Fills a buffer of `zero`s through `fill`, which writes up to the
/// buffer's length in items and answers how many it wrote. Starts with
/// `room` items and doubles while an answer fills the buffer, since a full
/// buffer may have left items out. `None` when `fill` fails or the buffer
/// cannot grow further.
fn fill_growing<T: Clone>(
    zero: T,
    mut room: usize,
    mut fill: impl FnMut(&mut [T]) -> Option<usize>,
) -> Option<Vec<T>> {
    loop {
        let mut buf = vec![zero.clone(); room.max(1)];
        let n = fill(&mut buf)?;
        if n < buf.len() {
            buf.truncate(n);
            return Some(buf);
        }
        room = buf.len().checked_mul(2)?;
    }
}

/// `len` items of `T` as the byte count the `libproc` calls take; `None`
/// when it does not fit in a `c_int`.
fn c_bytes_for<T>(len: usize) -> Option<c_int> {
    c_int::try_from(len.checked_mul(size_of::<T>())?).ok()
}

/// Every pid on the system (`proc_listallpids`).
///
/// # Errors
/// [`io::Error`] when the pids cannot be listed.
pub fn pids() -> io::Result<Vec<u32>> {
    // SAFETY: a null buffer only asks for the count.
    let count = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
    let count = usize::try_from(count).map_err(|_| io::Error::last_os_error())?;
    // Room for processes started since the count.
    let pids = fill_growing::<libc::pid_t>(0, count + 64, |buf| {
        let bytes = c_bytes_for::<libc::pid_t>(buf.len())?;
        // SAFETY: `buf` has `bytes` writable bytes, the size passed.
        let n = unsafe { libc::proc_listallpids(buf.as_mut_ptr().cast(), bytes) };
        // The answer counts pids, not bytes.
        usize::try_from(n).ok()
    })
    .ok_or_else(io::Error::last_os_error)?;
    Ok(pids
        .into_iter()
        .filter_map(|pid| u32::try_from(pid).ok())
        .collect())
}

/// The fds process `pid` has open (`PROC_PIDLISTFDS`); `None` when they
/// cannot be listed (another user's process, one gone).
fn fds(pid: c_int) -> Option<Vec<libc::proc_fdinfo>> {
    // SAFETY: a null buffer only asks for the size needed.
    let needed = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, ptr::null_mut(), 0) };
    let needed = usize::try_from(needed).ok().filter(|n| *n > 0)?;
    let zero = libc::proc_fdinfo {
        proc_fd: 0,
        proc_fdtype: 0,
    };
    // Room for fds opened since the size was asked.
    let room = needed / size_of::<libc::proc_fdinfo>() + 16;
    fill_growing(zero, room, |buf| {
        let bytes = c_bytes_for::<libc::proc_fdinfo>(buf.len())?;
        // SAFETY: `buf` has `bytes` writable bytes, the size passed.
        let n = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                buf.as_mut_ptr().cast(),
                bytes,
            )
        };
        // The answer counts bytes; a failure is negative, no fds is zero.
        Some(usize::try_from(n).ok()? / size_of::<libc::proc_fdinfo>())
    })
}

/// What `PROC_PIDFDVNODEPATHINFO` says about fd `fd` of process `pid`;
/// `None` when it cannot be read (closed meanwhile).
fn vnode_of(pid: c_int, fd: c_int) -> Option<OpenFile> {
    let mut info = MaybeUninit::<VnodeFdinfoWithPath>::zeroed();
    let size = c_size::<VnodeFdinfoWithPath>();
    // SAFETY: `info` has `size` writable bytes, the size passed.
    let n = unsafe {
        libc::proc_pidfdinfo(
            pid,
            fd,
            PROC_PIDFDVNODEPATHINFO,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    // SAFETY: the kernel filled the whole struct; it holds only integers
    // and byte arrays, valid for any bit pattern.
    let info = unsafe { info.assume_init() };
    let stat = &info.pvip.vip_vi.vi_stat;
    let kind = stat.vst_mode & libc::S_IFMT;
    Some(OpenFile {
        dev: dev_number(stat.vst_dev),
        ino: stat.vst_ino,
        rdev: (kind == libc::S_IFCHR || kind == libc::S_IFBLK).then(|| dev_number(stat.vst_rdev)),
        path: vnode_path(&info.pvip),
    })
}

/// The files process `pid` holds open: its vnode fds (`PROC_PIDLISTFDS`,
/// `PROC_PIDFDVNODEPATHINFO`), each read as the iterator advances so a
/// caller can stop at the first match; `None` when its fds cannot be
/// listed (another user's process, one gone). An fd that cannot be read is
/// left out.
#[must_use]
pub fn open_files(pid: u32) -> Option<impl Iterator<Item = OpenFile>> {
    let pid = c_int::try_from(pid).ok()?;
    let vnode = u32::try_from(libc::PROX_FDTYPE_VNODE).ok()?;
    Some(
        fds(pid)?
            .into_iter()
            .filter(move |fd| fd.proc_fdtype == vnode)
            .filter_map(move |fd| vnode_of(pid, fd.proc_fd)),
    )
}

/// The other name of the same device node: `/dev/cu.<rest>` for
/// `/dev/tty.<rest>` and the reverse, by name alone. `None` for any other
/// path, or when `<rest>` is empty.
#[must_use]
pub fn twin(path: &Path) -> Option<PathBuf> {
    let name = path.to_str()?;
    let (from, to) = if name.starts_with("/dev/cu.") {
        ("/dev/cu.", "/dev/tty.")
    } else if name.starts_with("/dev/tty.") {
        ("/dev/tty.", "/dev/cu.")
    } else {
        return None;
    };
    let rest = &name[from.len()..];
    (!rest.is_empty()).then(|| PathBuf::from(format!("{to}{rest}")))
}

/// `/dev/tty.<rest>` as `/dev/cu.<rest>` by name; any other path as is.
fn as_cu(path: &Path) -> PathBuf {
    match twin(path) {
        Some(other) if path.to_str().is_some_and(|p| p.starts_with("/dev/tty.")) => other,
        _ => path.to_path_buf(),
    }
}

/// [`canonical_device_path`] with the symlink resolver given, so a link to
/// a `tty.` node can be tested without a device.
fn canonical_with(path: &Path, resolve: impl Fn(&Path) -> io::Result<PathBuf>) -> PathBuf {
    // Follow the path as given first: `/dev/tty.alias` may link to a node
    // while `/dev/cu.alias` does not exist. Only a path that cannot be
    // resolved is mapped by name.
    as_cu(&resolve(path).unwrap_or_else(|_| path.to_path_buf()))
}

/// The path duplicate detection compares: `path` with symlinks resolved,
/// or itself when it cannot be resolved, and then `/dev/tty.<rest>` as
/// `/dev/cu.<rest>` by name, even when that node does not exist.
#[must_use]
pub fn canonical_device_path(path: &Path) -> PathBuf {
    canonical_with(path, |p: &Path| fs::canonicalize(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `KERN_PROCARGS2` area for `argc`, `path` and NUL-terminated
    /// `strings`, with `pad` NULs after the path.
    fn area(argc: i32, path: &str, pad: usize, strings: &[&str]) -> Vec<u8> {
        let mut a = argc.to_ne_bytes().to_vec();
        a.extend_from_slice(path.as_bytes());
        a.extend(std::iter::repeat_n(0, pad + 1));
        for s in strings {
            a.extend_from_slice(s.as_bytes());
            a.push(0);
        }
        a
    }

    #[test]
    fn a_symlink_to_a_tty_node_maps_to_the_cu_twin() {
        let resolve = |_: &Path| Ok(PathBuf::from("/dev/tty.usbserial-1"));
        assert_eq!(
            canonical_with(Path::new("/tmp/mylink"), resolve),
            PathBuf::from("/dev/cu.usbserial-1")
        );
    }

    /// `/dev/tty.alias` links to `/dev/tty.usbmodem1` and `/dev/cu.alias`
    /// does not exist: the link is followed, not the missing `cu` name.
    #[test]
    fn a_tty_link_whose_cu_name_is_missing_follows_the_link() {
        let resolve = |p: &Path| {
            if p == Path::new("/dev/tty.alias") {
                Ok(PathBuf::from("/dev/tty.usbmodem1"))
            } else {
                Err(io::Error::from(io::ErrorKind::NotFound))
            }
        };
        assert_eq!(
            canonical_with(Path::new("/dev/tty.alias"), resolve),
            PathBuf::from("/dev/cu.usbmodem1")
        );
    }

    #[test]
    fn an_unresolvable_tty_path_maps_by_name() {
        let resolve = |_: &Path| Err(io::Error::from(io::ErrorKind::NotFound));
        assert_eq!(
            canonical_with(Path::new("/dev/tty.x"), resolve),
            PathBuf::from("/dev/cu.x")
        );
    }

    /// The kernel's `apple[]` strings follow the environment with no
    /// reliable boundary, so they are kept with it.
    #[test]
    fn procargs_splits_arguments_from_the_environment() {
        let a = area(
            2,
            "/bin/sleep",
            3,
            &["sleep", "30", "A=1", "B=2", "", "ptr_munge="],
        );
        assert_eq!(
            parse_procargs(&a),
            Some(ProcArgs {
                args: vec![b"sleep".as_slice(), b"30"],
                env: vec![b"A=1".as_slice(), b"B=2", b"ptr_munge="],
            })
        );
    }

    /// `execve` accepts an empty environment string; entries after it
    /// still count.
    #[test]
    fn procargs_keeps_entries_after_an_empty_one() {
        let a = area(1, "/x", 0, &["x", "A=1", "", "CLAUDE_CODE_SESSION_ID=s-1"]);
        assert_eq!(
            parse_procargs(&a).unwrap().env,
            vec![b"A=1".as_slice(), b"CLAUDE_CODE_SESSION_ID=s-1"]
        );
    }

    #[test]
    fn procargs_environment_skips_strings_without_an_equals_sign() {
        let a = area(1, "/x", 0, &["x", "A=1", "junk", "B=2"]);
        assert_eq!(
            parse_procargs(&a).unwrap().env,
            vec![b"A=1".as_slice(), b"B=2"]
        );
    }

    #[test]
    fn procargs_environment_runs_to_the_end_without_an_empty_string() {
        let a = area(1, "/x", 0, &["x", "A=1"]);
        assert_eq!(parse_procargs(&a).unwrap().env, vec![b"A=1".as_slice()]);
    }

    #[test]
    fn procargs_cut_short_keeps_what_is_there() {
        let a = area(3, "/x", 0, &["x"]);
        let parsed = parse_procargs(&a).unwrap();
        assert_eq!(parsed.args, vec![b"x".as_slice()]);
        assert_eq!(parsed.env, Vec::<&[u8]>::new());
    }

    #[test]
    fn procargs_too_short_for_argc_or_negative_is_none() {
        assert_eq!(parse_procargs(&[]), None);
        assert_eq!(parse_procargs(&[1, 0]), None);
        assert_eq!(parse_procargs(&area(-1, "/x", 0, &["x"])), None);
    }

    #[test]
    fn procargs_of_only_argc_has_nothing() {
        let a = 0i32.to_ne_bytes();
        let parsed = parse_procargs(&a).unwrap();
        assert_eq!(
            parsed,
            ProcArgs {
                args: Vec::new(),
                env: Vec::new(),
            }
        );
    }

    /// A `fill` over `available` items: writes as many as fit and
    /// answers how many it wrote, counting each call.
    fn source(available: usize, calls: &mut usize) -> impl FnMut(&mut [u32]) -> Option<usize> + '_ {
        move |buf| {
            *calls += 1;
            let n = available.min(buf.len());
            for (i, slot) in buf.iter_mut().take(n).enumerate() {
                *slot = u32::try_from(i).unwrap() + 1;
            }
            Some(n)
        }
    }

    #[test]
    fn fill_growing_with_room_to_spare_reads_once() {
        let mut calls = 0;
        let got = fill_growing(0, 8, source(5, &mut calls)).unwrap();
        assert_eq!(got, vec![1, 2, 3, 4, 5]);
        assert_eq!(calls, 1);
    }

    #[test]
    fn fill_growing_doubles_while_the_answer_fills_the_buffer() {
        let mut calls = 0;
        let got = fill_growing(0, 4, source(20, &mut calls)).unwrap();
        assert_eq!(got, (1..=20).collect::<Vec<u32>>());
        // 4, 8 and 16 come back full; 32 does not.
        assert_eq!(calls, 4);
    }

    #[test]
    fn fill_growing_on_an_exact_fit_reads_again() {
        let mut calls = 0;
        let got = fill_growing(0, 4, source(4, &mut calls)).unwrap();
        assert_eq!(got, vec![1, 2, 3, 4]);
        assert_eq!(calls, 2);
    }

    #[test]
    fn fill_growing_with_nothing_is_empty() {
        let mut calls = 0;
        assert_eq!(fill_growing(0, 0, source(0, &mut calls)), Some(vec![]));
    }

    #[test]
    fn fill_growing_on_a_failed_fill_is_none() {
        assert_eq!(fill_growing(0u32, 4, |_| None), None);
    }

    #[test]
    fn a_negative_dev_t_widens_as_std_does() {
        assert_eq!(dev_number(0x0100_0004), 0x0100_0004);
        assert_eq!(dev_number(u32::MAX), u64::MAX);
    }
}
