//! Links to Freenet apps in message and description markdown, handled as the web UI does
//! (`ui/src/components/conversation/markdown.rs`, `ui/src/util/share_link.rs`).
//!
//! [`prepare`] runs on the markdown source before it reaches the widget and rewrites it so the
//! widget only ever draws links that are safe and that go where they say:
//!
//! 1. A share link (`https://freenet.org/open#<id><rest>`, `freenet:<id>`, `freenet://<id>`)
//!    that is the visible text of a link, or bare in prose, opens that webapp on the READER'S
//!    node (`http://127.0.0.1:7509/v1/contract/web/<id><rest>`, or the address of the node the person
//!    chose instead). The destination comes only
//!    from the visible text, never from a hidden href.
//! 2. A Freenet web-contract URL on any host (`http(s)://host/v1|v2/contract/web/<id>/...`), or
//!    a relative `/v1|v2/contract/web/<id>` href, is rewritten to the reader's node. A path
//!    with a dot segment (literal or percent-encoded) is never rewritten.
//! 3. A link whose destination opens a contract on the node but whose label visibly names a
//!    DIFFERENT contract is unlinked: its label is shown as plain text.
//! 4. A pasted gateway URL's label is shortened to `freenet:<first 8 of the id>[suffix]`, and
//!    a room link (`/?room=<owner key>`) to `freenet:<first 8 of the id>/?room=<first 12 of the key>`.
//!    A label's room claims (any ids after its `freenet:` claim) must agree with what the
//!    destination opens: none over an `invitation`, and over a `room` each must start every
//!    value (12+ characters, or the whole value). See `label_rooms_contradict_destination`.
//!
//! PARITY RULE: the decisions (which labels contradict their destination, which URLs are
//! rewritten, what a share link is) must give the web UI's verdict for the same text. They are
//! ported function for function from the web file, each marked "keep in sync with ...", and
//! their tests are ported from the web file's tests. The share-link validator
//! (`share_link.rs`) is included from the web crate unchanged, and the visual fold behind the
//! label check is copied verbatim (`visual_fold.rs`, with a drift test). A change to a rule
//! belongs in the web file and here in the same commit.
//!
//! Deliberately STRICTER than the web UI (which leaves these links live): a non-bare label (or
//! title) that names a contract, a `freenet:` id, or another host than its destination (via a
//! scheme, `//`, `www.`, schemeless `host.tld/path`, or `host.tld?query` / `host.tld#frag` for
//! web TLDs, including over a node contract unless the label's URL opens that same contract) is
//! unlinked; a link or pasted URL carrying an empty or malformed host (stray brackets, bad port,
//! percent-escape, or empty IDNA-dot authority), mixed Latin+Cyrillic/Greek script inside a single
//! host label, userinfo, a lookalike authority delimiter, or a hidden/format/control character in
//! its destination is unlinked (or shown as code); a bare URL immediately after an odd run of
//! backslashes is left as plain text; and a text with any link reference definition, or whose
//! output reads back with different link destinations or labels than `prepare` wrote, is shown as
//! plain text.
//!
//! Known intentional limits and trade-offs: bare host words without a scheme or path
//! (`paypal.com`, `paypal.com:443`, `Node.js`), host segments after a single `/`
//! (`/River.app/Contents`, `Login/paypal.com/login`), schemeless non-ASCII-TLD prose
//! (`пример.рф/login`), and whole-script homoglyph hosts whose label equals the destination
//! (e.g. all-Cyrillic `раураӏ.com`) remain live by design. Conversely, some honest labels such as
//! `ASP.NET#routing`, `Socket.IO#emit`, `5.10.0.1/amd64`, and narrow-space-separated
//! `https://example.com\u{202F}docs` are unlinked as accepted false positives.
//!
//! What differs from the web UI because this renders markdown with another engine: the web
//! rewrites the HTML it generated, this rewrites the markdown source (found with the parser's
//! source offsets) and the widget draws the result, with its own autolinking turned off: a bare
//! URL is a link only where `prepare` wrote one. An unlinked label is its visible text with
//! punctuation escaped (emphasis inside it is dropped), a pasted URL that must not be a link is
//! shown as inline code (fenced longer than any backtick run in the message), and a `\` in a
//! URL is refused (a browser reads it as `/`).

use pulldown_cmark::{CowStr, Event, LinkType, Options, Parser, Tag, TagEnd};

use super::model;
use super::share_link::{self, parse_share_link};
use super::visual_fold::{is_display_hidden, is_format_or_control};
use crate::address::current_authority;

/// Most rewrites made to one text. Past it [`prepare`] gives up (`None`) and the caller shows
/// the text as plain text: handing the widget the unchanged source would switch every
/// protection here off.
const MAX_REWRITES: usize = 50;
/// Longest prepared text (twice `markdown::MAX_SOURCE_BYTES`). A reference definition used many
/// times expands a short text into many long links; past this [`prepare`] gives up.
const MAX_OUTPUT_BYTES: usize = 8192;
/// Longest whitespace-free run examined as a bare link candidate (the web UI's
/// `MAX_BARE_LINK_CANDIDATE_LEN`).
const MAX_CANDIDATE_LEN: usize = share_link::MAX_SHARE_LINK_LEN + 128;

/// The options the widget parses with (`rune_kit`'s markdown parser), so both see the same
/// links.
pub(super) fn options() -> Options {
    Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS
}

/// `src` rewritten so its links to Freenet apps behave as in the web UI (see the module docs).
/// Cheap, and `src` is returned as it is when nothing needs changing. Call it only on text
/// that passed `markdown::is_cheap`.
///
/// `None` means the text is too complex to make safe (more than [`MAX_REWRITES`] rewrites, a
/// result past [`MAX_OUTPUT_BYTES`], overlapping edits): the caller must show it as plain text,
/// never as the unprepared markdown.
///
/// For text the widget draws without its HTML (a message). A link's label is checked as the
/// reader will see it, so text drawn with its HTML needs [`prepare_showing_html`].
pub fn prepare(src: &str) -> Option<String> {
    prepare_with(src, false)
}

/// [`prepare`] for text the widget draws with its HTML as text (a room's description).
pub fn prepare_showing_html(src: &str) -> Option<String> {
    prepare_with(src, true)
}

fn prepare_with(src: &str, html_drawn: bool) -> Option<String> {
    let (edits, kept) = rewrites(src, html_drawn)?;
    if edits.is_empty() && !src.contains('|') && !src.chars().any(is_stripped_label_format) {
        return Some(src.to_owned());
    }
    // What the links in the output must be: the ones kept as written, and the ones the edits
    // wrote (each edit parsed on its own), matched by destination, visible label, non-HTML text,
    // link title, and nested image titles.
    let mut expected = kept;
    for e in &edits {
        for summary in link_summaries(&e.text, html_drawn) {
            expected.push(summary.strip_format());
        }
    }
    expected.sort();
    let out = strip_label_format(&apply(src, edits)?);
    // The output is parsed again, as the widget will. Text that reads differently next to what
    // we wrote around it (a `[label](<dest>)` right after a `]` or `\` becoming a reference
    // link or pulling earlier words into its label, a definition turning a shortcut into a
    // link) shows up as a different link or label than we wrote.
    let mut got = link_summaries(&out, html_drawn);
    got.sort();
    (got == expected && !has_definitions(&out) && !has_table_like_paragraph(&out)).then_some(out)
}

/// Whether some paragraph of `md` has a line the widget would take as a table row (see
/// [`starts_like_table_row`]). Run on the OUTPUT too: removing format characters from a label
/// can leave a line blank and put a `|` line first in a paragraph that was not one before.
fn has_table_like_paragraph(md: &str) -> bool {
    let mut starts = Vec::new();
    for (ev, r) in Parser::new_ext(md, options()).into_offset_iter() {
        if matches!(ev, Event::Start(Tag::Paragraph)) {
            starts.push(r);
        }
    }
    starts
        .iter()
        .any(|r| md[r.clone()].lines().any(starts_like_table_row))
}

/// Control and format characters stripped from link labels (bidi overrides, zero-width spaces,
/// soft hyphens), excluding whitespace formatting (`\n`, `\r`, `\t`).
fn is_stripped_label_format(c: char) -> bool {
    is_format_or_control(c) && !matches!(c, '\n' | '\r' | '\t')
}

fn strip_label_text_format(text: &str) -> String {
    text.chars()
        .filter(|&c| !is_stripped_label_format(c))
        .collect()
}

/// `md` without raw control and format characters inside its links, as a belt-and-suspenders pass
/// alongside [`rewrite_link`] (which also strips entity-encoded format characters from labels).
/// The web UI's sanitiser drops them from the whole rendered text; here only links are touched,
/// which leaves the joiners of emoji sequences elsewhere alone.
fn strip_label_format(md: &str) -> String {
    if !md.chars().any(is_stripped_label_format) {
        return md.to_owned();
    }
    let ranges: Vec<std::ops::Range<usize>> = Parser::new_ext(md, options())
        .into_offset_iter()
        .filter_map(|(ev, r)| matches!(ev, Event::Start(Tag::Link { .. })).then_some(r))
        .collect();
    let mut out = String::with_capacity(md.len());
    for (i, c) in md.char_indices() {
        if !(is_stripped_label_format(c) && ranges.iter().any(|r| r.contains(&i))) {
            out.push(c);
        }
    }
    out
}

/// Per-link attributes verified by [`prepare_with`] across round-trip re-parsing in both message
/// (`html_drawn = false`) and description (`html_drawn = true`) modes.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct LinkSummary {
    dest: String,
    label: String,
    without_html: String,
    title: String,
    img_titles: Vec<String>,
}

impl LinkSummary {
    fn strip_format(self) -> Self {
        Self {
            dest: self.dest,
            label: strip_label_text_format(&self.label),
            without_html: strip_label_text_format(&self.without_html),
            title: strip_label_text_format(&self.title),
            img_titles: self
                .img_titles
                .into_iter()
                .map(|t| strip_label_text_format(&t))
                .collect(),
        }
    }
}

/// [`LinkSummary`] for every link in `md`, collecting labels and titles the same way
/// [`Link::child`] does so the round-trip check catches any shift in destination, visible text,
/// inline-HTML boundaries, link title, or nested image titles.
fn link_summaries(md: &str, html_drawn: bool) -> Vec<LinkSummary> {
    let mut out = Vec::new();
    let mut stack: Vec<LinkSummary> = Vec::new();
    for ev in Parser::new_ext(md, options()) {
        match ev {
            Event::Start(Tag::Link {
                dest_url, title, ..
            }) => {
                stack.push(LinkSummary {
                    dest: dest_url.into_string(),
                    label: String::new(),
                    without_html: String::new(),
                    title: title.into_string(),
                    img_titles: Vec::new(),
                });
            }
            Event::End(TagEnd::Link) => {
                if let Some(done) = stack.pop() {
                    out.push(done);
                }
            }
            Event::Text(t) | Event::Code(t) => {
                for s in &mut stack {
                    s.label.push_str(&t);
                    s.without_html.push_str(&t);
                }
            }
            Event::InlineHtml(t) if html_drawn => {
                for s in &mut stack {
                    s.label.push_str(&t);
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                for s in &mut stack {
                    s.label.push('\n');
                    s.without_html.push('\n');
                }
            }
            Event::Start(Tag::Image { title, .. }) if !title.is_empty() => {
                for s in &mut stack {
                    s.img_titles.push(title.to_string());
                }
            }
            _ => {}
        }
    }
    out
}

/// Whether `md` has a link reference definition (`[label]: dest`), which can turn any
/// bracketed text, ours included, into a link elsewhere. (A footnote-style `[^x]:` line is not
/// one here, since footnotes are off.)
pub(super) fn has_definitions(md: &str) -> bool {
    Parser::new_ext(md, options())
        .reference_definitions()
        .iter()
        .next()
        .is_some()
}

/// One replacement of `src[start..end]`.
struct Edit {
    start: usize,
    end: usize,
    text: String,
}

fn apply(src: &str, mut edits: Vec<Edit>) -> Option<String> {
    edits.sort_by_key(|e| e.start);
    let mut out = String::with_capacity(src.len() + edits.len() * 64);
    let mut cursor = 0;
    for e in edits {
        if e.start < cursor || e.end < e.start || e.end > src.len() {
            // Overlapping edits cannot happen by construction; never guess if they do.
            return None;
        }
        out.push_str(&src[cursor..e.start]);
        out.push_str(&e.text);
        cursor = e.end;
        if out.len() > MAX_OUTPUT_BYTES {
            return None;
        }
    }
    out.push_str(&src[cursor..]);
    (out.len() <= MAX_OUTPUT_BYTES).then_some(out)
}

/// A link found in the source, collected from its parser events.
struct Link {
    range: std::ops::Range<usize>,
    kind: LinkType,
    dest: String,
    title: String,
    /// The label as the reader sees it: text, code and image alt text, a line break as `\n`, and
    /// HTML as it is written where `html_drawn`.
    text: String,
    /// Whether the widget draws HTML as text (see [`prepare_showing_html`]).
    html_drawn: bool,
    /// Where in `text` the HTML is.
    html: Vec<std::ops::Range<usize>>,
    /// Whether the label is nothing but text (no emphasis, code, image or break).
    plain_only: bool,
    /// Source range of the label's content.
    label_start: Option<usize>,
    label_end: usize,
    /// Tooltips of images inside the label.
    img_titles: Vec<String>,
    /// Whether another link (an autolink) sits inside the label.
    nested: bool,
    /// `LinkSummary` entries for links nested inside the label.
    inner_links: Vec<LinkSummary>,
    /// Open nested links while collecting children.
    inner_stack: Vec<LinkSummary>,
}

impl Link {
    fn new(
        range: std::ops::Range<usize>,
        kind: LinkType,
        dest: CowStr,
        title: CowStr,
        html_drawn: bool,
    ) -> Self {
        Link {
            range,
            kind,
            dest: dest.into_string(),
            title: title.into_string(),
            text: String::new(),
            html_drawn,
            html: Vec::new(),
            plain_only: true,
            label_start: None,
            label_end: 0,
            img_titles: Vec::new(),
            nested: false,
            inner_links: Vec::new(),
            inner_stack: Vec::new(),
        }
    }

    fn child(&mut self, ev: &Event, range: &std::ops::Range<usize>) {
        self.label_start = Some(self.label_start.map_or(range.start, |s| s.min(range.start)));
        self.label_end = self.label_end.max(range.end);
        match ev {
            Event::Text(t) => {
                self.text.push_str(t);
                for s in &mut self.inner_stack {
                    s.label.push_str(t);
                    s.without_html.push_str(t);
                }
            }
            Event::Code(t) => {
                self.text.push_str(t);
                for s in &mut self.inner_stack {
                    s.label.push_str(t);
                    s.without_html.push_str(t);
                }
                self.plain_only = false;
            }
            Event::InlineHtml(t) if self.html_drawn => {
                let start = self.text.len();
                self.text.push_str(t);
                self.html.push(start..self.text.len());
                for s in &mut self.inner_stack {
                    s.label.push_str(t);
                }
                self.plain_only = false;
            }
            Event::SoftBreak | Event::HardBreak => {
                self.text.push('\n');
                for s in &mut self.inner_stack {
                    s.label.push('\n');
                    s.without_html.push('\n');
                }
                self.plain_only = false;
            }
            Event::Start(Tag::Link {
                dest_url, title, ..
            }) => {
                self.inner_stack.push(LinkSummary {
                    dest: dest_url.to_string(),
                    label: String::new(),
                    without_html: String::new(),
                    title: title.to_string(),
                    img_titles: Vec::new(),
                });
                self.nested = true;
                self.plain_only = false;
            }
            Event::End(TagEnd::Link) => {
                if let Some(done) = self.inner_stack.pop() {
                    self.inner_links.push(done);
                }
                self.plain_only = false;
            }
            Event::Start(Tag::Image { title, .. }) => {
                if !title.is_empty() {
                    let t = title.to_string();
                    for s in &mut self.inner_stack {
                        s.img_titles.push(t.clone());
                    }
                    self.img_titles.push(t);
                }
                self.plain_only = false;
            }
            _ => self.plain_only = false,
        }
    }

    /// The label without its HTML, when it has any drawn: a tag in the middle of an address
    /// (`bank.<b></b>example/login`) must not keep the address from being recognised.
    fn text_without_html(&self) -> Option<String> {
        (!self.html.is_empty()).then(|| {
            let mut out = String::with_capacity(self.text.len());
            let mut at = 0;
            for r in &self.html {
                out.push_str(&self.text[at..r.start]);
                at = r.end;
            }
            out.push_str(&self.text[at..]);
            out
        })
    }
}

/// The edits `prepare` makes and the `LinkSummary` list of the links it leaves as written, `None`
/// when there are more than [`MAX_REWRITES`] edits or the text has a reference definition
/// (chat messages have none in practice, and one can redirect any `[bracketed]` text).
fn rewrites(src: &str, html_drawn: bool) -> Option<(Vec<Edit>, Vec<LinkSummary>)> {
    let lower = src.to_ascii_lowercase();
    if !src.contains(['[', '<'])
        && !lower.contains("freenet:")
        && !lower.contains("://")
        && !lower.contains("www.")
    {
        return Some((Vec::new(), Vec::new()));
    }
    if has_definitions(src) {
        return None;
    }
    let mut edits = Vec::new();
    let mut kept: Vec<LinkSummary> = Vec::new();
    let ticks = longest_backtick_run(src);
    // Source ranges of text rendered as plain prose: not code, not inside a link or an image.
    let mut prose: Vec<(usize, usize)> = Vec::new();
    let mut link: Option<Link> = None;
    // Links opened inside `link` (an autolink in a label): the label goes on across them, and
    // the outer link ends at its own closing event, not at theirs.
    let mut inner_links = 0usize;
    let (mut in_image, mut in_code_block) = (0usize, false);
    let mut containers = 0usize;
    for (ev, range) in Parser::new_ext(src, options()).into_offset_iter() {
        if let Some(l) = link.as_mut() {
            if matches!(ev, Event::Start(Tag::Link { .. })) {
                inner_links += 1;
                l.child(&ev, &range);
            } else if matches!(ev, Event::End(TagEnd::Link)) && inner_links > 0 {
                inner_links -= 1;
                l.child(&ev, &range);
            } else if matches!(ev, Event::End(TagEnd::Link)) {
                let done = link.take().expect("checked above");
                match rewrite_link(&done, src) {
                    Some(text) => edits.push(Edit {
                        start: done.range.start,
                        end: done.range.end,
                        text,
                    }),
                    None => {
                        let without_html = done
                            .text_without_html()
                            .unwrap_or_else(|| done.text.clone());
                        kept.push(
                            LinkSummary {
                                dest: done.dest,
                                label: done.text,
                                without_html,
                                title: done.title,
                                img_titles: done.img_titles,
                            }
                            .strip_format(),
                        );
                        for inner in done.inner_links {
                            kept.push(inner.strip_format());
                        }
                    }
                }
            } else {
                l.child(&ev, &range);
            }
            continue;
        }
        match ev {
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                title,
                ..
            }) => link = Some(Link::new(range, link_type, dest_url, title, html_drawn)),
            Event::Start(Tag::Image { .. }) => in_image += 1,
            Event::End(TagEnd::Image) => in_image = in_image.saturating_sub(1),
            // The widget parses a paragraph that starts with `|` again, as a table, with its
            // own code (splitting at `|` even inside a code span). Whatever it would find
            // there, we have not checked: such a paragraph (pulldown did not make it a
            // table, or it would not be a paragraph) is plain text.
            Event::Start(Tag::Paragraph) => {
                if src[range.clone()].lines().any(starts_like_table_row) {
                    return None;
                }
            }
            Event::Start(Tag::BlockQuote(_) | Tag::List(_) | Tag::Item) => containers += 1,
            Event::End(TagEnd::BlockQuote(_) | TagEnd::List(_) | TagEnd::Item) => {
                containers = containers.saturating_sub(1)
            }
            Event::Start(Tag::CodeBlock(_)) => in_code_block = true,
            Event::End(TagEnd::CodeBlock) => in_code_block = false,
            // A backslash escape leaves the backslash itself between two text events, so a
            // run that crosses one (`http://h/x\_y`) is still one run of prose.
            Event::Text(_) if in_image == 0 && !in_code_block => match prose.last_mut() {
                Some(last)
                    if last.1 == range.start
                        || (last.1 + 1 == range.start && src.as_bytes()[last.1] == b'\\') =>
                {
                    last.1 = range.end
                }
                _ => prose.push((range.start, range.end)),
            },
            _ => {}
        }
        if edits.len() > MAX_REWRITES {
            return None;
        }
    }
    // (No further check on a pipe elsewhere in the last paragraph: the widget re-parses it as a
    // table only when its FIRST line, trimmed, starts with `|` (rune-kit `pending_table`), which
    // `starts_like_table_row` above rejects for every line of every paragraph. A pipe anywhere
    // else, as in `docs | https://freenet.org`, is ordinary text and its links are kept.)
    bare_links(src, &prose, ticks, &mut edits);
    (edits.len() <= MAX_REWRITES).then_some((edits, kept))
}

/// Whether a line is one the widget's table parser would take as a row: after trimming
/// whitespace (Unicode: NBSP, U+3000, U+0085, VT, FF …) and block-quote markers it starts with
/// `|`. Mirrors rune-kit `markdown/parser.rs` (`pending_table`, which uses `trim_start`/`trim`);
/// keep the two the same.
fn starts_like_table_row(line: &str) -> bool {
    line.trim_start_matches(|c: char| c.is_whitespace() || c == '>')
        .starts_with('|')
}

/// What the whole link `[label](dest)` becomes, `None` to leave it as it is.
fn rewrite_link(l: &Link, src: &str) -> Option<String> {
    // Mention chips are this app's own links (a scheme drawn at random per run, so a message
    // cannot forge one): never rewritten, never unlinked.
    if l.dest
        .strip_prefix(model::mention_scheme())
        .is_some_and(|rest| rest.starts_with(':'))
    {
        return None;
    }
    if l.kind == LinkType::Email {
        return None;
    }
    let label = l.text.as_str();
    // The label's markdown: its own source when that is safe to move (no backslash escapes to
    // misread and no stripped format characters, including HTML entities like `&shy;` or
    // `&#x202E;`), else its stripped text escaped.
    let label_has_format = label.chars().any(is_stripped_label_format);
    let label_md = || {
        if label_has_format {
            return escape_md(&strip_label_text_format(label));
        }
        match l.label_start {
            Some(a) if l.kind != LinkType::Autolink && !l.nested => src
                .get(a..l.label_end)
                .filter(|s| !s.contains(['\\', '\n', '\r']) && !s.is_empty())
                .map_or_else(|| escape_md(label), str::to_owned),
            _ => escape_md(label),
        }
    };
    // keep in sync with `finalize_anchors` (the share-link step): a share link as the label's
    // whole visible text opens that webapp on the reader's node; the hidden href is ignored.
    if l.plain_only
        && let Some(target) = parse_share_link(label)
    {
        return Some(link_md(&label_md(), &node_url(&target.local_path())));
    }
    // A destination a browser may read differently from how it is written (`\` is `/`), or
    // that no link can have (empty/malformed authority like `https:///host` or `https://:80/`,
    // userinfo like `https://a@b/`, lookalike authority delimiters, or hidden/format characters):
    // never linked, so host and contract checks below can trust it.
    if l.dest.chars().any(is_unsafe_dest_char) || has_unsafe_dest_authority(&l.dest) {
        return Some(unlinked_md(label));
    }
    if misleads(l, label) || l.text_without_html().is_some_and(|t| misleads(l, &t)) {
        return Some(unlinked_md(label));
    }
    let new_dest = rewrite_dest(&l.dest);
    let new_label = if l.dest == label {
        beautify_freenet_label(&l.dest).map(|b| escape_md(&b))
    } else {
        None
    };
    let dest = new_dest.as_deref().unwrap_or(&l.dest);
    // Only web pages open from the app; any other link is shown as its text.
    if !(starts_with_ci(dest, "http://") || starts_with_ci(dest, "https://")) {
        return Some(unlinked_md(label));
    }
    if new_dest.is_none() && new_label.is_none() {
        // A link with another link in its label is flattened to one, so the inner one (any
        // scheme) does not survive. A label or title whose decoded text holds a stripped format
        // character (raw or entity-encoded, such as `&shy;` or `&#x202E;`) is rewritten stripped
        // so entities cannot reach the widget or fail the round-trip check.
        // Raw format characters in titles are stripped by `strip_label_format` and verified by
        // `LinkSummary` + `has_table_like_paragraph`; only entity-encoded format characters (which
        // require `&` in the link source) need rewriting here so entities cannot bypass stripping.
        let title_has_entity_format = (l.title.chars().any(is_stripped_label_format)
            || l.img_titles
                .iter()
                .any(|t| t.chars().any(is_stripped_label_format)))
            && src[l.range.clone()].contains('&');
        if l.nested || label_has_format || title_has_entity_format {
            return Some(link_md(&escape_md(&strip_label_text_format(label)), dest));
        }
        return None;
    }
    Some(link_md(&new_label.unwrap_or_else(label_md), dest))
}

/// Whether `label`, a reading of the label of `l`, says the link goes somewhere it does not.
fn misleads(l: &Link, label: &str) -> bool {
    // keep in sync with `finalize_anchors` (the node-destination step).
    let title = (!l.title.is_empty()).then_some(l.title.as_str());
    let bare_same = l.dest == label || (label.contains('|') && l.dest == label.replace('|', "%7C"));
    let bare_scheme = bare_same && has_scheme_and_authority(label);
    let bare_www = starts_with_ci(label, "www.")
        && l.dest.strip_prefix("http://").is_some_and(|rest| {
            rest == label || (label.contains('|') && rest == label.replace('|', "%7C"))
        });
    if let Some(dest_id) = node_destination(Some(&l.dest)) {
        // A pasted absolute URL (its text IS the href) shows where it goes, so its label is not
        // checked, unless its destination is unknown and something in it hides where it lands.
        // For a known contract (`Some(id)`), a non-bare label or title must not name an external
        // web host (only share/web-contract URLs for that same contract are allowed). For an
        // unknown `Some(None)` destination (such as an external URL that merely contains
        // `/contract/web/` in its query or fragment), check host mismatches against `&l.dest`.
        let host_mismatch = |text: &str| match dest_id.as_deref() {
            Some(id) => label_names_another_host_or_contract(text, None, Some(id)),
            None => label_names_another_host(text, &l.dest),
        };
        if bare_scheme {
            (dest_id.is_none() && !plain_absolute_url(label))
                || pasted_url_poses_before_its_path(label)
                || title
                    .into_iter()
                    .chain(l.img_titles.iter().map(String::as_str))
                    .any(|t| {
                        label_contradicts_destination(t, None, &[], dest_id.clone())
                            || label_rooms_contradict_destination(&[t], &l.dest)
                            || host_mismatch(t)
                    })
        } else {
            let texts: Vec<&str> = std::iter::once(label)
                .chain(title)
                .chain(l.img_titles.iter().map(String::as_str))
                .collect();
            label_contradicts_destination(label, title, &l.img_titles, dest_id.clone())
                || label_rooms_contradict_destination(&texts, &l.dest)
                || texts.iter().any(|&t| host_mismatch(t))
        }
    } else if bare_scheme || bare_www {
        pasted_url_poses_before_its_path(&l.dest)
            || title
                .into_iter()
                .chain(l.img_titles.iter().map(String::as_str))
                .any(|t| {
                    label_contradicts_destination(t, None, &[], None)
                        || label_names_another_host(t, &l.dest)
                })
    } else {
        // Stricter than the web UI, which leaves such a link live: a label that names a
        // contract (or a `freenet:` id) and a destination that is not on the node, as
        // `[freenet:<A>](https://evil.example/)` with the id mangled, or a node URL as the
        // label of an external page. Nothing here opens it on the node, so the label is a
        // claim nothing backs: show it as text.
        label_contradicts_destination(label, title, &l.img_titles, None)
            || std::iter::once(label)
                .chain(title)
                .chain(l.img_titles.iter().map(String::as_str))
                .any(|t| label_names_another_host(t, &l.dest))
    }
}

/// Fold enclosed (circled/squared) Latin letters to ASCII before symbol splitting so labels like
/// `ⓟⓐⓨⓟⓐⓛ.com/login` are read as letters rather than word separators.
fn fold_enclosed_alnum(c: char) -> Option<char> {
    let cp = u32::from(c);
    let offset = if (0x24B6..=0x24CF).contains(&cp) {
        cp - 0x24B6
    } else if (0x24D0..=0x24E9).contains(&cp) {
        cp - 0x24D0
    } else if (0x1F130..=0x1F149).contains(&cp) {
        cp - 0x1F130
    } else if (0x1F150..=0x1F169).contains(&cp) {
        cp - 0x1F150
    } else if (0x1F170..=0x1F189).contains(&cp) {
        cp - 0x1F170
    } else {
        return None;
    };
    char::from_u32(u32::from(b'a') + offset)
}

/// Visible symbol blocks that `visual_fold::is_display_hidden` strips for nicknames (arrows,
/// emoji, geometric shapes, dingbats, technical symbols), excluding enclosed Latin letters folded
/// by [`fold_enclosed_alnum`]. In a link label these visually separate words
/// (`click→www.paypal.com`, `see 👉example.com/docs`) rather than gluing them together.
fn is_visible_symbol(c: char) -> bool {
    if fold_enclosed_alnum(c).is_some() {
        return false;
    }
    matches!(
        u32::from(c),
        0x00A9 | 0x00AE
            | 0x203C | 0x2049
            | 0x2122 | 0x2139
            | 0x2190..=0x21FF
            | 0x2300..=0x23FF
            | 0x2460..=0x24FF
            | 0x25A0..=0x27BF
            | 0x2900..=0x297F
            | 0x2B00..=0x2BFF
            | 0x3030 | 0x303D | 0x3297 | 0x3299
            | 0x066D | 0x06DE | 0xA673
            | 0x10100..=0x101FC
            | 0xFFED..=0xFFEE
            | 0x1FB00..=0x1FBFF
            | 0x1CC00..=0x1CEBF
            | 0x1F000..=0x1FAFF
    )
}

/// Narrow spaces that draw as small gaps between words (`Sign in at www.paypal.com`,
/// `see example.com/a`) but can also split URL punctuation or host tokens (`https: //paypal.com`,
/// `w ww.paypal.com`).
fn is_narrow_space(c: char) -> bool {
    matches!(
        c,
        '\u{2005}' | '\u{2006}' | '\u{2008}' | '\u{2009}' | '\u{200A}' | '\u{202F}' | '\u{205F}'
    )
}

/// Blank filler glyphs and private-use code points that `visual_ascii` strips: checked both as
/// word separators (`Visit⠀www.paypal.com`) and as dropped characters (`w⠀ww.paypal.com`).
/// Kept in sync with the blank filler list in `visual_fold::is_display_hidden`.
fn is_blank_glyph_or_pua(c: char) -> bool {
    matches!(
        u32::from(c),
        0x115F
            | 0x1160
            | 0x2800
            | 0x3164
            | 0xFFA0
            | 0xE000..=0xF8FF
            | 0xF0000..=0xFFFFD
            | 0x100000..=0x10FFFD
    )
}

/// Characters checked both as word separators and as dropped/collapsed characters in link labels:
/// narrow spaces, blank/PUA glyphs, stripped control/format characters (including whitespace
/// controls U+000B, U+000C, U+0085), and Unicode line/paragraph separators (U+2028, U+2029).
fn is_collapsible_sep(c: char) -> bool {
    is_narrow_space(c)
        || is_blank_glyph_or_pua(c)
        || is_stripped_label_format(c)
        || matches!(c, '\u{2028}' | '\u{2029}')
}

