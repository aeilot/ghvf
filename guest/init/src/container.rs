//! Start the one container process of this VM, as PID 1 of its own namespace.
use crate::system::{ROOT, attach};
use anyhow::{Context, Result, bail, ensure};
use ghvf_init::{CHUNK, Identity, Process, Start, Window, candidates, environment, identity};
use nix::{
    fcntl::{FcntlArg, OFlag, fcntl},
    mount::{MntFlags, MsFlags as M, mount, umount2},
    sched::{CloneFlags, unshare},
    sys::stat::{Mode, SFlag, makedev, mknod, umask},
    unistd::{ForkResult, Pid, chroot, fork, pipe2, sethostname, setsid},
};
use std::{
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::{DirBuilderExt, chown, symlink},
    },
    path::Path,
};

/// Docker's default set without MKNOD: the kernel has no BPF, so a device
/// cgroup cannot stop a container from opening the root disk or control port.
const CAPABILITIES: [i32; 13] = [
    0,  // CHOWN
    1,  // DAC_OVERRIDE
    3,  // FOWNER
    4,  // FSETID
    5,  // KILL
    6,  // SETGID
    7,  // SETUID
    8,  // SETPCAP
    10, // NET_BIND_SERVICE
    13, // NET_RAW
    18, // SYS_CHROOT
    29, // AUDIT_WRITE
    31, // SETFCAP
];

pub struct Container {
    pub pid: Pid,
    pub input: Option<File>,
    pub streams: [Option<File>; 2],
    pub terminal: bool,
}

/// Why the command never ran, with the exit code a shell would report.
#[derive(Debug)]
pub struct Failure {
    pub code: i32,
    pub message: String,
}

/// What the child attaches as its standard streams.
enum Side {
    Pipes([OwnedFd; 3]),
    Terminal(i32),
}

struct Stdio {
    child: Side,
    input: File,
    streams: [Option<File>; 2],
}

fn stdio(window: Option<Window>) -> Result<Stdio> {
    let Some(w) = window else {
        let (r0, w0) = pipe2(OFlag::O_CLOEXEC)?;
        let (r1, w1) = pipe2(OFlag::O_CLOEXEC)?;
        let (r2, w2) = pipe2(OFlag::O_CLOEXEC)?;
        return Ok(Stdio {
            child: Side::Pipes([r0, w1, w2]),
            input: w0.into(),
            streams: [Some(r1.into()), Some(r2.into())],
        });
    };
    let master = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/pts/ptmx")
        .context("open terminal")?;
    let (mut number, unlock) = (0i32, 0i32);
    // SAFETY: both requests use a live descriptor and an i32.
    let ok = unsafe {
        libc::ioctl(master.as_raw_fd(), libc::TIOCSPTLCK as _, &unlock) == 0
            && libc::ioctl(master.as_raw_fd(), libc::TIOCGPTN as _, &mut number) == 0
    };
    ensure!(ok, "allocate terminal");
    resize(&master, w)?;
    Ok(Stdio {
        child: Side::Terminal(number),
        input: master.try_clone()?,
        streams: [Some(master), None],
    })
}

pub fn resize(master: &File, w: Window) -> Result<()> {
    let size = libc::winsize {
        ws_row: w.rows,
        ws_col: w.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: a live terminal descriptor and a correctly typed structure.
    ensure!(
        unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ as _, &size) } == 0,
        "resize failed"
    );
    Ok(())
}

