//! Reading the history back, newest first, a chunk at a time.

use super::*;

/// Pages through a room's history and that of the rooms it continues. Loads a
/// chunk only when the messages asked for need it.
pub struct Reader {
    room: Vec<u8>,
    started: bool,
    /// Not loaded yet, by newest message, newest last.
    unread: Vec<(i64, Vec<u8>)>,
    /// Loaded, and not given out yet.
    held: BTreeMap<(i64, Vec<u8>), Record>,
    given: HashSet<Vec<u8>>,
    /// The bans on members who were not back since: [`Hidden`].
    bans: HashMap<Vec<u8>, Vec<Vec<u8>>>,
    /// Who had invited each author, by their newest message: after a ban, one
    /// invited again by someone else is back.
    inviters: HashMap<Vec<u8>, Vec<Vec<u8>>>,
}

impl Reader {
    pub fn new(room: &[u8]) -> Reader {
        Reader {
            room: room.to_vec(),
            started: false,
            unread: Vec::new(),
            held: BTreeMap::new(),
            given: HashSet::new(),
            bans: HashMap::new(),
            inviters: HashMap::new(),
        }
    }

    /// Whether everything was given out.
    pub fn done(&self) -> bool {
        self.started && self.unread.is_empty() && self.held.is_empty()
    }

    /// A ban removes a member and everyone invited through them, if it is by the
    /// owner or someone through whom that member was invited, or for one of them.
    /// Call it with the newest messages first.
    fn hides(&mut self, m: &Record) -> bool {
        let inviters = self
            .inviters
            .entry(m.author.clone())
            .or_insert_with(|| m.inviters.clone());
        let line = || std::iter::once(&m.author).chain(inviters.iter());
        line().enumerate().any(|(at, member)| {
            self.bans.get(member).is_some_and(|by| {
                by.is_empty() || line().skip(at + 1).any(|above| by.contains(above))
            })
        })
    }

    async fn start<S: Store>(&mut self, store: &S) -> Result<(), Error> {
        let (value, _) = get(store, INDEX_KEY).await?;
        let index = decode::<Index>(value.as_deref())?.unwrap_or_default();
        let mut chain = index.chain(&self.room);
        // A room that was left can still have a tail waiting to be deleted.
        chain.retain(|room| index.room(room).is_some());
        let mut tails = Vec::new();
        for room in &chain {
            tails.push(get(store, &tail_key(room)).await?.0);
        }
        // After the tails: what a writer sealed meanwhile is then in one or both.
        let (value, _) = get(store, INDEX_KEY).await?;
        let index = decode::<Index>(value.as_deref())?.unwrap_or_default();
        let mut bans = Vec::new();
        for room in &chain {
            let Some(entry) = index.room(room) else {
                continue;
            };
            for ban in &entry.hidden {
                add_ban(&mut bans, ban.clone());
            }
            for chunk in &entry.chunks {
                self.unread.push((chunk.last, chunk_key(room, &chunk.id.0)));
            }
        }
        for ban in bans {
            let by = ban.by.into_iter().map(|id| id.0).collect();
            self.bans.insert(ban.i.0, by);
        }
        self.unread.sort();
        for tail in tails {
            self.hold(tail.as_deref());
        }
        self.started = true;
        Ok(())
    }

    /// A value that is missing (evicted) or cannot be read counts as empty.
    fn hold(&mut self, value: Option<&[u8]>) {
        let block = decode::<Block>(value).ok().flatten().unwrap_or_default();
        for m in block.into_records() {
            if self.given.contains(&m.id) {
                continue;
            }
            match self.held.get_mut(&(m.time, m.id.clone())) {
                Some(copy) => {
                    copy.merge(&m);
                }
                None => {
                    self.held.insert((m.time, m.id.clone()), m);
                }
            }
        }
    }

    /// The next messages back in time, newest first: `count` of them, or fewer
    /// at the start of the history. Deleted messages and those of banned authors
    /// are left out. After an error, call again to go on.
    pub async fn older<S: Store>(&mut self, store: &S, count: usize) -> Result<Vec<Record>, Error> {
        if !self.started {
            self.start(store).await?;
        }
        let mut out = Vec::new();
        while out.len() < count {
            let newest_unread = self.unread.last().map(|(last, _)| *last);
            if let Some(newest) = self.held.last_entry() {
                if newest_unread.is_none_or(|unread| newest.key().0 > unread) {
                    let m = newest.remove();
                    self.given.insert(m.id.clone());
                    if !self.hides(&m) && !m.deleted {
                        out.push(m);
                    }
                    continue;
                }
            }
            let Some((_, key)) = self.unread.last() else {
                break;
            };
            match get(store, key).await {
                Ok((value, _)) => {
                    self.unread.pop();
                    self.hold(value.as_deref());
                }
                Err(_) if !out.is_empty() => break,
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }
}

/// Whether a message matches a search, ignoring case: every word of `query` is
/// in its text or its author's nickname.
pub fn matches(m: &Record, query: &str) -> bool {
    let text = m.text.to_lowercase();
    let nickname = m.nickname.to_lowercase();
    let query = query.to_lowercase();
    let mut words = query.split_whitespace().peekable();
    words.peek().is_some() && words.all(|w| text.contains(w) || nickname.contains(w))
}
