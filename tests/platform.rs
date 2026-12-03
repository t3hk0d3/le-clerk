//! Behaviour tests for the platform layer: the OS-specific process, file
//! and device facts every other module reads through `leclerk::platform`.

use std::ffi::OsString;
use std::fs::{self, File};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

use leclerk::platform::{self, OpenFile};
use tempfile::TempDir;

/// A child process, killed and reaped when dropped.
struct Kid(Child);

impl Kid {
    fn pid(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for Kid {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn(cmd: &mut Command) -> Kid {
    Kid(cmd.spawn().unwrap())
}

/// `sleep 30`.
fn sleeper() -> Kid {
    spawn(Command::new("sleep").arg("30"))
}

/// Polls `f` until it is true, for up to five seconds.
fn eventually(mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

/// A child that has finished exec'ing `sleep`: polls until its command is
/// `sleep` and its arguments are readable. The kernel names the new
/// program before it lays out the arguments and environment, so the name
/// alone does not say they are there yet.
fn sleeping(kid: Kid) -> Kid {
    let pid = kid.pid();
    assert!(eventually(|| {
        platform::process(pid).is_some_and(|p| p.command == "sleep")
            && platform::args(pid).is_some_and(|args| !args.is_empty())
    }));
    kid
}

fn this_pid() -> u32 {
    std::process::id()
}

mod process {
    use super::*;

    mod on_this_process {
        use super::*;

        #[test]
        fn parent_equals_getppid() {
            // SAFETY: `getppid` has no preconditions and cannot fail.
            let ppid = unsafe { libc::getppid() };
            let info = platform::process(this_pid()).unwrap();
            assert_eq!(i64::from(info.parent), i64::from(ppid));
        }

        #[test]
        fn start_time_is_non_zero_and_equal_on_two_reads() {
            let first = platform::process(this_pid()).unwrap().start_time;
            let second = platform::process(this_pid()).unwrap().start_time;
            assert_ne!(first, 0);
            assert_eq!(first, second);
        }

        #[test]
        fn self_start_time_equals_its_start_time() {
            assert_eq!(
                platform::self_start_time(),
                Some(platform::process(this_pid()).unwrap().start_time)
            );
        }
    }

    mod on_a_live_child {
        use super::*;

        #[test]
        fn parent_is_this_process() {
            let kid = sleeper();
            assert_eq!(platform::process(kid.pid()).unwrap().parent, this_pid());
        }

        #[test]
        fn command_is_sleep() {
            let kid = sleeping(sleeper());
            assert_eq!(platform::process(kid.pid()).unwrap().command, "sleep");
        }

        #[test]
        fn zombie_is_false() {
            let kid = sleeper();
            assert!(!platform::process(kid.pid()).unwrap().zombie);
        }
    }

    mod on_a_zombie_child {
        use super::*;

        #[test]
        fn says_zombie() {
            let kid = spawn(&mut Command::new("true"));
            let pid = kid.pid();
            // Not waited for: once it exits it stays a zombie until reaped.
            assert!(eventually(
                || platform::process(pid).is_some_and(|p| p.zombie)
            ));
        }
    }

    mod on_a_reaped_child {
        use super::*;

        #[test]
        fn returns_none() {
            let mut child = Command::new("true").spawn().unwrap();
            let pid = child.id();
            child.wait().unwrap();
            assert!(platform::process(pid).is_none());
        }
    }

    mod on_pid_1 {
        use super::*;

        #[test]
        fn returns_some() {
            assert!(platform::process(1).is_some());
        }
    }
}

mod boot_id {
    use super::*;

    #[test]
    fn returns_some_non_empty_and_equal_on_two_calls() {
        let first = platform::boot_id().unwrap();
        assert_ne!(first, "");
        assert_eq!(platform::boot_id(), Some(first));
    }
}

mod environ {
    use super::*;

    mod on_a_child_started_with_the_session_variable {
        use super::*;

        #[test]
        fn contains_the_entry() {
            let kid = sleeping(spawn(
                Command::new("sleep")
                    .arg("30")
                    .env("CLAUDE_CODE_SESSION_ID", "s-test"),
            ));
            let environ = platform::environ(kid.pid()).unwrap();
            assert!(
                environ
                    .split(|b| *b == 0)
                    .any(|entry| entry == b"CLAUDE_CODE_SESSION_ID=s-test")
            );
        }
    }

    mod on_a_reaped_child {
        use super::*;

        #[test]
        fn returns_none() {
            let mut child = Command::new("true").spawn().unwrap();
            let pid = child.id();
            child.wait().unwrap();
            assert_eq!(platform::environ(pid), None);
        }
    }
}

mod args {
    use super::*;

    mod on_a_sleep_child {
        use super::*;

        #[test]
        fn returns_its_arguments() {
            let kid = sleeping(sleeper());
            assert_eq!(
                platform::args(kid.pid()),
                Some(vec![OsString::from("sleep"), OsString::from("30")])
            );
        }
    }
}

mod cwd {
    use super::*;

    mod on_a_child_started_in_a_directory {
        use super::*;

        #[test]
        fn returns_it_canonicalised() {
            let dir = TempDir::new().unwrap();
            let kid = sleeping(spawn(
                Command::new("sleep").arg("30").current_dir(dir.path()),
            ));
            assert_eq!(
                platform::cwd(kid.pid()),
                Some(fs::canonicalize(dir.path()).unwrap())
            );
        }
    }
}

mod pids {
    use super::*;

    #[test]
    fn contains_this_process_and_a_live_child() {
        let kid = sleeper();
        let pids = platform::pids().unwrap();
        assert!(pids.contains(&this_pid()));
        assert!(pids.contains(&kid.pid()));
    }
}

mod open_files {
    use super::*;

    /// `(dev, ino)` of `path`.
    fn key(path: &Path) -> (u64, u64) {
        let meta = fs::metadata(path).unwrap();
        (meta.dev(), meta.ino())
    }

    fn has(files: &mut impl Iterator<Item = OpenFile>, (dev, ino): (u64, u64)) -> bool {
        files.any(|f| f.dev == dev && f.ino == ino)
    }

    mod on_a_child_holding_a_file_open {
        use super::*;

        #[test]
        fn contains_an_entry_with_its_dev_and_ino() {
            let dir = TempDir::new().unwrap();
            let held = dir.path().join("held");
            File::create(&held).unwrap();
            let kid = spawn(
                Command::new("sleep")
                    .arg("30")
                    .stdin(File::open(&held).unwrap()),
            );
            let target = key(&held);
            assert!(eventually(
                || platform::open_files(kid.pid()).is_some_and(|mut files| has(&mut files, target))
            ));
        }
    }

    mod on_a_reaped_child {
        use super::*;

        #[test]
        fn returns_none() {
            let mut child = Command::new("true").spawn().unwrap();
            let pid = child.id();
            child.wait().unwrap();
            assert!(platform::open_files(pid).is_none());
        }
    }

    /// Linux has no twins to match by path, so it reads no fd paths.
    #[cfg(target_os = "linux")]
    mod on_linux {
        use super::*;

        #[test]
        fn entries_carry_no_path() {
            let files: Vec<OpenFile> = platform::open_files(this_pid()).unwrap().collect();
            assert_ne!(files.len(), 0);
            assert!(files.iter().all(|f| f.path.is_none()));
        }
    }
}

#[cfg(target_os = "linux")]
mod twin {
    use super::*;

    mod on_any_path_on_linux {
        use super::*;

        #[test]
        fn returns_none() {
            for path in ["/dev/cu.usbserial-1420", "/dev/ttyUSB0", "/tmp/x"] {
                assert_eq!(platform::twin(Path::new(path)), None);
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod twin_on_macos {
    use super::*;

    #[test]
    fn maps_cu_to_tty_and_back() {
        assert_eq!(
            platform::twin(Path::new("/dev/cu.usbserial-1420")),
            Some(PathBuf::from("/dev/tty.usbserial-1420"))
        );
        assert_eq!(
            platform::twin(Path::new("/dev/tty.usbserial-1420")),
            Some(PathBuf::from("/dev/cu.usbserial-1420"))
        );
    }

    #[test]
    fn gives_none_for_other_paths() {
        for path in ["/dev/cu.", "/dev/tty.", "/dev/ttyS0", "/tmp/cu.x"] {
            assert_eq!(platform::twin(Path::new(path)), None, "{path}");
        }
    }
}

mod canonical_device_path {
    use super::*;

    #[cfg(target_os = "macos")]
    mod on_a_tty_node_name {
        use super::*;

        #[test]
        fn returns_the_cu_name_even_when_missing() {
            assert_eq!(
                platform::canonical_device_path(Path::new("/dev/tty.usbserial-1420")),
                PathBuf::from("/dev/cu.usbserial-1420")
            );
        }

        #[test]
        fn leaves_a_cu_name_alone() {
            assert_eq!(
                platform::canonical_device_path(Path::new("/dev/cu.usbserial-1420")),
                PathBuf::from("/dev/cu.usbserial-1420")
            );
        }
    }

    mod on_a_symlink {
        use super::*;

        #[test]
        fn returns_its_target_canonicalised() {
            let dir = TempDir::new().unwrap();
            let target = dir.path().join("node");
            File::create(&target).unwrap();
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert_eq!(
                platform::canonical_device_path(&link),
                fs::canonicalize(&target).unwrap()
            );
        }
    }

    mod on_a_missing_path {
        use super::*;

        #[test]
        fn returns_the_path_itself() {
            let path = PathBuf::from("/nonexistent/clerk-node");
            assert_eq!(platform::canonical_device_path(&path), path);
        }
    }
}

mod usb_source_lookup {
    use super::*;
    use leclerk::platform::{NodeKind, UsbLookup, UsbSource};

    mod on_dev_null {
        use super::*;

        #[test]
        fn returns_not_usb() {
            let rdev = fs::metadata("/dev/null").unwrap().rdev();
            assert_eq!(
                UsbSource::system().lookup(Path::new("/dev/null"), NodeKind::Char, rdev),
                UsbLookup::NotUsb
            );
        }
    }
}
