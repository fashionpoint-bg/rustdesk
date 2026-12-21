//! FPRemote agent: a headless RustDesk client that lets an AI agent serve
//! clinic computers over an MCP server. See docs/agent.md in the fp-remote
//! repo for the design. Built only with the `fp-agent` feature.

mod config;
mod files;
mod mcp;
mod pro;
mod screen;
mod session;
mod terminal;
mod tunnel;

use std::path::Path;

use hbb_common::{anyhow::anyhow, bail, ResultType};

use config::AgentConfig;
use pro::ProSession;

const USAGE: &str = "\
fpremote-agent — FPRemote client for AI agents

USAGE:
    fpremote-agent <COMMAND>

COMMANDS:
    login                               Log in to the Pro server and report the session
    devices                             List the clinic computers this account can reach
    terminal <id> -- <cmd>              Run a shell command on a peer and print its output
    ls <id> <remote-dir>                List a directory on a peer
    download <id> <remote-file> <local> Copy a file from a peer to this machine
    upload <id> <local> <remote-file>   Copy a file from this machine to a peer (overwrites)
    mkdir <id> <remote-dir>             Create a directory on a peer
    rm <id> <remote-file>               Remove a file on a peer
    rmdir <id> <remote-dir>             Remove an empty directory on a peer
    tunnel <id> <local-port> <remote-host> <remote-port>
                                        Forward localhost:<local-port> to <remote-host>:<remote-port> as seen from the peer
    screenshot <id> <out.png>           Save a screenshot of the peer's display (last resort: shows patient data)
    mouse <id> <action> <x> <y>         move | click | double_click | right_click | scroll (with --dy N)
    key <id> <key>                      Press a key or combination: enter, esc, f5, ctrl+c, alt+f4, ...
    type <id> -- <text>                 Type text on the peer (--click <x,y> to focus a window first)
    mcp                                 Run the MCP server over stdio (for AI agents)
    help                                Show this help

OPTIONS (peer commands):
    --password <pw>    Connect password for the peer (else taken from the shared address book)
    --display <n>      Display for screenshot/mouse (0 = primary)
    --click <x,y>      key/type only: click this point first so the key goes to the window there
                       (required on Windows, except for ctrl+alt+del)
    --dy <n>           Wheel notches for mouse scroll (positive = up)

MORE THAN ONE COMMAND ON A COMPUTER:
    Each command above opens its own connection, and the computer shows its FPRemote panel every time.
    For a series of steps use the MCP server (fpremote-agent mcp): it keeps one connection per computer,
    and its screen_steps tool does several mouse and keyboard steps and a screenshot in one call.
    Do not drive a screen with these commands from a shell loop or a script.
";

const SERIES_NOTE: &str = "note: this command opens its own connection, so the computer shows its FPRemote panel \
                           again for every command; for a series of steps use the MCP tools (screen_steps)";

/// Entry point called by the thin binary. Runs one command to completion.
pub fn main() {
    // Before anything touches config or logs, so both live under the agent's
    // own name and never mix with a RustDesk install on the same machine.
    *hbb_common::config::APP_NAME.write().unwrap() = config::APP_NAME.to_owned();
    hbb_common::init_log(false, "fpremote-agent");
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().map(String::as_str).unwrap_or("help");

    let runtime = match hbb_common::tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cannot start runtime: {}", e);
            std::process::exit(1);
        }
    };
    let result = runtime.block_on(run(command));
    if let Err(e) = result {
        eprintln!("error: {}", e);
        std::process::exit(1);
    }
}

