//! The screen, mouse and keyboard, through Cua Driver (https://github.com/trycua/cua). Each caller gets its own Cua
//! process, and the machine with the screen decides which tools it may use.

use std::{path::PathBuf, process::Stdio, sync::Arc};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::Mutex,
};

use crate::{
    net::Id,
    person::Person,
    wire::{Kind, Reader, Stream, answer, recv, reply, send},
};

/// The tools for a caller with `screen` but not `control`.
const SEEING: &[&str] = &[
    "get_desktop_state",
    "get_window_state",
    "get_screen_size",
    "get_cursor_position",
    "get_guide",
    "list_apps",
    "list_windows",
    "check_permissions",
    "health_report",
    "zoom",
    "parse_visual_regions",
    "verify_state",
    "start_session",
    "end_session",
];
/// Arguments that make those tools write files.
const SAVING: &[&str] = &["screenshot_out_file", "debug_image_out"];

fn driver() -> Result<PathBuf> {
    let home = crate::config::home()?;
    let places = if cfg!(windows) {
        vec![home.join(r"AppData\Local\Programs\Cua\cua-driver\bin\cua-driver.exe")]
    } else {
        vec!["/Applications/CuaDriver.app/Contents/MacOS/cua-driver".into(), home.join(".local/bin/cua-driver")]
    };
    places
        .into_iter()
        .find(|p| p.exists())
        .context("Cua Driver is not installed on that machine: see https://cua.ai/docs/cua-driver")
}

fn refusal(message: &Value, why: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": message["id"], "error": {"code": -32000, "message": why}})
}

/// Returns the message for Cua Driver, or a refusal for the caller.
fn check(line: &[u8], control: bool) -> Result<Value, Value> {
    let message: Value = serde_json::from_slice(line).unwrap_or_default();
    let params = &message["params"];
    let tool = params["name"].as_str().unwrap_or_default();
    let needs_control = match message["method"].as_str() {
        Some("initialize" | "notifications/initialized" | "tools/list") => None,
        Some("tools/call") if SEEING.contains(&tool) => {
            SAVING.iter().find(|a| !params["arguments"][*a].is_null()).copied()
        }
        Some("tools/call") => Some(tool),
        // With `control` too: Cua also takes a list as a call, and the person would not be asked about it.
        _ => return Err(refusal(&message, "reach does not pass this message on")),
    };
    match needs_control {
        Some(what) if !control => {
            let why = format!("not allowed: `{what}` needs `control`, and you were given `screen` only");
            Err(refusal(&message, &why))
        }
        _ => Ok(message),
    }
}

/// `pending` keeps what arrived after the line.
async fn next_line(r: &mut Reader, pending: &mut Vec<u8>) -> Result<Option<Vec<u8>>> {
    loop {
        if let Some(end) = pending.iter().position(|b| *b == b'\n') {
            return Ok(Some(pending.drain(..=end).collect()));
        }
        let Some((Kind::Data, data)) = recv(r).await? else { return Ok(None) };
        pending.extend(data);
    }
}

pub async fn serve(
    control: bool,
    person: &Arc<Person>,
    (id, name): (Id, &str),
    Stream { r, w }: &mut Stream,
) -> Result<()> {
    let start = || -> Result<_> {
        let mut command = Command::new(driver()?);
        command.args(["mcp", "--legacy-mcp"]).kill_on_drop(true);
        command.env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0").env("CUA_DRIVER_RS_UPDATE_CHECK", "false");
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        command.spawn().context("cannot start Cua Driver")
    };
    let started = start();
    reply(w, started.as_ref().map(drop)).await?;
    let mut child = started?;
    let mut to_cua = child.stdin.take().context("no input")?;
    let mut from_cua = BufReader::with_capacity(256 << 10, child.stdout.take().context("no output")?);
    let w = Mutex::new(w);
    let asking = async {
        let mut pending = Vec::new();
        while let Some(line) = next_line(r, &mut pending).await? {
            let mut checked = check(&line, control);
            if let Ok(message) = &checked
                && message["method"] == "tools/call"
            {
                match person.allows_screen(id, name, control).await {
                    Ok(()) => person.light(),
                    Err(why) => checked = Err(refusal(message, &format!("{why:#}"))),
                }
            }
            match checked {
                // Written out again, so that Cua cannot read a line differently from this check.
                Ok(message) => {
                    to_cua.write_all(format!("{message}\n").as_bytes()).await?;
                    to_cua.flush().await?;
                }
                Err(refusal) => {
                    let mut w = w.lock().await;
                    send(&mut w, Kind::Data, format!("{refusal}\n").as_bytes()).await?;
                    w.flush().await?;
                }
            }
        }
        anyhow::Ok(())
    };
    let answering = async {
        let mut line = Vec::new();
        while from_cua.read_until(b'\n', &mut line).await? > 0 {
            let mut w = w.lock().await;
            for part in line.chunks(1 << 20) {
                send(&mut w, Kind::Data, part).await?;
            }
            w.flush().await?;
            line.clear();
        }
        bail!("Cua Driver stopped")
    };
    tokio::select! {
        done = asking => done,
        done = answering => done,
    }
}

