//! MCP server over stdio: newline-delimited JSON-RPC 2.0, one message per line.
//! stdout carries only MCP messages; logs go to the log file and stderr.
//! Each peer-affecting tool call is recorded in the audit log.

use std::{
    collections::HashMap,
    path::Path,
    time::{Duration, Instant},
};

use hbb_common::{
    anyhow::anyhow,
    bail, log,
    rendezvous_proto::ConnType,
    tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        sync::mpsc,
        time::{interval, MissedTickBehavior},
    },
    ResultType,
};
use serde_json::{json, Value};

use crate::client::Data;

use super::{
    config::AgentConfig,
    files,
    pro::ProSession,
    screen,
    session::{connect_and_login, require_password, Session},
    terminal, tunnel,
};

/// Live tunnels opened via `open_tunnel`, keyed by local port; the sender stops
/// the tunnel when `Data::Close` is sent on it.
type Tunnels = HashMap<i32, mpsc::UnboundedSender<Data>>;

const SERVER_NAME: &str = "fpremote-agent";
const PROTOCOL_VERSION: &str = "2024-11-05";

/// How long a connection to a computer stays open after the last call on it.
/// Calls in that time reuse it, so a piece of work shows the computer's FPRemote
/// panel once instead of once per call.
const IDLE_CLOSE: Duration = Duration::from_secs(120);
/// The most steps one screen_steps call takes, and the longest one wait step.
const MAX_STEPS: usize = 50;
const MAX_WAIT_MS: i64 = 10_000;
/// How often idle connections answer the peer's keepalives (the peer closes a
/// connection it hears nothing from for 30 s) and are checked against IDLE_CLOSE.
const KEEPALIVE_EVERY: Duration = Duration::from_secs(5);

/// Open terminal, file-transfer and screen (remote-control) connections, by
/// peer id and connection type. A screen connection is opened with the peer's
/// video off (`screen::open`), so keeping it costs the peer nothing.
#[derive(Default)]
struct Pool {
    conns: HashMap<(String, i32), (Session, Instant)>,
}

impl Pool {
    /// The open connection to `id` of this type if it is still alive, else a new one.
    async fn take(
        &mut self,
        cfg: &AgentConfig,
        token: &str,
        id: &str,
        password: &str,
        conn_type: ConnType,
    ) -> ResultType<Session> {
        // Taken out before the password check, so a computer the account can no
        // longer reach loses its open connection as well.
        let open = self.conns.remove(&(id.to_owned(), conn_type as i32));
        require_password(id, password)?;
        if let Some((mut session, _)) = open {
            match session.drain().await {
                Ok(()) => return Ok(session),
                Err(e) => log::info!("connection to {id} is gone ({e}); reconnecting"),
            }
        }
        if conn_type == ConnType::DEFAULT_CONN {
            screen::open(&cfg.key, token, id, password).await
        } else {
            connect_and_login(&cfg.key, token, id, password, conn_type).await
        }
    }

    /// Keep a connection after a call, for the next one.
    fn put_back(&mut self, id: &str, conn_type: ConnType, session: Session) {
        self.conns
            .insert((id.to_owned(), conn_type as i32), (session, Instant::now()));
    }

    /// Answer the keepalives of idle connections; close the ones unused for
    /// IDLE_CLOSE and the ones the peer has closed.
    async fn tick(&mut self) {
        let keys: Vec<(String, i32)> = self.conns.keys().cloned().collect();
        for key in keys {
            let Some((mut session, last_used)) = self.conns.remove(&key) else {
                continue;
            };
            if last_used.elapsed() >= IDLE_CLOSE {
                log::info!("closing the idle connection to {}", key.0);
                continue;
            }
            if session.drain().await.is_ok() {
                self.conns.insert(key, (session, last_used));
            }
        }
    }

    /// Close the open connections to `id`, or all of them when `id` is empty.
    fn close(&mut self, id: &str) -> usize {
        let before = self.conns.len();
        self.conns.retain(|(peer, _), _| !id.is_empty() && peer != id);
        before - self.conns.len()
    }
}

