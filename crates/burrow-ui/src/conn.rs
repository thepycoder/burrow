//! Native WebSocket connection to burrowd. One thread blocks reading the
//! socket, another blocks on the outbox and writes, so an idle connection
//! wakes nothing. Reconnects with backoff; every (re)connect starts with a
//! Snapshot.
//!
//! What a connection brings is handled only once every frame queued before
//! it came up has gone out on it, so a connection's first message (its
//! Snapshot) says those frames went out on that connection (dictation relies
//! on it). Its messages are read meanwhile, and held. A frame whose
//! connection breaks while it goes out is sent again on the next one (once):
//! the daemon never got all of it.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Duration;

use burrow_protocol::ServerMsg;
use burrow_ui::State;
use rune::AppHandle;
use tungstenite::Message;
use tungstenite::protocol::{Role, WebSocket};

pub fn token_from_config() -> Option<String> {
    let dir = burrow_ui::uploads::data_dir()?;
    let raw = std::fs::read_to_string(dir.join("config.toml")).ok()?;
    raw.lines()
        .find_map(|l| l.trim().strip_prefix("token"))
        .and_then(|rest| rest.split('"').nth(1))
        .map(str::to_string)
}

pub fn spawn(addr: String, token: String, app: AppHandle<State>) {
    let (outbox, queue) = outbox();
    app.update(move |s, _| {
        s.attach(Box::new(move |f| outbox.send(f)));
    });
    let updates = app.clone();
    let front = app.clone();
    start(
        addr,
        token,
        queue,
        move |msg| {
            let front = front.clone();
            updates.update_if(move |s, tx| {
                let changed = s.apply(&msg, tx);
                // An intent for this window (REVIEW-SPEC §7).
                if std::mem::take(&mut s.raise) {
                    front.focus();
                }
                changed
            })
        },
        move |why, unheard| {
            app.update(move |s, _| {
                if unheard {
                    s.answers_lost();
                }
                s.disconnected();
                if let Some(why) = why {
                    s.status = why;
                }
            });
        },
    );
}

/// The socket of one connection, shared by its reader and its writer.
struct Socket {
    tcp: TcpStream,
    /// Held while a whole frame goes out, so the writer's messages and the
    /// reader's automatic replies (pongs, close) never interleave.
    writing: Mutex<()>,
}

/// A side's handle on the socket for tungstenite: reads go straight to the
/// socket, writes collect here and go out whole on `flush`, which
/// tungstenite calls after every frame.
struct Half {
    socket: Arc<Socket>,
    out: Vec<u8>,
}

impl Half {
    fn new(socket: &Arc<Socket>) -> Self {
        Half {
            socket: socket.clone(),
            out: Vec::new(),
        }
    }
}

impl Read for Half {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&self.socket.tcp).read(buf)
    }
}

impl Write for Half {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.out.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let _whole = self
            .socket
            .writing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let sent = (&self.socket.tcp).write_all(&self.out);
        self.out.clear();
        // An upload can be megabytes: don't keep that much around.
        self.out.shrink_to(64 * 1024);
        sent
    }
}

/// Frames for the daemon. They go out in order, on whichever connection is
/// up; those queued while none is wait for the next.
struct Outbox {
    tx: mpsc::Sender<String>,
    queued: Arc<AtomicU64>,
}

impl Outbox {
    fn send(&self, frame: String) -> Result<(), String> {
        self.queued.fetch_add(1, Ordering::SeqCst);
        self.tx.send(frame).map_err(|e| {
            self.queued.fetch_sub(1, Ordering::SeqCst);
            e.0
        })
    }
}

/// The writer's end of an [`Outbox`].
struct Queue {
    rx: mpsc::Receiver<String>,
    /// Frames ever queued.
    queued: Arc<AtomicU64>,
}

fn outbox() -> (Outbox, Queue) {
    let (tx, rx) = mpsc::channel();
    let queued = Arc::new(AtomicU64::new(0));
    (
        Outbox {
            tx,
            queued: queued.clone(),
        },
        Queue { rx, queued },
    )
}

/// The writer's side of the current connection, shared by both threads.
#[derive(Default)]
struct Link {
    wire: Mutex<Wire>,
    /// Signalled when a connection comes up.
    up: Condvar,
}

