//! Building the chat screen's elements from a [`Chat`]: the frame, the room list and the members
//! panel. The conversation in the middle is in `conversation.rs`. Sizes and colours follow the
//! web UI (`ui/src/components/`, `ui/assets/tailwind.css`).

use std::borrow::Cow;
use std::hash::{Hash, Hasher};

use rune::tok::TextStyle;
use rune::{Color, Cx, El, GrowthSpec, Pixels, ScrollSpec, col, el, icon, row, spacer, text};
use rune_kit::{
    Button, ButtonVariant, Checkbox, ControlSize, Kit, ScrollBar, ScrollBarStyle, TextInput,
};

use super::conversation::{Heights, avatar, conversation, mention_overlay, picker_overlay};
use super::dialog_kit::{self as dk, DialogSpec};
use super::icons;
use super::member_modal::Imitations;
use super::model::{self, Member, Role, Room};
use super::style::{self as st, Palette};
use super::visual_fold;
use super::{Chat, DialogKind, InviteState, JoinPreview, LinkStatus, Source};
use river_discover::start;

use crate::RiverApp;
use crate::rooms::OlderRooms;
use crate::rooms::work::{WorkState, WorkView};

/// Below this window width the members panel gives way to the conversation, as the web UI
/// shows it beside the conversation only from 1024 pixels.
pub const NARROW_WIDTH: f32 = 1024.0;

const ROOMS_W: f32 = 256.0;
const ROOMS_NARROW_W: f32 = 216.0;
const MEMBERS_W: f32 = 248.0;
const BRAND_H: f32 = 60.0;
/// How wide the first screen's two main buttons are.
const START_W: f32 = 300.0;
pub(super) const HEADER_H: f32 = 64.0;

/// The tooltip on controls that are drawn but do nothing yet.
pub(super) const NOT_YET: &str = "Not available yet";

/// Why Invite someone is dimmed for a newcomer, word for word the web UI's hint.
pub(super) const INVITE_AFTER_SPONSOR: &str = "Invite someone once a member sponsors you.";

pub fn view(chat: &Chat, logo: Option<&Pixels>, cx: &mut Cx<RiverApp>) -> El {
    let p = st::palette();
    let k = Kit::neutral(st::is_dark());
    let finish = |mut screen: El, mut layer: Vec<El>| {
        // Mount link notices above other modal dialogs (such as Room Details), and context menus
        // last so right-clicking inside any dialog still paints the menu on top.
        link_notice_dialog(chat, &k, &mut layer);
        screen = screen.child(link_menu(chat, &k, &mut layer));
        screen = screen.child(room_menu(chat, &k, &mut layer));
        rune_kit::root(screen, layer)
    };
    let narrow = cx
        .layout_with("chat", |r| r[2] < NARROW_WIDTH)
        .unwrap_or(false);
    let mut screen = row()
        .key("chat")
        .w_full()
        .h_full()
        .fill(p.bg)
        // The narrow layout's members overlay is modal. A frame laid out wide shows no
        // overlay, so close it then: otherwise it would come back, and take focus from the
        // composer, the next time the window narrows.
        .on_layout_tx(|s: &mut RiverApp, r: [f32; 4], tx: &mut rune::Tx| {
            let was_narrow = s.chat.narrow;
            let had_overlay = s.chat.members_overlay;
            s.chat.narrow = r[2] < NARROW_WIDTH;
            if r[2] >= NARROW_WIDTH {
                s.chat.members_overlay = false;
            }
            if s.chat.narrow != was_narrow || s.chat.members_overlay != had_overlay {
                // Dismiss and resolve Rune's popup queue immediately on this layout frame so
                // idle windows never leave Rune's popup fallback open after a resize.
                s.dismiss_popup_menu(tx);
            }
        })
        .child(rooms(chat, logo, narrow, &p, &k));
    let mut layer = Vec::new();
    dialogs(chat, &k, &mut layer);
    super::identity::export_dialog(chat, &k, &mut layer);
    super::node_status::dialog(chat, &k, &mut layer);
    super::dm_purge::confirm_dialog(chat, &k, &mut layer);
    super::dm_picker::dialog(chat, &k, &mut layer);
    super::node_ui::node_dialog(chat, &k, &mut layer);
    {
        let win_h = cx.layout_with("chat", |r| r[3]).unwrap_or(800.0);
        super::settings::dialog(chat, narrow, win_h, &k, &mut layer);
    }
    super::switcher::switcher_dialog(chat, &k, &mut layer);
    {
        let win_h = cx.layout_with("chat", |r| r[3]).unwrap_or(800.0);
        super::discover::discover_dialog(chat, win_h, &k, &mut layer);
        super::message_history::message_history_dialog(chat, win_h, &k, &mut layer);
    }
    if chat.shortcuts_open {
        let win_h = cx.layout_with("chat", |r| r[3]).unwrap_or(800.0);
        super::shortcuts::shortcuts_dialog(chat, win_h, &k, &mut layer);
    }
    let Some(room) = chat.room() else {
        return finish(screen.child(no_rooms(chat, &p, &k)), layer);
    };
    // Over whatever fills the main pane: the quick switcher opens it from any of them.
    if let Some(uid) = &chat.member_modal {
        super::member_modal::member_modal(chat, room, uid, &k, &mut layer);
    }
    // The inbox, or a direct-message thread, takes the conversation's place and the members
    // panel's.
    if chat.overview {
        screen = screen.child(super::overview::page(chat, &p, &k));
        return finish(screen, layer);
    }
    if chat.dm.is_open() {
        screen = screen.child(super::dm_view::thread_pane(chat, narrow, &p, &k));
        return finish(screen, layer);
    }
    let win_h = cx.layout_with("chat", |r| r[3]).unwrap_or(800.0);
    // The composer's field grows with the draft, and the search panel gives way to it.
    let field_h = cx.layout_with("composer-field", |r| r[3]).unwrap_or(24.0);
    if let Some(open) = &chat.notify_dialog
        && let Some(room) = chat.rooms().iter().find(|r| &r.key == open)
    {
        super::notify_dialog::notify_dialog(room, chat.mode_of(&room.key), &k, &mut layer);
    }
    if let Some(form) = &chat.details {
        super::details::details_modal(chat, room, form, narrow, win_h, &k, &mut layer);
    }
    let heights = Heights {
        window: win_h,
        field: field_h,
        composer: cx.layout_with("composer", |r| r[3]).unwrap_or(100.0),
        title: cx.layout_with("room-title", |r| r[3]).unwrap_or(0.0),
    };
    screen = screen.child(conversation(chat, room, narrow, heights, &p, &k));
    picker_overlay(chat, room, &p, &k, &mut layer);
    mention_overlay(chat, &k, &mut layer);
    super::shortcodes::shortcode_overlay(chat, &k, &mut layer);
    if chat.members_shown(narrow) {
        let panel = members(chat, room, narrow, &p, &k);
        if narrow {
            // Dim everything under the panel, the room list too: while it is open the panel
            // is modal, and a press anywhere outside it only closes it.
            screen = screen.child(
                el().key("members-scrim")
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .fill(p.scrim),
            );
        }
        screen = screen.child(if narrow {
            // Over the conversation, against the window's right edge. Modal: Tab stays inside
            // it, and Escape or a press outside closes it.
            panel
                .key("members-overlay")
                .pin(None, Some(0.0), Some(0.0), Some(0.0))
                .modal(true, |s: &mut RiverApp| s.chat.members_overlay = false)
        } else {
            panel
        });
    }
    finish(screen, layer)
}

