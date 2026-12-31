//! Top-level element separator formatting for CDN sequences.
//!
//! In a CBOR sequence written as CDN, adjacent top-level items may be
//! separated by a comma, by blank space / comments, or both.  The app always
//! opens files with one style (`无逗号 + 有空行`), and the status bar lets the
//! user switch the two choices independently:
//!
//! - comma between items: `有逗号` / `没逗号`
//! - blank line between items: `有空行` / `没空行`
//!
//! The functions here only rewrite the gaps *between* top-level items; the
//! item text itself (including its own line breaks and indentation) is never
//! re-rendered, so user edits inside an item survive.  Comments inside a gap
//! are preserved.
//!
//! Item boundaries are found from the error-tolerant lexer in
//! [`crate::cdn_syntax`], after the text has been accepted by `cbor2`; this
//! keeps the splitter from having to replicate every extension and number
//! spelling of the strict parser while still handling tags, encoding
//! indicators, extensions (`h'..'`, `dt'..'`, `simple(..)`, ...), string
//! escapes, stream strings `(_ ...)`, embedded CBOR `<<...>>`, containers and
//! comments.

use std::ops::Range;

use crate::cdn_syntax::{Token, TokenKind, scan};

/// How adjacent top-level items are separated in the CDN text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeparatorStyle {
    /// Put a comma after an item when another item follows.
    pub comma: bool,
    /// Leave an empty line between adjacent items.
    pub blank_line: bool,
}

impl Default for SeparatorStyle {
    /// The style `Document` opens files with: no commas, one blank line.
    fn default() -> Self {
        Self {
            comma: false,
            blank_line: true,
        }
    }
}

/// Why a separator reformat could not be applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeparatorError {
    /// The text is not a valid CDN sequence, so its items cannot be located
    /// safely. The text was left untouched.
    InvalidCdn,
}

impl std::fmt::Display for SeparatorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SeparatorError::InvalidCdn => f.write_str("CDN 语法错误，无法调整顶层元素分隔方式"),
        }
    }
}

impl std::error::Error for SeparatorError {}

/// A byte-range replacement that moves the text to the requested style.
/// Ranges refer to the original text and are ordered, non-overlapping.
pub type SeparatorEdit = (Range<usize>, String);

/// Plan the edits that reformat the gaps between top-level items to `style`.
///
/// Returns an empty list when the text is blank, holds fewer than two
/// top-level items, or its gaps already match `style`. `Err(InvalidCdn)` is
/// returned for text that `cbor2` rejects, so callers never edit a document
/// whose item boundaries could be misread.
pub fn top_level_separator_edits(
    text: &str,
    style: SeparatorStyle,
) -> Result<Vec<SeparatorEdit>, SeparatorError> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    cbor2::cdn_sequence_to_vec(text).map_err(|_| SeparatorError::InvalidCdn)?;

    let items = top_level_items(text);
    if items.len() < 2 {
        return Ok(Vec::new());
    }

    let mut edits = Vec::new();
    for pair in items.windows(2) {
        let gap = pair[0].end..pair[1].start;
        let rendered = render_gap(&text[gap.clone()], style);
        if text[gap.clone()] != rendered {
            edits.push((gap, rendered));
        }
    }
    Ok(edits)
}

/// Apply [`top_level_separator_edits`] and return the reformatted text.
pub fn reformat_top_level_separators(
    text: &str,
    style: SeparatorStyle,
) -> Result<String, SeparatorError> {
    let edits = top_level_separator_edits(text, style)?;
    if edits.is_empty() {
        return Ok(text.to_owned());
    }

    let mut out = String::with_capacity(text.len());
    let mut copied = 0usize;
    for (range, replacement) in edits {
        out.push_str(&text[copied..range.start]);
        out.push_str(&replacement);
        copied = range.end;
    }
    out.push_str(&text[copied..]);
    Ok(out)
}

/// Read the separator style that the gaps of `text` currently use.
///
/// Returns `None` when `text` is not valid CDN, is blank, or holds fewer than
/// two top-level items (so there is no gap to inspect). For mixed gaps the
/// style reports a feature as present when any gap uses it, which matches how
/// the status bar toggles are applied: switching a feature off normalises all
/// gaps to its absence.
pub fn top_level_separator_style(text: &str) -> Option<SeparatorStyle> {
    if text.trim().is_empty() {
        return None;
    }
    cbor2::cdn_sequence_to_vec(text).ok()?;

    let items = top_level_items(text);
    if items.len() < 2 {
        return None;
    }

    let mut style = SeparatorStyle {
        comma: false,
        blank_line: false,
    };
    for pair in items.windows(2) {
        let gap = &text[pair[0].end..pair[1].start];
        let info = analyze_gap(gap);
        style.comma |= info.has_comma;
        style.blank_line |= info.blank_line;
    }
    Some(style)
}

