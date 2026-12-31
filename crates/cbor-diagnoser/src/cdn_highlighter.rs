//! Adapter that plugs the CDN lexer from `cbor-diagnoser-core` into GPUI Kit's
//! editor as an [`InputHighlighter`].
//!
//! The editor asks a highlighter for four things, all answered from one
//! [`CdnScan`] of the current buffer:
//!
//! - syntax colours (`styles`), by mapping [`TokenKind`] onto the semantic
//!   style names of the active [`HighlightTheme`](gpui_kit::component::Theme)
//! - fold candidates (`fold_ranges`), one per multi-line bracket pair
//! - string/comment spans (`syntax_contexts`), so bracket matching and
//!   auto-closing ignore brackets inside literals and comments
//!
//! Scanning is linear and error-tolerant, so every edit simply rescans the
//! buffer. That keeps the adapter stateless apart from the last scan and the
//! fallback colours captured from the theme at update time.

use std::ops::Range;
use std::rc::Rc;

use cbor_diagnoser_core::cdn_syntax::{self, CdnScan, ContextKind, TokenKind};
use gpui_kit::component::input::language_config::LanguageConfig;
use gpui_kit::component::input::{
    AutoClosingPair, BracketPair, EditorState, FoldRange, HighlightStyleResolver, InputEdit,
    InputHighlighter, InputHighlighterFactory, Rope, SyntaxContext, set_language_config,
};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::*;

/// Language name the editor is put in to select this highlighter.
pub const LANGUAGE: &str = "cbor-cdn";

/// Builds the highlighter for editors whose language is [`LANGUAGE`].
pub fn factory() -> InputHighlighterFactory {
    Rc::new(|language| {
        if language == LANGUAGE {
            Some(Box::new(CdnHighlighter::default()) as Box<dyn InputHighlighter>)
        } else {
            None
        }
    })
}

/// Register CDN editing rules: bracket pairing for matching, plus the
/// auto-closing pairs that only fire in code, not inside strings or comments.
pub fn init(cx: &mut App) {
    let code_only = [SyntaxContext::String, SyntaxContext::Comment];
    let config = LanguageConfig::default()
        .brackets([
            BracketPair::new("(", ")"),
            BracketPair::new("[", "]"),
            BracketPair::new("{", "}"),
            BracketPair::new("<<", ">>"),
        ])
        .auto_closing_pairs([
            AutoClosingPair::new("(", ")").not_in(code_only),
            AutoClosingPair::new("[", "]").not_in(code_only),
            AutoClosingPair::new("{", "}").not_in(code_only),
            AutoClosingPair::new("\"", "\"").not_in(code_only),
            AutoClosingPair::new("'", "'").not_in(code_only),
        ]);
    set_language_config(LANGUAGE, config, cx);
}

/// Highlighter state: the most recent scan plus the punctuation colour to use
/// when the active theme defines no style for punctuation.
#[derive(Default)]
pub struct CdnHighlighter {
    scan: CdnScan,
    punctuation: Option<Hsla>,
}

impl CdnHighlighter {
    fn rescan(&mut self, text: &Rope) {
        self.scan = scan_rope(text);
    }
}

impl InputHighlighter for CdnHighlighter {
    fn language(&self) -> SharedString {
        SharedString::from(LANGUAGE)
    }

    fn update(
        &mut self,
        _edit: Option<InputEdit>,
        text: &Rope,
        _folding: bool,
        _window: &mut Window,
        cx: &mut Context<EditorState>,
    ) {
        self.rescan(text);
        // `styles` only receives a resolver, so the fallback for styles the
        // theme leaves undefined is captured here while the theme is reachable.
        self.punctuation = Some(cx.theme().muted_foreground);
    }

    fn update_batch(
        &mut self,
        edits: &[(InputEdit, Rope)],
        folding: bool,
        window: &mut Window,
        cx: &mut Context<EditorState>,
    ) {
        // The scan is over the whole buffer, so only the final text matters.
        if let Some((_, text)) = edits.last() {
            self.update(None, text, folding, window, cx);
        }
    }