/// Run the MCP server loop until stdin closes.
pub async fn serve() -> ResultType<()> {
    let cfg = AgentConfig::load()?;
    cfg.bootstrap();
    // One Pro login for the server's lifetime; re-login lazily if a call fails auth.
    let mut session = ProSession::login(&cfg).await?;
    log::info!("fpremote-agent MCP server ready as {}", cfg.username);

    let stdin = hbb_common::tokio::io::stdin();
    let mut reader = BufReader::new(stdin).lines();
    let mut stdout = hbb_common::tokio::io::stdout();
    let mut tunnels: Tunnels = HashMap::new();
    let mut pool = Pool::default();
    let mut keepalive = interval(KEEPALIVE_EVERY);
    keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        let line = hbb_common::tokio::select! {
            line = reader.next_line() => match line? {
                Some(line) => line,
                None => break,
            },
            _ = keepalive.tick() => {
                pool.tick().await;
                continue;
            }
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                write_msg(&mut stdout, &error_resp(Value::Null, -32700, &format!("parse error: {e}")))
                    .await?;
                continue;
            }
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or_default();
        let is_notification = req.get("id").is_none();

        match method {
            "initialize" => {
                write_msg(&mut stdout, &ok_resp(id, initialize_result())).await?;
            }
            "notifications/initialized" | "notifications/cancelled" => { /* no reply */ }
            "ping" => write_msg(&mut stdout, &ok_resp(id, json!({}))).await?,
            "tools/list" => write_msg(&mut stdout, &ok_resp(id, json!({ "tools": tools() }))).await?,
            "tools/call" => {
                let resp =
                    handle_call(&cfg, &mut session, &mut tunnels, &mut pool, req.get("params")).await;
                let result = match resp {
                    Ok(result) => result,
                    Err(e) => tool_text(&format!("error: {e}"), true),
                };
                write_msg(&mut stdout, &ok_resp(id, result)).await?;
            }
            _ if is_notification => { /* ignore unknown notifications */ }
            other => {
                write_msg(
                    &mut stdout,
                    &error_resp(id, -32601, &format!("method not found: {other}")),
                )
                .await?;
            }
        }
    }
    for (_, tx) in tunnels.drain() {
        let _ = tx.send(Data::Close);
    }
    pool.close("");
    session.logout().await.ok();
    Ok(())
}

async fn handle_call(
    cfg: &AgentConfig,
    session: &mut ProSession,
    tunnels: &mut Tunnels,
    pool: &mut Pool,
    params: Option<&Value>,
) -> ResultType<Value> {
    let params = params.cloned().unwrap_or(json!({}));
    let name = params.get("name").and_then(|n| n.as_str()).unwrap_or_default();
    let args = params.get("arguments").cloned().unwrap_or(json!({}));
    AgentConfig::append_audit(&json!({
        "ts": hbb_common::get_time(),
        "tool": name,
        "device_id": args.get("device_id").and_then(|v| v.as_str()).unwrap_or_default(),
        "args": redact_args(&args),
    }).to_string());

    if matches!(name, "screenshot" | "mouse" | "keyboard" | "screen_steps") {
        return screen_tool(cfg, session, pool, name, &args).await;
    }
    Ok(tool_text(&text_tool(cfg, session, tunnels, pool, name, &args).await?, false))
}