/// The menu a right-click on a link opens: Open it, or copy its address. The returned element
/// is the zero-size trigger the menu hangs from.
fn link_menu(chat: &Chat, k: &Kit, layer: &mut Vec<El>) -> El {
    let (url, press) = match &chat.link_menu {
        Some((url, press)) => (url.clone(), Some(*press)),
        None => (String::new(), None),
    };
    let open_label = match super::river_link::parse_river_link(&url) {
        Some(super::river_link::RiverLink::Invitation(_)) => "Open invitation",
        Some(super::river_link::RiverLink::Room(_)) => "Open room",
        Some(super::river_link::RiverLink::InvalidRoom(_)) => "Show problem",
        None => "Open link",
    };
    let (open_url, copy_url) = (url.clone(), url);
    rune_kit::context_menu(
        "link-menu",
        el().key("link-menu-anchor").size(0.0, 0.0),
        press,
    )
    .item(rune_kit::MenuItem::new(open_label).on_select_tx(
        move |s: &mut RiverApp, tx: &mut rune::Tx| {
            if !s.chat.open_river_link(&open_url) {
                let _ = tx.open_url(&open_url);
            }
            s.chat.link_menu = None;
        },
    ))
    .item(rune_kit::MenuItem::new("Copy link address").on_select_tx(
        move |s: &mut RiverApp, tx: &mut rune::Tx| {
            tx.copy(copy_url.clone());
            s.chat.link_menu = None;
        },
    ))
    .on_close(|s: &mut RiverApp| s.chat.link_menu = None)
    .build(k, layer)
}

/// The menu a right-click on a room in the list opens: move it up or down, as the web UI's drag
/// does. The returned element is the zero-size trigger the menu hangs from.
fn room_menu(chat: &Chat, k: &Kit, layer: &mut Vec<El>) -> El {
    let (key, press) = match &chat.room_menu {
        Some((key, press)) => (key.clone(), Some(*press)),
        None => (String::new(), None),
    };
    let (can_up, can_down) = chat.can_move(&key);
    // Each item names its room, so the target is said as well as the move.
    let name = chat
        .rooms()
        .iter()
        .find(|r| r.key == key)
        .map(|r| r.name.clone())
        .unwrap_or_default();
    let (up_key, down_key) = (key.clone(), key);
    rune_kit::context_menu(
        "room-menu",
        el().key("room-menu-anchor").size(0.0, 0.0),
        press,
    )
    .item(
        rune_kit::MenuItem::new("Move up")
            .description(name.clone())
            .disabled(!can_up)
            .on_select(move |s: &mut RiverApp| s.chat.move_room(&up_key, -1)),
    )
    .item(
        rune_kit::MenuItem::new("Move down")
            .description(name)
            .disabled(!can_down)
            .on_select(move |s: &mut RiverApp| s.chat.move_room(&down_key, 1)),
    )
    .on_close(|s: &mut RiverApp| s.chat.room_menu = None)
    .build(k, layer)
}

type Get = fn(&mut RiverApp) -> &mut rune::TextEdit;

/// Said for a link to a room not in the list: it is joined here once its key is known.
pub(crate) const ROOM_LINK_JOIN_NOTE: &str = "This is a link to a room, not an invite code. If \
anyone can join the room, you can join it here: your first message joins you, after your \
computer solves a short puzzle. For an invite-only room, ask a member for an invitation.";

/// Said for a room picked in Discover (its link is filled in): it is joined here.
pub(crate) const ROOM_LINK_DISCOVER_NOTE: &str = "This is the room you picked in Discover. If \
anyone can join it, you can join it here: your first message joins you, after your computer \
solves a short puzzle. For an invite-only room, ask a member for an invitation.";

/// Said for River Lobby, which anyone can join, however its link came to be filled in.
pub(crate) const LOBBY_JOIN_NOTE: &str = "This is River Lobby, which is open to everyone. Choose \
the nickname you will have there. Your first message joins you, after your computer solves a \
short puzzle.";

/// Whether the join dialog's link names a room not in the list whose owner key is known (either
/// from the link directly or from resolving a short handle in-app): then it is joined here.
fn room_link_joins(chat: &Chat) -> bool {
    matches!(
        &chat.form.join,
        JoinPreview::RoomLink {
            name: None,
            target,
        } if crate::rooms::create::room_link_key(target).is_some()
            || matches!(chat.form.short_resolve, Some((_, super::ShortLinkState::Resolved(_))))
    )
}

/// The join dialog's invite code box. Each edit decides what the code is
/// ([`Chat::join_code_edited`]). The word keys edit without the field's change hook, so the
/// change is noticed there, as in the import dialog.
fn join_code_field(chat: &Chat, k: &Kit) -> El {
    TextInput::new(&chat.form.code)
        .label("Invite code")
        .placeholder("Invite code or link")
        .width(None)
        .on_edit(|s: &mut RiverApp| &mut s.chat.form.code)
        .on_change(|s: &mut RiverApp, _| s.chat.join_code_edited())
        .on_submit(|s: &mut RiverApp, _| s.chat.submit_join())
        .build(k)
        .key("invite-code")
        .w_full()
}

/// Modal notice shown when clicking a malformed River link or a new-room/invitation link
/// while offline/in example mode.
fn link_notice_dialog(chat: &Chat, k: &Kit, layer: &mut Vec<El>) {
    let Some((title, message)) = &chat.link_notice else {
        return;
    };
    DialogSpec::new("link-notice", *title, |s: &mut RiverApp| {
        s.chat.link_notice = None;
    })
    .width(420.0)
    .child(
        text(message.clone())
            .font(k.ty.ui)
            .color(st::palette().text_secondary)
            .wrap()
            .w_full()
            .key("link-notice-body"),
    )
    .footer(dk::footer(
        Vec::new(),
        vec![dk::primary_button(
            k,
            "OK",
            "link-notice-ok",
            |s: &mut RiverApp| s.chat.link_notice = None,
        )],
    ))
    .build(k, layer);
}

