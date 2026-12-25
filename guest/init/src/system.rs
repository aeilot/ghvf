//! Fixed VM setup, done once before the host sends any container input.
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ghvf_init::{Network, PORT};
use nix::mount::{MsFlags as M, mount};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    mem,
    net::Ipv4Addr,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    thread,
    time::{Duration, Instant},
};

pub const ROOT: &str = "/newroot";

pub fn attach(source: &str, target: &str, kind: &str, flags: M, options: &str) -> Result<()> {
    mount(
        Some(source),
        target,
        Some(kind),
        flags,
        Some(options).filter(|o| !o.is_empty()),
    )
    .with_context(|| format!("mount {target}"))
}

pub fn boot() -> Result<()> {
    ensure!(std::process::id() == 1, "ghvf-init must be PID 1");
    let locked = M::MS_NOSUID | M::MS_NOEXEC | M::MS_NODEV;
    attach("devtmpfs", "/dev", "devtmpfs", M::MS_NOSUID, "")?;
    attach("proc", "/proc", "proc", locked, "")?;
    attach("sysfs", "/sys", "sysfs", locked, "")?;
    // A separate instance, so the container sees its own terminal as pts/0.
    fs::create_dir_all("/pts")?;
    attach(
        "devpts",
        "/pts",
        "devpts",
        M::MS_NOSUID | M::MS_NOEXEC,
        "newinstance,ptmxmode=0666,mode=0620,gid=5",
    )?;
    let read_only = fs::read("/sys/block/vda/ro").context("no root disk")? == b"1\n";
    let mut flags = M::MS_NODEV | M::MS_NOATIME;
    if read_only {
        flags |= M::MS_RDONLY;
    }
    attach("/dev/vda", ROOT, "ext4", flags, "")
}

/// Ports are announced on a kernel workqueue, so the name can lag behind PID 1.
pub fn port() -> Result<File> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        for item in fs::read_dir("/sys/class/virtio-ports")
            .into_iter()
            .flatten()
        {
            let item = item?;
            let name = fs::read_to_string(item.path().join("name")).unwrap_or_default();
            if name.trim_end() == PORT {
                let path = format!("/dev/{}", item.file_name().to_string_lossy());
                if let Ok(file) = OpenOptions::new().read(true).write(true).open(path) {
                    return Ok(file);
                }
            }
        }
        ensure!(Instant::now() < deadline, "control port not found");
        thread::sleep(Duration::from_micros(200));
    }
}

/// Mix host bytes and the hardware device into the pool, then force a reseed.
pub fn entropy(seed: &str) -> Result<()> {
    let seed = STANDARD.decode(seed)?;
    ensure!(seed.len() == 64, "wrong seed length");
    let mut hardware = [0; 64];
    File::open("/dev/hwrng")
        .context("no hardware entropy device")?
        .read_exact(&mut hardware)?;
    ensure!(
        hardware.iter().any(|b| *b != hardware[0]),
        "constant hardware entropy"
    );
    let mut pool = OpenOptions::new().write(true).open("/dev/urandom")?;
    pool.write_all(&hardware)?;
    pool.write_all(&seed)?;
    // SAFETY: RNDRESEEDCRNG is Linux _IO('R', 7) and takes no argument.
    ensure!(
        unsafe { libc::ioctl(pool.as_raw_fd(), 0x5207) } == 0,
        "reseed failed"
    );
    Ok(())
}

fn address(ip: Ipv4Addr) -> libc::sockaddr {
    // SAFETY: sockaddr_in and sockaddr have the same size and any bytes are valid.
    unsafe {
        let mut a: libc::sockaddr_in = mem::zeroed();
        a.sin_family = libc::AF_INET as u16;
        a.sin_addr.s_addr = u32::from(ip).to_be();
        mem::transmute(a)
    }
}

pub fn network(config: Option<Network>) -> Result<()> {
    // SAFETY: a plain datagram socket, owned below.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error()).context("network socket");
    }
    // SAFETY: fd was just created and has no other owner.
    let sock = unsafe { OwnedFd::from_raw_fd(fd) };
    let request = |interface: &str| {
        // SAFETY: ifreq is plain data.
        let mut r: libc::ifreq = unsafe { mem::zeroed() };
        for (to, from) in r.ifr_name.iter_mut().zip(interface.bytes()) {
            *to = from as libc::c_char;
        }
        r
    };
    let call = |op: libc::c_ulong, r: *const libc::c_void, what: &str| -> Result<()> {
        // SAFETY: each caller passes a live structure of the type op expects.
        if unsafe { libc::ioctl(sock.as_raw_fd(), op as _, r) } < 0 {
            return Err(io::Error::last_os_error()).with_context(|| what.to_owned());
        }
        Ok(())
    };
    let up = |interface: &str| {
        let mut r = request(interface);
        r.ifr_ifru.ifru_flags = (libc::IFF_UP | libc::IFF_RUNNING) as i16;
        call(
            libc::SIOCSIFFLAGS as _,
            (&raw const r).cast(),
            &format!("bring up {interface}"),
        )
    };
    up("lo")?;
    let Some(n) = config else { return Ok(()) };
    let mut r = request("eth0");
    r.ifr_ifru.ifru_addr = address(n.address);
    call(libc::SIOCSIFADDR as _, (&raw const r).cast(), "set address")?;
    r.ifr_ifru.ifru_netmask = address(n.mask());
    call(
        libc::SIOCSIFNETMASK as _,
        (&raw const r).cast(),
        "set netmask",
    )?;
    up("eth0")?;
    // SAFETY: rtentry is plain data.
    let mut route: libc::rtentry = unsafe { mem::zeroed() };
    route.rt_dst = address(Ipv4Addr::UNSPECIFIED);
    route.rt_genmask = address(Ipv4Addr::UNSPECIFIED);
    route.rt_gateway = address(n.gateway);
    route.rt_flags = libc::RTF_UP | libc::RTF_GATEWAY;
    call(
        libc::SIOCADDRT as _,
        (&raw const route).cast(),
        "add default route",
    )
}