// ---------------------------------------------------------------------------
// Gap analysis and rendering
// ---------------------------------------------------------------------------

struct GapInfo<'a> {
    has_comma: bool,
    /// True when some whitespace run outside comments holds two or more
    /// newlines, i.e. a visually empty line sits between items.
    blank_line: bool,
    /// Comments in source order, each flagged when it starts on the item's
    /// line (no newline before it inside the gap).
    comments: Vec<(&'a str, bool)>,
}

fn analyze_gap(gap: &str) -> GapInfo<'_> {
    let scanned = scan(gap);
    let mut info = GapInfo {
        has_comma: false,
        blank_line: false,
        comments: Vec::new(),
    };
    let mut cursor = 0usize;
    let mut seen_newline = false;

    for token in scanned.tokens() {
        let Some(lexeme) = gap.get(token.start..token.end) else {
            continue;
        };
        note_whitespace(&gap[cursor..token.start], &mut info, &mut seen_newline);
        match token.kind {
            TokenKind::Comment => {
                info.comments.push((lexeme, !seen_newline));
                if lexeme.contains('\n') {
                    seen_newline = true;
                }
                cursor = token.end;
            }
            TokenKind::Delimiter => {
                if lexeme == "," {
                    info.has_comma = true;
                }
                cursor = token.end;
            }
            _ => {}
        }
    }
    note_whitespace(&gap[cursor..], &mut info, &mut seen_newline);
    info
}

/// Account for a whitespace run between two tokens of a gap.
fn note_whitespace(slice: &str, info: &mut GapInfo<'_>, seen_newline: &mut bool) {
    let newlines = slice.bytes().filter(|&b| b == b'\n').count();
    if newlines >= 2 {
        info.blank_line = true;
    }
    if newlines > 0 {
        *seen_newline = true;
    }
}

/// Render the gap between two adjacent items for `style`, keeping comments.
fn render_gap(gap: &str, style: SeparatorStyle) -> String {
    let info = analyze_gap(gap);
    let mut out = String::new();
    if style.comma {
        out.push(',');
    }

    // Comments that sat on the previous item's line stay there, after the
    // comma; comments that had their own line stay on lines of their own.
    for (comment, inline) in &info.comments {
        if *inline {
            out.push(' ');
            out.push_str(comment);
        }
    }
    out.push('\n');
    for (comment, inline) in &info.comments {
        if !*inline {
            out.push_str(comment);
            out.push('\n');
        }
    }
    if style.blank_line {
        out.push('\n');
    }
    out
}

// ---------------------------------------------------------------------------
// Top-level item boundaries
// ---------------------------------------------------------------------------

fn is_open_bracket(lexeme: &str) -> bool {
    matches!(lexeme, "[" | "{" | "(" | "<<")
}

fn is_close_bracket(lexeme: &str) -> bool {
    matches!(lexeme, "]" | "}" | ")" | ">>")
}

fn is_plain_uint(lexeme: &str) -> bool {
    !lexeme.is_empty() && lexeme.bytes().all(|b| b.is_ascii_digit())
}

/// Byte ranges of the top-level items in `text`.
///
/// The caller is expected to have validated `text` with `cbor2` first; on
/// valid CDN the lexer tokens describe every item without ambiguity.
fn top_level_items(text: &str) -> Vec<Range<usize>> {
    let scanned = scan(text);
    let tokens = scanned.tokens();
    let mut items = Vec::new();
    let mut index = 0usize;

    while index < tokens.len() {
        let token = tokens[index];
        match token.kind {
            // Noise between top-level items: comments, delimiters and stray
            // indicators can never start an item.
            TokenKind::Comment | TokenKind::Delimiter | TokenKind::Indicator => {
                index += 1;
                continue;
            }
            _ => {}
        }

        let start = token.start;
        let end = consume_item(text, tokens, &mut index);
        if end > start {
            items.push(start..end);
        }
    }
    items
}

