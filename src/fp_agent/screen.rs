//! Screen tools: screenshots, mouse and keyboard on the peer's display.
//! The last resort for the agent: clinic screens show patient data, so every
//! call needs a reason and the terminal/files come first.
//!
//! All of them work on one remote-control connection (`open`), which the MCP
//! server keeps for a piece of work: the peer shows its FPRemote panel once per
//! connection, and a person at the computer watching it come up on every click
//! is what this module must not cause (seen 21.12.2026, about 200 one-command
//! connections in an hour).

use std::{path::Path, time::Duration};

use hbb_common::{anyhow::anyhow, bail, rendezvous_proto::ConnType, ResultType};
use base::message_proto::*;

use crate::common::input::{
    MOUSE_BUTTON_LEFT, MOUSE_BUTTON_RIGHT, MOUSE_TYPE_DOWN, MOUSE_TYPE_MOVE, MOUSE_TYPE_UP,
    MOUSE_TYPE_WHEEL,
};

use super::session::{connect_and_login, Session};

/// A new connection raises the peer's FPRemote session window, which can hold
/// the focus for about half a second (Windows runner, 14.10.2026; releases
/// before fp-v1.5.0-3). The first click or key of a connection waits this out.
const FOCUS_SETTLE: Duration = Duration::from_millis(1500);
const BETWEEN_EVENTS: Duration = Duration::from_millis(50);
/// A click has to focus its window before the next key goes to it.
const AFTER_CLICK: Duration = Duration::from_millis(300);
const AFTER_KEYS: Duration = Duration::from_millis(100);
/// The peer's programs redraw before the screenshot that follows input.
const BEFORE_SHOT: Duration = Duration::from_millis(500);
/// A one-command connection (CLI) closes only after the peer applied the input.
const BEFORE_CLOSE: Duration = Duration::from_millis(500);

/// Screen tools see and touch whatever is on the clinic screen, patient data
/// included, so every call must say why the terminal and files are not enough.
/// The reason is in the arguments and so in the audit log.
pub fn check_reason(reason: &str) -> ResultType<()> {
    if reason.trim().chars().count() < 10 {
        bail!("reason is required: say why the terminal or files cannot do this (it is written to the audit log)");
    }
    Ok(())
}

/// Open the remote-control connection the screen tools work on. At login the
/// peer starts capturing its screen and sending it as video for as long as
/// the connection is subscribed to a display; the agent never reads video, so
/// the subscription is dropped at once and taken again only around a
/// screenshot. An open connection then costs the peer nothing but its panel.
pub async fn open(key: &str, token: &str, id: &str, password: &str) -> ResultType<Session> {
    let mut session = connect_and_login(key, token, id, password, ConnType::DEFAULT_CONN).await?;
    capture(&mut session, &[]).await?;
    Ok(session)
}

/// Subscribe this connection to exactly these displays' video; none stops the
/// peer's capture (unless someone else is watching the same display).
async fn capture(session: &mut Session, displays: &[i32]) -> ResultType<()> {
    let mut misc = Misc::new();
    misc.set_capture_displays(CaptureDisplays {
        set: displays.to_vec(),
        ..Default::default()
    });
    let mut msg = Message::new();
    msg.set_misc(misc);
    session.send(msg).await
}

/// A rectangle of a display, in that display's pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// A screenshot: the whole display, or the region asked for.
pub struct Shot {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Where the image's top-left pixel is on the display.
    pub left: u32,
    pub top: u32,
    pub display_width: u32,
    pub display_height: u32,
}

impl Shot {
    pub fn save(&self, out: &Path) -> ResultType<()> {
        if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(out, &self.png)?;
        Ok(())
    }

    /// What the image shows and how its pixels map to mouse coordinates.
    pub fn describe(&self, display: i32, id: &str) -> String {
        if (self.width, self.height) == (self.display_width, self.display_height) {
            format!(
                "display {display} of {id}: {}x{} pixels; mouse x/y are pixels in this image",
                self.width, self.height
            )
        } else {
            format!(
                "region {},{} {}x{} of display {display} of {id} ({}x{} pixels); for the mouse add {} to x and {} to y of a point in this image",
                self.left, self.top, self.width, self.height, self.display_width, self.display_height, self.left,
                self.top
            )
        }
    }
}

