//! The tools agents use, as an MCP server on standard input and output.

use std::{
    collections::HashMap,
    fmt::Write as _,
    io::Write as _,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::Mutex,
    task::JoinHandle,
};

use crate::{
    client::{self, Mirror, forward, offer, summary},
    config::Scope,
    files::{MAX_TEXT, whole_characters},
    local,
    screen::Cua,
    wire::{Command, Copied, Item, JobInfo, Output, Request, Run},
};

const MAX_OUTPUT: usize = 30_000;
const MAX_PICTURE: u64 = 8 << 20;

const INTRO: &str = "Work on the user's other machines. Start with `machines` to see them and what each one lets you \
do. Commands run in that machine's own shell (`run` says which). Paths may start with `~`; elsewhere a remote path is \
written `machine:path`.";

/// The port, and for one that leads here the task that can end.
type Forward = (u16, Option<JoinHandle<anyhow::Error>>);

struct Server {
    scope: Scope,
    /// One Cua process per machine, kept so that its sessions last between calls.
    screens: Mutex<HashMap<String, Arc<Mutex<Option<Cua>>>>>,
    /// Ports, by what was asked for.
    forwards: Mutex<HashMap<String, Forward>>,
    /// By both folders.
    mirrors: Mutex<HashMap<String, Arc<Mutex<Option<Mirror>>>>>,
}

pub async fn serve(scope: Scope) -> Result<()> {
    let server = Server { scope, screens: Mutex::default(), forwards: Mutex::default(), mirrors: Mutex::default() };
    let server = Arc::new(server);
    let mut running: HashMap<String, tokio::task::AbortHandle> = HashMap::new();
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
        let id = message["id"].clone();
        let params = message["params"].clone();
        match message["method"].as_str().unwrap_or_default() {
            "initialize" => say(
                &id,
                Ok(json!({
                    "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "reach", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": INTRO,
                })),
            ),
            "ping" => say(&id, Ok(json!({}))),
            "tools/list" => say(&id, Ok(json!({"tools": tools()}))),
            "tools/call" => {
                let (server, key) = (server.clone(), id.to_string());
                let task = tokio::spawn(async move {
                    let name = params["name"].as_str().unwrap_or_default();
                    let result = server.call(name, &params["arguments"]).await;
                    say(&id, Ok(result.unwrap_or_else(|e| failed(format!("{e:#}")))));
                });
                running.retain(|_, task| !task.is_finished());
                running.insert(key, task.abort_handle());
            }
            "notifications/cancelled" => {
                if let Some(task) = running.remove(&params["requestId"].to_string()) {
                    task.abort();
                }
            }
            method if !id.is_null() => say(&id, Err(anyhow!("unknown method {method}"))),
            _ => {}
        }
    }
    Ok(())
}

fn say(id: &Value, result: Result<Value>) {
    let message = match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": e.to_string()}}),
    };
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{message}").and_then(|()| out.flush());
}