    fn styles(
        &self,
        range: &Range<usize>,
        resolver: &dyn HighlightStyleResolver,
    ) -> Vec<(Range<usize>, HighlightStyle)> {
        let mut runs = RunBuilder::default();
        if range.start >= range.end {
            return runs.runs;
        }

        let mut cursor = range.start;
        let first = self
            .scan
            .tokens()
            .partition_point(|token| token.end <= range.start);
        for token in &self.scan.tokens()[first..] {
            if token.start >= range.end {
                break;
            }
            // Clip to the requested range and skip anything a stale scan could
            // put behind the cursor, so runs stay ordered and disjoint.
            let start = token.start.max(cursor);
            let end = token.end.min(range.end);
            if end <= start {
                continue;
            }
            if cursor < start {
                runs.push(cursor..start, HighlightStyle::default());
            }
            runs.push(start..end, style_for(token.kind, resolver, self.punctuation));
            cursor = end;
        }
        if cursor < range.end {
            runs.push(cursor..range.end, HighlightStyle::default());
        }
        runs.runs
    }

    fn fold_ranges(&self, text: &Rope) -> Vec<FoldRange> {
        if self.scan.len() == text.len() {
            return editor_folds(&self.scan);
        }
        // The buffer changed without an `update` reaching us: scan on demand
        // rather than report folds for lines that no longer exist.
        editor_folds(&scan_rope(text))
    }

    fn syntax_contexts(&self, range: &Range<usize>) -> Option<Vec<(Range<usize>, SyntaxContext)>> {
        Some(
            self.scan
                .contexts_in(range)
                .into_iter()
                .map(|(range, kind)| {
                    let context = match kind {
                        ContextKind::String => SyntaxContext::String,
                        ContextKind::Comment => SyntaxContext::Comment,
                    };
                    (range, context)
                })
                .collect(),
        )
    }
}

fn scan_rope(text: &Rope) -> CdnScan {
    let mut content = String::with_capacity(text.len());
    for chunk in text.chunks() {
        content.push_str(chunk);
    }
    cdn_syntax::scan(&content)
}

fn editor_folds(scan: &CdnScan) -> Vec<FoldRange> {
    scan.folds()
        .iter()
        .filter(|fold| fold.start_line < fold.end_line)
        .map(|fold| FoldRange::new(fold.start_line, fold.end_line))
        .collect()
}

/// Resolve the style of a token kind against the active theme.
///
/// Each kind lists semantic names from most to least specific. The resolver
/// falls back along a name's dot-separated prefixes itself, so the extra
/// entries only cover themes that omit a whole family. Punctuation is not
/// defined by the default theme; it falls back to the muted foreground colour
/// captured in [`CdnHighlighter::update`].
fn style_for(
    kind: TokenKind,
    resolver: &dyn HighlightStyleResolver,
    punctuation: Option<Hsla>,
) -> HighlightStyle {
    let names: &[&str] = match kind {
        TokenKind::Comment => &["comment"],
        TokenKind::Str => &["string"],
        TokenKind::Escape => &["string.escape", "string"],
        TokenKind::Property => &["property", "string.special.symbol", "string"],
        TokenKind::Number => &["number"],
        TokenKind::Tag => &["tag", "constructor", "number"],
        TokenKind::Boolean => &["boolean", "constant"],
        TokenKind::Constant => &["constant", "boolean"],
        TokenKind::Extension => &["function", "constructor", "keyword"],
        TokenKind::Indicator => &["attribute", "operator", "keyword"],
        TokenKind::Bracket => &["punctuation.bracket", "punctuation"],
        TokenKind::Delimiter => &["punctuation.delimiter", "punctuation"],
    };
    for name in names {
        if let Some(style) = resolver.style(name) {
            return style;
        }
    }
    match (kind, punctuation) {
        (TokenKind::Bracket | TokenKind::Delimiter, Some(color)) => HighlightStyle {
            color: Some(color),
            ..HighlightStyle::default()
        },
        _ => HighlightStyle::default(),
    }
}

/// Collects ordered runs that together cover a byte range, merging neighbours
/// that carry the same style.
#[derive(Default)]
struct RunBuilder {
    runs: Vec<(Range<usize>, HighlightStyle)>,
}