/// Peers on 24-bit X displays (Xvfb, verified 13.10.2026) and capture paths that
/// leave the padding byte of each pixel at 0 encode RGBA as-is, so the PNG is
/// fully transparent and every viewer, the model included, sees a blank image.
/// A screen is opaque: decode, drop the alpha channel and re-encode as RGB
/// (also a smaller image for the model), cut to `region` when one is given.
fn shot_from(png: &[u8], region: Option<Region>) -> ResultType<Shot> {
    let rgb = image::load_from_memory_with_format(png, image::ImageFormat::Png)?.to_rgb8();
    let (display_width, display_height) = rgb.dimensions();
    let (rgb, left, top) = match region {
        None => (rgb, 0, 0),
        Some(r) => {
            let inside = r.width > 0
                && r.height > 0
                && r.x.checked_add(r.width).is_some_and(|right| right <= display_width)
                && r.y.checked_add(r.height).is_some_and(|bottom| bottom <= display_height);
            if !inside {
                bail!(
                    "region {},{} {}x{} is not inside the {display_width}x{display_height} display",
                    r.x, r.y, r.width, r.height
                );
            }
            (image::imageops::crop_imm(&rgb, r.x, r.y, r.width, r.height).to_image(), r.x, r.y)
        }
    };
    let (width, height) = rgb.dimensions();
    let mut out = std::io::Cursor::new(Vec::new());
    rgb.write_to(&mut out, image::ImageOutputFormat::Png)?;
    Ok(Shot {
        png: out.into_inner(),
        width,
        height,
        left,
        top,
        display_width,
        display_height,
    })
}

/// Take one screenshot of `display` (0 = primary) on an open screen
/// connection. The peer captures the frame and encodes it as PNG itself, in its
/// video loop, so the connection is subscribed to the display for that long;
/// the video frames that arrive meanwhile are dropped unread.
pub async fn screenshot_on(
    session: &mut Session,
    id: &str,
    display: i32,
    region: Option<Region>,
) -> ResultType<Shot> {
    display_origin(session, display)?;
    // Its own sid, so a late answer to an earlier request is not taken for this one.
    let sid = format!("fpremote-agent-{}", session.next_id());
    capture(session, &[display]).await?;
    let mut req = ScreenshotRequest::new();
    req.display = display;
    req.sid = sid.clone();
    let mut msg = Message::new();
    msg.set_screenshot_request(req);
    session.send(msg).await?;

    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let answer = loop {
        match session.next_message_until(deadline).await? {
            None => break Err(anyhow!("no screenshot from {id} within 30s")),
            Some(Message {
                union: Some(message::Union::ScreenshotResponse(r)),
                ..
            }) if r.sid == sid => break Ok(r),
            Some(_) => {}
        }
    };
    capture(session, &[]).await?;
    let answer = answer?;
    if !answer.msg.is_empty() {
        bail!("screenshot on {id}: {}", answer.msg);
    }
    shot_from(&answer.data, region).map_err(|e| anyhow!("screenshot on {id}: {e}"))
}

/// What the mouse should do. Coordinates are pixels in the display's own
/// screenshot (top-left = 0,0).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MouseAction {
    Move,
    Click,
    DoubleClick,
    RightClick,
    /// Wheel by `dy` notches (positive = up/away from the user).
    Scroll(i32),
}

impl MouseAction {
    pub fn parse(name: &str, dy: i32) -> ResultType<Self> {
        Ok(match name {
            "move" => Self::Move,
            "click" => Self::Click,
            "double_click" => Self::DoubleClick,
            "right_click" => Self::RightClick,
            "scroll" => {
                if dy == 0 {
                    bail!("scroll needs a non-zero dy");
                }
                Self::Scroll(dy)
            }
            other => bail!(
                "unknown mouse action {other}; use move, click, double_click, right_click or scroll"
            ),
        })
    }

    fn clicks(self) -> bool {
        matches!(self, Self::Click | Self::DoubleClick | Self::RightClick)
    }
}

fn mouse_msg(mask: i32, x: i32, y: i32) -> Message {
    let mut msg = Message::new();
    msg.set_mouse_event(MouseEvent {
        mask,
        x,
        y,
        ..Default::default()
    });
    msg
}

/// The display's origin in the peer's virtual desktop, from its PeerInfo.
fn display_origin(session: &Session, display: i32) -> ResultType<(i32, i32)> {
    let displays = session.displays();
    let Some(d) = usize::try_from(display).ok().and_then(|n| displays.get(n)) else {
        bail!("display {display} does not exist (the peer has {})", displays.len());
    };
    Ok((d.x, d.y))
}