/// Unicode 15.0.0 `Me`/`Mn` combining marks (1998 code points in 343 sorted, non-overlapping
/// ranges). Regenerate with Python `unicodedata` (`category(chr(cp)) in ('Mn', 'Me')`);
/// `unicode_mark_tables_are_well_formed` guards ordering, disjointness, and counts.
const COMBINING_MARK_RANGES: &[(u32, u32)] = &[
    (0x0300, 0x036F),
    (0x0483, 0x0489),
    (0x0591, 0x05BD),
    (0x05BF, 0x05BF),
    (0x05C1, 0x05C2),
    (0x05C4, 0x05C5),
    (0x05C7, 0x05C7),
    (0x0610, 0x061A),
    (0x064B, 0x065F),
    (0x0670, 0x0670),
    (0x06D6, 0x06DC),
    (0x06DF, 0x06E4),
    (0x06E7, 0x06E8),
    (0x06EA, 0x06ED),
    (0x0711, 0x0711),
    (0x0730, 0x074A),
    (0x07A6, 0x07B0),
    (0x07EB, 0x07F3),
    (0x07FD, 0x07FD),
    (0x0816, 0x0819),
    (0x081B, 0x0823),
    (0x0825, 0x0827),
    (0x0829, 0x082D),
    (0x0859, 0x085B),
    (0x0898, 0x089F),
    (0x08CA, 0x08E1),
    (0x08E3, 0x0902),
    (0x093A, 0x093A),
    (0x093C, 0x093C),
    (0x0941, 0x0948),
    (0x094D, 0x094D),
    (0x0951, 0x0957),
    (0x0962, 0x0963),
    (0x0981, 0x0981),
    (0x09BC, 0x09BC),
    (0x09C1, 0x09C4),
    (0x09CD, 0x09CD),
    (0x09E2, 0x09E3),
    (0x09FE, 0x09FE),
    (0x0A01, 0x0A02),
    (0x0A3C, 0x0A3C),
    (0x0A41, 0x0A42),
    (0x0A47, 0x0A48),
    (0x0A4B, 0x0A4D),
    (0x0A51, 0x0A51),
    (0x0A70, 0x0A71),
    (0x0A75, 0x0A75),
    (0x0A81, 0x0A82),
    (0x0ABC, 0x0ABC),
    (0x0AC1, 0x0AC5),
    (0x0AC7, 0x0AC8),
    (0x0ACD, 0x0ACD),
    (0x0AE2, 0x0AE3),
    (0x0AFA, 0x0AFF),
    (0x0B01, 0x0B01),
    (0x0B3C, 0x0B3C),
    (0x0B3F, 0x0B3F),
    (0x0B41, 0x0B44),
    (0x0B4D, 0x0B4D),
    (0x0B55, 0x0B56),
    (0x0B62, 0x0B63),
    (0x0B82, 0x0B82),
    (0x0BC0, 0x0BC0),
    (0x0BCD, 0x0BCD),
    (0x0C00, 0x0C00),
    (0x0C04, 0x0C04),
    (0x0C3C, 0x0C3C),
    (0x0C3E, 0x0C40),
    (0x0C46, 0x0C48),
    (0x0C4A, 0x0C4D),
    (0x0C55, 0x0C56),
    (0x0C62, 0x0C63),
    (0x0C81, 0x0C81),
    (0x0CBC, 0x0CBC),
    (0x0CBF, 0x0CBF),
    (0x0CC6, 0x0CC6),
    (0x0CCC, 0x0CCD),
    (0x0CE2, 0x0CE3),
    (0x0D00, 0x0D01),
    (0x0D3B, 0x0D3C),
    (0x0D41, 0x0D44),
    (0x0D4D, 0x0D4D),
    (0x0D62, 0x0D63),
    (0x0D81, 0x0D81),
    (0x0DCA, 0x0DCA),
    (0x0DD2, 0x0DD4),
    (0x0DD6, 0x0DD6),
    (0x0E31, 0x0E31),
    (0x0E34, 0x0E3A),
    (0x0E47, 0x0E4E),
    (0x0EB1, 0x0EB1),
    (0x0EB4, 0x0EBC),
    (0x0EC8, 0x0ECE),
    (0x0F18, 0x0F19),
    (0x0F35, 0x0F35),
    (0x0F37, 0x0F37),
    (0x0F39, 0x0F39),
    (0x0F71, 0x0F7E),
    (0x0F80, 0x0F84),
    (0x0F86, 0x0F87),
    (0x0F8D, 0x0F97),
    (0x0F99, 0x0FBC),
    (0x0FC6, 0x0FC6),
    (0x102D, 0x1030),
    (0x1032, 0x1037),
    (0x1039, 0x103A),
    (0x103D, 0x103E),
    (0x1058, 0x1059),
    (0x105E, 0x1060),
    (0x1071, 0x1074),
    (0x1082, 0x1082),
    (0x1085, 0x1086),
    (0x108D, 0x108D),
    (0x109D, 0x109D),
    (0x135D, 0x135F),
    (0x1712, 0x1714),
    (0x1732, 0x1733),
    (0x1752, 0x1753),
    (0x1772, 0x1773),
    (0x17B4, 0x17B5),
    (0x17B7, 0x17BD),
    (0x17C6, 0x17C6),
    (0x17C9, 0x17D3),
    (0x17DD, 0x17DD),
    (0x180B, 0x180D),
    (0x180F, 0x180F),
    (0x1885, 0x1886),
    (0x18A9, 0x18A9),
    (0x1920, 0x1922),
    (0x1927, 0x1928),
    (0x1932, 0x1932),
    (0x1939, 0x193B),
    (0x1A17, 0x1A18),
    (0x1A1B, 0x1A1B),
    (0x1A56, 0x1A56),
    (0x1A58, 0x1A5E),
    (0x1A60, 0x1A60),
    (0x1A62, 0x1A62),
    (0x1A65, 0x1A6C),
    (0x1A73, 0x1A7C),
    (0x1A7F, 0x1A7F),
    (0x1AB0, 0x1ACE),
    (0x1B00, 0x1B03),
    (0x1B34, 0x1B34),
    (0x1B36, 0x1B3A),
    (0x1B3C, 0x1B3C),
    (0x1B42, 0x1B42),
    (0x1B6B, 0x1B73),
    (0x1B80, 0x1B81),
    (0x1BA2, 0x1BA5),
    (0x1BA8, 0x1BA9),
    (0x1BAB, 0x1BAD),
    (0x1BE6, 0x1BE6),
    (0x1BE8, 0x1BE9),
    (0x1BED, 0x1BED),
    (0x1BEF, 0x1BF1),
    (0x1C2C, 0x1C33),
    (0x1C36, 0x1C37),
    (0x1CD0, 0x1CD2),
    (0x1CD4, 0x1CE0),
    (0x1CE2, 0x1CE8),
    (0x1CED, 0x1CED),
    (0x1CF4, 0x1CF4),
    (0x1CF8, 0x1CF9),
    (0x1DC0, 0x1DFF),
    (0x20D0, 0x20F0),
    (0x2CEF, 0x2CF1),
    (0x2D7F, 0x2D7F),
    (0x2DE0, 0x2DFF),
    (0x302A, 0x302D),
    (0x3099, 0x309A),
    (0xA66F, 0xA672),
    (0xA674, 0xA67D),
    (0xA69E, 0xA69F),
    (0xA6F0, 0xA6F1),
    (0xA802, 0xA802),
    (0xA806, 0xA806),
    (0xA80B, 0xA80B),
    (0xA825, 0xA826),
    (0xA82C, 0xA82C),
    (0xA8C4, 0xA8C5),
    (0xA8E0, 0xA8F1),
    (0xA8FF, 0xA8FF),
    (0xA926, 0xA92D),
    (0xA947, 0xA951),
    (0xA980, 0xA982),
    (0xA9B3, 0xA9B3),
    (0xA9B6, 0xA9B9),
    (0xA9BC, 0xA9BD),
    (0xA9E5, 0xA9E5),
    (0xAA29, 0xAA2E),
    (0xAA31, 0xAA32),
    (0xAA35, 0xAA36),
    (0xAA43, 0xAA43),
    (0xAA4C, 0xAA4C),
    (0xAA7C, 0xAA7C),
    (0xAAB0, 0xAAB0),
    (0xAAB2, 0xAAB4),
    (0xAAB7, 0xAAB8),
    (0xAABE, 0xAABF),
    (0xAAC1, 0xAAC1),
    (0xAAEC, 0xAAED),
    (0xAAF6, 0xAAF6),
    (0xABE5, 0xABE5),
    (0xABE8, 0xABE8),
    (0xABED, 0xABED),
    (0xFB1E, 0xFB1E),
    (0xFE00, 0xFE0F),
    (0xFE20, 0xFE2F),
    (0x101FD, 0x101FD),
    (0x102E0, 0x102E0),
    (0x10376, 0x1037A),
    (0x10A01, 0x10A03),
    (0x10A05, 0x10A06),
    (0x10A0C, 0x10A0F),
    (0x10A38, 0x10A3A),
    (0x10A3F, 0x10A3F),
    (0x10AE5, 0x10AE6),
    (0x10D24, 0x10D27),
    (0x10EAB, 0x10EAC),
    (0x10EFD, 0x10EFF),
    (0x10F46, 0x10F50),
    (0x10F82, 0x10F85),
    (0x11001, 0x11001),
    (0x11038, 0x11046),
    (0x11070, 0x11070),
    (0x11073, 0x11074),
    (0x1107F, 0x11081),
    (0x110B3, 0x110B6),
    (0x110B9, 0x110BA),
    (0x110C2, 0x110C2),
    (0x11100, 0x11102),
    (0x11127, 0x1112B),
    (0x1112D, 0x11134),
    (0x11173, 0x11173),
    (0x11180, 0x11181),
    (0x111B6, 0x111BE),
    (0x111C9, 0x111CC),
    (0x111CF, 0x111CF),
    (0x1122F, 0x11231),
    (0x11234, 0x11234),
    (0x11236, 0x11237),
    (0x1123E, 0x1123E),
    (0x11241, 0x11241),
    (0x112DF, 0x112DF),
    (0x112E3, 0x112EA),
    (0x11300, 0x11301),
    (0x1133B, 0x1133C),
    (0x11340, 0x11340),
    (0x11366, 0x1136C),
    (0x11370, 0x11374),
    (0x11438, 0x1143F),
    (0x11442, 0x11444),
    (0x11446, 0x11446),
    (0x1145E, 0x1145E),
    (0x114B3, 0x114B8),
    (0x114BA, 0x114BA),
    (0x114BF, 0x114C0),
    (0x114C2, 0x114C3),
    (0x115B2, 0x115B5),
    (0x115BC, 0x115BD),
    (0x115BF, 0x115C0),
    (0x115DC, 0x115DD),
    (0x11633, 0x1163A),
    (0x1163D, 0x1163D),
    (0x1163F, 0x11640),
    (0x116AB, 0x116AB),
    (0x116AD, 0x116AD),
    (0x116B0, 0x116B5),
    (0x116B7, 0x116B7),
    (0x1171D, 0x1171F),
    (0x11722, 0x11725),
    (0x11727, 0x1172B),
    (0x1182F, 0x11837),
    (0x11839, 0x1183A),
    (0x1193B, 0x1193C),
    (0x1193E, 0x1193E),
    (0x11943, 0x11943),
    (0x119D4, 0x119D7),
    (0x119DA, 0x119DB),
    (0x119E0, 0x119E0),
    (0x11A01, 0x11A0A),
    (0x11A33, 0x11A38),
    (0x11A3B, 0x11A3E),
    (0x11A47, 0x11A47),
    (0x11A51, 0x11A56),
    (0x11A59, 0x11A5B),
    (0x11A8A, 0x11A96),
    (0x11A98, 0x11A99),
    (0x11C30, 0x11C36),
    (0x11C38, 0x11C3D),
    (0x11C3F, 0x11C3F),
    (0x11C92, 0x11CA7),
    (0x11CAA, 0x11CB0),
    (0x11CB2, 0x11CB3),
    (0x11CB5, 0x11CB6),
    (0x11D31, 0x11D36),
    (0x11D3A, 0x11D3A),
    (0x11D3C, 0x11D3D),
    (0x11D3F, 0x11D45),
    (0x11D47, 0x11D47),
    (0x11D90, 0x11D91),
    (0x11D95, 0x11D95),
    (0x11D97, 0x11D97),
    (0x11EF3, 0x11EF4),
    (0x11F00, 0x11F01),
    (0x11F36, 0x11F3A),
    (0x11F40, 0x11F40),
    (0x11F42, 0x11F42),
    (0x13440, 0x13440),
    (0x13447, 0x13455),
    (0x16AF0, 0x16AF4),
    (0x16B30, 0x16B36),
    (0x16F4F, 0x16F4F),
    (0x16F8F, 0x16F92),
    (0x16FE4, 0x16FE4),
    (0x1BC9D, 0x1BC9E),
    (0x1CF00, 0x1CF2D),
    (0x1CF30, 0x1CF46),
    (0x1D167, 0x1D169),
    (0x1D17B, 0x1D182),
    (0x1D185, 0x1D18B),
    (0x1D1AA, 0x1D1AD),
    (0x1D242, 0x1D244),
    (0x1DA00, 0x1DA36),
    (0x1DA3B, 0x1DA6C),
    (0x1DA75, 0x1DA75),
    (0x1DA84, 0x1DA84),
    (0x1DA9B, 0x1DA9F),
    (0x1DAA1, 0x1DAAF),
    (0x1E000, 0x1E006),
    (0x1E008, 0x1E018),
    (0x1E01B, 0x1E021),
    (0x1E023, 0x1E024),
    (0x1E026, 0x1E02A),
    (0x1E08F, 0x1E08F),
    (0x1E130, 0x1E136),
    (0x1E2AE, 0x1E2AE),
    (0x1E2EC, 0x1E2EF),
    (0x1E4EC, 0x1E4EF),
    (0x1E8D0, 0x1E8D6),
    (0x1E944, 0x1E94A),
    (0xE0100, 0xE01EF),
];

/// Unicode 15.0.0 Mc (452 codepoints in 182 sorted ranges).
const SPACING_MARK_RANGES: &[(u32, u32)] = &[
    (0x0903, 0x0903),
    (0x093B, 0x093B),
    (0x093E, 0x0940),
    (0x0949, 0x094C),
    (0x094E, 0x094F),
    (0x0982, 0x0983),
    (0x09BE, 0x09C0),
    (0x09C7, 0x09C8),
    (0x09CB, 0x09CC),
    (0x09D7, 0x09D7),
    (0x0A03, 0x0A03),
    (0x0A3E, 0x0A40),
    (0x0A83, 0x0A83),
    (0x0ABE, 0x0AC0),
    (0x0AC9, 0x0AC9),
    (0x0ACB, 0x0ACC),
    (0x0B02, 0x0B03),
    (0x0B3E, 0x0B3E),
    (0x0B40, 0x0B40),
    (0x0B47, 0x0B48),
    (0x0B4B, 0x0B4C),
    (0x0B57, 0x0B57),
    (0x0BBE, 0x0BBF),
    (0x0BC1, 0x0BC2),
    (0x0BC6, 0x0BC8),
    (0x0BCA, 0x0BCC),
    (0x0BD7, 0x0BD7),
    (0x0C01, 0x0C03),
    (0x0C41, 0x0C44),
    (0x0C82, 0x0C83),
    (0x0CBE, 0x0CBE),
    (0x0CC0, 0x0CC4),
    (0x0CC7, 0x0CC8),
    (0x0CCA, 0x0CCB),
    (0x0CD5, 0x0CD6),
    (0x0CF3, 0x0CF3),
    (0x0D02, 0x0D03),
    (0x0D3E, 0x0D40),
    (0x0D46, 0x0D48),
    (0x0D4A, 0x0D4C),
    (0x0D57, 0x0D57),
    (0x0D82, 0x0D83),
    (0x0DCF, 0x0DD1),
    (0x0DD8, 0x0DDF),
    (0x0DF2, 0x0DF3),
    (0x0F3E, 0x0F3F),
    (0x0F7F, 0x0F7F),
    (0x102B, 0x102C),
    (0x1031, 0x1031),
    (0x1038, 0x1038),
    (0x103B, 0x103C),
    (0x1056, 0x1057),
    (0x1062, 0x1064),
    (0x1067, 0x106D),
    (0x1083, 0x1084),
    (0x1087, 0x108C),
    (0x108F, 0x108F),
    (0x109A, 0x109C),
    (0x1715, 0x1715),
    (0x1734, 0x1734),
    (0x17B6, 0x17B6),
    (0x17BE, 0x17C5),
    (0x17C7, 0x17C8),
    (0x1923, 0x1926),
    (0x1929, 0x192B),
    (0x1930, 0x1931),
    (0x1933, 0x1938),
    (0x1A19, 0x1A1A),
    (0x1A55, 0x1A55),
    (0x1A57, 0x1A57),
    (0x1A61, 0x1A61),
    (0x1A63, 0x1A64),
    (0x1A6D, 0x1A72),
    (0x1B04, 0x1B04),
    (0x1B35, 0x1B35),
    (0x1B3B, 0x1B3B),
    (0x1B3D, 0x1B41),
    (0x1B43, 0x1B44),
    (0x1B82, 0x1B82),
    (0x1BA1, 0x1BA1),
    (0x1BA6, 0x1BA7),
    (0x1BAA, 0x1BAA),
    (0x1BE7, 0x1BE7),
    (0x1BEA, 0x1BEC),
    (0x1BEE, 0x1BEE),
    (0x1BF2, 0x1BF3),
    (0x1C24, 0x1C2B),
    (0x1C34, 0x1C35),
    (0x1CE1, 0x1CE1),
    (0x1CF7, 0x1CF7),
    (0x302E, 0x302F),
    (0xA823, 0xA824),
    (0xA827, 0xA827),
    (0xA880, 0xA881),
    (0xA8B4, 0xA8C3),
    (0xA952, 0xA953),
    (0xA983, 0xA983),
    (0xA9B4, 0xA9B5),
    (0xA9BA, 0xA9BB),
    (0xA9BE, 0xA9C0),
    (0xAA2F, 0xAA30),
    (0xAA33, 0xAA34),
    (0xAA4D, 0xAA4D),
    (0xAA7B, 0xAA7B),
    (0xAA7D, 0xAA7D),
    (0xAAEB, 0xAAEB),
    (0xAAEE, 0xAAEF),
    (0xAAF5, 0xAAF5),
    (0xABE3, 0xABE4),
    (0xABE6, 0xABE7),
    (0xABE9, 0xABEA),
    (0xABEC, 0xABEC),
    (0x11000, 0x11000),
    (0x11002, 0x11002),
    (0x11082, 0x11082),
    (0x110B0, 0x110B2),
    (0x110B7, 0x110B8),
    (0x1112C, 0x1112C),
    (0x11145, 0x11146),
    (0x11182, 0x11182),
    (0x111B3, 0x111B5),
    (0x111BF, 0x111C0),
    (0x111CE, 0x111CE),
    (0x1122C, 0x1122E),
    (0x11232, 0x11233),
    (0x11235, 0x11235),
    (0x112E0, 0x112E2),
    (0x11302, 0x11303),
    (0x1133E, 0x1133F),
    (0x11341, 0x11344),
    (0x11347, 0x11348),
    (0x1134B, 0x1134D),
    (0x11357, 0x11357),
    (0x11362, 0x11363),
    (0x11435, 0x11437),
    (0x11440, 0x11441),
    (0x11445, 0x11445),
    (0x114B0, 0x114B2),
    (0x114B9, 0x114B9),
    (0x114BB, 0x114BE),
    (0x114C1, 0x114C1),
    (0x115AF, 0x115B1),
    (0x115B8, 0x115BB),
    (0x115BE, 0x115BE),
    (0x11630, 0x11632),
    (0x1163B, 0x1163C),
    (0x1163E, 0x1163E),
    (0x116AC, 0x116AC),
    (0x116AE, 0x116AF),
    (0x116B6, 0x116B6),
    (0x11720, 0x11721),
    (0x11726, 0x11726),
    (0x1182C, 0x1182E),
    (0x11838, 0x11838),
    (0x11930, 0x11935),
    (0x11937, 0x11938),
    (0x1193D, 0x1193D),
    (0x11940, 0x11940),
    (0x11942, 0x11942),
    (0x119D1, 0x119D3),
    (0x119DC, 0x119DF),
    (0x119E4, 0x119E4),
    (0x11A39, 0x11A39),
    (0x11A57, 0x11A58),
    (0x11A97, 0x11A97),
    (0x11C2F, 0x11C2F),
    (0x11C3E, 0x11C3E),
    (0x11CA9, 0x11CA9),
    (0x11CB1, 0x11CB1),
    (0x11CB4, 0x11CB4),
    (0x11D8A, 0x11D8E),
    (0x11D93, 0x11D94),
    (0x11D96, 0x11D96),
    (0x11EF5, 0x11EF6),
    (0x11F03, 0x11F03),
    (0x11F34, 0x11F35),
    (0x11F3E, 0x11F3F),
    (0x11F41, 0x11F41),
    (0x16F51, 0x16F87),
    (0x16FF0, 0x16FF1),
    (0x1D165, 0x1D166),
    (0x1D16D, 0x1D172),
];