pub fn spawn(start: &Start) -> Result<Result<Container, Failure>> {
    let io = stdio(start.process.terminal)?;
    let (report, mut sender) = pipe2(OFlag::O_CLOEXEC).map(|(r, w)| (r, File::from(w)))?;
    // Children enter a new PID namespace. Its first process is the container,
    // and the kernel kills everything left in it when that process exits.
    unshare(CloneFlags::CLONE_NEWPID)?;
    // SAFETY: PID 1 is single threaded, so the child may allocate.
    match unsafe { fork() }? {
        ForkResult::Child => {
            let failure = match run(start, &io) {
                Ok(f) => f,
                Err(e) => Failure {
                    code: 125,
                    message: format!("{e:#}"),
                },
            };
            let _ = write!(sender, "{} {}", failure.code, failure.message);
            // SAFETY: leave without running PID 1's destructors.
            unsafe { libc::_exit(failure.code) }
        }
        ForkResult::Parent { child } => {
            drop(sender);
            // End of file means exec succeeded and closed the other end.
            let mut text = String::new();
            File::from(report).read_to_string(&mut text)?;
            if !text.is_empty() {
                let (code, message) = text.split_once(' ').context("bad child report")?;
                return Ok(Err(Failure {
                    code: code.parse()?,
                    message: message.to_owned(),
                }));
            }
            fcntl(&io.input, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
            Ok(Ok(Container {
                pid: child,
                input: Some(io.input),
                streams: io.streams,
                terminal: start.process.terminal.is_some(),
            }))
        }
    }
}

/// Bind one generated file over the image's copy, leaving the image unchanged.
fn overlay(name: &str, text: &str) -> Result<()> {
    let source = format!("/etc-{name}");
    let target = format!("{ROOT}/etc/{name}");
    fs::write(&source, text)?;
    if !Path::new(&target).exists() {
        // A read-only root without the file simply goes without it.
        let _ = fs::create_dir(format!("{ROOT}/etc"));
        if File::create(&target).is_err() {
            return Ok(());
        }
    }
    mount(
        Some(&*source),
        &*target,
        None::<&str>,
        M::MS_BIND,
        None::<&str>,
    )
    .with_context(|| format!("provide /etc/{name}"))
}

fn devices() -> Result<()> {
    let dev = format!("{ROOT}/dev");
    let _ = fs::create_dir(&dev);
    attach(
        "tmpfs",
        &dev,
        "tmpfs",
        M::MS_NOSUID | M::MS_STRICTATIME,
        "mode=755,size=64k",
    )?;
    umask(Mode::empty());
    for (name, major, minor) in [
        ("null", 1, 3),
        ("zero", 1, 5),
        ("full", 1, 7),
        ("random", 1, 8),
        ("urandom", 1, 9),
        ("tty", 5, 0),
    ] {
        mknod(
            &*format!("{dev}/{name}"),
            SFlag::S_IFCHR,
            Mode::from_bits_truncate(0o666),
            makedev(major, minor),
        )?;
    }
    umask(Mode::from_bits_truncate(0o022));
    for (name, target) in [
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
        ("ptmx", "pts/ptmx"),
    ] {
        symlink(target, format!("{dev}/{name}"))?;
    }
    fs::create_dir(format!("{dev}/pts"))?;
    mount(
        Some("/pts"),
        &*format!("{dev}/pts"),
        None::<&str>,
        M::MS_BIND,
        None::<&str>,
    )?;
    fs::create_dir(format!("{dev}/shm"))?;
    let data = M::MS_NOSUID | M::MS_NODEV | M::MS_NOEXEC;
    attach(
        "shm",
        &format!("{dev}/shm"),
        "tmpfs",
        data,
        "mode=1777,size=64m",
    )?;
    fs::create_dir(format!("{dev}/mqueue"))?;
    attach("mqueue", &format!("{dev}/mqueue"), "mqueue", data, "")
}

fn hide() -> Result<()> {
    for path in [
        "/proc/bus",
        "/proc/fs",
        "/proc/irq",
        "/proc/sys",
        "/proc/sysrq-trigger",
    ] {
        if !Path::new(path).exists() {
            continue;
        }
        mount(
            Some(path),
            path,
            None::<&str>,
            M::MS_BIND | M::MS_REC,
            None::<&str>,
        )?;
        let flags =
            M::MS_BIND | M::MS_REMOUNT | M::MS_RDONLY | M::MS_NOSUID | M::MS_NODEV | M::MS_NOEXEC;
        mount(None::<&str>, path, None::<&str>, flags, None::<&str>)?;
    }
    for path in [
        "/proc/interrupts",
        "/proc/kcore",
        "/proc/keys",
        "/proc/timer_list",
    ] {
        if Path::new(path).exists() {
            mount(
                Some("/dev/null"),
                path,
                None::<&str>,
                M::MS_BIND,
                None::<&str>,
            )?;
        }
    }
    for path in ["/proc/acpi", "/proc/scsi", "/sys/firmware"] {
        if Path::new(path).is_dir() {
            attach("tmpfs", path, "tmpfs", M::MS_RDONLY, "size=0")?;
        }
    }
    Ok(())
}

fn credentials(who: &Identity) -> Result<()> {
    // SAFETY: plain system calls on this single-threaded process.
    unsafe {
        for cap in 0..64 {
            if !CAPABILITIES.contains(&cap)
                && libc::prctl(libc::PR_CAPBSET_DROP, cap as libc::c_ulong, 0, 0, 0) != 0
            {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(libc::EINVAL) {
                    break; // Past the last capability of this kernel.
                }
                return Err(e).context("drop capability");
            }
        }
        let files = libc::rlimit {
            rlim_cur: 1024,
            rlim_max: 1 << 20,
        };
        ensure!(
            libc::setrlimit(libc::RLIMIT_NOFILE, &files) == 0
                && libc::setgroups(who.groups.len(), who.groups.as_ptr()) == 0
                && libc::setresgid(who.gid, who.gid, who.gid) == 0
                && libc::setresuid(who.uid, who.uid, who.uid) == 0,
            "switch user: {}",
            io::Error::last_os_error()
        );
    }
    Ok(())
}

fn exec(process: &Process, env: &[String]) -> Result<Failure> {
    let list = |items: &[String]| -> Result<Vec<CString>> {
        items
            .iter()
            .map(|s| Ok(CString::new(s.as_str())?))
            .collect()
    };
    let (argv, envp) = (list(&process.argv)?, list(env)?);
    let pointers = |v: &[CString]| -> Vec<*const libc::c_char> {
        v.iter()
            .map(|s| s.as_ptr())
            .chain([std::ptr::null()])
            .collect()
    };
    let (argp, envp_raw) = (pointers(&argv), pointers(&envp));
    let mut denied = None;
    for path in candidates(&process.argv[0], env) {
        let path = CString::new(path)?;
        // SAFETY: null-terminated arrays of strings that outlive the call.
        unsafe { libc::execve(path.as_ptr(), argp.as_ptr(), envp_raw.as_ptr()) };
        let e = io::Error::last_os_error();
        if !matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) {
            denied.get_or_insert(e);
        }
    }
    Ok(match denied {
        Some(e) => Failure {
            code: 126,
            message: format!("{}: {e}", process.argv[0]),
        },
        None => Failure {
            code: 127,
            message: format!("{}: command not found", process.argv[0]),
        },
    })
}

