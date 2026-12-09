//! Reading Atlas's public room index for the Discover rooms dialog (freenet/river#1091).
//!
//! The reader is the web UI's: [`river_discover::Session`] resolves Atlas's pointer record,
//! reads the index it names, verifies it and applies safe search, with the same retries,
//! timeouts and rules for what each failure means. This module only carries its requests and
//! timers: a worker thread with a connection of its own to the node ([`NodeTransport`]), as the
//! generation watch reads its pointer records, and the views it reaches go to the chat screen
//! through [`Reader::new`]'s `report`.
//!
//! # Only when asked, and read only
//!
//! Nothing is read at startup: the thread starts at the first [`Reader::open`], when the person
//! opens Discover, and the connection is dropped (with its subscription to the index) when the
//! dialog closes. It sends GETs and nothing else, on a connection whose write gate stays open
//! because nothing is ever written through it: no room, no chat delegate request, no PUT or
//! UPDATE. Browsing leaves no trace.
//!
//! # Which node
//!
//! The one the rooms link uses, with the grant saved for it ([`crate::rooms::Link::
//! node_access`]), looked up each time a connection is made: at each open of the dialog (a
//! close drops the connection) and after a connection fails. A change of node while the
//! dialog is open is followed at its next open. With no saved grant, or no node, there is
//! nothing to ask with: the request counts as unanswered at once, and the session's retries
//! turn that into "unavailable" with Retry, as the web UI shows for a node that cannot be
//! reached.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use freenet_stdlib::client_api::{ClientRequest, ContractRequest, ContractResponse, HostResponse};
use freenet_stdlib::prelude::{ContractInstanceId, UpdateData};
use river_discover::{Answer, DiscoverIndex, Effects, Session, Timer};

use crate::rooms::generation::WriteGate;
use crate::rooms::grant::GrantToken;
use crate::rooms::socket::{NodeSocket, SocketError};

/// What the node said about a contract the reader asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incoming {
    /// A state: a GET's answer, or an update notification that carries the whole state.
    State(ContractInstanceId, Vec<u8>),
    /// The node has no such contract.
    NotFound(ContractInstanceId),
    /// An update notification that carries only a delta: the state is read again.
    Delta(ContractInstanceId),
}

/// How the reader reaches the node. [`NodeTransport`] in the app; tests script their own.
pub trait Transport: Send {
    /// Ask for `id`'s state, subscribing to it when `subscribe`. False when it could not be
    /// sent; the session's timeout then counts it as unanswered.
    fn get(&mut self, id: ContractInstanceId, subscribe: bool) -> bool;
    /// The next answer, waiting at most `wait`.
    fn recv(&mut self, wait: Duration) -> Option<Incoming>;
    /// Discover closed: drop the connection, and the subscription with it.
    fn close(&mut self);
}

/// The node the rooms link follows, and the grant saved for it.
pub type Access = Box<dyn Fn() -> Option<(String, GrantToken)> + Send + Sync>;

/// A connection of the reader's own to the node, made when a GET is first sent and again after
/// it fails. Reads only.
pub struct NodeTransport {
    access: Access,
    socket: Option<NodeSocket>,
}

impl NodeTransport {
    pub fn new(access: Access) -> Self {
        NodeTransport {
            access,
            socket: None,
        }
    }

    fn socket(&mut self) -> Option<&mut NodeSocket> {
        if self.socket.is_none() {
            let (authority, token) = (self.access)()?;
            // This connection only reads, so its gate never needs closing.
            match NodeSocket::connect(&authority, &token, &WriteGate::default()) {
                Ok(s) => self.socket = Some(s),
                Err(e) => {
                    crate::diag!(
                        "river: discover could not connect to the node: {}",
                        crate::diag::scrub(&e)
                    );
                    return None;
                }
            }
        }
        self.socket.as_mut()
    }
}

impl Transport for NodeTransport {
    fn get(&mut self, id: ContractInstanceId, subscribe: bool) -> bool {
        let Some(socket) = self.socket() else {
            return false;
        };
        let get = ContractRequest::Get {
            key: id,
            return_contract_code: false,
            subscribe,
            blocking_subscribe: false,
        };
        if socket.send(&ClientRequest::ContractOp(get)).is_err() {
            self.socket = None;
            return false;
        }
        true
    }

    fn recv(&mut self, wait: Duration) -> Option<Incoming> {
        let Some(socket) = self.socket.as_mut() else {
            std::thread::sleep(wait);
            return None;
        };
        if socket.set_read_timeout(wait).is_err() {
            self.socket = None;
            return None;
        }
        match socket.recv() {
            Ok(Ok(HostResponse::ContractResponse(response))) => match response {
                ContractResponse::GetResponse { key, state, .. } => {
                    Some(Incoming::State(*key.id(), state.as_ref().to_vec()))
                }
                ContractResponse::NotFound { instance_id } => Some(Incoming::NotFound(instance_id)),
                ContractResponse::UpdateNotification { key, update } => Some(match update {
                    UpdateData::State(s) => Incoming::State(*key.id(), s.as_ref().to_vec()),
                    UpdateData::StateAndDelta { state, .. } => {
                        Incoming::State(*key.id(), state.as_ref().to_vec())
                    }
                    _ => Incoming::Delta(*key.id()),
                }),
                _ => None,
            },
            // An error the node sent, or anything else: what it was about stays unanswered.
            Ok(_) | Err(SocketError::Timeout) => None,
            Err(e) => {
                crate::diag!(
                    "river: discover lost its connection to the node: {}",
                    crate::diag::scrub(&e)
                );
                self.socket = None;
                None
            }
        }
    }

