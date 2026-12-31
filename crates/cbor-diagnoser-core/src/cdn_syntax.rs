//! Lightweight, error-tolerant lexer and fold-range extractor for CDN
//! (Concise Diagnostic Notation) text.
//!
//! The editor uses this module for three jobs: syntax highlighting, bracket
//! matching inside strings/comments, and code folding. It is intentionally
//! independent from the strict CDN parser in `cbor2`: scanning never fails and
//! never rejects input. A construct that is still being typed (an unterminated
//! string, a stray `/`, an unbalanced bracket) simply stops being treated as
//! special so the rest of the document keeps looking reasonable while editing.
//!
//! The scanner understands the CDN surface syntax accepted by `cbor2`:
//!
//! - comments: `# ...` to end of line, `// ...`, `/* ... */`, `/ ... /`
//! - text strings `"..."` with backslash escapes (`\n`, `\"`, `\uXXXX`, `\u{...}`)
//! - byte strings `'...'`, raw strings `` `...` `` … ```` ```...``` ````
//! - hex/base64 byte strings `h'..'`, `b64'..'` and other application
//!   extensions (`dt`, `ip`, `cri`, `hash`, `float`, `ilbs`, `ilts`, `b1`,
//!   `t1`, `bytes`, `same`, `simple`) in front of `'...'`, `` `...` `` or `<<...>>`
//! - integers and floats: decimal, `0x` / `0b` / `0o`, exponents, `Infinity`,
//!   `-Infinity`, `NaN`
//! - encoding indicators `_`, `_0`, `_1`, `_2`, `_3`, `_i` after values or
//!   after opening brackets (`[_`, `{_`, `(_`)
//! - tags written as `N(...)`
//! - containers `[...]`, `{...}`, tags/TBC `(...)` and embedded CBOR `<<...>>`

use std::ops::Range;

/// Semantic class of a highlighted span.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    /// `# ...`, `// ...`, `/* ... */` and `/ ... /` comments.
    Comment,
    /// A text, byte, hex, base64 or raw string literal, including delimiters.
    Str,
    /// A backslash escape inside a quoted string literal.
    Escape,
    /// A string literal used as a map key (followed by `:`).
    Property,
    /// An integer or float literal.
    Number,
    /// The tag number of `N(...)`.
    Tag,
    /// `true` or `false`.
    Boolean,
    /// `null` or `undefined`.
    Constant,
    /// An application-extension prefix such as `h`, `b64`, `dt`, `ip` or `simple`.
    Extension,
    /// An encoding indicator such as `_0`, `_1`, `_` or `_i`.
    Indicator,
    /// `[`, `]`, `{`, `}`, `(`, `)`, `<<` or `>>`.
    Bracket,
    /// `,` or `:`.
    Delimiter,
}

/// A highlighted span: a byte range of the scanned text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    pub start: usize,
    pub end: usize,
    pub kind: TokenKind,
}

/// A foldable block in zero-based buffer line numbers. Folding hides the lines
/// strictly between `start_line` and `end_line`; both boundary lines stay
/// visible. An `end_line` of `close_line + 1` therefore hides the closing
/// bracket's own line as well, which is what a pretty-printed CDN block wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FoldRange {
    pub start_line: usize,
    pub end_line: usize,
}

/// Editing context of a byte range: the editor uses it to ignore brackets in
/// strings and comments and to decide where auto-closing pairs may fire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextKind {
    String,
    Comment,
}

/// The result of scanning one CDN document.
#[derive(Clone, Debug, Default)]
pub struct CdnScan {
    len: usize,
    tokens: Vec<Token>,
    folds: Vec<FoldRange>,
}

impl CdnScan {
    /// Byte length of the text this scan was computed from.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Highlight tokens, ordered by start offset and non-overlapping. Gaps
    /// between tokens are plain (unstyled) text.
    pub fn tokens(&self) -> &[Token] {
        &self.tokens
    }

    /// Fold candidates, sorted by `start_line` with at most one per start line.
    pub fn folds(&self) -> &[FoldRange] {
        &self.folds
    }

