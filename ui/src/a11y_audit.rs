//! Static accessibility audit for RSX `button { ... }` elements in `ui/src/`.
//!
//! Guards freenet/river#1165: every icon-only, symbol-only (e.g. `"✕"` / U+2715),
//! or empty `<button>` must have an explicit `aria-label` or `aria-labelledby`
//! so screen readers do not announce raw Unicode symbol codes or unnamed buttons.
//!
//! Uses a zero-dependency lexer/scanner (rather than adding `syn` to the root
//! workspace) to avoid `Cargo.lock` churn that can re-key contract/delegate WASM.

use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokenKind {
    Ident(String),
    Str { value: String, raw: bool },
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Colon,
    Comma,
    FatArrow,
    Other(char),
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    line: usize,
}

#[derive(Debug, Clone)]
struct ButtonViolation {
    file: String,
    line: usize,
    reason: String,
}

fn lex_raw_string(bytes: &[u8], start: usize, line: &mut usize) -> Option<(String, usize)> {
    let mut j = start;
    let mut hashes = 0usize;
    while j < bytes.len() && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if j >= bytes.len() || bytes[j] != b'"' {
        return None;
    }
    j += 1;
    let content_start = j;
    while j < bytes.len() {
        if bytes[j] == b'\n' {
            *line += 1;
        }
        if bytes[j] == b'"' {
            let mut k = j + 1;
            let mut matched = 0usize;
            while matched < hashes && k < bytes.len() && bytes[k] == b'#' {
                matched += 1;
                k += 1;
            }
            if matched == hashes {
                let s = String::from_utf8_lossy(&bytes[content_start..j]).into_owned();
                return Some((s, k));
            }
        }
        j += 1;
    }
    let s = String::from_utf8_lossy(&bytes[content_start..]).into_owned();
    Some((s, bytes.len()))
}

fn lex_quoted_string(bytes: &[u8], quote_idx: usize, line: &mut usize) -> (String, usize) {
    let mut i = quote_idx + 1;
    let start = i;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'\n' {
                *line += 1;
            }
            i += 2;
            continue;
        }
        if bytes[i] == b'\n' {
            *line += 1;
        }
        if bytes[i] == b'"' {
            let s = String::from_utf8_lossy(&bytes[start..i]).into_owned();
            return (s, i + 1);
        }
        i += 1;
    }
    let s = String::from_utf8_lossy(&bytes[start..]).into_owned();
    (s, bytes.len())
}

fn lex_char_literal(src: &str, bytes: &[u8], quote_idx: usize) -> Option<usize> {
    let mut j = quote_idx + 1;
    if j >= bytes.len() {
        return None;
    }
    if bytes[j] == b'\\' {
        j += 2;
        while j < bytes.len() && bytes[j] != b'\'' && bytes[j] != b'\n' {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == b'\'' {
            return Some(j + 1);
        }
        return None;
    }
    if let Some(ch) = src[j..].chars().next() {
        let next = j + ch.len_utf8();
        if next < bytes.len() && bytes[next] == b'\'' {
            return Some(next + 1);
        }
    }
    None
}

fn lex(src: &str) -> Vec<Token> {
    let bytes = src.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let mut line = 1usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if (b == b'b' || b == b'c') && i + 1 < bytes.len() && bytes[i + 1] == b'r' {
            let tok_line = line;
            let mut probe_line = line;
            if let Some((value, next)) = lex_raw_string(bytes, i + 2, &mut probe_line) {
                line = probe_line;
                tokens.push(Token {
                    kind: TokenKind::Str { value, raw: true },
                    line: tok_line,
                });
                i = next;
                continue;
            }
        }
        if (b == b'b' || b == b'c') && i + 1 < bytes.len() && bytes[i + 1] == b'"' {
            let tok_line = line;
            let (value, next) = lex_quoted_string(bytes, i + 1, &mut line);
            tokens.push(Token {
                kind: TokenKind::Str { value, raw: false },
                line: tok_line,
            });
            i = next;
            continue;
        }
        if b == b'b' && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
            if let Some(next) = lex_char_literal(src, bytes, i + 1) {
                tokens.push(Token {
                    kind: TokenKind::Other('\''),
                    line,
                });
                i = next;
                continue;
            }
        }
        if b == b'r' {
            let tok_line = line;
            let mut probe_line = line;
            if let Some((value, next)) = lex_raw_string(bytes, i + 1, &mut probe_line) {
                line = probe_line;
                tokens.push(Token {
                    kind: TokenKind::Str { value, raw: true },
                    line: tok_line,
                });
                i = next;
                continue;
            }
        }
        if b == b'"' {
            let tok_line = line;
            let (value, next) = lex_quoted_string(bytes, i, &mut line);
            tokens.push(Token {
                kind: TokenKind::Str { value, raw: false },
                line: tok_line,
            });
            i = next;
            continue;
        }
        if b == b'\'' {
            if let Some(next) = lex_char_literal(src, bytes, i) {
                tokens.push(Token {
                    kind: TokenKind::Other('\''),
                    line,
                });
                i = next;
                continue;
            }
        }
        if b == b'r'
            && i + 2 < bytes.len()
            && bytes[i + 1] == b'#'
            && (bytes[i + 2].is_ascii_alphabetic() || bytes[i + 2] == b'_')
        {
            let start = i;
            i += 2;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Ident(String::from_utf8_lossy(&bytes[start..i]).into_owned()),
                line,
            });
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Ident(String::from_utf8_lossy(&bytes[start..i]).into_owned()),
                line,
            });
            continue;
        }
        if b == b'=' && i + 1 < bytes.len() && bytes[i + 1] == b'>' {
            tokens.push(Token {
                kind: TokenKind::FatArrow,
                line,
            });
            i += 2;
            continue;
        }
        let kind = match b {
            b'{' => TokenKind::LBrace,
            b'}' => TokenKind::RBrace,
            b'(' => TokenKind::LParen,
            b')' => TokenKind::RParen,
            b'[' => TokenKind::LBracket,
            b']' => TokenKind::RBracket,
            b':' => TokenKind::Colon,
            b',' => TokenKind::Comma,
            _ => TokenKind::Other(b as char),
        };
        tokens.push(Token { kind, line });
        i += 1;
    }

    tokens
}

