//! The message history kept on the user's own node: the messages this app sees are saved there,
//! so they can be read and searched after the room has dropped them.
//!
//! What is stored, and how, is [`river_core::history`], shared with the web UI, which writes the
//! same store. This is the app's side: a worker thread with a connection of its own, so a long
//! search or a slow write never holds up a room. The session hands it each room that changed
//! ([`History::save`]), the rooms that were left, and the node to use; the chat screen reads
//! through it ([`History::open`]). It sends only the chat delegate's versioned read,
//! compare-and-swap and delete, for keys that start with `history:`, and writes nothing once
//! River has moved on ([`WriteGate`]).
//!
//! Rooms and keys share the delegate's space and come first: when the delegate refuses to store
//! one, the session asks for room ([`History::make_room`]) and stores it again.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant, SystemTime};

use freenet_stdlib::prelude::DelegateKey;
use river_core::chat_delegate::{
    CasStoreResult, ChatDelegateKey, ChatDelegateRequestMsg as Request,
    ChatDelegateResponseMsg as Response,
};
use river_core::history::{Archive, Error, Limits, Observed, Reader, Record, Store, matches};

use super::delegate;
use super::generation::WriteGate;
use super::grant::GrantToken;
use super::socket::{NodeSocket, SocketError};

/// Messages read at a time, and how many a page of the history holds.
const STEP: usize = 60;
/// How many matches a page of a search holds.
const MATCHES: usize = 100;
/// How long the node may take to answer one request.
const ANSWER_WAIT: Duration = Duration::from_secs(20);
/// When something that could not be stored is tried again.
const RETRY: Duration = Duration::from_secs(60);
/// With nothing to do for this long, the connection is closed.
const IDLE: Duration = Duration::from_secs(120);

/// What to read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    /// The room's owner key bytes.
    pub room: Vec<u8>,
    /// The words to search for; empty for every message.
    pub words: String,
    /// Read at least as far back as this message.
    pub until: Option<Vec<u8>>,
}

/// Messages read, newest first, which follow those of the run's earlier pages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    /// The run [`History::open`] returned.
    pub run: u64,
    pub records: Vec<Record>,
    pub state: PageState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageState {
    /// More of this page is coming.
    Loading,
    /// The page is complete, and there is more to ask for.
    More,
    /// Everything was read.
    Done,
    /// The node did not answer. Asking for more tries again.
    Failed,
}

/// The node to use, and whether writes are still allowed.
struct Node {
    authority: String,
    token: GrantToken,
    gate: WriteGate,
}

enum Ask {
    Node(Node),
    Save(Box<Observed>),
    Left(Vec<Vec<u8>>),
    MakeRoom(usize, Sender<bool>),
    Open(u64, Query),
    More(u64),
}

/// The worker's handle. Cloning shares it; the thread ends when the last clone goes.
#[derive(Clone)]
pub struct History {
    tx: Sender<Ask>,
    /// The read in progress; one with a lower number is out of date.
    run: Arc<AtomicU64>,
    report: Arc<dyn Fn(Page) + Send + Sync>,
}

impl History {
    /// Start the worker. `report` gets what is read, on the worker's thread.
    pub fn start(report: impl Fn(Page) + Send + Sync + 'static) -> History {
        let (tx, rx) = channel();
        let run = Arc::new(AtomicU64::new(0));
        let report: Arc<dyn Fn(Page) + Send + Sync> = Arc::new(report);
        let worker = Worker::new(run.clone(), report.clone());
        if let Err(e) = std::thread::Builder::new()
            .name("river-history".into())
            .spawn(move || worker.run(rx))
        {
            // Every send then finds the receiver gone, and a read says it failed.
            crate::diag!(
                "River: no message history, its thread did not start: {}",
                crate::diag::scrub(&e)
            );
        }
        History { tx, run, report }
    }

    /// Use this node from now on. What was waiting for another node is dropped.
    pub(super) fn node(&self, authority: &str, token: &GrantToken, gate: &WriteGate) {
        self.send(Ask::Node(Node {
            authority: authority.to_owned(),
            token: token.clone(),
            gate: gate.clone(),
        }));
    }

    /// Save what a room shows now.
    pub(super) fn save(&self, seen: Observed) {
        self.send(Ask::Save(Box::new(seen)));
    }