fn tools() -> Value {
    let tool = |name: &str, description: &str, required: &[&str], properties: Value| {
        json!({"name": name, "description": description,
            "annotations": {"readOnlyHint": matches!(name, "machines" | "read" | "search")},
            "inputSchema": {"type": "object", "properties": properties, "required": required}})
    };
    let machine = json!({"type": "string", "description": "Name from `machines`"});
    json!([
        tool(
            "machines",
            "List the other machines: whether they answer, their system, and what you may do there.",
            &[],
            json!({})
        ),
        tool(
            "run",
            "Run a command on another machine and return its output. If it is still running after `wait` seconds you get \
             a job number, and it keeps running even if this machine disconnects.",
            &["machine", "command"],
            json!({
                "machine": machine,
                "command": {"type": "string", "description": "Runs in PowerShell on Windows, and in the person's login shell on macOS and Linux"},
                "shell": {"type": "string", "description": "Another shell: cmd, powershell, pwsh, bash, zsh, sh"},
                "folder": {"type": "string", "description": "Where to run it (default: home)"},
                "wait": {"type": "integer", "description": "Seconds to wait for it to end (default 60, 0 to return at once)"}
            })
        ),
        tool(
            "job",
            "Follow a command that `run` left running: wait for more output, stop it, or list your jobs.",
            &["machine"],
            json!({
                "machine": machine,
                "job": {"type": "integer", "description": "Leave out to list jobs"},
                "from": {"type": "integer", "description": "Continue from this byte of output"},
                "wait": {"type": "integer", "description": "Seconds to wait for it to end (default 60)"},
                "stop": {"type": "boolean"}
            })
        ),
        tool(
            "read",
            "Read a text file, look at an image, or list a folder on another machine.",
            &["machine", "path"],
            json!({
                "machine": machine,
                "path": {"type": "string"},
                "from": {"type": "integer", "description": "Start at this byte"},
                "max": {"type": "integer", "description": "Bytes to read (default 48000)"}
            })
        ),
        tool(
            "search",
            "Find files on another machine by a regular expression in them, by their name, or by both. Leaves out hidden \
             files and what git ignores.",
            &["machine", "path"],
            json!({
                "machine": machine,
                "path": {"type": "string", "description": "Folder to look in"},
                "text": {"type": "string", "description": "Regular expression to look for in files"},
                "name": {"type": "string", "description": "Only files with a name like this, such as *.rs"}
            })
        ),
        tool(
            "write",
            "Create or replace a text file on another machine, or add to its end.",
            &["machine", "path", "content"],
            json!({"machine": machine, "path": {"type": "string"}, "content": {"type": "string"}, "append": {"type": "boolean"}})
        ),
        tool(
            "edit",
            "Replace exact text in a file on another machine. `old` must appear once, unless `all` is true.",
            &["machine", "path", "old", "new"],
            json!({"machine": machine, "path": {"type": "string"}, "old": {"type": "string"}, "new": {"type": "string"}, "all": {"type": "boolean"}})
        ),
        tool(
            "copy",
            "Copy a file or folder to or from another machine, skipping files that are already there and unchanged. Write \
             the other side as `machine:path` and this one as a plain path. It goes into a folder that exists or that ends \
             with `/`, or else gets that name.",
            &["from", "to"],
            json!({"from": {"type": "string"}, "to": {"type": "string"}})
        ),
        tool(
            "sync",
            "Make a folder on another machine like one here, without what git ignores: call it after changes here and \
             before you use them there. It also removes there what it brought and is gone here.",
            &["from", "to"],
            json!({
                "from": {"type": "string", "description": "Folder on this machine"},
                "to": {"type": "string", "description": "The folder there, as `machine:path`"}
            })
        ),
        tool(
            "screen",
            "See and use another machine's screen with Cua Driver. Call it without `tool` for the list of tools, and with \
             only `tool` set to `help` and `arguments` {\"tool\": name} for one tool's arguments. Send the same `session` \
             label in `arguments` every time, and look at a window with `get_window_state` before clicking in it.",
            &["machine"],
            json!({"machine": machine, "tool": {"type": "string"}, "arguments": {"type": "object"}})
        ),
        tool(
            "forward",
            "Make a port that another machine can reach available on this one, until this session ends. With `reverse`, \
             make one from here available there.",
            &["machine", "port"],
            json!({
                "machine": machine,
                "port": {"type": "integer"},
                "reverse": {"type": "boolean"},
                "host": {"type": "string", "description": "As seen from the machine that has the port (default 127.0.0.1)"},
                "local_port": {"type": "integer", "description": "The port that opens. Default: the same number, or a free one"}
            })
        ),
    ])
}

fn text(text: impl Into<String>) -> Value {
    json!({"content": [{"type": "text", "text": text.into()}]})
}

fn failed(why: String) -> Value {
    let mut result = text(why);
    result["isError"] = true.into();
    result
}

fn copied(copied: &Copied) -> Value {
    let mut shown = format!("Copied {}.", summary(copied));
    for problem in copied.problems.iter().take(20) {
        let _ = write!(shown, "\nProblem: {problem}");
    }
    if copied.problems.len() > 20 {
        let _ = write!(shown, "\n... and {} more problems", copied.problems.len() - 20);
    }
    if copied.problems.is_empty() { text(shown) } else { failed(shown) }
}

fn shorten(text: &str) -> String {
    let text = text.trim_end();
    if text.len() <= MAX_OUTPUT {
        return text.into();
    }
    let head = text.floor_char_boundary(MAX_OUTPUT / 4);
    let tail = text.ceil_char_boundary(text.len() - MAX_OUTPUT * 3 / 4);
    format!("{}\n[... {} bytes left out ...]\n{}", &text[..head], tail - head, &text[tail..])
}