impl RunBuilder {
    fn push(&mut self, range: Range<usize>, style: HighlightStyle) {
        if range.start >= range.end {
            return;
        }
        if let Some((last_range, last_style)) = self.runs.last_mut()
            && last_range.end == range.start
            && *last_style == style
        {
            last_range.end = range.end;
            return;
        }
        self.runs.push((range, style));
    }
}

#[cfg(test)]
mod tests {
    // Import explicitly instead of `use super::*`: the parent module
    // glob-imports `gpui_kit::*`, whose `test` attribute macro would otherwise
    // shadow the built-in `#[test]` here.
    use cbor_diagnoser_core::cdn_syntax;
    use gpui_kit::component::input::{FoldRange, HighlightStyleResolver, Rope, SyntaxContext};
    use gpui_kit::{HighlightStyle, Hsla};

    use std::ops::Range;

    use super::{CdnHighlighter, InputHighlighter};

    /// Resolver with a fixed palette: one colour per defined name.
    struct Palette;

    const COLOR_COMMENT: Hsla = Hsla {
        h: 0.1,
        s: 0.5,
        l: 0.5,
        a: 1.0,
    };
    const COLOR_STRING: Hsla = Hsla {
        h: 0.2,
        s: 0.5,
        l: 0.5,
        a: 1.0,
    };
    const COLOR_NUMBER: Hsla = Hsla {
        h: 0.3,
        s: 0.5,
        l: 0.5,
        a: 1.0,
    };
    const COLOR_KEYWORD: Hsla = Hsla {
        h: 0.4,
        s: 0.5,
        l: 0.5,
        a: 1.0,
    };
    const COLOR_ATTRIBUTE: Hsla = Hsla {
        h: 0.5,
        s: 0.5,
        l: 0.5,
        a: 1.0,
    };
    const COLOR_FUNCTION: Hsla = Hsla {
        h: 0.6,
        s: 0.5,
        l: 0.5,
        a: 1.0,
    };
    const COLOR_TAG: Hsla = Hsla {
        h: 0.7,
        s: 0.5,
        l: 0.5,
        a: 1.0,
    };

    impl HighlightStyleResolver for Palette {
        fn style(&self, name: &str) -> Option<HighlightStyle> {
            let color = match name {
                "comment" => COLOR_COMMENT,
                "string" | "string.escape" => COLOR_STRING,
                "number" | "boolean" | "constant" => COLOR_NUMBER,
                "keyword" => COLOR_KEYWORD,
                "attribute" => COLOR_ATTRIBUTE,
                "function" => COLOR_FUNCTION,
                "tag" => COLOR_TAG,
                _ => return None,
            };
            Some(HighlightStyle {
                color: Some(color),
                ..HighlightStyle::default()
            })
        }
    }

    const MUTED: Hsla = Hsla {
        h: 0.0,
        s: 0.0,
        l: 0.45,
        a: 1.0,
    };

    fn highlighter(text: &str) -> CdnHighlighter {
        CdnHighlighter {
            scan: cdn_syntax::scan(text),
            punctuation: Some(MUTED),
        }
    }

    fn color_of(runs: &[(Range<usize>, HighlightStyle)], offset: usize) -> Option<Hsla> {
        runs.iter()
            .find(|(range, _)| range.contains(&offset))
            .and_then(|(_, style)| style.color)
    }

    /// Runs must be ordered, non-overlapping and cover `range` exactly.
    fn assert_covers(runs: &[(Range<usize>, HighlightStyle)], range: Range<usize>) {
        let mut cursor = range.start;
        for (run, _) in runs {
            assert_eq!(run.start, cursor, "gap or overlap in {runs:?}");
            assert!(run.end > run.start);
            cursor = run.end;
        }
        assert_eq!(cursor, range.end, "runs stop short of {range:?}");
    }