    /// These rooms (owner key bytes) were left: delete their history.
    pub(super) fn left(&self, rooms: Vec<Vec<u8>>) {
        self.send(Ask::Left(rooms));
    }

    /// The delegate refused to store `bytes` bytes of something else. The answer says whether
    /// the history gave up space, so that storing it again may work.
    pub(super) fn make_room(&self, bytes: usize) -> Receiver<bool> {
        let (tx, rx) = channel();
        self.send(Ask::MakeRoom(bytes, tx));
        rx
    }

    /// Read the first page of `query`, ending any read before it. Returns its run.
    pub fn open(&self, query: Query) -> u64 {
        let run = self.run.fetch_add(1, Ordering::AcqRel) + 1;
        self.read(run, Ask::Open(run, query));
        run
    }

    /// Read the next page of `run`.
    pub fn more(&self, run: u64) {
        self.read(run, Ask::More(run));
    }

    /// Stop reading.
    pub fn close(&self) {
        self.run.fetch_add(1, Ordering::AcqRel);
    }

    fn read(&self, run: u64, ask: Ask) {
        if !self.send(ask) {
            (self.report)(Page {
                run,
                records: Vec::new(),
                state: PageState::Failed,
            });
        }
    }

    fn send(&self, ask: Ask) -> bool {
        self.tx.send(ask).is_ok()
    }
}

fn now_ms() -> i64 {
    crate::signed_time::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Run a future of [`NodeStore`]'s, which blocks and so is ready at its first poll.
fn finish<F: Future>(f: F) -> F::Output {
    let mut f = pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(out) = f.as_mut().poll(&mut cx) {
            return out;
        }
        std::thread::yield_now();
    }
}

/// The worker's connection, opened when first needed.
#[derive(Default)]
struct Conn {
    node: Option<Node>,
    socket: Option<NodeSocket>,
}

enum AskError {
    /// The connection failed: the request may or may not have been carried out.
    Lost(String),
    Said(String),
}

impl Conn {
    fn ask(&mut self, to: &DelegateKey, msg: &Request) -> Result<Response, String> {
        let reused = self.socket.is_some();
        let result = match self.try_ask(to, msg) {
            // Closed since it was last used. Every request may be sent twice: a
            // compare-and-swap that was carried out the first time finds a conflict.
            Err(AskError::Lost(_)) if reused => self.try_ask(to, msg),
            other => other,
        };
        result.map_err(|e| match e {
            AskError::Lost(e) | AskError::Said(e) => e,
        })
    }

    fn try_ask(&mut self, to: &DelegateKey, msg: &Request) -> Result<Response, AskError> {
        let result = self.exchange(to, msg);
        if matches!(result, Err(AskError::Lost(_))) {
            self.socket = None;
        }
        result
    }

    fn exchange(&mut self, to: &DelegateKey, msg: &Request) -> Result<Response, AskError> {
        let lost = |e: SocketError| AskError::Lost(e.to_string());
        let Some(node) = &self.node else {
            return Err(AskError::Said("not connected to Freenet yet".into()));
        };
        let socket = match &mut self.socket {
            Some(s) => s,
            none => none.insert(
                NodeSocket::connect(&node.authority, &node.token, &node.gate).map_err(lost)?,
            ),
        };
        socket.send(&delegate::message_to(to, msg)).map_err(lost)?;
        let by = Instant::now() + ANSWER_WAIT;
        loop {
            let left = by.saturating_duration_since(Instant::now());
            if left.is_zero() {
                // Its answer could still come, and be taken for a later request's.
                self.socket = None;
                return Err(AskError::Said("the node did not answer".into()));
            }
            socket.set_read_timeout(left).map_err(lost)?;
            match socket.recv() {
                Ok(Ok(response)) => {
                    let answers = delegate::answers_from(to, &response);
                    if let Some(answer) = answers.into_iter().find(|a| answers_to(msg, a)) {
                        return Ok(answer);
                    }
                }
                // Nothing else is out on this connection.
                Ok(Err(e)) => return Err(AskError::Said(e.to_string())),
                Err(SocketError::Timeout) => {}
                Err(e) => return Err(lost(e)),
            }
        }
    }

    fn writes_allowed(&self) -> bool {
        self.node.as_ref().is_some_and(|n| !n.gate.is_closed())
    }
}

