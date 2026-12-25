//! Wire format and pure decisions, shared by the guest binary and host tests.
//!
//! Framing is adapted from AgentBox (MIT, Copyright (c) 2026 aeilot and
//! AgentBox contributors).
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::net::Ipv4Addr;

pub const PROTOCOL: u32 = 1;
pub const PORT: &str = "ghvf";
pub const MAX_FRAME: usize = 256 * 1024;
/// Stdin the host may send ahead of `consumed` credits.
pub const MAX_PENDING: usize = 512 * 1024;
pub const CHUNK: usize = 32 * 1024;
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub rows: u16,
    pub cols: u16,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Process {
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub cwd: String,
    /// `name|uid[:group|gid]`, empty for root.
    #[serde(default)]
    pub user: String,
    pub terminal: Option<Window>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Start {
    pub nonce: String,
    /// 64 fresh bytes from the host, base64.
    pub seed: String,
    pub hostname: String,
    pub network: Option<Network>,
    pub process: Process,
}

/// A fixed address. There is no DHCP exchange to wait for.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Network {
    pub address: Ipv4Addr,
    pub prefix: u8,
    pub gateway: Ipv4Addr,
    pub dns: Ipv4Addr,
}

impl Network {
    pub fn mask(&self) -> Ipv4Addr {
        Ipv4Addr::from(u32::MAX << (32 - u32::from(self.prefix)))
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Input {
    Start(Start),
    Stdin { data: String },
    Eof,
    Signal { number: i32 },
    Resize(Window),
}

impl Start {
    pub fn validate(&self) -> Result<()> {
        let clean = |s: &str| !s.contains('\0');
        ensure!(
            self.nonce.len() == 32 && self.nonce.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid nonce"
        );
        ensure!(
            (1..=63).contains(&self.hostname.len())
                && self
                    .hostname
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-.".contains(&b)),
            "invalid hostname"
        );
        if let Some(n) = self.network {
            ensure!((1..=30).contains(&n.prefix), "invalid network prefix");
            let mask = u32::from(n.mask());
            ensure!(
                u32::from(n.address) & mask == u32::from(n.gateway) & mask,
                "the gateway is outside the network"
            );
        }
        let p = &self.process;
        ensure!(
            p.argv.first().is_some_and(|a| !a.is_empty()) && p.argv.iter().all(|a| clean(a)),
            "invalid command"
        );
        ensure!(
            p.env
                .iter()
                .all(|e| clean(e) && e.find('=').is_some_and(|i| i > 0)),
            "invalid environment"
        );
        ensure!(
            (p.cwd.is_empty() || p.cwd.starts_with('/')) && clean(&p.cwd),
            "the working directory must be absolute"
        );
        if let Some(w) = p.terminal {
            ensure!(w.rows > 0 && w.cols > 0, "invalid terminal size");
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct Frames {
    pending: Vec<u8>,
}

impl Frames {
    pub fn push(&mut self, bytes: &[u8]) -> Result<()> {
        self.pending.extend_from_slice(bytes);
        let open = self.pending.iter().rev().position(|b| *b == b'\n');
        ensure!(
            open.unwrap_or(self.pending.len()) <= MAX_FRAME,
            "oversized frame"
        );
        Ok(())
    }
    pub fn take(&mut self) -> Option<Vec<u8>> {
        let end = self.pending.iter().position(|b| *b == b'\n')?;
        Some(self.pending.drain(..=end).collect())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Identity {
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
    pub home: String,
}

fn rows(table: &str) -> impl Iterator<Item = Vec<&str>> {
    table
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| l.split(':').collect())
}

/// Resolve an OCI user against the container's own account files.
pub fn identity(spec: &str, passwd: &str, group: &str) -> Result<Identity> {
    let (user, wanted) = match spec.split_once(':') {
        Some((u, g)) => (u, Some(g).filter(|g| !g.is_empty())),
        None => (spec, None),
    };
    let user = if user.is_empty() { "0" } else { user };
    // Names win over numbers, as in Docker: an account may be called "1000".
    let field = |r: &[&str], i: usize| r.get(i).and_then(|v| v.parse::<u32>().ok());
    let entry = rows(passwd)
        .find(|r| r.len() >= 7 && r[0] == user)
        .or_else(|| {
            let uid = user.parse::<u32>().ok()?;
            rows(passwd).find(|r| r.len() >= 7 && field(r, 2) == Some(uid))
        });
    let (uid, primary, name, home) = match &entry {
        Some(r) => (
            field(r, 2).context("invalid uid in /etc/passwd")?,
            field(r, 3).context("invalid gid in /etc/passwd")?,
            Some(r[0]),
            Some(r[5]).filter(|h| h.starts_with('/')),
        ),
        None => match user.parse() {
            Ok(uid) => (uid, 0, None, None),
            Err(_) => bail!("no user {user} in /etc/passwd"),
        },
    };
    let (gid, groups) = match wanted {
        Some(g) => {
            let gid = rows(group)
                .find(|r| r.len() >= 3 && r[0] == g)
                .and_then(|r| field(&r, 2))
                .or_else(|| g.parse().ok())
                .with_context(|| format!("no group {g} in /etc/group"))?;
            (gid, vec![])
        }
        None => {
            let extra = rows(group)
                .filter(|r| {
                    r.len() >= 4 && name.is_some_and(|n| r[3].split(',').any(|m| m.trim() == n))
                })
                .filter_map(|r| field(&r, 2))
                .collect();
            (primary, extra)
        }
    };
    Ok(Identity {
        uid,
        gid,
        groups,
        home: home.unwrap_or("/").to_owned(),
    })
}

/// Fill in only what the image and the user left unset. Later duplicates win.
pub fn environment(env: &[String], home: &str, hostname: &str, terminal: bool) -> Vec<String> {
    let mut result: Vec<String> = Vec::with_capacity(env.len() + 4);
    let key = |s: &str| s.split('=').next().unwrap_or_default().to_owned();
    for item in env {
        let name = key(item);
        match result.iter_mut().find(|e| key(e) == name) {
            Some(old) => *old = item.clone(),
            None => result.push(item.clone()),
        }
    }
    let mut default = |name: &str, value: &str| {
        if !result.iter().any(|e| key(e) == name) {
            result.push(format!("{name}={value}"));
        }
    };
    default("PATH", DEFAULT_PATH);
    default("HOME", home);
    default("HOSTNAME", hostname);
    if terminal {
        default("TERM", "xterm");
    }
    result
}

/// Paths to try for a command, in order.
pub fn candidates(command: &str, env: &[String]) -> Vec<String> {
    if command.contains('/') {
        return vec![command.to_owned()];
    }
    env.iter()
        .find_map(|e| e.strip_prefix("PATH="))
        .unwrap_or(DEFAULT_PATH)
        .split(':')
        .map(|d| format!("{}/{command}", if d.is_empty() { "." } else { d }))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/sh\n# comment\napp:x:1000:1001:App:/home/app:/bin/sh\n42:x:7:8::/seven:/bin/sh\n";
    const GROUP: &str = "root:x:0:\nwheel:x:10:root,app\napp:x:1001:\ndata:x:50:app\n";

    fn who(spec: &str) -> Result<(u32, u32, Vec<u32>, String)> {
        identity(spec, PASSWD, GROUP).map(|i| (i.uid, i.gid, i.groups, i.home))
    }

    #[test]
    fn users_resolve_like_docker() -> Result<()> {
        assert_eq!(who("")?, (0, 0, vec![10], "/root".into()));
        assert_eq!(who("app")?, (1000, 1001, vec![10, 50], "/home/app".into()));
        assert_eq!(who("1000")?, (1000, 1001, vec![10, 50], "/home/app".into()));
        assert_eq!(who("app:data")?, (1000, 50, vec![], "/home/app".into()));
        assert_eq!(who("1000:77")?, (1000, 77, vec![], "/home/app".into()));
        assert_eq!(who("65534")?, (65534, 0, vec![], "/".into()));
        // A name that looks like a number still wins.
        assert_eq!(who("42")?, (7, 8, vec![], "/seven".into()));
        assert!(who("nobody").is_err() && who("app:nogroup").is_err() && who("-1").is_err());
        Ok(())
    }

    #[test]
    fn environment_only_fills_gaps() {
        let env = ["A=1", "PATH=/x", "A=2=3"].map(String::from);
        assert_eq!(
            environment(&env, "/root", "h", true),
            ["A=2=3", "PATH=/x", "HOME=/root", "HOSTNAME=h", "TERM=xterm"]
        );
        assert!(
            !environment(&[], "/", "h", false)
                .iter()
                .any(|e| e.starts_with("TERM="))
        );
    }

    #[test]
    fn command_lookup_uses_the_container_path() {
        let env = ["PATH=/a::/b".to_owned()];
        assert_eq!(candidates("sh", &env), ["/a/sh", "./sh", "/b/sh"]);
        assert_eq!(candidates("./x", &env), ["./x"]);
    }

    #[test]
    fn frames_split_and_stay_bounded() -> Result<()> {
        let mut f = Frames::default();
        f.push(b"a")?;
        assert!(f.take().is_none());
        f.push(b"b\nc\npart")?;
        assert_eq!(f.take().unwrap(), b"ab\n");
        assert_eq!(f.take().unwrap(), b"c\n");
        assert!(f.take().is_none());
        assert!(f.push(&vec![b'x'; MAX_FRAME]).is_err());
        Ok(())
    }

    fn start(patch: &str) -> Result<Start> {
        let mut v: serde_json::Value = serde_json::from_str(
            r#"{"nonce":"0123456789abcdef0123456789abcdef","seed":"","hostname":"c1","process":{"argv":["true"]}}"#,
        )?;
        let p: serde_json::Value = serde_json::from_str(patch)?;
        for (k, x) in p.as_object().unwrap() {
            if k == "process" {
                for (k, x) in x.as_object().unwrap() {
                    v["process"][k] = x.clone();
                }
            } else {
                v[k] = x.clone();
            }
        }
        let s: Start = serde_json::from_value(v)?;
        s.validate()?;
        Ok(s)
    }

    #[test]
    fn start_rejects_malformed_requests() {
        assert!(start("{}").is_ok());
        for bad in [
            r#"{"nonce":"x"}"#,
            r#"{"hostname":"a b"}"#,
            r#"{"extra":1}"#,
            r#"{"network":{"address":"10.0.2.15","prefix":0,"gateway":"10.0.2.2","dns":"10.0.2.3"}}"#,
            r#"{"network":{"address":"10.0.2.15","prefix":24,"gateway":"10.0.3.2","dns":"10.0.2.3"}}"#,
            r#"{"process":{"argv":[]}}"#,
            r#"{"process":{"argv":["a\u0000"]}}"#,
            r#"{"process":{"env":["NOVALUE"]}}"#,
            r#"{"process":{"env":["=x"]}}"#,
            r#"{"process":{"cwd":"rel"}}"#,
            r#"{"process":{"mounts":[]}}"#,
            r#"{"process":{"terminal":{"rows":0,"cols":80}}}"#,
        ] {
            assert!(start(bad).is_err(), "{bad}");
        }
        assert!(serde_json::from_str::<Input>(r#"{"op":"other"}"#).is_err());
    }
}