async fn run(command: &str) -> ResultType<()> {
    match command {
        "login" => {
            let (cfg, session) = connect().await?;
            println!(
                "logged in as {} on {}; access token acquired ({} chars)",
                cfg.username,
                cfg.api,
                session.token.len()
            );
            session.logout().await?;
            Ok(())
        }
        "devices" => {
            let (_cfg, session) = connect().await?;
            let devices = session.devices().await?;
            println!("{} device(s):", devices.len());
            for d in &devices {
                let name = if d.alias.is_empty() { &d.id } else { &d.alias };
                println!(
                    "  {}\t{}\t{}\t{}\t{}",
                    d.id, name, d.device_group_name, d.platform, d.hostname
                );
            }
            session.logout().await?;
            Ok(())
        }
        "terminal" => run_terminal().await,
        "ls" => run_ls().await,
        "download" => run_download().await,
        "upload" => run_upload().await,
        "mkdir" => run_mkdir().await,
        "rm" => run_remove(false).await,
        "rmdir" => run_remove(true).await,
        "tunnel" => run_tunnel().await,
        "screenshot" => run_screenshot().await,
        "mouse" => run_mouse().await,
        "key" => run_keyboard(false).await,
        "type" => run_keyboard(true).await,
        "mcp" => mcp::serve().await,
        "help" | "--help" | "-h" => {
            print!("{}", USAGE);
            Ok(())
        }
        other => {
            eprintln!("unknown command: {}\n\n{}", other, USAGE);
            std::process::exit(2);
        }
    }
}

async fn connect() -> ResultType<(AgentConfig, ProSession)> {
    let cfg = AgentConfig::load()?;
    cfg.bootstrap();
    let session = ProSession::login(&cfg).await?;
    Ok((cfg, session))
}

/// Peer-command arguments: the peer id, an optional `--password`, and the
/// remaining positional arguments (everything after `--` is kept verbatim).
struct PeerArgs {
    id: String,
    password: String,
    rest: Vec<String>,
}

fn peer_args(usage: &str) -> ResultType<PeerArgs> {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let id = args
        .first()
        .filter(|s| !s.starts_with('-'))
        .cloned()
        .ok_or_else(|| anyhow!("usage: {usage}"))?;
    let mut password = String::new();
    let mut rest = Vec::new();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--password" => {
                password = args.get(i + 1).cloned().unwrap_or_default();
                i += 2;
            }
            "--" => {
                rest.extend_from_slice(&args[i + 1..]);
                break;
            }
            other => {
                rest.push(other.to_owned());
                i += 1;
            }
        }
    }
    Ok(PeerArgs { id, password, rest })
}

/// Use the given password, else the peer's stored one in a shared address book.
async fn resolve_password(session: &ProSession, id: &str, password: String) -> String {
    if !password.is_empty() {
        return password;
    }
    session
        .devices()
        .await
        .ok()
        .and_then(|devices| {
            devices
                .into_iter()
                .find(|d| d.id == id && !d.password.is_empty())
                .map(|d| d.password)
        })
        .unwrap_or_default()
}

async fn run_terminal() -> ResultType<()> {
    let a = peer_args("fpremote-agent terminal <id> [--password <pw>] -- <command>")?;
    if a.rest.is_empty() {
        bail!("no command given; use: terminal <id> --password <pw> -- <command>");
    }
    let command = a.rest.join(" ");
    let (cfg, session) = connect().await?;
    let password = resolve_password(&session, &a.id, a.password).await;
    let run = terminal::run_command(&cfg.key, &session.token, &a.id, &password, &command).await;
    session.logout().await.ok();
    let run = run?;
    print!("{}", run.output);
    if !run.output.ends_with('\n') {
        println!();
    }
    eprintln!("[{} exit {}]", run.platform, run.exit_code);
    std::process::exit(if run.exit_code == 0 { 0 } else { 1 });
}

async fn run_ls() -> ResultType<()> {
    let a = peer_args("fpremote-agent ls <id> <remote-dir> [--password <pw>]")?;
    let path = a.rest.first().cloned().ok_or_else(|| anyhow!("missing <remote-dir>"))?;
    let (cfg, session) = connect().await?;
    let password = resolve_password(&session, &a.id, a.password).await;
    let entries = files::list(&cfg.key, &session.token, &a.id, &password, &path, false).await;
    session.logout().await.ok();
    for e in entries? {
        println!(
            "{}\t{}\t{}\t{}",
            if e.is_dir { "d" } else { "-" },
            e.size,
            e.modified,
            e.name
        );
    }
    Ok(())
}