fn answers_to(request: &Request, answer: &Response) -> bool {
    match (request, answer) {
        (Request::GetVersionedRequest { key }, Response::GetVersionedResponse { key: k, .. })
        | (Request::CasStoreRequest { key, .. }, Response::CasStoreResponse { key: k, .. })
        | (Request::DeleteRequest { key }, Response::DeleteResponse { key: k, .. }) => key == k,
        _ => false,
    }
}

/// A chat delegate on the node as the history's store.
struct NodeStore<'a> {
    conn: &'a RefCell<Conn>,
    delegate: &'a DelegateKey,
}

impl NodeStore<'_> {
    fn ask(&self, msg: Request) -> Result<Response, String> {
        self.conn.borrow_mut().ask(self.delegate, &msg)
    }
}

impl Store for NodeStore<'_> {
    async fn get(&self, key: &[u8]) -> Result<(Option<Vec<u8>>, u64), String> {
        let key = ChatDelegateKey::new(key.to_vec());
        match self.ask(Request::GetVersionedRequest { key })? {
            Response::GetVersionedResponse {
                value, generation, ..
            } => Ok((value, generation)),
            _ => Err("unexpected answer".into()),
        }
    }

    async fn cas(
        &self,
        key: &[u8],
        value: Vec<u8>,
        expected: u64,
    ) -> Result<CasStoreResult, String> {
        match self.ask(Request::CasStoreRequest {
            key: ChatDelegateKey::new(key.to_vec()),
            value,
            expected_generation: expected,
        })? {
            Response::CasStoreResponse { result, .. } => Ok(result),
            _ => Err("unexpected answer".into()),
        }
    }

    async fn delete(&self, key: &[u8]) -> Result<(), String> {
        let key = ChatDelegateKey::new(key.to_vec());
        match self.ask(Request::DeleteRequest { key })? {
            Response::DeleteResponse { result, .. } => result,
            _ => Err("unexpected answer".into()),
        }
    }
}

/// A read in progress.
struct View {
    run: u64,
    query: Query,
    reader: Reader,
}

struct Worker {
    conn: RefCell<Conn>,
    archive: Archive,
    /// Rooms to save, as last seen.
    to_save: BTreeMap<Vec<u8>, Observed>,
    /// Rooms left whose history may still be there.
    to_forget: BTreeSet<Vec<u8>>,
    /// Rooms left whose history is gone.
    forgotten: HashSet<Vec<u8>>,
    /// The history in earlier chat delegates was taken over.
    carried: bool,
    view: Option<View>,
    run: Arc<AtomicU64>,
    report: Arc<dyn Fn(Page) + Send + Sync>,
}

impl Worker {
    fn new(run: Arc<AtomicU64>, report: Arc<dyn Fn(Page) + Send + Sync>) -> Worker {
        Worker {
            conn: RefCell::default(),
            archive: Archive::new(Limits::OWN_NODE),
            to_save: BTreeMap::new(),
            to_forget: BTreeSet::new(),
            forgotten: HashSet::new(),
            carried: false,
            view: None,
            run,
            report,
        }
    }