#[derive(Default)]
struct Wire {
    /// The writing side of the current connection, or None between connections.
    ws: Option<WebSocket<Half>>,
    /// Frames the writer took from the outbox and is done with: each went
    /// out on a connection, or was given up.
    taken: u64,
    /// Frames queued before the current connection came up.
    due: u64,
    /// The current connection carried some of those.
    carried: bool,
    /// A frame was given up since the last connection ended.
    lost: bool,
}

/// The current connection's messages, held until the frames queued before
/// it came up have gone out on it.
struct Inbox<F> {
    on_msg: F,
    held: Vec<ServerMsg>,
    open: bool,
}

impl<F: FnMut(ServerMsg)> Inbox<F> {
    fn take(&mut self, msg: ServerMsg) {
        if self.open {
            (self.on_msg)(msg);
        } else {
            self.held.push(msg);
        }
    }

    fn open(&mut self) {
        self.open = true;
        for msg in std::mem::take(&mut self.held) {
            (self.on_msg)(msg);
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Connects to burrowd and keeps reconnecting (with backoff): each message
/// goes to `on_msg`, each lost connection to `on_drop` (with why, unless the
/// daemon closed it, and whether answers were lost unheard: frames queued
/// before it went out on it, but it dropped before any of its messages
/// reached `on_msg`, or a frame was given up). Frames from `out` go out in
/// order, on whichever connection is up; those queued while none is wait for
/// the next, and go out on it before any of its messages reach `on_msg`.
fn start(
    addr: String,
    token: String,
    out: Queue,
    on_msg: impl FnMut(ServerMsg) + Send + 'static,
    mut on_drop: impl FnMut(Option<String>, bool) + Send + 'static,
) {
    let link = Arc::new(Link::default());
    let inbox = Arc::new(Mutex::new(Inbox {
        on_msg,
        held: Vec::new(),
        open: false,
    }));
    let queued = out.queued.clone();
    let (writer, writer_inbox) = (link.clone(), inbox.clone());
    std::thread::Builder::new()
        .name("burrowd-ws-out".into())
        .spawn(move || write_frames(&out.rx, &writer, &writer_inbox))
        .expect("spawn connection writer");
    std::thread::Builder::new()
        .name("burrowd-ws".into())
        .spawn(move || {
            let mut backoff = Duration::from_millis(250);
            loop {
                let (result, unheard) = run(&addr, &token, &queued, &link, &inbox);
                let why = match result {
                    Ok(()) => {
                        backoff = Duration::from_millis(250);
                        None
                    }
                    Err(e) => Some(format!("burrowd at {addr}: {e} — retrying")),
                };
                on_drop(why, unheard);
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(5));
            }
        })
        .expect("spawn connection thread");
}

/// One connection: reads until it ends, while the writer thread sends on it.
/// Also says whether answers were lost unheard (see [`start`]).
fn run<F: FnMut(ServerMsg)>(
    addr: &str,
    token: &str,
    queued: &AtomicU64,
    link: &Link,
    inbox: &Mutex<Inbox<F>>,
) -> (Result<(), String>, bool) {
    let result = connect_and_read(addr, token, queued, link, inbox);
    let mut wire = lock(&link.wire);
    wire.ws = None;
    // Held messages go with their connection: what was queued before it
    // didn't (all) go out on it.
    let mut inbox = lock(inbox);
    let unheard = std::mem::take(&mut wire.lost) || (wire.carried && !inbox.open);
    wire.carried = false;
    inbox.held.clear();
    inbox.open = false;
    (result, unheard)
}

fn connect_and_read<F: FnMut(ServerMsg)>(
    addr: &str,
    token: &str,
    queued: &AtomicU64,
    link: &Link,
    inbox: &Mutex<Inbox<F>>,
) -> Result<(), String> {
    let tcp = TcpStream::connect(addr).map_err(|e| e.to_string())?;
    tcp.set_nodelay(true).map_err(|e| e.to_string())?;
    let socket = Arc::new(Socket {
        tcp,
        writing: Mutex::new(()),
    });
    let url = format!("ws://{addr}/ws?token={token}");
    let (mut ws, _) = tungstenite::client(url, Half::new(&socket)).map_err(|e| e.to_string())?;
    {
        let mut wire = lock(&link.wire);
        // The writer gets its own context on the socket (it masks what it sends).
        wire.ws = Some(WebSocket::from_raw_socket(
            Half::new(&socket),
            Role::Client,
            None,
        ));
        wire.due = queued.load(Ordering::SeqCst);
        // Nothing queued is waiting: messages are handled as they come.
        lock(inbox).open = wire.taken >= wire.due;
        link.up.notify_one();
    }
    let result = read_frames(&mut ws, inbox);
    // A frame being written fails now, and the writer lets go of the link.
    let _ = socket.tcp.shutdown(Shutdown::Both);
    result
}

fn read_frames<F: FnMut(ServerMsg)>(
    ws: &mut WebSocket<Half>,
    inbox: &Mutex<Inbox<F>>,
) -> Result<(), String> {
    loop {
        match ws.read() {
            Ok(Message::Text(t)) => {
                let msg = serde_json::from_str(&t).map_err(|e| e.to_string())?;
                lock(inbox).take(msg);
            }
            Ok(Message::Close(_)) => return Ok(()),
            Ok(_) => {}
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// Sends each queued frame on the connection that is up, waiting for one
/// while there is none. A frame whose connection breaks while it goes out
/// is sent again on the next one: the daemon never got all of it. Once
/// only, as a frame the daemon refuses would break every connection; then
/// it is given up. The reader notices a broken connection too, and
/// reconnects. Once the frames queued before a connection came up have
/// gone out on it, its messages are handled.
fn write_frames<F: FnMut(ServerMsg)>(
    out: &mpsc::Receiver<String>,
    link: &Link,
    inbox: &Mutex<Inbox<F>>,
) {
    let mut again: Option<Message> = None;
    loop {
        let (frame, retry) = match again.take() {
            Some(frame) => (frame, false),
            None => match out.recv() {
                Ok(frame) => (Message::Text(frame.into()), true),
                Err(_) => return,
            },
        };
        let mut wire = lock(&link.wire);
        while wire.ws.is_none() {
            wire = link.up.wait(wire).unwrap_or_else(PoisonError::into_inner);
        }
        let Some(w) = wire.ws.as_mut() else { continue };
        // A clone shares the text: a retry costs no copy.
        if w.send(frame.clone()).is_err() {
            let _ = w.get_ref().socket.tcp.shutdown(Shutdown::Both);
            wire.ws = None;
            if retry {
                again = Some(frame);
                continue;
            }
            wire.lost = true;
        } else if wire.taken < wire.due {
            wire.carried = true;
        }
        wire.taken += 1;
        if wire.taken == wire.due && wire.ws.is_some() {
            lock(inbox).open();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn message(seq: u64) -> String {
        serde_json::to_string(&ServerMsg {
            seq,
            event: burrow_protocol::ServerEvent::Settings { settings: vec![] },
        })
        .unwrap()
    }

    fn text(ws: &mut WebSocket<TcpStream>) -> String {
        loop {
            if let Message::Text(t) = ws.read().unwrap() {
                return t.as_str().to_owned();
            }
        }
    }

    #[test]
    fn frames_go_both_ways_and_survive_a_reconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (out_tx, out_rx) = outbox();
        let (msg_tx, msg_rx) = mpsc::channel();
        let (drop_tx, drop_rx) = mpsc::channel();
        start(
            addr,
            "t".into(),
            out_rx,
            move |m| msg_tx.send(m.seq).unwrap(),
            move |why, unheard| drop_tx.send((why, unheard)).unwrap(),
        );
        let wait = Duration::from_secs(10);

        // A frame queued before the first connection goes out on it.
        out_tx.send("first".into()).unwrap();
        let mut ws = tungstenite::accept(listener.accept().unwrap().0).unwrap();
        assert_eq!(text(&mut ws), "first");
        ws.send(Message::Text(message(1).into())).unwrap();
        assert_eq!(msg_rx.recv_timeout(wait), Ok(1));
        // Sent while the reader is blocked reading: no polling needed.
        out_tx.send("second".into()).unwrap();
        assert_eq!(text(&mut ws), "second");
        // A ping is answered without disturbing the writer's frames.
        ws.send(Message::Ping(b"hi".to_vec().into())).unwrap();
        out_tx.send("third".into()).unwrap();
        let mut got = Vec::new();
        while got.len() < 2 {
            match ws.read().unwrap() {
                Message::Pong(p) => got.push(String::from_utf8_lossy(&p).to_string()),
                Message::Text(t) => got.push(t.as_str().to_owned()),
                _ => {}
            }
        }
        got.sort();
        assert_eq!(got, ["hi", "third"]);

        // The daemon goes away; frames sent meanwhile wait for the next connection.
        ws.close(None).unwrap();
        let _ = ws.read();
        drop(ws);
        assert_eq!(drop_rx.recv_timeout(wait), Ok((None, false)));
        out_tx.send("after".into()).unwrap();
        let mut ws = tungstenite::accept(listener.accept().unwrap().0).unwrap();
        assert_eq!(text(&mut ws), "after");
        ws.send(Message::Text(message(2).into())).unwrap();
        assert_eq!(msg_rx.recv_timeout(wait), Ok(2));
    }

    #[test]
    fn a_connection_is_heard_only_once_what_was_queued_before_it_went_out() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (out_tx, out_rx) = outbox();
        let (msg_tx, msg_rx) = mpsc::channel();
        let (drop_tx, drop_rx) = mpsc::channel();
        start(
            addr,
            "t".into(),
            out_rx,
            move |m| msg_tx.send(m.seq).unwrap(),
            move |why, unheard| drop_tx.send((why, unheard)).unwrap(),
        );
        let wait = Duration::from_secs(10);

        // Queued while disconnected: a frame too large for the socket's
        // buffers (a long dictation, say), then one more.
        let big = "x".repeat(12 << 20);
        out_tx.send(big.clone()).unwrap();
        out_tx.send("queued".into()).unwrap();
        // This daemon sends its Snapshot but never reads, then goes away.
        let mut ws = tungstenite::accept(listener.accept().unwrap().0).unwrap();
        ws.send(Message::Text(message(1).into())).unwrap();
        let heard = msg_rx.recv_timeout(Duration::from_millis(300)).is_ok();
        drop(ws);
        let (why, unheard) = drop_rx.recv_timeout(wait).unwrap();
        assert!(why.is_some());
        assert!(!unheard, "no frame went out whole on it");

        // The next connection: the frame cut off goes out again, whole,
        // then the others; only then is the connection heard.
        let mut ws = tungstenite::accept(listener.accept().unwrap().0).unwrap();
        out_tx.send("after".into()).unwrap();
        let first = text(&mut ws);
        assert!(
            !heard,
            "the first connection's Snapshot was handled before the frames went out"
        );
        assert!(first == big, "first went out {} bytes", first.len());
        assert_eq!(text(&mut ws), "queued");
        assert_eq!(text(&mut ws), "after");
        ws.send(Message::Text(message(2).into())).unwrap();
        assert_eq!(msg_rx.recv_timeout(wait), Ok(2));
    }

    #[test]
    fn a_connection_lost_while_it_carried_the_backlog_loses_their_answers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (out_tx, out_rx) = outbox();
        let (msg_tx, msg_rx) = mpsc::channel();
        let (drop_tx, drop_rx) = mpsc::channel();
        start(
            addr,
            "t".into(),
            out_rx,
            move |m| msg_tx.send(m.seq).unwrap(),
            move |why, unheard| drop_tx.send((why, unheard)).unwrap(),
        );
        let wait = Duration::from_secs(10);

        // Queued while disconnected: a request, then a frame too large for
        // the socket's buffers.
        out_tx.send("transcribe".into()).unwrap();
        out_tx.send("x".repeat(12 << 20)).unwrap();
        // The request goes out whole and is answered, but the connection
        // goes away before the rest went out: that answer is never heard.
        let mut ws = tungstenite::accept(listener.accept().unwrap().0).unwrap();
        assert_eq!(text(&mut ws), "transcribe");
        ws.send(Message::Text(message(1).into())).unwrap();
        drop(ws);
        let (why, unheard) = drop_rx.recv_timeout(wait).unwrap();
        assert!(why.is_some());
        assert!(unheard, "its answer is lost");
        assert!(msg_rx.try_recv().is_err());
    }
}
