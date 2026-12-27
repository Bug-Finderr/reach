//! What travels between machines: one stream per request, made of small framed messages.

use std::{collections::BTreeSet, fmt, pin::Pin};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufWriter};

use crate::config::{Mode, Right};

const MAX_FRAME: usize = 32 << 20;
pub const HEAD: usize = 5;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Json,
    Data,
    /// Many smaller frames, compressed together (see `files`).
    Packed,
    Stderr,
    /// The sender has no more data. A stream that ends without it means the other side is gone.
    Eof,
    /// The current file could not be read to the end; the payload says why.
    Broken,
    /// How much has arrived so far (see `line`).
    Got,
    /// The sender has left and reads nothing more.
    Goodbye,
}

pub type Reader = Pin<Box<dyn AsyncRead + Send>>;
pub type Writer = Pin<Box<dyn AsyncWrite + Send>>;

pub struct Stream {
    pub r: Reader,
    /// Gathers small writes until it is flushed.
    pub w: Writer,
}

impl Stream {
    pub fn new(io: impl AsyncRead + AsyncWrite + Send + 'static) -> Stream {
        let (r, w) = tokio::io::split(io);
        Stream { r: Box::pin(r), w: Box::pin(BufWriter::with_capacity(64 << 10, w)) }
    }
}

pub fn head(kind: Kind, len: usize) -> [u8; HEAD] {
    let mut head = [kind as u8, 0, 0, 0, 0];
    head[1..].copy_from_slice(&(len as u32).to_le_bytes());
    head
}

pub fn read_head(head: [u8; HEAD]) -> Result<(Kind, usize)> {
    let kind = match head[0] {
        0 => Kind::Json,
        1 => Kind::Data,
        2 => Kind::Packed,
        3 => Kind::Stderr,
        4 => Kind::Eof,
        5 => Kind::Broken,
        6 => Kind::Got,
        7 => Kind::Goodbye,
        k => bail!("unknown message kind {k}"),
    };
    let len = u32::from_le_bytes(head[1..].try_into()?) as usize;
    if len > MAX_FRAME {
        bail!("message too large");
    }
    Ok((kind, len))
}

pub async fn send(w: &mut Writer, kind: Kind, data: &[u8]) -> Result<()> {
    w.write_all(&head(kind, data.len())).await.context("lost the connection")?;
    w.write_all(data).await.context("lost the connection")
}

pub async fn send_json<T: Serialize>(w: &mut Writer, value: &T) -> Result<()> {
    send(w, Kind::Json, &serde_json::to_vec(value)?).await?;
    Ok(w.flush().await?)
}

/// The next frame, or None when the other side is gone.
pub async fn recv(r: &mut Reader) -> Result<Option<(Kind, Vec<u8>)>> {
    let mut head = [0; HEAD];
    match r.read_exact(&mut head).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let (kind, len) = read_head(head)?;
    // Not all of `len` yet: anyone can claim a lot and send nothing.
    let mut data = Vec::with_capacity(len.min(256 << 10));
    let complete = r.take(len as u64).read_to_end(&mut data).await? == len;
    Ok(complete.then_some((kind, data)))
}

pub async fn recv_json<T: DeserializeOwned>(r: &mut Reader) -> Result<T> {
    match recv(r).await?.context("the connection ended")? {
        (Kind::Json, data) => Ok(serde_json::from_slice(&data)?),
        (kind, _) => bail!("unexpected {kind:?} message"),
    }
}

pub async fn reply<T: Serialize, E: fmt::Display>(w: &mut Writer, result: Result<T, E>) -> Result<()> {
    send_json(w, &result.map_err(|e| format!("{e:#}"))).await
}

pub async fn answer<T: DeserializeOwned>(r: &mut Reader) -> Result<T> {
    recv_json::<Result<T, String>>(r).await?.map_err(|e| anyhow!(e))
}