/// Tools whose result is plain text.
async fn text_tool(
    cfg: &AgentConfig,
    session: &mut ProSession,
    tunnels: &mut Tunnels,
    pool: &mut Pool,
    name: &str,
    args: &Value,
) -> ResultType<String> {
    let str_arg = |k: &str| args.get(k).and_then(|v| v.as_str()).unwrap_or_default().to_owned();
    let id = str_arg("device_id");

    match name {
        "list_devices" => {
            let devices = session.devices().await?;
            let rows: Vec<Value> = devices
                .iter()
                .map(|d| {
                    json!({
                        "id": d.id,
                        "alias": d.alias,
                        "group": d.device_group_name,
                        "platform": d.platform,
                        "hostname": d.hostname,
                        "has_password": !d.password.is_empty(),
                    })
                })
                .collect();
            Ok(serde_json::to_string_pretty(&rows)?)
        }
        "run_terminal" => {
            let command = str_arg("command");
            if id.is_empty() || command.is_empty() {
                return Ok("device_id and command are required".to_owned());
            }
            let password = password_for(session, &id, str_arg("password")).await;
            let mut conn = pool.take(cfg, &session.token, &id, &password, ConnType::TERMINAL).await?;
            let run = terminal::run_on(&mut conn, &id, &command).await;
            pool.put_back(&id, ConnType::TERMINAL, conn);
            let run = run?;
            Ok(format!("[{} exit {}]\n{}", run.platform, run.exit_code, run.output))
        }
        "list_files" => {
            let path = str_arg("path");
            if id.is_empty() || path.is_empty() {
                return Ok("device_id and path are required".to_owned());
            }
            let password = password_for(session, &id, str_arg("password")).await;
            let mut conn = pool.take(cfg, &session.token, &id, &password, ConnType::FILE_TRANSFER).await?;
            let entries = files::list_on(&mut conn, &id, &path, false).await;
            pool.put_back(&id, ConnType::FILE_TRANSFER, conn);
            let entries = entries?;
            let rows: Vec<Value> = entries
                .iter()
                .map(|e| json!({ "name": e.name, "is_dir": e.is_dir, "size": e.size, "modified": e.modified }))
                .collect();
            Ok(serde_json::to_string_pretty(&rows)?)
        }
        "download_file" => {
            let remote = str_arg("remote_path");
            let local = str_arg("local_path");
            if id.is_empty() || remote.is_empty() || local.is_empty() {
                return Ok("device_id, remote_path and local_path are required".to_owned());
            }
            let password = password_for(session, &id, str_arg("password")).await;
            let mut conn = pool.take(cfg, &session.token, &id, &password, ConnType::FILE_TRANSFER).await?;
            let n = files::download_on(&mut conn, &id, &remote, Path::new(&local)).await;
            pool.put_back(&id, ConnType::FILE_TRANSFER, conn);
            let n = n?;
            Ok(format!("downloaded {n} bytes to {local}"))
        }
        "open_tunnel" => {
            let num = |k: &str| args.get(k).and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let local_port = num("local_port");
            let remote_host = str_arg("remote_host");
            let remote_port = num("remote_port");
            if id.is_empty() || remote_host.is_empty() {
                return Ok("device_id and remote_host are required".to_owned());
            }
            if !(1..=65535).contains(&local_port) || !(1..=65535).contains(&remote_port) {
                return Ok("local_port and remote_port must be 1-65535".to_owned());
            }
            if tunnels.contains_key(&local_port) {
                return Ok(format!("a tunnel already uses local port {local_port}"));
            }
            let password = password_for(session, &id, str_arg("password")).await;
            // Check before spawning: the tool must not report an open tunnel that
            // cannot log in.
            require_password(&id, &password)?;
            let (tx, rx) = mpsc::unbounded_channel::<Data>();
            let (key, token, id2, host) =
                (cfg.key.clone(), session.token.clone(), id.clone(), remote_host.clone());
            hbb_common::tokio::spawn(async move {
                if let Err(e) = tunnel::run_with_receiver(
                    &key, &token, &id2, &password, local_port, &host, remote_port, rx,
                )
                .await
                {
                    log::warn!("tunnel on {local_port} ended: {e}");
                }
            });
            tunnels.insert(local_port, tx);
            Ok(format!(
                "tunnel open: localhost:{local_port} -> {remote_host}:{remote_port} via {id}"
            ))
        }
        "disconnect" => {
            let n = pool.close(&id);
            Ok(if id.is_empty() {
                format!("closed {n} open connection(s)")
            } else {
                format!("closed {n} open connection(s) to {id}")
            })
        }
        "list_tunnels" => {
            let mut ports: Vec<i32> = tunnels.keys().copied().collect();
            ports.sort_unstable();
            Ok(serde_json::to_string_pretty(&ports)?)
        }
        "close_tunnel" => {
            let local_port = args.get("local_port").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            match tunnels.remove(&local_port) {
                Some(tx) => {
                    let _ = tx.send(Data::Close);
                    Ok(format!("tunnel on local port {local_port} closed"))
                }
                None => Ok(format!("no tunnel on local port {local_port}")),
            }
        }
        "upload_file" => {
            let (local, remote) = (str_arg("local_path"), str_arg("remote_path"));
            if id.is_empty() || local.is_empty() || remote.is_empty() {
                bail!("device_id, local_path and remote_path are required");
            }
            let password = password_for(session, &id, str_arg("password")).await;
            let mut conn = pool.take(cfg, &session.token, &id, &password, ConnType::FILE_TRANSFER).await?;
            let n = files::upload_on(&mut conn, &id, Path::new(&local), &remote).await;
            pool.put_back(&id, ConnType::FILE_TRANSFER, conn);
            let n = n?;
            Ok(format!("uploaded {n} bytes to {remote} on {id}"))
        }
        "make_directory" => {
            let path = str_arg("path");
            if id.is_empty() || path.is_empty() {
                bail!("device_id and path are required");
            }
            let password = password_for(session, &id, str_arg("password")).await;
            let mut conn = pool.take(cfg, &session.token, &id, &password, ConnType::FILE_TRANSFER).await?;
            let done = files::mkdir_on(&mut conn, &id, &path).await;
            pool.put_back(&id, ConnType::FILE_TRANSFER, conn);
            done?;
            Ok(format!("created {path} on {id}"))
        }
        "remove_path" => {
            let path = str_arg("path");
            if id.is_empty() || path.is_empty() {
                bail!("device_id and path are required");
            }
            let is_dir = args.get("is_directory").and_then(|v| v.as_bool()).unwrap_or(false);
            let password = password_for(session, &id, str_arg("password")).await;
            let mut conn = pool.take(cfg, &session.token, &id, &password, ConnType::FILE_TRANSFER).await?;
            let done = files::remove_on(&mut conn, &id, &path, is_dir).await;
            pool.put_back(&id, ConnType::FILE_TRANSFER, conn);
            done?;
            Ok(format!("removed {path} on {id}"))
        }
        other => Ok(format!("unknown tool: {other}")),
    }
}