/// Runs in the child. Returns only when the command could not be started.
fn run(start: &Start, io: &Stdio) -> Result<Failure> {
    let process = &start.process;
    unshare(CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_NEWUTS | CloneFlags::CLONE_NEWIPC)?;
    mount(
        None::<&str>,
        "/",
        None::<&str>,
        M::MS_REC | M::MS_PRIVATE,
        None::<&str>,
    )?;
    sethostname(&start.hostname)?;
    let name = &start.hostname;
    let own = start
        .network
        .map(|n| format!("{}\t{name}\n", n.address))
        .unwrap_or_default();
    overlay(
        "hosts",
        &format!("127.0.0.1\tlocalhost\n::1\tlocalhost\n{own}"),
    )?;
    overlay("hostname", &format!("{name}\n"))?;
    overlay(
        "resolv.conf",
        &start
            .network
            .map(|n| format!("nameserver {}\n", n.dns))
            .unwrap_or_default(),
    )?;
    devices()?;
    let locked = M::MS_NOSUID | M::MS_NOEXEC | M::MS_NODEV;
    for dir in ["proc", "sys"] {
        let _ = fs::create_dir(format!("{ROOT}/{dir}"));
    }
    attach("proc", &format!("{ROOT}/proc"), "proc", locked, "")?;
    attach(
        "sysfs",
        &format!("{ROOT}/sys"),
        "sysfs",
        locked | M::MS_RDONLY,
        "",
    )?;
    // The boot root cannot be pivoted away from. Detach everything it holds
    // except ghvf-init itself, then move the container root on top of it.
    for path in ["/pts", "/dev", "/proc", "/sys"] {
        umount2(path, MntFlags::MNT_DETACH)?;
    }
    std::env::set_current_dir(ROOT)?;
    mount(Some("."), "/", None::<&str>, M::MS_MOVE, None::<&str>).context("enter root")?;
    chroot(".")?;
    std::env::set_current_dir("/")?;
    hide()?;

    let read = |p: &str| fs::read_to_string(p).unwrap_or_default();
    let who = identity(&process.user, &read("/etc/passwd"), &read("/etc/group"))?;
    let env = environment(
        &process.env,
        &who.home,
        &start.hostname,
        process.terminal.is_some(),
    );
    let cwd = if process.cwd.is_empty() {
        "/"
    } else {
        &process.cwd
    };
    if !Path::new(cwd).exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(cwd)
            .and_then(|()| chown(cwd, Some(who.uid), Some(who.gid)))
            .with_context(|| format!("create working directory {cwd}"))?;
    }
    setsid()?;
    // Open the terminal by its name in the container, so ttyname can find it.
    // The new session has no terminal yet and adopts this one.
    let terminal: OwnedFd;
    let fds = match &io.child {
        Side::Pipes(fds) => fds.each_ref().map(AsRawFd::as_raw_fd),
        Side::Terminal(number) => {
            terminal = OpenOptions::new()
                .read(true)
                .write(true)
                .open(format!("/dev/pts/{number}"))
                .context("open terminal")?
                .into();
            [terminal.as_raw_fd(); 3]
        }
    };
    for (target, fd) in fds.into_iter().enumerate() {
        // SAFETY: both descriptors are open. dup2 clears close-on-exec, and
        // the owner lets a non-root user reopen /dev/stdout.
        unsafe {
            libc::fchown(fd, who.uid, u32::MAX);
            if libc::dup2(fd, target as i32) < 0 {
                bail!("attach standard streams");
            }
        }
    }
    // SAFETY: standard signal and terminal setup in a single-threaded child.
    unsafe {
        if process.terminal.is_some() && libc::ioctl(0, libc::TIOCSCTTY as _, 0) != 0 {
            bail!("set controlling terminal");
        }
        // Rust ignores SIGPIPE and PID 1 blocks SIGCHLD. Undo both.
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        let mut none = std::mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&mut none);
        libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
    }
    credentials(&who)?;
    if std::env::set_current_dir(cwd).is_err() {
        bail!("cannot enter working directory {cwd}");
    }
    exec(process, &env)
}

impl Container {
    pub fn drain(&mut self, index: usize) -> Result<Option<Vec<u8>>> {
        let Some(stream) = &mut self.streams[index] else {
            return Ok(None);
        };
        let mut bytes = vec![0; CHUNK];
        let n = match stream.read(&mut bytes) {
            Ok(n) => n,
            // A terminal reports EIO once the last process has closed it.
            Err(e) if self.terminal && e.raw_os_error() == Some(libc::EIO) => 0,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if n == 0 {
            self.streams[index] = None;
            return Ok(None);
        }
        bytes.truncate(n);
        Ok(Some(bytes))
    }
}
