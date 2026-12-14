//! Copying a selection that spans messages (freenet/river#1242), through the real view: drag
//! over the messages, press the copy key, read the clipboard.

use rune::{Key, KeyEvent, Mods, Runtime};

use super::tests::node_rooms;
use crate::RiverApp;

const QUESTION: &str = "Question for the people who have been here a while: when I invite someone, do they need to be online at the same time as me for the invitation to work, or can they accept it later? I sent one to a friend yesterday and I am not sure whether I should resend it once she is back from her trip next week.";

/// Drag from the start of the text holding `from` to the end of the text holding `to`, copy,
/// and give the clipboard. Also writes the sample to `$RIVER_COPY_SAMPLE_DIR/<name>` when set.
fn drag_copy(rt: &mut Runtime<RiverApp>, from: &str, to: &str) -> Option<String> {
    let board = rune::clipboard::memory();
    rt.use_clipboard(&board);
    let find = |rt: &Runtime<RiverApp>, needle: &str| {
        rt.elements()
            .into_iter()
            .find(|e| {
                e.text.as_deref().is_some_and(|t| t.contains(needle))
                    && e.rect[2] > 20.0
                    && e.key.as_deref() == Some("b0")
            })
            .unwrap_or_else(|| panic!("no message text holding {needle:?}"))
    };
    let (a, b) = (find(rt, from), find(rt, to));
    let (x0, y0) = (a.rect[0] + 2.0, a.rect[1] + 3.0);
    let (x1, y1) = (b.rect[0] + b.rect[2] - 4.0, b.rect[1] + b.rect[3] - 3.0);
    rt.pointer_move(x0, y0);
    rt.pointer_down(x0, y0);
    rt.pointer_move(x1, y1);
    rt.pointer_up(x1, y1);
    rt.frame(0.1);
    rt.key(KeyEvent {
        key: Key::Command('c'),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    rt.frame(0.1);
    board.text().map(|s| s.to_string())
}

fn sample(name: &str, text: &str) {
    if let Ok(dir) = std::env::var("RIVER_COPY_SAMPLE_DIR") {
        std::fs::write(std::path::Path::new(&dir).join(name), text).unwrap();
    }
}

/// Three messages with a reply in the middle: each author named with the time, the reply's
/// quote as a markdown quote under its text, a blank line between messages.
#[test]
fn three_messages_with_a_reply_copy_with_authors_and_the_quote() {
    let mut rt = node_rooms(|_| {});
    let got = drag_copy(&mut rt, "Question for the people", "Perfect, thank you").expect("copied");
    sample("after-desktop.txt", &got);
    assert_eq!(
        got,
        format!(
            "Elena Petrova (09:40):\n{QUESTION}\n\n\
             Maya Chen (09:46):\n\
             > Elena Petrova: Question for the people who have been here a while: when I invite someone…\n\
             They can accept it whenever they like. The invitation carries everything they need, and the room lives on the network, not on your computer.\n\n\
             Elena Petrova (09:47):\nPerfect, thank you!"
        )
    );
}

/// Two messages the UI shows under one name get one header.
#[test]
fn messages_of_one_author_group_share_a_header() {
    let mut rt = node_rooms(|_| {});
    let got = drag_copy(&mut rt, "right, everything", "Which reminds me").expect("copied");
    assert_eq!(
        got,
        "Sam Rivers (10:12):\nThat's right, everything except the membership list itself.\n\n\
         Which reminds me, I should finally write up how room secrets get rotated."
    );
}

/// A multi-line body keeps its lines, and a reply to a message that is gone says so.
#[test]
fn a_multi_line_body_and_a_missing_quote_copy_as_shown() {
    let mut rt = node_rooms(|rooms| {
        let m = &mut rooms[0].messages[7];
        m.text = "Perfect,\n\nthank you!".into();
        m.md = m.text.clone();
        m.source = m.text.clone();
        m.reply_gone = true;
    });
    let got = drag_copy(&mut rt, "They can accept", "Perfect,").expect("copied");
    assert!(
        got.ends_with(
            "Elena Petrova (09:47):\n> Original message unavailable\nPerfect,\n\nthank you!"
        ),
        "{got:?}"
    );
}

/// Inside one message the copy stays Rune's: exactly the selected text, no header.
#[test]
fn a_selection_inside_one_message_copies_as_selected() {
    let mut rt = node_rooms(|_| {});
    let got = drag_copy(&mut rt, "Perfect, thank you", "Perfect, thank you").expect("copied");
    assert_eq!(got, "Perfect, thank you!");
}
