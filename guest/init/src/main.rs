//! Built for the arm64 Linux guest. Host builds only exercise the library.
#[cfg(target_os = "linux")]
mod container;
#[cfg(target_os = "linux")]
mod supervise;
#[cfg(target_os = "linux")]
mod system;

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    // PID 1 never returns. An error exit panics the kernel, and QEMU's
    // -no-reboot turns that into a closed VM.
    system::boot()?;
    supervise::run()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("ghvf-init runs only as PID 1 of a Linux guest");
}