/// The first click or key of a connection waits until the peer's session
/// window has had its moment with the focus.
async fn settle(session: &mut Session) -> ResultType<()> {
    let left = FOCUS_SETTLE.saturating_sub(session.opened.elapsed());
    if left.is_zero() {
        return Ok(());
    }
    session.pause(left).await
}

async fn mouse_on(
    session: &mut Session,
    display: i32,
    action: MouseAction,
    x: i32,
    y: i32,
) -> ResultType<()> {
    let (ox, oy) = display_origin(session, display)?;
    let (ax, ay) = (ox + x, oy + y);
    if action.clicks() {
        settle(session).await?;
    }

    let mut msgs = vec![mouse_msg(MOUSE_TYPE_MOVE, ax, ay)];
    let click = |button: i32, msgs: &mut Vec<Message>| {
        msgs.push(mouse_msg((button << 3) | MOUSE_TYPE_DOWN, ax, ay));
        msgs.push(mouse_msg((button << 3) | MOUSE_TYPE_UP, ax, ay));
    };
    match action {
        MouseAction::Move => {}
        MouseAction::Click => click(MOUSE_BUTTON_LEFT, &mut msgs),
        MouseAction::DoubleClick => {
            click(MOUSE_BUTTON_LEFT, &mut msgs);
            click(MOUSE_BUTTON_LEFT, &mut msgs);
        }
        MouseAction::RightClick => click(MOUSE_BUTTON_RIGHT, &mut msgs),
        MouseAction::Scroll(dy) => msgs.push(mouse_msg(MOUSE_TYPE_WHEEL, 0, dy)),
    }
    for m in msgs {
        session.send(m).await?;
        session.pause(BETWEEN_EVENTS).await?;
    }
    if action.clicks() {
        session.clicked = true;
    }
    Ok(())
}

fn control_key(name: &str) -> Option<ControlKey> {
    Some(match name {
        "enter" | "return" => ControlKey::Return,
        "tab" => ControlKey::Tab,
        "esc" | "escape" => ControlKey::Escape,
        "backspace" => ControlKey::Backspace,
        "delete" | "del" => ControlKey::Delete,
        "insert" => ControlKey::Insert,
        "space" => ControlKey::Space,
        "up" => ControlKey::UpArrow,
        "down" => ControlKey::DownArrow,
        "left" => ControlKey::LeftArrow,
        "right" => ControlKey::RightArrow,
        "home" => ControlKey::Home,
        "end" => ControlKey::End,
        "pageup" => ControlKey::PageUp,
        "pagedown" => ControlKey::PageDown,
        "f1" => ControlKey::F1,
        "f2" => ControlKey::F2,
        "f3" => ControlKey::F3,
        "f4" => ControlKey::F4,
        "f5" => ControlKey::F5,
        "f6" => ControlKey::F6,
        "f7" => ControlKey::F7,
        "f8" => ControlKey::F8,
        "f9" => ControlKey::F9,
        "f10" => ControlKey::F10,
        "f11" => ControlKey::F11,
        "f12" => ControlKey::F12,
        "ctrl+alt+del" | "ctrl+alt+delete" => ControlKey::CtrlAltDel,
        _ => return None,
    })
}

fn modifier(name: &str) -> Option<ControlKey> {
    Some(match name {
        "ctrl" | "control" => ControlKey::Control,
        "alt" => ControlKey::Alt,
        "shift" => ControlKey::Shift,
        "meta" | "win" | "super" | "cmd" => ControlKey::Meta,
        _ => return None,
    })
}

/// Build the key event for a key name or combination such as `enter`, `f5`,
/// `ctrl+c`, `alt+f4`, `ctrl+shift+esc`.
fn key_event(combo: &str) -> ResultType<KeyEvent> {
    let lower = combo.trim().to_lowercase();
    let mut evt = KeyEvent {
        press: true,
        mode: KeyboardMode::Legacy.into(),
        ..Default::default()
    };
    if let Some(ck) = control_key(&lower) {
        evt.set_control_key(ck);
        return Ok(evt);
    }
    let parts: Vec<&str> = lower.split('+').map(str::trim).collect();
    let (last, mods) = parts.split_last().ok_or_else(|| anyhow!("empty key"))?;
    for m in mods {
        let Some(mk) = modifier(m) else {
            bail!("unknown modifier {m} in {combo}; use ctrl, alt, shift or meta");
        };
        evt.modifiers.push(mk.into());
    }
    if let Some(ck) = control_key(last) {
        evt.set_control_key(ck);
    } else {
        let mut chars = last.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => evt.set_chr(c as u32),
            _ => bail!("unknown key {last} in {combo}"),
        }
    }
    Ok(evt)
}