pub struct Cua {
    stream: Stream,
    pending: Vec<u8>,
    id: u64,
}

impl Cua {
    pub async fn open(mut stream: Stream) -> Result<Cua> {
        answer::<()>(&mut stream.r).await?;
        let mut cua = Cua { stream, pending: Vec::new(), id: 0 };
        let hello = json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "reach", "version": env!("CARGO_PKG_VERSION")}});
        cua.request("initialize", hello).await?;
        cua.write(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await?;
        Ok(cua)
    }

    async fn write(&mut self, message: &Value) -> Result<()> {
        send(&mut self.stream.w, Kind::Data, format!("{message}\n").as_bytes()).await?;
        Ok(self.stream.w.flush().await?)
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.id += 1;
        self.write(&json!({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params})).await?;
        loop {
            let line = next_line(&mut self.stream.r, &mut self.pending).await?;
            let line = line.context("Cua Driver stopped on that machine")?;
            let mut message: Value = serde_json::from_slice(&line).context("Cua Driver sent something unexpected")?;
            if message["id"] != self.id {
                continue;
            }
            if !message["error"].is_null() {
                return Err(anyhow!("{}", message["error"]["message"].as_str().unwrap_or("Cua Driver refused")));
            }
            return Ok(message["result"].take());
        }
    }

    async fn help(&mut self, name: Option<&str>) -> Result<Value> {
        let list = self.request("tools/list", json!({})).await?;
        let tools = list["tools"].as_array().context("Cua Driver has no tools")?;
        let text = if let Some(name) = name {
            let tool = tools.iter().find(|t| t["name"] == name).with_context(|| format!("no tool `{name}`"))?;
            json!({"description": tool["description"], "arguments": tool["inputSchema"]}).to_string()
        } else {
            let line = |tool: &Value| {
                let about = tool["description"].as_str().unwrap_or_default().lines().next().unwrap_or_default();
                let about = &about[..about.floor_char_boundary(160)];
                format!("{}: {about}", tool["name"].as_str().unwrap_or_default())
            };
            tools.iter().map(line).collect::<Vec<_>>().join("\n")
        };
        Ok(json!({"content": [{"type": "text", "text": text}]}))
    }

    pub async fn call(&mut self, tool: Option<&str>, arguments: Value) -> Result<Value> {
        let Some(tool) = tool.filter(|t| *t != "help") else {
            return self.help(arguments["tool"].as_str()).await;
        };
        let mut result = self.request("tools/call", json!({"name": tool, "arguments": arguments})).await?;
        let data = result.as_object_mut().and_then(|r| r.remove("structuredContent"));
        if let (Some(mut data), Some(content)) = (data, result["content"].as_array_mut()) {
            if let Some(data) = data.as_object_mut() {
                data.retain(|key, _| !key.starts_with('_'));
            }
            // Window positions are only in the data. With a picture, or when it is long, it repeats the rest.
            let data = data.to_string();
            if data.len() < 10_000 && content.iter().all(|c| c["type"] == "text") {
                content.push(json!({"type": "text", "text": data}));
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeing_the_screen_does_not_allow_using_it() {
        let call = |tool: &str, arguments: &str| {
            format!(r#"{{"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments}}}}}"#)
        };
        let (look, click) = (call("get_desktop_state", "{}"), call("click", r#"{"x":1}"#));
        assert!(check(look.as_bytes(), false).is_ok() && check(click.as_bytes(), true).is_ok());
        let save = call("get_desktop_state", r#"{"screenshot_out_file":"/tmp/x"}"#);
        for line in [&click, &save, &format!("[{look}]"), "not json"] {
            assert!(check(line.as_bytes(), false).is_err(), "{line}");
        }
        assert!(check(br#"["2.0",1,"tools/call",{"name":"click"}]"#, true).is_err());
        // Cua could act on the first of two names, though the check goes by the last.
        let twice = look.replace(r#""name""#, r#""name":"click","name""#);
        assert!(!check(twice.as_bytes(), false).unwrap().to_string().contains("click"));
    }
}
