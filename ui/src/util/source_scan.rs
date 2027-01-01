use std::path::{Path, PathBuf};

/// Every `.rs` file under `dir`, recursively.
pub(crate) fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).expect("readable source dir") {
        let path = entry.expect("readable dir entry").path();
        if path.is_dir() {
            out.extend(rust_files(&path));
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    out
}

/// Production source with comments stripped, cut at the test module so a
/// needle appearing only in a test cannot satisfy the pin. Splits on
/// `mod tests`, not `#[cfg(test)]`, because attributes also decorate non-test
/// items. A `mod tests` line inside a comment or string is not the test module,
/// so it cannot end the scan early, and stripping comments means a
/// commented-out block cannot count as production code (freenet/river#716).
pub(crate) fn production_only(src: &str) -> String {
    let kinds = crate::util::lex(src);
    let end = src
        .match_indices("\nmod tests")
        .find(|&(i, _)| kinds[i + 1] == crate::util::Lexeme::Code)
        .map_or(src.len(), |(i, _)| i);
    crate::util::strip_comments(&src[..end])
}

/// Every use of a component's own signal inside a `defer(..)` in `src` that
/// panics if the component has gone by then, as `name.method(`. A component's
/// own signals are found by how this file declares them: `let x = use_signal`
/// or `x: Signal<..>`. A handler's `call` counts too, unless the closure first
/// checks that its owner is there (`mounted()`, or `take_mobile`, which finds
/// nothing then). Only the closure's own text is seen, not a function it calls.
pub(crate) fn panicking_deferred_uses(src: &str) -> Vec<String> {
    let words: Vec<String> = production_only(src)
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let src = words.join(" ").replace(" .", ".");
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let last_word = |s: &str| s.rsplit(|c| !is_word(c)).next().unwrap_or("").to_owned();

    let mut signals = std::collections::BTreeSet::new();
    for needle in ["= use_signal(", "= dioxus::prelude::use_signal("] {
        for (i, _) in src.match_indices(needle) {
            if let Some((_, binding)) = src[..i].rsplit_once("let ") {
                let name = binding.trim_start_matches("mut ");
                signals.insert(name.split(|c| !is_word(c)).next().unwrap().to_owned());
            }
        }
    }
    for needle in [": Signal<", ": &mut Signal<", ": &Signal<"] {
        for (i, _) in src.match_indices(needle) {
            signals.insert(last_word(&src[..i]));
        }
    }

    let kinds = crate::util::lex(&src);
    let mut found = Vec::new();
    for (start, open) in src.match_indices("defer(") {
        let start = start + open.len();
        let mut depth = 1;
        let end = src[start..]
            .char_indices()
            .find(|&(i, c)| {
                if kinds[start + i] == crate::util::Lexeme::Code {
                    depth += i32::from(c == '(') - i32::from(c == ')');
                }
                depth == 0
            })
            .map_or(src.len(), |(i, _)| start + i);
        let body = &src[start..end];
        if let Some(i) = body.find(".call(") {
            if !body[..i].contains("mounted()") && !body[..i].contains("take_mobile(") {
                found.push(format!("{}.call(", last_word(&body[..i])));
            }
        }
        for method in [
            ".set(",
            ".peek(",
            ".read(",
            ".write(",
            ".with(",
            ".with_mut(",
        ] {
            for (i, _) in body.match_indices(method) {
                let name = last_word(&body[..i]);
                if signals.contains(&name) {
                    found.push(format!("{name}{method}"));
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::{panicking_deferred_uses, production_only, rust_files};

    /// A component can unmount between queuing a write and its running: a
    /// viewed public room replaces the conversation and the member list, and a
    /// dialog closes. Its signals are then gone, and `set`, `peek` and the
    /// rest panic, which ends the release build. Use `try_peek` and
    /// `crate::util::try_set` (dioxus-signal-safety.md).
    #[test]
    fn deferred_uses_of_a_components_own_signals_are_fallible() {
        // Mounted for as long as the app, by `App` or `RoomList`.
        const NEVER_UNMOUNTED: [&str; 3] = [
            "room_list.rs",
            "room_list/create_room_modal.rs",
            "room_list/join_with_code_modal.rs",
        ];
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/components");
        let mut bad = Vec::new();
        let mut exempt = 0;
        for file in rust_files(&dir) {
            let name = file.strip_prefix(&dir).unwrap().display().to_string();
            let uses = panicking_deferred_uses(&std::fs::read_to_string(&file).unwrap());
            if NEVER_UNMOUNTED.contains(&name.as_str()) {
                assert!(!uses.is_empty(), "{name} no longer needs its exemption");
                exempt += 1;
            } else {
                bad.extend(uses.into_iter().map(|u| format!("{name}: {u}")));
            }
        }
        assert_eq!(exempt, NEVER_UNMOUNTED.len());
        assert!(bad.is_empty(), "panics if unmounted: {bad:#?}");
    }

    #[test]
    fn panicking_deferred_uses_are_found() {
        let found = |body: &str| {
            panicking_deferred_uses(&format!(
                "fn a(shown: Signal<bool>) {{ let mut open: Signal<u8> = use_signal(|| 0);\n{body}\n}}\n"
            ))
        };
        assert_eq!(found("defer(move || open.set(1));"), ["open.set("]);
        assert_eq!(
            found("defer(move || { if *shown\n    .peek() { f(\")\"); open.set(1); } });"),
            ["open.set(", "shown.peek("]
        );
        assert_eq!(found("defer(move || on_pick.call(1));"), ["on_pick.call("]);
        assert!(found("defer(move || if mounted() { on_pick.call(1) });").is_empty());
        assert!(found("open.set(1);").is_empty(), "not deferred");
        assert!(
            found("defer(move || { f(); }); open.set(1);").is_empty(),
            "after it"
        );
        assert!(found("defer(move || { try_set(open, 1); *GLOBAL.peek() });").is_empty());
    }

    /// freenet/river#716: only a real `mod tests` item ends production code.
    #[test]
    fn production_only_ignores_mod_tests_in_comments_and_strings() {
        let src = "fn a() {}\n/*\nmod tests {\n    fn old() {}\n}\n*/\nfn b() {}\nconst S: &str = \"\nmod tests\";\nfn c() {}\nmod tests {\n    fn d() {}\n}\n";
        let prod = production_only(src);
        assert!(prod.ends_with("fn c() {}"), "{prod}");
        assert!(!prod.contains("fn d()"), "{prod}");
        assert!(
            !prod.contains("fn old()"),
            "commented-out code is not production: {prod}"
        );
        assert_eq!(production_only("fn a() {}\n"), "fn a() {}\n");
    }
}