fn int_arg(args: &Value, k: &str) -> i32 {
    args.get(k).and_then(|v| v.as_i64()).unwrap_or(0) as i32
}

fn int_field(v: &Value, k: &str) -> ResultType<i32> {
    let n = v.get(k).and_then(|n| n.as_i64()).ok_or_else(|| anyhow!("{k} is required (an integer)"))?;
    i32::try_from(n).map_err(|_| anyhow!("{k} is out of range: {n}"))
}

fn str_field<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(|s| s.as_str()).unwrap_or_default()
}

/// A mouse action with its point, from a mouse call or a mouse step.
fn mouse_step(v: &Value) -> ResultType<screen::Step> {
    let dy = v.get("dy").and_then(|n| n.as_i64()).unwrap_or(0) as i32;
    Ok(screen::Step::Mouse(
        screen::MouseAction::parse(str_field(v, "action"), dy)?,
        int_field(v, "x")?,
        int_field(v, "y")?,
    ))
}

/// One step of a screen_steps call.
fn step_from(step: &Value) -> ResultType<screen::Step> {
    Ok(match str_field(step, "action") {
        "type" => screen::Step::Keys(screen::Keys::text(str_field(step, "text"))?, 1),
        "key" => {
            let times = step.get("times").and_then(|n| n.as_i64()).unwrap_or(1);
            if !(1..=50).contains(&times) {
                bail!("times must be 1-50");
            }
            screen::Step::Keys(screen::Keys::press(str_field(step, "key"))?, times as u32)
        }
        "wait" => {
            let ms = step.get("ms").and_then(|n| n.as_i64()).unwrap_or(0);
            if !(1..=MAX_WAIT_MS).contains(&ms) {
                bail!("wait needs ms, 1-{MAX_WAIT_MS}");
            }
            screen::Step::Wait(Duration::from_millis(ms as u64))
        }
        "" => bail!("action is required"),
        _ => mouse_step(step)?,
    })
}