/// Consume one top-level item starting at `tokens[*index]`, leaving `*index`
/// just past the item, and return its end offset.
fn consume_item(text: &str, tokens: &[Token], index: &mut usize) -> usize {
    let mut end = tokens[*index].start;

    while *index < tokens.len() {
        let token = tokens[*index];
        let lexeme = &text[token.start..token.end];
        match token.kind {
            // A prefix token (`h`, `dt`, `simple`, a tag number, ...) is only
            // part of the item when its argument follows; keep consuming.
            TokenKind::Extension | TokenKind::Tag => {
                end = token.end;
                *index += 1;
            }
            TokenKind::Number => {
                end = token.end;
                *index += 1;
                // An encoding indicator may sit between a tag number and its
                // opening parenthesis: `1_0(2)`.
                while *index < tokens.len() && tokens[*index].kind == TokenKind::Indicator {
                    if tokens[*index].start != end {
                        break;
                    }
                    end = tokens[*index].end;
                    *index += 1;
                }
                let next_is_paren = *index < tokens.len()
                    && tokens[*index].kind == TokenKind::Bracket
                    && &text[tokens[*index].start..tokens[*index].end] == "(";
                if is_plain_uint(lexeme) && next_is_paren {
                    // Tag: the parenthesised item is consumed next.
                    continue;
                }
                break;
            }
            TokenKind::Boolean | TokenKind::Constant => {
                end = token.end;
                *index += 1;
                break;
            }
            // A quoted string with escapes is split into adjacent Str /
            // Escape pieces; glue them back into one literal.
            TokenKind::Str | TokenKind::Escape | TokenKind::Property => {
                while *index < tokens.len() {
                    let piece = tokens[*index];
                    match piece.kind {
                        TokenKind::Str | TokenKind::Escape | TokenKind::Property
                            if piece.start == end =>
                        {
                            end = piece.end;
                            *index += 1;
                        }
                        TokenKind::Indicator if piece.start == end => {
                            end = piece.end;
                            *index += 1;
                        }
                        _ => break,
                    }
                }
                break;
            }
            TokenKind::Bracket if is_open_bracket(lexeme) => {
                end = consume_group(text, tokens, index);
                // Some items carry an indicator after their closing bracket
                // (`<<1, 2>>_1`).
                while *index < tokens.len()
                    && tokens[*index].kind == TokenKind::Indicator
                    && tokens[*index].start == end
                {
                    end = tokens[*index].end;
                    *index += 1;
                }
                break;
            }
            _ => break,
        }
    }
    end
}