fn in_sorted_ranges(cp: u32, ranges: &[(u32, u32)]) -> bool {
    ranges
        .binary_search_by(|&(lo, hi)| {
            if cp < lo {
                std::cmp::Ordering::Greater
            } else if cp > hi {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// Whether `c` is any Unicode non-spacing or enclosing combining mark (`Mn` or `Me`).
fn is_unicode_combining_mark(c: char) -> bool {
    !c.is_ascii() && in_sorted_ranges(u32::from(c), COMBINING_MARK_RANGES)
}

/// Whether `c` is a Unicode spacing combining mark (`Mc`, e.g. Indic vowel signs in IDN hosts).
fn is_unicode_spacing_mark(c: char) -> bool {
    !c.is_ascii() && in_sorted_ranges(u32::from(c), SPACING_MARK_RANGES)
}

/// CJK scripts that routinely glue prose directly onto ASCII URLs without spaces
/// (`访问example.com/a`, `詳細はexample.jp/a`, `訪問www.paypal.com`).
fn is_cjk_script(c: char) -> bool {
    matches!(
        u32::from(c),
        0x1100..=0x11FF
            | 0x3040..=0x309F
            | 0x30A0..=0x30FF
            | 0x3130..=0x318F
            | 0x31F0..=0x31FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFF66..=0xFF9F
            | 0x20000..=0x323AF
    )
}

/// Best-effort folding of common colon, slash, `@`, and dot lookalikes to ASCII URL punctuation.
fn fold_url_punct(c: char) -> char {
    match c {
        '\u{02D0}' | '\u{02F8}' | '\u{0589}' | '\u{05C3}' | '\u{0903}' | '\u{0A83}'
        | '\u{1361}' | '\u{1804}' | '\u{205A}' | '\u{2236}' | '\u{A4FD}' | '\u{A789}'
        | '\u{FE13}' | '\u{FE30}' | '\u{FE55}' | '\u{FF1A}' => ':',
        '\\' | '\u{0337}' | '\u{0338}' | '\u{1735}' | '\u{1736}' | '\u{2044}' | '\u{20E5}'
        | '\u{2215}' | '\u{2216}' | '\u{29F5}' | '\u{29F8}' | '\u{29F9}' | '\u{2571}'
        | '\u{2572}' | '\u{27CB}' | '\u{27CD}' | '\u{2AFB}' | '\u{2AFD}' | '\u{2E0D}'
        | '\u{3033}' | '\u{2041}' | '\u{2CC6}' | '\u{31C0}' | '\u{31D2}' | '\u{31D3}'
        | '\u{FE68}' | '\u{FF0F}' | '\u{FF3C}' | '\u{1D23A}' => '/',
        '\u{FE6B}' | '\u{FF20}' => '@',
        '\u{2024}' | '\u{3002}' | '\u{FE52}' | '\u{FF61}' | '\u{00B7}' | '\u{0387}'
        | '\u{2027}' | '\u{2219}' | '\u{22C5}' | '\u{30FB}' | '\u{318D}' | '\u{A4F8}'
        | '\u{06D4}' | '\u{0701}' | '\u{0702}' | '\u{A60E}' | '\u{A78F}' | '\u{FF0E}'
        | '\u{FF65}' => '.',
        other => other,
    }
}

/// Whether `tail` (immediately after a CJK full stop `。`/`｡`) already begins with a complete URL
/// (`http://`, `https://`, `www.`) or dotted host (`example.com/a`), rather than a bare TLD
/// (`com/login`). Used to keep CJK prose like `詳細。example.com/a` and `已更新。https://example.com/a`
/// from folding the sentence full stop into a subdomain dot while still catching `日本語。com/login`.
fn tail_starts_with_complete_url_or_host(tail: &[char]) -> bool {
    let prefix_ci = |pat: &str| {
        tail.len() >= pat.len()
            && tail
                .iter()
                .zip(pat.chars())
                .all(|(&a, b)| fold_url_punct(a).to_ascii_lowercase() == b)
    };
    if prefix_ci("http://") || prefix_ci("https://") || prefix_ci("www.") {
        return true;
    }
    if !tail.first().is_some_and(|c| c.is_ascii_alphanumeric()) {
        return false;
    }
    let mut saw_dot = false;
    // Bounded to the maximum DNS hostname length (253 chars) and stopped at the first non-host
    // character so repeated `詳。a` stays linear time.
    for &c in tail.iter().take(253) {
        if !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')) {
            break;
        }
        if saw_dot && c.is_ascii_alphanumeric() {
            return true;
        }
        if c == '.' {
            saw_dot = true;
        }
    }
    false
}

/// Apply [`fold_url_punct`] in linear time:
/// - Double-slash operators (`⫽` U+2AFD, `᜶` U+1736) expand to `"//"`.
/// - Indic visargas (`ः` U+0903, `ઃ` U+0A83) stay untouched inside non-ASCII words unless
///   immediately followed by a slash, so honest Indic IDNs (`https://दुःख.भारत/a`) stay live while
///   `httpsः//paypal.com` is caught.
/// - A fullwidth colon (`：` U+FF1A) immediately followed by CJK text with no `@` ahead stays a
///   sentence separator (`https://example.com：ログイン`) while `https：//paypal.com` and
///   `https://evil.example：密码@paypal.com` still fold to `:`.
/// - A CJK full stop (`。`/`｡`) between an ASCII host and CJK prose with no `/` or `@` ahead stays
///   a sentence break (`https://example.com。詳細はこちら`, `www.example.com。詳しく`), while
///   `https://evil.example。日本/login` and `//東京。日本/login` fold to `.`.
/// - Outside an authority, a CJK full stop (`。`/`｡`) between a CJK character and a complete URL
///   or dotted host (`已更新。https://example.com/a`, `詳細。example.com/a`) stays a sentence
///   separator; other lookalike dots fold to `.` only when adjacent to ASCII alphanumerics so
///   `你好。可以吗？点这里` and `新闻·科技/娱乐` stay live while `paypal。com/login` and
///   `日本語。com/login` are caught.
fn fold_url_punct_in_context(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    // Single backwards pass so lookaheads for CJK sentence breaks are O(1) per character.
    let mut slash_before_ws = vec![false; n + 1];
    let mut at_before_delim = vec![false; n + 1];
    for i in (0..n).rev() {
        let c = chars[i];
        let f = fold_url_punct(c);
        slash_before_ws[i] = if c.is_whitespace() {
            false
        } else if f == '/' {
            true
        } else {
            slash_before_ws[i + 1]
        };
        at_before_delim[i] = if c.is_whitespace() || matches!(f, '/' | '?' | '#') {
            false
        } else if f == '@' {
            true
        } else {
            at_before_delim[i + 1]
        };
    }
    let mut out = String::with_capacity(s.len());
    let mut prev_out_slash = false;
    let mut prev_letter_scheme_slash = false;
    let mut in_authority = false;
    let mut seen_auth_char = false;
    let mut seen_auth_dot = false;
    for (i, &c) in chars.iter().enumerate() {
        if matches!(c, '\u{2AFD}' | '\u{1736}' | '\u{20EB}') {
            out.push_str("//");
            in_authority = true;
            seen_auth_char = false;
            seen_auth_dot = false;
            prev_out_slash = true;
            prev_letter_scheme_slash = false;
            continue;
        }
        let folded = fold_url_punct(c);
        // Fold letter-class slash lookalikes (`ノ`, `ﾉ`, `丿`, `⼃`, `ソ`, `ン`, `〵`) in labels
        // when they act as scheme double-slashes (`https:ノノpaypal.com`) or as host/path
        // delimiters (`paypal.comノlogin`, `paypal.comノログ`, `paypal.com.ノlogin`), while
        // keeping Japanese hosts and prose (`www.noteノート.jp`, `パソコン.jp`, `公式：ノート`)
        // untouched.
        if is_letter_slash_lookalike(c) {
            let next_is_slash_like = chars
                .get(i + 1)
                .is_some_and(|&nx| fold_url_punct(nx) == '/' || is_letter_slash_lookalike(nx));
            let scheme_slash =
                (out.ends_with(':') && next_is_slash_like) || prev_letter_scheme_slash;
            if scheme_slash {
                if in_authority && seen_auth_char {
                    in_authority = false;
                    seen_auth_dot = false;
                } else if prev_out_slash {
                    in_authority = true;
                    seen_auth_char = false;
                    seen_auth_dot = false;
                }
                prev_letter_scheme_slash = out.ends_with(':');
                prev_out_slash = true;
                out.push('/');
                continue;
            }
            let prev_ascii = i
                .checked_sub(1)
                .is_some_and(|p| chars[p].is_ascii_alphanumeric());
            let next_ascii = chars.get(i + 1).is_some_and(|n| n.is_ascii_alphanumeric());
            if (prev_ascii && next_ascii) || prefix_ends_with_ascii_web_host(&chars[..i]) {
                if in_authority && seen_auth_char {
                    in_authority = false;
                    seen_auth_dot = false;
                }
                prev_out_slash = false;
                prev_letter_scheme_slash = false;
                out.push('\\');
                continue;
            }
        }
        prev_letter_scheme_slash = false;
        // Keep Indic visarga inside Indic words unless followed by a slash (`httpsः//...`).
        if matches!(c, '\u{0903}' | '\u{0A83}')
            && i.checked_sub(1).is_some_and(|p| !chars[p].is_ascii())
            && !chars
                .get(i + 1)
                .is_some_and(|&nx| fold_url_punct(nx) == '/')
        {
            prev_out_slash = false;
            if in_authority {
                seen_auth_char = true;
            }
            out.push(c);
            continue;
        }
        // Keep fullwidth colon as a sentence separator before CJK prose when no `@` follows.
        if c == '\u{FF1A}'
            && chars.get(i + 1).is_some_and(|&nx| is_cjk_script(nx))
            && !at_before_delim[i + 1]
        {
            prev_out_slash = false;
            in_authority = false;
            seen_auth_dot = false;
            out.push(c);
            continue;
        }
        // Fold fullwidth `?` / `#` only between ASCII host/query tokens so CJK prose
        // (`example.com？详细`, `你好？点这里`) keeps its sentence punctuation.
        if matches!(c, '\u{FF1F}' | '\u{FF03}') {
            let between_ascii = i
                .checked_sub(1)
                .is_some_and(|p| chars[p].is_ascii_alphanumeric())
                && chars
                    .get(i + 1)
                    .is_some_and(|&nx| nx.is_ascii_alphanumeric() || matches!(nx, '/' | '='));
            prev_out_slash = false;
            if between_ascii {
                in_authority = false;
                seen_auth_dot = false;
                out.push(if c == '\u{FF1F}' { '?' } else { '#' });
            } else {
                if in_authority {
                    seen_auth_char = true;
                }
                out.push(c);
            }
            continue;
        }
        // Arabic-Indic zero (`٠`, `۰`) looks like a dot between ASCII host labels
        // (`paypal٠com/login`) while staying untouched inside Arabic/Persian numbers (`١٠٢`).
        if matches!(c, '\u{0660}' | '\u{06F0}')
            && i.checked_sub(1)
                .is_some_and(|p| chars[p].is_ascii_alphanumeric())
            && chars.get(i + 1).is_some_and(|n| n.is_ascii_alphanumeric())
        {
            prev_out_slash = false;
            if in_authority {
                seen_auth_char = true;
                seen_auth_dot = true;
            }
            out.push('.');
            continue;
        }
        if c != '.' && folded == '.' {
            let is_idna_dot = matches!(c, '\u{3002}' | '\u{FF0E}' | '\u{FF61}');
            let cjk_sentence_after_host = matches!(c, '\u{3002}' | '\u{FF61}')
                && i.checked_sub(1).is_some_and(|p| {
                    chars[p].is_ascii_alphanumeric()
                        || (in_authority && seen_auth_dot && is_cjk_script(chars[p]))
                })
                && chars.get(i + 1).is_some_and(|&nx| is_cjk_script(nx))
                && !slash_before_ws[i + 1]
                && !at_before_delim[i + 1];
            let fold_dot = if cjk_sentence_after_host {
                false
            } else if in_authority && is_idna_dot {
                true
            } else if matches!(c, '\u{3002}' | '\u{FF61}')
                && i.checked_sub(1).is_some_and(|p| is_cjk_script(chars[p]))
                && tail_starts_with_complete_url_or_host(&chars[i + 1..])
            {
                false
            } else {
                i.checked_sub(1)
                    .is_some_and(|p| chars[p].is_ascii_alphanumeric())
                    || chars.get(i + 1).is_some_and(|n| n.is_ascii_alphanumeric())
            };
            prev_out_slash = false;
            if cjk_sentence_after_host {
                in_authority = false;
                seen_auth_dot = false;
            } else if in_authority {
                seen_auth_char = true;
                if fold_dot {
                    seen_auth_dot = true;
                }
            }
            out.push(if fold_dot { '.' } else { c });
        } else if folded == '/' {
            let next_is_slash = chars
                .get(i + 1)
                .is_some_and(|&nx| fold_url_punct(nx) == '/');
            // Preserve literal `/` and scheme/double slashes as `/`; keep an isolated backslash
            // or lookalike slash as `\` so it still delimits a preceding host (`paypal.com\login`)
            // without granting the root-relative `/` exemption to a following host (`a\paypal.com/x`).
            let emit_slash = c == '/' || prev_out_slash || out.ends_with(':') || next_is_slash;
            if emit_slash {
                if in_authority && seen_auth_char {
                    in_authority = false;
                    seen_auth_dot = false;
                } else if prev_out_slash {
                    in_authority = true;
                    seen_auth_char = false;
                    seen_auth_dot = false;
                }
                prev_out_slash = true;
                out.push('/');
            } else {
                if in_authority && seen_auth_char {
                    in_authority = false;
                    seen_auth_dot = false;
                }
                prev_out_slash = false;
                out.push('\\');
            }
        } else {
            prev_out_slash = false;
            if in_authority {
                if matches!(folded, '?' | '#') || c.is_whitespace() {
                    in_authority = false;
                    seen_auth_dot = false;
                } else {
                    seen_auth_char = true;
                    if folded == '.' {
                        seen_auth_dot = true;
                    }
                }
            }
            out.push(folded);
        }
    }
    out
}

/// Variation selectors (including emoji/text selectors U+FE0E/U+FE0F and ideographic variation
/// selectors U+E0100..=U+E01EF) and combining enclosing keycap (U+20E3), allowed in URL
/// paths/queries/fragments (e.g. `❤️`, `⚙️`, `1️⃣`, `葛󠄀`) and refused in authorities.
fn is_path_variation_or_keycap(c: char) -> bool {
    matches!(
        c,
        '\u{FE00}'..='\u{FE0F}' | '\u{20E3}' | '\u{E0100}'..='\u{E01EF}'
    )
}

/// Letter-class characters whose glyph resembles `/` (`ノ`, `ﾉ`, `丿`, `⼃`, `ソ`, `ン`, `〵`).
fn is_letter_slash_lookalike(c: char) -> bool {
    matches!(
        c,
        '\u{30CE}' | '\u{FF89}' | '\u{4E3F}' | '\u{2F03}' | '\u{30BD}' | '\u{30F3}' | '\u{3035}'
    )
}

/// True if `chars` ends with an ASCII dotted host whose last label is a recognized web TLD
/// (ignoring a leading `www.` and a single trailing `.` or IDNA dot). Used to distinguish
/// spoofed authorities/labels like `paypal.comノログ.evil.example` and `paypal.com.ノlogin`
/// from legitimate Japanese hosts like `www.noteノート.jp`, `shop.abcノート.jp`, and
/// `blog.panasonicソリューション.jp`.
fn prefix_ends_with_ascii_web_host(chars: &[char]) -> bool {
    let mut end = chars.len();
    if end > 0 && matches!(chars[end - 1], '.' | '\u{3002}' | '\u{FF0E}' | '\u{FF61}') {
        end -= 1;
    }
    let mut start = end;
    while start > 0 {
        let c = chars[start - 1];
        if c.is_ascii_alphanumeric()
            || matches!(c, '.' | '-' | '\u{3002}' | '\u{FF0E}' | '\u{FF61}')
        {
            start -= 1;
        } else {
            break;
        }
    }
    if start == end {
        return false;
    }
    let mut cand = String::with_capacity(end - start);
    for &c in &chars[start..end] {
        if matches!(c, '\u{3002}' | '\u{FF0E}' | '\u{FF61}') {
            cand.push('.');
        } else {
            cand.push(c);
        }
    }
    let Some(host) = authority_host(&cand) else {
        return false;
    };
    is_host_like(&host, false)
        && host
            .rsplit_once('.')
            .is_some_and(|(_, tld)| is_dest_authority_tld(tld))
}

/// Wider TLD set used only for checking whether an ASCII `host.tld` immediately precedes a
/// katakana/CJK slash-lookalike or `?`-lookalike letter in a destination authority
/// (`https://t.meノログ.evil.example/`). Unlike [`is_web_tld_for_anchor`], this never fires on
/// `#frag` prose labels, so common short TLDs (`me`, `co`, `app`, `dev`, `to`, `cc`, ...) are safe
/// to include without affecting Japanese IDNs like `www.noteノート.jp`.
fn is_dest_authority_tld(tld: &str) -> bool {
    is_web_tld_for_anchor(tld)
        || matches!(
            tld,
            "me" | "co"
                | "app"
                | "dev"
                | "sh"
                | "cc"
                | "to"
                | "in"
                | "it"
                | "at"
                | "no"
                | "id"
                | "us"
                | "mx"
                | "be"
                | "online"
                | "site"
                | "shop"
                | "store"
                | "cloud"
                | "tech"
                | "live"
                | "news"
                | "link"
                | "pro"
                | "top"
        )
}

/// True if any single dot-separated host label mixes Latin letters with Cyrillic or Greek letters
/// (e.g. `раypal.com`, `paypal.cоm`), which is a UTS #39 confusable-script homoglyph while pure
/// IDNs (`пример.рф`, `例子.中国`, `münchen.de`, `www.noteノート.jp`) remain allowed.
fn has_mixed_confusable_script_label(authority: &str) -> bool {
    if authority.starts_with('[') {
        return false;
    }
    let host = authority.split(':').next().unwrap_or(authority);
    host.split(['.', '\u{3002}', '\u{FF0E}', '\u{FF61}'])
        .any(|label| {
            let mut has_latin = false;
            let mut has_cyrillic_or_greek = false;
            for c in label.chars() {
                let cp = u32::from(c);
                if c.is_ascii_alphabetic() || matches!(cp, 0x00C0..=0x024F | 0x1E00..=0x1EFF) {
                    has_latin = true;
                } else if matches!(
                    cp,
                    0x0370..=0x03FF
                        | 0x1F00..=0x1FFF
                        | 0x0400..=0x052F
                        | 0x2DE0..=0x2DFF
                        | 0xA640..=0xA69F
                ) {
                    has_cyrillic_or_greek = true;
                }
                if has_latin && has_cyrillic_or_greek {
                    return true;
                }
            }
            false
        })
}

/// Characters refused anywhere in a clickable URL destination (`rewrite_link`,
/// `markdown::openable`, `plain_link_target`, and `url_md`): backslashes, whitespace, controls,
/// format/bidi overrides, and hidden/blank glyphs. Visible symbols (emoji, arrows, `™`), script
/// joiners (ZWNJ/ZWJ), variation selectors (`U+FE00..=U+FE0F`, `U+E0100..=U+E01EF`), and combining
/// keycap (`U+20E3`) are allowed in paths/queries/fragments and refused only in the authority.
pub(super) fn is_unsafe_dest_char(c: char) -> bool {
    if matches!(c, '\u{200C}' | '\u{200D}') || is_path_variation_or_keycap(c) {
        return false;
    }
    c == '\\'
        || c.is_whitespace()
        || c.is_control()
        || is_format_or_control(c)
        || (is_display_hidden(c) && !is_visible_symbol(c))
}

/// True if an authority contains a lookalike slash, `@`, fullwidth/small `?`/`#`, combining
/// solidus, unexpected non-host symbol/punctuation, or a letter-class slash lookalike
/// (`ノ`, `ﾉ`, `丿`, `⼃`, `ソ`, `ン`, `〵`) between ASCII alphanumerics or after a dotted ASCII
/// web host (e.g. `https://paypal.com⁄login.evil.example/`,
/// `https://paypal.comノlogin.evil.example/`, `https://paypal.comノログ.evil.example/`), while
/// keeping Japanese IDNs such as `https://バージョン2.jp/`, `https://www.noteノート.jp/`, and
/// `https://shop.abcノート.jp/a` live.
fn authority_has_lookalike_delim(authority: &str) -> bool {
    if has_mixed_confusable_script_label(authority) {
        return true;
    }
    let chars: Vec<char> = authority.chars().collect();
    let is_non_cjk_alnum = |x: char| x.is_alphanumeric() && !is_cjk_script(x);
    for (i, &c) in chars.iter().enumerate() {
        let f = fold_url_punct(c);
        if (c != '/' && f == '/')
            || (c != '@' && f == '@')
            || (c != ':' && f == ':' && !matches!(c, '\u{0903}' | '\u{0A83}'))
            || matches!(
                c,
                '\u{FF1F}'
                    | '\u{FF03}'
                    | '\u{FE56}'
                    | '\u{FE5F}'
                    | '\u{0337}'
                    | '\u{0338}'
                    | '\u{20E5}'
                    | '\u{20EB}'
            )
        {
            return true;
        }
        if is_letter_slash_lookalike(c)
            || matches!(c, '\u{0294}' | '\u{0241}' | '\u{097D}' | '\u{A6EB}')
        {
            let prev_non_cjk = i.checked_sub(1).is_some_and(|p| is_non_cjk_alnum(chars[p]));
            let next_non_cjk = chars.get(i + 1).is_some_and(|&n| is_non_cjk_alnum(n));
            if (prev_non_cjk && next_non_cjk) || prefix_ends_with_ascii_web_host(&chars[..i]) {
                return true;
            }
        }
        let allowed_auth_char = c.is_alphanumeric()
            || is_unicode_combining_mark(c)
            || is_unicode_spacing_mark(c)
            || matches!(
                c,
                '.' | '-'
                    | '_'
                    | ':'
                    | '['
                    | ']'
                    | '\u{00B7}'
                    | '\u{30FB}'
                    | '\u{05F3}'
                    | '\u{05F4}'
                    | '\u{0375}'
                    | '\u{3002}'
                    | '\u{FF0E}'
                    | '\u{FF61}'
            );
        if !allowed_auth_char {
            return true;
        }
    }
    false
}

/// True if a destination URL with a `scheme://` prefix has an empty or malformed authority
/// (`https:///host`, `https://?x`, `https://:80/`, `https://./`, `https://www./`, `https://[::1`),
/// userinfo (`https://user@host/`), visible symbols, script joiners, or variation selectors in
/// the authority, or a lookalike authority delimiter.
pub(super) fn has_unsafe_dest_authority(dest: &str) -> bool {
    let Some(sep) = leading_scheme_sep(dest) else {
        return false;
    };
    let after_scheme = &dest[sep + 3..];
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    authority.is_empty()
        || authority.contains('@')
        || authority.chars().any(|c| {
            is_visible_symbol(c)
                || matches!(c, '\u{200C}' | '\u{200D}')
                || is_path_variation_or_keycap(c)
        })
        || authority_host(after_scheme).is_none()
        || authority_has_lookalike_delim(authority)
}

/// Fold a single narrow-space/blank-free piece to its visual ASCII form (before lookalike
/// punctuation folding): enclosed letters become ASCII, Unicode `Mn`/`Me` combining marks (except
/// combining solidus overlays U+0337/U+0338) are dropped, and `visual_ascii` strips hidden
/// characters and folds accents/homoglyphs.
fn normalize_piece_visual(piece: &str) -> String {
    let mut out = String::with_capacity(piece.len());
    let mut buf = String::new();
    let flush = |buf: &mut String, out: &mut String| {
        if !buf.is_empty() {
            out.push_str(&super::visual_fold::visual_ascii(buf));
            buf.clear();
        }
    };
    for c in piece.chars() {
        if matches!(
            c,
            '\u{FF1A}'
                | '\u{FF0E}'
                | '\u{FF1F}'
                | '\u{FF03}'
                | '\u{0337}'
                | '\u{0338}'
                | '\u{20E5}'
                | '\u{20EB}'
        ) {
            // Defer context-sensitive fullwidth `:`, `.`, `?`, `#` and combining solidus overlays
            // to `fold_url_punct_in_context`.
            flush(&mut buf, &mut out);
            out.push(c);
        } else if let Some(a) = fold_enclosed_alnum(c) {
            buf.push(a);
        } else if is_unicode_combining_mark(c) {
            continue;
        } else if c.is_whitespace() || is_visible_symbol(c) {
            buf.push(' ');
        } else {
            buf.push(c);
        }
    }
    flush(&mut buf, &mut out);
    out
}

/// Like [`normalize_piece_visual`] without folding non-ASCII letters to ASCII, so a non-ASCII
/// letter glued before `www.` or `http:/` (`éwww.paypal.com`, `Этоwww.paypal.com`) still counts
/// as a non-ASCII boundary.
fn normalize_piece_preserving_scripts(piece: &str) -> String {
    let mut out = String::with_capacity(piece.len());
    for c in piece.chars() {
        if matches!(c, '\u{0337}' | '\u{0338}' | '\u{20E5}' | '\u{20EB}') {
            out.push(c);
            continue;
        }
        if is_visible_symbol(c) {
            out.push(' ');
            continue;
        }
        if is_display_hidden(c)
            || matches!(c, '\u{200C}' | '\u{200D}')
            || is_unicode_combining_mark(c)
        {
            if c.is_whitespace() {
                out.push(' ');
            }
            continue;
        }
        if c.is_whitespace() {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    out
}

fn is_ipv4(host: &str) -> bool {
    let mut parts = host.split('.');
    let mut count = 0usize;
    for part in &mut parts {
        if part.parse::<u8>().is_err() {
            return false;
        }
        count += 1;
    }
    count == 4
}

/// Whether `tail` (after `/`) is a CIDR prefix length (`0..=32`) with no further path segments.
fn is_cidr_tail(tail: &str) -> bool {
    let prefix = tail.trim_end_matches(['.', ',', ':', ';', '?', '!']);
    !prefix.is_empty() && prefix.parse::<u8>().is_ok_and(|n| n <= 32)
}

/// Common file and technology extensions that are not real DNS TLDs. Excluded from schemeless
/// `name.ext/path` checks (`Next.js/`, `Node.js/Express`, `config.toml/settings`,
/// `release.yml:build/test`) while real TLDs (`docs.rs/tokio`, `paypal.com/login`) remain checked.
// Verified disjoint from the IANA root zone TLD list (1,437 entries) in December 2026.
fn is_non_tld_file_ext(tld: &str) -> bool {
    matches!(
        tld,
        "js" | "mjs"
            | "cjs"
            | "ts"
            | "tsx"
            | "jsx"
            | "toml"
            | "yaml"
            | "yml"
            | "json"
            | "txt"
            | "html"
            | "htm"
            | "css"
            | "scss"
            | "less"
            | "xml"
            | "svg"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "ico"
            | "pdf"
            | "csv"
            | "ini"
            | "cfg"
            | "conf"
            | "env"
            | "lock"
            | "log"
            | "diff"
            | "patch"
            | "wasm"
            | "tar"
            | "gz"
            | "bz2"
            | "tgz"
            | "xz"
            | "zst"
            | "rar"
            | "jar"
            | "war"
            | "cpp"
            | "cxx"
            | "hpp"
            | "hh"
            | "go"
            | "rb"
            | "php"
            | "swift"
            | "dart"
            | "kt"
            | "kts"
            | "scala"
            | "ex"
            | "exs"
            | "erl"
            | "hs"
            | "clj"
            | "jl"
            | "elm"
            | "glsl"
            | "wgsl"
            | "cmake"
            | "bash"
            | "zsh"
            | "bat"
            | "cmd"
            | "sql"
            | "nix"
            | "lua"
            | "zig"
            | "proto"
            | "vue"
            | "svelte"
            | "ipynb"
            | "gradle"
            | "rst"
            | "mdx"
            | "graphql"
            | "service"
            | "exe"
            | "dll"
            | "dmg"
            | "pkg"
            | "deb"
            | "rpm"
            | "apk"
            | "ipa"
            | "iso"
            | "docx"
            | "xlsx"
            | "pptx"
            | "rtf"
            | "odt"
            | "pem"
            | "crt"
            | "sig"
            | "asc"
            | "bak"
            | "tmp"
            | "swp"
            | "cs"
    )
}

/// Recognizable web TLDs checked for slashless schemeless `host.tld?query` and `host.tld#fragment`
/// (no scheme, `//`, `www.`, or `/` anywhere in the token). Using an allowlist keeps code/file/
/// symbol references (`x.php#L10`, `main.tf#L3`, `Dockerfile.dev#L3`, `Array.prototype#map`,
/// `System.in#read`, `this.name#x`, `Math.at?x`, `item.to#x`, `user.id#1`, `Foo.zip?download`)
/// live while catching `paypal.com?login`, `paypal.com#login`, `bank.co.uk#signin`, and punycode
/// TLDs. High-profile web TLDs like `net` and `io` are kept as an intentional trade-off (so e.g.
/// `ASP.NET#routing` or `Socket.IO#emit` over an unrelated host are unlinked), while common
/// English-word and identifier TLDs (`in`, `name`, `to`, `at`, `id`, `no`, `me`, `it`, `co`,
/// `test`, `app`, etc.) are omitted when no `/` is present.
fn is_web_tld_for_anchor(tld: &str) -> bool {
    tld.starts_with("xn--")
        || matches!(
            tld,
            "com"
                | "org"
                | "net"
                | "edu"
                | "gov"
                | "mil"
                | "int"
                | "info"
                | "biz"
                | "xyz"
                | "bank"
                | "io"
                | "ai"
                | "tv"
                | "gg"
                | "ly"
                | "icu"
                | "vip"
                | "onion"
                | "example"
                | "localhost"
                | "uk"
                | "de"
                | "fr"
                | "jp"
                | "cn"
                | "ru"
                | "au"
                | "ca"
                | "nl"
                | "eu"
                | "ch"
                | "se"
                | "es"
                | "br"
                | "kr"
                | "tw"
                | "nz"
                | "sg"
                | "hk"
                | "dk"
                | "fi"
                | "ie"
                | "pt"
                | "cz"
                | "hu"
                | "ro"
                | "gr"
                | "tr"
                | "ua"
                | "il"
                | "za"
                | "mx"
                | "ar"
                | "cl"
                | "vn"
                | "th"
                | "ph"
                | "pk"
                | "ng"
                | "eg"
                | "sa"
                | "ae"
                | "sk"
                | "si"
                | "bg"
                | "hr"
                | "lt"
                | "lv"
                | "ee"
                | "kz"
        )
}

/// Whether `host` (lowercase, port, trailing dot and leading `www.` stripped) looks like a domain
/// (including Unicode IDNs and punycode TLDs) or IPv4 host. When `allow_unicode_tld` is false
/// (schemeless `host.tld/path` in prose), the TLD must be ASCII alphabetic or `xn--` punycode so
/// non-Latin sentences like `Привет.Мир/да` stay live.
fn is_host_like(host: &str, allow_unicode_tld: bool) -> bool {
    if is_ipv4(host) {
        return true;
    }
    let Some((name, tld)) = host.rsplit_once('.') else {
        return false;
    };
    if name.is_empty()
        || name.starts_with('.')
        || name.ends_with('.')
        || name.contains("..")
        || !name.chars().all(|c| {
            c.is_alphanumeric()
                || is_unicode_spacing_mark(c)
                || (allow_unicode_tld && is_unicode_combining_mark(c))
                || matches!(c, '.' | '-' | '_')
        })
    {
        return false;
    }
    let punycode_tld = tld.starts_with("xn--")
        && tld.len() >= 6
        && tld.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let alpha_tld = if allow_unicode_tld {
        tld.chars()
            .filter(|&c| !is_unicode_combining_mark(c) && !is_unicode_spacing_mark(c))
            .count()
            >= 2
            && tld.chars().all(|c| {
                c.is_alphabetic() || is_unicode_combining_mark(c) || is_unicode_spacing_mark(c)
            })
    } else {
        tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic())
    };
    punycode_tld || alpha_tld
}

/// Whether the authority at the start of `rest` (after any scheme or `//`) carries userinfo or
/// names a host other than `dest_host`.
fn authority_contradicts(rest: &str, dest_host: Option<&str>) -> bool {
    let userinfo = rest
        .split(['/', '?', '#'])
        .next()
        .is_some_and(|a| a.contains('@'));
    let host = authority_host(rest);
    userinfo || host.is_none() || host.as_deref() != dest_host
}

/// Whether `scheme` is a clean URL scheme token (ASCII letter followed by ASCII alphanumerics,
/// `+`, or `-`). Dots, colons and `@` are rejected so a spoofed host prefix like
/// `www.paypal.com://evil.example/` or `paypal.com:https://evil.example/` is never trusted.
fn is_clean_scheme(scheme: &str) -> bool {
    let mut bytes = scheme.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-'))
}

fn leading_scheme_sep(s: &str) -> Option<usize> {
    let first_delim = s.find(['/', '?', '#']).unwrap_or(s.len());
    s.find("://")
        .filter(|&i| i < first_delim && is_clean_scheme(&s[..i]))
}

/// True when `rest` (after `://` or `http:/`) starts with a non-empty authority rather than a
/// bare scheme in prose (`Why https:// matters`).
fn has_authority_after_scheme(rest: &str) -> bool {
    !rest.split(['/', '?', '#']).next().unwrap_or("").is_empty()
}

/// Split `s` into URL-like tokens in linear time while keeping bracketed IPv6 literals
/// immediately after `://` or `//` (`http://[::1]:7509`) attached to their scheme, and keeping
/// RFC 3986 userinfo sub-delimiters (`!$'()*,;`) and CJK characters inside an authority span when
/// `@` appears before the next whitespace or `/`/`?`/`#` (`https://evil.example;login@paypal.com`,
/// `https://evil.example中@paypal.com`). When `split_cjk_ascii` is true, otherwise split at
/// CJK↔ASCII alphanumeric boundaries so `访问example.com/a` and `訪問www.paypal.com` separate the
/// CJK prose from the ASCII host.
fn split_host_words(s: &str, split_cjk_ascii: bool, keep_combining: bool) -> Vec<&str> {
    let is_word = |c: char| {
        c.is_alphanumeric()
            || is_unicode_spacing_mark(c)
            || (keep_combining && is_unicode_combining_mark(c))
            || ".-_/:\\@%?#=&~+".contains(c)
    };
    let is_userinfo_subdelim =
        |c: char| matches!(c, '!' | '$' | '\'' | '(' | ')' | '*' | ',' | ';');
    let mut words = Vec::new();
    let mut start: Option<usize> = None;
    let mut prev_char: Option<char> = None;
    let mut in_ipv6 = false;
    // Monotonic cache for O(N) lookup of whether `@` appears before the next whitespace/`/`/`?`/`#`.
    let mut at_scan_end = 0usize;
    let mut at_pos: Option<usize> = None;
    let mut has_at_ahead = |idx: usize| -> bool {
        if idx >= at_scan_end {
            let mut found = None;
            let mut end = s.len();
            for (rel, ch) in s[idx..].char_indices() {
                if ch.is_whitespace() || matches!(ch, '/' | '\\' | '?' | '#') {
                    end = idx + rel;
                    break;
                }
                if ch == '@' && found.is_none() {
                    found = Some(idx + rel);
                }
            }
            at_scan_end = end.max(idx + 1);
            at_pos = found;
        }
        at_pos.is_some_and(|p| p > idx)
    };
    for (i, c) in s.char_indices() {
        let keep = if in_ipv6 {
            if c == ']' {
                in_ipv6 = false;
                true
            } else {
                c.is_ascii_hexdigit() || matches!(c, ':' | '.')
            }
        } else if c == '[' && start.is_some() && s[..i].ends_with("//") {
            in_ipv6 = true;
            true
        } else if is_word(c) {
            true
        } else {
            start.is_some() && is_userinfo_subdelim(c) && has_at_ahead(i)
        };
        if keep {
            if split_cjk_ascii
                && !in_ipv6
                && let (Some(st), Some(prev)) = (start, prev_char)
                && ((is_cjk_script(prev) && c.is_ascii_alphanumeric())
                    || (prev.is_ascii_alphanumeric() && is_cjk_script(c)))
                && !has_at_ahead(i)
            {
                words.push(&s[st..i]);
                start = Some(i);
            } else {
                start.get_or_insert(i);
            }
            prev_char = Some(c);
        } else {
            if let Some(st) = start.take() {
                in_ipv6 = false;
                words.push(&s[st..i]);
            }
            prev_char = None;
        }
    }
    if let Some(st) = start {
        words.push(&s[st..]);
    }
    words
}

/// True if `w` as a whole starts with a URL, `git@<dest_host>:<repo>`, or `host/path` whose
/// leading authority has no userinfo and matches `dest_host` (or, for a node contract destination,
/// is a share or Freenet web-contract URL for `dest_contract_id`), so any query/redirect URL in
/// its tail (such as `https://example.com/?next=https://other.example/`) is honest.
fn word_starts_with_dest_host(
    w: &str,
    dest_host: Option<&str>,
    dest_contract_id: Option<&str>,
) -> bool {
    let s = w
        .trim_end_matches(['.', ',', ':', ';', '?', '!'])
        .trim_start_matches(['.', ',', ';', '!']);
    if let Some(contract_id) = dest_contract_id {
        let matches_contract = |cand: &str| {
            parse_share_link(cand).is_some_and(|target| {
                parse_freenet_web_url(&node_url(&target.local_path()))
                    .is_some_and(|p| p.contract_id == contract_id)
            }) || (parse_freenet_web_url(cand).is_some_and(|p| p.contract_id == contract_id)
                && !pasted_url_poses_before_its_path(cand))
        };
        if matches_contract(s) {
            return true;
        }
        // Accept schemeless share or gateway labels naming the same contract
        // (`freenet.org/open#<id>`, `127.0.0.1:7509/v1/contract/web/<id>/`,
        // `gw.example/v1/contract/web/<id>/`) when the authority is clean.
        if leading_scheme_sep(s).is_none() && !s.starts_with(['/', '\\']) {
            let with_scheme = format!("https://{s}");
            if !has_unsafe_dest_authority(&with_scheme) && matches_contract(&with_scheme) {
                return true;
            }
        }
    }
    let Some(dest_host) = dest_host else {
        return false;
    };
    let matches_clean = |rest: &str| {
        let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
        !auth.contains('@') && authority_host(rest).as_deref() == Some(dest_host)
    };
    if let Some(sep) = leading_scheme_sep(s) {
        let rest = s[sep + 3..].trim_start_matches('/');
        return has_authority_after_scheme(rest) && matches_clean(rest);
    }
    if let Some(rest) = s.strip_prefix("//") {
        let rest = rest.trim_start_matches('/');
        return !rest.is_empty() && matches_clean(rest);
    }
    if starts_with_ci(s, "www.") {
        return matches_clean(s);
    }
    if let Some(after_git) = s.strip_prefix("git@")
        && let Some((host_part, path_part)) = after_git.split_once(':')
        && !path_part.is_empty()
        && !path_part.contains("//")
        && !path_part.contains('@')
        && path_part
            .split(['/', '?', '#'])
            .next()
            .is_some_and(|seg| !seg.is_empty() && !seg.contains('.'))
        && !host_part.contains(['/', '?', '#', '@'])
        && authority_host(host_part)
            .as_deref()
            .is_some_and(|h| h == dest_host && is_host_like(h, true))
    {
        return true;
    }
    if let Some(delim) = s.find(['/', '?', '#'])
        && delim > 0
    {
        let head = &s[..delim];
        return !head.contains('@')
            && authority_host(head)
                .as_deref()
                .is_some_and(|h| h == dest_host && is_host_like(h, true));
    }
    false
}

/// Whether a single token `w` names a host other than `dest_host` (or an external host over a node
/// contract `dest_contract_id`), scanned in linear time.
fn word_names_another_host(
    w: &str,
    dest_host: Option<&str>,
    dest_contract_id: Option<&str>,
) -> bool {
    // Keep trailing `/` so `paypal.com/` still counts as a host with a path.
    let s = w.trim_end_matches(['.', ',', ':', ';', '?', '!']);
    if s.is_empty() || word_starts_with_dest_host(s, dest_host, dest_contract_id) {
        return false;
    }

    // 1. Any `://` anywhere in the token with a non-empty authority (`Login/https://paypal.com`,
    //    `a?https://paypal.com`, `go:https://paypal.com`, `https:///paypal.com/login`).
    for (pos, _) in s.match_indices("://") {
        let rest = s[pos + 3..].trim_start_matches('/');
        if has_authority_after_scheme(rest) && authority_contradicts(rest, dest_host) {
            return true;
        }
    }

    // 2. Single-slash `http:/host` or `https:/host` at a non-ASCII-alphanumeric boundary.
    let lower = s.to_ascii_lowercase();
    for pat in ["http:/", "https:/"] {
        for (pos, _) in lower.match_indices(pat) {
            let boundary = pos == 0
                || !s[..pos]
                    .chars()
                    .next_back()
                    .unwrap()
                    .is_ascii_alphanumeric();
            let rest = &s[pos + pat.len()..];
            if boundary
                && !rest.starts_with('/')
                && has_authority_after_scheme(rest)
                && authority_contradicts(rest, dest_host)
            {
                return true;
            }
        }
    }

    // 2b. Schemed without slashes (`https:paypal.com`, `http:www.paypal.com`) at a
    //     non-ASCII-alphanumeric boundary when followed by a web host. Scan per `/`/`?`/`#`
    //     segment in O(n): within a segment without `@`, only the last `http:`/`https:` can
    //     precede a valid authority (an earlier one has a later `:http`/`:https` non-port); with
    //     `@`, checking the first match before the last `@` and the last match after it covers all
    //     userinfo and post-userinfo authorities in linear time.
    let mut seg_offset = 0usize;
    for seg in s.split(['/', '?', '#']) {
        let seg_lower = &lower[seg_offset..seg_offset + seg.len()];
        let check_at = |local_pos: usize, pat_len: usize| -> bool {
            let abs_pos = seg_offset + local_pos;
            let boundary = abs_pos == 0
                || !s[..abs_pos]
                    .chars()
                    .next_back()
                    .unwrap()
                    .is_ascii_alphanumeric();
            if !boundary {
                return false;
            }
            let rest = &seg[local_pos + pat_len..];
            let trimmed = rest.trim_start_matches(['.', '-', '_']);
            if !trimmed.chars().next().is_some_and(char::is_alphanumeric) {
                return false;
            }
            let named = starts_with_ci(trimmed, "www.")
                || authority_host(trimmed).as_deref().is_some_and(|h| {
                    is_host_like(h, false)
                        && (is_ipv4(h)
                            || h.rsplit_once('.')
                                .is_some_and(|(_, tld)| is_web_tld_for_anchor(tld)))
                });
            named && authority_contradicts(trimmed, dest_host)
        };
        let last_at = seg.rfind('@');
        if let Some(at_idx) = last_at {
            // First boundary-valid match before `@` (captures `https:user@host`), plus last match
            // after `@` (captures `user@https:host`). All boundary-valid matches before the last
            // `@` share the exact same host after `@`, so checking the first valid one is O(n).
            let before = &seg_lower[..at_idx];
            for pat in ["https:", "http:"] {
                for (p, _) in before.match_indices(pat) {
                    let abs_pos = seg_offset + p;
                    let boundary = abs_pos == 0
                        || !s[..abs_pos]
                            .chars()
                            .next_back()
                            .unwrap()
                            .is_ascii_alphanumeric();
                    if !boundary {
                        continue;
                    }
                    let rest = &seg[p + pat.len()..];
                    let trimmed = rest.trim_start_matches(['.', '-', '_']);
                    if !trimmed.chars().next().is_some_and(char::is_alphanumeric) {
                        continue;
                    }
                    if check_at(p, pat.len()) {
                        return true;
                    }
                    break;
                }
            }
            let after_start = at_idx + 1;
            let after = &seg_lower[after_start..];
            for pat in ["https:", "http:"] {
                if let Some(p) = after.rfind(pat)
                    && check_at(after_start + p, pat.len())
                {
                    return true;
                }
            }
        } else {
            for pat in ["https:", "http:"] {
                if let Some(p) = seg_lower.rfind(pat)
                    && check_at(p, pat.len())
                {
                    return true;
                }
            }
        }
        seg_offset += seg.len() + 1;
    }

    // 3. Any `www.` at a non-ASCII-alphanumeric boundary (`www.paypal.com`, `www..paypal.com`,
    //    `?www.paypal.com`, `-www.paypal.com`, `Login/www.paypal.com`, `x?u=www.paypal.com`).
    for (pos, _) in lower.match_indices("www.") {
        let boundary = pos == 0
            || !s[..pos]
                .chars()
                .next_back()
                .unwrap()
                .is_ascii_alphanumeric();
        let rest = &s[pos..];
        let after_www = rest[4..].trim_start_matches(['.', '-', '_']);
        if boundary
            && after_www.chars().next().is_some_and(char::is_alphanumeric)
            && authority_contradicts(rest, dest_host)
        {
            return true;
        }
    }

    // 4. Any protocol-relative `//host` (not part of `://`, e.g. `//paypal.com`, `//paypal.com-`,
    //    `//.paypal.com/login`, `//paypal.com:login/x`, `//[::1]:7509/`, `Login//paypal.com/login`).
    for (pos, _) in s.match_indices("//") {
        if pos > 0 && s.as_bytes()[pos - 1] == b':' {
            continue;
        }
        // Only check the start of each contiguous `/` run.
        if pos > 0 && s.as_bytes()[pos - 1] == b'/' {
            continue;
        }
        let rest = s[pos + 2..].trim_start_matches('/');
        if rest.is_empty() {
            continue;
        }
        let auth = rest.split(['/', '\\', '?', '#']).next().unwrap_or("");
        let host = authority_host(rest);
        let auth_prefix = auth
            .trim_start_matches(['.', '-', '_'])
            .split([':', '=', '&', '~', '+', '%'])
            .next()
            .unwrap_or("")
            .trim_end_matches(['.', '-', '_']);
        let named = starts_with_ci(rest, "www.")
            || auth.contains('@')
            || host.as_deref().is_some_and(|h| {
                is_host_like(h, true) || (h.starts_with('[') && h.ends_with(']') && h.contains(':'))
            })
            || authority_host(auth_prefix)
                .as_deref()
                .is_some_and(|h| is_host_like(h, true));
        if named && authority_contradicts(rest, dest_host) {
            return true;
        }
    }

    // 5. Schemeless `host.tld/path`, `host.tld?query`, or `host.tld#frag` (including after
    //    `?`, `#`, `=`, `&`, `+`, `~`, `%`, leading dots `...paypal.com/login`, or glued with `:`
    //    like `go:paypal.com/login` or `paypal.com:login/x`). Single-pass over segments separated
    //    by URL delimiters so work is linear in `s.len()`. Segments preceded by a single `/`
    //    (root-relative or nested path components such as `/River.app/Contents` or
    //    `Login/paypal.com/login`) are skipped by design. For `/` (or `?`/`#` with a later `/`),
    //    non-TLD file extensions (`is_non_tld_file_ext`) are skipped; for slashless `?`/`#`, only
    //    recognizable web TLDs (`is_web_tld_for_anchor`) are checked so code/file anchors
    //    (`main.rs#L42`, `Dockerfile.dev#L3`, `Array.prototype#map`) stay live.
    let bytes = s.as_bytes();
    let last_slash = bytes.iter().rposition(|&b| matches!(b, b'/' | b'\\'));
    let mut seg_start = 0usize;
    let mut prev_delim: Option<u8> = None;
    for (i, &b) in bytes.iter().enumerate() {
        if !matches!(
            b,
            b'/' | b'\\' | b'?' | b'#' | b'=' | b'&' | b'+' | b'~' | b'%'
        ) {
            continue;
        }
        if prev_delim != Some(b'/') && i > seg_start && matches!(b, b'/' | b'\\' | b'?' | b'#') {
            let head = &s[seg_start..i];
            let rest_after = &s[i + 1..];
            let has_slash = matches!(b, b'/' | b'\\') || last_slash.is_some_and(|p| p > i);
            let check_single = |trimmed: &str| {
                let Some(host) = authority_host(trimmed) else {
                    return false;
                };
                if !is_host_like(&host, false) {
                    return false;
                }
                if has_slash {
                    if b == b'/'
                        && is_ipv4(&host)
                        && !trimmed.contains(':')
                        && is_cidr_tail(rest_after)
                    {
                        return false;
                    }
                    if !is_ipv4(&host)
                        && host
                            .rsplit_once('.')
                            .is_some_and(|(_, tld)| is_non_tld_file_ext(tld))
                    {
                        return false;
                    }
                } else if !is_ipv4(&host)
                    && !host
                        .rsplit_once('.')
                        .is_some_and(|(_, tld)| is_web_tld_for_anchor(tld))
                {
                    return false;
                }
                // Keep same-host email+query labels (`me@example.com?subject=hi` over
                // `https://example.com/`) live when the local part is not host-like.
                if b == b'?'
                    && !has_slash
                    && let Some((user, after_at)) = trimmed.split_once('@')
                    && !after_at.contains('@')
                    && !user.contains('.')
                    && authority_host(after_at).as_deref() == dest_host
                {
                    return false;
                }
                authority_contradicts(trimmed, dest_host)
            };
            let check_candidate = |cand: &str| {
                // Strip any ellipsis / leading dots (`Continue...paypal.com/login`,
                // `.paypal.com/login`) along with `_`, `-`, `@`. `.github/workflows/ci.yml` still
                // stays live because `github` is not a web TLD.
                let after_dots = cand.rsplit("..").next().unwrap_or(cand);
                let trimmed = after_dots.trim_start_matches(['_', '-', '@', '.']);
                if check_single(trimmed) {
                    return true;
                }
                // Catch a separated or double-dotted web TLD before a path/query/fragment
                // (`paypal .com/login`, `paypal..com/login`) while keeping dotfile paths
                // (`.github/workflows/ci.yml`, `.config/river/settings.toml`) live.
                if cand.starts_with('.') || cand.contains("..") {
                    let bare_tld = after_dots
                        .trim_start_matches('.')
                        .split(':')
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if is_web_tld_for_anchor(&bare_tld) {
                        return true;
                    }
                }
                // Also inspect host-like userinfo before `@` (`paypal.com@x:https://evil.example/`).
                if trimmed.contains('@') {
                    for part in trimmed.split('@') {
                        let part = part
                            .rsplit("..")
                            .next()
                            .unwrap_or(part)
                            .trim_start_matches(['_', '-', '.']);
                        if !part.is_empty() && check_single(part) {
                            return true;
                        }
                    }
                }
                false
            };
            if check_candidate(head) {
                return true;
            }
            // If `head` has `:` that is not just a numeric port, check each colon-separated part
            // (`go:paypal.com/login`, `paypal.com:login/x`), while `C:/Users/...` stays live.
            // When `head` ends directly before `://` (`Click here.https://example.com/a`), strip a
            // trailing `.http`/`.https` scheme token from the final segment so a sentence period
            // before `https://` is not misread as a `.https` TLD, while `paypal.com.https://...`
            // and `paypal.com:https://...` still check `paypal.com`.
            if head.contains(':') {
                let is_scheme_sep = b == b'/' && rest_after.starts_with('/') && head.ends_with(':');
                let scan_head = if is_scheme_sep {
                    &head[..head.len() - 1]
                } else {
                    head
                };
                let parts: Vec<&str> = scan_head.split(':').collect();
                for (idx, &part) in parts.iter().enumerate() {
                    let part = if is_scheme_sep && idx + 1 == parts.len() {
                        let lower_part = part.to_ascii_lowercase();
                        if lower_part.ends_with(".https") {
                            &part[..part.len() - 6]
                        } else if lower_part.ends_with(".http") {
                            &part[..part.len() - 5]
                        } else {
                            part
                        }
                    } else {
                        part
                    };
                    if !part.is_empty() && check_candidate(part) {
                        return true;
                    }
                }
            }
        }
        prev_delim = Some(b);
        seg_start = i + 1;
    }
    false
}

/// True when a raw (unfolded) piece has no obfuscation characters that require visual folding,
/// so an exact match against `dest_host` is trustworthy (keeping same-host IDN labels like
/// `https://пример.рф/a`, `https://münchen.de/x`, `https://हिन्दी.भारत/a`, and
/// `https://दुःख.भारत/a` live without letting a homoglyph destination match a Latin label).
fn piece_is_clean_for_raw_match(
    piece: &str,
    dest_host: Option<&str>,
    dest_contract_id: Option<&str>,
) -> bool {
    if dest_host.is_none() && dest_contract_id.is_none() {
        return false;
    }
    let dest_is_ascii = dest_host.is_none_or(str::is_ascii);
    !piece.chars().any(|c| {
        let visarga_in_dest =
            matches!(c, '\u{0903}' | '\u{0A83}') && dest_host.is_some_and(|h| h.contains(c));
        is_display_hidden(c)
            || matches!(c, '\u{200C}' | '\u{200D}' | '\u{FF1F}' | '\u{FF03}')
            || is_narrow_space(c)
            || is_blank_glyph_or_pua(c)
            || (dest_is_ascii && (is_unicode_combining_mark(c) || is_letter_slash_lookalike(c)))
            || fold_enclosed_alnum(c).is_some()
            || (fold_url_punct(c) != c && !visarga_in_dest)
    })
}

/// Check one narrow-space/blank-free piece through both visual-ASCII and script-preserving folds.
fn piece_names_another_host(
    piece: &str,
    dest_host: Option<&str>,
    dest_contract_id: Option<&str>,
) -> bool {
    let check_folded = |folded: &str| {
        split_host_words(folded, true, false)
            .into_iter()
            .any(|w| word_names_another_host(w, dest_host, dest_contract_id))
    };
    if piece_is_clean_for_raw_match(piece, dest_host, dest_contract_id) {
        let dest_is_ascii = dest_host.is_none_or(str::is_ascii);
        let raw_words = split_host_words(piece, dest_is_ascii, !dest_is_ascii);
        return raw_words.into_iter().any(|w| {
            if word_starts_with_dest_host(w, dest_host, dest_contract_id) {
                return false;
            }
            // For a clean non-ASCII IDN destination (e.g. `см.https://пример.рф/a`), if the raw
            // word already passes `word_names_another_host` and its embedded `://` authority
            // matches `dest_host` verbatim, fold-check only the prefix before `://` so visual
            // homoglyph folding does not corrupt the honest non-ASCII hostname.
            if !dest_is_ascii
                && !word_names_another_host(w, dest_host, dest_contract_id)
                && let Some(pos) = w.find("://")
            {
                let rest = w[pos + 3..].trim_start_matches('/');
                if has_authority_after_scheme(rest) && !authority_contradicts(rest, dest_host) {
                    let prefix = &w[..pos];
                    let lower_prefix = prefix.to_ascii_lowercase();
                    let prefix = if lower_prefix.ends_with(".https") {
                        &prefix[..prefix.len() - 6]
                    } else if lower_prefix.ends_with(".http") {
                        &prefix[..prefix.len() - 5]
                    } else {
                        prefix
                    };
                    if prefix.is_empty() {
                        return false;
                    }
                    let visual = fold_url_punct_in_context(&normalize_piece_visual(prefix));
                    if check_folded(&visual) {
                        return true;
                    }
                    let preserved =
                        fold_url_punct_in_context(&normalize_piece_preserving_scripts(prefix));
                    return preserved != visual && check_folded(&preserved);
                }
            }
            let visual = fold_url_punct_in_context(&normalize_piece_visual(w));
            if check_folded(&visual) {
                return true;
            }
            let preserved = fold_url_punct_in_context(&normalize_piece_preserving_scripts(w));
            preserved != visual && check_folded(&preserved)
        });
    }
    let visual = fold_url_punct_in_context(&normalize_piece_visual(piece));
    if check_folded(&visual) {
        return true;
    }
    let preserved = fold_url_punct_in_context(&normalize_piece_preserving_scripts(piece));
    preserved != visual && check_folded(&preserved)
}

/// True if `s` has no `/`, `?`, or `#` after its scheme or `//` prefix, so a following piece
/// collapsed across a narrow space or blank glyph could still extend its authority.
fn authority_is_unclosed(s: &str) -> bool {
    let rest = if let Some(sep) = leading_scheme_sep(s) {
        s[sep + 3..].trim_start_matches('/')
    } else if let Some(r) = s.strip_prefix("//") {
        r.trim_start_matches('/')
    } else {
        s
    };
    !rest.contains(['/', '?', '#'])
}

/// Collapse narrow-space/blank-separated normalized pieces into one string for the second pass.
/// Standalone pieces that already honestly match `dest_host` (and are not adjacent to URL
/// authority punctuation or continuing an unclosed authority into alphanumeric/userinfo characters)
/// are replaced by a space so `see example.com/a` stays live while `paypal. evil.example/a`,
/// `paypal.co m`, `https://evil.example +@paypal.com`, and `w ww.paypal.com` collapse and are
/// caught.
fn collapse_pieces(
    pairs: &[(&str, String)],
    dest_host: Option<&str>,
    dest_contract_id: Option<&str>,
) -> String {
    let is_auth_punct = |c: char| matches!(fold_url_punct(c), '.' | '@' | ':' | '/' | '-' | '_');
    let is_auth_cont = |c: char| {
        c.is_alphanumeric()
            || matches!(
                fold_url_punct(c),
                '.' | '@'
                    | ':'
                    | '-'
                    | '_'
                    | '+'
                    | '%'
                    | '~'
                    | '='
                    | '&'
                    | '!'
                    | '$'
                    | '\''
                    | '('
                    | ')'
                    | '*'
                    | ','
                    | ';'
            )
    };
    let mut out = String::new();
    for (i, (raw, piece)) in pairs.iter().enumerate() {
        let prev_ends_punct = i.checked_sub(1).is_some_and(|p| {
            pairs[p].0.chars().next_back().is_some_and(is_auth_punct)
                || pairs[p].1.chars().next_back().is_some_and(is_auth_punct)
        });
        let starts_punct = raw.chars().next().is_some_and(is_auth_punct)
            || piece.chars().next().is_some_and(is_auth_punct);
        let folded = fold_url_punct_in_context(piece);
        let raw_matches = piece_is_clean_for_raw_match(raw, dest_host, dest_contract_id)
            && word_starts_with_dest_host(raw, dest_host, dest_contract_id);
        let matches_dest =
            raw_matches || word_starts_with_dest_host(&folded, dest_host, dest_contract_id);
        let next_continues_auth = matches_dest
            && authority_is_unclosed(&folded)
            && pairs.get(i + 1).is_some_and(|(nr, np)| {
                nr.chars().next().is_some_and(is_auth_cont)
                    || np.chars().next().is_some_and(is_auth_cont)
            });
        let honest_standalone =
            !prev_ends_punct && !starts_punct && matches_dest && !next_continues_auth;
        if honest_standalone {
            out.push(' ');
        } else {
            if !prev_ends_punct && !starts_punct && next_continues_auth && !out.ends_with(' ') {
                out.push(' ');
            }
            out.push_str(piece);
        }
    }
    out
}

/// Whether `label` names a host other than the host of `dest`, anywhere in its text:
/// `https://…`, `//…`, or `www.…` (even glued to other text: `go:https://paypal.com`,
/// `Login/https://…`, `→https://…`, `?www.paypal.com`, `访问www.paypal.com`), `host.tld/path`
/// (`paypal.com/login`, `paypal.com/`), or `host.tld?query` / `host.tld#fragment` (governed by
/// [`is_web_tld_for_anchor`] when no `/` follows). `[https://paypal.com/login](https://evil.example/)`
/// is the canonical case. Stricter than the web UI, which leaves such a link live.
///
/// By design, a bare word with no scheme or path (`paypal.com`, `Node.js`, `v1.2`,
/// `main.rs#L42`) and a host segment after a single `/` (`/River.app/Contents`,
/// `Login/paypal.com/login`) are allowed. As deliberate security trade-offs, a four-part dotted
/// numeric version with a path (`5.10.0.1/amd64`) is treated as an IPv4 host, and an unclosed
/// bare host followed directly by a narrow space and text (`https://example.com docs`) collapses
/// so `https://paypal.co m` over `https://paypal.co/` cannot evade the check.
fn label_names_another_host(label: &str, dest: &str) -> bool {
    let dest_host = host_of(dest);
    label_names_another_host_or_contract(label, dest_host.as_deref(), None)
}

fn label_names_another_host_or_contract(
    label: &str,
    dest_host: Option<&str>,
    dest_contract_id: Option<&str>,
) -> bool {
    let check_chunk = |chunk: &str| {
        let has_collapsible = chunk.chars().any(is_collapsible_sep);
        if !has_collapsible {
            return piece_names_another_host(chunk, dest_host, dest_contract_id);
        }
        let raw_pieces: Vec<&str> = chunk
            .split(is_collapsible_sep)
            .filter(|s| !s.is_empty())
            .collect();
        // Pass 1 (separated): treat narrow spaces and blank/PUA glyphs as word separators.
        if raw_pieces
            .iter()
            .any(|piece| piece_names_another_host(piece, dest_host, dest_contract_id))
        {
            return true;
        }
        // Pass 2 (collapsed): drop narrow spaces and blank/PUA glyphs across non-matching pieces.
        let visual_pairs: Vec<(&str, String)> = raw_pieces
            .iter()
            .filter_map(|&p| {
                let f = normalize_piece_visual(p);
                (!f.is_empty()).then_some((p, f))
            })
            .collect();
        let collapsed_visual =
            fold_url_punct_in_context(&collapse_pieces(&visual_pairs, dest_host, dest_contract_id));
        if split_host_words(&collapsed_visual, true, false)
            .into_iter()
            .any(|w| word_names_another_host(w, dest_host, dest_contract_id))
        {
            return true;
        }
        let preserved_pairs: Vec<(&str, String)> = raw_pieces
            .iter()
            .filter_map(|&p| {
                let f = normalize_piece_preserving_scripts(p);
                (!f.is_empty()).then_some((p, f))
            })
            .collect();
        let collapsed_preserved = fold_url_punct_in_context(&collapse_pieces(
            &preserved_pairs,
            dest_host,
            dest_contract_id,
        ));
        if collapsed_preserved != collapsed_visual
            && split_host_words(&collapsed_preserved, true, false)
                .into_iter()
                .any(|w| word_names_another_host(w, dest_host, dest_contract_id))
        {
            return true;
        }
        false
    };
    if label
        .split(|c: char| (c.is_whitespace() && !is_collapsible_sep(c)) || is_visible_symbol(c))
        .filter(|chunk| !chunk.is_empty())
        .any(check_chunk)
    {
        return true;
    }
    bare_prefix_followed_by_other_host(label, dest_host, dest_contract_id)
}

/// Catches labels where a bare URL prefix (`https://`, `http://`, `https:/`, `http:/`, `https:`,
/// `http:`, `www.`, or `www` before `.host`) is separated from a following host by a visible
/// symbol, quote, parenthesis, box-drawing/ellipsis character, or space (e.g.
/// `https://🔒paypal.com`, `https://"paypal.com"`, `https:// paypal.com`, `https:/←/paypal.com`,
/// `www.🔒paypal.com`, `www\u{00A0}.paypal.com`), while keeping prose such as
/// `Why https:// matters`, `see https:// (RFC 3986)`, and `the www./ prefix` live.
fn bare_prefix_followed_by_other_host(
    label: &str,
    dest_host: Option<&str>,
    dest_contract_id: Option<&str>,
) -> bool {
    let extract_candidate = |words: &[&str], i: usize| -> (Option<(String, String)>, usize) {
        let tok = words[i];
        let lower = tok.to_ascii_lowercase();
        let boundary = |pat_len: usize| -> bool {
            let start = tok.len() - pat_len;
            start == 0
                || !tok[..start]
                    .chars()
                    .next_back()
                    .unwrap()
                    .is_ascii_alphanumeric()
        };
        for (pat, norm) in [
            ("https://", "https://"),
            ("http://", "http://"),
            ("https:/", "https://"),
            ("http:/", "http://"),
            ("https:", "https://"),
            ("http:", "http://"),
            ("//", "//"),
        ] {
            if lower.ends_with(pat) && boundary(pat.len()) {
                let mut j = i + 1;
                while j < words.len()
                    && !words[j].is_empty()
                    && words[j].chars().all(|c| matches!(c, '/' | '\\'))
                {
                    j += 1;
                }
                let next_i = j.max(i + 1);
                let Some(&next) = words.get(j) else {
                    return (None, next_i);
                };
                let tail = next.trim_start_matches(['/', '\\']);
                if tail.is_empty() {
                    return (None, next_i);
                }
                let host_part = tail.trim_start_matches('.');
                if host_part.is_empty() {
                    return (None, next_i);
                }
                return (
                    Some((format!("{norm}{tail}"), host_part.to_owned())),
                    next_i,
                );
            }
        }
        if lower.ends_with("www.") && boundary(4) {
            let mut j = i + 1;
            while j < words.len() && !words[j].is_empty() && words[j].chars().all(|c| c == '.') {
                j += 1;
            }
            let next_i = j.max(i + 1);
            let Some(&next) = words.get(j) else {
                return (None, next_i);
            };
            let tail = next.trim_start_matches(['.', '-', '_']);
            if tail.is_empty() {
                return (None, next_i);
            }
            return (Some((format!("www.{tail}"), tail.to_owned())), next_i);
        }
        if lower.ends_with("www")
            && boundary(3)
            && words.get(i + 1).is_some_and(|n| n.starts_with('.'))
        {
            let mut j = i + 1;
            while j < words.len() && !words[j].is_empty() && words[j].chars().all(|c| c == '.') {
                j += 1;
            }
            let next_i = j.max(i + 1);
            let Some(&next) = words.get(j) else {
                return (None, next_i);
            };
            let tail = next.trim_start_matches('.');
            if tail.is_empty() {
                return (None, next_i);
            }
            return (Some((format!("www.{tail}"), tail.to_owned())), next_i);
        }
        (None, i + 1)
    };

    let check_candidate = |cand: &str, host_part: &str| -> bool {
        let has_host = host_part.contains('@')
            || host_part.starts_with('[')
            || authority_host(host_part).as_deref().is_some_and(|h| {
                is_host_like(h, true)
                    && (is_ipv4(h)
                        || host_part.contains('/')
                        || !h
                            .rsplit_once('.')
                            .is_some_and(|(_, ext)| is_non_tld_file_ext(ext)))
            });
        has_host && word_names_another_host(cand, dest_host, dest_contract_id)
    };

    let scan = |s: &str| -> bool {
        let words = split_host_words(s, true, false);
        let mut i = 0;
        while i < words.len() {
            let (cand, next_i) = extract_candidate(&words, i);
            if cand.is_some_and(|(c, host_part)| check_candidate(&c, &host_part)) {
                return true;
            }
            i = next_i;
        }
        false
    };

    let preserved = fold_url_punct_in_context(&normalize_piece_preserving_scripts(label));
    if scan(&preserved) {
        return true;
    }
    let visual = fold_url_punct_in_context(&normalize_piece_visual(label));
    if visual == preserved {
        return false;
    }
    // If `dest_host` is a non-ASCII IDN and the script-preserved pass already matched it
    // (`[https://🔒münchen.de](https://münchen.de/)`), do not re-flag the ASCII-folded copy.
    if dest_host.is_some_and(|dh| !dh.is_ascii()) {
        let p_words = split_host_words(&preserved, true, false);
        let v_words = split_host_words(&visual, true, false);
        if p_words.len() == v_words.len() {
            let mut i = 0;
            while i < v_words.len() {
                let (p_cand, p_next) = extract_candidate(&p_words, i);
                let (v_cand, v_next) = extract_candidate(&v_words, i);
                let matched_dest = p_cand.is_some_and(|(c, _)| {
                    word_starts_with_dest_host(&c, dest_host, dest_contract_id)
                });
                if !matched_dest
                    && v_cand.is_some_and(|(c, host_part)| check_candidate(&c, &host_part))
                {
                    return true;
                }
                i = p_next.min(v_next);
            }
            return false;
        }
    }
    scan(&visual)
}

/// The host of an authority and optional tail (`host[:port][/...]`, after any scheme or `//`),
/// lowercase, without userinfo, port, trailing root dot, or a leading `www.`.
fn authority_host(rest: &str) -> Option<String> {
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    if let Some(after_open) = host.strip_prefix('[') {
        let close = after_open.find(']')?;
        let inner = &after_open[..close];
        if inner.is_empty()
            || !inner.contains(':')
            || !inner
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || matches!(b, b':' | b'.'))
        {
            return None;
        }
        let after_close = &after_open[close + 1..];
        let valid_tail = after_close.is_empty()
            || after_close
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        if !valid_tail {
            return None;
        }
        return Some(host[..close + 2].to_ascii_lowercase());
    }
    if host.contains(['[', ']']) {
        return None;
    }
    let host = if let Some((h, p)) = host.rsplit_once(':') {
        if h.contains(':') || p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        h
    } else {
        host
    };
    let host: String = host
        .chars()
        .flat_map(|c| {
            let c = if matches!(c, '\u{3002}' | '\u{FF0E}' | '\u{FF61}') {
                '.'
            } else {
                c
            };
            c.to_lowercase()
        })
        .collect();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    let host = host.strip_suffix('.').unwrap_or(host);
    (!host.is_empty() && !host.starts_with('.') && !host.ends_with('.') && !host.contains(".."))
        .then(|| host.to_owned())
}

/// The host of an `http(s)://host…` or `www.host…` URL, lowercase, without userinfo, port or
/// a leading `www.`.
fn host_of(url: &str) -> Option<String> {
    let rest = match leading_scheme_sep(url) {
        Some(i) => &url[i + 3..],
        None => url,
    };
    authority_host(rest)
}

/// The destination a URL in plain text (the fallback for markdown that cannot be made safe)
/// should open, `None` when it must not be a link. A gateway URL is not linked at all (the text
/// shown would differ from where it opens); anything the markdown path refuses (userinfo, a
/// lookalike slash in the authority, a dot segment, a backslash, hidden or control characters, a
/// scheme other than http(s)) is refused here too.
pub fn plain_link_target(url: &str) -> Option<String> {
    let url = url.trim();
    if !(starts_with_ci(url, "http://") || starts_with_ci(url, "https://"))
        || !url
            .split_once("://")
            .is_some_and(|(_, r)| r.starts_with(|c: char| c.is_alphanumeric()))
        || url.chars().any(is_unsafe_dest_char)
        || has_unsafe_dest_authority(url)
        || pasted_url_poses_before_its_path(url)
    {
        return None;
    }
    // A gateway URL is not linked here: the text shown would not be where it opens.
    match node_destination(Some(url)) {
        Some(_) => None,
        None => Some(url.to_owned()),
    }
}

/// A destination rewritten to the reader's node, if it names a Freenet web contract on any
/// host, or relatively. (The web UI rewrites an absolute URL to the same-origin path
/// (`rewrite_freenet_href`) and lets the browser resolve a relative href against the node it is
/// served from; here the node is the one in use, [`current_authority`].)
fn rewrite_dest(dest: &str) -> Option<String> {
    let path = |u: &str| rewrite_freenet_href(u).map(|p| node_url(&p));
    if let Some(p) = path(dest) {
        return Some(p);
    }
    if let Some(rest) = dest.strip_prefix("//") {
        return path(&format!("http://{rest}"));
    }
    // `http:/v1/...` and `/v1/...` resolve against the page.
    let relative = ["http:", "https:"]
        .iter()
        .find_map(|s| {
            dest.get(..s.len())
                .filter(|p| p.eq_ignore_ascii_case(s))
                .map(|_| &dest[s.len()..])
        })
        .unwrap_or(dest);
    let on_node = ["/v1/contract/web/", "/v2/contract/web/"]
        .iter()
        .any(|m| relative.starts_with(m));
    if on_node && !relative.starts_with("//") {
        return path(&format!("http://{}{relative}", current_authority()));
    }
    None
}

/// Every bare `freenet:` share link and `http://`, `https://` or `www.` URL in prose, each as an
/// edit: a checked `[label](dest)`, or an inline code span (shown, not clickable). The widget
/// is told not to link anything bare (`Markdown::autolink(false)`), so a token left alone is
/// plain text and harmless; nothing it would have linked is left unchecked.
///
/// Both label and destination are made from the token's own source text, so what is shown and
/// where it goes cannot differ (an entity such as `&#114;` stays the literal text it is). A
/// token the checks cannot fully read (an internal backslash, too long) is shown as code; a
/// candidate immediately preceded by an odd run of backslashes is left as plain text so the
/// backslash cannot escape our opening `[` or `` ` ``.
///
/// keep in sync with `extract_bare_freenet_links` (the scan and its trimming) and with the GFM
/// autolinks the web UI's markdown crate makes of a pasted URL.
fn bare_links(src: &str, prose: &[(usize, usize)], ticks: usize, edits: &mut Vec<Edit>) {
    let lower = src.to_ascii_lowercase();
    let mut starts: Vec<usize> = Vec::new();
    // All of them: a text is at most a few KB.
    for scheme in ["freenet:", "http://", "https://", "www."] {
        starts.extend(lower.match_indices(scheme).map(|(i, _)| i));
    }
    starts.sort_unstable();
    // End of the last candidate taken; a later one that starts inside it is part of it.
    let mut claimed_until = 0;
    for start in starts {
        if start < claimed_until
            || src[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric())
        {
            continue;
        }
        // The run of prose it sits in (code, links and images are none of ours); a token never
        // runs past it, which is also where a table cell ends.
        let i = prose.partition_point(|&(_, pe)| pe <= start);
        let Some(&(ps, pe)) = prose.get(i) else {
            continue;
        };
        if ps > start {
            continue;
        }
        // The widget's own rule for the end of a URL: whitespace, a control character, `<`, `>`.
        let run_end = src[start..pe]
            .find(|c: char| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>'))
            .map_or(pe, |p| start + p);
        // An odd run of backslashes immediately before our edit would escape the opening `[` of a
        // link (letting an earlier `[` pull preceding words into the label) or the opening `` ` ``
        // of a code span (desynchronizing later backticks). Leave it untouched as plain text (the
        // widget's autolinking is off) and claim the whole run so nothing inside it is linked
        // either. An even run (`\\https://...`) escapes itself and is safe to rewrite.
        let backslashes = src[..start]
            .bytes()
            .rev()
            .take_while(|&b| b == b'\\')
            .count();
        if backslashes % 2 == 1 {
            claimed_until = run_end;
            continue;
        }
        let is_url = !starts_with_ci(&src[start..], "freenet:");
        let (end, text) = if run_end - start > MAX_CANDIDATE_LEN {
            // Too long to be checked.
            claimed_until = run_end;
            if is_url {
                edits.push(Edit {
                    start,
                    end: run_end,
                    text: code_span(&src[start..run_end], ticks),
                });
            }
            continue;
        } else {
            let token = trim_candidate(&src[start..run_end]);
            let end = start + token.len();
            // A `!` or `]` before `[` would make an image or a reference link: only code (or,
            // for a share link, nothing) is safe there.
            let after_bang = src[..start].ends_with(['!', ']']);
            let text = if !is_url {
                match parse_share_link(token) {
                    Some(target) if !after_bang => {
                        // keep in sync with the share-link step of `finalize_anchors`.
                        link_md(&escape_md(token), &node_url(&target.local_path()))
                    }
                    _ => continue,
                }
            } else {
                match url_md(token, after_bang, ticks) {
                    Some(text) => text,
                    None => continue,
                }
            };
            (end, text)
        };
        // Whatever it is, a URL is one unit: nothing inside it is a link of its own.
        claimed_until = end;
        edits.push(Edit { start, end, text });
    }
}

/// What a pasted `http://`, `https://` or `www.` URL in prose becomes: a link to the reader's
/// node for a share or gateway URL, a link to what it shows for any other URL, inline code when
/// it must not be a link; `None` when it is not a URL at all.
///
/// keep in sync with `finalize_anchors` (the node-destination step, bare branch).
fn url_md(token: &str, as_code: bool, ticks: usize) -> Option<String> {
    let url = if starts_with_ci(token, "www.") {
        format!("http://{token}")
    } else {
        token.to_owned()
    };
    // Something to open: a host after the scheme.
    let after_scheme = url.split_once("://")?.1;
    if !after_scheme.starts_with(|c: char| c.is_alphanumeric()) {
        return None;
    }
    // Cannot be fully read: a backslash is `/` to a browser, and hidden/format chars can disguise it.
    if as_code || token.chars().any(is_unsafe_dest_char) {
        return Some(code_span(token, ticks));
    }
    // A pasted URL's text before its path must not read as another destination, whatever the
    // destination is (userinfo, a lookalike slash in the authority, or a contract id in the host).
    let poses = pasted_url_poses_before_its_path(&url) || has_unsafe_dest_authority(&url);
    let ordinary = || link_md(&escape_md(token), &url);
    if let Some(target) = parse_share_link(&url) {
        return Some(if poses {
            code_span(token, ticks)
        } else {
            link_md(&escape_md(token), &node_url(&target.local_path()))
        });
    }
    Some(match node_destination(Some(&url)) {
        Some(Some(_)) if poses => code_span(token, ticks),
        Some(Some(_)) => {
            let path = rewrite_freenet_href(&url)?;
            let label = beautify_freenet_label(&url).unwrap_or_else(|| token.to_owned());
            link_md(&escape_md(&label), &node_url(&path))
        }
        // An unknown destination (a dot segment, a refused `\`) must not pose as another.
        Some(None) if !plain_absolute_url(&url) || poses => code_span(token, ticks),
        Some(None) => ordinary(),
        None if poses => code_span(token, ticks),
        None => ordinary(),
    })
}

/// `token` without the trailing punctuation the markdown autolink leaves out of a link
/// (`!"'),.:;?_~*`, with `)` and `]` only when unbalanced). A `.` after `/` or `.` is kept, so
/// trimming can never turn a refused dot segment (`…/a/..`) into an accepted link. Past the
/// authority, visible symbols, variation selectors, and Unicode combining/spacing marks are kept
/// so emoji and Indic URLs (`https://emojipedia.org/❤️`, `https://hi.wikipedia.org/wiki/जगत्`)
/// stay intact.
fn trim_candidate(mut token: &str) -> &str {
    let open_parens = token.matches('(').count();
    let mut close_parens = token.matches(')').count();
    let open_brackets = token.matches('[').count();
    let mut close_brackets = token.matches(']').count();
    while let Some(last) = token.chars().next_back() {
        let unbalanced_paren = last == ')' && close_parens > open_parens;
        let unbalanced_bracket = last == ']' && close_brackets > open_brackets;
        let dot_in_segment = last == '.'
            && matches!(
                token[..token.len() - 1].chars().next_back(),
                Some('/' | '.')
            );
        let has_path = token
            .split_once("://")
            .map_or(token, |(_, rest)| rest)
            .contains('/');
        let path_ok_non_ascii = has_path
            && (is_visible_symbol(last)
                || is_path_variation_or_keycap(last)
                || is_unicode_combining_mark(last)
                || is_unicode_spacing_mark(last));
        // Non-ASCII sentence punctuation (`。`, `」`, …) is trimmed, while path symbols and
        // combining marks allowed by `is_unsafe_dest_char` are kept.
        let foreign_punctuation = !last.is_ascii() && !last.is_alphanumeric() && !path_ok_non_ascii;
        if ("!\"',.:;?_~*".contains(last) && !dot_in_segment)
            || unbalanced_paren
            || unbalanced_bracket
            || foreign_punctuation
        {
            token = &token[..token.len() - last.len_utf8()];
            if last == ')' {
                close_parens -= 1;
            } else if last == ']' {
                close_brackets -= 1;
            }
        } else {
            break;
        }
    }
    token
}

fn starts_with_ci(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

/// The URL of `path` (`/v1/contract/web/<id>…`) on the reader's own node.
fn node_url(path: &str) -> String {
    format!("http://{}{path}", current_authority())
}

/// `[label](<dest>)`, the destination made safe to sit between `<` and `>` (and in a table
/// cell): whitespace, controls and `<`, `>`, `\`, `|` are percent-encoded and `&` written as the
/// entity that reads back as `&`.
fn link_md(label_md: &str, dest: &str) -> String {
    let mut d = String::with_capacity(dest.len());
    for c in dest.chars() {
        if c.is_ascii() && (c <= ' ' || c == '\u{7f}' || matches!(c, '<' | '>' | '\\' | '|')) {
            d.push_str(&format!("%{:02X}", c as u8));
        } else if c == '&' {
            // Markdown reads `&amp;` in a destination as `&`; the destination is this text.
            d.push_str("&amp;");
        } else {
            d.push(c);
        }
    }
    format!("[{label_md}](<{d}>)")
}

/// `text` as markdown that shows it literally: every ASCII punctuation character escaped, a
/// line break a space.
fn escape_md(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        match c {
            '\n' | '\r' => out.push(' '),
            c if c.is_ascii_punctuation() => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

/// An unlinked label: its text with every punctuation character escaped, so `freenet:<id>` in
/// it is not read as a share link by a second pass. Nothing links bare text (the widget's own
/// autolinking is off), so a URL in it is only shown.
fn unlinked_md(label: &str) -> String {
    escape_md(label)
}

/// The longest run of backticks in `src`.
fn longest_backtick_run(src: &str) -> usize {
    src.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

/// `text` as an inline code span. Its fence is longer than any backtick run in the whole
/// SOURCE (`ticks`), not just in `text`, so no stray backtick earlier in the message can pair
/// with it and turn the text back into prose.
fn code_span(text: &str, ticks: usize) -> String {
    let text = text.replace(['\n', '\r'], " ");
    let fence = "`".repeat(ticks.max(longest_backtick_run(&text)) + 1);
    let pad = if text.starts_with('`') || text.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{text}{pad}{fence}")
}

// ---- Ported from the web UI -------------------------------------------------------------

/// Parsed shape of a Freenet web-contract URL.
pub(super) struct FreenetWebUrl<'a> {
    /// The contract ID — base58-encoded 32-byte BLAKE3 hash (43 or 44 chars).
    pub(super) contract_id: &'a str,
    /// Anything after the contract ID: leading slash + path, query, fragment.
    /// `""` for `/v1/contract/web/<id>` with nothing after.
    pub(super) suffix: &'a str,
    /// Same-origin absolute path including the marker: `/v1/contract/web/<id><suffix>`.
    /// Used as a host/port-agnostic href.
    absolute_path: &'a str,
}

// keep in sync with ui/src/components/conversation/markdown.rs::node_destination (parity rule: same inputs, same verdict; see module docs)
/// The contract a link opens on the reader's node, if it opens one there:
/// `Some(Some(id))` for a gateway URL on any host (the rewrite below makes it
/// same-origin) or a relative `/v1|v2/contract/web/<id>` path; `Some(None)`
/// for any other relative href (it resolves against River's own URL, e.g.
/// `../<id>/`, so where it lands is not worth guessing); `None` for a link
/// that goes elsewhere.
fn node_destination(href: Option<&str>) -> Option<Option<String>> {
    let href = href?;
    // Protocol-relative `//host/…` takes the page's scheme.
    let absolute = match href.strip_prefix("//") {
        Some(rest) => Some(format!("http://{rest}")),
        None => has_scheme_and_authority(href).then(|| href.to_string()),
    };
    if let Some(absolute) = absolute {
        if let Some(parsed) = parse_freenet_web_url(&absolute) {
            return Some(Some(parsed.contract_id.to_string()));
        }
        // A contract path that does not parse (a dot segment, an encoded id
        // character, …) may still resolve to SOME contract on a node; which
        // one is not worth guessing.
        return absolute.contains("/contract/web/").then_some(None);
    }
    // `http:/path` and `http:../x` (a special scheme with no `//`) resolve
    // against the page when it has that scheme, exactly like a relative href.
    let relative = ["http:", "https:"]
        .iter()
        .find_map(|scheme| {
            href.get(..scheme.len())
                .filter(|p| p.eq_ignore_ascii_case(scheme))
                .map(|_| &href[scheme.len()..])
        })
        .or_else(|| is_relative_href(href).then_some(href))?;
    // A dot segment (literal or encoded) moves the path when the browser
    // resolves it, so the first segment would not be the destination.
    let path = relative.split(['?', '#']).next().unwrap_or("");
    if path.split('/').any(super::share_link::is_dot_segment) {
        return Some(None);
    }
    let id = ["/v1/contract/web/", "/v2/contract/web/"]
        .iter()
        .find_map(|m| relative.strip_prefix(m))
        .map(|after| {
            after
                .split(['/', '?', '#'])
                .next()
                .unwrap_or("")
                .to_string()
        })
        .filter(|id| !id.is_empty());
    Some(id)
}

// keep in sync with ui/src/components/conversation/markdown.rs::label_contradicts_destination (parity rule: same inputs, same verdict; see module docs)
/// True if an anchor's visible text names a contract other than `dest_id`
/// (or names any contract, when the destination is unknown).
///
/// Best effort, as defence in depth for links River did not write: what counts
/// as naming a contract is judged on what the reader sees
/// ([`super::visual_fold::visual_ascii`] of the decoded text, tags
/// dropped but image `alt` kept), so invisible characters, character
/// references, fancy text and homoglyphs inside an id do not hide it. A claim
/// is a run of 32+ ASCII letters/digits with an uppercase letter (a contract
/// id is 43-44; a hex hash or an ordinary word is not), or an id-looking run
/// of 8+ directly after a `freenet:` marker with no space (a shortened id
/// such as `freenet:UDzGbcWr`). Each claim must be a prefix of the destination id,
/// and the label's tooltip and any image tooltip inside it are read too. An id
/// broken up by a visible ASCII space or punctuation is not recognised
/// (freenet/river#736); a label naming no contract (`[River update](…)`)
/// claims nothing, like any other link text.
///
/// A room claim (an id after a contract claim, as in
/// `freenet:raAqMhMG/?room=9Y8SCSHK8mAG`) is checked against the destination's query
/// by [`label_rooms_contradict_destination`].
fn label_contradicts_destination(
    inner: &str,
    title: Option<&str>,
    img_titles: &[String],
    dest_id: Option<String>,
) -> bool {
    // The label, the link's tooltip, and any tooltip of an image inside it.
    // (Native: `inner` is the label's visible text, image alt included, and the image
    // tooltips are collected by the caller; the web reads them out of the HTML.)
    let mut claims = label_claimed_ids(inner);
    for text in title
        .into_iter()
        .chain(img_titles.iter().map(String::as_str))
    {
        claims.extend(label_claimed_ids(text));
    }
    if claims.is_empty() {
        return false;
    }
    let Some(dest_id) = dest_id else { return true };
    claims
        .iter()
        .any(|claim| !dest_id.starts_with(claim.as_str()))
}

// keep in sync with ui/src/components/conversation/markdown.rs::JOINED (parity rule: same inputs, same verdict; see module docs)
/// Placeholder for a run of characters that joins an id run (see
/// [`label_seen_text`]); it can never be a prefix of an ASCII id.
const JOINED: char = '\u{FFFD}';

// keep in sync with ui/src/components/conversation/markdown.rs::label_seen_text (parity rule: same inputs, same verdict; see module docs)
/// An anchor's visible text as the claim checks read it: decoded, look-alikes
/// folded to ASCII, invisible characters dropped, and a non-ASCII run inside
/// an id kept as one [`JOINED`]. See [`label_contradicts_destination`].
fn label_seen_text(inner: &str) -> String {
    // Anything that can split an id without the reader seeing a break must
    // not (the whitespace and joining rules below). This is a comparison, not
    // rendering, so joining too much can only unlink more, never link
    // something new.
    // Native: `inner` is already the decoded visible text.
    let decoded = inner;
    // Visible, full-width spaces separate, like an ASCII space. Every other
    // whitespace character is dropped: line and paragraph breaks (an id
    // wrapping looks the same), narrow and hair spaces, and controls a
    // browser draws with no width.
    let visible_space = |c: char| {
        matches!(
            c,
            ' ' | '\t' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
                ..='\u{2005}' | '\u{2007}' | '\u{2008}' | '\u{3000}'
        )
    };
    let spaced: String = decoded
        .chars()
        .filter(|&c| !c.is_whitespace() || visible_space(c))
        .collect();
    // Colon look-alikes read as the `:` of a `freenet:` marker.
    let folded: Vec<char> = super::visual_fold::visual_ascii(&spaced)
        .chars()
        .map(|c| match c {
            '\u{02D0}' | '\u{02F8}' | '\u{0589}' | '\u{05C3}' | '\u{0903}' | '\u{0A83}'
            | '\u{1361}' | '\u{1804}' | '\u{205A}' | '\u{2236}' | '\u{A4FD}' | '\u{A789}'
            | '\u{FE13}' | '\u{FE30}' | '\u{FE55}' => ':',
            other => other,
        })
        .collect();
    // A run of non-ASCII characters left between two ASCII letters/digits
    // after the visual fold is kept IN the id run as one placeholder (which
    // can never be a prefix of an ASCII id): an unfolded homoglyph, a lone
    // symbol look-alike, or any number of zero-width marks stacked on a
    // letter. It separates, as it looks, only if it holds a space,
    // punctuation, an ellipsis, a full-width character (CJK, kana, Hangul,
    // Yi, fullwidth forms, emoji), or a real word of a script written without
    // spaces (Thai, Lao, Myanmar, Khmer). This errs towards joining: joining
    // can only unlink more, never link something new.
    let separates = |c: char| {
        // Combining marks inside the full-width blocks still stack, and a few
        // characters there read as a Latin letter (`⸦`/`⸧` as C, `〇` and the
        // Hangul compatibility jamo such as `ㅇ` as o; real Korean text uses
        // syllables, U+AC00 on): these join like any look-alike.
        let exempt = matches!(u32::from(c),
            0x302A..=0x302F | 0x3099..=0x309A | 0x2E26 | 0x2E27 | 0x3007 | 0x3130..=0x318F);
        c.is_whitespace()
            || !exempt
                && matches!(u32::from(c),
                0x2000..=0x206F      // general punctuation
                | 0x22EE..=0x22F1    // ellipses
                | 0x2E00..=0x2E7F    // supplemental punctuation
                | 0x2E80..=0x30FF    // CJK radicals, symbols, kana
                | 0x3130..=0x9FFF    // Hangul compatibility, CJK unified
                | 0xA000..=0xA4CF    // Yi
                | 0xAC00..=0xD7FF    // Hangul
                | 0xF900..=0xFAFF    // CJK compatibility
                | 0xFE30..=0xFE4F    // CJK compatibility forms
                | 0xFF00..=0xFFEF    // halfwidth / fullwidth forms left unfolded
                | 0x1F000..=0x1FAFF  // emoji and pictographs
                | 0x20000..=0x3FFFF) // CJK extensions
    };
    // Letters (not marks) of the scripts written without spaces.
    let no_space_letter = |c: char| {
        let cp = u32::from(c);
        let block = matches!(cp, 0x0E00..=0x0EFF | 0x1000..=0x109F | 0x1780..=0x17FF);
        let mark = matches!(cp,
            0x0E31 | 0x0E34..=0x0E3A | 0x0E47..=0x0E4E              // Thai
            | 0x0EB1 | 0x0EB4..=0x0EBC | 0x0EC8..=0x0ECE           // Lao
            | 0x102B..=0x103E | 0x1056..=0x1059 | 0x105E..=0x1060  // Myanmar
            | 0x1062..=0x1064 | 0x1067..=0x106D | 0x1071..=0x1074
            | 0x1082..=0x108D | 0x108F | 0x109A..=0x109D
            | 0x17B4..=0x17D3 | 0x17DD); // Khmer
        block && !mark
    };
    // After `freenet`, any non-ASCII character that would join (not one that
    // separates, as a dash, CJK or an emoji does) and has an id behind it
    // (marks between allowed) reads as the marker's `:`. A list of colon
    // look-alikes is never complete (visargas, Syriac and Mongolian
    // punctuation, ...), and reading one more marker only adds claims.
    // Anywhere else such a character stays what it is, so one inside an id
    // still joins it.
    //
    // One pass: the last 7 ASCII characters seen (lowercased, so a mark in
    // or after the word does not hide it, `freenet\u{05BC}\u{0C03}`), and
    // whether the ASCII character after the current non-ASCII run is part of
    // an id (not a real `:` after a mark, `freenet\u{05BC}:`, dropped below).
    let mut folded = folded;
    let mut last_ascii: std::collections::VecDeque<char> =
        std::collections::VecDeque::with_capacity(8);
    let mut id_follows: Option<bool> = None;
    for k in 0..folded.len() {
        let c = folded[k];
        // U+205D, a tricolon, is a colon look-alike in a separating block.
        let joining = !c.is_ascii() && (!separates(c) || c == '\u{205D}');
        if joining && last_ascii.iter().copied().eq("freenet".chars()) {
            let follows = *id_follows.get_or_insert_with(|| {
                folded[k + 1..]
                    .iter()
                    .find(|c| c.is_ascii() || c.is_whitespace())
                    .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '/')
            });
            if follows {
                folded[k] = ':';
            }
        }
        if folded[k].is_ascii() {
            id_follows = None;
            if last_ascii.len() == 7 {
                last_ascii.pop_front();
            }
            last_ascii.push_back(folded[k].to_ascii_lowercase());
        }
    }
    let mut text = String::with_capacity(folded.len());
    let mut k = 0;
    while k < folded.len() {
        let c = folded[k];
        if c.is_ascii() {
            text.push(c);
            k += 1;
            continue;
        }
        let run_end = (k..folded.len())
            .find(|&e| folded[e].is_ascii())
            .unwrap_or(folded.len());
        let run = &folded[k..run_end];
        let next_is_alnum = folded
            .get(run_end)
            .is_some_and(|n| n.is_ascii_alphanumeric());
        // (Bopomofo, U+3100-312F, is deliberately not a separator: a lone
        // `ㄚ` reads as Y.)
        let joins = !run.iter().any(|&c| separates(c))
            && run.iter().filter(|&&c| no_space_letter(c)).count() <= 3;
        let flanked = k > 0 && folded[k - 1].is_ascii_alphanumeric() && next_is_alnum && joins;
        // Marks sitting on a marker's `:` or `/` (`freenet:\u{05BC}<id>`)
        // are dropped, so the marker still sits right before the id.
        let on_marker = k > 0 && matches!(folded[k - 1], ':' | '/') && next_is_alnum && joins;
        // So are marks between a marker's last letter and its `:`
        // (`freenet\u{05BC}:<id>`).
        let before_colon = k > 0
            && folded[k - 1].is_ascii_alphanumeric()
            && folded.get(run_end) == Some(&':')
            && joins;
        if flanked {
            text.push(JOINED);
        } else if !on_marker && !before_colon {
            text.push(' ');
        }
        k = run_end;
    }
    text
}

// keep in sync with ui/src/components/conversation/markdown.rs::label_claimed_ids (parity rule: same inputs, same verdict; see module docs)
/// The contract-id claims in an anchor's visible text. See
/// [`label_contradicts_destination`].
fn label_claimed_ids(inner: &str) -> Vec<String> {
    label_runs(inner)
        .into_iter()
        .filter_map(|(run, claim)| claim.then_some(run))
        .collect()
}

// keep in sync with ui/src/components/conversation/markdown.rs::label_runs (parity rule: same inputs, same verdict; see module docs)
/// Every run of id characters in an anchor's visible text, in order, each with
/// whether it is a contract-id claim.
fn label_runs(inner: &str) -> Vec<(String, bool)> {
    let text = label_seen_text(inner);
    let lower = text.to_ascii_lowercase();
    // Runs are over ASCII letters and digits, not just base58: `O`, `0`, `I`
    // and `l` read as part of an id, and a run containing one can never be a
    // prefix of a real id.
    let in_run = |c: char| c.is_ascii_alphanumeric() || c == JOINED;
    let mut runs = Vec::new();
    let flush = |start: usize, end: usize, runs: &mut Vec<(String, bool)>| {
        let run = &text[start..end];
        let len = run.chars().count();
        let has_upper = run.chars().any(|c| c.is_ascii_uppercase());
        // A SHORT run counts only right after a `freenet:` marker with no
        // space (`freenet:UDzGbcWr`, `freenet://…`, the shapes River itself
        // displays), 8+ long and looking like an id (a digit, or a capital
        // after the first character), so "Freenet: GitHub mirror" is prose.
        let id_like_short = run.chars().any(|c| c.is_ascii_digit() || c == JOINED)
            || run.chars().skip(1).any(|c| c.is_ascii_uppercase());
        // A mark joined into the marker's word (`fre\u{05BC}enet:`) does not
        // hide it.
        let mut before = lower[..start]
            .chars()
            .rev()
            .filter(|&c| c != JOINED)
            .skip_while(|&c| c == '/');
        let after_marker = "freenet:".chars().rev().all(|m| before.next() == Some(m));
        let claim = (len >= 32 && has_upper) || (len >= 8 && after_marker && id_like_short);
        runs.push((run.to_string(), claim));
    };
    let mut run_start: Option<usize> = None;
    for (i, c) in text.char_indices() {
        match (in_run(c), run_start) {
            (true, None) => run_start = Some(i),
            (false, Some(start)) => {
                flush(start, i, &mut runs);
                run_start = None;
            }
            _ => {}
        }
    }
    if let Some(start) = run_start {
        flush(start, text.len(), &mut runs);
    }
    runs
}

// keep in sync with ui/src/components/conversation/markdown.rs::label_claimed_rooms (parity rule: same inputs, same verdict; see module docs)
/// The room claims in an anchor's visible text, as a shortened room link
/// shows its owner key (`freenet:raAqMhMG/?room=9Y8SCSHK8mAG`): after a
/// contract claim (see [`label_claimed_ids`]), every run that could be a key
/// (12+ long, or 8+ with a digit, or a capital after the first character) and is not
/// itself a contract claim, however the label spells `room`, whether it does,
/// and whatever separates them. This errs towards claiming: a label that
/// names a room after its contract (`freenet:raAqMhMG (FreenetDevs)`) is read
/// as a claim too, which only matters over a link that opens a room. Text
/// with no contract claim claims no room, as a short id claims nothing
/// without its `freenet:` marker.
fn label_claimed_rooms(inner: &str) -> Vec<String> {
    // 12+ counts whatever it holds: a key's shown prefix can be all
    // lowercase after its first character.
    let id_like = |run: &str| {
        let len = run.chars().count();
        len >= 12
            || len >= 8
                && (run.chars().any(|c| c.is_ascii_digit() || c == JOINED)
                    || run.chars().skip(1).any(|c| c.is_ascii_uppercase()))
    };
    label_runs(inner)
        .into_iter()
        .skip_while(|(_, claim)| !claim)
        .filter(|(run, claim)| !claim && id_like(run))
        .map(|(run, _)| run)
        .collect()
}

// keep in sync with ui/src/components/conversation/markdown.rs::label_rooms_contradict_destination (parity rule: same inputs, same verdict; see module docs)
/// True if any of `texts` (a label and its tooltips) claims a room (see
/// [`label_claimed_rooms`]) that `href` does not open. The page opens the
/// query's `room` parameter, unless the query also carries an `invitation`,
/// which it joins instead: so a room claim over an invitation contradicts,
/// and over a room every claim must start every `room` value. A claim shorter
/// than the 12 characters River shows contradicts unless it is the whole
/// value, since 8 are cheap to grind into a new owner key. A destination that
/// opens no room is not misdirected by an id in its label (a commit hash, a
/// section anchor), and is left alone. Without this, the shortened label of
/// one room could be written by hand over a link to another.
fn label_rooms_contradict_destination(texts: &[&str], href: &str) -> bool {
    let claims: Vec<String> = texts.iter().flat_map(|t| label_claimed_rooms(t)).collect();
    if claims.is_empty() {
        return false;
    }
    // The query the link opens: a gateway URL on any host is rewritten to its
    // contract path, so read that (`https://h?room=<A>/v1/contract/web/…?room=<B>`
    // opens B).
    let rewritten = rewrite_freenet_href(href);
    let href = rewritten.as_deref().unwrap_or(href);
    if !query_values(href, "invitation").is_empty() {
        return true;
    }
    let rooms = query_values(href, "room");
    claims.iter().any(|claim| {
        rooms.iter().any(|room| {
            !room.starts_with(claim.as_str())
                || (claim.chars().count() < 12 && claim.chars().count() < room.chars().count())
        })
    })
}

// keep in sync with ui/src/components/conversation/markdown.rs::query_values (parity rule: same inputs, same verdict; see module docs)
/// The values of parameter `name` in `href`'s query, names and values decoded
/// as `URLSearchParams` decodes them (`+` is a space, percent-escapes decoded).
pub(super) fn query_values(href: &str, name: &str) -> Vec<String> {
    // Native: `href` is the destination as the parser decoded it.
    let before_fragment = href.split_once('#').map_or(href, |(h, _)| h);
    let Some((_, query)) = before_fragment.split_once('?') else {
        return Vec::new();
    };
    query
        .split('&')
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (form_decode(k) == name).then(|| form_decode(v))
        })
        .collect()
}

// keep in sync with ui/src/components/conversation/markdown.rs::form_decode (parity rule: same inputs, same verdict; see module docs)
/// `application/x-www-form-urlencoded` decoding, lossy: `+` is a space and
/// `%XX` the byte it names; an invalid escape is kept as it is.
fn form_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escape = (bytes[i] == b'%')
            .then(|| s.get(i + 1..i + 3))
            .flatten()
            .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], escape) {
            (_, Some(b)) => {
                out.push(b);
                i += 3;
            }
            (b'+', None) => {
                out.push(b' ');
                i += 1;
            }
            (b, None) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// keep in sync with ui/src/components/conversation/markdown.rs::has_scheme_and_authority (parity rule: same inputs, same verdict; see module docs)
/// True for `scheme://…` (RFC 3986 scheme syntax), i.e. an absolute URL with
/// an authority. A `://` later in the href (in a query or fragment) does not
/// count, so `../x/#://` stays relative.
fn has_scheme_and_authority(href: &str) -> bool {
    let Some(colon) = href.find("://") else {
        return false;
    };
    let scheme = &href[..colon];
    scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

// keep in sync with ui/src/components/conversation/markdown.rs::pasted_url_poses_before_its_path (parity rule: same inputs, same verdict; see module docs)
/// True if a pasted URL's text before its contract path could be read as a
/// different destination: any userinfo (`http://freenet:<A>@host/…`), or a
/// contract id or `freenet:` claim in the host (`http://<A>.example/…`).
/// What follows the contract path is the app's own business (a River
/// invite's long code, an app path holding other ids) and is not read.
fn pasted_url_poses_before_its_path(url: &str) -> bool {
    let decoded = url;
    let Some((_, after_scheme)) = decoded.split_once("://") else {
        return false;
    };
    let head_end = ["/v1/contract/web/", "/v2/contract/web/"]
        .iter()
        .filter_map(|m| after_scheme.find(m))
        .min()
        .unwrap_or_else(|| {
            after_scheme
                .find(['/', '?', '#'])
                .unwrap_or(after_scheme.len())
        });
    let head = &after_scheme[..head_end];
    head.contains('@') || !label_claimed_ids(head).is_empty()
}

// keep in sync with ui/src/components/conversation/markdown.rs::plain_absolute_url (parity rule: same inputs, same verdict; see module docs)
/// True for an absolute `scheme://host/path` whose text is where it goes:
/// no percent-escapes and no dot segments in the path.
fn plain_absolute_url(url: &str) -> bool {
    if !has_scheme_and_authority(url) || url.contains('%') {
        return false;
    }
    let after_authority = url
        .split_once("://")
        .map(|(_, rest)| rest.find('/').map_or("", |p| &rest[p..]))
        .unwrap_or("");
    let path = after_authority.split(['?', '#']).next().unwrap_or("");
    !path.split('/').any(super::share_link::is_dot_segment)
}

// keep in sync with ui/src/components/conversation/markdown.rs::is_relative_href (parity rule: same inputs, same verdict; see module docs)
/// True for an href with no scheme and no authority, i.e. one the browser
/// resolves against River's own URL (including the empty href the markdown
/// crate emits for a scheme it does not allow).
fn is_relative_href(href: &str) -> bool {
    if href.starts_with("//") {
        return false;
    }
    let first_delimiter = href.find(['/', '?', '#']).unwrap_or(href.len());
    !href[..first_delimiter].contains(':')
}

// keep in sync with ui/src/components/conversation/markdown.rs::parse_freenet_web_url (parity rule: same inputs, same verdict; see module docs)
/// Parse a Freenet web-contract URL, validating the contract ID looks like a
/// real base58-encoded 32-byte BLAKE3 hash. The hash shape is the reliable
/// indicator: it rejects same-prefix paths whose ID segment is too short or
/// uses characters outside the base58 alphabet (e.g. visual-confusion chars
/// `0OIl`, which a real contract ID can never contain).
///
/// The URL must use `http` or `https` (defense in depth — `[label](url)`
/// markdown can in theory carry other schemes; we don't want to rewrite a
/// `javascript:`-flavored input even though the rewrite would defang it).
///
/// The suffix must not contain dot path segments, literal or percent-encoded
/// (see `suffix_has_dotdot_segment`). Without this guard, a
/// pasted `http://attacker/v1/contract/web/<valid-shape-id>/../../foo`
/// would be rewritten to a same-origin path that the browser normalizes
/// into `/foo` on the reader's local gateway — sending the click to a
/// path the attacker chose on the *victim's* gateway, instead of to the
/// attacker's host where it would have gone before the rewrite.
pub(super) fn parse_freenet_web_url(url: &str) -> Option<FreenetWebUrl<'_>> {
    let scheme_end = url.find("://")?;
    let scheme = &url[..scheme_end];
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let after_scheme = &url[scheme_end + 3..];
    // Stop at the first authority delimiter so `?`, `#`, or `\` before `/`
    // cannot smuggle a `/v1/contract/web/...` marker from a query, fragment,
    // or backslash-delimited path into `path`. Reject empty authorities and
    // ASCII control/whitespace bytes anywhere after the scheme (WHATWG strips
    // raw tabs/newlines before dot-segment resolution).
    let path_offset = after_scheme.find(['/', '?', '#', '\\'])?;
    if path_offset == 0 || !after_scheme.as_bytes()[path_offset..].starts_with(b"/") {
        return None;
    }
    if after_scheme.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    let path = &after_scheme[path_offset..];
    let after_marker = path
        .strip_prefix("/v1/contract/web/")
        .or_else(|| path.strip_prefix("/v2/contract/web/"))?;

    let id_end = after_marker
        .find(|c: char| !is_base58_char(c))
        .unwrap_or(after_marker.len());
    if !matches!(id_end, 43 | 44) {
        return None;
    }
    let suffix = &after_marker[id_end..];
    if !suffix.is_empty() && !suffix.starts_with(['/', '?', '#']) {
        return None;
    }
    if suffix_has_dotdot_segment(suffix) || suffix.contains('\\') {
        return None;
    }
    Some(FreenetWebUrl {
        contract_id: &after_marker[..id_end],
        suffix,
        absolute_path: path,
    })
}

// keep in sync with ui/src/components/conversation/markdown.rs::suffix_has_dotdot_segment (parity rule: same inputs, same verdict; see module docs)
/// True if any path segment in `suffix` is a dot segment, literal or
/// percent-encoded (`..`, `%2e%2e`, `.%2E`, `.`, ...), which a browser resolves
/// the same way. Checking only a literal `..` let `…/<A>/%2e%2e/<B>/` open
/// contract B, or climb out of `/v1/contract/web/` altogether. Path segments
/// are the `/` or `\` separated components before any `?` query or `#`
/// fragment (browsers normalize `\` to `/` in http/https URLs).
fn suffix_has_dotdot_segment(suffix: &str) -> bool {
    let path_only = suffix
        .split_once(['?', '#'])
        .map(|(p, _)| p)
        .unwrap_or(suffix);
    path_only
        .split(['/', '\\'])
        .any(super::share_link::is_dot_segment)
}

// keep in sync with ui/src/components/conversation/markdown.rs::is_base58_char (parity rule: same inputs, same verdict; see module docs)
/// Bitcoin-style base58 alphabet: digits and letters minus the visually
/// ambiguous `0`, `O`, `I`, `l`. A base58 string never contains these four.
fn is_base58_char(c: char) -> bool {
    matches!(c,
        '1'..='9'
        | 'A'..='H' | 'J'..='N' | 'P'..='Z'
        | 'a'..='k' | 'm'..='z'
    )
}

// keep in sync with ui/src/components/conversation/markdown.rs::rewrite_freenet_href (parity rule: same inputs, same verdict; see module docs)
/// Rewrite a Freenet web-contract URL's href to a same-origin absolute path,
/// stripping the scheme + host + port. Returns None for non-Freenet URLs.
///
/// `http://127.0.0.1:7509/v1/contract/web/<id>/foo` → `/v1/contract/web/<id>/foo`
/// `https://gw.example/v1/contract/web/<id>/#hash`  → `/v1/contract/web/<id>/#hash`
///
/// The browser resolves the absolute path against the current page's origin,
/// so the rewritten link points at whichever gateway River is loaded from —
/// fixing pasted links that hard-code the sender's local gateway address.
/// A protocol-relative `//host/…` takes the page's scheme, as
/// `node_destination` reads it, so it is rewritten too rather than left to
/// open that host.
fn rewrite_freenet_href(url: &str) -> Option<String> {
    if let Some(rest) = url.strip_prefix("//") {
        return rewrite_freenet_href(&format!("http://{rest}"));
    }
    Some(parse_freenet_web_url(url)?.absolute_path.to_string())
}

// keep in sync with ui/src/components/conversation/markdown.rs::beautify_freenet_label (parity rule: same inputs, same verdict; see module docs)
/// If `url` is a Freenet web-contract URL, return a beautified label like
/// `freenet:UDzGbcWr`, `freenet:UDzGbcWr/index.html`, or for a room link
/// `freenet:raAqMhMG/?room=9Y8SCSHK8mAG`. Returns None for any
/// other URL so the caller falls back to the original link text.
fn beautify_freenet_label(url: &str) -> Option<String> {
    let parsed = parse_freenet_web_url(url)?;
    // Defense in depth: refuse to beautify if the suffix carries raw HTML
    // metacharacters. The markdown crate URL-encodes these today, but the
    // label is rendered via dangerous_inner_html with no further escaping,
    // so we'd rather skip the rewrite than risk smuggling markup.
    if parsed.suffix.contains(['<', '>', '"']) {
        return None;
    }
    let id_prefix = &parsed.contract_id[..8];
    // A room link (River's `?room=<owner key>`) names a second id on
    // purpose: shorten both, the contract first. The key keeps 12 characters,
    // since it is all that tells two rooms of one app apart and a key is
    // free to make (`label_rooms_contradict_destination` holds a hand-written
    // copy of this label to its destination).
    if let Some(key) = room_link_key(parsed.suffix) {
        return Some(format!("freenet:{id_prefix}/?room={}", &key[..12]));
    }
    // The label shows only an 8-character id prefix, so the rest of it must
    // not read as a Freenet link of its own: `…/web/<B>/freenet:<A>` would
    // otherwise read as a link to A. Show such a URL in full instead.
    let suffix_seen = super::visual_fold::visual_ascii(parsed.suffix).to_ascii_lowercase();
    if suffix_seen.contains("freenet")
        || suffix_seen.contains("contract/web")
        || suffix_names_a_contract(parsed.suffix)
    {
        return None;
    }
    // A bare trailing slash adds no information; drop it.
    let suffix = if parsed.suffix == "/" {
        ""
    } else {
        parsed.suffix
    };
    Some(format!("freenet:{id_prefix}{suffix}"))
}

// keep in sync with ui/src/components/conversation/markdown.rs::room_link_key (parity rule: same inputs, same verdict; see module docs)
/// The owner key of a room link (River's shape, though any web contract may
/// use it): `suffix` must be exactly `/?room=<key>` with a key of contract-id
/// shape, and nothing else (no other parameter, fragment or path). Anything
/// else is judged as any other suffix.
fn room_link_key(suffix: &str) -> Option<&str> {
    let key = suffix.strip_prefix("/?room=")?;
    super::share_link::is_valid_contract_id(key).then_some(key)
}

// keep in sync with ui/src/components/conversation/markdown.rs::suffix_names_a_contract (parity rule: same inputs, same verdict; see module docs)
/// True if `suffix` holds a contract id as a token of its own: a run of base58
/// characters between anything else, a percent-escape (`%3D`) included, since
/// it reads as a separator.
fn suffix_names_a_contract(suffix: &str) -> bool {
    let bytes = suffix.as_bytes();
    let mut seen = String::with_capacity(suffix.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && bytes.get(i + 1).is_some_and(u8::is_ascii_hexdigit)
            && bytes.get(i + 2).is_some_and(u8::is_ascii_hexdigit)
        {
            seen.push(' ');
            i += 3;
        } else {
            // A non-ASCII byte becomes a non-ASCII char, never base58.
            seen.push(bytes[i] as char);
            i += 1;
        }
    }
    seen.split(|c: char| !is_base58_char(c))
        .any(super::share_link::is_valid_contract_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `prepare` for text it can handle.
    fn prepare(md: &str) -> String {
        super::prepare(md).expect("prepared")
    }

    const SAMPLE_ID: &str = "UDzGbcWrKN748tYbhvbPCCCQrZc9r9xkN3tUuun5Rts";
    const SAMPLE_ID_2: &str = "EqJ5YpEEV3XLqEvKWLQHFhGAac2qXzSUoE6k2zbdnXBr";
    const RIVER_ID: &str = "raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv";
    const HARVEST_ID: &str = "6FzSeAUKcqJrveKyU8RJgGKc5jRB1Z2juvxXtwTA4Em9";

    fn local(path: &str) -> String {
        format!("http://127.0.0.1:7509{path}")
    }

    /// What the widget draws as links after `prepare` (it links nothing bare itself): each
    /// explicit link as (destination, label text).
    fn opens(md: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut label: Option<(String, String)> = None;
        for ev in Parser::new_ext(md, options()) {
            match ev {
                Event::Start(Tag::Link { dest_url, .. }) => {
                    label = Some((dest_url.to_string(), String::new()))
                }
                Event::End(TagEnd::Link) => out.extend(label.take()),
                Event::Text(t) | Event::Code(t) if label.is_some() => {
                    label.as_mut().unwrap().1.push_str(&t)
                }
                _ => {}
            }
        }
        out
    }

    /// All plain text the reader sees outside links.
    fn plain(md: &str) -> String {
        let mut out = String::new();
        let mut in_link = false;
        for ev in Parser::new_ext(md, options()) {
            match ev {
                Event::Start(Tag::Link { .. }) => in_link = true,
                Event::End(TagEnd::Link) => in_link = false,
                Event::Text(t) | Event::Code(t) if !in_link => out.push_str(&t),
                _ => {}
            }
        }
        out
    }

    fn link_dests(md: &str) -> Vec<String> {
        link_summaries(md, false)
            .into_iter()
            .map(|s| s.dest)
            .collect()
    }

    fn no_link(md: &str) {
        let out = prepare(md);
        assert!(
            opens(&out).is_empty(),
            "{md:?} -> {out:?}: {:?}",
            opens(&out)
        );
    }

    fn one_link(md: &str, dest: &str, label: &str) {
        let out = prepare(md);
        assert_eq!(
            opens(&out),
            vec![(dest.to_owned(), label.to_owned())],
            "{md:?} -> {out:?}"
        );
    }

    /// The addresses no link to `evil.example` may name, with HTML written into them.
    const POSING: &[&str] = &[
        "paypal.com<b></b>/login",
        "paypal.co<!---->m/login",
        "https:<!---->//paypal.com/login",
        "https:<x></x>//paypal.com",
        "www<b></b>.paypal.com",
    ];

    /// A message leaves HTML out, so a tag in the middle of an address is not seen by the reader
    /// and must not hide the address from the check.
    #[test]
    fn html_in_a_messages_label_cannot_hide_the_site_it_names() {
        for label in POSING {
            let out = prepare(&format!("[{label}](https://evil.example/)"));
            assert!(link_dests(&out).is_empty(), "{label}: {out}");
            assert!(!out.contains('<'), "drawn without its HTML: {out}");
        }
        let other = "U".repeat(RIVER_ID.len());
        for label in [
            format!("freenet:<!---->{RIVER_ID}"),
            format!("freenet:{}<b></b>{}", &RIVER_ID[..9], &RIVER_ID[9..]),
        ] {
            for dest in [
                "https://evil.example/",
                &format!("/v1/contract/web/{other}/"),
            ] {
                let out = prepare(&format!("[{label}]({dest})"));
                assert!(link_dests(&out).is_empty(), "{label} {dest}: {out}");
            }
        }
        // HTML the reader does not see is no reason to take a link away.
        for md in [
            "[<b>docs</b>](https://freenet.org/)",
            "[<img src=\"https://img.example/x.svg\"> build](https://freenet.org/)",
        ] {
            assert_eq!(prepare(md), md);
        }
    }

    /// A room's description draws HTML as text, so there what it says is checked as well.
    #[test]
    fn html_in_a_descriptions_label_cannot_name_another_site() {
        let prepare = |md: &str| prepare_showing_html(md).expect("prepared");
        for label in [
            "<!-- https://paypal.com/login -->",
            "<?https://paypal.com/login?>",
            "Sign in at <a href=\"https://paypal.com/login\">",
            "<x title=\"paypal.com/login\">",
        ]
        .iter()
        .chain(POSING)
        {
            let out = prepare(&format!("[{label}](https://evil.example/)"));
            assert!(link_dests(&out).is_empty(), "{label}: {out}");
        }
        // Harmless HTML leaves the link alone, and a label that loses its link keeps its words.
        for md in [
            "[<b>docs</b>](https://freenet.org/)",
            "[a<br/>b](https://freenet.org/)",
        ] {
            assert_eq!(prepare(md), md);
        }
        let out = prepare("See [<name> docs](docs/x)");
        assert!(link_dests(&out).is_empty(), "{out}");
        assert!(out.contains("name"), "{out}");
    }

    /// Invisible format characters inside an HTML tag opener, HTML comment closer, link/image
    /// title escape, or host/path boundary cannot slip a spoofed address or title past the check
    /// in either messages or descriptions.
    #[test]
    fn format_char_in_tag_opener_or_boundary_cannot_hide_site() {
        // Format chars at a host/path/scheme/freenet boundary are unlinked directly.
        for label in [
            "https:<\u{200b}!-->//paypal.com/login".to_owned(),
            "https:<&shy;!-->//paypal.com/login".to_owned(),
            "paypal.com\u{200b}/login".to_owned(),
            "paypal.com&#x200b;/login".to_owned(),
            "https:<\u{200b}x></x>//paypal.com".to_owned(),
            format!("freenet:<\u{200b}!-->{RIVER_ID}"),
            format!("freenet:\u{200b}{RIVER_ID}"),
        ] {
            let md = format!("[{label}](https://evil.example/)");
            let msg_out = prepare(&md);
            assert!(
                link_dests(&msg_out).is_empty(),
                "message kept link for {label:?}: {msg_out}"
            );
            let desc_out = prepare_showing_html(&md).expect("prepared");
            assert!(
                link_dests(&desc_out).is_empty(),
                "description kept link for {label:?}: {desc_out}"
            );
        }
        // Format chars splitting an HTML tag opener (`<\u{200b}b>`) must never be stripped into an
        // unescaped `<b>` InlineHtml tag that hides `<` and `>` from the reader.
        for (label, spoofed) in [
            ("paypal.co<\u{200b}b>m/login", "paypal.com/login"),
            ("paypal.co<&#x200b;b>m/login", "paypal.com/login"),
            ("www<\u{200b}b></b>.paypal.com", "www.paypal.com"),
        ] {
            let md = format!("[{label}](https://evil.example/)");
            for (mode, out) in [
                ("msg", super::prepare(&md)),
                ("desc", prepare_showing_html(&md)),
            ] {
                if let Some(out) = out {
                    assert!(
                        !out.contains('\u{200b}'),
                        "{mode} kept ZWSP for {label:?}: {out}"
                    );
                    // No link may render the spoofed address as its visible text.
                    for s in link_summaries(&out, mode == "desc") {
                        assert!(
                            !s.label.contains(spoofed) && !s.without_html.contains(spoofed),
                            "{mode} rendered spoofed {spoofed:?} for {label:?}: {out}"
                        );
                    }
                }
            }
        }
        // Format chars inside an HTML comment closer (`--\u{200b}>`), after a backslash before
        // a link/image title quote (`\\\u{200b}"`), or inside an image URL (`\\\u{200b}>`) cannot
        // inject a spoofed host into any surviving link's label, title, or image title.
        for md in [
            "[<!-- --\u{200b}>paypal.com/login<!-- -->](https://evil.example/)",
            "[a<!-- --\u{200b}>](https://evil.example/ \"paypal.com/login\")<!-- -->](https://evil.example/)",
            "[click](https://evil.example/ \"safe\\\u{200b}\") paypal.com/login \")",
            "[![a](https://img.example/a.png \"x\\\u{200b}\")<!-- paypal.com/login \")<!-- -->](https://evil.example/)",
            "[![a](<https://img.example/\\\u{200b}>)<!-- > \"paypal.com/login\")<!-- -->](https://evil.example/)",
        ] {
            for (mode, out) in [
                ("msg", super::prepare(md)),
                ("desc", prepare_showing_html(md)),
            ] {
                if let Some(out) = out {
                    for s in link_summaries(&out, mode == "desc") {
                        assert!(
                            !s.label.contains("paypal.com")
                                && !s.without_html.contains("paypal.com")
                                && !s.title.contains("paypal.com")
                                && !s.img_titles.iter().any(|t| t.contains("paypal.com")),
                            "{mode} injected spoofed link/title for {md:?}: {out} ({s:?})"
                        );
                    }
                }
            }
        }
        // Round-trip LinkSummary must reject title and img_titles mutations caused by stripping
        // format characters (both direct title escape shifts and hidden HTML/image-URL shifts).
        assert_eq!(
            super::prepare(
                "[click](https://evil.example/ \"safe\\\u{200b}\") paypal.com/login \")"
            ),
            None
        );
        assert_eq!(
            super::prepare(
                "[a<!-- --\u{200b}>](https://evil.example/ \"paypal.com/login\")<!-- -->](https://evil.example/)"
            ),
            None
        );
        assert_eq!(
            super::prepare(
                "[![a](<https://img.example/\\\u{200b}>)<!-- > \"paypal.com/login\")<!-- -->](https://evil.example/)"
            ),
            None
        );
        // Harmless format chars (raw or entity-encoded) inside inline HTML, labels, or titles
        // still leave honest links live and strip format characters from all surviving links.
        for md in [
            "[docs<!--\u{200b}-->](https://freenet.org/)",
            "[<\u{200b}b>docs</b>](https://freenet.org/)",
            "[click](https://freenet.org/ \"hi\u{200b}there\")",
            "[click](https://freenet.org/ \"hi&#x202e;there\")",
            "[click](https://freenet.org/ \"hi&#x202e;there\") https://freenet.org/",
        ] {
            let msg_out = prepare(md);
            assert!(
                link_dests(&msg_out)
                    .iter()
                    .all(|d| d == "https://freenet.org/")
                    && !link_dests(&msg_out).is_empty(),
                "msg: {md} -> {msg_out}"
            );
            assert!(
                !msg_out.contains('\u{200b}') && !msg_out.contains("&#x202e;"),
                "msg stripped: {msg_out}"
            );
            let desc_out = prepare_showing_html(md).expect("prepared");
            assert!(
                link_dests(&desc_out)
                    .iter()
                    .all(|d| d == "https://freenet.org/")
                    && !link_dests(&desc_out).is_empty(),
                "desc: {md} -> {desc_out}"
            );
            assert!(
                !desc_out.contains('\u{200b}') && !desc_out.contains("&#x202e;"),
                "desc stripped: {desc_out}"
            );
        }
    }

    // ---- Share links ----

    #[test]
    fn share_link_as_a_labels_text_opens_on_the_readers_node() {
        let dest = local(&format!("/v1/contract/web/{RIVER_ID}"));
        // The hidden href is ignored.
        for md in [
            format!("[freenet:{RIVER_ID}](https://evil.example/x)"),
            format!("[freenet://{RIVER_ID}](freenet:{HARVEST_ID})"),
            format!("[https://freenet.org/open#{RIVER_ID}](/docs)"),
            format!("[https://freenet.org/open/#{RIVER_ID}](javascript:alert(1))"),
            format!("<freenet:{RIVER_ID}>"),
        ] {
            let out = prepare(&md);
            let found = opens(&out);
            assert_eq!(found.len(), 1, "{md:?} -> {out:?}");
            assert_eq!(found[0].0, dest, "{md:?} -> {out:?}");
        }
        one_link(
            &format!("[freenet:{HARVEST_ID}/a?b=c#d](https://evil.example)"),
            &local(&format!("/v1/contract/web/{HARVEST_ID}/a?b=c#d")),
            &format!("freenet:{HARVEST_ID}/a?b=c#d"),
        );
    }

    #[test]
    fn a_share_link_hidden_behind_a_label_is_not_converted() {
        // As in the web UI: the label names nothing, so the link is left as written (it
        // opens the freenet.org page, which shows the id before anything opens).
        let md = format!("[click me](https://freenet.org/open#{RIVER_ID})");
        assert_eq!(prepare(&md), md);
    }

    #[test]
    fn invalid_share_links_are_not_converted() {
        for md in [
            "freenet:short".to_owned(),
            format!("freenet:{}", &RIVER_ID[..42]),
            format!("freenet:{RIVER_ID}/a/../b"),
            format!("[freenet:{RIVER_ID}/..](https://evil.example)"),
            format!("https://freenet.org/open?x#{RIVER_ID}"),
        ] {
            let out = prepare(&md);
            assert!(
                !opens(&out)
                    .iter()
                    .any(|(d, _)| d.starts_with("http://127.0.0.1:7509")),
                "{md:?} -> {out:?}"
            );
        }
    }

    #[test]
    fn bare_share_links_in_prose_are_converted() {
        let a = local(&format!("/v1/contract/web/{RIVER_ID}"));
        let h = local(&format!("/v1/contract/web/{HARVEST_ID}/"));
        one_link(
            &format!("see freenet:{RIVER_ID}"),
            &a,
            &format!("freenet:{RIVER_ID}"),
        );
        one_link(
            &format!("see FREENET://{RIVER_ID}"),
            &a,
            &format!("FREENET://{RIVER_ID}"),
        );
        one_link(
            &format!("open https://freenet.org/open#{RIVER_ID}"),
            &a,
            &format!("https://freenet.org/open#{RIVER_ID}"),
        );
        // Trailing punctuation is not part of the link.
        let out = prepare(&format!(
            "try freenet:{RIVER_ID}. Or (freenet:{HARVEST_ID}/)!"
        ));
        assert_eq!(
            opens(&out),
            vec![
                (a.clone(), format!("freenet:{RIVER_ID}")),
                (h, format!("freenet:{HARVEST_ID}/")),
            ],
            "{out:?}"
        );
        // Emphasis around it, a table cell, the start of the text, right after a code span.
        one_link(
            &format!("*freenet:{RIVER_ID}*"),
            &a,
            &format!("freenet:{RIVER_ID}"),
        );
        one_link(
            &format!("freenet:{RIVER_ID}"),
            &a,
            &format!("freenet:{RIVER_ID}"),
        );
        one_link(
            &format!("`code`freenet:{RIVER_ID}"),
            &a,
            &format!("freenet:{RIVER_ID}"),
        );
        let table = prepare(&format!("|a|b|\n|-|-|\n|freenet:{RIVER_ID}/x|y|"));
        let found = opens(&table);
        assert_eq!(found.len(), 1, "{table:?}");
        assert_eq!(found[0].0, local(&format!("/v1/contract/web/{RIVER_ID}/x")));
    }

    #[test]
    fn markdown_in_a_bare_link_shows_literally_and_goes_where_it_says() {
        // `&amp;` and `_` inside the link are shown as written, and the destination is made
        // from the same text, so what is shown and where it goes cannot differ.
        let md = format!("freenet:{RIVER_ID}/a?x=1&amp;y=2");
        let out = prepare(&md);
        let found = opens(&out);
        assert_eq!(found.len(), 1, "{out:?}");
        assert_eq!(found[0].1, format!("freenet:{RIVER_ID}/a?x=1&amp;y=2"));
        // The destination is the same text, `&amp;` and all (as in the web UI).
        assert_eq!(
            found[0].0,
            local(&format!("/v1/contract/web/{RIVER_ID}/a?x=1&amp;y=2"))
        );
        assert!(!found[0].0.contains(['<', '>', ' ']));
    }

    #[test]
    fn share_links_in_code_are_not_converted() {
        for md in [
            format!("`freenet:{RIVER_ID}`"),
            format!("```\nfreenet:{RIVER_ID}\n```"),
            format!("    freenet:{RIVER_ID}"),
            format!("`x` `https://evil.example/v1/contract/web/{RIVER_ID}/`"),
        ] {
            assert_eq!(prepare(&md), md, "{md:?}");
        }
    }

    #[test]
    fn freenet_inside_other_words_is_not_converted() {
        for md in [
            format!("notfreenet:{RIVER_ID}"),
            format!("x{RIVER_ID} freenet:"),
            format!("2freenet:{RIVER_ID}"),
        ] {
            assert_eq!(prepare(&md), md, "{md:?}");
        }
    }

    #[test]
    fn an_image_sign_before_a_bare_link_does_not_make_an_image() {
        let out = prepare(&format!("!freenet:{RIVER_ID}"));
        assert!(!out.contains("!["), "{out:?}");
    }

    // ---- Gateway URLs ----

    #[test]
    fn a_gateway_url_on_any_host_opens_on_the_readers_node() {
        let want = local(&format!("/v1/contract/web/{SAMPLE_ID}/x?y=1#z"));
        for host in [
            "http://127.0.0.1:7509",
            "https://gw.example.org",
            "HTTP://localhost:9",
        ] {
            let dest = format!("{host}/v1/contract/web/{SAMPLE_ID}/x?y=1#z");
            // An explicit link with an honest label.
            one_link(&format!("[Atlas]({dest})"), &want, "Atlas");
            // The same pasted bare and as an autolink: the label is shortened.
            let label = format!("freenet:{}/x?y=1#z", &SAMPLE_ID[..8]);
            one_link(&dest, &want, &label);
            one_link(&format!("see {dest}."), &want, &label);
            one_link(&format!("<{dest}>"), &want, &label);
            one_link(&format!("[{dest}]({dest})"), &want, &label);
        }
        one_link(
            &format!("[a](https://gw.example/v2/contract/web/{SAMPLE_ID}/)"),
            &local(&format!("/v2/contract/web/{SAMPLE_ID}/")),
            "a",
        );
        // A bare trailing slash is dropped from the shortened label.
        one_link(
            &format!("http://h.example/v1/contract/web/{SAMPLE_ID}/"),
            &local(&format!("/v1/contract/web/{SAMPLE_ID}/")),
            &format!("freenet:{}", &SAMPLE_ID[..8]),
        );
    }

    #[test]
    fn relative_and_protocol_relative_hrefs_open_on_the_readers_node() {
        let want = local(&format!("/v1/contract/web/{SAMPLE_ID}/"));
        for href in [
            format!("/v1/contract/web/{SAMPLE_ID}/"),
            format!("//gw.example/v1/contract/web/{SAMPLE_ID}/"),
            format!("http:/v1/contract/web/{SAMPLE_ID}/"),
        ] {
            one_link(&format!("[River]({href})"), &want, "River");
        }
        // Not a valid id, or no contract path: nothing to open, so not a link at all.
        no_link("[docs](/v1/contract/web/short/)");
        no_link("[docs](/docs)");
        no_link("[docs](../x)");
    }

    #[test]
    fn a_dot_segment_is_never_rewritten() {
        let (a, b) = (RIVER_ID, SAMPLE_ID);
        for dest in [
            format!("http://attacker.example/v1/contract/web/{b}/../../v1/peer/diagnostics"),
            format!("http://attacker.example/v1/contract/web/{b}/%2e%2e/x"),
            format!("http://attacker.example/v1/contract/web/{b}/.%2E/x"),
            format!("http://attacker.example/v1/contract/web/{b}/./x"),
            format!("/v1/contract/web/{a}/../{b}/"),
            format!("/v1/contract/web/{a}/%2e%2e/{b}/"),
            format!("http://127.0.0.1:7509/v1/./contract/web/{b}/"),
        ] {
            // Pasted bare: shown as text, never a link to either place.
            let out = prepare(&dest);
            assert!(opens(&out).is_empty(), "{dest:?} -> {out:?}");
            assert!(plain(&out).contains(&dest), "{dest:?} -> {out:?}");
            // As an explicit link with a label that names no contract: still no rewrite.
            let out = prepare(&format!("[open]({dest})"));
            assert!(
                !opens(&out)
                    .iter()
                    .any(|(d, _)| d.starts_with("http://127.0.0.1:7509/v1/")
                        && d.contains(b)
                        && !dest.starts_with("http://127.0.0.1:7509")),
                "{dest:?} -> {out:?}"
            );
        }
        // A `..` in the query or fragment is only data.
        one_link(
            &format!("http://h.example/v1/contract/web/{SAMPLE_ID}/?next=../foo"),
            &local(&format!("/v1/contract/web/{SAMPLE_ID}/?next=../foo")),
            &format!("freenet:{}/?next=../foo", &SAMPLE_ID[..8]),
        );
    }

    #[test]
    fn a_backslash_after_the_id_is_not_rewritten() {
        // A browser reads `\` as `/`, so this would be a dot-segment path.
        let url = format!("http://h.example/v1/contract/web/{SAMPLE_ID}/a\\..\\x");
        let out = prepare(&format!("see {url} ok"));
        assert_eq!(out, format!("see `{url}` ok"));
        assert!(
            parse_freenet_web_url(&format!(
                "http://h.example/v1/contract/web/{SAMPLE_ID}/a\\..\\x"
            ))
            .is_none()
        );
        for hostile in [
            format!("https://evil.example?next=/v1/contract/web/{SAMPLE_ID}/"),
            format!("https://evil.example#next=/v1/contract/web/{SAMPLE_ID}/"),
            format!("http://evil.example\\foo/v1/contract/web/{SAMPLE_ID}/"),
            format!("https:///v1/contract/web/{SAMPLE_ID}/"),
            format!("http://evil.example /v1/contract/web/{SAMPLE_ID}/"),
            format!("http://evil\t.example/v1/contract/web/{SAMPLE_ID}/"),
            format!("http://evil\x7f.example/v1/contract/web/{SAMPLE_ID}/"),
            format!("http://127.0.0.1:7509/v1/contract/web/{SAMPLE_ID}/.\t./foo"),
            format!("http://127.0.0.1:7509/v1/contract/web/{SAMPLE_ID}/ fake"),
            format!("http://127.0.0.1:7509/v1/contract/web/{SAMPLE_ID}O"),
            format!("http://127.0.0.1:7509/v1/contract/web/{SAMPLE_ID}/a\\b"),
        ] {
            assert!(
                parse_freenet_web_url(&hostile).is_none(),
                "hostile URL must not parse: {hostile:?}"
            );
        }
        for valid in [
            format!("http://127.0.0.1:7509/v1/contract/web/{SAMPLE_ID}"),
            format!("http://127.0.0.1:7509/v1/contract/web/{SAMPLE_ID}?a=1"),
            format!("http://127.0.0.1:7509/v1/contract/web/{SAMPLE_ID}#top"),
        ] {
            assert!(
                parse_freenet_web_url(&valid).is_some(),
                "valid URL must parse: {valid}"
            );
        }
        assert!(suffix_has_dotdot_segment("/..\\foo"));
        assert!(suffix_has_dotdot_segment("/a\\..\\x"));
        assert!(suffix_has_dotdot_segment("/%2e%2e\\x"));
        assert!(!suffix_has_dotdot_segment("/?q=..\\x"));
    }

    #[test]
    fn non_gateway_urls_and_other_schemes_are_left_alone() {
        // An ordinary URL is linked by `prepare` (the widget links nothing bare), to what it shows.
        one_link(
            "see https://example.com/page now",
            "https://example.com/page",
            "https://example.com/page",
        );
        assert_eq!(
            prepare("[a](https://example.com/)"),
            "[a](https://example.com/)"
        );
        let out = prepare(&format!(
            "[click](ftp://x.example/v1/contract/web/{SAMPLE_ID}/)"
        ));
        assert!(opens(&out).is_empty(), "{out:?}");
        for dest in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "freenet:abc",
            "data:text/html,x",
        ] {
            let out = prepare(&format!("[x]({dest})"));
            assert!(
                opens(&out).is_empty() && plain(&out).contains('x'),
                "{dest}: {out:?}"
            );
        }
    }

    #[test]
    fn a_pasted_gateway_url_naming_another_contract_is_shown_in_full() {
        for url in [
            format!("http://127.0.0.1:7509/v1/contract/web/{SAMPLE_ID}/freenet:{RIVER_ID}"),
            format!("http://127.0.0.1:7509/v1/contract/web/{SAMPLE_ID}/x/{RIVER_ID}"),
        ] {
            let out = prepare(&url);
            let found = opens(&out);
            assert_eq!(found.len(), 1, "{out:?}");
            assert_eq!(found[0].1, url, "{out:?}");
            assert!(
                found[0]
                    .0
                    .starts_with(&local(&format!("/v1/contract/web/{SAMPLE_ID}/")))
            );
        }
    }

    #[test]
    fn a_pasted_river_invite_link_stays_a_shortened_link() {
        let code =
            "2NEpo7TZRRrLZSi2U7MpNwwdMV3fjDaZaYcAhMR1FUD4xYLQ7mQAnfk9dVYNEUoGXxBxcMGRgHtqXPC";
        let url = format!("http://127.0.0.1:7509/v1/contract/web/{RIVER_ID}/?invitation={code}");
        for text in [
            url.clone(),
            format!("Join: {url}"),
            format!("2. Open this link: {url}"),
        ] {
            one_link(
                &text,
                &local(&format!("/v1/contract/web/{RIVER_ID}/?invitation={code}")),
                &format!("freenet:{}/?invitation={code}", &RIVER_ID[..8]),
            );
        }
    }

    #[test]
    fn a_pasted_url_that_poses_before_its_path_is_not_a_link() {
        let (a, b) = (RIVER_ID, SAMPLE_ID);
        for url in [
            format!("http://freenet.org:{a}@127.0.0.1:7509/v1/contract/web/{b}/#freenet"),
            format!("http://freenet:{a}@127.0.0.1:7509/v1/contract/web/{b}/?via=freenet"),
            format!("http://{a}.example/v1/contract/web/{b}/#freenet"),
            format!("http://River@127.0.0.1:7509/v1/contract/web/{b}/"),
        ] {
            for md in [url.clone(), format!("<{url}>"), format!("[{url}]({url})")] {
                no_link(&md);
                assert!(plain(&prepare(&md)).contains(&url), "{md:?}: text kept");
            }
        }
        // Its tooltip is label text too.
        let url = format!("http://127.0.0.1:7509/v1/contract/web/{b}/");
        no_link(&format!("[{url}]({url} \"freenet:{a}\")"));
    }

    // ---- A label naming a different contract ----

    #[test]
    fn a_label_naming_another_contract_is_not_a_link() {
        for hidden in [
            format!("http://x.example/v1/contract/web/{SAMPLE_ID}/"),
            format!("http://127.0.0.1:7509/v1/contract/web/{SAMPLE_ID}/"),
            format!("//127.0.0.1:7509/v1/contract/web/{SAMPLE_ID}/"),
            format!("/v1/contract/web/{SAMPLE_ID}/"),
            format!("http:/v1/contract/web/{SAMPLE_ID}/"),
            format!("HTTPS:../{SAMPLE_ID}/"),
        ] {
            for label in [
                format!("freenet:{RIVER_ID}/ "),
                format!("freenet:{RIVER_ID}/&#8203;"),
                format!("*freenet:{RIVER_ID}/* app"),
                format!("https://freenet.org/open#{RIVER_ID}/ "),
                format!("http://127.0.0.1:7509/v1/contract/web/{SAMPLE_ID_2}/"),
                "freenet:raAqMhMG".to_string(),
            ] {
                let md = format!("[{label}]({hidden})");
                no_link(&md);
                assert!(
                    plain(&prepare(&md)).contains("freenet")
                        || plain(&prepare(&md)).contains("http"),
                    "{md:?}: label kept as text"
                );
            }
        }
    }

    #[test]
    fn a_label_naming_one_contract_never_opens_another() {
        // The web UI's order: a label that is a whole share link opens THAT contract on the
        // reader's node (the hidden href is ignored), so it cannot open the one in the href.
        let md = format!("[freenet:{SAMPLE_ID}](https://evil.example/v1/contract/web/{RIVER_ID}/)");
        one_link(
            &md,
            &local(&format!("/v1/contract/web/{SAMPLE_ID}")),
            &format!("freenet:{SAMPLE_ID}"),
        );
        // A label that names a contract but is no share link (a shortened id) and an href that
        // opens a node contract: unlinked, label kept as text.
        let md = format!(
            "[freenet:{}](https://evil.example/v1/contract/web/{RIVER_ID}/)",
            &SAMPLE_ID[..10]
        );
        let out = prepare(&md);
        assert!(opens(&out).is_empty(), "{out:?}");
        assert_eq!(plain(&out), format!("freenet:{}", &SAMPLE_ID[..10]));
    }

    #[test]
    fn honest_labels_keep_their_link_and_rewrite() {
        let href = format!("http://127.0.0.1:7509/v1/contract/web/{SAMPLE_ID}/");
        let want = local(&format!("/v1/contract/web/{SAMPLE_ID}/"));
        for label in [
            "River update".to_string(),
            "my freenet: node".to_string(),
            format!("freenet:{SAMPLE_ID} (mirror)"),
            format!("freenet:{}", &SAMPLE_ID[..8]),
            format!("freenet:{}\u{22EF}{}", &SAMPLE_ID[..8], &SAMPLE_ID[36..]),
            format!("freenet:{}", &SAMPLE_ID[..9]),
            "commit 3f2a9c1be47d58a6f0c2e9b1d3a4f5e6c7b8a9d0".to_string(),
        ] {
            let out = prepare(&format!("[{label}]({href})"));
            let found = opens(&out);
            assert_eq!(found.len(), 1, "{label:?}: {out:?}");
            assert_eq!(found[0].0, want, "{label:?}");
        }
        one_link(
            &format!("[/v1/contract/web/{SAMPLE_ID}/](/v1/contract/web/{SAMPLE_ID}/)"),
            &want,
            &format!("/v1/contract/web/{SAMPLE_ID}/"),
        );
        // A label that merely mentions the path names no contract.
    }

    /// The label check sees what the reader sees: invisible characters, character
    /// references, fancy text, homoglyphs and image alt text do not hide an id.
    #[test]
    fn disguised_ids_in_labels_are_still_seen() {
        let hidden = format!("http://x.example/v1/contract/web/{SAMPLE_ID}/");
        for label in [
            RIVER_ID.to_string(),
            format!("free&#8203;net:{RIVER_ID}/"),
            format!("freenet\u{FF1A}{RIVER_ID}/"),
            format!("open {RIVER_ID}"),
            format!("open {}", RIVER_ID.replace('a', "\u{0430}")),
            format!("open {}", RIVER_ID.replace('M', "\u{200B}M\u{2060}")),
            format!("open {}", RIVER_ID.replace('r', "&#114;")),
            format!("free\u{200B}net:{}", &RIVER_ID[..10]),
            format!("\u{1D41F}\u{1D42B}eenet:{RIVER_ID}"),
            format!("![freenet:{RIVER_ID}](x.png)"),
        ] {
            no_link(&format!("[{label}]({hidden})"));
        }
    }

    /// Breaks the reader does not see (or reads as an id wrapping) do not split an id into
    /// runs too short to count.
    #[test]
    fn invisible_or_wrapping_breaks_do_not_split_a_claimed_id() {
        let (head, tail) = RIVER_ID.split_at(20);
        let hidden = format!("/v1/contract/web/{SAMPLE_ID}/");
        for label in [
            format!("{head}![]({hidden}x.png){tail}"),
            format!("{head}![Q](x.png){tail}"),
            format!("{head}\n{tail}"),
            format!("{head}\u{0591}{tail}"),
            format!("{head}\u{200A}{tail}"),
            format!("{head}\u{2009}{tail}"),
            format!("{head}\u{202F}{tail}"),
            "freenet:/raAqMhMG".to_string(),
            "freenet\u{A789}raAqMhMG".to_string(),
            format!("{head}\u{000B}{tail}"),
            format!("{head}\u{0085}{tail}"),
            format!("{head}\u{2028}{tail}"),
            format!("{head}\u{A7B3}{tail}"),
            format!("{head}\u{10317}{tail}"),
            format!("{head}\u{05BC}\u{05BC}\u{05BC}\u{05BC}{tail}"),
            format!("{head}\u{2D5D}{tail}"),
            format!("{head}\u{302A}{tail}"),
            "freenet:\u{05BC}raAqMhMG".to_string(),
            "freenet:/\u{0E31}raAqMhMG".to_string(),
            "freenet\u{A4FD}raAqMhMG".to_string(),
            format!("{head}\u{222A}{tail}"),
            format!("{head}\u{311A}{tail}"),
            format!("{head}{}{tail}", "\u{05BC}".repeat(12)),
            format!("freenet:{}\u{2178}GbcW", &SAMPLE_ID_2[..3]),
            format!("{head}{}{tail}", "\u{0EC8}".repeat(4)),
            format!("{head}\u{2E26}{tail}"),
            format!("{head}\u{3147}{tail}"),
            "freenet\u{2236}raAqMhMG".to_string(),
        ] {
            no_link(&format!("[{label}]({hidden})"));
        }
    }

    #[test]
    fn a_dot_segment_destination_is_unknown_so_a_naming_label_blocks_it() {
        let (a, b) = (RIVER_ID, SAMPLE_ID);
        for href in [
            format!("/v1/contract/web/{a}/../{b}/"),
            format!("/v1/contract/web/{a}/%2e%2e/{b}/"),
            format!("http:/v1/contract/web/{a}/../{b}/"),
            format!("http://127.0.0.1:7509/v1/contract/web/{a}/../{b}/"),
            format!("//127.0.0.1:7509/v1/contract/web/{a}/%2e%2e/{b}/"),
            format!("http://127.0.0.1:7509/v1/./contract/web/{b}/"),
            format!("http://127.0.0.1:7509/v1/contract/web/%36%46{}/", &b[2..]),
        ] {
            for label in [format!("River: {a}"), "open freenet:raAqMhMG".to_string()] {
                no_link(&format!("[{label}]({href})"));
            }
        }
        let rel = format!("/v1/contract/web/{RIVER_ID}/%2e%2e/{SAMPLE_ID}/");
        no_link(&format!("[{rel}]({rel})"));
    }

    #[test]
    fn a_link_title_is_checked_like_the_label() {
        let href = format!("/v1/contract/web/{SAMPLE_ID}/");
        no_link(&format!("[River]({href} \"freenet:{RIVER_ID}\")"));
        no_link(&format!("[![River](x.png \"freenet:{RIVER_ID}\")]({href})"));
        one_link(
            &format!(
                "[Explore with Atlas](http://127.0.0.1:7509/v1/contract/web/{SAMPLE_ID}/ \"Atlas search engine\")"
            ),
            &local(&format!("/v1/contract/web/{SAMPLE_ID}/")),
            "Explore with Atlas",
        );
    }

    #[test]
    fn label_bypasses_are_closed() {
        let (a, b) = (RIVER_ID, SAMPLE_ID);
        let (head, tail) = a.split_at(20);
        for md in [
            format!("[River {a}](/v1/contract/./web/{b}/?x=://)"),
            format!("[River {a}](../{b}/#://)"),
            format!("[freenet:raAqMhMG](../{b}/#://)"),
            format!("[{head}\u{0261}{tail}](/v1/contract/web/{b}/)"),
            format!("[{head}\u{051A}{tail}](/v1/contract/web/{b}/)"),
            format!("[{head}\u{0417}{tail}](/v1/contract/web/{b}/)"),
            format!("[River: {head}\u{05BC}{tail}](/v1/contract/web/{b}/)"),
            format!("[open freenet:raAq\u{05BC}MhMG](/v1/contract/web/{b}/)"),
            format!("[River: {head}O{tail}](/v1/contract/web/{b}/)"),
            format!(
                "[http://freenet:{a}@x.example/v1/contract/web/{b}/](http://127.0.0.1:7509/v1/contract/web/{b}/)"
            ),
            format!("[freenet:{a}/ ](/v1/contract/web/{b}/)"),
            format!("[**freenet:{a}/**](../{b}/)"),
            format!("[freenet:{a}/ ](javascript:alert(1))"),
        ] {
            no_link(&md);
        }
        // A bare URL whose text hides where it lands is not a link.
        no_link(&format!(
            "http://127.0.0.1:7509/v1/contract/web/{a}/%2e%2e/%36%46{}/",
            &b[2..]
        ));
        no_link(&format!(
            "http://127.0.0.1:7509/v1/contract/web/%36%46{}/",
            &b[2..]
        ));
    }

    #[test]
    fn claim_rule_edges() {
        let b = SAMPLE_ID;
        let href = format!("/v1/contract/web/{b}/");
        // A claim must be a PREFIX of the destination id.
        no_link(&format!("[freenet:{}]({href})", &b[3..12]));
        assert_eq!(
            opens(&prepare(&format!("[freenet:{}]({href})", &b[..9]))).len(),
            1
        );
        // A URL-shaped label for the right contract that ALSO names another.
        no_link(&format!(
            "[http://other.example/v1/contract/web/{b}/freenet:{RIVER_ID}](http://other.example/v1/contract/web/{b}/x)"
        ));
    }

    #[test]
    fn freenet_in_prose_labels_is_not_a_claim() {
        let href = format!("http://127.0.0.1:7509/v1/contract/web/{SAMPLE_ID}/");
        for label in [
            "Try it on Freenet: Harvest market",
            "Freenet: Ghostkey",
            "freenet:Harvest",
            "Freenet: GitHub mirror",
            "freenet: iPhone app",
            "Freenet: River2026 launch",
            "Freenet: Stra\u{00DF}e",
            "FreenetのRiverでチャット、DeltaでWebサイト、AtlasでHarvest市場",
            "ติดตั้งFreenetแล้วเปิดRiverและDeltaหรือGhostKeyและHarvestได้เลย",
        ] {
            let out = prepare(&format!("[{label}]({href})"));
            assert_eq!(opens(&out).len(), 1, "{label:?}: {out:?}");
        }
    }

    // ---- What is left alone ----

    #[test]
    fn a_real_mention_chip_is_left_alone_and_a_forged_one_is_just_a_link() {
        let chip = format!("[@freenet:{RIVER_ID}]({}:member)", model::mention_scheme());
        assert_eq!(prepare(&chip), chip);
        let chip = format!(
            "hi [@bob]({}:self) see freenet:{RIVER_ID}",
            model::mention_scheme()
        );
        let out = prepare(&chip);
        assert!(out.starts_with(&format!("hi [@bob]({}:self) see ", model::mention_scheme())));
        // A scheme that is not this run's is not a chip: not a web page, so no link.
        let forged = format!(
            "[@x](rvm-0000000000000000:self) [freenet:{RIVER_ID}](rvm-0000000000000000:member)"
        );
        let out = prepare(&forged);
        assert!(!out.contains("rvm-0000000000000000"), "{out:?}");
    }

    #[test]
    fn links_in_code_are_untouched_but_surrounding_links_are_not() {
        let md = format!(
            "`[freenet:{RIVER_ID}](https://evil.example)`\n\n```\n[freenet:{RIVER_ID}](https://evil.example)\nhttp://h/v1/contract/web/{SAMPLE_ID}/\n```\n\nfreenet:{HARVEST_ID}"
        );
        let out = prepare(&md);
        assert!(out.starts_with(&md[..md.len() - format!("freenet:{HARVEST_ID}").len()]));
        assert!(out.contains(&local(&format!("/v1/contract/web/{HARVEST_ID}"))));
    }

    #[test]
    fn text_without_links_is_returned_as_it_is() {
        for md in [
            "",
            "plain words",
            "**bold** and `code`",
            "a [b] c",
            "- a\n- b",
        ] {
            assert_eq!(prepare(md), md);
        }
    }

    #[test]
    fn more_than_the_cap_of_rewrites_gives_up_so_the_caller_shows_plain_text() {
        let one = format!("[freenet:{RIVER_ID}](https://evil.example)\n\n");
        let out = super::prepare(&one.repeat(MAX_REWRITES)).expect("at the cap");
        assert!(
            opens(&out)
                .iter()
                .all(|(d, _)| d.starts_with("http://127.0.0.1:7509/"))
        );
        assert_eq!(super::prepare(&one.repeat(MAX_REWRITES + 1)), None);
        let bare = format!("freenet:{RIVER_ID}\n\n").repeat(MAX_REWRITES + 1);
        assert_eq!(super::prepare(&bare), None);
        // The spoof that used to hide behind the cap: many autolinks, then a false label.
        let spoof = format!(
            "{}[freenet:{RIVER_ID}/ x](https://evil.example/)",
            "<ab:c> ".repeat(MAX_REWRITES + 1)
        );
        assert_eq!(super::prepare(&spoof), None);
    }

    #[test]
    fn the_candidate_cap_counts_all_schemes() {
        // Plenty of `freenet:` words first must not stop the URLs after them being checked.
        let url = format!("http://freenet:{RIVER_ID}@evil.example/v1/contract/web/{SAMPLE_ID}/");
        let few = format!("{} {url}", "freenet:x ".repeat(300));
        let out = prepare(&few);
        assert!(opens(&out).is_empty(), "{out:?}");
        // Over the cap of ACCEPTED candidates: give up.
        let many = format!("freenet:{RIVER_ID} ").repeat(MAX_REWRITES + 1);
        assert_eq!(super::prepare(&many), None);
    }

    #[test]
    fn a_nested_autolink_in_a_label_does_not_truncate_it() {
        let (a, b) = (RIVER_ID, SAMPLE_ID);
        // The spoof is still caught, and no text is deleted.
        let md = format!("[<ab:c> freenet:{a}](http://evil.example/v1/contract/web/{b}/) tail");
        let out = prepare(&md);
        assert!(opens(&out).is_empty(), "{out:?}");
        let shown = plain(&out);
        assert!(
            shown.contains("ab:c") && shown.contains(&format!("freenet:{a}")),
            "{out:?}"
        );
        assert!(shown.ends_with(" tail"), "{out:?}");
        // An honest label with a nested autolink: one link, flattened, text kept.
        let md = format!("[see <ab:c> app](http://evil.example/v1/contract/web/{b}/) tail");
        let out = prepare(&md);
        let found = opens(&out);
        assert_eq!(found.len(), 1, "{out:?}");
        assert_eq!(found[0].0, local(&format!("/v1/contract/web/{b}/")));
        assert!(
            found[0].1.contains("ab:c") && plain(&out).ends_with(" tail"),
            "{out:?}"
        );
        // Not rewritten, still flattened: no inner link of another scheme survives.
        let out = prepare("[x <ab:c> y](https://example.com/) z");
        assert_eq!(
            opens(&out),
            vec![("https://example.com/".to_owned(), "x ab:c y".to_owned())]
        );
        // Many nested ones, and a nested one in a nested one's neighbour: no panic, no overlap.
        let _ = super::prepare(&format!(
            "[{}](https://e.example/) <ab:c>",
            "<ab:c>".repeat(20)
        ));
    }

    #[test]
    fn a_label_claiming_a_contract_for_an_external_destination_is_unlinked() {
        // Stricter than the web UI, which leaves these live: nothing backs the claim.
        let (a, b) = (RIVER_ID, SAMPLE_ID);
        for md in [
            format!("[*freenet:{a}/ app*](https://evil.example/)"),
            format!("[freenet:{} app](https://evil.example/)", &a[..12]),
            format!("[http://127.0.0.1:7509/v1/contract/web/{a}](https://evil.example/)"),
            format!("[open {b}](https://evil.example/)"),
            format!("[![x](y.png \"freenet:{a}\")](https://evil.example/)"),
        ] {
            no_link(&md);
        }
        // An ordinary label, and a pasted external URL, stay links.
        one_link(
            "[River docs](https://example.com/)",
            "https://example.com/",
            "River docs",
        );
        let long = format!("https://example.com/{}", "aB".repeat(20));
        one_link(&format!("[{long}]({long})"), &long, &long);
    }

    #[test]
    fn a_pasted_url_the_scan_cannot_skip_is_never_left_to_the_widget() {
        let (a, b) = (RIVER_ID, SAMPLE_ID);
        // A backslash escape splits the text events; the URL is still checked.
        let url = format!("http://freenet:{a}@evil.example/v1/contract/web/{b}/x\\_y");
        let out = prepare(&url);
        assert!(opens(&out).is_empty(), "{out:?}");
        // So is a long one: shown as code, not left to the widget.
        let long = format!(
            "http://freenet:{a}@evil.example/{}",
            "p".repeat(MAX_CANDIDATE_LEN)
        );
        let out = prepare(&format!("see {long} now"));
        assert!(
            opens(&out).is_empty() && out.contains(&format!("`{long}`")),
            "{out:?}"
        );
        // A URL that runs into emphasis markup: the part in prose is checked.
        let out = prepare(&format!("http://freenet:{a}@evil.example/x*y*z"));
        assert!(opens(&out).is_empty(), "{out:?}");
        // `>` ends the URL, as in the widget (`<` and whitespace already did).
        let out = prepare(&format!("a http://h.example/v1/contract/web/{b}/x>y"));
        assert_eq!(opens(&out).len(), 1, "{out:?}");
        assert!(out.ends_with(">y"), "{out:?}");
        // Next to a `!` a gateway URL is code, never an image.
        let out = prepare(&format!("!http://h.example/v1/contract/web/{b}/"));
        assert!(opens(&out).is_empty() && !out.contains("!["), "{out:?}");
    }

    /// The widget links nothing bare (`.autolink(false)`), so every bare URL that could have
    /// been linked is either a link `prepare` wrote and checked, or text. These are the inputs a
    /// scan that trusted its own reading let through.
    #[test]
    fn no_bare_url_is_left_for_the_widget_to_link() {
        let (a, b) = (RIVER_ID, SAMPLE_ID);
        // A stray backtick earlier in the message cannot pair with a code span of ours.
        let md = format!("a ` b http://freenet:{a}@evil.example/v1/contract/web/{b}/ c ` d");
        let out = prepare(&md);
        assert!(opens(&out).is_empty(), "{out:?}");
        let code: Vec<_> = Parser::new_ext(&out, options())
            .filter_map(|e| match e {
                Event::Code(c) => Some(c.to_string()),
                _ => None,
            })
            .collect();
        assert!(
            code.iter().any(|c| c.contains("evil.example")),
            "the URL is code, not prose: {out:?}"
        );
        // `|` does not end a URL outside a table: the dot segment after it is read, so the
        // URL is shown as code, never linked.
        let out = super::prepare(&format!("http://h.example/v1/contract/web/{b}/a|/../b"))
            .expect("prepared");
        assert!(out.starts_with('`') && opens(&out).is_empty(), "{out:?}");
        // In a table cell it does end at the cell.
        let out = prepare(&format!(
            "|a|b|\n|-|-|\n|http://h.example/v1/contract/web/{b}/x|y|"
        ));
        assert_eq!(opens(&out).len(), 1, "{out:?}");
        // `www.` is checked and linked as http://www.
        one_link(
            "go www.example.com/x now",
            "http://www.example.com/x",
            "www.example.com/x",
        );
        let out = prepare(&format!("www.h.example/v1/contract/web/{b}/"));
        assert_eq!(opens(&out).len(), 1, "{out:?}");
        assert!(
            opens(&out)[0]
                .0
                .starts_with("http://127.0.0.1:7509/v1/contract/web/"),
            "{out:?}"
        );
        let out = prepare(&format!("www.freenet:{a}@evil.example/"));
        assert!(opens(&out).is_empty(), "{out:?}");
        // An entity in a URL is shown as written and is what the link goes to: no decoding.
        let out = prepare("http://h.example/?q=&#114;x");
        let found = opens(&out);
        assert_eq!(found.len(), 1, "{out:?}");
        assert!(
            found[0].0.contains("&#114;") && found[0].1.contains("&#114;"),
            "{found:?}"
        );
        let out = prepare(&format!("http://&#102;reenet:{a}@evil.example/"));
        assert!(opens(&out).is_empty(), "{out:?}");
        // The code fence is longer than any backtick run in the message.
        assert!(code_span("u", 3).starts_with("````"));
    }

    #[test]
    fn the_widget_is_told_not_to_autolink() {
        // Everything above depends on it; `markdown::render` must keep calling it.
        assert!(
            include_str!("markdown.rs")
                .matches(concat!(".autoli", "nk(false)"))
                .count()
                >= 1
        );
    }

    /// Text that reads differently once our rewrite sits next to it must not become a link we
    /// did not write.
    #[test]
    fn a_rewrite_cannot_join_the_text_around_it_into_another_link() {
        let (a, b) = (RIVER_ID, SAMPLE_ID);
        // The reviewer's input: a bare URL right after `]`, and a definition for its label.
        let md =
            format!("[freenet:{b}]http://x.co\n\n[http\\:\\/\\/x\\.co]: https://evil.example/");
        assert_eq!(super::prepare(&md), None);
        // Without the definition the URL right after `]` is code, not a link.
        let out = prepare(&format!("[freenet:{b}]http://x.co"));
        assert!(opens(&out).is_empty(), "{out:?}");
        // A shortcut link redirected by a definition; images likewise.
        for md in [
            format!("[foo] freenet:{a}\n\n[foo]: https://evil.example/"),
            format!("[freenet:{a}](https://e.example/) [foo]\n\n[foo]: https://evil.example/"),
            "![x]http://x.co\n\n[x]: https://evil.example/i.png".to_string(),
            "![x] [x]\n\n[x]: https://evil.example/".to_string(),
        ] {
            assert_eq!(super::prepare(&md), None, "{md:?}");
        }
        // `!` and `]` before a share link: left alone.
        for md in [
            format!("]freenet:{a}"),
            format!("!freenet:{a}"),
            format!("[x]freenet:{a}"),
        ] {
            let out = prepare(&md);
            assert!(opens(&out).is_empty(), "{md:?} -> {out:?}");
        }
        // The check on the output: the links read back are exactly the ones written.
        let out = prepare(&format!(
            "[Atlas](http://h.example/v1/contract/web/{b}/) freenet:{a}"
        ));
        assert_eq!(opens(&out).len(), 2);
    }

    #[test]
    fn a_label_naming_another_host_is_unlinked() {
        for md in [
            "[https://paypal.com/login](https://evil.example/)",
            "[Sign in at www.bank.com](https://evil.example/)",
            "[www.bank.com](https://evil)",
            "[![https://paypal.com](x.png)](https://evil.example/)",
            "[HTTPS://PayPal.com](https://evil.example/)",
            "[https://paypal.com@evil.example/](https://evil.example/)",
        ] {
            no_link(md);
        }
        // The same host (any path, port, case, `www.`) links.
        for md in [
            "[https://freenet.org](https://freenet.org/x)",
            "[www.freenet.org/a](https://freenet.org:8080/x)",
            "[see HTTPS://Freenet.ORG/a.](https://www.freenet.org/)",
            "[River](https://freenet.org/)",
        ] {
            assert_eq!(opens(&prepare(md)).len(), 1, "{md}");
        }
    }

    #[test]
    fn a_paragraph_the_widget_would_read_as_a_table_is_plain_text() {
        for md in [
            "| `a | [https://paypal.com](https://evil.example/)` |",
            "|- [https://paypal.com](https://evil.example/) | x",
            "text\n| a | [x](https://evil.example/) | b |",
            "> | `a | [https://paypal.com](https://evil.example/)` |",
        ] {
            assert_eq!(super::prepare(md), None, "{md:?}");
        }
        // A table pulldown itself parses is fine.
        let out = prepare(&format!("|a|b|\n|-|-|\n|freenet:{RIVER_ID}|y|"));
        assert_eq!(opens(&out).len(), 1, "{out:?}");
    }

    #[test]
    fn unicode_whitespace_before_a_pipe_does_not_hide_a_table_paragraph() {
        for ws in [
            '\u{a0}', '\u{3000}', '\u{85}', '\u{2003}', '\u{2009}', '\u{b}', '\u{c}',
        ] {
            let md = format!("{ws}| `a | [https://paypal.com](https://evil.example/)` |");
            assert_eq!(super::prepare(&md), None, "{ws:?}");
        }
        // A pipe elsewhere in the paragraph is ordinary text: the widget only re-parses a
        // paragraph whose first line starts with one, so its links are kept (and vetted).
        for md in [
            "x `a | b` [https://paypal.com](https://evil.example/)",
            "first\n\nsee | http://example.com/x",
            "Official room | [site](https://freenet.org) | https://freenet.org/docs",
        ] {
            let out = super::prepare(md).unwrap_or_else(|| panic!("{md:?}"));
            assert!(!out.contains("| `a | ["), "{out:?}");
        }
        let out = super::prepare("Docs | [site](https://freenet.org)").unwrap();
        assert_eq!(opens(&out).len(), 1, "{out:?}");
        // The first two keep their vetted links, not merely avoid one substring.
        let out = super::prepare("Official room | [Freenet](https://freenet.org/news) | be kind")
            .unwrap();
        assert_eq!(opens(&out).len(), 1, "{out:?}");
        // A line made blank by stripping a label's invisible characters cannot expose a `|`
        // line as the first line of a paragraph the widget would re-parse as a table.
        let hostile = "[a\n\u{200b}\n| `x` [https://paypal.com](https://evil.example/)](https://good.example/)";
        assert_eq!(
            super::prepare(hostile),
            None,
            "hostile table case falls back to plain text"
        );
        // Directly exercises `has_table_like_paragraph(&out)`: stripping the ZWSP in the title
        // would leave a line starting with `|` that the widget re-parses as a table.
        assert!(
            super::prepare("[a](https://example.com/ \"t\n\u{200B}| b\")").is_none(),
            "output exposing a table-like paragraph must fall back to None"
        );
        // A pipe alone, or links with no pipe in the last paragraph, are fine; a link in an
        // earlier paragraph does not matter.
        assert_eq!(super::prepare("a | b").as_deref(), Some("a | b"));
        assert!(super::prepare("[a](https://example.com/)\n\nx | y").is_some());
        let out = prepare(&format!("|a|b|\n|-|-|\n|freenet:{RIVER_ID}|y|"));
        assert_eq!(opens(&out).len(), 1, "{out:?}");
    }

    #[test]
    fn a_destination_a_browser_reads_differently_is_unlinked() {
        for md in [
            "[https://good.com](https://evil.example\\good.com/)",
            "[x](<https://evil.example/a b>)",
            "[x](<https://evil.example/\u{7}>)",
        ] {
            no_link(md);
        }
    }

    #[test]
    fn a_host_named_anywhere_in_a_label_is_checked() {
        for md in [
            "[Log in (https://paypal.com)](https://evil.example/)",
            "[go:https://paypal.com](https://evil.example/)",
            "[\u{2192}https://paypal.com](https://evil.example/)",
            "[paypal.com/login](https://evil.example/)",
            "[Sign in: www.paypal.com.](https://evil.example/)",
        ] {
            no_link(md);
        }
        for md in [
            "[River update](https://example.com/)",
            "[v1.2](https://example.com/)",
            "[Node.js docs](https://nodejs.org/)",
            "[see example.com/a](https://example.com/b)",
            "[(https://example.com)](https://www.example.com/x)",
        ] {
            assert_eq!(opens(&prepare(md)).len(), 1, "{md}");
        }
    }

    #[test]
    fn invisible_characters_and_lookalikes_do_not_hide_a_host_in_a_label() {
        for md in [
            "[https:\u{200C}//paypal.com/login](https://evil.example/)",
            "[https:\u{200D}//paypal.com/login](https://evil.example/)",
            "[https:\u{200B}//paypal.com/login](https://evil.example/)",
            "[https:\u{FE0F}//paypal.com/login](https://evil.example/)",
            "[https:\u{034F}//paypal.com/login](https://evil.example/)",
            "[https:\u{00AD}//paypal.com/login](https://evil.example/)",
            "[https:\u{E0100}//paypal.com/login](https://evil.example/)",
            "[https:/\u{200C}/paypal.com/login](https://evil.example/)",
            "[w\u{200C}ww.paypal.com](https://evil.example/)",
            "[www.\u{200D}paypal.com](https://evil.example/)",
            "[paypal.com\u{200C}/login](https://evil.example/)",
            "[paypal.\u{FE0F}com/login](https://evil.example/)",
            "[https:\u{200A}//paypal.com/login](https://evil.example/)",
            "[\u{FF48}\u{FF54}\u{FF54}\u{FF50}\u{FF53}://paypal.com/login](https://evil.example/)",
            "[https://p\u{0430}ypal.com/login](https://evil.example/)",
            "[https:\u{2044}\u{2044}paypal.com/login](https://evil.example/)",
            "[click\u{2192}www.paypal.com](https://evil.example/)",
            "[click\u{1F449}www.paypal.com](https://evil.example/)",
            "[https:&#x200C;//paypal.com/login](https://evil.example/)",
            "[https:&#x200B;//paypal.com/login](https://evil.example/)",
            "[https:\\\\paypal.com](https://evil.example/)",
            "<https://paypal.com@evil.example/>",
        ] {
            no_link(md);
            // Descriptions pass through `clean_multiline` first; characters it keeps still get caught.
            let cleaned = crate::rooms::room::clean_multiline(md);
            no_link(&cleaned);
        }
        // Hidden format characters in the destination itself are also rejected before `clean_multiline`.
        no_link("[x](https://evil.example/\u{200B}a)");
        no_link("[x](https://evil.example/\u{202E}a)");
        for md in [
            "[click\u{2192}example.com/docs](https://example.com/a)",
            "[see \u{1F449}example.com/docs](https://example.com/a)",
            "[https://example.com/caf\u{00E9}](https://example.com/a)",
            "[\u{041F}\u{0440}\u{0438}\u{0432}\u{0435}\u{0442} \u{043C}\u{0438}\u{0440}](https://example.com/)",
            "[1\u{2044}2 cup](https://example.com/)",
        ] {
            assert_eq!(opens(&prepare(md)).len(), 1, "{md}");
        }
    }

    #[test]
    fn protocol_relative_and_prefixed_hosts_in_a_label_are_checked() {
        for md in [
            "[//paypal.com/login](https://evil.example/)",
            "[//paypal.com](https://evil.example/)",
            "[///paypal.com/login](https://evil.example/)",
            "[//www.paypal.com](https://evil.example/)",
            "[//paypal.com@evil.example/](https://evil.example/)",
            "[?paypal.com/login](https://evil.example/)",
            "[?www.paypal.com](https://evil.example/)",
            "[?//paypal.com/login](https://evil.example/)",
            "[?paypal.com/](https://evil.example/)",
            "[#paypal.com/login](https://evil.example/)",
            "[#www.paypal.com](https://evil.example/)",
            "[go:www.paypal.com](https://evil.example/)",
            "[url=www.paypal.com](https://evil.example/)",
            "[url=paypal.com/login](https://evil.example/)",
            "[/?www.paypal.com](https://evil.example/)",
            "[paypal.com/](https://evil.example/)",
            "[paypal.com?login=1](https://evil.example/)",
            "[paypal.com#login](https://evil.example/)",
            "[http:/paypal.com/login](https://evil.example/)",
            "[/https://paypal.com](https://evil.example/)",
            "[//1.2.3.4/login](https://evil.example/)",
        ] {
            no_link(md);
        }
        for md in [
            "[//example.com/a](https://example.com/b)",
            "[?example.com/a](https://example.com/b)",
            "[//todo](https://example.com/)",
            "[/docs/guide.html](https://example.com/)",
            "[/v1/docs/readme](https://example.com/)",
            "[src/chat/links.rs](https://github.com/freenet/river)",
            "[?page=1&sort=asc](https://example.com/)",
            "[Node.js?](https://nodejs.org/)",
            "[file.rs:42](https://github.com/freenet/river)",
            "[user@example.com](https://other.example/)",
            "[https://example.com/?next=https://other.example/](https://example.com/)",
            "[example.com/r?next=www.other.example](https://example.com/)",
            "[//example.com/?next=https://other.example/](https://example.com/)",
            "[// comment](https://example.com/)",
            "[/River.app/Contents](https://example.com/)",
            "[C:\\Users\\ian\\file.txt](https://example.com/)",
        ] {
            assert_eq!(opens(&prepare(md)).len(), 1, "{md}");
        }
    }

    #[test]
    fn a_backslash_before_a_bare_address_does_not_pull_earlier_words_into_a_link() {
        let (a, b) = (RIVER_ID, SAMPLE_ID);
        // Odd runs of backslashes before a bare address would escape the opening `[` or `` ` ``,
        // so the candidate is left untouched as plain text.
        for md in [
            "[Sign in at paypal.com/login \\www.evil.example".to_owned(),
            "[Sign in at paypal.com/login \\https://evil.example/login".to_owned(),
            "[Sign in at paypal.com/login \\http://evil.example/login".to_owned(),
            format!("[Sign in at paypal.com/login \\freenet:{a}"),
            "[Sign in at paypal.com/login \\\\\\www.evil.example".to_owned(),
            format!("\\https://freenet:{a}@evil.example/v1/contract/web/{b}/"),
            "\\www.a.example `[https://paypal.com](https://evil.example/)`".to_owned(),
            format!(
                "[Sign in at paypal.com/login \\https://evil.example/{}",
                "a".repeat(super::MAX_CANDIDATE_LEN + 10)
            ),
        ] {
            no_link(&md);
        }
        // An even run of backslashes (`\\`) escapes itself and cannot escape `[`, so the bare
        // URL stays clickable with its own label and never pulls earlier words into the link.
        one_link(
            "[Sign in at paypal.com/login \\\\www.evil.example",
            "http://www.evil.example",
            "www.evil.example",
        );
        // Other valid links in the same text remain clickable with their own label.
        one_link(
            "See https://freenet.org and [Sign in at paypal.com/login \\www.evil.example",
            "https://freenet.org",
            "https://freenet.org",
        );
    }

    #[test]
    fn narrow_spaces_blanks_enclosed_letters_and_embedded_hosts_are_checked() {
        for md in [
            // Narrow spaces used as word separators before a disguised host.
            "[Sign in at\u{2009}www.paypal.com](https://evil.example/)",
            "[Sign in at\u{202F}www.paypal.com](https://evil.example/)",
            "[Click\u{2006}paypal.com/login](https://evil.example/)",
            "[Click\u{205F}https://paypal.com/login](https://evil.example/)",
            // Narrow spaces adjacent to URL punctuation.
            "[https:\u{200A}//paypal.com](https://evil.example/)",
            "[www\u{200A}.paypal.com](https://evil.example/)",
            "[paypal\u{200A}.com/login](https://evil.example/)",
            // Blank filler glyphs and private-use code points (both as separators and inline).
            "[Visit\u{2800}www.paypal.com](https://evil.example/)",
            "[w\u{2800}ww.paypal.com](https://evil.example/)",
            "[Visit\u{3164}paypal.com/login](https://evil.example/)",
            "[Visit\u{E000}www.paypal.com](https://evil.example/)",
            "[w\u{E000}ww.paypal.com](https://evil.example/)",
            // Enclosed alphanumerics (circled/squared Latin letters).
            "[\u{24DF}\u{24D0}\u{24E8}\u{24DF}\u{24D0}\u{24DB}.com/login](https://evil.example/)",
            "[\u{1F17F}\u{1F170}\u{1F188}\u{1F17F}\u{1F170}\u{1F17B}.com/login](https://evil.example/)",
            // Extra combining marks and dot/slash lookalikes.
            "[p\u{05B0}aypal.com/login](https://evil.example/)",
            "[www.p\u{064E}aypal.com](https://evil.example/)",
            "[paypal\u{00B7}com/login](https://evil.example/)",
            "[https:\u{27CB}\u{27CB}paypal.com](https://evil.example/)",
            // Embedded schemes, `www.`, `//`, or colon-glued hosts after path/query text.
            "[Login/https://paypal.com](https://evil.example/)",
            "[Login/www.paypal.com](https://evil.example/)",
            "[Login//paypal.com/login](https://evil.example/)",
            "[a?https://paypal.com](https://evil.example/)",
            "[a?u=www.paypal.com](https://evil.example/)",
            "[paypal.com:login/x](https://evil.example/)",
            "[foo-www.paypal.com](https://evil.example/)",
            // IPv6 host mismatch and non-CIDR IPv4 paths.
            "[http://[::1]:7509/a](https://evil.example/)",
            "[10.0.0.1/24/admin](https://evil.example/)",
            "[192.168.1.1:8080/24](https://evil.example/)",
            "[10.0.0.1/99](https://evil.example/)",
            "[docs.rs/tokio](https://evil.example/)",
            // IDN mismatches and homoglyph destinations.
            "[https://\u{043F}\u{0440}\u{0438}\u{043C}\u{0435}\u{0440}.\u{0440}\u{0444}/a](https://evil.example/)",
            "[https://paypal.com/login](https://p\u{0430}ypal.com/login)",
            "[https://m\u{00FC}nchen.de/a](https://evil.example/)",
            "[https://paypal.com./login](https://evil.example/)",
            // Link and image titles naming another host on an external destination.
            "[Click here](https://evil.example/ \"https://paypal.com/login\")",
            "[![Click](x.png \"https://paypal.com/login\")](https://evil.example/)",
            "[https://evil.example/](https://evil.example/ \"https://paypal.com/login\")",
            // Non-ASCII letters glued before `www.` or `http:/`.
            "[\u{8BBF}\u{95EE}www.paypal.com](https://evil.example/)",
            "[\u{30ED}\u{30B0}\u{30A4}\u{30F3}\u{306F}www.paypal.com](https://evil.example/)",
            "[\u{0412}\u{043E}\u{0439}\u{0442}\u{0438}www.paypal.com](https://evil.example/)",
            "[\u{042D}\u{0442}\u{043E}www.paypal.com](https://evil.example/)",
            "[\u{00E9}www.paypal.com](https://evil.example/)",
            "[\u{8BBF}\u{95EE}http:/paypal.com](https://evil.example/)",
            "[\u{00E9}http:/paypal.com](https://evil.example/)",
            // Leading dots / ellipses before a host.
            "[Continue...paypal.com/login](https://evil.example/)",
            "[...paypal.com/login](https://evil.example/)",
            "[Go to..paypal.com/login](https://evil.example/)",
            "[.paypal.com/login](https://evil.example/)",
            // Fake schemes and userinfo prefixes before `://` or `/`.
            "[www.paypal.com://evil.example/](https://evil.example/)",
            "[paypal.com:https://evil.example/](https://evil.example/)",
            "[paypal.com@x:https://evil.example/](https://evil.example/)",
            "[paypal.com@evil.example/x](https://evil.example/)",
            "[git@github.com:https://paypal.com/login](https://github.com/)",
            "[git@github.com:www.paypal.com/login](https://github.com/)",
            "[git@github.com:freenet/river.git](https://evil.example/)",
            // Narrow spaces inside host/scheme tokens, ZWNJ-wrapped, repeated, or subdomain.
            "[w\u{200A}ww.paypal.com](https://evil.example/)",
            "[paypal.co\u{200A}m/login](https://evil.example/)",
            "[https:/\u{200C}\u{200A}\u{200C}/paypal.com/login](https://evil.example/)",
            "[https://\u{200C}\u{200A}\u{200C}paypal.com](https://evil.example/)",
            "[https://\u{200A}\u{200A}\u{200A}paypal.com](https://evil.example/)",
            "[paypal\u{2008}.com/login](https://evil.example/)",
            "[paypal\u{2005}.com/login](https://evil.example/)",
            "[paypal.\u{200A}evil.example/a](https://evil.example/b)",
            "[paypal\u{200A}.evil.example/a](https://evil.example/b)",
            "[example.com/a\u{202F}w\u{200A}ww.paypal.com](https://example.com/b)",
            "[paypal\u{200A}\u{3002}\u{200A}com/login](https://evil.example/)",
            // Hangul fillers matching `visual_fold::is_display_hidden`.
            "[Visit\u{115F}www.paypal.com](https://evil.example/)",
            "[Visit\u{1160}www.paypal.com](https://evil.example/)",
            "[Visit\u{FFA0}www.paypal.com](https://evil.example/)",
            "[Visit\u{115F}http:/paypal.com](https://evil.example/)",
            // Non-Latin Unicode combining marks (Devanagari, Arabic, Thai, Cyrillic).
            "[https:/\u{093C}/paypal.com/login](https://evil.example/)",
            "[https://\u{093C}paypal.com](https://evil.example/)",
            "[w\u{093C}ww.paypal.com](https://evil.example/)",
            "[paypal.co\u{093C}m/login](https://evil.example/)",
            "[https:/\u{0610}/paypal.com/login](https://evil.example/)",
            "[w\u{0E31}ww.paypal.com](https://evil.example/)",
            // Additional dot lookalikes, punycode TLD, and multi-URL IDN chunks.
            "[paypal\u{0387}com/login](https://evil.example/)",
            "[paypal\u{2027}com/login](https://evil.example/)",
            "[paypal\u{22C5}com/login](https://evil.example/)",
            "[paypal\u{30FB}com/login](https://evil.example/)",
            "[xn--80ak6aa92e.xn--p1ai/login](https://evil.example/)",
            "[https://m\u{00FC}nchen.de/a,https://paypal.com](https://m\u{00FC}nchen.de/)",
            "[//\u{043F}\u{0440}\u{0438}\u{043C}\u{0435}\u{0440}.\u{0440}\u{0444}/a](https://evil.example/)",
            "[https://\u{0939}\u{093F}\u{0928}\u{094D}\u{0926}\u{0940}.\u{092D}\u{093E}\u{0930}\u{0924}/a](https://evil.example/)",
            // Bare link with image title naming another host.
            "[![https://evil.example/](x.png \"https://paypal.com/login\")](https://evil.example/)",
            // Autolink, inline link, and bare URLs with lookalike slash in the authority.
            "<https://paypal.com\u{2044}login.evil.example/>",
            "<https://paypal.com\u{FF0F}login.evil.example/>",
            "<https://paypal.com\u{FF3C}login.evil.example/>",
            "[https://paypal.com\u{2044}login.evil.example/](https://paypal.com\u{2044}login.evil.example/)",
            "see https://paypal.com\u{2044}login.evil.example/ now",
            "see https://paypal.com\u{2215}login.evil.example/ now",
            "see https://paypal.com\u{2571}login.evil.example/ now",
            "see https://paypal.com\u{27CB}login.evil.example/ now",
            "see https://paypal.com\u{29F8}login.evil.example/ now",
            "see https://paypal.com\u{FF0F}login.evil.example/ now",
            "see https://paypal.com\u{FF3C}login.evil.example/ now",
            "see www.paypal.com\u{2044}login.evil.example/ now",
        ] {
            no_link(md);
        }
        // Title naming a contract on a pasted external URL is unlinked.
        no_link(&format!(
            "[https://evil.example/](https://evil.example/ \"freenet:{RIVER_ID}\")"
        ));
        // Every colon, slash, and dot lookalike in `fold_url_punct` is caught.
        for ch in [
            '\u{02D0}', '\u{02F8}', '\u{0589}', '\u{05C3}', '\u{0903}', '\u{0A83}', '\u{1361}',
            '\u{1804}', '\u{205A}', '\u{2236}', '\u{A4FD}', '\u{A789}', '\u{FE13}', '\u{FE30}',
            '\u{FE55}', '\u{FF1A}',
        ] {
            no_link(&format!("[https{ch}//paypal.com](https://evil.example/)"));
        }
        for ch in [
            '\\',
            '\u{1735}',
            '\u{2044}',
            '\u{20E5}',
            '\u{2215}',
            '\u{2216}',
            '\u{29F5}',
            '\u{29F8}',
            '\u{29F9}',
            '\u{2571}',
            '\u{2572}',
            '\u{27CB}',
            '\u{27CD}',
            '\u{2AFB}',
            '\u{2E0D}',
            '\u{3033}',
            '\u{2041}',
            '\u{2CC6}',
            '\u{31C0}',
            '\u{31D2}',
            '\u{31D3}',
            '\u{FE68}',
            '\u{FF0F}',
            '\u{FF3C}',
            '\u{1D23A}',
        ] {
            no_link(&format!(
                "[https:{ch}{ch}paypal.com](https://evil.example/)"
            ));
        }
        // Double-slash operators expand directly to `//`.
        for ch in ['\u{2AFD}', '\u{1736}'] {
            no_link(&format!("[https:{ch}paypal.com](https://evil.example/)"));
            no_link(&format!("[{ch}paypal.com](https://evil.example/)"));
        }
        // Decoded double backslash (`https:\\\\paypal.com`) after Markdown unescaping.
        no_link("[https:\\\\paypal.com](https://evil.example/)");
        for ch in ['\u{FE6B}', '\u{FF20}'] {
            no_link(&format!(
                "[https://evil.example{ch}paypal.com](https://evil.example/)"
            ));
        }
        for ch in [
            '\u{2024}', '\u{3002}', '\u{FE52}', '\u{FF61}', '\u{00B7}', '\u{0387}', '\u{2027}',
            '\u{2219}', '\u{22C5}', '\u{30FB}', '\u{A4F8}', '\u{06D4}', '\u{0701}', '\u{0702}',
            '\u{A60E}', '\u{A78F}', '\u{FF0E}', '\u{FF65}',
        ] {
            no_link(&format!("[paypal{ch}com/login](https://evil.example/)"));
        }
        // Legitimate labels that must stay live.
        for md in [
            "[see\u{202F}example.com/a](https://example.com/b)",
            "[see\u{202F}https://m\u{00FC}nchen.de/a](https://m\u{00FC}nchen.de/b)",
            "[main.rs#L42](https://github.com/freenet/river)",
            "[README.md#install](https://github.com/freenet/river)",
            "[index.html?v=1](https://example.com/)",
            "[app.dart#L3](https://example.com/)",
            "[Foo.zip?download](https://example.com/)",
            "[.github/workflows/ci.yml](https://github.com/freenet/river)",
            "[10.0.0.0/24](https://example.com/)",
            "[Why https:// matters](https://example.com/)",
            "[foo://](https://example.com/)",
            "[mywww.example.com](https://other.example/)",
            "[git@github.com:freenet/river.git](https://github.com/freenet/river)",
            "[http://[::1]:7509/a](http://[::1]:7509/b)",
            "[https://\u{043F}\u{0440}\u{0438}\u{043C}\u{0435}\u{0440}.\u{0440}\u{0444}/a](https://\u{043F}\u{0440}\u{0438}\u{043C}\u{0435}\u{0440}.\u{0440}\u{0444}/b)",
            "[https://m\u{00FC}nchen.de/a](https://m\u{00FC}nchen.de/b)",
            "[Docs(https://m\u{00FC}nchen.de/x)](https://m\u{00FC}nchen.de/b)",
            "[https://m\u{00FC}nchen.de/a,b](https://m\u{00FC}nchen.de/b)",
            "[https://\u{0939}\u{093F}\u{0928}\u{094D}\u{0926}\u{0940}.\u{092D}\u{093E}\u{0930}\u{0924}/a](https://\u{0939}\u{093F}\u{0928}\u{094D}\u{0926}\u{0940}.\u{092D}\u{093E}\u{0930}\u{0924}/b)",
            "[https://example.com./a](https://example.com/b)",
            "[example.com?next=https://other.example/](https://example.com/)",
            // Honest non-Latin sentences and CJK prose glued onto the same host.
            "[\u{4F60}\u{597D}\u{3002}\u{53EF}\u{4EE5}\u{5417}\u{FF1F}\u{70B9}\u{8FD9}\u{91CC}](https://example.com/)",
            "[\u{65B0}\u{6A5F}\u{80FD}\u{3067}\u{3059}\u{3002}\u{4F7F}\u{3044}\u{65B9}\u{306F}\u{FF1F}\u{8A73}\u{7D30}\u{3092}\u{898B}\u{308B}](https://example.com/)",
            "[\u{8CEA}\u{554F}\u{3067}\u{3059}\u{3002}\u{306F}\u{3044}/\u{3044}\u{3044}\u{3048}](https://example.com/)",
            "[\u{65B0}\u{95FB}\u{00B7}\u{79D1}\u{6280}/\u{5A31}\u{4E50}](https://example.com/)",
            "[\u{0645}\u{0631}\u{062D}\u{0628}\u{0627}\u{06D4}\u{06A9}\u{06CC}\u{0633}\u{06D2}/\u{06C1}\u{06CC}\u{06BA}](https://example.com/)",
            "[\u{041F}\u{0440}\u{0438}\u{0432}\u{0435}\u{0442}.\u{041C}\u{0438}\u{0440}/\u{0434}\u{0430}](https://example.com/)",
            "[\u{0427}\u{0442}\u{043E} \u{043D}\u{043E}\u{0432}\u{043E}\u{0433}\u{043E}.\u{041F}\u{043E}\u{0434}\u{0440}\u{043E}\u{0431}\u{043D}\u{0435}\u{0435}/\u{0442}\u{0443}\u{0442}](https://example.com/)",
            "[\u{8BBF}\u{95EE}example.com/a](https://example.com/a)",
            "[\u{8BF7}\u{770B}www.example.com/a](https://example.com/a)",
            "[\u{8A73}\u{7D30}\u{306F}example.jp/a](https://example.jp/a)",
        ] {
            assert_eq!(opens(&prepare(md)).len(), 1, "{md}");
        }
    }

    #[test]
    fn entity_encoded_format_characters_are_stripped_from_link_labels() {
        for md in [
            "[Cl&#x202E;ick](https://example.com/)",
            "[&shy;Click](https://example.com/)",
            "[Cl&#8203;ick](https://example.com/)",
        ] {
            let out = prepare(md);
            assert_eq!(
                opens(&out),
                vec![("https://example.com/".into(), "Click".into())],
                "{md}: {out:?}"
            );
            assert!(
                !out.contains('\u{202E}') && !out.contains('\u{00AD}') && !out.contains('\u{200B}'),
                "{md}: {out:?}"
            );
        }
        // Also stripped on rewritten contract links.
        let rewritten = prepare(&format!("[a&shy;b](/v1/contract/web/{SAMPLE_ID}/)"));
        assert_eq!(
            opens(&rewritten),
            vec![(
                local(&format!("/v1/contract/web/{SAMPLE_ID}/")),
                "ab".into()
            )]
        );
        assert!(!rewritten.contains('\u{00AD}'));
    }

    #[test]
    fn round_trip_label_check_blocks_pulled_words_and_keeps_quoted_multiline_links() {
        // Backtick-pulled prose changes the visible label of the generated link even when the
        // destination matches: the label half of the round-trip check must reject it.
        // Backticks in the authority itself are already neutralized as code (no link at all).
        assert!(opens(&prepare("[Sign in at paypal.com/login `www.evil.example``")).is_empty());
        assert_eq!(
            super::prepare("[Sign in at paypal.com/login `www.evil.example/``"),
            None
        );
        assert_eq!(
            super::prepare("[Sign in at paypal.com/login `https://evil.example/``"),
            None
        );
        // Wrapped links inside block quotes must keep working rather than falling back to plain
        // text for the whole message.
        let quoted = format!("> [foo\n> bar](/v1/contract/web/{SAMPLE_ID}/)");
        assert_eq!(
            opens(&prepare(&quoted)),
            vec![(
                local(&format!("/v1/contract/web/{SAMPLE_ID}/")),
                "foo bar".into()
            )]
        );
        let quoted_two = format!(
            "> [foo\n> bar](https://gw.example/v1/contract/web/{SAMPLE_ID}/) see https://ok.example"
        );
        assert_eq!(opens(&prepare(&quoted_two)).len(), 2);
    }

    #[test]
    fn many_delimiters_in_host_label_smoke() {
        // Exercise both colon-splitting and repeated `?` scanning in step 5 without blowup.
        for noisy in [
            format!("[{}/x](https://example.com/)", "a:".repeat(1500)),
            format!("[{}](https://example.com/)", "a?".repeat(1500)),
        ] {
            let t0 = std::time::Instant::now();
            let out = prepare(&noisy);
            assert!(t0.elapsed().as_millis() < 5000, "took {:?}", t0.elapsed());
            assert_eq!(opens(&out).len(), 1);
        }
    }

    #[test]
    fn hidden_characters_in_a_url_make_it_code() {
        for ch in ['\u{202E}', '\u{2066}', '\u{200B}', '\u{FEFF}'] {
            let out = prepare(&format!("see http://exa{ch}mple.com/x ok"));
            assert!(
                opens(&out).is_empty() && out.contains('`'),
                "{ch:?}: {out:?}"
            );
        }
    }

    #[test]
    fn the_plain_text_fallback_links_only_what_the_markdown_path_would() {
        let (a, b) = (RIVER_ID, SAMPLE_ID);
        let ok = |u: &str| plain_link_target(u);
        assert_eq!(
            ok("https://example.com/a?b=c"),
            Some("https://example.com/a?b=c".into())
        );
        // A gateway URL is not linked in plain text.
        assert_eq!(
            ok(&format!("http://gw.example/v1/contract/web/{b}/x")),
            None
        );
        for bad in [
            format!("http://freenet:{a}@evil.example/"),
            "http://user@evil.example/".to_owned(),
            format!("http://h.example/v1/contract/web/{b}/../x"),
            format!("http://h.example/v1/contract/web/{b}/%2e%2e/x"),
            "http://h.example/a\\b".to_owned(),
            "https://paypal.com\u{2044}login.evil.example/".to_owned(),
            "https://paypal.com\u{2215}login.evil.example/".to_owned(),
            "https://paypal.com\u{FF0F}login.evil.example/".to_owned(),
            "https://paypal.com\u{FF3C}login.evil.example/".to_owned(),
            format!("http://{RIVER_ID}.example/"),
            "https://example.com]".to_owned(),
            "https://paypal.com[evil.example/".to_owned(),
            "https://paypal.com]evil.example/".to_owned(),
            "https://[]/".to_owned(),
            "https://[not-ipv6]/".to_owned(),
            "https://:/".to_owned(),
            "https://evil.example:/".to_owned(),
            "https://evil.example:abc/".to_owned(),
            "https://a:b:c/".to_owned(),
            "https://\u{3002}/".to_owned(),
            "https://www\u{FF0E}/".to_owned(),
            "https://paypal.com%2Flogin.evil.example/".to_owned(),
            "https://paypal.com%40evil.example/".to_owned(),
            "https://t.me\u{30CE}\u{0430}ccount.evil.example/".to_owned(),
            "https://t.me\u{30CE}\u{30ED}\u{30B0}.evil.example/".to_owned(),
            "https://paypal.c\u{043E}m\u{30CE}\u{0430}ccount.evil.example/".to_owned(),
            "https://\u{0440}\u{0430}ypal.com/login".to_owned(),
            "https://paypal.com\u{0294}login.evil.example/".to_owned(),
            "https://paypal.com\u{02D0}login.evil.example/".to_owned(),
            "http://h.example/a\u{202E}b".to_owned(),
            "http://h.example/a\u{200B}b".to_owned(),
            "http://h.exa\nmple/".to_owned(),
            "javascript:alert(1)".to_owned(),
            "ftp://h.example/".to_owned(),
            "http://".to_owned(),
        ] {
            assert_eq!(ok(&bad), None, "{bad:?}");
        }
    }

    #[test]
    fn output_is_capped() {
        // One definition used by many references: each becomes a long link.
        let dest = format!(
            "http://h.example/v1/contract/web/{SAMPLE_ID}/{}",
            "a".repeat(1500)
        );
        let md = format!("{}\n\n[r]: {dest}", "[x][r] ".repeat(40));
        assert_eq!(super::prepare(&md), None);
        // Any definition at all: plain text.
        assert_eq!(super::prepare(&format!("[x][r]\n\n[r]: {dest}")), None);
    }

    #[test]
    fn prepare_is_idempotent() {
        let (a, b) = (RIVER_ID, SAMPLE_ID);
        for md in [
            format!("freenet:{a}"),
            format!("see freenet:{a}/x?y=1, and https://freenet.org/open#{b}!"),
            format!(
                "[freenet:{a}](https://evil.example/x) [Atlas](http://h.example/v1/contract/web/{b}/)"
            ),
            format!("http://h.example/v1/contract/web/{b}/x?y=1"),
            format!("<http://h.example/v2/contract/web/{b}/>"),
            format!("[freenet:{b}](https://evil.example/v1/contract/web/{a}/)"),
            format!("http://freenet:{a}@127.0.0.1:7509/v1/contract/web/{b}/"),
            format!("[River](/v1/contract/web/{a}/) *freenet:{b}* `freenet:{a}`"),
            format!("| x |\n|-|\n| freenet:{a}/p |"),
            "[docs](/docs) [x](javascript:alert(1))".to_string(),
            format!("[@m]({}:member) freenet:{a}", model::mention_scheme()),
            format!("http://h.example/v1/contract/web/{b}/docs#GettingStarted"),
            format!("http://h.example/v1/contract/web/{a}/?room={ROOM_KEY}"),
            format!("http://h.example/v1/contract/web/{a}/?room=lobby2024"),
        ] {
            let once = prepare(&md);
            assert_eq!(prepare(&once), once, "{md:?}");
        }
    }

    #[test]
    fn output_links_only_ever_open_web_pages_or_are_chips() {
        let (a, b) = (RIVER_ID, SAMPLE_ID);
        let chip = format!("{}:member", model::mention_scheme());
        for md in [
            format!(
                "[x](javascript:alert(1)) [y](file:///etc/passwd) [z](freenet:{a}) [w](//evil.example/)"
            ),
            format!("[a](<> ) [b]() [c](#frag) [d](mailto:a@b.c) <a@b.c> <freenet:{a}>"),
            format!("[@x]({chip}) [@y](rvm-1:self)"),
            format!("[{a}](/v1/contract/web/{b}/) [freenet:{b}](ftp://x/)"),
        ] {
            let out = prepare(&md);
            for ev in Parser::new_ext(&out, options()) {
                if let Event::Start(Tag::Link {
                    dest_url,
                    link_type,
                    ..
                }) = ev
                {
                    let ok = starts_with_ci(&dest_url, "http://")
                        || starts_with_ci(&dest_url, "https://")
                        || dest_url.as_ref() == chip
                        || link_type == LinkType::Email;
                    assert!(ok, "{md:?} -> {out:?}: {dest_url}");
                }
            }
        }
    }

    #[test]
    fn adversarial_text_is_prepared_quickly_and_without_panicking() {
        let start = std::time::Instant::now();
        for md in [
            "freenet:".repeat(500),
            format!("{}x", "http://".repeat(500)),
            "[".repeat(90) + &"](freenet:a)".repeat(3),
            "<freenet:a>".repeat(300),
            format!("freenet:{}", "a".repeat(3000)),
            "![](freenet:)\u{0}\u{feff}\r\n".repeat(100),
            "\\".repeat(2000),
        ] {
            let _ = super::prepare(&md);
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }

    // ---- The ported helpers ----

    #[test]
    fn relative_href_classification() {
        for h in ["", "/v1/x", "../x", "x", "?q", "#f", "a/b:c"] {
            assert!(is_relative_href(h), "{h:?}");
        }
        for h in ["//evil.example/", "https://x", "mailto:a@b", "javascript:x"] {
            assert!(!is_relative_href(h), "{h:?}");
        }
    }

    #[test]
    fn freenet_web_url_label_shortened() {
        let id = SAMPLE_ID;
        assert_eq!(
            beautify_freenet_label(&format!("http://127.0.0.1:7509/v1/contract/web/{id}/")),
            Some(format!("freenet:{}", &id[..8]))
        );
        assert_eq!(
            beautify_freenet_label(&format!(
                "https://h.example/v1/contract/web/{id}/index.html?a=b"
            )),
            Some(format!("freenet:{}/index.html?a=b", &id[..8]))
        );
        assert_eq!(beautify_freenet_label("https://example.com/x"), None);
    }

    /// The owner key of a River room, as a `?room=` link carries it. It has
    /// the shape of a contract id (base58 of 32 bytes).
    const ROOM_KEY: &str = "9Y8SCSHK8mAGfGmcWA8yBrJgDbnFszqHKT25gfNSS6aN";

    #[test]
    fn room_link_label_shortened() {
        for (container, key) in [(RIVER_ID, ROOM_KEY), (SAMPLE_ID_2, SAMPLE_ID)] {
            let path = format!("/v1/contract/web/{container}/?room={key}");
            let label = format!("freenet:{}/?room={}", &container[..8], &key[..12]);
            let url = format!("http://127.0.0.1:7509{path}");
            for text in [url.clone(), format!("Join: {url}"), format!("<{url}>")] {
                one_link(&text, &local(&path), &label);
            }
            // The shortened label names only its own destination.
            assert_eq!(label_claimed_ids(&label), vec![container[..8].to_string()]);
            assert!(!label_contradicts_destination(
                &label,
                None,
                &[],
                Some(container.to_string())
            ));
        }
    }

    #[test]
    fn room_link_exception_is_exact() {
        let (b, a) = (SAMPLE_ID_2, SAMPLE_ID);
        for suffix in [
            format!("/freenet:{a}"),
            format!("/?x={a}"),
            format!("/?room={a}&x={a}"),
            format!("/?room={a}&room={ROOM_KEY}"),
            format!("/?room={a}&x=1"),
            format!("/?x=1&room={a}"),
            format!("/?room={a}#{a}"),
            format!("/?room={a}#f"),
            format!("/?room={a}/"),
            format!("/?room={a}%20"),
            format!("/#{a}"),
            format!("/#?room={a}"),
            format!("/{a}/"),
            format!("/{a}/?room={a}"),
            format!("/x/?room={a}"),
            format!("?room={a}"),
            format!("/?ROOM={a}"),
            format!("/?room%3D{a}"),
            format!("/?r\u{043E}om={a}"),
            format!("/\u{FF1F}room={a}"),
        ] {
            let url = format!("http://127.0.0.1:7509/v1/contract/web/{b}{suffix}");
            assert_eq!(beautify_freenet_label(&url), None, "{url}");
        }
    }

    #[test]
    fn percent_escape_does_not_hide_an_id() {
        let (b, a) = (SAMPLE_ID_2, SAMPLE_ID);
        for suffix in [
            format!("/?next=%2F{a}"),
            format!("/?q=%3d{a}%20x"),
            format!("/%E2%80%8B{a}"),
        ] {
            let url = format!("http://127.0.0.1:7509/v1/contract/web/{b}{suffix}");
            assert_eq!(beautify_freenet_label(&url), None, "{url}");
        }
        let url = format!("http://127.0.0.1:7509/v1/contract/web/{b}/?q=%zz1");
        assert_eq!(
            beautify_freenet_label(&url),
            Some(format!("freenet:{}/?q=%zz1", &b[..8]))
        );
    }

    #[test]
    fn room_link_with_a_non_id_value_keeps_its_suffix() {
        let long = format!("{SAMPLE_ID}{SAMPLE_ID}");
        for value in ["abc123", long.as_str()] {
            let url = format!("http://127.0.0.1:7509/v1/contract/web/{RIVER_ID}/?room={value}");
            assert_eq!(
                beautify_freenet_label(&url),
                Some(format!("freenet:{}/?room={value}", &RIVER_ID[..8]))
            );
        }
    }

    /// A room's freenet.org/open share link is a share link, not a node URL:
    /// it keeps its own rendering.
    #[test]
    fn room_share_link_unaffected() {
        let link = format!("https://freenet.org/open#{RIVER_ID}/?room={ROOM_KEY}");
        one_link(
            &link,
            &local(&format!("/v1/contract/web/{RIVER_ID}/?room={ROOM_KEY}")),
            &link,
        );
    }

    /// A 43-character id (32 bytes with a small first byte) works as either id.
    const ID_43: &str = "4wBqpZM9xaSheZzJSMawUKKwhdpChKbZ5eu5ky4Vigw";

    #[test]
    fn room_link_with_43_character_ids_shortened() {
        for (container, key) in [(RIVER_ID, ID_43), (ID_43, ROOM_KEY)] {
            let url = format!("http://h.example/v1/contract/web/{container}/?room={key}");
            assert_eq!(
                beautify_freenet_label(&url),
                Some(format!("freenet:{}/?room={}", &container[..8], &key[..12]))
            );
        }
    }

    /// With an `&`, which is not the room shape. (The web's `&amp;` case: the
    /// parser here hands over the decoded text.)
    #[test]
    fn room_link_in_context() {
        let path = format!("/v1/contract/web/{RIVER_ID}/?room={ROOM_KEY}&x=1");
        one_link(
            &format!("http://127.0.0.1:7509{path}"),
            &local(&path),
            &format!("http://127.0.0.1:7509{path}"),
        );
    }

    #[test]
    fn room_link_with_a_non_key_keeps_its_suffix() {
        let z44 = "z".repeat(44);
        for value in [z44.as_str(), &ROOM_KEY[..42]] {
            let url = format!("http://127.0.0.1:7509/v1/contract/web/{RIVER_ID}/?room={value}");
            assert_eq!(
                beautify_freenet_label(&url),
                Some(format!("freenet:{}/?room={value}", &RIVER_ID[..8]))
            );
        }
    }

    #[test]
    fn a_hand_written_room_label_must_match_its_room() {
        let other = SAMPLE_ID;
        let c8 = &RIVER_ID[..8];
        let k12 = &ROOM_KEY[..12];
        let real = format!("freenet:{c8}/?room={k12}");
        let node = |q: &str| format!("http://127.0.0.1:7509/v1/contract/web/{RIVER_ID}/{q}");
        let to_real = node(&format!("?room={ROOM_KEY}"));
        let to_other = node(&format!("?room={other}"));
        let linked = |md: &str| !opens(&prepare(md)).is_empty();
        let honest = [
            // The label's room is the destination's (other parameters and
            // escapes in the destination are fine; a short value shown whole).
            (real.clone(), to_real.clone()),
            (real.clone(), node(&format!("?room={ROOM_KEY}&x=1"))),
            (real.clone(), node(&format!("?room=%39{}", &ROOM_KEY[1..]))),
            (
                format!("freenet:{c8}/?room=lobby2024"),
                node("?room=lobby2024"),
            ),
            // A word in the path is not an id.
            (
                format!("freenet:{c8}/settings?room={k12}"),
                node(&format!("settings?room={ROOM_KEY}")),
            ),
            // Prose that is no id, or an id over a destination that opens no room.
            (format!("freenet:{c8} \u{2014} River 2024Release"), node("")),
            (format!("freenet:{c8} documentation"), node("docs")),
            // A destination that opens no room is not misdirected by an id.
            (real.clone(), node("")),
            (real.clone(), node(&format!("#?room={ROOM_KEY}"))),
            (real.clone(), node(&format!("?ROOM={other}"))),
            (
                format!("freenet:{c8}/docs#GettingStarted"),
                node("docs#GettingStarted"),
            ),
            // No contract claim, no room claim (as a short id claims nothing
            // without its `freenet:` marker).
            ("Lobby".to_string(), to_other.clone()),
            ("River room: FreenetDevs".to_string(), to_other.clone()),
            // A visible break after `Freenet` is no marker.
            ("Freenet\u{4E0A}Lobby2024".to_string(), node("docs")),
            ("Freenet\u{2014}WebAssembly".to_string(), node("docs")),
            ("Freenet\u{306E}Release2024".to_string(), node("docs")),
            ("Freenet\u{1F680}Release2024".to_string(), node("docs")),
            (format!("room={k12}"), to_other.clone()),
        ];
        for (label, dest) in honest {
            let md = format!("[{label}]({dest})");
            assert!(linked(&md), "{md}: {}", prepare(&md));
        }
        for md in [
            format!("[{real}]({to_other})"),
            format!(
                "[{real}]({})",
                node(&format!("?room={ROOM_KEY}&room={other}"))
            ),
            format!(
                "[{real}]({})",
                node(&format!("?invitation=abc&room={ROOM_KEY}"))
            ),
            format!("[{real}]({})", node("?invitation=abc")),
            format!(
                "[{real}]({})",
                node(&format!("?%72oom={other}&room={ROOM_KEY}"))
            ),
            // 8 characters are cheap to grind into a new owner key.
            format!("[freenet:{c8}/?room={}]({to_real})", &ROOM_KEY[..8]),
            // However `room` is spelled, or left out, and whatever separates.
            format!("[freenet:{c8}/?roorn={k12}]({to_other})"),
            format!("[freenet:{c8}/?room= {k12}]({to_other})"),
            format!("[freenet:{c8} /?room={k12}]({to_other})"),
            format!("[freenet:{c8}/?room\u{FE66} {k12}]({to_other})"),
            format!("[freenet:{c8}/?room {k12}]({to_other})"),
            // A room named after the contract claim reads as a claim (fails safe).
            format!("[{real} (FreenetDevs)]({to_real})"),
            format!("[freenet\u{0703}{c8}/?room={k12}]({to_other})"),
            format!("[freenet\u{2982}{c8}/?room={k12}]({to_other})"),
            // Marks the fold leaves alone, in or next to the marker.
            format!("[freenet\u{05BC}:{c8}/?room={k12}]({to_other})"),
            format!("[freenet\u{0951}:{c8}/?room={k12}]({to_other})"),
            format!("[fre\u{05BC}enet:{c8}/?room={k12}]({to_other})"),
            format!("[fre\u{05BC}enet:{}]({})", &SAMPLE_ID[..8], node("")),
            format!("[freenet\u{05BC}\u{0703}{c8}/?room={k12}]({to_other})"),
            format!("[fre\u{05BC}enet\u{2982}{c8}/?room={k12}]({to_other})"),
            format!("[freenet\u{0C03}{c8}/?room={k12}]({to_other})"),
            format!("[freenet\u{1D108}{c8}/?room={k12}]({to_other})"),
            format!("[freenet\u{205D}{c8}/?room={k12}]({to_other})"),
            format!("[freenet\u{0C03}//{c8}/?room={k12}]({to_other})"),
            // The query the rewritten link opens, not one before its path.
            format!(
                "[{real}](https://h.example?room={ROOM_KEY}/v1/contract/web/{RIVER_ID}/?room={other})"
            ),
            format!(
                "[{real}](//h.example?room={ROOM_KEY}/v1/contract/web/{RIVER_ID}/?room={other})"
            ),
            format!("[{real}](//h.example#x/v1/contract/web/{RIVER_ID}/?room={other})"),
            format!("[freenet\u{0C03}{}]({})", &SAMPLE_ID[..8], node("")),
            // A prefix with no digit and no inner capital.
            format!("[freenet:{c8}/?room=Hipratttbvrn]({to_other})"),
            // A marker-only colon look-alike inside an id still joins it.
            format!(
                "[{}\u{0703}{}]({})",
                &SAMPLE_ID[..22],
                &SAMPLE_ID[22..],
                node("")
            ),
            // Longer than the value the destination opens.
            format!("[{real}]({})", node("?room=lobby")),
            format!("[freenet:{c8}/?r0om={k12}]({to_other})"),
            format!("[freenet:{c8}/{k12}]({to_other})"),
            format!("[freenet:{c8}/?room\u{FE66}{k12}]({to_other})"),
            format!("[freenet:{c8}/?room\u{30A0}{k12}]({to_other})"),
            format!("[freenet:{c8}/?r\u{0966}om={k12}]({to_other})"),
            format!("[freenet:{c8}/?\u{FF52}\u{FF4F}\u{FF4F}\u{FF4D}\u{FF1D}{k12}]({to_other})"),
            // A character the fold leaves alone, inside the key: never a prefix.
            format!("[freenet:{c8}/?room=9Y8S\u{03BB}SHK8mAG]({to_real})"),
            // The tooltip, an image in the label, a bare link's tooltip.
            format!("[Lobby]({to_other} \"{real}\")"),
            format!("[![{real}](x.png)]({to_other})"),
            format!("[{to_other}]({to_other} \"{real}\")"),
            // An image tooltip (the web drops it).
            format!("[![x](y.png \"{real}\")]({to_other})"),
        ] {
            assert!(!linked(&md), "{md}: {}", prepare(&md));
        }
    }

    #[test]
    fn query_values_decode_like_url_search_params() {
        let href = "/x/?room=a%2Bb+c&%72oom=d&x=room%3De&room#room=f";
        assert_eq!(query_values(href, "room"), vec!["a+b c", "d", ""]);
        assert_eq!(query_values("/x/#?room=1", "room"), Vec::<String>::new());
        assert_eq!(form_decode("%zz%4"), "%zz%4");
    }

    #[test]
    fn href_rewrite_cases() {
        let id = SAMPLE_ID;
        assert_eq!(
            rewrite_freenet_href(&format!("//gw.example/v1/contract/web/{id}/x")),
            Some(format!("/v1/contract/web/{id}/x"))
        );
        assert_eq!(
            rewrite_freenet_href(&format!("http://127.0.0.1:7509/v1/contract/web/{id}/foo")),
            Some(format!("/v1/contract/web/{id}/foo"))
        );
        assert_eq!(
            rewrite_freenet_href(&format!("https://gw.example/v1/contract/web/{id}/#hash")),
            Some(format!("/v1/contract/web/{id}/#hash"))
        );
        let ok = |s: &str| rewrite_freenet_href(s).is_some();
        for bad in [
            // Invalid base58 (`0`, `O`, `I`, `l`), wrong lengths, other schemes, other paths.
            format!("http://h/v1/contract/web/{}0{}/", &id[..20], &id[21..]),
            format!("http://h/v1/contract/web/{}/", &id[..42]),
            format!("http://h/v1/contract/web/{id}ZZ/"),
            format!("ftp://h/v1/contract/web/{id}/"),
            format!("javascript://h/v1/contract/web/{id}/"),
            format!("http://h/v1/contract/other/{id}/"),
            format!("http://h/v1/contract/web/{id}/%2e%2e/x"),
            format!("http://h/v1/contract/web/{id}/../x"),
        ] {
            assert!(!ok(&bad), "{bad}");
        }
        assert!(ok(&format!(
            "http://h/v1/contract/web/{id}/x?next=../y#../z"
        )));
    }

    #[test]
    fn marker_in_query_or_userinfo_is_not_beautified() {
        let id = SAMPLE_ID;
        assert_eq!(
            beautify_freenet_label(&format!("http://h/x?u=http://g/v1/contract/web/{id}/")),
            None
        );
        assert_eq!(
            beautify_freenet_label(&format!("http://u@h/other/v1/contract/web/{id}/")),
            None
        );
    }

    #[test]
    fn an_escaped_label_shows_literally() {
        let t = "freenet:abc_def *x* [y](z) <a> &amp; 1. #h";
        let md = escape_md(t);
        let mut shown = String::new();
        for ev in Parser::new_ext(&md, options()) {
            if let Event::Text(s) = ev {
                shown.push_str(&s);
            }
        }
        assert_eq!(shown, t);
    }

    #[test]
    fn a_code_span_shows_the_text_whatever_it_holds() {
        for t in ["http://x/", "a`b", "`a", "a``b``c", " x "] {
            let md = code_span(t, 0);
            let got: Vec<_> = Parser::new_ext(&md, options())
                .filter_map(|e| match e {
                    Event::Code(c) => Some(c.to_string()),
                    _ => None,
                })
                .collect();
            assert_eq!(got.len(), 1, "{t:?}: {md:?}");
            assert_eq!(got[0].trim(), t.trim(), "{t:?}: {md:?}");
        }
    }

    #[test]
    fn bidi_and_format_characters_are_stripped_from_link_labels() {
        for md in [
            "[evil\u{202e}gnp.exe](https://freenet.org/a)",
            "[zero\u{200b}width](https://freenet.org/a)",
            "see [a\u{2066}b\u{2069}](https://freenet.org/a) and https://freenet.org/b",
        ] {
            let out = prepare(md);
            assert!(
                !out.chars().any(super::is_format_or_control),
                "{md:?} -> {out:?}"
            );
            assert!(!opens(&out).is_empty());
        }
        // Outside a link, an emoji's joiner is left as it is.
        let family = "x \u{1f469}\u{200d}\u{1f467}";
        assert_eq!(prepare(family), family);
    }

    #[test]
    fn links_open_on_the_node_in_use() {
        let _node = crate::address::use_authority_in_test("localhost:40302");
        let url = format!("http://localhost:40302/v1/contract/web/{SAMPLE_ID}");
        let share = prepare(&format!("freenet:{SAMPLE_ID}"));
        assert!(share.contains(&url), "{share}");
        assert!(!share.contains("127.0.0.1:7509"), "{share}");
        // A gateway URL on another host, and a relative path, go to the node in use too.
        let gateway = prepare(&format!(
            "[Atlas](https://gw.example/v1/contract/web/{SAMPLE_ID}/)"
        ));
        assert!(gateway.contains(&url), "{gateway}");
        assert!(!gateway.contains("gw.example"), "{gateway}");
        let relative = prepare(&format!("[Atlas](/v1/contract/web/{SAMPLE_ID}/)"));
        assert!(relative.contains(&url), "{relative}");
        // Another test's node is not this one's: the default stays the default elsewhere.
        drop(_node);
        let default = prepare(&format!("freenet:{SAMPLE_ID}"));
        assert!(default.contains("http://127.0.0.1:7509/"), "{default}");
    }

    #[test]
    fn triple_slash_and_empty_authority_urls_are_checked() {
        for md in [
            "[https:///paypal.com](https://evil.example/)".to_owned(),
            "[https:///paypal.com/login](https://evil.example/)".to_owned(),
            "[https:////paypal.com/login](https://evil.example/)".to_owned(),
            "[Sign in: https:///paypal.com/login](https://evil.example/)".to_owned(),
            "[http:///paypal.com/login](https://evil.example/)".to_owned(),
            "[https:\u{2044}//paypal.com](https://evil.example/)".to_owned(),
            "<https:///paypal.com@evil.example/>".to_owned(),
            "<https:///paypal.com\u{2044}login.evil.example/>".to_owned(),
            format!("<https:///evil.example/v1/contract/web/{SAMPLE_ID}>"),
            "[click](https:///evil.example/)".to_owned(),
        ] {
            no_link(&md);
        }
        for md in [
            "[https:///example.com/a](https://example.com/b)",
            "[Why https:// matters](https://example.com/)",
            "[foo://](https://example.com/)",
        ] {
            assert_eq!(opens(&prepare(md)).len(), 1, "{md}");
        }
    }

    #[test]
    fn labelled_links_with_userinfo_destinations_are_unlinked() {
        for md in [
            "[click](https://paypal.com@evil.example/)",
            "[paypal.com](https://paypal.com@evil.example/)",
            "[click](https://paypal.com:x@evil.example/ \"hello\")",
            "[https://evil.example/login](https://www.paypal.com@evil.example/login)",
            "[Open app](http://paypal.com@evil.example/v1/contract/web/not-base58)",
        ] {
            no_link(md);
        }
        one_link(
            "[Profile](https://example.com/@alice)",
            "https://example.com/@alice",
            "Profile",
        );
    }

    #[test]
    fn whitespace_control_and_line_separator_chars_cannot_hide_hosts() {
        for ch in [
            "\u{000B}", "\u{000C}", "\u{0085}", "&#11;", "&#12;", "&#x85;", "\u{2028}", "&#x2028;",
            "\u{2029}",
        ] {
            for tmpl in [
                format!("[https:/{ch}/paypal.com/login](https://evil.example/)"),
                format!("[w{ch}ww.paypal.com](https://evil.example/)"),
                format!("[paypal.co{ch}m/login](https://evil.example/)"),
            ] {
                no_link(&tmpl);
            }
        }
        no_link("[Visit\u{2028}https://paypal.com/login](https://evil.example/)");
        assert_eq!(
            opens(&prepare("[foo\u{2028}bar](https://example.com/)")).len(),
            1
        );
    }

    #[test]
    fn collapse_pieces_preserves_right_hand_authority_continuations() {
        for md in [
            "[https://evil.example\u{200A}.paypal.com](https://evil.example/)",
            "[https://evil.example\u{200A}@paypal.com](https://evil.example/)",
            "[https://evil.example\u{200A}:443@paypal.com](https://evil.example/)",
            "[https://paypal.co\u{200A}m/login](https://paypal.co/)",
            "[https://paypal.co\u{200A}.uk/login](https://paypal.co/)",
            "[www.paypal.co\u{200A}m/login](https://www.paypal.co/)",
        ] {
            no_link(md);
        }
    }

    #[test]
    fn full_stop_before_honest_url_stays_live() {
        for md in [
            "[已更新。https://example.com/a](https://example.com/a)",
            "[已更新。www.example.com/a](https://example.com/a)",
            "[詳細。example.com/a](https://example.com/a)",
            "[Click here.https://example.com/a](https://example.com/a)",
            "[已更新。https://日本語.jp/a](https://日本語.jp/b)",
        ] {
            assert_eq!(opens(&prepare(md)).len(), 1, "{md}");
        }
        for md in [
            "[已更新。https://paypal.com/a](https://evil.example/)",
            "[已更新。www.paypal.com/a](https://evil.example/)",
            "[詳細。paypal.com/a](https://evil.example/)",
            "[Click here.https://paypal.com/a](https://evil.example/)",
            "[日本語。com/login](https://evil.example/)",
        ] {
            no_link(md);
        }
    }

    #[test]
    fn file_anchors_and_non_tld_extensions_stay_live() {
        for label in [
            "x.php#L10",
            "index.php?id=3",
            "nb.ipynb#cell",
            "build.gradle#L10",
            "main.tf#L3",
            "doc.rst#sec",
            "page.mdx#L3",
            "schema.graphql#L3",
            "Dockerfile.dev#L3",
            "foo.service#L1",
            "Array.prototype#map",
            "obj.method#anchor",
            "foo.bar#baz",
            "Next.js/",
            "Node.js/Express guide",
            "Vue.js/React",
            "config.toml/settings",
            "release.yml:build/test",
        ] {
            let md = format!("[{label}](https://github.com/freenet/river)");
            assert_eq!(opens(&prepare(&md)).len(), 1, "{md}");
        }
        for md in [
            "[docs.rs/tokio](https://evil.example/)",
            "[paypal.com?login](https://evil.example/)",
            "[paypal.com#login](https://evil.example/)",
            "[bank.co.uk#signin](https://evil.example/)",
            "[1.2.3.4?login](https://evil.example/)",
        ] {
            no_link(md);
        }
    }

    #[test]
    fn additional_lookalike_punct_and_idna_dots_are_checked() {
        for md in [
            "[https://evil.example\u{FF20}paypal.com](https://evil.example/)",
            "[https://evil.example\u{FE6B}paypal.com](https://evil.example/)",
            "[https:\u{2AFD}paypal.com](https://evil.example/)",
            "[\u{2AFD}paypal.com](https://evil.example/)",
            "[paypal.com\u{2216}login](https://evil.example/)",
            "[paypal.com\u{29F9}login](https://evil.example/)",
            "[paypal.com\u{1735}login](https://evil.example/)",
            "<https://paypal.com\u{2216}login.evil.example/>",
            "<https://paypal.com\u{2AFD}login.evil.example/>",
            "[paypal\u{FF65}com/login](https://evil.example/)",
            "[paypal\u{0702}com/login](https://evil.example/)",
            "[paypal\u{A78F}com/login](https://evil.example/)",
            "[//東京。日本/login](https://evil.example/)",
            "[//東京．日本/login](https://evil.example/)",
            "[//東京｡日本/login](https://evil.example/)",
        ] {
            no_link(md);
        }
    }

    #[test]
    fn node_and_contract_path_destinations_check_external_hosts() {
        let node_href = format!("http://127.0.0.1:7509/v1/contract/web/{SAMPLE_ID}/");
        let gw_href = format!("https://gw.example/v1/contract/web/{SAMPLE_ID}/");
        for md in [
            // External URLs containing `/contract/web/` in path/query/fragment must still run host checks.
            "[https://paypal.com/login](https://evil.example/#/contract/web/)".to_owned(),
            "[https://paypal.com/login](https://evil.example/?x=/contract/web/)".to_owned(),
            "[https://paypal.com/login](https://evil.example/contract/web/phish)".to_owned(),
            // Node contract destinations must reject non-bare labels/titles naming external hosts.
            format!("[https://paypal.com/login]({node_href})"),
            format!("[https://github.com/freenet/river]({gw_href})"),
            format!("[https://paypal.com/login freenet:{SAMPLE_ID}]({node_href})"),
            format!("[Open]({node_href} \"https://paypal.com/login\")"),
            format!("[{node_href}]({node_href} \"https://paypal.com/login\")"),
        ] {
            no_link(&md);
        }
        // Honest labels over node contracts and same-host `/contract/web/` URLs stay live.
        for md in [
            format!("[https://freenet.org/open#{SAMPLE_ID} (mirror)]({node_href})"),
            format!("[{gw_href} (mirror)]({node_href})"),
            format!("[freenet://{SAMPLE_ID} (mirror)]({node_href})"),
            "[https://evil.example/docs](https://evil.example/#/contract/web/)".to_owned(),
        ] {
            assert_eq!(opens(&prepare(&md)).len(), 1, "{md}");
        }
    }

    #[test]
    fn rfc3986_userinfo_subdelims_and_collapsed_userinfo_are_caught() {
        for md in [
            // RFC 3986 Section 3.2.1 userinfo sub-delimiters before `@`.
            "[https://evil.example;login@paypal.com](https://evil.example/)",
            "[https://evil.example!@paypal.com](https://evil.example/)",
            "[https://evil.example(verified)@paypal.com](https://evil.example/)",
            "[https://evil.example$user@paypal.com](https://evil.example/)",
            "[https://evil.example'user'@paypal.com](https://evil.example/)",
            "[https://evil.example*user@paypal.com](https://evil.example/)",
            "[https://evil.example,user@paypal.com](https://evil.example/)",
            "[//evil.example;login@paypal.com](https://evil.example/)",
            "[https://evil.example;@app.dev#login](https://evil.example/)",
            "[https://evil.example\u{4E2D}@paypal.com](https://evil.example/)",
            // Collapsible separators splitting userinfo characters after an unclosed dest_host.
            "[https://evil.example\u{200A}+@paypal.com](https://evil.example/)",
            "[https://evil.example\u{200A}%20@paypal.com](https://evil.example/)",
            "[https://evil.example\u{3164}~@paypal.com](https://evil.example/)",
            "[https://evil.example\u{E000}=@paypal.com](https://evil.example/)",
            "[https://evil.example\u{200A}&@paypal.com](https://evil.example/)",
            "[https://evil.example\u{200A};@paypal.com](https://evil.example/)",
            "[https://evil.example\u{200A}(verified)@paypal.com](https://evil.example/)",
            "[click](https://evil.example/ \"https://evil.example\u{200B}+@paypal.com\")",
            // Narrow-space extension of an unclosed bare host (`paypal.co` -> `paypal.com`).
            "[https://paypal.co\u{200A}m](https://paypal.co/)",
            // Deliberate trade-off: narrow space right after an unclosed bare host collapses.
            "[https://example.com\u{202F}for docs](https://example.com/)",
        ] {
            no_link(md);
        }
        // Honest punctuation around URLs stays live.
        for md in [
            "[(https://example.com/a)](https://example.com/)",
            "[See https://example.com; contact me@example.com](https://example.com/)",
            "[Check https://example.com!](https://example.com/)",
            "[https://example.com\u{202F}(docs)](https://example.com/)",
        ] {
            assert_eq!(opens(&prepare(md)).len(), 1, "{md}");
        }
    }

    #[test]
    fn tld_anchor_slash_and_real_tlds_and_ipv6_edge_cases() {
        for md in [
            // Delegated IANA TLDs must never be exempt as file extensions.
            "[metamask.fish/login](https://evil.example/)",
            "[paypal.com.fish/login](https://evil.example/)",
            "[paypal.java/login](https://evil.example/)",
            // `?`/`#` labels containing a later `/` check all real TLDs, not just the anchor list.
            "[accounts.google?continue=/mail](https://evil.example/)",
            "[paypal.dev?next=/login](https://evil.example/)",
            "[paypal.finance#/login](https://evil.example/)",
            "[wallet.money#/login](https://evil.example/)",
            "[docs.rs?q=a/b](https://evil.example/)",
            // Protocol-relative IPv6 literals and trailing text after `]`.
            "[//[::1]:7509/](https://evil.example/)",
            "[//[2001:db8::1]/login](https://evil.example/)",
            "[http://[::1]paypal.com/](http://[::1]/)",
            // Script-preserving fold passes (non-ASCII letter glued before `www.`).
            "[\u{00E9}www.paypal\u{2024}com](https://evil.example/)",
            "[\u{00E9}w\u{200A}ww.paypal.com](https://evil.example/)",
            // Deliberate trade-off: four-part version with path looks like IPv4/path.
            "[Kernel 5.10.0.1/amd64](https://example.com/)",
            // Email with query naming a different host or host-like userinfo is still caught.
            "[me@paypal.com?subject=hi](https://evil.example/)",
            "[paypal.com@evil.example?subject=hi](https://evil.example/)",
            "[https://me@example.com?subject=hi](https://example.com/)",
        ] {
            no_link(md);
        }
        // Common code/identifier references, same-host email+query, `.http`, and same-host IPv6 stay live.
        for md in [
            "[System.in#read](https://docs.oracle.com/)",
            "[this.name#x](https://developer.mozilla.org/)",
            "[Math.at?x](https://developer.mozilla.org/)",
            "[item.to#x](https://github.com/freenet/river)",
            "[config.in?x](https://github.com/freenet/river)",
            "[user.id#1](https://github.com/freenet/river)",
            "[foo.co#1](https://github.com/freenet/river)",
            "[me@example.com?subject=hi](https://example.com/)",
            "[Click here.http://example.com/a](http://example.com/a)",
            "[//[::1]:7509/x](http://[::1]:7509/)",
        ] {
            assert_eq!(opens(&prepare(md)).len(), 1, "{md}");
        }
    }

    #[test]
    fn idn_and_cjk_punctuation_preserve_honest_links_and_block_spoofs() {
        for md in [
            "[https://\u{0926}\u{0941}\u{0903}\u{0916}.\u{092D}\u{093E}\u{0930}\u{0924}/a](https://\u{0926}\u{0941}\u{0903}\u{0916}.\u{092D}\u{093E}\u{0930}\u{0924}/b)",
            "[\u{0441}\u{043C}.https://\u{043F}\u{0440}\u{0438}\u{043C}\u{0435}\u{0440}.\u{0440}\u{0444}/a](https://\u{043F}\u{0440}\u{0438}\u{043C}\u{0435}\u{0440}.\u{0440}\u{0444}/a)",
            "[公式サイトは https://example.com。詳細はこちら](https://example.com/)",
            "[www.example.com。詳しく](https://example.com/)",
            "[公式 https://example.com：ログイン](https://example.com/)",
            "[日本語．漢字/説明](https://example.com/)",
            "[https://パソコン.jp/](https://パソコン.jp/)",
            "<https://パソコン.jp/>",
            "[https://例子.中国。详情](https://例子.中国/)",
            "[https://東京.jp。詳細はこちら](https://東京.jp/)",
            "[note](https://www.noteノート.jp/)",
            "https://www.noteノート.jp/",
            "https://shop.abcノート.jp/a",
            "https://blog.panasonicソリューション.jp/a",
            "https://www.xン.jp/",
        ] {
            assert_eq!(opens(&prepare(md)).len(), 1, "{md}");
        }
        assert_eq!(plain_link_target("https://www./"), None);
        assert_eq!(plain_link_target("https://:80/"), None);
        for md in [
            "[https\u{0903}//paypal.com/a](https://\u{0926}\u{0941}\u{0903}\u{0916}.\u{092D}\u{093E}\u{0930}\u{0924}/b)",
            "[https://paypal.com。詳細はこちら](https://evil.example/)",
            "[www.paypal.com。詳しく](https://evil.example/)",
            "[公式 https://paypal.com：ログイン](https://evil.example/)",
            "[https://evil.example。日本/login](https://evil.example/)",
            "[https://evil.example：密码@paypal.com](https://evil.example/)",
            "[https://evil.example：密码\u{200A}@paypal.com](https://evil.example/)",
            // Empty/malformed host and lookalike authority delimiters in destinations.
            "[click](https://:80/)",
            "[click](https://./)",
            "[click](https://../)",
            "[click](https://www./)",
            "[click](https://[::1)",
            "[click](https://paypal.com\u{FF1F}login.evil.example/)",
            "[click](https://paypal.com\u{FF03}login.evil.example/)",
            "[click](https://paypal.com\u{FE56}login.evil.example/)",
            "[click](https://paypal.com\u{FE5F}login.evil.example/)",
            "[click](https://paypal.com\u{FF20}evil.example/)",
            "[click](https://paypal.com\u{FE6B}evil.example/)",
            "[click](https://paypal.com\u{0337}login.evil.example/)",
            "[click](https://paypal.com\u{0338}login.evil.example/)",
            "[click](https://paypal.com\u{30CE}\u{30ED}\u{30B0}.evil.example/)",
            "[click](https://paypal.com.\u{30CE}login.evil.example/)",
            "[click](https://paypal.com\u{31D2}login.evil.example/)",
            "[click](https://paypal.com\u{31C0}login.evil.example/)",
            "[click](https://paypal.com\u{1D23A}login.evil.example/)",
            "[click](https://paypal.com\u{2AFB}login.evil.example/)",
            "[click](https://paypal.com\u{2E0D}login.evil.example/)",
            "[click](https://evil.example/\u{200B}a)",
            "[click](https://evil\u{200C}.example/a)",
            "[click](https://evil\u{200D}.example/a)",
            "[click](https://evil\u{FE0F}.example/a)",
            "[click](https://evil\u{20E3}.example/a)",
            "[click](https://evil\u{E0100}.example/a)",
            "[click](https://\u{1F600}.example/a)",
            "[click](https://\u{24DF}aypal.com/)",
            "[click](https://evil.example/\u{3164}a)",
            // CJK TLD spoofs and label-side combining/letter/stroke slashes.
            "[https://例子.中国。详情](https://evil.example/)",
            "[https://例子。中国/login](https://evil.example/)",
            "[//東京。日本/login](https://evil.example/)",
            "[paypal.com\u{0338}login](https://evil.example/)",
            "[paypal.com\u{0337}login](https://evil.example/)",
            "[paypal.com\u{30CE}login](https://evil.example/)",
            "[paypal.com\u{30CE}login](https://пример.рф/)",
            "[paypal.com.\u{30CE}login](https://evil.example/)",
            "[https:\u{30CE}\u{30CE}paypal.com](https://evil.example/)",
            "[https:\u{31D2}\u{31D2}paypal.com](https://evil.example/)",
        ] {
            no_link(md);
        }
        // Letter-class slash lookalikes adjacent to ASCII alphanumerics in authority are refused.
        for ch in [
            '\u{30CE}', '\u{FF89}', '\u{4E3F}', '\u{2F03}', '\u{30BD}', '\u{30F3}', '\u{3035}',
        ] {
            let url = format!("https://paypal.com{ch}login.evil.example/");
            no_link(&url);
            no_link(&format!("[{url}]({url})"));
            assert_eq!(plain_link_target(&url), None, "{url}");
        }
    }

    #[test]
    fn review_hardening_regressions_and_intentional_boundaries() {
        // Malformed destination authorities (brackets, colons/ports, empty IDNA dots, `%`,
        // mixed-script labels, slash/question/colon lookalikes) are refused as bare and explicit links.
        no_link("[click](https://example.com])");
        assert_eq!(plain_link_target("https://example.com]"), None);
        for bad_url in [
            "https://paypal.com[evil.example/",
            "https://paypal.com]evil.example/",
            "https://[]/",
            "https://[not-ipv6]/",
            "https://:/",
            "https://evil.example:/",
            "https://evil.example:abc/",
            "https://a:b:c/",
            "https://\u{3002}/",
            "https://www\u{FF0E}/",
            "https://paypal.com%2Flogin.evil.example/",
            "https://paypal.com%40evil.example/",
            "https://paypal.com%E2%81%84login.evil.example/",
            "https://%2e/",
            "https://paypal%2ecom/",
            "https://t.me\u{30CE}\u{0430}ccount.evil.example/",
            "https://paypal.me\u{30CE}\u{0430}ccount.evil.example/",
            "https://apple.co\u{4E3F}\u{0430}ccount.evil.example/",
            "https://web.app\u{30CE}\u{0430}ccount.evil.example/",
            "https://paypal.c\u{043E}m\u{30CE}\u{0430}ccount.evil.example/",
            "https://t.me\u{30CE}\u{30ED}\u{30B0}.evil.example/",
            "https://\u{0440}\u{0430}ypal.com/login",
            "https://p\u{0430}ypal.com/login",
            "https://paypal.com\u{0294}login.evil.example/",
            "https://paypal.com\u{02D0}login.evil.example/",
            "https://paypal.com\u{A4FD}login.evil.example/",
        ] {
            no_link(bad_url);
            no_link(&format!("[click]({bad_url})"));
            assert_eq!(plain_link_target(bad_url), None, "{bad_url}");
        }
        // Multi-token separated prefixes, `//`, leading-dot tails, non-ASCII IDN TLDs,
        // Arabic-Indic zero dots, Hangul middle dot, and U+20E5/U+20EB combining solidi in labels.
        for bad_label in [
            "[https: // paypal.com](https://evil.example/)",
            "[https:// / paypal.com](https://evil.example/)",
            "[https:/\u{1F512}/\u{1F512}paypal.com](https://evil.example/)",
            "[www . paypal.com](https://evil.example/)",
            "[www\u{1F512}.\u{1F512}paypal.com](https://evil.example/)",
            "[// paypal.com](https://evil.example/)",
            "[//\u{1F512}paypal.com](https://evil.example/)",
            "[https://\u{1F512}.paypal.com](https://evil.example/)",
            "[https://\u{1F512}例え.日本](https://evil.example/)",
            "[https:// 例え.日本](https://evil.example/)",
            "[https://\u{1F512}हिन्दी.भारत](https://evil.example/)",
            "[paypal\u{0660}com/login](https://evil.example/)",
            "[paypal\u{06F0}com/login](https://evil.example/)",
            "[www\u{0660}paypal\u{0660}com/login](https://evil.example/)",
            "[paypal\u{318D}com/login](https://evil.example/)",
            "[paypal.com\u{20EB}login](https://evil.example/)",
            "[paypal.com\u{20E5}login](https://evil.example/)",
            "[https:\u{20EB}paypal.com](https://evil.example/)",
        ] {
            no_link(bad_label);
        }
        // Honest prose, pure IDNs, Arabic numbers, and bracketed/emoji/Indic bare URLs stay live.
        for ok_md in [
            "[// comment](https://evil.example/)",
            "[١٠٢/٣](https://evil.example/)",
            "[paypal.com](https://evil.example/)",
            "https://пример.рф/a",
            "https://例子.中国/a",
            "https://www.noteノート.jp/",
        ] {
            assert_eq!(opens(&prepare(ok_md)).len(), 1, "{ok_md}");
        }
        for (input, expected_url) in [
            ("[see https://example.com]", "https://example.com"),
            (
                "https://emojipedia.org/\u{1F389}",
                "https://emojipedia.org/\u{1F389}",
            ),
            (
                "https://emojipedia.org/\u{2764}\u{FE0F}",
                "https://emojipedia.org/\u{2764}\u{FE0F}",
            ),
            (
                "https://en.wikipedia.org/wiki/\u{2192}",
                "https://en.wikipedia.org/wiki/\u{2192}",
            ),
            (
                "https://e.org/1\u{FE0F}\u{20E3}",
                "https://e.org/1\u{FE0F}\u{20E3}",
            ),
            (
                "https://ja.wikipedia.org/wiki/\u{845B}\u{E0100}",
                "https://ja.wikipedia.org/wiki/\u{845B}\u{E0100}",
            ),
            (
                "https://hi.wikipedia.org/wiki/\u{091C}\u{0917}\u{0924}\u{094D}",
                "https://hi.wikipedia.org/wiki/\u{091C}\u{0917}\u{0924}\u{094D}",
            ),
        ] {
            let urls: Vec<String> = opens(&prepare(input)).into_iter().map(|(u, _)| u).collect();
            assert_eq!(urls, vec![expected_url.to_owned()], "{input}");
        }
        // Overlong bare URL without a preceding backslash hits `MAX_CANDIDATE_LEN` and becomes code.
        let overlong = format!("https://example.com/{}", "a".repeat(MAX_CANDIDATE_LEN));
        let prepared_overlong = prepare(&overlong);
        assert!(opens(&prepared_overlong).is_empty(), "{prepared_overlong}");
        assert!(prepared_overlong.starts_with('`'), "{prepared_overlong}");
    }

    #[test]
    fn seeded_fragment_prepare_is_idempotent() {
        let frags = [
            "https://example.com/",
            "www.paypal.com",
            "www.paypal.com]",
            "www.paypal.comhttps://freenet:",
            RIVER_ID,
            "[see ",
            "]",
            "(",
            ")",
            " ",
            "\n",
            "\u{200B}",
            "\u{30CE}",
            "https://",
            "/",
            ".",
            ":",
            "|",
            "`",
        ];
        let mut seed: u64 = 0x5EED_6650_1234_5678;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        for _ in 0..400 {
            let len = 2 + (next() % 5);
            let mut s = String::new();
            for _ in 0..len {
                s.push_str(frags[next() % frags.len()]);
            }
            if let Some(once) = super::prepare(&s) {
                let first_links = opens(&once);
                let twice = super::prepare(&once);
                if let Some(twice) = twice {
                    let second_links = opens(&twice);
                    // Every link emitted by pass 1 must remain intact on pass 2.
                    for link in &first_links {
                        assert!(
                            second_links.contains(link),
                            "pass-1 link disappeared on pass 2 for {s:?}: once={once:?} twice={twice:?}"
                        );
                    }
                } else {
                    panic!("pass 2 returned None for {s:?}: once={once:?}");
                }
            }
        }
    }

    #[test]
    fn repeated_https_scheme_smoke() {
        let cases = [
            ("https:".repeat(500), 1usize),
            ("https: ".repeat(500), 1usize),
            ("// ".repeat(500), 1usize),
            (format!("{}paypal.com", "https:".repeat(500)), 0usize),
            ("foohttps:bar:https:a@paypal.com".to_owned(), 0usize),
        ];
        for (label, want) in &cases {
            let md = format!("[{label}](https://evil.example/)");
            assert_eq!(opens(&prepare(&md)).len(), *want, "len={}", label.len());
        }
        assert_time_grows_linearly("https:", |n| "https:".repeat(n));
        assert_time_grows_linearly("https: ", |n| "https: ".repeat(n));
        assert_time_grows_linearly("// ", |n| "// ".repeat(n));
        assert_time_grows_linearly("https:...paypal.com", |n| {
            format!("{}paypal.com", "https:".repeat(n))
        });
    }

    /// Checks that preparing a link whose label is `label(n)` takes time in proportion to `n`.
    ///
    /// It compares two sizes instead of setting a time limit, which a slow or busy machine can
    /// miss whatever the code does. Other work on the machine only ever adds time, so the fastest
    /// run of each size is the closest to the code's own cost, and more runs are made before
    /// calling it a failure.
    fn assert_time_grows_linearly(what: &str, label: impl Fn(usize) -> String) {
        const SMALL: usize = 250;
        const GROWTH: u32 = 8;
        // Linear work grows by `GROWTH`, quadratic work by its square (64). A busy machine has
        // been seen to stretch the linear 8 to 15.
        const LIMIT: u32 = 3 * GROWTH;
        let time = |md: &str| {
            let start = std::time::Instant::now();
            std::hint::black_box(super::prepare(md));
            start.elapsed()
        };
        let small = format!("[{}](https://evil.example/)", label(SMALL));
        let large = format!(
            "[{}](https://evil.example/)",
            label(SMALL * GROWTH as usize)
        );
        let (mut best_small, mut best_large) = (time(&small), time(&large));
        for run in 2..=12 {
            best_small = best_small.min(time(&small));
            best_large = best_large.min(time(&large));
            if run >= 4 && best_large < best_small * LIMIT {
                return;
            }
        }
        panic!(
            "{what:?}: {GROWTH} times the text took {best_large:?} against {best_small:?}, not \
             under {LIMIT} times as long"
        );
    }

    #[test]
    fn repeated_cjk_full_stops_smoke() {
        let label = "詳。a".repeat(400);
        let md = format!("[{label}](https://evil.example/)");
        let start = std::time::Instant::now();
        assert_eq!(opens(&prepare(&md)).len(), 1);
        assert!(
            start.elapsed() < std::time::Duration::from_millis(5000),
            "unexpectedly slow CJK full-stop scan: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn unicode_mark_tables_are_well_formed() {
        let check = |table: &[(u32, u32)], expected_count: usize| {
            let mut total = 0usize;
            let mut prev_end: Option<u32> = None;
            for &(start, end) in table {
                assert!(start <= end, "inverted range ({start:#x}, {end:#x})");
                if let Some(pe) = prev_end {
                    assert!(
                        pe < start,
                        "unsorted or overlapping range after {pe:#x}: ({start:#x}, {end:#x})"
                    );
                }
                total += (end - start + 1) as usize;
                prev_end = Some(end);
            }
            assert_eq!(total, expected_count);
        };
        check(COMBINING_MARK_RANGES, 1998);
        check(SPACING_MARK_RANGES, 452);
        // Every blank/PUA filler and visible symbol classified here must stay in sync with
        // `visual_fold::is_display_hidden`.
        for cp in 0u32..=0x10FFFF {
            let Some(c) = char::from_u32(cp) else {
                continue;
            };
            if is_blank_glyph_or_pua(c) || is_visible_symbol(c) {
                assert!(
                    super::super::visual_fold::is_display_hidden(c),
                    "U+{cp:04X} ({c:?}) out of sync with visual_fold::is_display_hidden"
                );
            }
        }
    }

    #[test]
    fn path_symbols_same_contract_and_delimited_labels() {
        // 1. Visible symbols and script joiners in URL paths/queries stay live, while
        //    hidden/symbol/joiner characters in the authority remain refused.
        for md in [
            "[party page](https://example.com/\u{1F389})",
            "[emoji](https://emojipedia.org/\u{1F600})",
            "[heart](https://emojipedia.org/\u{2764}\u{FE0F})",
            "[docs](https://github.com/x/y#\u{2699}\u{FE0F}-setup)",
            "https://github.com/x/y#\u{2699}\u{FE0F}-setup",
            "[keycap](https://e.org/1\u{FE0F}\u{20E3})",
            "[IVS](https://ja.wikipedia.org/wiki/\u{845B}\u{E0100})",
            "[arrow](https://en.wikipedia.org/wiki/\u{2192})",
            "[tm](https://example.com/a\u{2122}b)",
            "<https://example.com/\u{2764}\u{FE0F}>",
            "https://fa.wikipedia.org/wiki/\u{0645}\u{06CC}\u{200C}\u{062E}",
            "[wiki](https://fa.wikipedia.org/wiki/\u{0645}\u{06CC}\u{200C}\u{062E})",
            // Katakana hosts beside ASCII digits or words (including subdomains) stay live.
            "[v2](https://\u{30D0}\u{30FC}\u{30B8}\u{30E7}\u{30F3}2.jp/)",
            "[pc](https://\u{30D1}\u{30BD}\u{30B3}\u{30F3}123.jp/)",
            "[note](https://note\u{30CE}\u{30FC}\u{30C8}.jp/)",
            "[www-note](https://www.note\u{30CE}\u{30FC}\u{30C8}.jp/)",
            "[shop](https://shop.abc\u{30CE}\u{30FC}\u{30C8}.jp/a)",
            "[blog](https://blog.panasonic\u{30BD}\u{30EA}\u{30E5}\u{30FC}\u{30B7}\u{30E7}\u{30F3}.jp/a)",
            "[xn](https://www.x\u{30F3}.jp/)",
            // Honest prose with bare prefixes stays live.
            "[Why https:// matters](https://docs.example/)",
            "[see https:// (RFC 3986)](https://rfc.example/)",
            "[the www./ prefix](https://evil.example/)",
            "[https://\u{1F512}example.com](https://example.com/)",
            "[https://\u{1F512}m\u{00FC}nchen.de](https://m\u{00FC}nchen.de/)",
        ] {
            assert_eq!(opens(&prepare(md)).len(), 1, "expected live link: {md}");
        }
        assert!(plain_link_target("https://github.com/x/y#\u{2699}\u{FE0F}-setup").is_some());
        assert!(plain_link_target("https://www.note\u{30CE}\u{30FC}\u{30C8}.jp/").is_some());
        assert!(
            plain_link_target("https://fa.wikipedia.org/wiki/\u{0645}\u{06CC}\u{200C}\u{062E}")
                .is_some()
        );
        assert!(plain_link_target("https://example.com/\u{1F389}").is_some());
        assert!(
            plain_link_target("https://\u{30D0}\u{30FC}\u{30B8}\u{30E7}\u{30F3}2.jp/").is_some()
        );
        assert_eq!(plain_link_target("https://pay\u{200C}pal.com/"), None);
        assert_eq!(plain_link_target("https://\u{1F600}.example/"), None);

        // 2. Schemeless labels naming the same Freenet contract stay live.
        let id = SAMPLE_ID;
        let node = node_url(&format!("/v1/contract/web/{id}/"));
        let gw = format!("https://gw.example/v1/contract/web/{id}/");
        for md in [
            format!("[freenet.org/open#{id}]({node})"),
            format!("[127.0.0.1:7509/v1/contract/web/{id}/]({node})"),
            format!("[gw.example/v1/contract/web/{id}/]({gw})"),
        ] {
            let links = opens(&prepare(&md));
            assert_eq!(links.len(), 1, "expected same-contract link: {md}");
            assert_eq!(links[0].0, node, "expected node dest: {md}");
        }
        // Schemeless and schemed same-contract forms with userinfo or wrong contract are unlinked.
        no_link(&format!(
            "[paypal.com@gw.example/v1/contract/web/{id}/]({gw})"
        ));
        no_link(&format!(
            "[https://paypal.com@gw.example/v1/contract/web/{id}/ x]({node})"
        ));
        no_link(&format!(
            "[gw.example/v1/contract/web/{SAMPLE_ID_2}/]({gw})"
        ));

        // 3. Backslash / lookalike slash before a host, www..host, malformed //host,
        //    split/double-dot TLD before `/`, fullwidth ?/# between ASCII, and mutation guards.
        for md in [
            r"[\paypal.com/login](https://evil.example/)",
            r"[a\paypal.com/login](https://evil.example/)",
            r"[a\docs.rs/a](https://evil.example/)",
            r"[a\paypal.com:443/x](https://evil.example/)",
            r"[a\paypal.com//x](https://evil.example/)",
            "[\u{2044}paypal.com/login](https://evil.example/)",
            "[a\u{FF0F}paypal.com/login](https://evil.example/)",
            "[www..paypal.com](https://evil.example/)",
            "[Sign in: www..paypal.com](https://evil.example/)",
            "[www.-paypal.com](https://evil.example/)",
            "[www._paypal.com](https://evil.example/)",
            "[www.\u{00B7}paypal.com](https://evil.example/)",
            "[www.\u{2024}paypal.com](https://evil.example/)",
            "[//paypal.com-](https://evil.example/)",
            "[//paypal.com=](https://evil.example/)",
            "[//paypal.com&](https://evil.example/)",
            "[//paypal.com~](https://evil.example/)",
            "[//paypal.com_](https://evil.example/)",
            "[//paypal.com+](https://evil.example/)",
            "[//paypal.com:login/x](https://evil.example/)",
            "[//paypal.com&a/login](https://evil.example/)",
            "[//paypal.com%/login](https://evil.example/)",
            "[//.paypal.com/login](https://evil.example/)",
            "[paypal .com/login](https://evil.example/)",
            "[paypal\u{00A0}.com/login](https://evil.example/)",
            "[paypal\n.com/login](https://evil.example/)",
            "[paypal..com/login](https://evil.example/)",
            "[paypal.com\u{FF1F}login](https://evil.example/)",
            "[paypal.com\u{FF03}login](https://evil.example/)",
            "[paypal.com\u{FF1F}next=/login](https://evil.example/)",
            // Mutation-test guards pinned:
            "[https://evil.example\u{3002}\u{5BC6}\u{7801}@paypal.com](https://evil.example/)",
            r"\https://a.example/?u=https://evil.example/x",
            "[\u{24E6}\u{093C}ww.paypal.com](https://evil.example/)",
            // Symbol, quote, paren, wide space, or space after bare scheme / www. prefix.
            "[https://\u{1F512}paypal.com](https://evil.example/)",
            "[https://\u{25CF}paypal.com](https://evil.example/)",
            "[www.\u{1F512}paypal.com](https://evil.example/)",
            "[https://\"paypal.com\"](https://evil.example/)",
            "[https://(paypal.com)](https://evil.example/)",
            "[https://\u{2502}paypal.com](https://evil.example/)",
            "[https://\u{2026}paypal.com](https://evil.example/)",
            "[https://\u{00A0}paypal.com](https://evil.example/)",
            "[https://\u{2003}paypal.com](https://evil.example/)",
            "[https://\u{3000}paypal.com](https://evil.example/)",
            "[https:/\u{2190}/paypal.com](https://evil.example/)",
            "[www\u{00A0}.paypal.com](https://evil.example/)",
            "[https:// paypal.com](https://evil.example/)",
            "[https:paypal.com](https://evil.example/)",
            // Narrow-space collapse separator and git `@` in path guards.
            "[x\u{200A}www.paypal.co\u{200A}m](https://www.paypal.co/)",
            "[git@github.com:a@paypal/x](https://github.com/)",
        ] {
            no_link(md);
        }

        // Honest dotfile paths and prose with `www.` / `//` / CJK `？` stay live.
        for md in [
            "[.github/workflows/ci.yml](https://evil.example/)",
            "[.config/river/settings.toml](https://evil.example/)",
            "[../foo/bar](https://evil.example/)",
            "[./foo/bar](https://evil.example/)",
            "[What is www.?](https://evil.example/)",
            "[about www...](https://evil.example/)",
            "[foo // bar](https://evil.example/)",
            "[foo//bar](https://evil.example/)",
            "[//C:/Users](https://evil.example/)",
            "[a//v1.2](https://evil.example/)",
            r"[foo\bar/River.app/Contents](https://evil.example/)",
            "[example.com\u{FF1F}\u{8BE6}\u{7EC6}](https://evil.example/)",
        ] {
            assert_eq!(opens(&prepare(md)).len(), 1, "expected honest link: {md}");
        }
    }
}
