//! Emoji picker component for inserting emojis into messages.

use dioxus::prelude::*;

/// Emoji categories with their emojis
#[allow(dead_code)]
pub const EMOJI_CATEGORIES: &[(&str, &str, &[&str])] = &[
    (
        "smileys",
        "😀",
        &[
            "😀",
            "😃",
            "😄",
            "😁",
            "😆",
            "😅",
            "🤣",
            "😂",
            "🙂",
            "😊",
            "😇",
            "🥰",
            "😍",
            "🤩",
            "😘",
            "😗",
            "😚",
            "😙",
            "🥲",
            "😋",
            "😛",
            "😜",
            "🤪",
            "😝",
            "🤑",
            "🤗",
            "🤭",
            "🤫",
            "🤔",
            "🤐",
            "🤨",
            "😐",
            "😑",
            "😶",
            "😏",
            "😒",
            "🙄",
            "😬",
            "😮‍💨",
            "🤥",
            "😌",
            "😔",
            "😪",
            "🤤",
            "😴",
            "😷",
            "🤒",
            "🤕",
            "🤢",
            "🤮",
            "🤧",
            "🥵",
            "🥶",
            "🥴",
            "😵",
            "🤯",
            "🤠",
            "🥳",
            "🥸",
            "😎",
            "🤓",
            "🧐",
            "😕",
            "😟",
            "🙁",
            "😮",
            "😯",
            "😲",
            "😳",
            "🥺",
            "😦",
            "😧",
            "😨",
            "😰",
            "😥",
            "😢",
            "😭",
            "😱",
            "😖",
            "😣",
            "😞",
            "😓",
            "😩",
            "😫",
            "🥱",
            "😤",
            "😡",
            "😠",
            "🤬",
            "😈",
            "👿",
            "💀",
            "☠️",
            "💩",
            "🤡",
            "👹",
            "👺",
            "👻",
            "👽",
            "👾",
            "🤖",
        ],
    ),
    (
        "gestures",
        "👋",
        &[
            "👋", "🤚", "🖐️", "✋", "🖖", "👌", "🤌", "🤏", "✌️", "🤞", "🤟", "🤘", "🤙", "👈",
            "👉", "👆", "🖕", "👇", "☝️", "👍", "👎", "✊", "👊", "🤛", "🤜", "👏", "🙌", "👐",
            "🤲", "🤝", "🙏", "✍️", "💅", "🤳", "💪", "🦾", "🦿", "🦵", "🦶", "👂", "🦻", "👃",
            "🧠", "🫀", "🫁", "🦷", "🦴", "👀", "👁️", "👅", "👄", "💋",
        ],
    ),
    (
        "hearts",
        "❤️",
        &[
            "❤️", "🧡", "💛", "💚", "💙", "💜", "🖤", "🤍", "🤎", "💔", "❣️", "💕", "💞", "💓",
            "💗", "💖", "💘", "💝", "💟", "♥️", "💌", "💐", "🌹", "🥀", "🌷",
        ],
    ),
    (
        "celebration",
        "🎉",
        &[
            "🎉", "🎊", "🎈", "🎁", "🎀", "🪅", "🪆", "🎂", "🍰", "🧁", "🥳", "🥂", "🍾", "✨",
            "🎆", "🎇", "🎄", "🎃", "🎗️", "🏆", "🥇", "🥈", "🥉", "🏅", "🎖️", "🎭", "🎪",
        ],
    ),
    (
        "animals",
        "🐶",
        &[
            "🐶",
            "🐱",
            "🐭",
            "🐹",
            "🐰",
            "🦊",
            "🐻",
            "🐼",
            "🐻‍❄️",
            "🐨",
            "🐯",
            "🦁",
            "🐮",
            "🐷",
            "🐸",
            "🐵",
            "🙈",
            "🙉",
            "🙊",
            "🐔",
            "🐧",
            "🐦",
            "🐤",
            "🦆",
            "🦅",
            "🦉",
            "🦇",
            "🐺",
            "🐗",
            "🐴",
            "🦄",
            "🐝",
            "🪱",
            "🐛",
            "🦋",
            "🐌",
            "🐞",
            "🐜",
            "🪰",
            "🪲",
            "🪳",
            "🦟",
            "🦗",
            "🕷️",
            "🦂",
            "🐢",
            "🐍",
            "🦎",
            "🦖",
            "🦕",
            "🐙",
            "🦑",
            "🦐",
            "🦞",
            "🦀",
            "🐡",
            "🐠",
            "🐟",
            "🐬",
            "🐳",
            "🐋",
            "🦈",
            "🐊",
        ],
    ),
    (
        "food",
        "🍕",
        &[
            "🍕", "🍔", "🍟", "🌭", "🍿", "🧂", "🥓", "🥚", "🍳", "🧇", "🥞", "🧈", "🍞", "🥐",
            "🥖", "🥨", "🧀", "🥗", "🥙", "🥪", "🌮", "🌯", "🫔", "🥫", "🍝", "🍜", "🍲", "🍛",
            "🍣", "🍱", "🥟", "🦪", "🍤", "🍙", "🍚", "🍘", "🍥", "🥠", "🥮", "🍢", "🍡", "🍧",
            "🍨", "🍦", "🥧", "🧁", "🍰", "🎂", "🍮", "🍭", "🍬", "🍫", "🍩", "🍪", "🌰", "🥜",
            "☕", "🍵", "🧃", "🥤", "🧋", "🍶", "🍺", "🍻", "🥂", "🍷", "🥃", "🍸", "🍹", "🧉",
            "🍾",
        ],
    ),
    (
        "objects",
        "💡",
        &[
            "💡", "🔦", "🏮", "📱", "💻", "🖥️", "🖨️", "⌨️", "🖱️", "🖲️", "💽", "💾", "💿", "📀",
            "🎥", "📷", "📹", "📼", "🔍", "🔎", "🔬", "🔭", "📡", "💉", "🩸", "💊", "🩹", "🩺",
            "🚪", "🛗", "🪞", "🪟", "🛏️", "🛋️", "🪑", "🚽", "🪠", "🚿", "🛁", "🪤", "🪒", "🧴",
            "🧷", "🧹", "🧺", "🧻", "🪣", "🧼", "🪥", "🧽", "🧯", "🛒", "🚬", "⚰️", "🪦", "⚱️",
            "🗿", "🪧", "🏧",
        ],
    ),
    (
        "symbols",
        "✅",
        &[
            "✅", "❌", "❓", "❗", "‼️", "⁉️", "💯", "🔴", "🟠", "🟡", "🟢", "🔵", "🟣", "⚫",
            "⚪", "🟤", "🔶", "🔷", "🔸", "🔹", "🔺", "🔻", "💠", "🔘", "🔳", "🔲", "🏁", "🚩",
            "🎌", "🏴", "🏳️", "⬛", "⬜", "◼️", "◻️", "◾", "◽", "▪️", "▫️", "🔈", "🔇", "🔉",
            "🔊", "🔔", "🔕", "📣", "📢", "💬", "💭", "🗯️", "♠️", "♣️", "♥️", "♦️", "🃏", "🎴",
            "🀄",
        ],
    ),
];