/// The create and join dialogs, asking what the web UI's `CreateRoomModal` and
/// `JoinWithCodeModal` ask: a name, a nickname and whether the room is private; or an invite
/// code (or link) and a nickname.
fn dialogs(chat: &Chat, k: &Kit, layer: &mut Vec<El>) {
    let Some(kind) = chat.form.open else {
        return;
    };
    if kind == DialogKind::Import {
        return super::identity::import_dialog(chat, k, layer);
    }
    let (key, title, description, submit_label, submit): (_, _, _, _, fn(&mut RiverApp)) =
        match kind {
            DialogKind::Create => (
                "create-room",
                "Create a room",
                "You own the room you create. People join it with an invitation from a member.",
                "Create room",
                |s| s.chat.submit_create(),
            ),
            DialogKind::Join if chat.form.rejoin.is_some() => (
                "join-room",
                "Choose another nickname",
                super::name_tags::NAME_TAKEN_REFUSAL,
                "Join room",
                |s| s.chat.submit_join(),
            ),
            DialogKind::Join => (
                "join-room",
                "Join a room",
                "Paste the invite code or link someone sent you.",
                "Join room",
                |s| s.chat.submit_join(),
            ),
            DialogKind::Import => unreachable!("handled above"),
        };
    let field = |key: &str,
                 label: &str,
                 placeholder: &str,
                 edit: &rune::TextEdit,
                 prose: bool,
                 get: Get| {
        let el = TextInput::new(edit)
            .label(label.to_owned())
            .placeholder(placeholder.to_owned())
            .width(None)
            .spellcheck(prose && chat.spellcheck)
            .on_edit(get)
            .on_submit(move |s: &mut RiverApp, _| submit(s))
            .build(k)
            .key(key.to_owned())
            .w_full();
        if prose {
            super::with_spellcheck_menu(el, chat)
        } else {
            el
        }
    };
    let mut body = DialogSpec::new(key, title, |s: &mut RiverApp| s.chat.close_dialog())
        .subtitle(description)
        .body_key("form")
        .width(440.0);
    match kind {
        DialogKind::Import => unreachable!("handled above"),
        DialogKind::Create => {
            body = body
                .child(field(
                    "room-name",
                    "Room name",
                    "Room name",
                    &chat.form.name,
                    true,
                    |s| &mut s.chat.form.name,
                ))
                .child(field(
                    "room-nickname",
                    "Your nickname",
                    "Your nickname in this room",
                    &chat.form.nickname,
                    false,
                    |s| &mut s.chat.form.nickname,
                ))
                .child(
                    Checkbox::new(chat.form.private)
                        .label("Private room")
                        .description("Messages and names are encrypted for members only.")
                        .on_toggle(|s: &mut RiverApp| s.chat.toggle_create_private())
                        .build(k)
                        .key("room-private"),
                );
            // The policy is inert in a private room, so the control is not offered there (the
            // web UI's create dialog).
            if !chat.form.private {
                let mut open = Checkbox::new(chat.form.anyone_can_join)
                    .label("Anyone can join (needs moderation)")
                    .on_toggle(|s: &mut RiverApp| s.chat.toggle_create_anyone_can_join());
                if chat.form.anyone_can_join {
                    open = open.description(crate::rooms::open_admission::ANYONE_CAN_JOIN_WARNING);
                }
                body = body.child(open.build(k).key("room-anyone-can-join-checkbox"));
                if chat.form.anyone_can_join {
                    body = body.child(
                        Checkbox::new(chat.form.list_in_discover)
                            .label("List in Discover")
                            .description(crate::rooms::open_admission::LIST_IN_DISCOVER_NOTE)
                            .on_toggle(|s: &mut RiverApp| s.chat.toggle_create_list_in_discover())
                            .build(k)
                            .key("room-list-in-discover-checkbox"),
                    );
                }
            }
        }
        // The room and the invitation are known: only the nickname is asked for again.
        DialogKind::Join if chat.form.rejoin.is_some() => {
            body = body.child(field(
                "join-nickname",
                "Your nickname",
                "Your nickname in this room",
                &chat.form.nickname,
                false,
                |s| &mut s.chat.form.nickname,
            ));
        }
        DialogKind::Join => {
            body = body.child(join_code_field(chat, k));
            let note = |s: String| {
                text(s)
                    .font(k.ty.ui)
                    .color(st::palette().text_secondary)
                    .wrap()
                    .w_full()
                    .key("join-note")
            };
            match &chat.form.join {
                JoinPreview::Empty => {}
                JoinPreview::Refused(why) => {
                    body = body.child(
                        text(why.clone())
                            .font(k.ty.ui)
                            .color(st::palette().danger)
                            .wrap()
                            .w_full()
                            .key("join-note"),
                    );
                }
                JoinPreview::New { room } => {
                    // An invitation carries no room name, only the owner's key.
                    let id: String = room.chars().take(8).collect();
                    body = body.child(note(format!(
                        "This invitation is for a new room, not one you have (room id {id}…). \
                         Choose the nickname you will have there."
                    )));
                }
                JoinPreview::Member { name, .. } => {
                    body = body.child(note(format!(
                        "You are already a member of “{}”. This invitation is not needed.",
                        crate::rooms::create::room_name_or_standin(name)
                    )));
                }
                JoinPreview::RoomLink {
                    name: Some(name), ..
                } => {
                    body = body.child(note(format!(
                        "“{}” is already in your list.",
                        crate::rooms::create::room_name_or_standin(name)
                    )));
                }
                JoinPreview::RoomLink { name: None, .. } if room_link_joins(chat) => {
                    let link = chat.form.code.text.trim();
                    body = body.child(note(
                        if link == super::discover::card_link(start::LOBBY_OWNER_KEY) {
                            LOBBY_JOIN_NOTE.to_owned()
                        } else if chat.form.from_discover.as_deref() == Some(link) {
                            ROOM_LINK_DISCOVER_NOTE.to_owned()
                        } else {
                            ROOM_LINK_JOIN_NOTE.to_owned()
                        },
                    ));
                }
                JoinPreview::RoomLink { name: None, .. }
                    if matches!(
                        chat.form.short_resolve,
                        Some((_, super::ShortLinkState::Resolving))
                    ) =>
                {
                    body = body.child(note(
                        "Looking up this short link. This can take a few seconds.".to_owned(),
                    ));
                }
                JoinPreview::RoomLink { name: None, .. } => {}
                JoinPreview::Have { name, .. } => {
                    body = body.child(note(format!(
                        "You already have “{}” in your list, but you are not a current member \
                         of it. This invitation is not used for it; open the room to see why. \
                         To use the invitation, leave the room first.",
                        crate::rooms::create::room_name_or_standin(name)
                    )));
                }
            }
            let link_join = room_link_joins(chat);
            if link_join {
                // Empty keeps the nickname generated from the key the join makes, as the web UI.
                body = body.child(field(
                    "join-nickname",
                    "Your nickname",
                    "Leave empty for a generated nickname",
                    &chat.form.nickname,
                    false,
                    |s| &mut s.chat.form.nickname,
                ));
            } else if !matches!(
                chat.form.join,
                JoinPreview::Member { .. }
                    | JoinPreview::Have { .. }
                    | JoinPreview::RoomLink { .. }
            ) {
                body = body.child(field(
                    "join-nickname",
                    "Your nickname",
                    "Your nickname in this room",
                    &chat.form.nickname,
                    false,
                    |s| &mut s.chat.form.nickname,
                ));
            }
            body = body.child(
                row()
                    .key("join-import-row")
                    .w_full()
                    .gap(8.0)
                    .center_y()
                    .child(
                        label(
                            "Have an identity from another device?",
                            st::SMALL,
                            st::palette().text_secondary,
                        )
                        .wrap()
                        .min_w(0.0),
                    )
                    .child(
                        Button::new("Import it")
                            .variant(ButtonVariant::Ghost)
                            .on_press(|s: &mut RiverApp| s.chat.open_import())
                            .build(k)
                            .key("join-import-id"),
                    ),
            );
        }
    }
    // A refusal the preview already shows is not said twice.
    let said = matches!(&chat.form.join, JoinPreview::Refused(why) if Some(why) == chat.form.error.as_ref());
    if let Some(error) = chat.form.error.as_ref().filter(|_| !said) {
        body = body.child(
            text(error.clone())
                .font(k.ty.ui)
                .color(st::palette().danger)
                .wrap()
                .w_full()
                .key("form-error"),
        );
    }
    let submit_text = if kind == DialogKind::Join
        && matches!(
            chat.form.join,
            JoinPreview::Member { .. }
                | JoinPreview::Have { .. }
                | JoinPreview::RoomLink { name: Some(_), .. }
        ) {
        "Open room"
    } else {
        submit_label
    };
    let submit_button = match (&chat.form.join, kind, &chat.form.short_resolve) {
        (
            JoinPreview::RoomLink { name: None, .. },
            DialogKind::Join,
            Some((_, super::ShortLinkState::Resolving)),
        ) if !room_link_joins(chat) => Button::new("Looking up\u{2026}")
            .variant(ButtonVariant::Contrast)
            .disabled(true)
            .build(k)
            .key("form-submit"),
        (
            JoinPreview::RoomLink { name: None, .. },
            DialogKind::Join,
            Some((_, super::ShortLinkState::Failed(_))),
        ) if !room_link_joins(chat) => Button::new("Try again")
            .variant(ButtonVariant::Contrast)
            .on_press(|s: &mut RiverApp| s.chat.retry_short_link())
            .build(k)
            .key("form-submit"),
        _ => Button::new(submit_text)
            .variant(ButtonVariant::Contrast)
            .on_press(move |s: &mut RiverApp| submit(s))
            .build(k)
            .key("form-submit"),
    };
    // Create with "Anyone can join" asks first, with what an unwatched open room risks.
    if kind == DialogKind::Create && chat.form.confirming_open && chat.form.anyone_can_join {
        let ask = dk::notice(
            dk::NoticeKind::Warning,
            "room-anyone-can-join-confirm",
            vec![
                label(
                    crate::rooms::open_admission::TURN_ON_CONFIRMATION,
                    st::SMALL,
                    st::palette().text,
                )
                .wrap()
                .w_full()
                .key("room-anyone-can-join-confirm-text"),
            ],
        );
        let buttons = dk::footer(
            Vec::new(),
            vec![
                dk::quiet_button(
                    k,
                    "Back",
                    "room-anyone-can-join-back",
                    |s: &mut RiverApp| s.chat.back_from_open_confirm(),
                ),
                dk::danger_button(
                    k,
                    "Create room anyone can join",
                    "room-anyone-can-join-create",
                    |s: &mut RiverApp| s.chat.confirm_create_open(),
                ),
            ],
        );
        return body
            .footer(col().w_full().gap(8.0).child(ask).child(buttons))
            .build(k, layer);
    }
    body.footer(dk::footer(
        Vec::new(),
        vec![
            dk::quiet_button(k, "Cancel", "form-cancel", |s: &mut RiverApp| {
                s.chat.close_dialog()
            }),
            submit_button,
        ],
    ))
    .build(k, layer);
}