    /// The string and comment spans overlapping `range`, clipped to it,
    /// ordered and non-overlapping. Anything not listed counts as code.
    pub fn contexts_in(&self, range: &Range<usize>) -> Vec<(Range<usize>, ContextKind)> {
        let mut out: Vec<(Range<usize>, ContextKind)> = Vec::new();
        let start_index = self
            .tokens
            .partition_point(|token| token.end <= range.start);
        for token in &self.tokens[start_index..] {
            if token.start >= range.end {
                break;
            }
            let kind = match token.kind {
                TokenKind::Comment => ContextKind::Comment,
                TokenKind::Str | TokenKind::Escape | TokenKind::Property => ContextKind::String,
                _ => continue,
            };
            let start = token.start.max(range.start);
            let end = token.end.min(range.end);
            if start >= end {
                continue;
            }
            if let Some((last_range, last_kind)) = out.last_mut()
                && *last_kind == kind
                && last_range.end == start
            {
                last_range.end = end;
                continue;
            }
            out.push((start..end, kind));
        }
        out
    }
}

/// Scan `text` into highlight tokens and fold candidates.
pub fn scan(text: &str) -> CdnScan {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut tokens: Vec<Token> = Vec::new();
    let mut folds: Vec<FoldRange> = Vec::new();
    let mut stack: Vec<OpenBracket> = Vec::new();
    let mut escapes: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    let mut line = 0usize;

    while i < len {
        let b = bytes[i];
        match b {
            b'\n' => {
                line += 1;
                i += 1;
            }
            b' ' | b'\t' | b'\r' => i += 1,
            b'#' => {
                let end = scan_line_comment(bytes, i);
                tokens.push(Token {
                    start: i,
                    end,
                    kind: TokenKind::Comment,
                });
                i = end;
            }
            b'/' => {
                let end = match bytes.get(i + 1) {
                    Some(b'*') => scan_block_comment(bytes, i),
                    Some(b'/') => scan_line_comment(bytes, i),
                    _ => scan_slash_comment(bytes, i),
                };
                line += count_newlines(&bytes[i..end]);
                tokens.push(Token {
                    start: i,
                    end,
                    kind: TokenKind::Comment,
                });
                i = end;
            }
            b'"' | b'\'' => {
                let quote = b;
                escapes.clear();
                let (end, closed, newlines) = scan_quoted(bytes, i, quote, &mut escapes);
                line += newlines;
                if closed && next_non_hspace(bytes, end).is_some_and(|k| bytes[k] == b':') {
                    // A string literal that introduces a map entry is a key.
                    tokens.push(Token {
                        start: i,
                        end,
                        kind: TokenKind::Property,
                    });
                    escapes.clear();
                } else {
                    let mut pos = i;
                    for &(escape_start, escape_end) in &escapes {
                        if pos < escape_start {
                            tokens.push(Token {
                                start: pos,
                                end: escape_start,
                                kind: TokenKind::Str,
                            });
                        }
                        tokens.push(Token {
                            start: escape_start,
                            end: escape_end,
                            kind: TokenKind::Escape,
                        });
                        pos = escape_end;
                    }
                    if pos < end {
                        tokens.push(Token {
                            start: pos,
                            end,
                            kind: TokenKind::Str,
                        });
                    }
                }
                i = end;
            }
            b'`' => {
                let (end, closed, newlines) = scan_raw_string(bytes, i);
                line += newlines;
                let is_key =
                    closed && next_non_hspace(bytes, end).is_some_and(|k| bytes[k] == b':');
                tokens.push(Token {
                    start: i,
                    end,
                    kind: if is_key {
                        TokenKind::Property
                    } else {
                        TokenKind::Str
                    },
                });
                i = end;
            }
            b'<' if bytes.get(i + 1) == Some(&b'<') => {
                tokens.push(Token {
                    start: i,
                    end: i + 2,
                    kind: TokenKind::Bracket,
                });
                stack.push(OpenBracket {
                    kind: OpenKind::Embedded,
                    line,
                });
                i += 2;
            }
            b'>' if bytes.get(i + 1) == Some(&b'>') => {
                tokens.push(Token {
                    start: i,
                    end: i + 2,
                    kind: TokenKind::Bracket,
                });
                if let Some(open) = stack.last()
                    && open.kind == OpenKind::Embedded
                {
                    let open = *open;
                    stack.pop();
                    record_fold(&mut folds, bytes, open.line, i + 2, line);
                }
                i += 2;
            }
            b'[' | b'{' | b'(' => {
                let kind = match b {
                    b'[' => OpenKind::Square,
                    b'{' => OpenKind::Curly,
                    _ => OpenKind::Paren,
                };
                tokens.push(Token {
                    start: i,
                    end: i + 1,
                    kind: TokenKind::Bracket,
                });
                stack.push(OpenBracket { kind, line });
                i += 1;
            }
            b']' | b'}' | b')' => {
                let kind = match b {
                    b']' => OpenKind::Square,
                    b'}' => OpenKind::Curly,
                    _ => OpenKind::Paren,
                };
                tokens.push(Token {
                    start: i,
                    end: i + 1,
                    kind: TokenKind::Bracket,
                });
                if let Some(open) = stack.last()
                    && open.kind == kind
                {
                    let open = *open;
                    stack.pop();
                    record_fold(&mut folds, bytes, open.line, i + 1, line);
                }
                i += 1;
            }
            b',' | b':' => {
                tokens.push(Token {
                    start: i,
                    end: i + 1,
                    kind: TokenKind::Delimiter,
                });
                i += 1;
            }
            b'_' => {
                let end = scan_indicator(bytes, i);
                tokens.push(Token {
                    start: i,
                    end,
                    kind: TokenKind::Indicator,
                });
                i = end;
            }
            b'-' => {
                if keyword_at(bytes, i + 1, b"Infinity") {
                    let end = i + 1 + b"Infinity".len();
                    tokens.push(Token {
                        start: i,
                        end,
                        kind: TokenKind::Number,
                    });
                    i = end;
                } else if matches!(bytes.get(i + 1), Some(b'0'..=b'9' | b'.')) {
                    i = scan_number(bytes, i, &mut tokens);
                } else {
                    // A stray '-' is not an item; leave it unstyled.
                    i += 1;
                }
            }
            b'.' | b'0'..=b'9' => {
                i = scan_number(bytes, i, &mut tokens);
            }
            b'a'..=b'z' | b'A'..=b'Z' => {
                let start = i;
                i += 1;
                // Words such as `Infinity`, `simple` or `b64` mix case, so a
                // word keeps collecting letters, digits and inner dashes.
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
                    i += 1;
                }
                let word = &text[start..i];
                let kind = match word {
                    "true" | "false" => Some(TokenKind::Boolean),
                    "null" | "undefined" => Some(TokenKind::Constant),
                    "Infinity" | "NaN" => Some(TokenKind::Number),
                    _ => None,
                };
                if let Some(kind) = kind {
                    tokens.push(Token {
                        start,
                        end: i,
                        kind,
                    });
                } else if (word == "simple" && bytes.get(i) == Some(&b'('))
                    || matches!(bytes.get(i), Some(b'\'' | b'`'))
                    || (bytes.get(i) == Some(&b'<') && bytes.get(i + 1) == Some(&b'<'))
                {
                    // An application-extension prefix in front of its argument:
                    // h'..', b64'..', dt'..', ip<<..>>, simple(..), ...
                    tokens.push(Token {
                        start,
                        end: i,
                        kind: TokenKind::Extension,
                    });
                }
                // Anything else is not valid CDN; leave it unstyled.
            }
            _ => {
                // Invalid byte outside any literal: skip a whole character so
                // the rest of the text stays aligned.
                i += utf8_len(b).min(len - i);
            }
        }
    }

    folds.sort_by(|a, b| {
        a.start_line
            .cmp(&b.start_line)
            .then_with(|| b.end_line.cmp(&a.end_line))
    });
    folds.dedup_by_key(|range| range.start_line);

    CdnScan { len, tokens, folds }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OpenKind {
    Square,
    Curly,
    Paren,
    Embedded,
}