    fn close(&mut self) {
        self.socket = None;
    }
}

/// What the dialog asks of the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Control {
    Open,
    Close,
    /// Start over from the pointer (the error pane's Retry, as the web UI's).
    Retry,
}

/// How long the worker waits for an answer before it looks at the dialog and its timers again.
const TICK: Duration = Duration::from_millis(100);

/// The session, its timers and its connection: everything the worker thread owns. Driven by
/// [`Worker::control`], [`Worker::fire`] and [`Worker::receive`], so tests can run it with a
/// clock of their own.
pub struct Worker {
    session: Session,
    transport: Box<dyn Transport>,
    timers: Vec<(Instant, Timer)>,
    report: Arc<dyn Fn(DiscoverIndex) + Send + Sync>,
    open: bool,
}

/// [`Effects`] for one call into the session, at `now`.
struct Fx<'a> {
    transport: &'a mut dyn Transport,
    timers: &'a mut Vec<(Instant, Timer)>,
    report: &'a (dyn Fn(DiscoverIndex) + Send + Sync),
    now: Instant,
    /// The last GET could not be sent.
    unsent: bool,
}

impl Effects for Fx<'_> {
    fn get(&mut self, id: ContractInstanceId, subscribe: bool) {
        self.unsent = !self.transport.get(id, subscribe);
    }
    fn set_view(&mut self, view: DiscoverIndex) {
        (self.report)(view);
    }
    fn after(&mut self, delay_ms: u64, timer: Timer) {
        // A GET that was never sent will never be answered: its timeout is due now, not after
        // the 20 s a node is given to answer, so a missing node shows its error in the
        // retries' time (about 40 s) rather than minutes.
        let delay_ms = match timer {
            Timer::Timeout(_) if std::mem::take(&mut self.unsent) => 0,
            _ => delay_ms,
        };
        self.timers
            .push((self.now + Duration::from_millis(delay_ms), timer));
    }
}

impl Worker {
    pub fn new(
        session: Session,
        transport: Box<dyn Transport>,
        report: Arc<dyn Fn(DiscoverIndex) + Send + Sync>,
    ) -> Self {
        Worker {
            session,
            transport,
            timers: Vec::new(),
            report,
            open: false,
        }
    }

    fn with_fx<R>(&mut self, now: Instant, f: impl FnOnce(&mut Session, &mut Fx) -> R) -> R {
        let mut fx = Fx {
            transport: self.transport.as_mut(),
            timers: &mut self.timers,
            report: self.report.as_ref(),
            now,
            unsent: false,
        };
        f(&mut self.session, &mut fx)
    }

    fn control(&mut self, c: Control, now: Instant) {
        match c {
            Control::Open => {
                self.open = true;
                self.with_fx(now, |s, fx| s.open(fx));
            }
            Control::Close => {
                self.open = false;
                self.session.close();
                self.transport.close();
            }
            Control::Retry => {
                self.open = true;
                self.with_fx(now, |s, fx| {
                    s.close();
                    s.open(fx);
                });
            }
        }
    }

    /// The dialog opened, at `now` (tests drive the worker without its thread).
    #[cfg(test)]
    pub fn open_for_test(&mut self, now: Instant) {
        self.control(Control::Open, now);
    }

    /// Run every timer due at `now`.
    pub fn fire(&mut self, now: Instant) {
        loop {
            let Some(i) = self.timers.iter().position(|(at, _)| *at <= now) else {
                return;
            };
            let (_, timer) = self.timers.swap_remove(i);
            self.with_fx(now, |s, fx| s.on_timer(timer, fx));
        }
    }

    /// Wait at most `wait` for one answer, and hand it to the session.
    pub fn receive(&mut self, wait: Duration, now: Instant) {
        let Some(incoming) = self.transport.recv(wait) else {
            return;
        };
        let (id, answer) = match &incoming {
            Incoming::State(id, bytes) => (*id, Answer::State(bytes)),
            Incoming::NotFound(id) => (*id, Answer::NotFound),
            Incoming::Delta(id) => (*id, Answer::Delta),
        };
        if self.session.claims(&id) {
            self.with_fx(now, |s, fx| s.on_answer(&id, answer, fx));
        }
    }

    /// The time of the next timer, if any.
    fn next_timer(&self) -> Option<Instant> {
        self.timers.iter().map(|(at, _)| *at).min()
    }