pub(super) fn vline(p: &Palette) -> El {
    el().w(1.0).h_full().fill(p.line)
}

pub(super) fn hline(p: &Palette) -> El {
    el().w_full().h(1.0).fill(p.line)
}

pub(super) fn label(s: impl Into<String>, style: TextStyle, color: Color) -> El {
    text(s.into()).font(style).color(color)
}

/// A member's ID tag after their name (`· 6TYP`), muted, with the web UI's tooltip saying
/// what it is (freenet/river#1213); `name` is the member's own, which picks the tooltip. Never shrinks, so a long name truncates before it.
pub(super) fn id_tag(key: String, name: &str, tag: &str, p: &Palette) -> El {
    label(
        format!("{}{tag}", super::name_tags::NAME_TAG_SEPARATOR.trim_start()),
        st::SMALL,
        p.text_muted,
    )
    .key(key)
    .help(super::name_tags::tag_tooltip(name))
}

/// A control that is drawn but does nothing yet: dimmed, reported as disabled, no hover and no
/// pointer cursor, with a tooltip that says so.
pub(super) fn not_yet(e: El) -> El {
    e.disabled(true).opacity(0.45).help(NOT_YET)
}

/// A small square button holding an icon.
fn icon_button(key: &str, name: &str, glyph: &'static rune::Icon, p: &Palette) -> El {
    row()
        .key(key.to_owned())
        .role("button")
        .label(name.to_owned())
        .size(26.0, 26.0)
        .radius(6.0)
        .center()
        .child(icon(glyph, 15.0).color(p.text_muted))
}

/// "Discover rooms" beside Create room in the room list's heading, where the web UI puts it: the
/// search icon and the words in the link colour, the icon alone in a narrow window. It opens the
/// Discover dialog, which shows the example build's empty index too.
fn discover_button(narrow: bool, p: &Palette) -> El {
    let mut b = row()
        .key("discover-rooms")
        .role("button")
        .label("Discover rooms")
        .help("Discover public rooms")
        .h(26.0)
        .px(6.0)
        .gap(5.0)
        .radius(6.0)
        .center_y()
        .hover(p.surface_hover)
        .cursor(rune::Cursor::Pointer)
        .on_press(|s: &mut RiverApp| {
            s.chat.open_discover();
        })
        .child(icon(&rune_kit::glyphs::SEARCH, 13.0).color(p.accent));
    if !narrow {
        b = b.child(label("Discover rooms", st::SMALL_STRONG, p.accent));
    }
    b
}

/// A full-width outlined button, as the rails' footers use.
fn outlined(key: &str, name: &str, glyph: &'static rune::Icon, h: f32, p: &Palette) -> El {
    row()
        .key(key.to_owned())
        .role("button")
        .label(name.to_owned())
        .w_full()
        .h(h)
        .gap(8.0)
        .radius(if h > 36.0 { 12.0 } else { 8.0 })
        .center()
        .border(1.0, p.line_strong)
        .child(icon(glyph, 15.0).color(p.text_secondary))
        .child(label(name.to_owned(), st::ROOM, p.text_secondary))
}

/// The footer's quiet Do not disturb row: the moon, and the state in two words. Pressing it
/// flips the switch (see `Chat::quick_dnd`); the schedule and the rest are in Settings >
/// Notifications. A switch to assistive technology, named "Do not disturb", on when it is on
/// whatever the reason. While on the row takes the accent colour.
fn dnd_entry(chat: &Chat, p: &Palette) -> El {
    let on = chat.dnd.active();
    let shown = super::dnd::quick_label(on);
    let ink = if on { p.accent } else { p.text_secondary };
    row()
        .key("dnd")
        .role("switch")
        .checked(on)
        .label("Do not disturb")
        .help(super::dnd::quick_help(chat))
        .focusable(true)
        .w_full()
        .h(30.0)
        .px(8.0)
        .gap(8.0)
        .radius(6.0)
        .center_y()
        .child(icon(&icons::MOON, 14.0).color(ink))
        .child(label(shown, st::SMALL_STRONG, ink).key("dnd-text"))
        .hover(p.surface_hover)
        .cursor(rune::Cursor::Pointer)
        .on_press(|s: &mut RiverApp| s.chat.quick_dnd())
}

/// What the room list says after the schedule's times were left as something that is not a
/// time: one line and a Dismiss button, above the Do not disturb row.
fn dnd_notice(chat: &Chat, p: &Palette, k: &Kit) -> Option<El> {
    let text = chat.dnd.notice.as_ref()?;
    Some(
        col()
            .key("dnd-notice-block")
            .w_full()
            .px(4.0)
            .gap(4.0)
            .child(
                label(text.clone(), st::SMALL, p.warning_text)
                    .wrap()
                    .w_full()
                    .key("dnd-notice"),
            )
            .child(
                rune_kit::Button::new("Dismiss")
                    .variant(rune_kit::ButtonVariant::Ghost)
                    .on_press(|s: &mut RiverApp| s.chat.dnd.notice = None)
                    .build(k)
                    .key("dnd-notice-dismiss"),
            ),
    )
}

// The room list -------------------------------------------------------------------------------