/// What a screen tool call does on the peer, before anything is sent: the
/// steps, and whether a screenshot follows them.
fn screen_work(name: &str, args: &Value) -> ResultType<(Vec<screen::Step>, bool)> {
    Ok(match name {
        "screenshot" => (Vec::new(), true),
        "mouse" => (vec![mouse_step(args)?], false),
        "keyboard" => {
            let keys = match (str_field(args, "text"), str_field(args, "key")) {
                (text, "") if !text.is_empty() => screen::Keys::text(text)?,
                ("", key) if !key.is_empty() => screen::Keys::press(key)?,
                _ => bail!("give exactly one of text or key"),
            };
            let mut steps = Vec::new();
            if args.get("click_x").is_some() || args.get("click_y").is_some() {
                steps.push(screen::Step::Mouse(
                    screen::MouseAction::Click,
                    int_field(args, "click_x")?,
                    int_field(args, "click_y")?,
                ));
            }
            steps.push(screen::Step::Keys(keys, 1));
            (steps, false)
        }
        _ => {
            let list = args.get("steps").and_then(|s| s.as_array()).map(Vec::as_slice).unwrap_or_default();
            if list.is_empty() || list.len() > MAX_STEPS {
                bail!("steps must hold 1-{MAX_STEPS} steps");
            }
            let mut steps = Vec::with_capacity(list.len());
            for (n, step) in list.iter().enumerate() {
                steps.push(step_from(step).map_err(|e| anyhow!("step {}: {e}", n + 1))?);
            }
            (steps, args.get("screenshot").and_then(|b| b.as_bool()).unwrap_or(true))
        }
    })
}

fn region_arg(args: &Value) -> ResultType<Option<screen::Region>> {
    let Some(region) = args.get("region").filter(|r| !r.is_null()) else {
        return Ok(None);
    };
    let side = |k: &str| -> ResultType<u32> {
        u32::try_from(int_field(region, k)?).map_err(|_| anyhow!("region {k} is negative"))
    };
    Ok(Some(screen::Region {
        x: side("x")?,
        y: side("y")?,
        width: side("width")?,
        height: side("height")?,
    }))
}

/// The screen tools: steps on the peer's display, a screenshot, or both, over
/// the one screen connection the pool keeps to that peer. The screenshot is an
/// MCP image with its size, so mouse coordinates line up, or a file on this
/// machine when save_to is given.
async fn screen_tool(
    cfg: &AgentConfig,
    session: &mut ProSession,
    pool: &mut Pool,
    name: &str,
    args: &Value,
) -> ResultType<Value> {
    screen::check_reason(str_field(args, "reason"))?;
    let id = str_field(args, "device_id");
    if id.is_empty() {
        bail!("device_id is required");
    }
    let display = int_arg(args, "display");
    let (steps, shot) = screen_work(name, args)?;
    let region = region_arg(args)?;
    let save_to = str_field(args, "save_to");

    let password = password_for(session, id, str_field(args, "password").to_owned()).await;
    let mut conn = pool.take(cfg, &session.token, id, &password, ConnType::DEFAULT_CONN).await?;
    let done = screen::work_on(&mut conn, id, display, &steps, shot, region).await;
    pool.put_back(id, ConnType::DEFAULT_CONN, conn);
    let shot = done?;

    let mut text = match steps.len() {
        0 => String::new(),
        n => format!("{n} step(s) done on display {display} of {id}. "),
    };
    let Some(shot) = shot else {
        return Ok(tool_text(text.trim_end(), false));
    };
    text.push_str(&shot.describe(display, id));
    if !save_to.is_empty() {
        shot.save(Path::new(save_to))?;
        text.push_str(&format!("; saved to {save_to} ({} bytes), not shown here", shot.png.len()));
        return Ok(tool_text(&text, false));
    }
    let data = hbb_common::sodiumoxide::base64::encode(
        &shot.png,
        hbb_common::sodiumoxide::base64::Variant::Original,
    );
    Ok(json!({
        "content": [
            { "type": "image", "data": data, "mimeType": "image/png" },
            { "type": "text", "text": text }
        ],
        "isError": false
    }))
}