impl Server {
    async fn call(&self, tool: &str, a: &Value) -> Result<Value> {
        let string = |key: &str| a[key].as_str().with_context(|| format!("`{key}` is missing"));
        let number = |key: &str, default: u64| a[key].as_u64().unwrap_or(default);
        let scope = self.scope;
        Ok(match tool {
            "machines" => text(client::status(scope).await?),
            "run" => {
                let machine = string("machine")?;
                let run = Run {
                    command: Command::Shell {
                        line: string("command")?.into(),
                        shell: a["shell"].as_str().map(Into::into),
                    },
                    cwd: a["folder"].as_str().map(Into::into),
                };
                let job: u64 = client::ask(scope, machine, &Request::Start(run)).await?;
                text(self.follow(machine, job, 0, number("wait", 60)).await?)
            }
            "job" => {
                let machine = string("machine")?;
                match a["job"].as_u64() {
                    None => {
                        let jobs: Vec<JobInfo> = client::ask(scope, machine, &Request::Jobs).await?;
                        let lines = jobs.iter().map(|j| {
                            let state = j.exit.map_or("running".into(), |code| format!("ended with {code}"));
                            let command: String = j.command.chars().take(200).collect();
                            format!("{}: {state}, started {} s ago: {command}", j.job, j.seconds)
                        });
                        text(if jobs.is_empty() { "No jobs.".into() } else { lines.collect::<Vec<_>>().join("\n") })
                    }
                    Some(job) => {
                        if a["stop"] == true {
                            client::ask::<()>(scope, machine, &Request::Kill { job }).await?;
                        }
                        text(self.follow(machine, job, number("from", 0), number("wait", 60)).await?)
                    }
                }
            }
            "read" => self.read(string("machine")?, string("path")?, number("from", 0), number("max", 48_000)).await?,
            "write" => {
                let content = string("content")?.as_bytes();
                client::write(scope, string("machine")?, string("path")?, content, a["append"] == true).await?;
                text(format!("Wrote {} bytes.", content.len()))
            }
            "edit" => {
                let edit = Request::Edit {
                    path: string("path")?.into(),
                    old: string("old")?.into(),
                    new: string("new")?.into(),
                    all: a["all"] == true,
                };
                let replaced: usize = client::ask(scope, string("machine")?, &edit).await?;
                text(format!("Replaced {replaced}."))
            }
            "search" => {
                let optional = |key: &str| a[key].as_str().map(String::from);
                let search =
                    Request::Search { path: string("path")?.into(), text: optional("text"), name: optional("name") };
                text(shorten(&client::ask::<String>(scope, string("machine")?, &search).await?))
            }
            "copy" => copied(&client::copy(scope, string("from")?, string("to")?).await?),
            "sync" => {
                let (from, to) = (string("from")?, string("to")?);
                let slot = self.mirrors.lock().await.entry(format!("{from}\n{to}")).or_default().clone();
                let mut slot = slot.lock().await;
                // As in `screen`.
                let mut mirror = match slot.take() {
                    Some(mirror) => mirror,
                    None => Mirror::open(scope, from, to).await?,
                };
                let updated = mirror.update().await?;
                *slot = Some(mirror);
                copied(&updated)
            }
            "screen" => self.screen(string("machine")?, a["tool"].as_str(), &a["arguments"]).await?,
            "forward" => {
                let machine = string("machine")?.to_owned();
                let port = u16::try_from(number("port", 0))
                    .ok()
                    .filter(|p| *p > 0)
                    .context("`port` has to be from 1 to 65535")?;
                let host = a["host"].as_str().unwrap_or("127.0.0.1").to_owned();
                let local = a["local_port"].as_u64().map(u16::try_from).transpose()?;
                let reverse = a["reverse"] == true;
                let wanted = format!("{machine} {host}:{port} {local:?} {reverse}");
                let mut forwards = self.forwards.lock().await;
                let open =
                    forwards.get(&wanted).filter(|(_, task)| !task.as_ref().is_some_and(JoinHandle::is_finished));
                let at = match open {
                    Some((at, _)) => *at,
                    None => {
                        let (machine, host) = (machine.clone(), host.clone());
                        let (at, task) = if reverse {
                            let (at, task) = offer(scope, machine, host, port, local).await?;
                            (at, Some(task))
                        } else {
                            (forward(scope, machine, host, port, local).await?, None)
                        };
                        forwards.insert(wanted, (at, task));
                        at
                    }
                };
                text(match reverse {
                    true => format!("127.0.0.1:{at} on {machine} now reaches {host}:{port} from this machine."),
                    false => format!("127.0.0.1:{at} on this machine now reaches {host}:{port} from {machine}."),
                })
            }
            _ => bail!("there is no tool called `{tool}`"),
        })
    }