fn rooms(chat: &Chat, logo: Option<&Pixels>, narrow: bool, p: &Palette, k: &Kit) -> El {
    let mark = match logo {
        Some(px) => el().key("logo").size(30.0, 30.0).pixels(px),
        None => el().key("logo").size(30.0, 30.0),
    };
    let brand = row()
        .key("brand")
        .h(BRAND_H)
        .px(18.0)
        .gap(10.0)
        .center_y()
        .child(mark)
        .child(label("River", st::BRAND, p.text))
        .child(spacer())
        .child(
            icon_button("settings", "Settings", &icons::GEAR, p)
                .help(format!(
                    "Settings ({})",
                    super::shortcuts::shown("Mod+,", cfg!(target_os = "macos"))
                ))
                .hover(p.surface_hover)
                .cursor(rune::Cursor::Pointer)
                .on_press(|s: &mut RiverApp| {
                    s.chat.open_settings();
                }),
        );
    let heading = row()
        .pl(18.0)
        .pr(12.0)
        .pt(14.0)
        .pb(6.0)
        .center_y()
        .child(label("Rooms", st::SECTION, p.text_muted))
        .child(spacer())
        .children(super::zoom::badge(chat))
        .child(discover_button(narrow, p))
        .child(if chat.can_change_rooms() {
            icon_button("create-room", "Create room", &icons::PLUS, p)
                .help("Create room")
                .hover(p.surface_hover)
                .cursor(rune::Cursor::Pointer)
                .on_press(|s: &mut RiverApp| s.chat.open_dialog(DialogKind::Create))
        } else {
            not_yet(icon_button("create-room", "Create room", &icons::PLUS, p))
        });
    let width = if narrow { ROOMS_NARROW_W } else { ROOMS_W };
    let mut list = col().key("room-list").gap(2.0).px(10.0).pb(10.0);
    // One Tab stop for the rooms, on the open one; Up and Down move among them without opening.
    let mut rooms = col()
        .key("room-rows")
        .role("list")
        .focus_group()
        .w_full()
        .gap(2.0);
    for room in chat.rooms() {
        // While a direct-message thread or the inbox is open, no room is the one in front.
        let selected = chat.visible_room().is_some_and(|r| r.key == room.key);
        rooms = rooms.child(room_row(room, chat.badge_of(room), selected, width, p));
    }
    list = list.child(rooms);
    list = list.children(super::dm_view::rail(chat, p));
    let enter = outlined("enter-invite", "Enter invite code", &icons::INVITE, 34.0, p);
    let mut footer = col()
        .key("rooms-footer")
        .px(12.0)
        .pt(12.0)
        .pb(14.0)
        .gap(12.0)
        .child(if chat.can_change_rooms() {
            enter
                .hover(p.surface_hover)
                .cursor(rune::Cursor::Pointer)
                .on_press(|s: &mut RiverApp| s.chat.open_dialog(DialogKind::Join))
        } else {
            not_yet(enter)
        });
    if let Some(n) = dnd_notice(chat, p, k) {
        footer = footer.child(n);
    }
    footer = footer.child(dnd_entry(chat, p));
    for w in &chat.work {
        footer = footer.child(work_row(w, p, k));
    }
    if let Some(card) = super::background::first_run_card(chat, p, k) {
        footer = footer.child(card);
    }
    if let Some(block) = super::update_view::update_block(&chat.update, chat.settings.open, p, k) {
        footer = footer.child(block);
    }
    let footer = footer.child(source_status(chat, p, k));
    let column = col()
        .key("rooms")
        .w(width)
        .h_full()
        .fill(p.rail)
        .child(brand)
        // Not a room: above their heading, and always in view.
        .children((!chat.rooms().is_empty()).then(|| {
            row()
                .w_full()
                .px(10.0)
                .child(super::overview::entry(chat, p))
        }))
        .child(heading)
        .child(
            list.scroll(ScrollSpec {
                stick_bottom: false,
            })
            .grow(1.0)
            .min_h(0.0)
            .pr(ScrollBarStyle::from_kit(k).strip())
            .scroll_bar(k),
        )
        .child(hline(p))
        .child(footer);
    row()
        .key("rooms-panel")
        .h_full()
        .child(column)
        .child(vline(p))
}

/// A room being created or joined: working, or failed with why, Try again and Dismiss.
fn work_row(w: &WorkView, p: &Palette, k: &Kit) -> El {
    let id = w.id;
    let mut r = col()
        .key(format!("work-{id}"))
        .w_full()
        .px(4.0)
        .gap(4.0)
        .child(
            label(w.what.clone(), st::SMALL, p.text_secondary)
                .wrap()
                .w_full(),
        );
    match &w.state {
        WorkState::Working => {
            r = r.child(label("Working on it…", st::SMALL, p.text_muted).key("work-status"));
        }
        // Stored; it shows here once the stored rooms are read again. Should that not happen
        // (a read that keeps failing), the row can still be put away.
        WorkState::Done { .. } => {
            r = r
                .child(
                    label(
                        "Saved. It will show in your rooms in a moment.",
                        st::SMALL,
                        p.text_muted,
                    )
                    .wrap()
                    .w_full()
                    .key("work-status"),
                )
                .child(
                    Button::new("Dismiss")
                        .variant(ButtonVariant::Ghost)
                        .on_press(move |s: &mut RiverApp| s.chat.dismiss_work(id))
                        .build(k)
                        .key(format!("work-dismiss-{id}")),
                );
        }
        WorkState::Failed { why, .. } | WorkState::NameTaken { why, .. } => {
            r = r.child(
                text(why.clone())
                    .font(st::SMALL)
                    .color(st::palette().danger)
                    .wrap()
                    .w_full()
                    .key("work-why"),
            );
            let mut choices = row().gap(8.0);
            if matches!(w.state, WorkState::NameTaken { .. }) {
                choices = choices.child(
                    Button::new("Choose another nickname")
                        .variant(ButtonVariant::Ghost)
                        .on_press(move |s: &mut RiverApp| s.chat.ask_join_name(id))
                        .build(k)
                        .key(format!("work-rename-{id}")),
                );
            }
            if matches!(w.state, WorkState::Failed { retry: true, .. }) {
                choices = choices.child(
                    Button::new("Try again")
                        .variant(ButtonVariant::Ghost)
                        .on_press(move |s: &mut RiverApp| s.chat.retry_work(id))
                        .build(k)
                        .key(format!("work-retry-{id}")),
                );
            }
            r = r.child(
                choices.child(
                    Button::new("Dismiss")
                        .variant(ButtonVariant::Ghost)
                        .on_press(move |s: &mut RiverApp| s.chat.dismiss_work(id))
                        .build(k)
                        .key(format!("work-dismiss-{id}")),
                ),
            );
        }
    }
    r
}

/// How the connection to Freenet is shown: the dot, the words, their colour and the tooltip.
pub(super) struct Pill {
    pub dot: rune::Color,
    pub text: String,
    pub color: rune::Color,
    pub tip: String,
}

/// The web UI's connection pill (`ConnectionStatusIndicator`): a green dot and "Connected", an
/// amber dot and "Connecting...", a red dot and "Disconnected" in the error colour. The app
/// has no per-attempt error report to explain, so the tooltip says what the state means.
pub(super) fn connection_pill(source: Source, remote: bool, p: &Palette) -> Pill {
    // The node's address is never shown here: it is in Settings, Connection, and in the node
    // status. A node on another computer says so in one word.
    let named = |plain: &str| {
        if remote {
            format!("{plain} (remote)")
        } else {
            plain.to_owned()
        }
    };
    match source {
        Source::Example => Pill {
            dot: p.text_muted,
            text: "Example rooms, not connected to Freenet".into(),
            color: p.text_muted,
            tip: "These are example rooms. River is not connected to Freenet.".into(),
        },
        Source::Node(LinkStatus::Loading) => Pill {
            dot: p.warning,
            text: named("Connecting..."),
            color: p.text_muted,
            tip: "Showing your stored rooms while River catches up with Freenet.".into(),
        },
        Source::Node(LinkStatus::Live) => Pill {
            dot: p.success,
            text: named("Connected"),
            color: p.text_muted,
            tip: "Connected to Freenet.".into(),
        },
        Source::Node(LinkStatus::Reconnecting) => Pill {
            dot: p.error,
            text: named("Disconnected"),
            color: p.danger,
            tip: "Connection to Freenet lost. The rooms shown are as last seen. River is reconnecting."
                .into(),
        },
    }
}