/// Consume a balanced bracket group whose opener is at `tokens[*index]`.
fn consume_group(text: &str, tokens: &[Token], index: &mut usize) -> usize {
    let mut depth = 0usize;
    let mut end = tokens[*index].start;

    while *index < tokens.len() {
        let token = tokens[*index];
        if token.kind == TokenKind::Bracket {
            let lexeme = &text[token.start..token.end];
            if is_open_bracket(lexeme) {
                depth += 1;
            } else if is_close_bracket(lexeme) {
                depth = depth.saturating_sub(1);
            }
            end = token.end;
            *index += 1;
            if depth == 0 {
                break;
            }
        } else {
            end = token.end;
            *index += 1;
        }
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(text: &str) -> Vec<u8> {
        cbor2::cdn_sequence_to_vec(text).expect("test text must be valid CDN")
    }

    fn style(comma: bool, blank_line: bool) -> SeparatorStyle {
        SeparatorStyle { comma, blank_line }
    }

    const PRETTY: &str = "{\n  \"id\": 1\n}\n\n[1, 2]\n\n10";

    #[test]
    fn default_pretty_text_is_detected_and_unchanged() {
        let detected = top_level_separator_style(PRETTY).unwrap();
        assert_eq!(detected, style(false, true));
        assert_eq!(
            reformat_top_level_separators(PRETTY, detected).unwrap(),
            PRETTY
        );
        assert!(top_level_separator_edits(PRETTY, detected).unwrap().is_empty());
    }

    #[test]
    fn comma_and_blank_line_combinations_keep_the_same_bytes() {
        let expected = bytes(PRETTY);
        let cases = [
            (style(true, true), "{\n  \"id\": 1\n},\n\n[1, 2],\n\n10"),
            (style(true, false), "{\n  \"id\": 1\n},\n[1, 2],\n10"),
            (style(false, false), "{\n  \"id\": 1\n}\n[1, 2]\n10"),
            (style(false, true), PRETTY),
        ];
        for (target, want) in cases {
            let edited = reformat_top_level_separators(PRETTY, target).unwrap();
            assert_eq!(edited, want, "style {target:?}");
            assert_eq!(bytes(&edited), expected, "bytes changed for {target:?}");
            assert_eq!(top_level_separator_style(&edited), Some(target));
        }
    }

    #[test]
    fn nested_containers_and_multiline_items_are_not_touched() {
        let text = "[\n  1,\n  2\n]\n\n{\n  \"a\": [\n    3,\n    4\n  ]\n}";
        let edited = reformat_top_level_separators(text, style(true, false)).unwrap();
        assert_eq!(
            edited,
            "[\n  1,\n  2\n],\n{\n  \"a\": [\n    3,\n    4\n  ]\n}"
        );
        assert_eq!(bytes(&edited), bytes(text));
    }

    #[test]
    fn tags_extensions_indicators_and_streams_are_recognised_as_items() {
        let items = [
            "1_0(2)",
            "h'00'",
            "b64'AAAA'",
            "dt'2026-12-31T12:00:00Z'",
            "ip'192.0.2.1'",
            "simple(5)",
            "(_ \"a\", \"b\")",
            "<<1, 2>>",
            "-1.5_1",
            "\"a\\nb\"",
            "true",
            "1.5e3",
            "0x1p2",
            "NaN",
            "`raw`",
        ];
        let text = items.join("\n\n");
        let ranges = top_level_items(&text);
        let got: Vec<&str> = ranges.iter().map(|r| &text[r.clone()]).collect();
        assert_eq!(got, items);

        let styled = reformat_top_level_separators(&text, style(true, false)).unwrap();
        assert_eq!(bytes(&styled), bytes(&text));
        assert_eq!(top_level_separator_style(&styled), Some(style(true, false)));
    }

    #[test]
    fn space_separated_items_on_one_line_are_split() {
        let text = "1 2 3";
        assert_eq!(top_level_separator_style(text), Some(style(false, false)));
        let styled = reformat_top_level_separators(text, style(true, true)).unwrap();
        assert_eq!(styled, "1,\n\n2,\n\n3");
        assert_eq!(bytes(&styled), bytes(text));
        assert_eq!(top_level_separator_style(&styled), Some(style(true, true)));
    }

    #[test]
    fn comments_in_gaps_are_preserved() {
        // Trailing comment on the first item's line stays inline.
        let text = "1 # first\n\n2";
        assert_eq!(top_level_separator_style(text), Some(style(false, true)));
        let styled = reformat_top_level_separators(text, style(true, true)).unwrap();
        assert_eq!(styled, "1, # first\n\n2");
        assert_eq!(bytes(&styled), bytes(text));

        // A comment on its own line is not a blank line.
        let text = "1\n# between\n2";
        assert_eq!(top_level_separator_style(text), Some(style(false, false)));
        let styled = reformat_top_level_separators(text, style(true, true)).unwrap();
        assert_eq!(styled, "1,\n# between\n\n2");
        assert_eq!(bytes(&styled), bytes(text));
        assert_eq!(top_level_separator_style(&styled), Some(style(true, true)));

        // Blank line before a comment also counts as a blank line.
        let text = "1\n\n# note\n2";
        assert_eq!(top_level_separator_style(text), Some(style(false, true)));
        let styled = reformat_top_level_separators(text, style(false, false)).unwrap();
        assert_eq!(styled, "1\n# note\n2");
        assert_eq!(bytes(&styled), bytes(text));
    }

    #[test]
    fn blank_text_single_item_and_invalid_text() {
        assert!(top_level_separator_edits("", style(true, true)).unwrap().is_empty());
        assert_eq!(top_level_separator_style("  \n "), None);

        assert!(top_level_separator_edits("{\n  \"a\": 1\n}", style(true, true))
            .unwrap()
            .is_empty());
        assert_eq!(top_level_separator_style("[1, 2, 3]"), None);

        assert_eq!(
            top_level_separator_edits("[1, 2", style(true, true)),
            Err(SeparatorError::InvalidCdn)
        );
        assert_eq!(top_level_separator_style("[1, 2"), None);
    }
}