    async fn follow(&self, machine: &str, job: u64, mut from: u64, wait: u64) -> Result<String> {
        let deadline = Instant::now() + Duration::from_secs(wait.min(3600));
        let mut shown = String::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let ask = Request::Output { job, from, wait_ms: left.as_millis() as u64 };
            let asked = client::ask(self.scope, machine, &ask).await;
            let Output { text, next, lost, exit } = asked.with_context(|| format!("cannot follow job {job}"))?;
            if lost > 0 {
                writeln!(shown, "[{lost} bytes were dropped]")?;
            }
            shown += &text;
            from = next;
            if let Some(code) = exit {
                let shown = shorten(&shown);
                return Ok(if code == 0 && !shown.is_empty() {
                    shown
                } else {
                    format!("{shown}\n[ended with {code}]")
                });
            }
            if Instant::now() >= deadline {
                let shown = shorten(&shown);
                return Ok(format!("{shown}\n[still running as job {job}; continue with `job` from {from}]"));
            }
        }
    }

    async fn read(&self, machine: &str, path: &str, from: u64, max: u64) -> Result<Value> {
        let lower = path.to_lowercase();
        let image = [("png", "png"), ("jpg", "jpeg"), ("jpeg", "jpeg"), ("gif", "gif"), ("webp", "webp")];
        if let Some((_, kind)) = image.iter().find(|(end, _)| lower.ends_with(&format!(".{end}"))) {
            let (data, size) = client::read(self.scope, machine, path, 0, MAX_PICTURE).await?;
            if size > MAX_PICTURE {
                bail!("this picture is over {} MB: `copy` it, or make a smaller one there", MAX_PICTURE >> 20);
            }
            let data = data_encoding::BASE64.encode(&data);
            return Ok(json!({"content": [{"type": "image", "mimeType": format!("image/{kind}"), "data": data}]}));
        }
        let max = max.min(MAX_TEXT as u64);
        match client::read(self.scope, machine, path, from, max).await {
            Ok((data, _)) if data.contains(&0) => {
                bail!("this is not plain text: `copy` it, or `run` something there that reads it")
            }
            Ok((mut data, size)) => {
                let got = data.len() as u64;
                // Not by size alone: Linux says 0 for files in /proc, and 4096 for those in /sys.
                let more = got == max && from + got != size;
                if more {
                    data.truncate(whole_characters(&data));
                }
                let next = from + data.len() as u64;
                let mut shown = String::from_utf8_lossy(&data).into_owned();
                if more {
                    let total = if size == 0 { "more".into() } else { format!("{size} bytes") };
                    write!(shown, "\n[the file has {total}: continue from {next}]")?;
                }
                Ok(text(shown))
            }
            Err(e) if e.to_string().ends_with("is a folder") => {
                let items: Vec<Item> = client::ask(self.scope, machine, &Request::List { path: path.into() }).await?;
                let lines = items.iter().map(|i| match i.folder {
                    true => format!("{}/", i.name),
                    false => format!("{}  {} bytes  {}", i.name, i.size, i.modified),
                });
                Ok(text(if items.is_empty() { "Empty folder.".into() } else { lines.collect::<Vec<_>>().join("\n") }))
            }
            Err(e) => Err(e),
        }
    }

    async fn screen(&self, machine: &str, tool: Option<&str>, arguments: &Value) -> Result<Value> {
        let slot = self.screens.lock().await.entry(machine.to_owned()).or_default().clone();
        let mut slot = slot.lock().await;
        // Taken out while in use: after an error or a cancelled call, the next one starts afresh.
        let mut cua = match slot.take() {
            Some(cua) => cua,
            None => Cua::open(local::open(self.scope, machine, &Request::Screen).await?).await?,
        };
        let arguments = if arguments.is_null() { json!({}) } else { arguments.clone() };
        let result = cua.call(tool, arguments).await?;
        *slot = Some(cua);
        Ok(result)
    }
}