#[derive(Clone, Copy)]
struct OpenBracket {
    kind: OpenKind,
    line: usize,
}

/// Record a fold candidate for a bracket pair spanning at least three lines.
///
/// The closing bracket's line is hidden together with the body when nothing
/// but whitespace, an optional comma or a comment follows it on that line —
/// the shape of pretty-printed CDN. If code follows the closer (`], 3` or
/// `} 4`), the closing line stays visible.
fn record_fold(
    folds: &mut Vec<FoldRange>,
    bytes: &[u8],
    open_line: usize,
    close_end: usize,
    close_line: usize,
) {
    if close_line < open_line + 2 {
        return;
    }
    let line_end = bytes[close_end..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(bytes.len(), |offset| close_end + offset);
    let end_line = if has_code_after(&bytes[close_end..line_end]) {
        close_line
    } else {
        close_line + 1
    };
    folds.push(FoldRange {
        start_line: open_line,
        end_line,
    });
}

/// Whether anything other than whitespace, one comma and a comment follows on
/// the closing bracket's line.
fn has_code_after(rest: &[u8]) -> bool {
    let mut k = 0;
    let skip_space = |k: &mut usize| {
        while *k < rest.len() && matches!(rest[*k], b' ' | b'\t' | b'\r') {
            *k += 1;
        }
    };
    skip_space(&mut k);
    if k < rest.len() && rest[k] == b',' {
        k += 1;
        skip_space(&mut k);
    }
    match rest.get(k) {
        None => false,
        Some(b'#' | b'/') => false,
        Some(_) => true,
    }
}

fn count_newlines(bytes: &[u8]) -> usize {
    bytes.iter().filter(|&&b| b == b'\n').count()
}

fn next_non_hspace(bytes: &[u8], mut i: usize) -> Option<usize> {
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    (i < bytes.len()).then_some(i)
}

/// A keyword at `start` that is not immediately followed by another word byte.
fn keyword_at(bytes: &[u8], start: usize, keyword: &[u8]) -> bool {
    if bytes.get(start..start + keyword.len()) != Some(keyword) {
        return false;
    }
    match bytes.get(start + keyword.len()) {
        Some(&b) => !(b.is_ascii_alphanumeric() || b == b'-'),
        None => true,
    }
}

fn scan_line_comment(bytes: &[u8], start: usize) -> usize {
    match bytes[start..].iter().position(|&b| b == b'\n') {
        Some(offset) => start + offset,
        None => bytes.len(),
    }
}

fn scan_block_comment(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let mut i = start + 2;
    while i + 1 < len {
        if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            return i + 2;
        }
        i += 1;
    }
    len
}