    #[test]
    fn runs_cover_the_requested_range_and_pick_semantic_colours() {
        let text = "{\n  \"name\": \"demo\",\n  \"n\": 12,\n  \"ok\": true\n}\n";
        let highlighter = highlighter(text);
        let all = highlighter.styles(&(0..text.len()), &Palette);
        assert_covers(&all, 0..text.len());

        let key = text.find("\"name\"").unwrap();
        assert_eq!(color_of(&all, key), Some(COLOR_STRING), "property falls back to string");
        let value = text.find("\"demo\"").unwrap();
        assert_eq!(color_of(&all, value + 1), Some(COLOR_STRING));
        let number = text.find("12").unwrap();
        assert_eq!(color_of(&all, number), Some(COLOR_NUMBER));
        let boolean = text.find("true").unwrap();
        assert_eq!(color_of(&all, boolean), Some(COLOR_NUMBER));
        let brace = 0;
        assert_eq!(color_of(&all, brace), Some(MUTED), "undefined punctuation uses the fallback");
        let whitespace = text.find("  \"name").unwrap();
        assert_eq!(color_of(&all, whitespace), None, "gaps stay unstyled");
    }

    #[test]
    fn a_range_cutting_through_tokens_is_clipped_exactly() {
        let text = "\"alpha\" /* note */ 5\n";
        let highlighter = highlighter(text);
        for range in [0..1, 2..9, 7..18, 3..text.len(), text.len()..text.len(), 5..5] {
            let runs = highlighter.styles(&range, &Palette);
            if range.is_empty() {
                assert!(runs.is_empty());
            } else {
                assert_covers(&runs, range.clone());
            }
        }
        // Inside the middle of the string literal.
        let runs = highlighter.styles(&(2..5), &Palette);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].1.color, Some(COLOR_STRING));
        // A range past the scanned text (a stale scan) still covers the range.
        let stale = highlighter.styles(&(0..text.len() + 10), &Palette);
        assert_covers(&stale, 0..text.len() + 10);
    }

    #[test]
    fn tokens_map_to_distinct_styles_across_categories() {
        let text = "1(\"x\") 24(h'01') [_ 1.5_2] simple(7) # c\n";
        let highlighter = highlighter(text);
        let runs = highlighter.styles(&(0..text.len()), &Palette);
        assert_covers(&runs, 0..text.len());
        assert_eq!(color_of(&runs, 0), Some(COLOR_TAG));
        let x = text.find("\"x\"").unwrap();
        assert_eq!(color_of(&runs, x), Some(COLOR_STRING));
        let h = text.find("h'").unwrap();
        assert_eq!(color_of(&runs, h), Some(COLOR_FUNCTION));
        let indicator = text.find('_').unwrap();
        assert_eq!(color_of(&runs, indicator), Some(COLOR_ATTRIBUTE));
        let simple = text.find("simple").unwrap();
        assert_eq!(color_of(&runs, simple), Some(COLOR_FUNCTION));
        let comment = text.find("# c").unwrap();
        assert_eq!(color_of(&runs, comment), Some(COLOR_COMMENT));
    }

    #[test]
    fn folds_are_reported_as_editor_fold_ranges() {
        let text = "{\n  \"a\": [\n    1,\n    2\n  ]\n}\n";
        let highlighter = highlighter(text);
        let rope = Rope::from(text);
        let folds = highlighter.fold_ranges(&rope);
        assert_eq!(
            folds,
            vec![FoldRange::new(0, 6), FoldRange::new(1, 5)]
        );
        // Same answer when the cached scan does not match the buffer.
        let other = Rope::from("[\n  1,\n  2\n]\n");
        assert_eq!(highlighter.fold_ranges(&other), vec![FoldRange::new(0, 4)]);
    }

    #[test]
    fn syntax_contexts_mark_strings_and_comments_only() {
        let text = "{\"k\": \"a#b\"} # tail";
        let highlighter = highlighter(text);
        let contexts = highlighter.syntax_contexts(&(0..text.len())).unwrap();
        let key = text.find("\"k\"").unwrap();
        let value = text.find("\"a#b\"").unwrap();
        let comment = text.find("# tail").unwrap();
        assert_eq!(
            contexts,
            vec![
                (key..key + 3, SyntaxContext::String),
                (value..value + 5, SyntaxContext::String),
                (comment..text.len(), SyntaxContext::Comment),
            ]
        );
        // The hash inside the string is not a comment and braces are code.
        let inside = highlighter.syntax_contexts(&(value + 1..value + 2)).unwrap();
        assert_eq!(inside, vec![(value + 1..value + 2, SyntaxContext::String)]);
        let brace = highlighter.syntax_contexts(&(0..1)).unwrap();
        assert!(brace.is_empty());
    }
}
