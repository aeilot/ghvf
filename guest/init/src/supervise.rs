//! One loop in PID 1 carries the container's streams, signals and exit.
use crate::{
    container::{self, Container},
    system,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ghvf_init::{CHUNK, Frames, Input, MAX_PENDING, PROTOCOL};
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags as P, PollTimeout, poll},
    sys::{
        signal::{SigSet, Signal, kill},
        signalfd::{SfdFlags, SignalFd},
        wait::{WaitPidFlag, WaitStatus, waitpid},
    },
    unistd::Pid,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs::File,
    io::{ErrorKind, Read, Write},
    os::fd::AsFd,
};

struct Channel {
    port: File,
    frames: Frames,
}

impl Channel {
    fn send(&mut self, value: Value) -> Result<()> {
        let mut line = serde_json::to_vec(&value)?;
        line.push(b'\n');
        Ok(self.port.write_all(&line)?)
    }
    fn fill(&mut self) -> Result<()> {
        let mut bytes = vec![0; CHUNK];
        let n = self.port.read(&mut bytes)?;
        ensure!(n > 0, "the host closed the control port");
        self.frames.push(&bytes[..n])
    }
    fn next(&mut self) -> Result<Option<Input>> {
        self.frames
            .take()
            .map(|f| serde_json::from_slice(&f).context("invalid host message"))
            .transpose()
    }
}

#[derive(Default)]
struct Stdin {
    pending: VecDeque<u8>,
    eof: bool,
}

pub fn run() -> Result<()> {
    let mut channel = Channel {
        port: system::port()?,
        frames: Frames::default(),
    };
    channel.send(json!({"event":"ready","protocol":PROTOCOL}))?;
    let start = loop {
        if let Some(message) = channel.next()? {
            let Input::Start(start) = message else {
                bail!("expected start");
            };
            break start;
        }
        channel.fill()?;
    };
    start.validate()?;
    system::entropy(&start.seed)?;
    system::network(start.network)?;
    let mask = SigSet::from(Signal::SIGCHLD);
    mask.thread_block()?;
    let signals = SignalFd::with_flags(&mask, SfdFlags::SFD_CLOEXEC | SfdFlags::SFD_NONBLOCK)?;
    match container::spawn(&start)? {
        Ok(container) => {
            channel.send(json!({"event":"started","nonce":start.nonce}))?;
            let status = serve(&mut channel, &signals, container)?;
            channel.send(status)?;
        }
        Err(f) => {
            channel.send(json!({"event":"failed","code":f.code,"message":f.message}))?;
        }
    }
    // The host now powers the VM off. Ignore input already on its way.
    loop {
        channel.fill()?;
        while channel.frames.take().is_some() {}
    }
}

fn serve(channel: &mut Channel, signals: &SignalFd, mut job: Container) -> Result<Value> {
    #[derive(Clone, Copy)]
    enum Source {
        Port,
        Signal,
        Input,
        Output(usize),
    }
    let mut stdin = Stdin::default();
    let mut status = None;
    loop {
        if job.streams.iter().all(Option::is_none)
            && let Some(status) = status
        {
            return Ok(status);
        }
        let mut sources = vec![Source::Port, Source::Signal];
        let mut fds = vec![
            PollFd::new(channel.port.as_fd(), P::POLLIN),
            PollFd::new(signals.as_fd(), P::POLLIN),
        ];
        if let Some(input) = &job.input
            && (stdin.eof || !stdin.pending.is_empty())
        {
            fds.push(PollFd::new(input.as_fd(), P::POLLOUT));
            sources.push(Source::Input);
        }
        for (i, stream) in job.streams.iter().enumerate() {
            if let Some(stream) = stream {
                fds.push(PollFd::new(stream.as_fd(), P::POLLIN));
                sources.push(Source::Output(i));
            }
        }
        match poll(&mut fds, PollTimeout::NONE) {
            Err(Errno::EINTR) => continue,
            r => r?,
        };
        let ready: Vec<_> = fds
            .iter()
            .zip(&sources)
            .filter(|(fd, _)| fd.revents().is_some_and(|f| !f.is_empty()))
            .map(|(_, s)| *s)
            .collect();
        drop(fds);
        for source in ready {
            match source {
                Source::Port => {
                    channel.fill()?;
                    while let Some(message) = channel.next()? {
                        host(channel, &mut job, &mut stdin, message)?;
                    }
                }
                Source::Signal => while signals.read_signal()?.is_some() {},
                Source::Input => flush(channel, &mut job, &mut stdin)?,
                Source::Output(i) => {
                    if let Some(bytes) = job.drain(i)? {
                        let event = ["stdout", "stderr"][i];
                        channel.send(json!({"event":event,"data":STANDARD.encode(bytes)}))?;
                    }
                }
            }
        }
        loop {
            match waitpid(Pid::from_raw(-1), Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::Exited(pid, code)) if pid == job.pid => {
                    status = Some(json!({"event":"exited","code":code}));
                }
                Ok(WaitStatus::Signaled(pid, signal, _)) if pid == job.pid => {
                    status = Some(json!({"event":"exited","signal":signal as i32}));
                }
                Ok(WaitStatus::StillAlive) | Err(Errno::ECHILD) => break,
                Ok(_) | Err(Errno::EINTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
        if status.is_some() {
            job.input = None;
        }
    }
}

fn host(
    channel: &mut Channel,
    job: &mut Container,
    stdin: &mut Stdin,
    message: Input,
) -> Result<()> {
    match message {
        Input::Start(_) => bail!("a VM runs one container"),
        Input::Stdin { data } => {
            let bytes = STANDARD.decode(data)?;
            if job.input.is_none() || stdin.eof {
                return channel.send(json!({"event":"consumed","size":bytes.len()}));
            }
            ensure!(
                bytes.len() <= MAX_PENDING - stdin.pending.len(),
                "stdin sent without credit"
            );
            stdin.pending.extend(bytes);
        }
        Input::Eof => stdin.eof = true,
        Input::Signal { number } => {
            let signal = Signal::try_from(number)?;
            match kill(job.pid, signal) {
                Ok(()) | Err(Errno::ESRCH) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Input::Resize(window) => {
            ensure!(job.terminal, "not a terminal");
            if let Some(master) = &job.streams[0] {
                container::resize(master, window)?;
            }
        }
    }
    Ok(())
}

fn flush(channel: &mut Channel, job: &mut Container, stdin: &mut Stdin) -> Result<()> {
    let Some(input) = &mut job.input else {
        return Ok(());
    };
    if stdin.pending.is_empty() {
        // Control-D ends terminal input. A pipe ends when it closes.
        if job.terminal {
            let _ = input.write(&[4]);
        }
        job.input = None;
        return Ok(());
    }
    let size = match input.write(stdin.pending.as_slices().0) {
        Ok(n) => {
            stdin.pending.drain(..n);
            n
        }
        Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
        // The container closed its input. Return the credit and drop the rest.
        Err(e) if matches!(e.raw_os_error(), Some(libc::EPIPE | libc::EIO)) => {
            job.input = None;
            std::mem::take(&mut stdin.pending).len()
        }
        Err(e) => return Err(e.into()),
    };
    channel.send(json!({"event":"consumed","size":size}))
}