/// Keyboard input ready to send: text typed as-is, or one key/combination.
pub struct Keys {
    event: KeyEvent,
    /// ctrl+alt+del is handled by the peer's service itself, whatever has the focus.
    needs_focus: bool,
}

impl Keys {
    pub fn text(text: &str) -> ResultType<Self> {
        if text.is_empty() {
            bail!("nothing to type");
        }
        let mut event = KeyEvent {
            press: true,
            mode: KeyboardMode::Legacy.into(),
            ..Default::default()
        };
        event.set_seq(text.to_owned());
        Ok(Self {
            event,
            needs_focus: true,
        })
    }

    pub fn press(combo: &str) -> ResultType<Self> {
        Ok(Self {
            event: key_event(combo)?,
            needs_focus: control_key(&combo.trim().to_lowercase()) != Some(ControlKey::CtrlAltDel),
        })
    }
}

/// Keys go to whatever window has the focus on the peer. A new connection
/// raises the peer's FPRemote session window, and a key sent then lands in
/// that window, not the user's program, which is why Windows keyboard did
/// nothing at first (14.10.2026). The window takes the focus only when the
/// connection opens, so once a click has gone out on this connection the focus
/// is where the agent (or the person at the computer) last put it, and keys
/// need no click of their own. Until then a key on Windows is refused instead
/// of reported as sent.
async fn keyboard_on(session: &mut Session, keys: &Keys) -> ResultType<()> {
    if keys.needs_focus && !session.clicked && session.platform() == "Windows" {
        bail!(
            "on Windows the FPRemote session window can take the focus when the agent connects, so the first \
             input of a connection needs a window to go to: click a point on it first (MCP: the mouse tool, a \
             click step, or click_x and click_y; CLI: --click <x,y>), found on a screenshot. Input after that \
             click goes to the window that has the focus"
        );
    }
    settle(session).await?;
    let mut msg = Message::new();
    msg.set_key_event(keys.event.clone());
    session.send(msg).await
}

/// One thing to do on the peer's screen.
pub enum Step {
    Mouse(MouseAction, i32, i32),
    /// The same input this many times in a row (e.g. `down` five times).
    Keys(Keys, u32),
    /// Give the peer's program time, e.g. to open a window.
    Wait(Duration),
}

/// Do `steps` in order on an open screen connection, then take a screenshot of
/// `display` (cut to `region`) if `shot`. Mouse coordinates are on `display`.
/// A failed step stops the rest and says how far it got.
pub async fn work_on(
    session: &mut Session,
    id: &str,
    display: i32,
    steps: &[Step],
    shot: bool,
    region: Option<Region>,
) -> ResultType<Option<Shot>> {
    for (done, step) in steps.iter().enumerate() {
        let result = match step {
            Step::Mouse(action, x, y) => match mouse_on(session, display, *action, *x, *y).await {
                Ok(()) if action.clicks() => session.pause(AFTER_CLICK).await,
                other => other,
            },
            Step::Keys(keys, times) => {
                let mut result = Ok(());
                for _ in 0..*times {
                    result = keyboard_on(session, keys).await;
                    if result.is_err() {
                        break;
                    }
                    session.pause(AFTER_KEYS).await?;
                }
                result
            }
            Step::Wait(time) => session.pause(*time).await,
        };
        if let Err(e) = result {
            bail!("step {} of {} failed, {done} done before it: {e}", done + 1, steps.len());
        }
    }
    if !shot {
        return Ok(None);
    }
    if !steps.is_empty() {
        session.pause(BEFORE_SHOT).await?;
    }
    Ok(Some(screenshot_on(session, id, display, region).await?))
}

/// `work_on` over a connection of its own, for one CLI command.
pub async fn work(
    key: &str,
    token: &str,
    id: &str,
    password: &str,
    display: i32,
    steps: &[Step],
    shot: bool,
) -> ResultType<Option<Shot>> {
    let mut session = open(key, token, id, password).await?;
    let shot = work_on(&mut session, id, display, steps, shot, None).await?;
    if !steps.is_empty() {
        session.pause(BEFORE_CLOSE).await?;
    }
    Ok(shot)
}