/// Where the rooms come from, at the foot of the room list, and for rooms from the node the
/// connection's state, as the web UI's connection pill shows it.
fn source_status(chat: &Chat, p: &Palette, k: &Kit) -> El {
    let pill = connection_pill(chat.source, !chat.node.choice.address.is_loopback(), p);
    let pill_row = row()
        .key("connection-pill")
        .gap(8.0)
        .center_y()
        .grow(1.0)
        .min_w(0.0)
        .help(format!("{} Press for node status.", pill.tip))
        .role("button")
        // The state is in the name, so a screen reader announces it without the status dialog.
        .label(format!("Node status: {}", pill.text))
        .focusable(true)
        .py(6.0)
        .cursor(rune::Cursor::Pointer)
        .on_press(|s: &mut RiverApp| s.chat.status.open())
        // Space presses a focused control; Enter does too, as on a button.
        .on_key(|s: &mut RiverApp, ev, _| {
            let enter = ev.key == rune::Key::Enter;
            if enter {
                s.chat.status.open();
            }
            enter
        })
        .child(
            el().key("connection-dot")
                .size(7.0, 7.0)
                .radius(3.5)
                .fill(pill.dot),
        )
        .child(
            label(pill.text.clone(), st::SMALL_STRONG, pill.color)
                .key("connection-label")
                .wrap()
                .grow(1.0)
                .min_w(0.0),
        );
    // One row whatever the state, so nothing below it moves when the connection changes. While
    // connected the row is only the status: the node's address and "Change node" are in
    // Settings, Connection. Otherwise, which is when a person needs to change the node, a quiet
    // "Change node" link sits at the end of the same row.
    let connected = matches!(chat.source, Source::Node(LinkStatus::Live));
    let mut status_row = row()
        .key("connection-row")
        .w_full()
        .gap(8.0)
        .center_y()
        .child(pill_row);
    if !connected {
        status_row = status_row.child(super::node_ui::change_link(p));
    }
    let mut status = col()
        .key("source-status")
        .px(4.0)
        .gap(4.0)
        .child(status_row);
    if matches!(chat.source, Source::Node(_)) {
        for banner in super::node_ui::banners(&chat.node, false, p) {
            status = status.child(banner);
        }
    }
    let issues = &chat.issues;
    let mut notes: Vec<(&str, String)> = Vec::new();
    if issues.update_required {
        notes.push((
            "update-required",
            "A newer version of River is out. Update this app to send messages and to create \
             or join rooms. Until then it only shows your rooms. Download the new version \
             from freenet.org/river."
                .into(),
        ));
    }
    if !issues.not_updated.is_empty() {
        notes.push((
            "not-updated",
            format!(
                "Couldn't apply the latest from Freenet to: {}. Showing an older copy.",
                issues.not_updated.join(", ")
            ),
        ));
    }
    if !issues.not_following.is_empty() {
        notes.push((
            "not-following",
            format!(
                "Not getting new messages yet for: {}. River keeps trying.",
                issues.not_following.join(", ")
            ),
        ));
    }
    match issues.unreadable {
        0 => {}
        1 => notes.push((
            "unreadable",
            "One of your rooms couldn't be read on this computer.".into(),
        )),
        n => notes.push((
            "unreadable",
            format!("{n} of your rooms couldn't be read on this computer."),
        )),
    }
    for (key, note) in notes {
        status = status.child(
            label(note, st::SMALL, p.text_secondary)
                .key(key)
                .wrap()
                .w_full(),
        );
    }
    if issues.update_required {
        status = status.child(
            Button::new("Get the new version")
                .variant(ButtonVariant::Contrast)
                .on_press_tx(|_: &mut RiverApp, tx: &mut rune::Tx| {
                    let _ = tx.open_url(crate::rooms::generation::DOWNLOAD_URL);
                })
                .build(k)
                .key("get-new-version"),
        );
    }
    status
}

/// A room's unread count as a pill: filled in the accent when the room's mode notifies for
/// any of the messages, else quiet: the count in the secondary text colour inside an outline in
/// the strong line colour, as the web UI draws it (freenet/river#1254). An outline, not a fill, so it shows on the rail, a hovered
/// row and a highlighted switcher row in both themes.
pub(super) fn unread_badge(badge: super::RoomBadge, p: &Palette) -> El {
    let pill = el()
        .key("unread")
        .h(18.0)
        .min_w(20.0)
        .px(6.0)
        .radius(9.0)
        .center();
    if badge.alerts {
        pill.fill(p.accent_soft)
            .child(label(badge.count.to_string(), st::BADGE, p.accent))
    } else {
        pill.border(1.0, p.line_strong).child(label(
            badge.count.to_string(),
            st::BADGE,
            p.text_secondary,
        ))
    }
}

/// About how many characters of 12 point text fit in a room row's second line.
fn preview_chars(row_width: f32, badge: bool) -> usize {
    let text_w = row_width - 40.0 - if badge { 30.0 } else { 0.0 };
    (text_w / 6.4).max(8.0) as usize
}

/// A row in the room list: keyboard focusable, Enter or Space opens the room, and Shift+F10 or the
/// Menu key open its menu, as a right-click does.
fn room_row(room: &Room, badge: super::RoomBadge, selected: bool, width: f32, p: &Palette) -> El {
    let key = room.key.clone();
    let menu_key = room.key.clone();
    let unread = badge.count > 0 && !selected;
    let strong = unread || selected;
    let preview = room.last_message().map_or_else(
        || "No messages yet".into(),
        |m| {
            model::preview(
                &format!("{}: {}", room.shown_name(m.author), m.text),
                preview_chars(width, unread),
            )
        },
    );
    let mut name = row().gap(6.0).center_y().min_w(0.0).child(
        label(
            room.name.clone(),
            if strong { st::ROOM_STRONG } else { st::ROOM },
            if strong { p.text } else { p.text_secondary },
        )
        .truncate()
        .shrink(),
    );
    if room.private {
        name = name.child(
            icon(&icons::LOCK, 13.0)
                .color(p.text_muted)
                .label("Private"),
        );
    }
    let mut r = row()
        .key(format!("room-{}", room.key))
        .role("button")
        .label(room.name.clone())
        .w_full()
        .h(50.0)
        .px(10.0)
        .gap(8.0)
        .center_y()
        .radius(8.0)
        .cursor(rune::Cursor::Pointer)
        .focusable(true)
        .focus_selected(selected)
        // A press must not focus the row (rune focuses a focusable element on press): focus ends
        // where it does for a click on any other list row, i.e. dropped. A keyboard activation
        // keeps the row focused.
        .keeps_text_selection()
        .on_press_tx(move |s: &mut RiverApp, tx: &mut rune::Tx| {
            s.dismiss_popup_menu(tx);
            s.chat.select(&key);
            if !tx.focus_visible() {
                tx.blur();
            }
        })
        .on_secondary_press(
            move |s: &mut RiverApp, press: rune::PointerPress, tx: &mut rune::Tx| {
                s.dismiss_popup_menu(tx);
                s.chat.open_room_menu(&menu_key, press)
            },
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(3.0)
                .child(name)
                .child(label(preview, st::SMALL, p.text_muted).truncate()),
        );
    if unread {
        r = r.child(unread_badge(badge, p));
    }
    if selected {
        r.fill(p.surface)
    } else {
        r.hover(p.row_hover)
    }
}

/// What the empty room list says, by where the rooms come from.
pub(super) fn no_rooms_hint(chat: &Chat) -> &'static str {
    match chat.source {
        Source::Example => "Create a room, or enter an invite code to join one.",
        // River has moved to a newer delegate or room contract: this build writes nothing.
        Source::Node(_) if chat.issues.update_required => {
            "A newer version of River is out. Update this app to create or join rooms: download \
             it from freenet.org/river."
        }
        // Checking River's version before setting up its storage on a node River never ran on.
        Source::Node(_) if chat.issues.setting_up => "Setting up River's storage on this computer…",
        // The node has no chat delegate under the key this build carries, though River
        // registered it: the node refused or lost it.
        Source::Node(_) if chat.issues.store_missing => {
            "River couldn't set up its storage on this computer's Freenet, so it can't show or \
             save rooms. Restart Freenet and then this app. If it keeps happening, update this \
             app."
        }
        Source::Node(_) if chat.looking_for_rooms() => {
            "After an update this can take a minute or two."
        }
        Source::Node(_) if chat.issues.older_rooms == OlderRooms::Failed => {
            "River couldn't bring over all your rooms from an earlier version. The room list says \
             why, and what helps."
        }
        Source::Node(_) if chat.issues.unreadable > 0 => {
            "You have rooms saved on this computer, but River couldn't read them."
        }
        Source::Node(_) => {
            "Rooms you create or join in River in your browser, on this computer, show up here \
             too."
        }
    }
}