async fn run_tunnel() -> ResultType<()> {
    let a = peer_args(
        "fpremote-agent tunnel <id> <local-port> <remote-host> <remote-port> [--password <pw>]",
    )?;
    let (local_port, remote_host, remote_port) = match a.rest.as_slice() {
        [l, h, r, ..] => (
            l.parse::<i32>().map_err(|_| anyhow!("bad <local-port>: {l}"))?,
            h.clone(),
            r.parse::<i32>().map_err(|_| anyhow!("bad <remote-port>: {r}"))?,
        ),
        _ => bail!("need <local-port> <remote-host> <remote-port>"),
    };
    if !(1..=65535).contains(&local_port) || !(1..=65535).contains(&remote_port) {
        bail!("ports must be 1-65535");
    }
    let (cfg, session) = connect().await?;
    let password = resolve_password(&session, &a.id, a.password).await;
    let result = tunnel::run(
        &cfg.key,
        &session.token,
        &a.id,
        &password,
        local_port,
        &remote_host,
        remote_port,
    )
    .await;
    session.logout().await.ok();
    result
}

async fn run_download() -> ResultType<()> {
    let a = peer_args("fpremote-agent download <id> <remote-file> <local> [--password <pw>]")?;
    let (remote, local) = match a.rest.as_slice() {
        [r, l, ..] => (r.clone(), l.clone()),
        _ => bail!("need <remote-file> and <local>"),
    };
    let (cfg, session) = connect().await?;
    let password = resolve_password(&session, &a.id, a.password).await;
    let n = files::download(
        &cfg.key,
        &session.token,
        &a.id,
        &password,
        &remote,
        Path::new(&local),
    )
    .await;
    session.logout().await.ok();
    println!("downloaded {} bytes to {}", n?, local);
    Ok(())
}

/// Remove `--<name> <value>` from positional args and parse the value.
fn take_int_flag(rest: &mut Vec<String>, name: &str) -> ResultType<Option<i32>> {
    let Some(i) = rest.iter().position(|a| a == name) else {
        return Ok(None);
    };
    let value = rest.get(i + 1).cloned().ok_or_else(|| anyhow!("{name} needs a value"))?;
    rest.drain(i..=i + 1);
    Ok(Some(value.parse::<i32>().map_err(|_| anyhow!("bad {name}: {value}"))?))
}
fn take_point_flag(rest: &mut Vec<String>, name: &str) -> ResultType<Option<(i32, i32)>> {
    let Some(i) = rest.iter().position(|a| a == name) else {
        return Ok(None);
    };
    let value = rest.get(i + 1).cloned().ok_or_else(|| anyhow!("{name} needs <x,y>"))?;
    rest.drain(i..=i + 1);
    let (x, y) = value
        .split_once(',')
        .ok_or_else(|| anyhow!("bad {name}: {value}, want <x,y>"))?;
    Ok(Some((
        x.trim().parse::<i32>().map_err(|_| anyhow!("bad {name} x: {x}"))?,
        y.trim().parse::<i32>().map_err(|_| anyhow!("bad {name} y: {y}"))?,
    )))
}

/// One screen command over a connection of its own, recorded in the audit log
/// like the MCP screen tools (password redacted).
async fn run_screen(
    command: &str,
    a: PeerArgs,
    display: i32,
    steps: Vec<screen::Step>,
    shot: bool,
) -> ResultType<Option<screen::Shot>> {
    eprintln!("{SERIES_NOTE}");
    let mut args: Vec<String> = std::env::args().skip(3).collect();
    if let Some(password) = args.iter().position(|arg| arg == "--password").and_then(|i| args.get_mut(i + 1)) {
        *password = "***".to_owned();
    }
    AgentConfig::append_audit(
        &serde_json::json!({
            "ts": hbb_common::get_time(),
            "tool": format!("cli {command}"),
            "device_id": a.id,
            "args": args,
        })
        .to_string(),
    );
    let (cfg, session) = connect().await?;
    let password = resolve_password(&session, &a.id, a.password).await;
    let done = screen::work(&cfg.key, &session.token, &a.id, &password, display, &steps, shot).await;
    session.logout().await.ok();
    done
}

async fn run_screenshot() -> ResultType<()> {
    let mut a = peer_args("fpremote-agent screenshot <id> <out.png> [--display <n>] [--password <pw>]")?;
    let display = take_int_flag(&mut a.rest, "--display")?.unwrap_or(0);
    let out = a.rest.first().cloned().ok_or_else(|| anyhow!("missing <out.png>"))?;
    let shot = run_screen("screenshot", a, display, Vec::new(), true)
        .await?
        .ok_or_else(|| anyhow!("no screenshot was taken"))?;
    shot.save(Path::new(&out))?;
    println!("saved {}x{} screenshot ({} bytes) to {}", shot.width, shot.height, shot.png.len(), out);
    Ok(())
}