fn find_matching_brace(tokens: &[Token], open_idx: usize) -> Option<usize> {
    if !matches!(
        tokens.get(open_idx).map(|t| &t.kind),
        Some(TokenKind::LBrace)
    ) {
        return None;
    }
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(open_idx) {
        match tok.kind {
            TokenKind::LBrace => depth += 1,
            TokenKind::RBrace => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn find_matching_paren(tokens: &[Token], open_idx: usize) -> Option<usize> {
    if !matches!(
        tokens.get(open_idx).map(|t| &t.kind),
        Some(TokenKind::LParen)
    ) {
        return None;
    }
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(open_idx) {
        match tok.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn find_matching_bracket(tokens: &[Token], open_idx: usize) -> Option<usize> {
    if !matches!(
        tokens.get(open_idx).map(|t| &t.kind),
        Some(TokenKind::LBracket)
    ) {
        return None;
    }
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(open_idx) {
        match tok.kind {
            TokenKind::LBracket => depth += 1,
            TokenKind::RBracket => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn unescape_rust_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('u') if chars.peek() == Some(&'{') => {
                chars.next();
                let mut hex = String::new();
                for h in chars.by_ref() {
                    if h == '}' {
                        break;
                    }
                    if h != '_' {
                        hex.push(h);
                    }
                }
                if let Some(decoded) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                    out.push(decoded);
                }
            }
            Some('x') => {
                let mut hex = String::with_capacity(2);
                if let Some(h1) = chars.next() {
                    hex.push(h1);
                }
                if let Some(h2) = chars.next() {
                    hex.push(h2);
                }
                if let Some(decoded) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                    out.push(decoded);
                }
            }
            Some('0') => out.push('\0'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('\\') => out.push('\\'),
            Some('"') => out.push('"'),
            Some('\'') => out.push('\''),
            Some('\n') => {
                while matches!(chars.peek(), Some(' ' | '\t' | '\r' | '\n')) {
                    chars.next();
                }
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

fn decode_str(value: &str, raw: bool) -> String {
    if raw {
        value.to_string()
    } else {
        unescape_rust_string(value)
    }
}

fn string_has_accessible_text(value: &str, raw: bool) -> bool {
    let decoded = decode_str(value, raw);
    let mut chars = decoded.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '{' {
            if chars.peek() == Some(&'{') {
                chars.next();
                continue;
            }
            let mut inner = String::new();
            for ch in chars.by_ref() {
                if ch == '}' {
                    break;
                }
                inner.push(ch);
            }
            if inner.chars().any(|ch| ch.is_alphanumeric()) {
                return true;
            }
            continue;
        }
        if c == '}' && chars.peek() == Some(&'}') {
            chars.next();
            continue;
        }
        if c.is_alphanumeric() {
            return true;
        }
    }
    false
}

fn is_aria_name_attr(kind: &TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Str { value, .. } if value == "aria-label" || value == "aria-labelledby"
    ) || matches!(
        kind,
        TokenKind::Ident(s) if s == "aria_label" || s == "aria_labelledby"
    )
}

fn is_aria_labelledby_attr(kind: &TokenKind) -> bool {
    matches!(kind, TokenKind::Str { value, .. } if value == "aria-labelledby")
        || matches!(kind, TokenKind::Ident(s) if s == "aria_labelledby")
}

fn is_aria_hidden_attr(kind: &TokenKind) -> bool {
    matches!(kind, TokenKind::Str { value, .. } if value == "aria-hidden")
        || matches!(kind, TokenKind::Ident(s) if s == "aria_hidden")
}

fn skip_attribute_value(body: &[Token], val_start: usize) -> usize {
    let mut i = val_start;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    while i < body.len() {
        if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 && i > val_start {
            // Next attribute without comma: `key: val next_key: ...`
            let is_next_attr = matches!(&body[i].kind, TokenKind::Ident(_) | TokenKind::Str { .. })
                && i + 1 < body.len()
                && matches!(body[i + 1].kind, TokenKind::Colon)
                && !matches!(body.get(i + 2).map(|t| &t.kind), Some(TokenKind::Colon));
            if is_next_attr {
                return i;
            }
            // Comma-less child RSX element after a simple value:
            // e.g. `"aria-label": None Icon { icon: FaXmark }`
            let prev = &body[i - 1].kind;
            let prev_is_expr_prefix = matches!(
                prev,
                TokenKind::Colon
                    | TokenKind::Other(
                        '.' | '=' | '+' | '-' | '&' | '|' | '!' | '<' | '>' | '*' | '/' | '%' | '^'
                    )
            ) || matches!(
                prev,
                TokenKind::Ident(kw)
                    if matches!(
                        kw.as_str(),
                        "if" | "else" | "match" | "return" | "in" | "for" | "while" | "let" | "as"
                    )
            );
            if !prev_is_expr_prefix
                && matches!(
                    &body[i].kind,
                    TokenKind::Ident(id)
                        if !matches!(
                            id.as_str(),
                            "else" | "if" | "match" | "loop" | "unsafe" | "async" | "move"
                        )
                )
                && i + 1 < body.len()
                && matches!(body[i + 1].kind, TokenKind::LBrace)
            {
                return i;
            }
        }
        match &body[i].kind {
            TokenKind::LBrace => brace_depth += 1,
            TokenKind::RBrace => {
                if brace_depth == 0 {
                    return i;
                }
                brace_depth -= 1;
                if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 {
                    // Comma-less block attribute like `onclick: move |_| { close(); } span { "Save" }`.
                    let next = body.get(i + 1).map(|t| &t.kind);
                    let continues_expr = matches!(
                        next,
                        Some(
                            TokenKind::Comma
                                | TokenKind::Other('.' | ';' | '+' | '-' | '&' | '|' | '=')
                                | TokenKind::RParen
                                | TokenKind::RBracket
                                | TokenKind::RBrace
                        )
                    ) || matches!(next, Some(TokenKind::Ident(kw)) if kw == "else");
                    if !continues_expr {
                        return i + 1;
                    }
                }
            }
            TokenKind::LParen => paren_depth += 1,
            TokenKind::RParen => paren_depth = paren_depth.saturating_sub(1),
            TokenKind::LBracket => bracket_depth += 1,
            TokenKind::RBracket => bracket_depth = bracket_depth.saturating_sub(1),
            TokenKind::Comma if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 => {
                return i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    i
}

fn unwrap_grouped(mut expr: &[Token]) -> &[Token] {
    loop {
        if expr.len() >= 2
            && matches!(expr[0].kind, TokenKind::LParen)
            && find_matching_paren(expr, 0) == Some(expr.len() - 1)
        {
            expr = &expr[1..expr.len() - 1];
            continue;
        }
        if expr.len() >= 2
            && matches!(expr[0].kind, TokenKind::LBrace)
            && find_matching_brace(expr, 0) == Some(expr.len() - 1)
        {
            expr = &expr[1..expr.len() - 1];
            continue;
        }
        return expr;
    }
}

fn tail_expression(expr: &[Token]) -> &[Token] {
    let mut bd = 0usize;
    let mut pd = 0usize;
    let mut kd = 0usize;
    let mut last_semi = None;
    for (idx, tok) in expr.iter().enumerate() {
        match tok.kind {
            TokenKind::LBrace => bd += 1,
            TokenKind::RBrace => bd = bd.saturating_sub(1),
            TokenKind::LParen => pd += 1,
            TokenKind::RParen => pd = pd.saturating_sub(1),
            TokenKind::LBracket => kd += 1,
            TokenKind::RBracket => kd = kd.saturating_sub(1),
            TokenKind::Other(';') if bd == 0 && pd == 0 && kd == 0 => last_semi = Some(idx),
            _ => {}
        }
    }
    match last_semi {
        Some(idx) => &expr[idx + 1..],
        None => expr,
    }
}

fn is_known_empty_or_none_expr(expr: &[Token]) -> bool {
    let expr = unwrap_grouped(expr);
    if expr.is_empty() {
        return true;
    }
    if expr
        .iter()
        .any(|t| matches!(&t.kind, TokenKind::Ident(id) if id == "None"))
        && expr.iter().all(|t| {
            matches!(
                &t.kind,
                TokenKind::Ident(_) | TokenKind::Colon | TokenKind::Other('<' | '>' | '&' | '\'')
            )
        })
    {
        return true;
    }
    if expr.len() >= 5
        && matches!(&expr[0].kind, TokenKind::Ident(ty) if ty == "String" || ty == "VNode")
        && matches!(expr[1].kind, TokenKind::Colon)
        && matches!(expr[2].kind, TokenKind::Colon)
        && matches!(&expr[3].kind, TokenKind::Ident(m) if m == "new" || m == "empty")
        && matches!(expr[4].kind, TokenKind::LParen)
        && find_matching_paren(expr, 4) == Some(expr.len() - 1)
    {
        return true;
    }
    // `String::from("")` / `String::from("✕")`
    if expr.len() >= 7
        && matches!(&expr[0].kind, TokenKind::Ident(ty) if ty == "String")
        && matches!(expr[1].kind, TokenKind::Colon)
        && matches!(expr[2].kind, TokenKind::Colon)
        && matches!(&expr[3].kind, TokenKind::Ident(m) if m == "from")
        && matches!(expr[4].kind, TokenKind::LParen)
        && find_matching_paren(expr, 4) == Some(expr.len() - 1)
    {
        if let TokenKind::Str { value, raw } = &expr[5].kind {
            if !string_has_accessible_text(value, *raw) {
                return true;
            }
        }
    }
    if expr.len() >= 4 {
        if let TokenKind::Str { value, raw } = &expr[0].kind {
            if matches!(expr[1].kind, TokenKind::Other('.'))
                && matches!(
                    &expr[2].kind,
                    TokenKind::Ident(m)
                        if matches!(m.as_str(), "to_string" | "into" | "to_owned" | "as_str")
                )
                && matches!(expr[3].kind, TokenKind::LParen)
                && find_matching_paren(expr, 3) == Some(expr.len() - 1)
                && !string_has_accessible_text(value, *raw)
            {
                return true;
            }
        }
    }
    false
}

fn find_if_body_brace(tokens: &[Token], if_idx: usize) -> Option<usize> {
    let is_if_let = matches!(
        tokens.get(if_idx + 1).map(|t| &t.kind),
        Some(TokenKind::Ident(kw)) if kw == "let"
    );
    let mut j = if_idx + 1;
    let mut seen_eq = !is_if_let;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    while j < tokens.len() {
        match tokens[j].kind {
            TokenKind::LParen => paren_depth += 1,
            TokenKind::RParen => paren_depth = paren_depth.saturating_sub(1),
            TokenKind::LBracket => bracket_depth += 1,
            TokenKind::RBracket => bracket_depth = bracket_depth.saturating_sub(1),
            TokenKind::Other('=')
                if !seen_eq && paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 =>
            {
                if matches!(
                    tokens.get(j + 1).map(|t| &t.kind),
                    Some(TokenKind::Other('='))
                ) {
                    j += 2;
                    continue;
                }
                seen_eq = true;
            }
            TokenKind::LBrace if paren_depth == 0 && bracket_depth == 0 => {
                if seen_eq && brace_depth == 0 {
                    return Some(j);
                }
                brace_depth += 1;
            }
            TokenKind::RBrace if paren_depth == 0 && bracket_depth == 0 => {
                brace_depth = brace_depth.saturating_sub(1);
            }
            _ => {}
        }
        j += 1;
    }
    None
}

fn eval_if_chain_with<F>(tokens: &[Token], start: usize, mut eval_branch: F) -> (bool, usize)
where
    F: FnMut(&[Token]) -> bool,
{
    let mut i = start;
    let mut all_ok = true;
    let mut has_else = false;

    loop {
        let Some(open) = find_if_body_brace(tokens, i) else {
            return (false, tokens.len());
        };
        let Some(close) = find_matching_brace(tokens, open) else {
            return (false, tokens.len());
        };
        if !eval_branch(&tokens[open + 1..close]) {
            all_ok = false;
        }
        i = close + 1;

        if matches!(tokens.get(i).map(|t| &t.kind), Some(TokenKind::Ident(kw)) if kw == "else") {
            if matches!(tokens.get(i + 1).map(|t| &t.kind), Some(TokenKind::Ident(kw)) if kw == "if")
            {
                i += 1;
                continue;
            }
            let Some(else_close) = find_matching_brace(tokens, i + 1) else {
                return (false, tokens.len());
            };
            if !eval_branch(&tokens[i + 2..else_close]) {
                all_ok = false;
            }
            has_else = true;
            i = else_close + 1;
            break;
        }
        break;
    }

    (all_ok && has_else, i)
}

fn scan_match_arm_body(arms: &[Token], body_start: usize) -> Option<(usize, usize)> {
    if matches!(
        arms.get(body_start).map(|t| &t.kind),
        Some(TokenKind::LBrace)
    ) {
        let close = find_matching_brace(arms, body_start)?;
        let mut next = close + 1;
        if matches!(arms.get(next).map(|t| &t.kind), Some(TokenKind::Comma)) {
            next += 1;
        }
        return Some((close + 1, next));
    }
    if let Some((_, close)) = match_rsx_macro(arms, body_start) {
        let mut next = close + 1;
        if matches!(arms.get(next).map(|t| &t.kind), Some(TokenKind::Comma)) {
            next += 1;
        }
        return Some((close + 1, next));
    }
    if matches!(arms.get(body_start).map(|t| &t.kind), Some(TokenKind::Ident(kw)) if kw == "if") {
        let (_, end) = eval_if_chain_with(arms, body_start, |_| true);
        let mut next = end;
        if matches!(arms.get(next).map(|t| &t.kind), Some(TokenKind::Comma)) {
            next += 1;
        }
        return Some((end, next));
    }
    if matches!(arms.get(body_start).map(|t| &t.kind), Some(TokenKind::Ident(kw)) if kw == "match")
    {
        let (_, end) = eval_match_expr_with(arms, body_start, |_| true);
        let mut next = end;
        if matches!(arms.get(next).map(|t| &t.kind), Some(TokenKind::Comma)) {
            next += 1;
        }
        return Some((end, next));
    }
    if body_start + 1 < arms.len()
        && matches!(arms[body_start].kind, TokenKind::Ident(_))
        && matches!(arms[body_start + 1].kind, TokenKind::LBrace)
    {
        let close = find_matching_brace(arms, body_start + 1)?;
        let mut next = close + 1;
        if matches!(arms.get(next).map(|t| &t.kind), Some(TokenKind::Comma)) {
            next += 1;
        }
        return Some((close + 1, next));
    }
    let mut m = body_start;
    let mut bd = 0usize;
    let mut pd = 0usize;
    let mut kd = 0usize;
    while m < arms.len() {
        match arms[m].kind {
            TokenKind::LBrace => bd += 1,
            TokenKind::RBrace => bd = bd.saturating_sub(1),
            TokenKind::LParen => pd += 1,
            TokenKind::RParen => pd = pd.saturating_sub(1),
            TokenKind::LBracket => kd += 1,
            TokenKind::RBracket => kd = kd.saturating_sub(1),
            TokenKind::Comma if bd == 0 && pd == 0 && kd == 0 => break,
            _ => {}
        }
        m += 1;
    }
    let next = if m < arms.len() { m + 1 } else { m };
    Some((m, next))
}

fn eval_match_expr_with<F>(tokens: &[Token], start: usize, mut eval_arm: F) -> (bool, usize)
where
    F: FnMut(&[Token]) -> bool,
{
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut j = start + 1;
    while j < tokens.len() {
        match tokens[j].kind {
            TokenKind::LParen => paren_depth += 1,
            TokenKind::RParen => paren_depth = paren_depth.saturating_sub(1),
            TokenKind::LBracket => bracket_depth += 1,
            TokenKind::RBracket => bracket_depth = bracket_depth.saturating_sub(1),
            TokenKind::LBrace if paren_depth == 0 && bracket_depth == 0 => break,
            _ => {}
        }
        j += 1;
    }
    let Some(close) = find_matching_brace(tokens, j) else {
        return (false, tokens.len());
    };
    let arms = &tokens[j + 1..close];
    let mut k = 0usize;
    let mut arm_count = 0usize;
    let mut all_ok = true;

    while k < arms.len() {
        let mut bd = 0usize;
        let mut pd = 0usize;
        let mut kd = 0usize;
        let mut arrow = None;
        while k < arms.len() {
            match arms[k].kind {
                TokenKind::LBrace => bd += 1,
                TokenKind::RBrace => bd = bd.saturating_sub(1),
                TokenKind::LParen => pd += 1,
                TokenKind::RParen => pd = pd.saturating_sub(1),
                TokenKind::LBracket => kd += 1,
                TokenKind::RBracket => kd = kd.saturating_sub(1),
                TokenKind::FatArrow if bd == 0 && pd == 0 && kd == 0 => {
                    arrow = Some(k);
                    break;
                }
                _ => {}
            }
            k += 1;
        }
        let Some(arrow_idx) = arrow else {
            break;
        };
        let body_start = arrow_idx + 1;
        let Some((body_end, next_k)) = scan_match_arm_body(arms, body_start) else {
            return (false, close + 1);
        };
        arm_count += 1;
        if !eval_arm(&arms[body_start..body_end]) {
            all_ok = false;
        }
        k = next_k;
    }

    (arm_count > 0 && all_ok, close + 1)
}

fn aria_name_value_is_valid(val: &[Token], is_labelledby: bool) -> bool {
    let val = if matches!(val.last().map(|t| &t.kind), Some(TokenKind::Comma)) {
        &val[..val.len() - 1]
    } else {
        val
    };
    let val = unwrap_grouped(val);
    let tail = tail_expression(val);
    if tail.len() != val.len() {
        return aria_name_value_is_valid(tail, is_labelledby);
    }
    if val.is_empty() || is_known_empty_or_none_expr(val) {
        return false;
    }
    if val.len() == 1 {
        if let TokenKind::Str { value, raw } = &val[0].kind {
            return if is_labelledby {
                !decode_str(value, *raw).trim().is_empty()
            } else {
                string_has_accessible_text(value, *raw)
            };
        }
    }
    let some_idx = match val {
        [Token {
            kind: TokenKind::Ident(s),
            ..
        }, Token {
            kind: TokenKind::LParen,
            ..
        }, ..]
            if s == "Some" =>
        {
            Some(0)
        }
        _ => {
            if val.len() >= 5
                && matches!(&val[0].kind, TokenKind::Ident(o) if o == "Option")
                && matches!(val[1].kind, TokenKind::Colon)
                && matches!(val[2].kind, TokenKind::Colon)
                && matches!(&val[3].kind, TokenKind::Ident(s) if s == "Some")
                && matches!(val[4].kind, TokenKind::LParen)
            {
                Some(3)
            } else {
                None
            }
        }
    };
    if let Some(idx) = some_idx {
        if find_matching_paren(val, idx + 1) == Some(val.len() - 1) {
            return aria_name_value_is_valid(&val[idx + 2..val.len() - 1], is_labelledby);
        }
    }
    if matches!(&val[0].kind, TokenKind::Ident(kw) if kw == "if") {
        let (ok, end) = eval_if_chain_with(val, 0, |branch| {
            aria_name_value_is_valid(branch, is_labelledby)
        });
        return ok && end == val.len();
    }
    if matches!(&val[0].kind, TokenKind::Ident(kw) if kw == "match") {
        let (ok, end) =
            eval_match_expr_with(val, 0, |arm| aria_name_value_is_valid(arm, is_labelledby));
        return ok && end == val.len();
    }
    // Top-level `.then_some(...)` / `.then(...)` produces `Option` (which can be
    // `None`) unless immediately followed at top-level depth by `.unwrap_or(...)` /
    // `.unwrap_or_else(...)` where both the `Some` payload and the fallback argument
    // are themselves valid accessible names. Scanning only at top-level depth avoids
    // rejecting valid `format!("Close{}", cond.then_some(" (unsaved)").unwrap_or(""))`
    // and avoids being fooled by a nested `.unwrap_or(...)` inside `.then_some(...)`.
    let mut top_level_then: Option<usize> = None;
    let mut top_level_unwrap: Option<usize> = None;
    let mut paren_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    for (idx, tok) in val.iter().enumerate() {
        match &tok.kind {
            TokenKind::LParen => paren_depth += 1,
            TokenKind::RParen => paren_depth = paren_depth.saturating_sub(1),
            TokenKind::LBrace => brace_depth += 1,
            TokenKind::RBrace => brace_depth = brace_depth.saturating_sub(1),
            TokenKind::LBracket => bracket_depth += 1,
            TokenKind::RBracket => bracket_depth = bracket_depth.saturating_sub(1),
            TokenKind::Ident(m)
                if paren_depth == 0
                    && brace_depth == 0
                    && bracket_depth == 0
                    && idx > 0
                    && matches!(val[idx - 1].kind, TokenKind::Other('.')) =>
            {
                if m == "then_some" || m == "then" {
                    top_level_then = Some(idx);
                } else if m == "unwrap_or" || m == "unwrap_or_else" {
                    top_level_unwrap = Some(idx);
                }
            }
            _ => {}
        }
    }
    if let Some(tp) = top_level_then {
        let Some(up) = top_level_unwrap else {
            return false;
        };
        let open_tp = tp + 1;
        if open_tp >= val.len() || !matches!(val[open_tp].kind, TokenKind::LParen) {
            return false;
        }
        let Some(close_tp) = find_matching_paren(val, open_tp) else {
            return false;
        };
        // Require `.unwrap_or`/`.unwrap_or_else` to directly chain after `then_some(...)`/`then(...)`
        // (rejecting nested `.unwrap_or(...)`, intermediate `.map(...)`, or trailing `.then_some(...)`).
        if up != close_tp + 2 || !matches!(val[close_tp + 1].kind, TokenKind::Other('.')) {
            return false;
        }
        let open_up = up + 1;
        if open_up >= val.len() || !matches!(val[open_up].kind, TokenKind::LParen) {
            return false;
        }
        let Some(close_up) = find_matching_paren(val, open_up) else {
            return false;
        };
        if close_up + 1 != val.len() {
            return false;
        }
        let validate_call_arg = |open: usize, close: usize| -> bool {
            let mut inner = &val[open + 1..close];
            // Strip optional `move` and closure parameter list `|| expr` / `|...| expr`.
            if inner
                .first()
                .is_some_and(|t| matches!(&t.kind, TokenKind::Ident(k) if k == "move"))
            {
                inner = &inner[1..];
            }
            if inner
                .first()
                .is_some_and(|t| matches!(t.kind, TokenKind::Other('|')))
            {
                if let Some(second_bar) = inner[1..]
                    .iter()
                    .position(|t| matches!(t.kind, TokenKind::Other('|')))
                {
                    inner = &inner[second_bar + 2..];
                }
            }
            aria_name_value_is_valid(inner, is_labelledby)
        };
        return validate_call_arg(open_tp, close_tp) && validate_call_arg(open_up, close_up);
    }
    if val.len() >= 4
        && matches!(&val[0].kind, TokenKind::Ident(f) if f == "format")
        && matches!(val[1].kind, TokenKind::Other('!'))
        && matches!(val[2].kind, TokenKind::LParen)
        && find_matching_paren(val, 2) == Some(val.len() - 1)
    {
        if let TokenKind::Str { value, raw } = &val[3].kind {
            let single_arg =
                val.len() == 5 || (val.len() == 6 && matches!(val[4].kind, TokenKind::Comma));
            if single_arg {
                return if is_labelledby {
                    !decode_str(value, *raw).trim().is_empty()
                } else {
                    string_has_accessible_text(value, *raw)
                };
            }
            // Reject multi-arg `format!("{}", "")` where every argument is a non-text string literal.
            let args = &val[4..val.len() - 1];
            let all_literal_args = args
                .iter()
                .all(|t| matches!(t.kind, TokenKind::Comma | TokenKind::Str { .. }));
            if all_literal_args {
                let any_text_arg = args.iter().any(|t| {
                    matches!(&t.kind, TokenKind::Str { value: v, raw: r } if string_has_accessible_text(v, *r))
                });
                let fmt_has_static_word =
                    decode_str(value, *raw)
                        .split('{')
                        .enumerate()
                        .any(|(idx, part)| {
                            let outside = if idx == 0 {
                                part
                            } else {
                                part.split_once('}').map_or("", |(_, rest)| rest)
                            };
                            outside.chars().any(|c| c.is_alphanumeric())
                        });
                return fmt_has_static_word || any_text_arg;
            }
        }
    }
    val.iter().any(|t| match &t.kind {
        TokenKind::Str { value, raw } => {
            if is_labelledby {
                !decode_str(value, *raw).trim().is_empty()
            } else {
                string_has_accessible_text(value, *raw)
            }
        }
        TokenKind::Ident(id) => id != "None",
        _ => false,
    })
}

fn has_direct_aria_name(body: &[Token]) -> bool {
    let mut i = 0;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    while i < body.len() {
        match &body[i].kind {
            TokenKind::LBrace => brace_depth += 1,
            TokenKind::RBrace => brace_depth = brace_depth.saturating_sub(1),
            TokenKind::LParen => paren_depth += 1,
            TokenKind::RParen => paren_depth = paren_depth.saturating_sub(1),
            TokenKind::LBracket => bracket_depth += 1,
            TokenKind::RBracket => bracket_depth = bracket_depth.saturating_sub(1),
            kind if brace_depth == 0
                && paren_depth == 0
                && bracket_depth == 0
                && is_aria_name_attr(kind)
                && i + 2 < body.len()
                && matches!(body[i + 1].kind, TokenKind::Colon) =>
            {
                let next = skip_attribute_value(body, i + 2);
                if aria_name_value_is_valid(&body[i + 2..next], is_aria_labelledby_attr(kind)) {
                    return true;
                }
                i = next;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

fn has_img_alt(body: &[Token]) -> bool {
    let mut i = 0;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    while i < body.len() {
        match &body[i].kind {
            TokenKind::LBrace => brace_depth += 1,
            TokenKind::RBrace => brace_depth = brace_depth.saturating_sub(1),
            TokenKind::LParen => paren_depth += 1,
            TokenKind::RParen => paren_depth = paren_depth.saturating_sub(1),
            TokenKind::LBracket => bracket_depth += 1,
            TokenKind::RBracket => bracket_depth = bracket_depth.saturating_sub(1),
            TokenKind::Ident(s)
                if brace_depth == 0
                    && paren_depth == 0
                    && bracket_depth == 0
                    && s == "alt"
                    && i + 2 < body.len()
                    && matches!(body[i + 1].kind, TokenKind::Colon) =>
            {
                let next = skip_attribute_value(body, i + 2);
                if aria_name_value_is_valid(&body[i + 2..next], false) {
                    return true;
                }
                i = next;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

fn is_unconditionally_true_hidden_val(val: &[Token]) -> bool {
    let val = if matches!(val.last().map(|t| &t.kind), Some(TokenKind::Comma)) {
        &val[..val.len() - 1]
    } else {
        val
    };
    let val = unwrap_grouped(val);
    if val.len() == 1 {
        return matches!(&val[0].kind, TokenKind::Str { value, .. } if value == "true")
            || matches!(&val[0].kind, TokenKind::Ident(v) if v == "true");
    }
    if val.len() >= 3
        && matches!(&val[0].kind, TokenKind::Ident(s) if s == "Some")
        && find_matching_paren(val, 1) == Some(val.len() - 1)
    {
        return is_unconditionally_true_hidden_val(&val[2..val.len() - 1]);
    }
    false
}

fn is_aria_hidden(body: &[Token]) -> bool {
    let mut i = 0;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    while i < body.len() {
        match &body[i].kind {
            TokenKind::LBrace => brace_depth += 1,
            TokenKind::RBrace => brace_depth = brace_depth.saturating_sub(1),
            TokenKind::LParen => paren_depth += 1,
            TokenKind::RParen => paren_depth = paren_depth.saturating_sub(1),
            TokenKind::LBracket => bracket_depth += 1,
            TokenKind::RBracket => bracket_depth = bracket_depth.saturating_sub(1),
            kind if brace_depth == 0
                && paren_depth == 0
                && bracket_depth == 0
                && is_aria_hidden_attr(kind)
                && i + 2 < body.len()
                && matches!(body[i + 1].kind, TokenKind::Colon) =>
            {
                let next = skip_attribute_value(body, i + 2);
                if is_unconditionally_true_hidden_val(&body[i + 2..next]) {
                    return true;
                }
                i = next;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

fn is_icon_helper_call(expr: &[Token]) -> bool {
    let Some(lparen) = expr
        .iter()
        .position(|t| matches!(t.kind, TokenKind::LParen))
    else {
        return false;
    };
    if lparen == 0 {
        return false;
    }
    let prefix = &expr[..lparen];
    if !prefix.iter().all(|t| {
        matches!(
            t.kind,
            TokenKind::Ident(_) | TokenKind::Colon | TokenKind::Other('.')
        )
    }) {
        return false;
    }
    if let TokenKind::Ident(fn_name) = &prefix[lparen - 1].kind {
        let lower = fn_name.to_ascii_lowercase();
        return lower.contains("icon") || lower.contains("logo") || lower.contains("svg");
    }
    false
}

fn eval_rust_value_expr(expr: &[Token]) -> bool {
    let expr = unwrap_grouped(expr);
    if expr.is_empty() {
        return false;
    }
    let tail = tail_expression(expr);
    if tail.len() != expr.len() {
        return eval_rust_value_expr(tail);
    }
    if is_known_empty_or_none_expr(expr) {
        return false;
    }
    if let Some((body_start, close)) = match_rsx_macro(expr, 0) {
        if close == expr.len() - 1 {
            return element_has_accessible_child_text(&expr[body_start..close]);
        }
    }
    if matches!(&expr[0].kind, TokenKind::Ident(kw) if kw == "if") {
        let (ok, end) = eval_if_chain_with(expr, 0, eval_rust_value_expr);
        return ok && end == expr.len();
    }
    if matches!(&expr[0].kind, TokenKind::Ident(kw) if kw == "match") {
        let (ok, end) = eval_match_expr_with(expr, 0, eval_rust_value_expr);
        return ok && end == expr.len();
    }
    if expr.iter().any(|t| {
        matches!(&t.kind, TokenKind::Ident(m) if matches!(m.as_str(), "iter" | "into_iter" | "map" | "filter_map"))
    }) && expr
        .iter()
        .any(|t| matches!(&t.kind, TokenKind::Ident(id) if id == "rsx"))
    {
        return false;
    }
    if expr.len() == 1 {
        if let TokenKind::Str { value, raw } = &expr[0].kind {
            return string_has_accessible_text(value, *raw);
        }
    }
    if is_icon_helper_call(expr) {
        return false;
    }
    // Direct RSX child element (bare `span { ... }` or path-qualified `dioxus_free_icons::Icon { ... }`):
    if let Some(brace_pos) = expr
        .iter()
        .position(|t| matches!(t.kind, TokenKind::LBrace))
    {
        if brace_pos >= 1
            && find_matching_brace(expr, brace_pos) == Some(expr.len() - 1)
            && expr[..brace_pos]
                .iter()
                .all(|t| matches!(t.kind, TokenKind::Ident(_) | TokenKind::Colon))
        {
            if let TokenKind::Ident(tag) = &expr[brace_pos - 1].kind {
                if tag == "Icon" {
                    return false;
                }
                let child_body = &expr[brace_pos + 1..expr.len() - 1];
                if is_aria_hidden(child_body) {
                    return false;
                }
                if tag == "img" && has_img_alt(child_body) {
                    return true;
                }
                return element_has_accessible_child_text(child_body);
            }
        }
    }
    expr.iter().any(|t| matches!(t.kind, TokenKind::Ident(_)))
        || expr
            .iter()
            .any(|t| matches!(&t.kind, TokenKind::Str { value, raw } if string_has_accessible_text(value, *raw)))
}

fn find_for_body_brace(tokens: &[Token], for_idx: usize) -> Option<usize> {
    let mut j = for_idx + 1;
    let mut seen_in = false;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    while j < tokens.len() {
        match &tokens[j].kind {
            TokenKind::LParen => paren_depth += 1,
            TokenKind::RParen => paren_depth = paren_depth.saturating_sub(1),
            TokenKind::LBracket => bracket_depth += 1,
            TokenKind::RBracket => bracket_depth = bracket_depth.saturating_sub(1),
            TokenKind::Ident(kw)
                if !seen_in
                    && kw == "in"
                    && paren_depth == 0
                    && bracket_depth == 0
                    && brace_depth == 0 =>
            {
                seen_in = true;
            }
            TokenKind::LBrace if paren_depth == 0 && bracket_depth == 0 => {
                if seen_in && brace_depth == 0 {
                    return Some(j);
                }
                brace_depth += 1;
            }
            TokenKind::RBrace if paren_depth == 0 && bracket_depth == 0 => {
                brace_depth = brace_depth.saturating_sub(1);
            }
            _ => {}
        }
        j += 1;
    }
    None
}

fn element_has_accessible_child_text(body: &[Token]) -> bool {
    let mut i = 0;
    while i < body.len() {
        let is_attr = matches!(&body[i].kind, TokenKind::Ident(_) | TokenKind::Str { .. })
            && i + 1 < body.len()
            && matches!(body[i + 1].kind, TokenKind::Colon)
            && !matches!(body.get(i + 2).map(|t| &t.kind), Some(TokenKind::Colon));
        if is_attr {
            i = skip_attribute_value(body, i + 2);
            continue;
        }
        if let TokenKind::Str { value, raw } = &body[i].kind {
            if string_has_accessible_text(value, *raw) {
                return true;
            }
            i += 1;
            continue;
        }
        if let TokenKind::Ident(kw) = &body[i].kind {
            if kw == "if" {
                let (ok, next) = eval_if_chain_with(body, i, element_has_accessible_child_text);
                if ok {
                    return true;
                }
                i = next;
                continue;
            }
            if kw == "match" {
                let (ok, next) = eval_match_expr_with(body, i, eval_rust_value_expr);
                if ok {
                    return true;
                }
                i = next;
                continue;
            }
            if kw == "for" {
                if let Some(open) = find_for_body_brace(body, i) {
                    if let Some(close) = find_matching_brace(body, open) {
                        i = close + 1;
                        continue;
                    }
                }
            }
        }
        if let TokenKind::Ident(tag) = &body[i].kind {
            if i + 1 < body.len() && matches!(body[i + 1].kind, TokenKind::LBrace) {
                if let Some(close) = find_matching_brace(body, i + 1) {
                    // `Icon { icon: FaXmark, ... }` renders an SVG without text.
                    if tag != "Icon" {
                        let child_body = &body[i + 2..close];
                        if !is_aria_hidden(child_body)
                            && ((tag == "img" && has_img_alt(child_body))
                                || element_has_accessible_child_text(child_body))
                        {
                            return true;
                        }
                    }
                    i = close + 1;
                    continue;
                }
            }
        }
        if matches!(body[i].kind, TokenKind::LBrace) {
            if let Some(close) = find_matching_brace(body, i) {
                if eval_rust_value_expr(&body[i + 1..close]) {
                    return true;
                }
                i = close + 1;
                continue;
            }
        }
        i += 1;
    }
    false
}

fn is_cfg_test_attr(attr_inner: &[Token]) -> bool {
    if attr_inner.len() < 4
        || !matches!(&attr_inner[0].kind, TokenKind::Ident(s) if s == "cfg")
        || !matches!(attr_inner[1].kind, TokenKind::LParen)
        || !matches!(attr_inner.last().map(|t| &t.kind), Some(TokenKind::RParen))
    {
        return false;
    }
    let cond = &attr_inner[2..attr_inner.len() - 1];
    if cond.len() == 1 && matches!(&cond[0].kind, TokenKind::Ident(s) if s == "test") {
        return true;
    }
    if cond.len() >= 3
        && matches!(&cond[0].kind, TokenKind::Ident(s) if s == "all")
        && matches!(cond[1].kind, TokenKind::LParen)
        && matches!(cond.last().map(|t| &t.kind), Some(TokenKind::RParen))
    {
        let args = &cond[2..cond.len() - 1];
        let mut depth = 0usize;
        for (idx, tok) in args.iter().enumerate() {
            match &tok.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => depth = depth.saturating_sub(1),
                TokenKind::Ident(s)
                    if depth == 0
                        && s == "test"
                        && (idx == 0 || matches!(args[idx - 1].kind, TokenKind::Comma))
                        && (idx + 1 == args.len()
                            || matches!(args[idx + 1].kind, TokenKind::Comma)) =>
                {
                    return true;
                }
                _ => {}
            }
        }
    }
    false
}

fn strip_cfg_test_items(tokens: &[Token]) -> Vec<Token> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        if matches!(tokens[i].kind, TokenKind::Other('#'))
            && i + 1 < tokens.len()
            && matches!(tokens[i + 1].kind, TokenKind::LBracket)
        {
            if let Some(attr_close) = find_matching_bracket(tokens, i + 1) {
                if is_cfg_test_attr(&tokens[i + 2..attr_close]) {
                    let mut j = attr_close + 1;
                    while j + 1 < tokens.len()
                        && matches!(tokens[j].kind, TokenKind::Other('#'))
                        && matches!(tokens[j + 1].kind, TokenKind::LBracket)
                    {
                        if let Some(next_close) = find_matching_bracket(tokens, j + 1) {
                            j = next_close + 1;
                        } else {
                            break;
                        }
                    }
                    let mut paren_depth = 0usize;
                    let mut bracket_depth = 0usize;
                    let mut angle_depth = 0usize;
                    let mut decl_idx = j;
                    if matches!(tokens.get(decl_idx).map(|t| &t.kind), Some(TokenKind::Ident(kw)) if kw == "pub")
                    {
                        decl_idx += 1;
                        if matches!(
                            tokens.get(decl_idx).map(|t| &t.kind),
                            Some(TokenKind::LParen)
                        ) {
                            if let Some(pclose) = find_matching_paren(tokens, decl_idx) {
                                decl_idx = pclose + 1;
                            }
                        }
                    }
                    let is_item_decl = matches!(
                        tokens.get(decl_idx).map(|t| &t.kind),
                        Some(TokenKind::Ident(kw))
                            if matches!(
                                kw.as_str(),
                                "fn" | "async" | "unsafe" | "const" | "mod" | "impl"
                                    | "trait" | "struct" | "enum" | "use" | "type" | "static"
                            )
                    );
                    while j < tokens.len() {
                        match tokens[j].kind {
                            TokenKind::LParen => paren_depth += 1,
                            TokenKind::RParen => {
                                if paren_depth == 0 {
                                    break;
                                }
                                paren_depth -= 1;
                            }
                            TokenKind::LBracket => bracket_depth += 1,
                            TokenKind::RBracket => bracket_depth = bracket_depth.saturating_sub(1),
                            TokenKind::Other('<') if paren_depth == 0 && bracket_depth == 0 => {
                                angle_depth += 1;
                            }
                            TokenKind::Other('>')
                                if paren_depth == 0
                                    && bracket_depth == 0
                                    && !matches!(
                                        j.checked_sub(1)
                                            .and_then(|p| tokens.get(p))
                                            .map(|t| &t.kind),
                                        Some(TokenKind::Other('-'))
                                    ) =>
                            {
                                angle_depth = angle_depth.saturating_sub(1);
                            }
                            TokenKind::RBrace if paren_depth == 0 && bracket_depth == 0 => break,
                            TokenKind::Comma
                                if !is_item_decl
                                    && paren_depth == 0
                                    && bracket_depth == 0
                                    && angle_depth == 0 =>
                            {
                                j += 1;
                                break;
                            }
                            TokenKind::LBrace if paren_depth == 0 && bracket_depth == 0 => {
                                if let Some(close) = find_matching_brace(tokens, j) {
                                    j = close + 1;
                                } else {
                                    j = tokens.len();
                                }
                                break;
                            }
                            TokenKind::Other(';') if paren_depth == 0 && bracket_depth == 0 => {
                                j += 1;
                                break;
                            }
                            _ => {}
                        }
                        j += 1;
                    }
                    i = j;
                    continue;
                }
            }
        }
        out.push(tokens[i].clone());
        i += 1;
    }
    out
}

fn match_rsx_macro(tokens: &[Token], idx: usize) -> Option<(usize, usize)> {
    if idx + 2 >= tokens.len()
        || !matches!(&tokens[idx].kind, TokenKind::Ident(s) if s == "rsx")
        || !matches!(tokens[idx + 1].kind, TokenKind::Other('!'))
    {
        return None;
    }
    let close = match tokens[idx + 2].kind {
        TokenKind::LBrace => find_matching_brace(tokens, idx + 2)?,
        TokenKind::LParen => find_matching_paren(tokens, idx + 2)?,
        TokenKind::LBracket => find_matching_bracket(tokens, idx + 2)?,
        _ => return None,
    };
    Some((idx + 3, close))
}

fn audit_rsx_tokens(
    file: &str,
    tokens: &[Token],
    button_count: &mut usize,
    violations: &mut Vec<ButtonViolation>,
) {
    let mut i = 0;
    while i < tokens.len() {
        if let Some((body_start, close)) = match_rsx_macro(tokens, i) {
            audit_rsx_tokens(file, &tokens[body_start..close], button_count, violations);
            i = close + 1;
            continue;
        }
        let prev = i
            .checked_sub(1)
            .and_then(|p| tokens.get(p))
            .map(|t| &t.kind);
        let is_button_el = matches!(&tokens[i].kind, TokenKind::Ident(s) if s == "button")
            && i + 1 < tokens.len()
            && matches!(tokens[i + 1].kind, TokenKind::LBrace)
            && !matches!(
                prev,
                Some(TokenKind::Colon | TokenKind::Other('.' | '!' | '&' | '|' | '='))
            )
            && !matches!(
                prev,
                Some(TokenKind::Ident(kw))
                    if matches!(
                        kw.as_str(),
                        "if" | "while" | "match" | "in" | "return" | "else" | "for" | "let"
                            | "struct" | "enum" | "fn"
                    )
            );
        if is_button_el {
            if let Some(close) = find_matching_brace(tokens, i + 1) {
                *button_count += 1;
                let body = &tokens[i + 2..close];
                if !has_direct_aria_name(body) && !element_has_accessible_child_text(body) {
                    violations.push(ButtonViolation {
                        file: file.to_string(),
                        line: tokens[i].line,
                        reason: "button has no aria-label/aria-labelledby and no accessible text content (icon-only, symbol-only, or empty)"
                            .to_string(),
                    });
                }
                audit_rsx_tokens(file, body, button_count, violations);
                i = close + 1;
                continue;
            }
        }
        i += 1;
    }
}

fn audit_source(file: &str, src: &str) -> (usize, Vec<ButtonViolation>) {
    let tokens = strip_cfg_test_items(&lex(src));
    let mut button_count = 0usize;
    let mut violations = Vec::new();
    let mut i = 0;
    while i + 2 < tokens.len() {
        if let Some((body_start, close)) = match_rsx_macro(&tokens, i) {
            audit_rsx_tokens(
                file,
                &tokens[body_start..close],
                &mut button_count,
                &mut violations,
            );
            i = close + 1;
            continue;
        }
        i += 1;
    }
    (button_count, violations)
}

#[test]
fn scanner_catches_unlabelled_icon_symbol_and_empty_buttons() {
    let bad = r#"
        fn view() -> Element {
            let quotes = ['\'', '"'];
            rsx! {
                button { class: "p-1", onclick: close, Icon { icon: FaXmark, width: 14, height: 14 } }
                button { class: "p-1", onclick: close, "✕" }
                button { class: "p-1", title: "Create Room", {line_icon(PLUS_ICON_PATH, 15)} }
                button { class: "p-1", "aria-label": "", "✕" }
                button { class: "p-1", "aria-label": None Icon { icon: FaXmark } }
                button { class: "p-1", "aria-label": Option::Some(""), "✕" }
                button { class: "p-1", "aria-label": String::from("✕"), "✕" }
                button { class: "p-1", "aria-label": format!("{}", ""), "✕" }
                button { class: "p-1", "aria-label": cond.then_some("Close"), "✕" }
                button { class: "p-1", "aria-label": if cond { "Close" }, "✕" }
                button { class: "p-1", "aria-label": match m { A => "Close", B => "" }, "✕" }
                button { class: "p-1", span { "aria-hidden": "true", "Close" } }
                button { { rsx!(span { "✕" }) } }
                button { { dioxus_free_icons::Icon { icon: FaXmark } } }
                button { if loading { "Loading" } else { "✕" } }
                button { img { alt: "", src: "x.svg" } }
            }
        }
    "#;
    let (count, violations) = audit_source("bad.rs", bad);
    assert_eq!(count, 16);
    assert_eq!(violations.len(), 16, "{violations:?}");

    let good = r##"
        /* nested /* comment button { "✕" } */ */
        struct Holder {
            #[cfg(test)]
            pub test_field: bool,
            live_field: bool,
        }

        #[cfg(test)]
        fn helper<A, B>() where A: Clone, B: Copy {
            let _ = rsx! { button { "✕" } };
        }

        fn view() -> Element {
            rsx! {
                button { r#type: "button", title: "Close dialog", "aria-label": "Close dialog", span { "aria-hidden": "true", "✕" } }
                button { r#type: "button", title: "Create Room", "aria-label": "Create Room", {line_icon(PLUS_ICON_PATH, 15)} }
                button { r#type: "button", "aria-labelledby": "dlg-title", "✕" }
                button { r#type: "button", "aria-label": cond.then_some("Open").unwrap_or("Close"), "✕" }
                button { r#type: "button", "aria-label": if cond { "Open" } else { "Close" }, "✕" }
                button { r#type: "button", "aria-label": match m { A => "Open", B => "Close" }, "✕" }
                button { onclick: move |_| { close(); } span { "Save" } }
                button { r#type: "button", img { alt: "Open menu", src: "x.svg" } }
            }
        }
    "##;
    let (good_count, good_violations) = audit_source("good.rs", good);
    assert_eq!(good_count, 8);
    assert!(good_violations.is_empty(), "{good_violations:?}");

    // `.then_some(...)` / `.then(...)` with empty/symbol fallbacks, `move ||`
    // closures, nested `.unwrap_or`, `.unwrap_or_default()`, or trailing `.then_some`
    // must fail; valid both-branch chains and nested `.then_some` inside `format!` pass.
    let bad_then = r##"
        fn view() -> Element {
            rsx! {
                button { r#type: "button", "aria-label": cond.then_some("Open").unwrap_or(""), "✕" }
                button { r#type: "button", "aria-label": cond.then_some("").unwrap_or("Close"), "✕" }
                button { r#type: "button", "aria-label": cond.then(|| "Open").unwrap_or_else(|| "✕"), "✕" }
                button { r#type: "button", "aria-label": cond.then(move || "Open").unwrap_or_else(move || ""), "✕" }
                button { r#type: "button", "aria-label": cond.then_some(opt.unwrap_or("Close")), "✕" }
                button { r#type: "button", "aria-label": flag.then_some(true).unwrap_or(false).then_some("Close"), "✕" }
                button { r#type: "button", "aria-label": cond.then_some("Open").unwrap_or_default(), "✕" }
            }
        }
    "##;
    let (bt_count, bt_violations) = audit_source("bad_then.rs", bad_then);
    assert_eq!(bt_count, 7);
    assert_eq!(bt_violations.len(), 7, "{bt_violations:?}");

    let good_then = r##"
        fn view() -> Element {
            rsx! {
                button { r#type: "button", "aria-label": cond.then(|| "Open").unwrap_or_else(|| "Close"), "✕" }
                button { r#type: "button", "aria-label": cond.then(move || "Open").unwrap_or_else(move || "Close"), "✕" }
                button { r#type: "button", "aria-label": format!("Close dialog{}", is_dirty.then_some(" (unsaved)").unwrap_or("")), "✕" }
            }
        }
    "##;
    let (gt_count, gt_violations) = audit_source("good_then.rs", good_then);
    assert_eq!(gt_count, 3);
    assert!(gt_violations.is_empty(), "{gt_violations:?}");
}

#[test]
fn every_river_ui_button_has_an_accessible_name_1165() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let src_root = manifest_dir.join("src");
    let mut files = crate::util::source_scan::rust_files(&src_root);
    files.sort();
    assert!(!files.is_empty());

    let mut total_buttons = 0usize;
    let mut all_violations = Vec::new();
    for path in files {
        if path.file_name().is_some_and(|n| n == "a11y_audit.rs") {
            continue;
        }
        let rel = path
            .strip_prefix(manifest_dir)
            .unwrap_or(&path)
            .display()
            .to_string();
        let src = fs::read_to_string(&path).expect("read river ui source file");
        let (count, violations) = audit_source(&rel, &src);
        total_buttons += count;
        all_violations.extend(violations);
    }

    assert!(
        total_buttons >= 100,
        "audit scanned only {total_buttons} buttons; scanner may have drifted"
    );
    assert!(
        all_violations.is_empty(),
        "Found {} button(s) without an accessible name (freenet/river#1165):\n{}",
        all_violations.len(),
        all_violations
            .iter()
            .map(|v| format!("  {}:{}: {}", v.file, v.line, v.reason))
            .collect::<Vec<_>>()
            .join("\n")
    );
}