/// Whether this is someone with no rooms who can join one now: the node has River's storage, and
/// the user's rooms were read and carried over from earlier versions. Until they were, joining a
/// room the user is already in would give them a second identity there.
fn can_start(chat: &Chat) -> bool {
    let i = &chat.issues;
    chat.can_change_rooms()
        && !i.update_required
        && !i.setting_up
        && !i.store_missing
        && !chat.looking_for_rooms()
        && !rooms_missing(chat)
}

/// Whether the user has rooms that could not be read or carried over.
fn rooms_missing(chat: &Chat) -> bool {
    chat.issues.unreadable > 0 || chat.issues.older_rooms == OlderRooms::Failed
}

/// The main pane with no rooms. Once one can be joined it offers the web UI's ways in
/// (`river_discover::start`), River Lobby first; before that, and when something is wrong, it
/// says what.
fn no_rooms(chat: &Chat, p: &Palette, k: &Kit) -> El {
    let start = can_start(chat);
    let i = &chat.issues;
    let title = if start {
        start::TITLE
    } else if i.update_required || i.setting_up || i.store_missing {
        "No rooms yet"
    } else if chat.looking_for_rooms() {
        "Looking for your rooms"
    } else if rooms_missing(chat) {
        "Some of your rooms are missing"
    } else {
        "No rooms yet"
    };
    // Centred, and clear of the pane's edges in the smallest window.
    let para = |text: &'static str, key: &'static str| {
        label(text, st::BODY, p.text_secondary)
            .align(rune::Align::Center)
            .key(key)
            .wrap()
            .max_w(460.0)
    };
    let mut c = col()
        .key("no-rooms")
        .grow(1.0)
        .h_full()
        .px(24.0)
        .center()
        .gap(10.0)
        .child(label(title, st::TITLE, p.text).key("no-rooms-title"));
    if start {
        c = c.child(para(start::WHAT_RIVER_IS, "no-rooms-what")).child(
            // The button and its caption, as one.
            col()
                .gap(4.0)
                .center()
                .pt(10.0)
                .pb(6.0)
                .child(
                    Button::new(start::LOBBY_BUTTON)
                        .variant(ButtonVariant::Contrast)
                        .control_size(ControlSize::ExtraLarge)
                        .on_press(|s: &mut RiverApp| s.chat.discover_choose(start::LOBBY_OWNER_KEY))
                        .build(k)
                        .key("no-rooms-lobby")
                        .w(START_W),
                )
                .child(label(start::LOBBY_NOTE, st::SMALL, p.text_muted)),
        );
    }
    // As the web UI's empty room list offers it: a public room is one way to start.
    // Not while the rooms are looked for: the one picked could be one of them.
    if !chat.looking_for_rooms() {
        c = c.child(
            row()
                .key("no-rooms-discover")
                .role("button")
                .label(start::BROWSE_BUTTON)
                .w(START_W)
                .h(34.0)
                .gap(8.0)
                .radius(8.0)
                .center()
                .border(1.0, p.line_strong)
                .hover(p.surface_hover)
                .cursor(rune::Cursor::Pointer)
                .on_press(|s: &mut RiverApp| {
                    s.chat.open_discover();
                })
                .child(icon(&rune_kit::glyphs::SEARCH, 14.0).color(p.accent))
                .child(label(start::BROWSE_BUTTON, st::ROOM, p.accent)),
        );
    }
    if start {
        let ink = p.accent;
        c = c
            .child(
                // A link, in a link's colour: it leaves River.
                Button::new(start::OFFICIAL_LINK)
                    .variant(ButtonVariant::Ghost)
                    .label_with(move |font, _| text(start::OFFICIAL_LINK).font(font).color(ink))
                    .on_press_tx(|_: &mut RiverApp, tx: &mut rune::Tx| {
                        let _ = tx.open_url(start::INVITE_FORM_URL);
                    })
                    .build(k)
                    .key("no-rooms-official"),
            )
            .child(
                row()
                    .gap(4.0)
                    .child(dk::quiet_button(
                        k,
                        start::CREATE_LINK,
                        "no-rooms-create",
                        |s| s.chat.open_dialog(DialogKind::Create),
                    ))
                    .child(dk::quiet_button(
                        k,
                        start::CODE_LINK,
                        "no-rooms-code",
                        |s| s.chat.open_dialog(DialogKind::Join),
                    )),
            );
    }
    c.child(para(no_rooms_hint(chat), "no-rooms-hint"))
}

// Members -------------------------------------------------------------------------------------

fn members(chat: &Chat, room: &Room, overlay: bool, p: &Palette, k: &Kit) -> El {
    // The web UI's order: you first, then the invite tree from the owner down with deputies
    // under who appointed them, narrowed by the search box (see `member_list`).
    let (rows, member_keys, rows_rev) = chat.member_rows_cached();
    let searching = chat.member_search.open;
    let query = if searching {
        chat.member_search.query.text.as_str()
    } else {
        ""
    };
    let dark = st::is_dark();
    let mut list = col().key("member-list");
    // Newcomers waiting for a sponsor, at the top, for a viewer who can sponsor them; kept while
    // the member search is open, as the web UI keeps it.
    if let Some(prompt) = super::newcomer_sponsor::prompt(room, p) {
        list = list.child(prompt);
    }
    if rows.is_empty() {
        if searching && !query.trim().is_empty() {
            list = list.px(8.0).pt(8.0).child(
                label("No matching members", st::SMALL, p.text_muted)
                    .key("member-search-empty")
                    .px(8.0)
                    .py(6.0),
            );
        }
    } else {
        let count = rows.len();
        let room_key = room.key.clone();
        let rows_for_build = rows;
        let inner = col()
            .key("member-rows")
            .w_full()
            .gap(2.0)
            .pl(8.0)
            .pt(8.0)
            .growth(GrowthSpec::default())
            .instant_changes()
            .virtual_rows(
                count,
                40.0,
                move |_s: &RiverApp, i: usize| Cow::Owned(member_keys[i].clone()),
                move |s: &RiverApp, i: usize| {
                    build_member_row(&s.chat, &room_key, &rows_for_build, i, dark)
                },
            )
            .virtual_rows_version(rows_rev);
        list = list.child(inner);
    }
    let mut header = row()
        .h(HEADER_H)
        .pl(16.0)
        .pr(10.0)
        .gap(8.0)
        .center_y()
        .child(label("Members", st::HEADER_SMALL, p.text))
        .child(label(
            room.members.len().to_string(),
            st::SMALL,
            p.text_muted,
        ))
        .child(spacer())
        .child(
            icon_button(
                "member-search-toggle",
                if searching {
                    "Close member search"
                } else {
                    "Search members"
                },
                &rune_kit::glyphs::SEARCH,
                p,
            )
            .expanded(searching)
            .fill(if searching {
                p.surface_hover
            } else {
                Color::TRANSPARENT
            })
            .hover(p.surface_hover)
            .cursor(rune::Cursor::Pointer)
            .on_press(|s: &mut RiverApp| s.chat.toggle_member_search()),
        );
    if overlay {
        // Over the conversation the panel covers the header's toggle, so it closes itself.
        header = header.child(
            icon_button(
                "close-members",
                "Close members",
                &rune_kit::glyphs::CLOSE,
                p,
            )
            .hover(p.surface_hover)
            .cursor(rune::Cursor::Pointer)
            .on_press(|s: &mut RiverApp| s.chat.toggle_members(true)),
        );
    }
    let invite = outlined("invite", "Invite someone", &icons::INVITE, 38.0, p);
    let mut footer = col().key("members-footer").padding(12.0).gap(8.0);
    // A newcomer's invitation would never be accepted by the room, so the button is dimmed and
    // says when it will work (the web UI's disabled Invite someone).
    let newcomer = room.newcomer_cannot_invite;
    footer = footer.child(if newcomer {
        invite
            .disabled(true)
            .opacity(0.45)
            .help(INVITE_AFTER_SPONSOR)
    } else if chat.can_change_rooms() {
        invite
            .hover(p.surface_hover)
            .cursor(rune::Cursor::Pointer)
            .on_press(|s: &mut RiverApp| s.chat.invite())
    } else {
        not_yet(invite)
    });
    if newcomer {
        footer = footer.child(
            label(INVITE_AFTER_SPONSOR, st::SMALL, p.text_muted)
                .key("invite-newcomer-hint")
                .wrap()
                .w_full(),
        );
    }
    match chat.open_invite() {
        None => {}
        Some(InviteState::Making) => {
            footer = footer.child(
                label("Making an invitation…", st::SMALL, p.text_muted).key("invite-status"),
            );
        }
        Some(InviteState::Copied(link)) => {
            let link = link.clone();
            footer = footer
                .child(
                    label(
                        "Invite link copied. Send it only to the person you're inviting: anyone \
                         who has it can join as them.",
                        st::SMALL,
                        p.text_secondary,
                    )
                    .wrap()
                    .w_full()
                    .key("invite-status"),
                )
                .child(
                    label(link.clone(), st::SMALL, p.text_muted)
                        .truncate()
                        .w_full()
                        .key("invite-link"),
                )
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .child(
                            Button::new("Copy link")
                                .variant(ButtonVariant::Ghost)
                                .on_press_tx({
                                    let link = link.clone();
                                    move |_: &mut RiverApp, tx: &mut rune::Tx| tx.copy(link.clone())
                                })
                                .build(k)
                                .key("invite-copy"),
                        )
                        .child(
                            Button::new("Copy message")
                                .variant(ButtonVariant::Ghost)
                                .on_press_tx(|s: &mut RiverApp, tx: &mut rune::Tx| {
                                    if let Some(message) = s.chat.invite_message() {
                                        tx.copy(message);
                                    }
                                })
                                .build(k)
                                .key("invite-copy-message"),
                        ),
                );
        }
        Some(InviteState::Failed(why)) => {
            footer = footer.child(
                text(why.clone())
                    .font(st::SMALL)
                    .color(st::palette().danger)
                    .wrap()
                    .w_full()
                    .key("invite-status"),
            );
        }
    }
    row().key("members-panel").h_full().child(vline(p)).child(
        col()
            .key("members")
            .w(MEMBERS_W)
            .h_full()
            .fill(p.rail)
            .child(header)
            .child(hline(p))
            .children(member_search_box(chat, p, k))
            .child(
                list.scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .grow(1.0)
                .min_h(0.0)
                .pr(ScrollBarStyle::from_kit(k).strip())
                .scroll_bar(k),
            )
            .child(footer),
    )
}