    /// The thread's loop: until the [`Reader`] is dropped.
    fn run(mut self, rx: Receiver<Control>) {
        loop {
            let now = Instant::now();
            if self.open {
                match rx.try_recv() {
                    Ok(c) => {
                        self.control(c, now);
                        continue;
                    }
                    Err(TryRecvError::Disconnected) => return,
                    Err(TryRecvError::Empty) => {}
                }
                self.fire(now);
                let wait = self
                    .next_timer()
                    .map_or(TICK, |at| at.saturating_duration_since(now).min(TICK));
                self.receive(wait.max(Duration::from_millis(1)), Instant::now());
            } else {
                // Closed: nothing is read, but timers still run out (one ends the coalescing
                // window of a re-read, which must not stay open across a reopen).
                let got = match self.next_timer() {
                    Some(at) => rx.recv_timeout(at.saturating_duration_since(now)),
                    None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                };
                match got {
                    Ok(c) => self.control(c, Instant::now()),
                    Err(RecvTimeoutError::Timeout) => self.fire(Instant::now()),
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        }
    }
}

/// The Discover dialog's reader. Cloning shares it; the thread ends when the last clone goes.
#[derive(Clone)]
pub struct Reader {
    inner: Arc<ReaderInner>,
}

struct ReaderInner {
    tx: Mutex<Option<Sender<Control>>>,
    /// What the thread is started with, taken at the first open.
    parts: Mutex<Option<Worker>>,
    /// Where views go: kept here too, to say the reader is gone if its thread ever ends.
    report: Arc<dyn Fn(DiscoverIndex) + Send + Sync>,
}

/// Held by the reader thread: if it panics, the dialog is told Discover is unavailable (with
/// Retry, which then says so again) instead of staying on "Looking for public rooms".
struct Gone(Arc<dyn Fn(DiscoverIndex) + Send + Sync>);

impl Drop for Gone {
    fn drop(&mut self) {
        if std::thread::panicking() {
            crate::diag!("river: the discover thread stopped");
            (self.0)(DiscoverIndex::Unavailable(
                river_discover::Unavailable::PointerUnreachable,
            ));
        }
    }
}

impl Reader {
    /// A reader of Atlas's real index through `transport`, handing every view it reaches to
    /// `report` (from its thread). `None` if this build's Atlas trust anchor is unusable.
    pub fn new(
        transport: Box<dyn Transport>,
        report: impl Fn(DiscoverIndex) + Send + Sync + 'static,
    ) -> Option<Self> {
        let session = river_discover::atlas_session()?;
        Some(Reader::with_session(session, transport, report))
    }

    /// A reader of Atlas's index through the node `link` uses.
    pub fn for_link(
        link: crate::rooms::Link,
        report: impl Fn(DiscoverIndex) + Send + Sync + 'static,
    ) -> Option<Self> {
        Reader::new(
            Box::new(NodeTransport::new(Box::new(move || link.node_access()))),
            report,
        )
    }

    /// A reader driving `session` (tests use their own keys).
    pub fn with_session(
        session: Session,
        transport: Box<dyn Transport>,
        report: impl Fn(DiscoverIndex) + Send + Sync + 'static,
    ) -> Self {
        let report: Arc<dyn Fn(DiscoverIndex) + Send + Sync> = Arc::new(report);
        Reader {
            inner: Arc::new(ReaderInner {
                tx: Mutex::new(None),
                parts: Mutex::new(Some(Worker::new(session, transport, report.clone()))),
                report,
            }),
        }
    }

    fn send(&self, c: Control) {
        let mut tx = self
            .inner
            .tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(t) = tx.as_ref()
            && t.send(c).is_ok()
        {
            return;
        }
        // The first open starts the thread; nothing before it does.
        if c == Control::Close {
            return;
        }
        let Some(worker) = self
            .inner
            .parts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            // The thread ended (it panicked): there is nothing left to read with. Say so, with
            // Retry, rather than leave the dialog on "Looking for public rooms" for good.
            crate::diag!("river: the discover thread is gone");
            (self.inner.report)(DiscoverIndex::Unavailable(
                river_discover::Unavailable::PointerUnreachable,
            ));
            return;
        };
        let (t, rx) = channel();
        let _ = t.send(c);
        let gone = Gone(self.inner.report.clone());
        match std::thread::Builder::new()
            .name("river-discover".into())
            .spawn(move || {
                let _gone = gone;
                worker.run(rx);
            }) {
            Ok(_) => *tx = Some(t),
            Err(e) => {
                crate::diag!(
                    "river: could not start the discover thread: {}",
                    crate::diag::scrub(&e)
                );
                (self.inner.report)(DiscoverIndex::Unavailable(
                    river_discover::Unavailable::PointerUnreachable,
                ));
            }
        }
    }

    /// The Discover dialog opened: read the index (again, when a list is showing).
    pub fn open(&self) {
        self.send(Control::Open);
    }

    /// The dialog closed: stop retrying and drop the connection.
    pub fn close(&self) {
        self.send(Control::Close);
    }

    /// Start over from the pointer.
    pub fn retry(&self) {
        self.send(Control::Retry);
    }
}

impl crate::chat::discover::DiscoverHost for Reader {
    fn open(&self) {
        Reader::open(self);
    }
    fn close(&self) {
        Reader::close(self);
    }
    fn retry(&self) {
        Reader::retry(self);
    }
}