async fn run_mouse() -> ResultType<()> {
    let mut a = peer_args(
        "fpremote-agent mouse <id> <move|click|double_click|right_click|scroll> <x> <y> [--dy <n>] [--display <n>]",
    )?;
    let display = take_int_flag(&mut a.rest, "--display")?.unwrap_or(0);
    let dy = take_int_flag(&mut a.rest, "--dy")?.unwrap_or(0);
    let (action, x, y) = match a.rest.as_slice() {
        [act, x, y, ..] => (
            screen::MouseAction::parse(act, dy)?,
            x.parse::<i32>().map_err(|_| anyhow!("bad <x>: {x}"))?,
            y.parse::<i32>().map_err(|_| anyhow!("bad <y>: {y}"))?,
        ),
        _ => bail!("need <action> <x> <y>"),
    };
    run_screen("mouse", a, display, vec![screen::Step::Mouse(action, x, y)], false).await?;
    println!("mouse {:?} at {x},{y} on display {display}", action);
    Ok(())
}

async fn run_keyboard(typing: bool) -> ResultType<()> {
    let mut a = peer_args(if typing {
        "fpremote-agent type <id> [--click <x,y>] [--display <n>] -- <text>"
    } else {
        "fpremote-agent key <id> [--click <x,y>] [--display <n>] <key>"
    })?;
    let display = take_int_flag(&mut a.rest, "--display")?.unwrap_or(0);
    let focus = take_point_flag(&mut a.rest, "--click")?;
    let what = a.rest.join(" ");
    if what.is_empty() {
        bail!("nothing to send");
    }
    let keys = if typing {
        screen::Keys::text(&what)?
    } else {
        screen::Keys::press(&what)?
    };
    let mut steps = Vec::new();
    if let Some((x, y)) = focus {
        steps.push(screen::Step::Mouse(screen::MouseAction::Click, x, y));
    }
    steps.push(screen::Step::Keys(keys, 1));
    run_screen(if typing { "type" } else { "key" }, a, display, steps, false).await?;
    let where_ = focus.map_or(String::new(), |(x, y)| format!(" (clicked {x},{y} first)"));
    println!("{} sent{where_}", if typing { "text" } else { "key" });
    Ok(())
}

async fn run_upload() -> ResultType<()> {
    let a = peer_args("fpremote-agent upload <id> <local> <remote-file> [--password <pw>]")?;
    let (local, remote) = match a.rest.as_slice() {
        [l, r, ..] => (l.clone(), r.clone()),
        _ => bail!("need <local> and <remote-file>"),
    };
    let (cfg, session) = connect().await?;
    let password = resolve_password(&session, &a.id, a.password).await;
    let n = files::upload(&cfg.key, &session.token, &a.id, &password, Path::new(&local), &remote).await;
    session.logout().await.ok();
    println!("uploaded {} bytes to {}", n?, remote);
    Ok(())
}

async fn run_mkdir() -> ResultType<()> {
    let a = peer_args("fpremote-agent mkdir <id> <remote-dir> [--password <pw>]")?;
    let path = a.rest.first().cloned().ok_or_else(|| anyhow!("missing <remote-dir>"))?;
    let (cfg, session) = connect().await?;
    let password = resolve_password(&session, &a.id, a.password).await;
    let r = files::mkdir(&cfg.key, &session.token, &a.id, &password, &path).await;
    session.logout().await.ok();
    r?;
    println!("created {path}");
    Ok(())
}

async fn run_remove(is_dir: bool) -> ResultType<()> {
    let a = peer_args(if is_dir {
        "fpremote-agent rmdir <id> <remote-dir> [--password <pw>]"
    } else {
        "fpremote-agent rm <id> <remote-file> [--password <pw>]"
    })?;
    let path = a.rest.first().cloned().ok_or_else(|| anyhow!("missing <path>"))?;
    let (cfg, session) = connect().await?;
    let password = resolve_password(&session, &a.id, a.password).await;
    let r = files::remove(&cfg.key, &session.token, &a.id, &password, &path, is_dir).await;
    session.logout().await.ok();
    r?;
    println!("removed {path}");
    Ok(())
}