/// `/ ... /`: a single slash delimiter, not to be confused with `/*` or `//`.
fn scan_slash_comment(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let mut i = start + 1;
    while i < len && bytes[i] != b'/' && bytes[i] != b'\n' {
        i += 1;
    }
    if i < len && bytes[i] == b'/' { i + 1 } else { i }
}

fn scan_indicator(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let mut i = start + 1;
    while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    i
}

fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

/// Scan a quoted string starting at the opening `quote` byte.
///
/// Returns `(end, closed, newline_count)`. An unterminated literal ends before
/// the line break so that a half-typed quote does not swallow the rest of the
/// document. Escape spans (including the backslash) are appended to `escapes`.
fn scan_quoted(
    bytes: &[u8],
    start: usize,
    quote: u8,
    escapes: &mut Vec<(usize, usize)>,
) -> (usize, bool, usize) {
    let len = bytes.len();
    let mut i = start + 1;
    let mut newlines = 0usize;
    while i < len {
        let c = bytes[i];
        if c == b'\\' {
            let escape_start = i;
            i += 1;
            if i >= len {
                break;
            }
            match bytes[i] {
                b'u' => {
                    i += 1;
                    if i < len && bytes[i] == b'{' {
                        i += 1;
                        while i < len && bytes[i].is_ascii_hexdigit() {
                            i += 1;
                        }
                        if i < len && bytes[i] == b'}' {
                            i += 1;
                        }
                    } else {
                        let mut digits = 0;
                        while digits < 4 && i < len && bytes[i].is_ascii_hexdigit() {
                            i += 1;
                            digits += 1;
                        }
                    }
                }
                b'\n' => {
                    newlines += 1;
                    i += 1;
                }
                other => {
                    i = (i + utf8_len(other)).min(len);
                }
            }
            escapes.push((escape_start, i));
            continue;
        }
        if c == quote {
            return (i + 1, true, newlines);
        }
        if c == b'\n' {
            return (i, false, newlines);
        }
        i += 1;
    }
    (i, false, newlines)
}