/// The members box under the header, while open: the field and a button that clears it.
fn member_search_box(chat: &Chat, p: &Palette, k: &Kit) -> Option<El> {
    let s = &chat.member_search;
    if !s.open {
        return None;
    }
    let input = TextInput::new(&s.query)
        .placeholder("Search members")
        .width(None)
        .on_edit(|s: &mut RiverApp| &mut s.chat.member_search.query)
        .on_key(|s: &mut RiverApp, ev, _| ev.key == rune::Key::Escape && s.chat.escape())
        .build(k)
        .key("member-search-input")
        .grow(1.0)
        .min_w(0.0);
    let mut line = row().w_full().gap(6.0).center_y().child(input);
    if !s.query.text.is_empty() {
        line = line.child(
            icon_button(
                "member-search-clear",
                "Clear member search",
                &rune_kit::glyphs::CLOSE,
                p,
            )
            .hover(p.surface_hover)
            .cursor(rune::Cursor::Pointer)
            .on_press(|s: &mut RiverApp| s.chat.clear_member_query()),
        );
    }
    Some(
        col()
            .key("member-search")
            .role("search")
            .label("Search members")
            .w_full()
            .px(8.0)
            .py(8.0)
            .child(line),
    )
}

fn build_member_row(chat: &Chat, room_key: &str, rows: &[usize], index: usize, dark: bool) -> El {
    // Scroll-only remounts skip `view()`, so restore the window's theme before reading `palette()`.
    st::set_dark(dark);
    let p = st::palette();
    let Some(room) = chat.rooms().iter().find(|r| r.key == room_key) else {
        return el();
    };
    let Some(&member_idx) = rows.get(index) else {
        return el();
    };
    let Some(m) = room.members.get(member_idx) else {
        return el();
    };
    let imitations = chat.imitations();
    let imitated = imitations.get(room, m.id);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    dark.hash(&mut h);
    room.key.hash(&mut h);
    room.me.hash(&mut h);
    m.id.hash(&mut h);
    m.full_id.hash(&mut h);
    m.uid.hash(&mut h);
    m.nickname.hash(&mut h);
    m.tag.hash(&mut h);
    (m.role as u8).hash(&mut h);
    m.deputy_tooltip().hash(&mut h);
    imitated.as_ref().map(|i| i.text).hash(&mut h);
    format!("{:?}", room.newcomer(m.full_id)).hash(&mut h);
    let hue = chat.avatar_hue(&room.key, m.full_id);
    hue.hash(&mut h);
    rune::memo(format!("member-{}", m.id), h.finish(), || {
        member_row_body(room, m, hue, &imitations, &p)
    })
}

fn member_row_body(room: &Room, m: &Member, hue: u16, imitations: &Imitations, p: &Palette) -> El {
    let uid = m.full_id;
    let imitated = imitations.get(room, m.id);
    let mut r = row()
        .h(40.0)
        .w_full()
        .px(8.0)
        .gap(10.0)
        .radius(8.0)
        .center_y()
        .role("button")
        // A screen reader reads the row's label, not its children, so the warning is in it.
        .label(match &imitated {
            Some(i) => format!("Member info: {}, {}", m.shown_name(), i.label()),
            None => format!("Member info: {}", m.shown_name()),
        })
        .focusable(true)
        .cursor(rune::Cursor::Pointer)
        .on_press(move |s: &mut RiverApp| s.chat.open_member_full(uid))
        .hover(p.surface)
        .child(avatar(Some(m), hue, 28.0))
        .child(
            label(m.nickname.clone(), st::BODY, p.text_secondary)
                .truncate()
                .shrink(),
        );
    // The member-ID tag when another member's name looks the same (freenet/river#1213).
    if let Some(t) = &m.tag {
        r = r.child(id_tag(format!("member-id-tag-{}", m.id), &m.nickname, t, p));
    }
    // A newcomer's NEW marker, which sponsors them for a viewer who can (freenet/river#1222).
    if let Some(mark) = super::newcomer_sponsor::marker(room, m.full_id, "member", p) {
        r = r.child(mark);
    }
    // The web UI shows every member whose name is nothing but symbols as "Unnamed", the same
    // for each; the Member ID in their dialog is what tells them apart, so it is offered here.
    if m.nickname == visual_fold::UNNAMED {
        r = r.help(format!("Member ID {}", m.uid));
    }
    // The web UI's `member-list-impersonation-warning`: the warning sign straight after the
    // name, before the other marks, its tooltip the full sentence.
    if let Some(i) = imitated {
        r = r.child(
            label("\u{26a0}".to_owned(), st::BODY, p.warning_text)
                .key(format!("member-impersonation-{}", m.id))
                .label(i.text)
                .help(i.text),
        );
    }
    if m.id == room.me {
        r = r.child(label("you", st::SMALL, p.text_muted));
    }
    if m.role == Role::Owner {
        r = r.child(
            icon(&icons::CROWN, 14.0)
                .color(p.text_muted)
                .label("Owner")
                .help("Room owner"),
        );
    } else if let Some(tooltip) = m.deputy_tooltip() {
        // The web UI's member-list shield: an icon after the name, the tooltip saying who
        // appointed them and whether they can ban you.
        r = r.child(
            icon(&icons::SHIELD, 14.0)
                .color(p.text_muted)
                .key(format!("member-deputy-{}", m.id))
                .label(tooltip.clone())
                .help(tooltip),
        );
    }
    r
}