    fn run(mut self, rx: Receiver<Ask>) {
        loop {
            let owes = !self.to_save.is_empty() || !self.to_forget.is_empty();
            match rx.recv_timeout(if owes { RETRY } else { IDLE }) {
                Ok(ask) => {
                    self.take(ask);
                    while let Ok(ask) = rx.try_recv() {
                        self.take(ask);
                    }
                }
                Err(RecvTimeoutError::Timeout) if !owes => self.conn.get_mut().socket = None,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.write();
        }
    }

    fn take(&mut self, ask: Ask) {
        match ask {
            Ask::Node(node) => self.use_node(node),
            Ask::Save(seen) => {
                self.to_forget.remove(&seen.room);
                self.forgotten.remove(&seen.room);
                self.to_save.insert(seen.room.clone(), *seen);
            }
            Ask::Left(rooms) => {
                for room in rooms {
                    self.to_save.remove(&room);
                    if !self.forgotten.contains(&room) {
                        self.to_forget.insert(room);
                    }
                }
            }
            Ask::MakeRoom(bytes, answer) => {
                let made = self.make_room(bytes);
                let _ = answer.send(made);
            }
            Ask::Open(run, query) => {
                let reader = Reader::new(&query.room);
                self.view = Some(View { run, query, reader });
                self.page();
            }
            Ask::More(run) => {
                if self.view.as_ref().is_some_and(|v| v.run == run) {
                    self.page();
                }
            }
        }
    }

    fn use_node(&mut self, node: Node) {
        let conn = self.conn.get_mut();
        let same = conn
            .node
            .as_ref()
            .is_some_and(|n| n.authority == node.authority);
        conn.node = Some(node);
        if !same {
            conn.socket = None;
            self.archive = Archive::new(Limits::OWN_NODE);
            self.to_save.clear();
            self.to_forget.clear();
            self.forgotten.clear();
            self.carried = false;
            self.view = None;
        }
    }

    fn make_room(&mut self, bytes: usize) -> bool {
        if !self.conn.get_mut().writes_allowed() {
            return false;
        }
        let store = NodeStore {
            conn: &self.conn,
            delegate: delegate::chat_delegate_key(),
        };
        match finish(self.archive.make_room(&store, bytes)) {
            Ok(made) => made,
            Err(e) => {
                log("no space was made in River's storage", &e);
                false
            }
        }
    }

    /// Save and delete what is waiting. What the node did not answer stays for later.
    fn write(&mut self) {
        if !self.conn.get_mut().writes_allowed() {
            return;
        }
        let store = NodeStore {
            conn: &self.conn,
            delegate: delegate::chat_delegate_key(),
        };
        while let Some((room, seen)) = self.to_save.pop_first() {
            if let Err(e) = finish(self.archive.save(&store, &seen, now_ms())) {
                log("messages were not saved", &e);
                if matches!(e, Error::Unavailable(_)) {
                    self.to_save.insert(room, seen);
                    return;
                }
            }
        }
        // Before rooms that were left are forgotten: it can bring their history along.
        if !std::mem::replace(&mut self.carried, true) {
            for from in super::carry::predecessors_with_history() {
                let old = NodeStore {
                    conn: &self.conn,
                    delegate: &from.key,
                };
                if let Err(e) = finish(self.archive.carry_from(&old, &store)) {
                    // Not on this node, or cut short: the next start tries again.
                    log("no history taken from an earlier version", &e);
                }
            }
        }
        if !self.to_forget.is_empty() {
            let kept = match finish(self.archive.rooms(&store)) {
                Ok(kept) => kept,
                Err(e) => return log("the history of a room that was left stays for now", &e),
            };
            while let Some(room) = self.to_forget.pop_first() {
                if kept.contains(&room)
                    && let Err(e) = finish(self.archive.forget(&store, &room))
                {
                    log("the history of a room that was left stays for now", &e);
                    self.to_forget.insert(room);
                    return;
                }
                self.forgotten.insert(room);
            }
        }
    }

    /// Read the next page of the view and report it. Ends early once another read was asked for.
    fn page(&mut self) {
        let Some(View { run, query, reader }) = &mut self.view else {
            return;
        };
        let store = NodeStore {
            conn: &self.conn,
            delegate: delegate::chat_delegate_key(),
        };
        let searching = !query.words.trim().is_empty();
        let mut until = query.until.take();
        let mut found = 0;
        loop {
            if self.run.load(Ordering::Acquire) != *run {
                return;
            }
            let read = finish(reader.older(&store, STEP));
            let (mut records, failed) = match read {
                Ok(records) => (records, false),
                Err(e) => {
                    log("the message history was not read", &e);
                    (Vec::new(), true)
                }
            };
            if searching {
                records.retain(|m| matches(m, &query.words));
            }
            found += records.len();
            if until
                .as_ref()
                .is_some_and(|id| records.iter().any(|m| m.id == *id))
            {
                until = None;
            }
            let state = if failed {
                // Asked for again when the next page is.
                query.until = until.take();
                PageState::Failed
            } else if reader.done() {
                PageState::Done
            } else if until.is_none() && (!searching || found >= MATCHES) {
                PageState::More
            } else {
                PageState::Loading
            };
            if state != PageState::Loading || !records.is_empty() {
                (self.report)(Page {
                    run: *run,
                    records,
                    state,
                });
            }
            if state != PageState::Loading {
                return;
            }
        }
    }
}

fn log(what: &str, e: &Error) {
    crate::diag!("River: {what}: {}", crate::diag::scrub(e));
}