/// Common/frequently used emojis (shown first) - 4x4 grid
pub const FREQUENT_EMOJIS: &[&str] = &[
    "👍", "❤️", "😂", "👀", "🔥", "😮", "😢", "😡", "🎉", "🤔", "👋", "✅", "💯", "🙏", "😍", "👏",
];

#[derive(Props, Clone, PartialEq)]
pub struct EmojiPickerProps {
    /// Called when an emoji is selected
    pub on_select: EventHandler<String>,
    /// Called when the picker should close
    pub on_close: EventHandler<()>,
}

/// Simple emoji picker with a 4x4 grid of popular emojis
#[component]
pub fn EmojiPicker(props: EmojiPickerProps) -> Element {
    rsx! {
        div {
            class: "bg-panel rounded-lg shadow-lg border border-border p-1.5",
            // Prevent clicks inside from bubbling
            onclick: move |e| e.stop_propagation(),

            // 4x4 emoji grid with tight spacing
            div {
                class: "grid",
                style: "grid-template-columns: repeat(4, 1fr); gap: 2px;",
                for emoji in FREQUENT_EMOJIS.iter() {
                    {render_emoji_button(emoji, &props.on_select, &props.on_close)}
                }
            }
        }
    }
}

fn render_emoji_button(
    emoji: &str,
    on_select: &EventHandler<String>,
    on_close: &EventHandler<()>,
) -> Element {
    let emoji_str = emoji.to_string();
    let on_select = *on_select;
    let on_close = *on_close;

    rsx! {
        button {
            r#type: "button",
            key: "{emoji}",
            class: "p-1 rounded hover:bg-surface transition-colors text-xl leading-none",
            onclick: move |_| {
                on_select.call(emoji_str.clone());
                on_close.call(());
            },
            "{emoji}"
        }
    }
}