/// Scan a raw (backtick) string starting at its first backtick.
///
/// A raw string opens with one to eight backticks and ends with a run of
/// exactly the same length. `Unterminated` raw strings stop at the end of the
/// opening line.
fn scan_raw_string(bytes: &[u8], start: usize) -> (usize, bool, usize) {
    let len = bytes.len();
    let mut i = start;
    while i < len && bytes[i] == b'`' {
        i += 1;
    }
    let width = i - start;
    if width > 8 {
        // Not a valid opener: colour the backticks only.
        return (i, false, 0);
    }
    let content_start = i;
    let mut newlines = 0usize;
    while i < len {
        if bytes[i] == b'`' {
            let run_start = i;
            while i < len && bytes[i] == b'`' {
                i += 1;
            }
            if i - run_start == width {
                return (i, true, newlines);
            }
        } else {
            if bytes[i] == b'\n' {
                newlines += 1;
            }
            i += 1;
        }
    }
    let line_end = bytes[content_start..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(len, |offset| content_start + offset);
    (line_end, false, 0)
}

/// Scan a number literal (with optional leading `-`) and push its token.
/// Returns the end offset. A decimal integer immediately followed by `(` is a
/// tag number and gets [`TokenKind::Tag`] instead.
fn scan_number(bytes: &[u8], start: usize, tokens: &mut Vec<Token>) -> usize {
    let len = bytes.len();
    let mut i = start;
    let negative = bytes[i] == b'-';
    if negative {
        i += 1;
    }
    let mut decimal_integer = true;

    if bytes.get(i) == Some(&b'0')
        && matches!(
            bytes.get(i + 1),
            Some(b'x' | b'X' | b'o' | b'O' | b'b' | b'B')
        )
    {
        decimal_integer = false;
        let radix = bytes[i + 1] | 0x20;
        i += 2;
        if radix == b'x' {
            while i < len && bytes[i].is_ascii_hexdigit() {
                i += 1;
            }
            if i < len && bytes[i] == b'.' {
                i += 1;
                while i < len && bytes[i].is_ascii_hexdigit() {
                    i += 1;
                }
            }
            if matches!(bytes.get(i), Some(b'p' | b'P')) {
                i = scan_exponent(bytes, i, true);
            }
        } else {
            while i < len && matches_digit(bytes[i], radix) {
                i += 1;
            }
        }
    } else if bytes[i] == b'.' {
        decimal_integer = false;
        i += 1;
        while i < len && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if matches!(bytes.get(i), Some(b'e' | b'E')) {
            i = scan_exponent(bytes, i, false);
        }
    } else {
        while i < len && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i < len && bytes[i] == b'.' {
            // `1.` is a valid float in CDN even without fraction digits.
            decimal_integer = false;
            i += 1;
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
        }
        if matches!(bytes.get(i), Some(b'e' | b'E')) {
            let next = scan_exponent(bytes, i, false);
            if next != i {
                decimal_integer = false;
                i = next;
            }
        }
    }

    let end = i;
    let is_tag = !negative && decimal_integer && bytes.get(end) == Some(&b'(');
    tokens.push(Token {
        start,
        end,
        kind: if is_tag {
            TokenKind::Tag
        } else {
            TokenKind::Number
        },
    });
    end
}

/// Scan `[+-]?digits` starting at the exponent marker (`e`/`E`, or `p`/`P`
/// for hexadecimal floats). Returns the original index when no digit follows.
fn scan_exponent(bytes: &[u8], start: usize, is_hex: bool) -> usize {
    let len = bytes.len();
    let mut i = start + 1;
    if matches!(bytes.get(i), Some(b'+' | b'-')) {
        i += 1;
    }
    let digits_start = i;
    while i < len
        && if is_hex {
            bytes[i].is_ascii_hexdigit()
        } else {
            bytes[i].is_ascii_digit()
        }
    {
        i += 1;
    }
    if i == digits_start { start } else { i }
}

fn matches_digit(byte: u8, radix: u8) -> bool {
    match radix {
        b'b' => byte == b'0' || byte == b'1',
        b'o' => (b'0'..=b'7').contains(&byte),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str) -> Vec<(&str, TokenKind)> {
        let scan = scan(text);
        assert!(scan.len() == text.len());
        let mut last_end = 0;
        for token in scan.tokens() {
            assert!(token.start >= last_end, "tokens overlap in {text:?}");
            assert!(token.end > token.start);
            assert!(token.end <= text.len());
            assert!(text.is_char_boundary(token.start));
            assert!(text.is_char_boundary(token.end));
            last_end = token.end;
        }
        scan.tokens()
            .iter()
            .map(|token| (&text[token.start..token.end], token.kind))
            .collect()
    }

    fn folds(text: &str) -> Vec<(usize, usize)> {
        scan(text)
            .folds()
            .iter()
            .map(|range| (range.start_line, range.end_line))
            .collect()
    }

    fn find(tokens: &[(&str, TokenKind)], text: &str) -> Option<TokenKind> {
        tokens
            .iter()
            .find(|(lexeme, _)| *lexeme == text)
            .map(|(_, kind)| *kind)
    }

    #[test]
    fn a_pretty_printed_map_is_classified() {
        let text = "{\n  \"id\": 1,\n  \"name\": \"demo\",\n  \"payload\": h'deadbeef',\n  \"tags\": [\"cbor\", \"cdn\"],\n  \"active\": true\n}\n";
        let tokens = kinds(text);
        assert_eq!(find(&tokens, "\"id\""), Some(TokenKind::Property));
        assert_eq!(find(&tokens, "\"demo\""), Some(TokenKind::Str));
        assert_eq!(find(&tokens, "1"), Some(TokenKind::Number));
        assert_eq!(find(&tokens, "h"), Some(TokenKind::Extension));
        assert_eq!(find(&tokens, "'deadbeef'"), Some(TokenKind::Str));
        assert_eq!(find(&tokens, "true"), Some(TokenKind::Boolean));
        assert_eq!(find(&tokens, "\"cbor\""), Some(TokenKind::Str));
        assert_eq!(find(&tokens, ","), Some(TokenKind::Delimiter));
        assert_eq!(find(&tokens, ":"), Some(TokenKind::Delimiter));
        assert_eq!(find(&tokens, "{"), Some(TokenKind::Bracket));
        assert_eq!(find(&tokens, "}"), Some(TokenKind::Bracket));
        assert_eq!(folds(text), vec![(0, 7)]);
    }

    #[test]
    fn literals_tags_and_indicators_get_distinct_kinds() {
        let text = "0(\"2026\") 24(h'01') 1.5_2 [_ 1, 2] 100_0 Infinity -Infinity NaN null undefined simple(7)";
        let tokens = kinds(text);
        assert_eq!(find(&tokens, "0"), Some(TokenKind::Tag));
        assert_eq!(find(&tokens, "24"), Some(TokenKind::Tag));
        assert_eq!(find(&tokens, "\"2026\""), Some(TokenKind::Str));
        assert_eq!(find(&tokens, "h"), Some(TokenKind::Extension));
        assert_eq!(find(&tokens, "'01'"), Some(TokenKind::Str));
        assert_eq!(find(&tokens, "1.5"), Some(TokenKind::Number));
        assert_eq!(find(&tokens, "_2"), Some(TokenKind::Indicator));
        assert_eq!(find(&tokens, "_"), Some(TokenKind::Indicator));
        assert_eq!(find(&tokens, "100"), Some(TokenKind::Number));
        assert_eq!(find(&tokens, "_0"), Some(TokenKind::Indicator));
        assert_eq!(find(&tokens, "Infinity"), Some(TokenKind::Number));
        assert_eq!(find(&tokens, "-Infinity"), Some(TokenKind::Number));
        assert_eq!(find(&tokens, "NaN"), Some(TokenKind::Number));
        assert_eq!(find(&tokens, "null"), Some(TokenKind::Constant));
        assert_eq!(find(&tokens, "undefined"), Some(TokenKind::Constant));
        assert_eq!(find(&tokens, "simple"), Some(TokenKind::Extension));
        assert_eq!(find(&tokens, "7"), Some(TokenKind::Number));
        assert!(folds(text).is_empty());
    }

    #[test]
    fn nested_containers_fold_on_their_syntactic_lines() {
        let text = "{\n  \"a\": [\n    1,\n    2\n  ],\n  \"b\": {\n    \"c\": 3\n  }\n}\n";
        assert_eq!(folds(text), vec![(0, 9), (1, 5), (5, 8)]);
    }

    #[test]
    fn a_closer_shared_with_code_stays_visible() {
        let text = "[\n  [\n    1,\n    2\n  ], 3\n]\n";
        assert_eq!(folds(text), vec![(0, 6), (1, 4)]);
    }

    #[test]
    fn a_trailing_comment_does_not_keep_the_closer_visible() {
        let text = "{\n  \"a\": 1\n} # done\n";
        assert_eq!(folds(text), vec![(0, 3)]);
    }

    #[test]
    fn containers_on_one_or_two_lines_do_not_fold() {
        assert!(folds("[1, 2, 3]").is_empty());
        assert!(folds("{\n}").is_empty());
        assert!(folds("[\n  1, 2]\n").is_empty());
        assert_eq!(folds("[\n  1,\n  2\n]\n"), vec![(0, 4)]);
    }

    #[test]
    fn brackets_inside_strings_and_comments_are_ignored() {
        let text = "\"[\" # [\n/* [\n] */\n/ [ /\n{ \"k\": \"}\" }\n";
        assert!(folds(text).is_empty());
        let tokens = kinds(text);
        assert_eq!(find(&tokens, "\"[\""), Some(TokenKind::Str));
        assert_eq!(find(&tokens, "# ["), Some(TokenKind::Comment));
        assert_eq!(find(&tokens, "/* [\n] */"), Some(TokenKind::Comment));
        assert_eq!(find(&tokens, "/ [ /"), Some(TokenKind::Comment));
        assert_eq!(find(&tokens, "\"k\""), Some(TokenKind::Property));
        assert_eq!(find(&tokens, "\"}\""), Some(TokenKind::Str));
        assert_eq!(
            tokens
                .iter()
                .filter(|(lexeme, kind)| *kind == TokenKind::Bracket && *lexeme != "{" && *lexeme != "}")
                .count(),
            0
        );
    }

    #[test]
    fn escapes_inside_strings_are_split_out() {
        let text = "\"msg\": \"line\\n\\\"q\\\" \\u0041\"";
        let tokens = kinds(text);
        assert_eq!(find(&tokens, "\"msg\""), Some(TokenKind::Property));
        assert_eq!(find(&tokens, "\\n"), Some(TokenKind::Escape));
        assert_eq!(find(&tokens, "\\\""), Some(TokenKind::Escape));
        assert_eq!(find(&tokens, "\\u0041"), Some(TokenKind::Escape));
        // The value string still starts with a quote and ends with one.
        assert_eq!(tokens.iter().filter(|(_, k)| *k == TokenKind::Str).next().map(|(lexeme, _)| *lexeme), Some("\"line"));
        // Reassembling every token of the value reproduces the whole literal.
        let text_after: String = tokens
            .iter()
            .filter(|(_, kind)| *kind == TokenKind::Str || *kind == TokenKind::Escape)
            .map(|(lexeme, _)| *lexeme)
            .collect();
        assert_eq!(text_after, "\"line\\n\\\"q\\\" \\u0041\"");
    }

    #[test]
    fn keys_are_recognised_with_or_without_spaces() {
        let tokens = kinds("{\"a\":1, 'b' : 2, `c`\n: 3, \"v\" 4}");
        assert_eq!(find(&tokens, "\"a\""), Some(TokenKind::Property));
        assert_eq!(find(&tokens, "'b'"), Some(TokenKind::Property));
        assert_eq!(find(&tokens, "1"), Some(TokenKind::Number));
        // A raw string key only counts when the colon is on the same line.
        assert_eq!(find(&tokens, "`c`"), Some(TokenKind::Str));
    }

    #[test]
    fn an_unterminated_string_stops_at_the_end_of_its_line() {
        let text = "\"abc\n\"def\"";
        let tokens = kinds(text);
        assert_eq!(tokens[0], ("\"abc", TokenKind::Str));
        assert_eq!(tokens[1], ("\"def\"", TokenKind::Str));
    }

    #[test]
    fn an_unterminated_block_comment_runs_to_the_end() {
        let text = "1 /* open\nstill comment";
        let tokens = kinds(text);
        assert_eq!(find(&tokens, "1"), Some(TokenKind::Number));
        assert_eq!(
            find(&tokens, "/* open\nstill comment"),
            Some(TokenKind::Comment)
        );
        assert_eq!(scan(text).folds().len(), 0);
    }

    #[test]
    fn raw_strings_hide_brackets_and_can_span_lines() {
        let text = "`\n[\n]\n`\n{\n  1\n}\n";
        assert_eq!(folds(text), vec![(4, 7)]);
        let tokens = kinds(text);
        assert_eq!(find(&tokens, "`\n[\n]\n`"), Some(TokenKind::Str));
    }

    #[test]
    fn embedded_cbor_folds() {
        let text = "[\n  1,\n  <<\n    2,\n    3\n  >>\n]\n";
        assert_eq!(folds(text), vec![(0, 7), (2, 6)]);
        let tokens = kinds(text);
        assert_eq!(find(&tokens, "<<"), Some(TokenKind::Bracket));
        assert_eq!(find(&tokens, ">>"), Some(TokenKind::Bracket));
    }

    #[test]
    fn numbers_in_every_radix_are_one_token() {
        let tokens = kinds("0x1f 0b1010 0o17 1e10 1.5e-3 -0.25 .5 1. 0x1p3");
        let lexemes: Vec<&str> = tokens
            .iter()
            .filter(|(_, kind)| *kind == TokenKind::Number)
            .map(|(lexeme, _)| *lexeme)
            .collect();
        assert_eq!(
            lexemes,
            vec!["0x1f", "0b1010", "0o17", "1e10", "1.5e-3", "-0.25", ".5", "1.", "0x1p3"]
        );
    }

    #[test]
    fn syntax_contexts_report_strings_and_comments_only() {
        let text = "val # note\n{\"k\": \"v\"}";
        let result = scan(text);
        let contexts = result.contexts_in(&(0..text.len()));
        let mapped: Vec<(&str, ContextKind)> = contexts
            .iter()
            .map(|(range, kind)| (&text[range.clone()], *kind))
            .collect();
        assert_eq!(
            mapped,
            vec![
                ("# note", ContextKind::Comment),
                ("\"k\"", ContextKind::String),
                ("\"v\"", ContextKind::String),
            ]
        );
        let clipped = result.contexts_in(&(8..14));
        assert_eq!(clipped, vec![(8..10, ContextKind::Comment), (12..14, ContextKind::String)]);
        assert_eq!(&text[clipped[0].0.clone()], "te");
        assert_eq!(&text[clipped[1].0.clone()], "\"k");
    }

    #[test]
    fn unbalanced_and_garbage_input_never_panics() {
        assert!(folds("[[\n1\n]").iter().all(|(start, end)| start < end));
        assert!(folds("}}}]]])").is_empty());
        assert_eq!(folds("<<\n1\n>>"), vec![(0, 3)]);
        assert!(kinds("<<\n  1,\n  2\n>>").iter().any(|(l, k)| *l == "1" && *k == TokenKind::Number));
        let _ = scan("\"\\");
        let _ = scan("`");
        let _ = scan("h'");
        let _ = scan("/*");
        let _ = scan("/");
        let _ = scan("-");
        let _ = scan("_");
        let _ = scan("你好 { \"键\": 1 }");
        assert_eq!(
            kinds("你好 { \"键\": 1 }").iter().filter(|(_, k)| *k == TokenKind::Property).count(),
            1
        );
    }
}