/// Explicit password, else the peer's stored one in a shared address book.
async fn password_for(session: &ProSession, id: &str, given: String) -> String {
    if !given.is_empty() {
        return given;
    }
    session
        .devices()
        .await
        .ok()
        .and_then(|d| d.into_iter().find(|p| p.id == id && !p.password.is_empty()).map(|p| p.password))
        .unwrap_or_default()
}

fn redact_args(args: &Value) -> Value {
    let mut a = args.clone();
    if let Some(obj) = a.as_object_mut() {
        if obj.contains_key("password") {
            obj.insert("password".to_owned(), json!("***"));
        }
    }
    a
}

/// Sent to the MCP client at initialize, which puts it in front of the model:
/// how to work on a computer so that its FPRemote panel comes up once.
const INSTRUCTIONS: &str = "\
FPRemote: clinic computers of FashionPoint's clients. A person may be working at the computer and sees the \
FPRemote panel while you are connected.
- Use these tools, never the fpremote-agent CLI from a shell or a script: every CLI command opens a new \
connection, and the person sees the panel open and close for each one. These tools keep one connection per \
computer and kind of work (terminal, files, screen) and reuse it, so the panel comes up once.
- Terminal and files first. The screen is the last resort: it shows patient data, and every screenshot goes to \
the model provider.
- On the screen, do a run of clicks and keys with screen_steps: several steps and one screenshot in one call. \
Ask for a region when you only need part of the screen, and for save_to when the image is for a file.
- Call disconnect when the work on a computer is done. Connections also close by themselves 2 minutes after \
the last call.";

fn initialize_result() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION") },
        "instructions": INSTRUCTIONS
    })
}

/// The arguments every screen tool takes.
fn screen_schema(extra: Value, required: &[&str]) -> Value {
    let mut properties = json!({
        "device_id": { "type": "string" },
        "reason": { "type": "string", "description": "Why the terminal or files cannot do this (written to the audit log)" },
        "display": { "type": "integer", "minimum": 0, "description": "0 = primary display" },
        "password": { "type": "string" }
    });
    if let (Some(all), Value::Object(extra)) = (properties.as_object_mut(), extra) {
        all.extend(extra);
    }
    let mut all_required = vec!["device_id", "reason"];
    all_required.extend_from_slice(required);
    json!({ "type": "object", "properties": properties, "required": all_required })
}

fn steps_properties() -> Value {
    let mut properties = shot_properties();
    if let Some(all) = properties.as_object_mut() {
        all.insert(
            "steps".to_owned(),
            json!({
                "type": "array",
                "minItems": 1,
                "maxItems": MAX_STEPS,
                "items": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["click", "double_click", "right_click", "move", "scroll", "type", "key", "wait"] },
                        "x": { "type": "integer" },
                        "y": { "type": "integer" },
                        "dy": { "type": "integer", "description": "scroll: wheel notches, positive = up" },
                        "text": { "type": "string", "description": "type: text to type as-is" },
                        "key": { "type": "string", "description": "key: a key or combination, e.g. enter, tab, down, ctrl+c" },
                        "times": { "type": "integer", "minimum": 1, "maximum": 50, "description": "key: press it this many times (default 1)" },
                        "ms": { "type": "integer", "minimum": 1, "maximum": MAX_WAIT_MS, "description": "wait: milliseconds, for a window to open or a program to answer" }
                    },
                    "required": ["action"]
                }
            }),
        );
        all.insert(
            "screenshot".to_owned(),
            json!({ "type": "boolean", "description": "Take a screenshot after the steps (default true)" }),
        );
    }
    properties
}

