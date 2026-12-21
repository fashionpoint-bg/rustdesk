use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, RwLock,
    },
    time::{Duration, Instant},
};

use hbb_common::{
    bail,
    config::{LocalConfig, READ_TIMEOUT},
    log,
    protobuf::Message as _,
    rendezvous_proto::ConnType,
    timeout, ResultType, Stream,
};
use base::message_proto::*;

use crate::client::{
    handle_hash, handle_login_error, handle_login_from_ui, handle_test_delay, hc_connection,
    Client, Data, Interface, LoginConfigHandler,
};

/// Minimal headless [`Interface`] for the agent. It owns the login config
/// handler, buffers any outbound messages the client core produces, and
/// records login state. No UI, no clipboard, no video.
#[derive(Clone)]
pub struct AgentInterface {
    lc: Arc<RwLock<LoginConfigHandler>>,
    outbox: Arc<Mutex<Vec<Message>>>,
    logged_in: Arc<AtomicBool>,
    login_error: Arc<Mutex<Option<String>>>,
    // The core keeps only username/hostname/platform of PeerInfo; screen tools
    // need the display geometry, so keep it here.
    displays: Arc<Mutex<Vec<DisplayInfo>>>,
}

impl AgentInterface {
    pub(crate) fn new(lc: Arc<RwLock<LoginConfigHandler>>) -> Self {
        Self {
            lc,
            outbox: Arc::new(Mutex::new(Vec::new())),
            logged_in: Arc::new(AtomicBool::new(false)),
            login_error: Arc::new(Mutex::new(None)),
            displays: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn take_outbox(&self) -> Vec<Message> {
        std::mem::take(&mut *self.outbox.lock().unwrap())
    }

    fn take_login_error(&self) -> Option<String> {
        self.login_error.lock().unwrap().take()
    }

    fn set_displays(&self, pi: &PeerInfo) {
        *self.displays.lock().unwrap() = pi.displays.clone();
    }
}

/// The agent logs in unattended only: without a password the client core asks
/// the UI for one (or the peer waits for someone to click Accept), and nobody
/// answers. Refuse up front instead of hanging.
pub(crate) fn require_password(id: &str, password: &str) -> ResultType<()> {
    if password.is_empty() {
        bail!(
            "no password for {id}: it is not in a shared address book this account can read, and none was given"
        );
    }
    Ok(())
}

#[async_trait::async_trait]
impl Interface for AgentInterface {
    fn send(&self, data: Data) {
        if let Data::Message(m) = data {
            self.outbox.lock().unwrap().push(m);
        }
    }

    fn msgbox(&self, msgtype: &str, title: &str, text: &str, _link: &str) {
        // Login errors arrive here as well as through handle_login_error.
        if msgtype.contains("error") || msgtype == "re-input-password" || msgtype == "input-password"
        {
            *self.login_error.lock().unwrap() = Some(if text.is_empty() {
                title.to_owned()
            } else {
                format!("{title}: {text}")
            });
        } else {
            log::debug!("msgbox [{msgtype}] {title} {text}");
        }
    }

    fn handle_login_error(&self, err: &str) -> bool {
        *self.login_error.lock().unwrap() = Some(err.to_owned());
        // Non-interactive: never retry, treat every login error as fatal.
        handle_login_error(self.lc.clone(), err, self);
        false
    }

    fn handle_peer_info(&self, pi: PeerInfo) {
        self.set_displays(&pi);
        self.lc.write().unwrap().handle_peer_info(&pi);
        self.logged_in.store(true, Ordering::SeqCst);
    }

    fn set_multiple_windows_session(&self, _sessions: Vec<WindowsSession>) {}

    async fn handle_hash(&self, pass: &str, hash: Hash, peer: &mut Stream) -> bool {
        handle_hash(self.lc.clone(), pass, hash, self, peer).await
    }

    async fn handle_login_from_ui(
        &self,
        os_username: String,
        os_password: String,
        password: String,
        remember: bool,
        peer: &mut Stream,
    ) {
        handle_login_from_ui(self.lc.clone(), os_username, os_password, password, remember, peer)
            .await;
    }

    async fn handle_test_delay(&self, t: TestDelay, peer: &mut Stream) {
        handle_test_delay(t, peer).await;
    }

    fn get_lch(&self) -> Arc<RwLock<LoginConfigHandler>> {
        self.lc.clone()
    }
}

/// A connected, logged-in session with the controlled peer. The caller drives
/// the feature-specific message exchange (terminal, files, …) on `stream`.
pub struct Session {
    pub stream: Stream,
    pub interface: AgentInterface,
    next_id: i32,
    /// When the login finished. A Windows peer's session window can take the
    /// focus for a moment after that (see `screen`).
    pub(super) opened: Instant,
    /// A click has gone out on this connection, so a window the agent chose has
    /// the focus on the peer (see `screen::keyboard_on`).
    pub(super) clicked: bool,
}

impl Session {
    /// A new id for a terminal or a file job on this connection. Ids start at 1
    /// (0 is what the peer puts on messages nobody asked for) and never repeat on
    /// a connection, so when the MCP server reuses one, a late answer to an
    /// earlier call cannot be taken for the current one.
    pub fn next_id(&mut self) -> i32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Read and drop what the peer has sent, answering its keepalives, until it
    /// is quiet for a moment (2 s at most). Keeps an idle connection open: the
    /// peer closes one it hears nothing from for 30 s. Fails if the connection
    /// is gone.
    pub async fn drain(&mut self) -> ResultType<()> {
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            let quiet = (Instant::now() + Duration::from_millis(100)).min(until);
            if self.next_message_until(quiet).await?.is_none() || Instant::now() >= until {
                return Ok(());
            }
        }
    }

    /// Wait `time` on an open connection, answering the peer's keepalives and
    /// dropping what it sends.
    pub async fn pause(&mut self, time: Duration) -> ResultType<()> {
        let until = Instant::now() + time;
        while self.next_message_until(until).await?.is_some() {}
        Ok(())
    }

    /// The peer's platform as reported in its login PeerInfo (e.g. "Linux", "Windows").
    pub fn platform(&self) -> String {
        self.interface.lc.read().unwrap().info.platform.clone()
    }

    /// The peer's displays as it last reported them (remote-control sessions
    /// only): origin and size in the peer's virtual desktop.
    pub fn displays(&self) -> Vec<DisplayInfo> {
        self.interface.displays.lock().unwrap().clone()
    }

    /// Send one protobuf message to the peer.
    pub async fn send(&mut self, msg: Message) -> ResultType<()> {
        self.stream.send(&msg).await
    }

    /// Flush any messages the client core queued through `Interface::send`.
    async fn flush_outbox(&mut self) -> ResultType<()> {
        for m in self.interface.take_outbox() {
            self.stream.send(&m).await?;
        }
        Ok(())
    }

    /// Read the next message from the peer, handling the transport-level
    /// `TestDelay` keepalive transparently and dropping video frames. Returns
    /// `None` when no other message arrives within READ_TIMEOUT in total.
    pub async fn next_message(&mut self) -> ResultType<Option<Message>> {
        self.next_message_until(Instant::now() + Duration::from_millis(READ_TIMEOUT))
            .await
    }

    /// Like `next_message`, but returns `None` at `deadline`. The bound is on
    /// the total wait: an idle peer keeps sending keepalives, so a per-read
    /// timeout never fires and the caller would never get control back (seen
    /// 13.10.2026: a file removal the peer never answered hung the agent).
    pub async fn next_message_until(&mut self, deadline: Instant) -> ResultType<Option<Message>> {
        loop {
            self.flush_outbox().await?;
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            match timeout(left.as_millis() as u64, self.stream.next()).await {
                Err(_) => return Ok(None),
                Ok(Some(Ok(bytes))) => {
                    let msg = Message::parse_from_bytes(&bytes)?;
                    match msg.union {
                        Some(message::Union::TestDelay(t)) => {
                            self.interface.handle_test_delay(t, &mut self.stream).await;
                            continue;
                        }
                        // The agent reads no video, but the peer's capture loop waits
                        // up to 3 s for each frame to be acknowledged before the next
                        // one, and a screenshot is taken in that loop.
                        Some(message::Union::VideoFrame(_)) => {
                            let mut misc = Misc::new();
                            misc.set_video_received(true);
                            let mut ack = Message::new();
                            ack.set_misc(misc);
                            self.stream.send(&ack).await?;
                            continue;
                        }
                        // The peer's displays changed while the connection was open:
                        // mouse coordinates are relative to their origins.
                        Some(message::Union::PeerInfo(ref pi)) if !pi.displays.is_empty() => {
                            self.interface.set_displays(pi);
                        }
                        _ => {}
                    }
                    return Ok(Some(msg));
                }
                Ok(Some(Err(err))) => bail!("connection closed: {err}"),
                Ok(None) => bail!("reset by the peer"),
            }
        }
    }
}

/// The longest a peer may take to answer the login. A configured clinic
/// computer answers in about a second.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(30);

/// Connect to `id` on our server and log in with `password` for `conn_type`,
/// returning the session positioned right after `PeerInfo`.
pub async fn connect_and_login(
    key: &str,
    token: &str,
    id: &str,
    password: &str,
    conn_type: ConnType,
) -> ResultType<Session> {
    require_password(id, password)?;
    // Some client-core reads still look at LocalConfig for the account token.
    if !token.is_empty() {
        LocalConfig::set_option("access_token".to_owned(), token.to_owned());
    }

    let lc = Arc::new(RwLock::new(LoginConfigHandler::default()));
    lc.write().unwrap().initialize(
        id.to_owned(),
        conn_type,
        None,
        false,
        None,
        Some(password.to_owned()),
        None,
    );
    if conn_type == ConnType::DEFAULT_CONN {
        // A remote-control login subscribes the connection to the peer's sound
        // and clipboard unless it says otherwise. The agent reads neither, and a
        // clinic's clipboard is not its business.
        let mut lc = lc.write().unwrap();
        let mut config = lc.load_config();
        config.disable_audio.v = true;
        config.disable_clipboard.v = true;
        lc.save_config(config);
    }
    let interface = AgentInterface::new(lc.clone());

    let ((mut stream, direct, _pk, _kcp, _stream_type), (feedback, rendezvous_server)) =
        Client::start(id, key, token, conn_type, interface.clone()).await?;
    interface.update_direct(Some(direct));
    let _keep_hc = hc_connection(feedback, rendezvous_server, token).await;

    // Bound the whole login, not each read: a peer waiting for someone to
    // click Accept keeps the connection alive with keepalives indefinitely.
    let deadline = Instant::now() + LOGIN_TIMEOUT;
    loop {
        for m in interface.take_outbox() {
            stream.send(&m).await?;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!(
                "no login answer from {id} within {}s (does the computer ask someone to accept the connection?)",
                LOGIN_TIMEOUT.as_secs()
            );
        }
        match timeout(left.as_millis() as u64, stream.next()).await {
            Err(_) => bail!(
                "no login answer from {id} within {}s (does the computer ask someone to accept the connection?)",
                LOGIN_TIMEOUT.as_secs()
            ),
            Ok(Some(Ok(bytes))) => {
                let msg_in = Message::parse_from_bytes(&bytes)?;
                match msg_in.union {
                    Some(message::Union::Hash(hash)) => {
                        interface.handle_hash("", hash, &mut stream).await;
                        // The core reports "Password Required" through msgbox when it
                        // would wait for UI input; nothing will answer it here.
                        if let Some(err) = interface.take_login_error() {
                            bail!("login to {id} failed: {err}");
                        }
                    }
                    Some(message::Union::LoginResponse(lr)) => match lr.union {
                        Some(login_response::Union::Error(err)) => {
                            interface.handle_login_error(&err);
                            bail!("login to {id} failed: {err}");
                        }
                        Some(login_response::Union::PeerInfo(pi)) => {
                            interface.handle_peer_info(pi);
                            return Ok(Session {
                                stream,
                                interface,
                                next_id: 1,
                                opened: Instant::now(),
                                clicked: false,
                            });
                        }
                        _ => {}
                    },
                    Some(message::Union::TestDelay(t)) => {
                        interface.handle_test_delay(t, &mut stream).await;
                    }
                    _ => {}
                }
            }
            Ok(Some(Err(err))) => bail!("connection to {id} closed: {err}"),
            Ok(None) => bail!("connection to {id} reset by the peer"),
        }
    }
}