/// Starts every connection.
#[derive(Debug, Serialize, Deserialize)]
pub struct Hello {
    /// The upper half stands for this start of the caller.
    pub stream: u64,
    /// How much of the stream has arrived, or None for a new one.
    pub got: Option<u64>,
    pub hosts: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Welcome {
    pub got: u64,
    pub hosts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Command {
    /// A line for the machine's own shell, or for the named one.
    Shell {
        line: String,
        shell: Option<String>,
    },
    Exec {
        args: Vec<String>,
    },
}

impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Command::Shell { line, .. } => f.write_str(line),
            Command::Exec { args } => f.write_str(&args.join(" ")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub command: Command,
    pub cwd: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Request {
    Info,
    /// Runs until it ends or the caller goes away.
    Run(Run),
    Terminal {
        cols: u16,
        rows: u16,
    },
    /// Runs as a job, which outlives the connection.
    Start(Run),
    Jobs,
    /// Asks for output from byte `from` on, and waits up to `wait_ms` for the job to end.
    Output {
        job: u64,
        from: u64,
        wait_ms: u64,
    },
    Kill {
        job: u64,
    },
    List {
        path: String,
    },
    /// The answer is the size of the whole file, and then the part asked for.
    Read {
        path: String,
        from: u64,
        max: u64,
    },
    Write {
        path: String,
        append: bool,
    },
    Edit {
        path: String,
        old: String,
        new: String,
        all: bool,
    },
    Put {
        path: String,
        name: String,
    },
    Get {
        path: String,
    },
    /// Takes one `send_tree` after the other, for a folder that is kept like the caller's folder `from`.
    Sync {
        path: String,
        from: String,
    },
    /// Answers with what it found, as text.
    Search {
        path: String,
        text: Option<String>,
        name: Option<String>,
    },
    Connect {
        host: String,
        port: u16,
    },
    /// Answers with a port on this machine, and again once something connected to it. After that it is like `Connect`.
    /// The next one with the same `group` waits at the same port.
    Listen {
        port: u16,
        /// Whether another port will not do.
        exact: bool,
        group: u64,
    },
    /// Something that was copied on the caller's machine (see `clipboard`). It is sent once this is allowed.
    Clipboard {
        size: Option<(u32, u32)>,
    },
    /// The files here as a network drive with this name. After the answer it is like `Connect`, for SMB.
    Drive {
        name: String,
        password: String,
    },
    /// Lines of MCP to and from Cua Driver.
    Screen,
}

/// Sent as JSON among a terminal's input.
#[derive(Debug, Serialize, Deserialize)]
pub struct Resize {
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Info {
    pub os: String,
    pub user: String,
    pub can: BTreeSet<Right>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Exit {
    pub code: i32,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Output {
    pub text: String,
    pub next: u64,
    /// Bytes missing before `text`, dropped because the job printed too much.
    pub lost: u64,
    pub exit: Option<i32>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct JobInfo {
    pub job: u64,
    pub command: String,
    pub seconds: u64,
    pub exit: Option<i32>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Item {
    pub name: String,
    pub folder: bool,
    pub size: u64,
    pub modified: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Copied {
    pub files: u64,
    pub bytes: u64,
    pub unchanged: u64,
    #[serde(default)]
    pub removed: u64,
    pub problems: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Pair {
    pub secret: String,
    pub name: String,
    pub port: u16,
    pub hosts: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Paired {
    pub name: String,
    pub hosts: Vec<String>,
    pub groups: Vec<String>,
}

/// What a command on this machine asks of the instance that runs in the background here.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Local {
    /// Everything after this goes to a new stream on that machine.
    Open {
        machine: String,
        /// What this copies, if it is a copy: the person may not want it on a slower network.
        copy: Option<String>,
    },
    Status,
    /// Changes it, if one is given.
    Mode {
        mode: Option<Mode>,
    },
    /// Changes it, if one is given.
    Clipboard {
        on: Option<bool>,
    },
    /// Changes it, if one is given.
    Files {
        on: Option<bool>,
    },
    Invite {
        groups: Vec<String>,
    },
    Join {
        code: String,
        groups: Vec<String>,
    },
    Allow {
        machine: String,
        groups: Vec<String>,
    },
    Remove {
        machine: String,
    },
    Rename {
        machine: String,
        to: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Status {
    pub name: String,
    pub mode: Mode,
    pub clipboard: bool,
    pub machines: Vec<Machine>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Machine {
    pub name: String,
    pub allowed_here: Vec<String>,
    pub found: Result<Found, String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Found {
    pub info: Info,
    pub address: String,
    pub rtt_ms: f64,
}