fn shot_properties() -> Value {
    json!({
        "region": {
            "type": "object",
            "description": "Return only this rectangle of the display (pixels of the full screenshot): a smaller image, and less of the screen sent to the model",
            "properties": {
                "x": { "type": "integer", "minimum": 0 },
                "y": { "type": "integer", "minimum": 0 },
                "width": { "type": "integer", "minimum": 1 },
                "height": { "type": "integer", "minimum": 1 }
            },
            "required": ["x", "y", "width", "height"]
        },
        "save_to": { "type": "string", "description": "Write the PNG to this path on the agent's machine instead of returning the image" }
    })
}

fn tools() -> Value {
    json!([
        {
            "name": "list_devices",
            "description": "List the clinic computers (FPRemote peers) this agent can reach through shared address books.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "run_terminal",
            "description": "Run a shell command on a peer, in a new shell each time, and return its stdout/stderr and exit code. Terminal, file and screen calls each keep one connection to the peer open and reuse it, so the computer's FPRemote panel comes up once per piece of work; it closes 2 minutes after the last call. Call disconnect when the work on that computer is done.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device_id": { "type": "string", "description": "FPRemote peer id" },
                    "command": { "type": "string", "description": "Shell command to run" },
                    "password": { "type": "string", "description": "Connect password; omit to use the shared address book" }
                },
                "required": ["device_id", "command"]
            }
        },
        {
            "name": "list_files",
            "description": "List a directory on a peer (served by the peer's connection manager; a user must be logged in on the peer).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device_id": { "type": "string" },
                    "path": { "type": "string", "description": "Absolute directory path on the peer" },
                    "password": { "type": "string" }
                },
                "required": ["device_id", "path"]
            }
        },
        {
            "name": "download_file",
            "description": "Copy one file from a peer to this machine.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device_id": { "type": "string" },
                    "remote_path": { "type": "string" },
                    "local_path": { "type": "string" },
                    "password": { "type": "string" }
                },
                "required": ["device_id", "remote_path", "local_path"]
            }
        },
        {
            "name": "upload_file",
            "description": "Copy one file from this machine to a peer, replacing the file at remote_path (served by the peer's connection manager; a user must be logged in on the peer).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device_id": { "type": "string" },
                    "local_path": { "type": "string" },
                    "remote_path": { "type": "string", "description": "Full destination file path on the peer" },
                    "password": { "type": "string" }
                },
                "required": ["device_id", "local_path", "remote_path"]
            }
        },
        {
            "name": "make_directory",
            "description": "Create a directory on a peer (served by the peer's connection manager).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device_id": { "type": "string" },
                    "path": { "type": "string" },
                    "password": { "type": "string" }
                },
                "required": ["device_id", "path"]
            }
        },
        {
            "name": "remove_path",
            "description": "Remove a file, or an empty directory (is_directory: true), on a peer. A directory with files in it is refused; use run_terminal for that.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device_id": { "type": "string" },
                    "path": { "type": "string" },
                    "is_directory": { "type": "boolean" },
                    "password": { "type": "string" }
                },
                "required": ["device_id", "path"]
            }
        },
        {
            "name": "open_tunnel",
            "description": "Forward localhost:<local_port> on this machine to <remote_host>:<remote_port> as seen from the peer (e.g. a printer, a fiscal device or a service on the clinic network). Stays open until close_tunnel or the server exits.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device_id": { "type": "string" },
                    "local_port": { "type": "integer", "minimum": 1, "maximum": 65535 },
                    "remote_host": { "type": "string", "description": "Host as seen from the peer, e.g. 127.0.0.1 or 192.168.1.50" },
                    "remote_port": { "type": "integer", "minimum": 1, "maximum": 65535 },
                    "password": { "type": "string" }
                },
                "required": ["device_id", "local_port", "remote_host", "remote_port"]
            }
        },
        {
            "name": "disconnect",
            "description": "Close the open terminal, file and screen connections to a peer (to every peer when device_id is omitted). Call it when the work on a computer is done: while they are open the computer shows the FPRemote panel. They also close by themselves 2 minutes after the last call. Tunnels close with close_tunnel.",
            "inputSchema": {
                "type": "object",
                "properties": { "device_id": { "type": "string" } }
            }
        },
        {
            "name": "list_tunnels",
            "description": "List the local ports of tunnels opened in this session.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "close_tunnel",
            "description": "Close the tunnel listening on local_port.",
            "inputSchema": {
                "type": "object",
                "properties": { "local_port": { "type": "integer" } },
                "required": ["local_port"]
            }
        },
        {
            "name": "screenshot",
            "description": "LAST RESORT. Take one screenshot of a peer's display and return it as an image. Clinic screens show patient data and the image goes to the model provider: use run_terminal, list_files and download_file first, and look at the screen only when the task needs it (a program with no command line, an error dialog). The screen tools (screenshot, mouse, keyboard, screen_steps) share one connection to the peer, kept open between calls. Every call is logged with its reason.",
            "inputSchema": screen_schema(shot_properties(), &[])
        },
        {
            "name": "screen_steps",
            "description": "LAST RESORT, and the way to work on a peer's screen: do several mouse and keyboard steps in order, then take one screenshot of the result, all in one call on the kept screen connection. Use it instead of one mouse or keyboard call per step, and never drive the screen with the fpremote-agent CLI from a shell. Steps: {action: click|double_click|right_click|move, x, y}, {action: scroll, x, y, dy}, {action: type, text}, {action: key, key, times}, {action: wait, ms}. x/y are pixels in the display's full screenshot. Keys go to the window that has the focus: on Windows the first key of a connection needs a click on its window before it (a click step), later ones do not. A failed step stops the rest. Logged with its reason and steps.",
            "inputSchema": screen_schema(steps_properties(), &["steps"])
        },
        {
            "name": "mouse",
            "description": "LAST RESORT. One mouse action on a peer's display: move, click, double-click, right-click or scroll. x/y are pixels in that display's full screenshot: take a screenshot first to find the target. For more than one step, or a step and a look at the result, use screen_steps. Logged with its reason.",
            "inputSchema": screen_schema(
                json!({
                    "action": { "type": "string", "enum": ["move", "click", "double_click", "right_click", "scroll"] },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "dy": { "type": "integer", "description": "Scroll only: wheel notches, positive = up" }
                }),
                &["action", "x", "y"]
            )
        },
        {
            "name": "keyboard",
            "description": "LAST RESORT. Type text, or press one key or combination (enter, esc, tab, f5, ctrl+c, alt+f4, ctrl+alt+del), on a peer. Input goes to the window that has the focus there; click_x/click_y (pixels in that display's full screenshot) click a window first so the input goes to it. On Windows the first input of a connection needs them, or a click before it (except for ctrl+alt+del): the FPRemote session window can take the focus when the agent connects. Later input goes to the focused window without them. Give exactly one of text or key. For more than one step use screen_steps. Logged with its reason.",
            "inputSchema": screen_schema(
                json!({
                    "text": { "type": "string", "description": "Text to type as-is" },
                    "key": { "type": "string", "description": "Key or combination, e.g. enter, ctrl+c" },
                    "click_x": { "type": "integer", "description": "Click this x (with click_y) to focus the target window before the input" },
                    "click_y": { "type": "integer", "description": "Click this y (with click_x) to focus the target window before the input" }
                }),
                &[]
            )
        }
    ])
}

fn tool_text(text: &str, is_error: bool) -> Value {
    json!({ "content": [ { "type": "text", "text": text } ], "isError": is_error })
}

fn ok_resp(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_resp(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

async fn write_msg<W: AsyncWriteExt + Unpin>(out: &mut W, msg: &Value) -> ResultType<()> {
    let mut line = serde_json::to_string(msg)?;
    line.push('\n');
    out.write_all(line.as_bytes()).await?;
    out.flush().await?;
    Ok(())
}
