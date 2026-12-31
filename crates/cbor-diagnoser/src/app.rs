use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use cbor_diagnoser_core::cdn_format::{
    SeparatorStyle, top_level_separator_edits, top_level_separator_style,
};
use cbor_diagnoser_core::{
    CdnDiagnostic, Compression, Document, Error, diagnose_cdn, save_document,
};
use gpui_kit::base::input::{Diagnostic, DiagnosticSeverity};
use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
use gpui_kit::component::input::{
    Editor, EditorState, InputEvent, Position, TabSize, default_context_menu,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::cdn_highlighter;

actions!(cbor_diagnoser, [OpenFile, SaveFile, SaveAsFile, ToggleSoftWrap]);

pub const APP_TITLE: &str = "CBOR Diagnoser";

/// The 256 px brand icon, embedded in the binary and decoded once on first use.
/// The same artwork is compiled into the `.exe` as its Windows icon (see
/// `assets/icon.ico` and `build.rs`).
fn brand_icon() -> Arc<Image> {
    static ICON: OnceLock<Arc<Image>> = OnceLock::new();
    ICON.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../assets/icon.png").to_vec(),
        ))
    })
    .clone()
}

const READY_STATUS: &str =
    "就绪 · 打开 CBOR sequence 文件（按钮、Ctrl+O，或把文件拖进窗口），或直接在编辑区输入 CDN（Ctrl+S 保存）";
const PLACEHOLDER: &str = "在此输入 CDN（Concise Diagnostic Notation）序列，或点击“打开”选择、或直接把 .cbor / .cbor-seq 文件（支持 .gz / .zst 压缩）拖进窗口。\n\n顶层数据项之间可用换行或逗号分隔，例如：\n\n{\"id\": 1, \"payload\": h'deadbeef'}\n[1, 2, 3]\n\n支持显式编码指示器，例如 1_0、[_ 1, 2]、1.5_2。";

/// Wait this long after the last keystroke before re-checking the CDN text, so
/// typing does not re-parse the whole buffer on every character.
const DIAGNOSTIC_DEBOUNCE: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, PartialEq, Eq)]
enum StatusKind {
    Info,
    Success,
    Error,
}

struct Status {
    kind: StatusKind,
    message: String,
}

impl Status {
    fn info(message: impl Into<String>) -> Self {
        Self {
            kind: StatusKind::Info,
            message: message.into(),
        }
    }

    fn success(message: impl Into<String>) -> Self {
        Self {
            kind: StatusKind::Success,
            message: message.into(),
        }
    }

    fn error(message: impl Into<String>) -> Self {
        Self {
            kind: StatusKind::Error,
            message: message.into(),
        }
    }
}

pub struct AppView {
    editor: Entity<EditorState>,
    doc: Option<Document>,
    path: Option<PathBuf>,
    dirty: bool,
    status: Status,
    cursor_line: u32,
    cursor_column: u32,
    /// Whether long lines wrap at the editor width instead of scrolling
    /// horizontally. This is a view setting only: it never touches the text.
    soft_wrap: bool,
    /// Separator style currently used between top-level items in the editor
    /// text. Mirrors the text (refreshed when the text changes) and drives
    /// the checkmarks of the status-bar separator menu.
    separator: SeparatorStyle,
    /// True while a platform file drag hovers the window; shows the
    /// "release to open" overlay. Driven by the synthetic mouse moves a
    /// platform file drag produces (see `render`).
    drop_hover: bool,
    /// Bumped on every text change so a debounced validation result computed
    /// for an older buffer is discarded instead of being painted.
    validation_generation: u64,
    /// True while a native open / save-as dialog is on screen, so repeated
    /// clicks or shortcuts cannot stack several dialogs on top of each other.
    dialog_in_flight: bool,
    _subscriptions: Vec<Subscription>,
}

impl AppView {
    pub fn new(initial_path: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let editor = cx.new(|cx| {
            // Select the CDN language before installing the highlighter factory
            // so the first render creates our highlighter for this editor.
            let mut state = EditorState::new(window, cx)
                .language(cdn_highlighter::LANGUAGE)
                .line_number(true)
                .indent_guides(true)
                .folding(true)
                .auto_close(true)
                .soft_wrap(true)
                .tab_size(TabSize {
                    tab_size: 2,
                    hard_tabs: false,
                })
                .default_value("")
                .placeholder(PLACEHOLDER);
            state.set_highlighter_factory(cdn_highlighter::factory(), cx);

            // Folded blocks hide their closing bracket line, so mark the
            // collapsed line with a pill that also unfolds it on click.
            let pill_bg = cx.theme().muted;
            let pill_fg = cx.theme().muted_foreground;
            let pill_radius = cx.theme().radius;
            state.set_fold_placeholder_renderer(
                Some(Rc::new(move |_line| {
                    div()
                        .ml_1()
                        .px_1()
                        .rounded(pill_radius)
                        .bg(pill_bg)
                        .text_xs()
                        .text_color(pill_fg)
                        .child("⋯")
                        .into_any_element()
                })),
                cx,
            );
            state
        });

        let subscription = cx.subscribe_in(
            &editor,
            window,
            |this: &mut Self, editor, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.on_editor_change(editor.clone(), window, cx);
                }
            },
        );

        let mut this = Self {
            editor,
            doc: None,
            path: None,
            dirty: false,
            status: Status::info(READY_STATUS),
            cursor_line: 1,
            cursor_column: 1,
            soft_wrap: true,
            separator: SeparatorStyle::default(),
            drop_hover: false,
            validation_generation: 0,
            dialog_in_flight: false,
            _subscriptions: vec![subscription],
        };

        if let Some(path) = initial_path {
            this.load_path(path, window, cx);
        }

        let editor_for_focus = this.editor.clone();
        window.defer(cx, move |window, cx| {
            editor_for_focus.update(cx, |state, cx| state.focus(window, cx));
        });

        this
    }

    fn current_text(&self, cx: &App) -> String {
        self.editor.read(cx).value().to_string()
    }

    fn is_dirty_text(&self, text: &str) -> bool {
        match &self.doc {
            Some(doc) => doc.text() != text,
            None => !text.is_empty(),
        }
    }

    fn focus_editor(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |state, cx| state.focus(window, cx));
    }

    /// Toggle soft wrap. Only the display changes; the buffer text, the dirty
    /// state and the bytes written on save are unaffected.
    fn set_soft_wrap(&mut self, wrap: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.soft_wrap == wrap {
            return;
        }
        self.soft_wrap = wrap;
        self.editor
            .update(cx, |state, cx| state.set_soft_wrap(wrap, window, cx));
        self.focus_editor(window, cx);
        cx.notify();
    }

    fn toggle_soft_wrap(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_soft_wrap(!self.soft_wrap, window, cx);
    }

    /// Apply one choice of the top-level separator switch.
    ///
    /// Only the gaps between adjacent top-level items are rewritten (as one
    /// undoable edit); the items themselves keep their text. Invalid CDN is
    /// left untouched and the precise parse error is reported instead.
    fn set_separator_style(
        &mut self,
        style: SeparatorStyle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if style == self.separator {
            // Clicking the already active choice only closes the menu.
            self.focus_editor(window, cx);
            cx.notify();
            return;
        }
        let text = self.current_text(cx);
        match top_level_separator_edits(&text, style) {
            Ok(edits) => {
                if edits.is_empty() {
                    // Fewer than two top-level items (or a blank document):
                    // no gap exists yet. Remember the choice for the menu.
                    self.separator = style;
                    self.status =
                        Status::info("当前顶层数据项不足 2 个，还没有可调整的分隔方式");
                } else {
                    self.editor.update(cx, |state, cx| {
                        // `replace_ranges` turns every edit into its own
                        // cursor; memo the caret's byte offset, map it across
                        // the gap rewrites and restore it as the only cursor.
                        let caret = map_caret_offset(state.cursor(), &edits);
                        state.replace_ranges(edits, window, cx);
                        state.set_selected_range(caret..caret, cx);
                    });
                    self.separator = style;
                }
                self.focus_editor(window, cx);
                cx.notify();
            }
            Err(_) => {
                let message = match diagnose_cdn(&text) {
                    Some(diagnostic) => format!(
                        "CDN 错误（第 {} 行，第 {} 列）：{} · 修正后才能调整分隔方式",
                        diagnostic.line, diagnostic.column, diagnostic.message
                    ),
                    None => "CDN 语法错误 · 修正后才能调整分隔方式".to_owned(),
                };
                self.report_error("无法调整分隔方式", message, window, cx);
                self.focus_editor(window, cx);
            }
        }
    }

    fn sync_title(&self, window: &mut Window) {
        let name = self
            .path
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "未命名".to_owned());
        let marker = if self.dirty { "● " } else { "" };
        window.set_window_title(&format!("{marker}{name} — {APP_TITLE}"));
    }

    fn report_error(
        &mut self,
        title: &str,
        message: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.status = Status::error(message.clone());
        let title = title.to_owned();
        // Notifications live on the component window state, which does not
        // exist yet while `AppView::new` is building the window (for example
        // when the path passed on the command line cannot be opened). Defer
        // the toast so the in-memory error status still shows immediately and
        // the notification appears as soon as the root is mounted.
        window.defer(cx, move |window, cx| {
            window.push_notification(Notification::error(message).title(title), cx);
        });
        cx.notify();
    }

    /// Schedule a debounced, off-thread CDN check for the current text.
    ///
    /// The editor already clears its diagnostics on every edit, so the previous
    /// squiggle disappears as soon as the user types; the new verdict arrives
    /// once typing pauses. Validation runs on the background executor and is
    /// applied back on the UI thread, where `validation_generation` discards
    /// results computed for text that has since changed.
    fn schedule_diagnostics(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.validation_generation = self.validation_generation.wrapping_add(1);
        let generation = self.validation_generation;
        let text = self.current_text(cx);

        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(DIAGNOSTIC_DEBOUNCE).await;
            let still_current = this
                .update(cx, |this, _| this.validation_generation == generation)
                .unwrap_or(false);
            if !still_current {
                return;
            }
            let (diagnostic, separator) = cx
                .background_executor()
                .spawn(async move {
                    (diagnose_cdn(&text), top_level_separator_style(&text))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.validation_generation == generation {
                    this.apply_diagnostic(diagnostic, separator, cx);
                }
            });
        })
        .detach();
    }

    /// Paint `diagnostic` as a wavy underline in the editor (hovering it shows
    /// the message) and mirror the verdict in the status bar.
    fn apply_diagnostic(
        &mut self,
        diagnostic: Option<CdnDiagnostic>,
        separator: Option<SeparatorStyle>,
        cx: &mut Context<Self>,
    ) {
        // Keep the separator menu in step with hand edits and undo/redo.
        if let Some(separator) = separator {
            self.separator = separator;
        }
        self.editor.update(cx, |state, cx| {
            if let Some(set) = state.diagnostics_mut() {
                set.clear();
                if let Some(diagnostic) = &diagnostic {
                    let line = diagnostic.line.saturating_sub(1) as u32;
                    set.push(
                        Diagnostic::new(
                            Position::new(line, diagnostic.column.saturating_sub(1) as u32)
                                ..Position::new(
                                    line,
                                    diagnostic.end_column.saturating_sub(1) as u32,
                                ),
                            diagnostic.message.clone(),
                        )
                        .with_severity(DiagnosticSeverity::Error),
                    );
                }
            }
            // The hover popover is keyed to the previous diagnostic; drop it
            // so a fixed line cannot keep showing the old error message.
            state.clear_diagnostic_popover(cx);
            cx.notify();
        });

        match &diagnostic {
            Some(diagnostic) => {
                self.status = Status::error(format!(
                    "CDN 错误（第 {} 行，第 {} 列）：{} · 修正后才能保存",
                    diagnostic.line, diagnostic.column, diagnostic.message
                ));
            }
            // Clean edits report that saving is possible again. Text that
            // matches the disk keeps whatever success message load / save /
            // the dirty check produced; only an error is replaced when it
            // clears.
            None if self.dirty => {
                self.status = Status::success("已修改 · CDN 语法正确，按 Ctrl+S 保存");
            }
            None => {}
        }
        cx.notify();
    }

    fn on_editor_change(
        &mut self,
        editor: Entity<EditorState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let position = editor.read(cx).cursor_position();
        self.cursor_line = position.line + 1;
        self.cursor_column = position.character + 1;

        let text = editor.read(cx).value();
        let was_dirty = self.dirty;
        self.dirty = self.is_dirty_text(text.as_ref());

        match (&self.doc, self.dirty) {
            (_, true) => {
                self.status = Status::info("已修改，尚未写回文件 · 按 Ctrl+S 保存");
            }
            (Some(doc), false) => {
                let item_count = doc.item_count();
                let byte_count = doc.bytes().len();
                let note = container_note(doc.compression());
                self.status = Status::success(format!(
                    "与磁盘一致 · {item_count} 项 · {byte_count} 字节{note}"
                ));
            }
            (None, false) => {
                self.status = Status::info(READY_STATUS);
            }
        }

        if self.dirty != was_dirty {
            self.sync_title(window);
        }
        // Re-check the edited text; the verdict replaces the provisional
        // status above and paints (or clears) the inline squiggle.
        self.schedule_diagnostics(window, cx);
        cx.notify();
    }

    /// Open `path` into the editor. Returns whether the file could be read and
    /// decoded; on failure the current document is left untouched and the
    /// error is reported in the status bar and as a notification.
    fn load_path(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match Document::open(&path) {
            Ok(doc) => {
                let text = doc.text().to_owned();
                let item_count = doc.item_count();
                let byte_count = doc.bytes().len();
                let note = container_note(doc.compression());
                // Freshly opened text is always rendered with the default
                // style (no comma, blank line), unless the file holds fewer
                // than two items and has no gap to inspect.
                let separator = top_level_separator_style(&text).unwrap_or_default();

                self.editor
                    .update(cx, |state, cx| state.set_value(text, window, cx));
                self.doc = Some(doc);
                self.path = Some(path);
                self.dirty = false;
                self.separator = separator;
                self.cursor_line = 1;
                self.cursor_column = 1;
                self.status = Status::success(format!(
                    "已打开 · {item_count} 个顶层数据项 · {byte_count} 字节{note} · 未修改项将按原始字节写回"
                ));
                self.sync_title(window);
                self.focus_editor(window, cx);
                // Invalidate any pending check for the previous document; the
                // freshly opened text is validated again (it always passes,
                // since opening already re-encoded it).
                self.schedule_diagnostics(window, cx);
                cx.notify();
                true
            }
            Err(error) => {
                self.report_error("打开失败", error.to_string(), window, cx);
                self.focus_editor(window, cx);
                false
            }
        }
    }

    fn request_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.dirty {
            self.open_file_dialog(window, cx);
            return;
        }
        self.confirm_discard(
            "打开其他文件会丢弃当前尚未写回文件的 CDN 修改。".to_owned(),
            |this, window, cx| this.open_file_dialog(window, cx),
            window,
            cx,
        );
    }

    /// Ask before throwing away unsaved edits, then run `action` if the user
    /// confirms. Shared by the Open button / Ctrl+O and files dropped onto
    /// the window.
    fn confirm_discard(
        &mut self,
        description: String,
        action: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        type DiscardAction = Box<dyn FnOnce(&mut AppView, &mut Window, &mut Context<AppView>)>;
        // `on_ok` / `on_cancel` are `Fn`, so the one-shot action is moved out
        // of a shared slot the first time the confirm button is pressed.
        let action: Rc<RefCell<Option<DiscardAction>>> =
            Rc::new(RefCell::new(Some(Box::new(action))));
        let view = cx.entity();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let on_ok_action = action.clone();
            let on_ok_view = view.clone();
            let on_cancel_view = view.clone();
            alert
                .title("有未保存的修改")
                .description(description.clone())
                .confirm()
                .ok_text("放弃并打开")
                .cancel_text("取消")
                .on_ok(move |_, window, cx| {
                    if let Some(action) = on_ok_action.borrow_mut().take() {
                        on_ok_view.update(cx, |this, cx| action(this, window, cx));
                    }
                    true
                })
                .on_cancel(move |_, window, cx| {
                    on_cancel_view.update(cx, |this, cx| this.focus_editor(window, cx));
                    true
                })
        });
    }

    /// Show or hide the "release to open" overlay while a platform file drag
    /// hovers the window.
    fn set_drop_hover(&mut self, hovering: bool, cx: &mut Context<Self>) {
        if self.drop_hover != hovering {
            self.drop_hover = hovering;
            cx.notify();
        }
    }

    /// Files dropped onto the window from the OS file manager (Explorer,
    /// Finder, ...). Only the first non-directory entry is opened; unsaved
    /// edits go through the same confirmation as the Open button.
    fn open_dropped(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The drop consumes the platform drag, so the overlay must go away
        // whichever way this ends.
        self.set_drop_hover(false, cx);
        if self.dialog_in_flight {
            // A native open / save-as dialog is modal on top of the window;
            // ignore drops that would race with its pending result.
            return;
        }
        match pick_dropped_file(paths.paths()) {
            Ok((path, total)) => self.request_open_dropped(path, total, window, cx),
            Err(message) => {
                self.report_error("无法打开拖入的文件", message, window, cx);
                self.focus_editor(window, cx);
            }
        }
    }

    /// Open a dropped file, asking first when the current text has unsaved
    /// edits (mirrors `request_open`).
    fn request_open_dropped(
        &mut self,
        path: PathBuf,
        total: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.dirty {
            self.finish_dropped_open(path, total, window, cx);
            return;
        }
        let description = if total > 1 {
            format!(
                "打开拖入的第一个文件“{}”会丢弃当前尚未写回文件的 CDN 修改。",
                file_label(&path)
            )
        } else {
            format!(
                "打开“{}”会丢弃当前尚未写回文件的 CDN 修改。",
                file_label(&path)
            )
        };
        self.confirm_discard(
            description,
            move |this, window, cx| this.finish_dropped_open(path, total, window, cx),
            window,
            cx,
        );
    }

    /// Load the file picked from a drop; when several entries were dropped the
    /// status line says that only the first file was opened.
    fn finish_dropped_open(
        &mut self,
        path: PathBuf,
        total: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.load_path(path, window, cx) || total <= 1 {
            return;
        }
        if let Some(doc) = &self.doc {
            self.status = Status::success(format!(
                "已打开（拖入 {total} 项，仅打开第一个文件）· {} 个顶层数据项 · {} 字节{} · 未修改项将按原始字节写回",
                doc.item_count(),
                doc.bytes().len(),
                container_note(doc.compression())
            ));
            cx.notify();
        }
    }

    /// Show the native open dialog without blocking GPUI's event dispatch.
    ///
    /// Calling the blocking `rfd::FileDialog::pick_file()` from a click
    /// handler runs a nested Win32 message loop on the UI thread while `App`
    /// is still mutably borrowed for input dispatch. Messages pumped by that
    /// loop (for example the editor's blink-cursor timer waking up) then
    /// re-enter GPUI and panic with "RefCell already borrowed". `AsyncFileDialog`
    /// instead shows the dialog on its own thread and resumes this task on the
    /// GPUI main thread once the handler has returned and the borrow is gone.
    fn open_file_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog_in_flight {
            return;
        }
        self.dialog_in_flight = true;

        let dialog = rfd::AsyncFileDialog::new()
            .set_title("打开 CBOR sequence")
            .add_filter(
                "CBOR sequence",
                &["cbor", "cbor-seq", "cborseq", "cbor_seq"],
            )
            .add_filter("压缩 CBOR sequence（.gz / .zst）", &["gz", "gzip", "zst", "zstd"])
            .add_filter("所有文件", &["*"])
            .set_parent(window);

        cx.spawn_in(window, async move |this, cx| {
            let picked = dialog
                .pick_file()
                .await
                .map(|file| file.path().to_path_buf());

            let _ = cx.update(|window, app| {
                let _ = this.update(app, |this, cx| {
                    this.dialog_in_flight = false;
                    match picked {
                        Some(path) => {
                            this.load_path(path, window, cx);
                        }
                        None => this.focus_editor(window, cx),
                    }
                });
            });
        })
        .detach();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(doc), Some(path)) = (self.doc.as_ref(), self.path.clone()) else {
            // No file-backed baseline yet: the first save behaves as "Save As".
            self.save_as(window, cx);
            return;
        };

        let text = self.current_text(cx);
        let result = save_document(&path, doc, &text, true);

        match result {
            Ok((updated, report)) => {
                let note = container_note(updated.compression());
                self.doc = Some(updated);
                self.dirty = false;
                self.status = Status::success(format!(
                    "已写回 · {} 项（保留原始字节 {} 项，重新编码 {} 项）· {} 字节{}",
                    report.total_items,
                    report.preserved_items,
                    report.reencoded_items,
                    report.bytes_written,
                    note
                ));
                self.sync_title(window);
                self.focus_editor(window, cx);
                cx.notify();
            }
            Err(error) => {
                let title = match error {
                    Error::ExternalModification { .. } => "文件已被外部修改",
                    _ => "保存失败",
                };
                self.report_error(title, error.to_string(), window, cx);
                self.focus_editor(window, cx);
            }
        }
    }

    fn save_as(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog_in_flight {
            return;
        }
        self.dialog_in_flight = true;

        let suggested_name = self
            .path
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "untitled.cbor-seq".to_owned());

        // Same reasoning as `open_file_dialog`: never run the modal dialog
        // synchronously inside a GPUI event handler.
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("另存为 CBOR sequence")
            .add_filter(
                "CBOR sequence",
                &["cbor", "cbor-seq", "cborseq", "cbor_seq"],
            )
            .add_filter("压缩 CBOR sequence（.gz / .zst）", &["gz", "gzip", "zst", "zstd"])
            .add_filter("所有文件", &["*"])
            .set_file_name(&suggested_name)
            .set_parent(window);

        cx.spawn_in(window, async move |this, cx| {
            let picked = dialog
                .save_file()
                .await
                .map(|file| file.path().to_path_buf());

            let _ = cx.update(|window, app| {
                let _ = this.update(app, |this, cx| {
                    this.dialog_in_flight = false;
                    match picked {
                        Some(path) => this.save_as_to(path, window, cx),
                        None => this.focus_editor(window, cx),
                    }
                });
            });
        })
        .detach();
    }

    fn save_as_to(&mut self, mut path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if path.extension().is_none() {
            path.set_extension("cbor-seq");
        }

        // For a never-saved document, match against an empty baseline so every
        // item is encoded from the user's CDN text.
        let empty_baseline;
        let doc = match &self.doc {
            Some(doc) => doc,
            None => {
                empty_baseline = Document::from_bytes(Vec::new())
                    .expect("an empty CBOR sequence is always valid");
                &empty_baseline
            }
        };
        let text = self.current_text(cx);

        match save_document(&path, doc, &text, false) {
            Ok((updated, report)) => {
                let note = container_note(updated.compression());
                self.doc = Some(updated);
                self.path = Some(path);
                self.dirty = false;
                self.status = Status::success(format!(
                    "已另存为 · {} 项（保留原始字节 {} 项，重新编码 {} 项）· {} 字节{}",
                    report.total_items,
                    report.preserved_items,
                    report.reencoded_items,
                    report.bytes_written,
                    note
                ));
                self.sync_title(window);
                self.focus_editor(window, cx);
                cx.notify();
            }
            Err(error) => {
                self.report_error("另存为失败", error.to_string(), window, cx);
                self.focus_editor(window, cx);
            }
        }
    }
}

/// Short, user-facing name for a dropped path: its file name when it has one.
fn file_label(path: &std::path::Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Decide which file to open from a platform drop.
///
/// Only the first entry that is not a directory is opened; the returned total
/// is the number of dropped entries so the status line can mention that other
/// entries were skipped. Drops that contain only folders are rejected with a
/// message instead of trying to read a directory as a CBOR sequence.
fn pick_dropped_file(paths: &[PathBuf]) -> Result<(PathBuf, usize), String> {
    let total = paths.len();
    if total == 0 {
        return Err("没有可打开的文件".to_owned());
    }
    if let Some(path) = paths.iter().find(|path| !path.is_dir()) {
        return Ok((path.clone(), total));
    }
    if total == 1 {
        Err(format!(
            "“{}”是文件夹，无法作为 CBOR sequence 打开 · 请拖入 .cbor / .cbor-seq 文件（支持 .gz / .zst 压缩）",
            file_label(&paths[0])
        ))
    } else {
        Err(format!(
            "拖入的 {total} 项都是文件夹，无法作为 CBOR sequence 打开 · 请拖入 .cbor / .cbor-seq 文件（支持 .gz / .zst 压缩）"
        ))
    }
}

/// Suffix appended to byte counts so a compressed container is visible to the
/// user; plain documents get an empty note.
fn container_note(compression: Compression) -> String {
    match compression {
        Compression::Plain => String::new(),
        other => format!(" · {}", other.label()),
    }
}

/// Map a caret byte offset across a batch of ascending, disjoint
/// replacements. A caret inside a replaced gap ends up after the new gap.
fn map_caret_offset(offset: usize, edits: &[(std::ops::Range<usize>, String)]) -> usize {
    let mut delta: isize = 0;
    for (range, replacement) in edits {
        if offset <= range.start {
            break;
        }
        if offset >= range.end {
            delta += replacement.len() as isize - (range.end - range.start) as isize;
            continue;
        }
        return (range.start as isize + delta + replacement.len() as isize).max(0) as usize;
    }
    (offset as isize + delta).max(0) as usize
}

fn pill(label: impl Into<SharedString>, bg: Hsla, fg: Hsla, radius: Pixels) -> Div {
    div()
        .px_2()
        .py_0p5()
        .rounded(radius)
        .bg(bg)
        .text_color(fg)
        .text_xs()
        .whitespace_nowrap()
        .child(label.into())
}

impl Render for AppView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Read the caret from the editor at paint time so the status bar never
        // shows a position captured halfway through applying a text edit.
        let cursor = self.editor.read(cx).cursor_position();
        self.cursor_line = cursor.line + 1;
        self.cursor_column = cursor.character + 1;

        let radius = cx.theme().radius;
        let radius_lg = cx.theme().radius_lg;
        let background = cx.theme().background;
        let foreground = cx.theme().foreground;
        let muted = cx.theme().muted;
        let muted_foreground = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let title_bar = cx.theme().title_bar;
        let title_bar_border = cx.theme().title_bar_border;
        let input = cx.theme().input;
        let primary = cx.theme().primary;
        let primary_foreground = cx.theme().primary_foreground;
        let success = cx.theme().success;
        let danger = cx.theme().danger;
        let mono_font_family = cx.theme().mono_font_family.clone();
        let mono_font_size = cx.theme().mono_font_size;

        let has_doc = self.doc.is_some();
        let item_count = self.doc.as_ref().map(Document::item_count).unwrap_or(0);
        let byte_pill = self.doc.as_ref().map(|doc| {
            format!("{} 字节{}", doc.bytes().len(), container_note(doc.compression()))
        });
        let path_label = self
            .path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "尚未打开文件 · 当前为未命名文档".to_owned());

        let (status_color, status_text_color) = match self.status.kind {
            StatusKind::Info => (muted_foreground, foreground),
            StatusKind::Success => (success, foreground),
            StatusKind::Error => (danger, danger),
        };

        let header = h_flex()
            .flex_shrink_0()
            .w_full()
            .px_4()
            .py_3()
            .gap_3()
            .items_center()
            .bg(title_bar)
            .border_b_1()
            .border_color(title_bar_border)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_3()
                    .child(img(brand_icon()).size(px(34.)).flex_shrink_0())
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .gap_1()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_lg()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(APP_TITLE),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(muted_foreground)
                                    .child("CBOR Sequence · Concise Diagnostic Notation"),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("open-file")
                            .outline()
                            .small()
                            .icon(IconName::Folder)
                            .label("打开")
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.request_open(window, cx);
                            })),
                    )
                    .child(
                        Button::new("save-as-file")
                            .outline()
                            .small()
                            .label("另存为")
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.save_as(window, cx);
                            })),
                    )
                    .child(
                        Button::new("save-file")
                            .primary()
                            .small()
                            .label("保存")
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.save(window, cx);
                            })),
                    ),
            );

        let dirty_badge = if self.dirty {
            pill("● 未保存修改", primary, primary_foreground, radius)
        } else if has_doc {
            pill("已保存", background, success, radius)
        } else {
            pill("未打开", background, muted_foreground, radius)
        };

        let subbar = h_flex()
            .flex_shrink_0()
            .w_full()
            .px_4()
            .py_2()
            .gap_2()
            .items_center()
            .bg(muted)
            .border_b_1()
            .border_color(border)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(IconName::FileText)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(muted_foreground)
                            .child(path_label),
                    ),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_2()
                    .when(has_doc, |this| {
                        this.child(pill(
                            format!("{item_count} 项"),
                            background,
                            foreground,
                            radius,
                        ))
                        .child(pill(
                            byte_pill
                                .as_deref()
                                .unwrap_or_default(),
                            background,
                            foreground,
                            radius,
                        ))
                    })
                    .child(dirty_badge),
            );

        // Pad the outer box instead of giving the frame horizontal margins:
        // `w_full()` + `mx_4()` makes the frame 100 % wide and then shifts it
        // right by 16 px, pushing the right edge (and its margin) off-screen.
        let editor_for_menu = self.editor.clone();
        let editor_frame = div()
            .flex_1()
            .min_h_0()
            .w_full()
            .px_4()
            .py_3()
            .child(
                div()
                    .id("editor-frame")
                    .size_full()
                    .bg(input)
                    .border_1()
                    .border_color(border)
                    .rounded(radius_lg)
                    .overflow_hidden()
                    .child(
                        Editor::new(&self.editor)
                            .bordered(false)
                            .p_3()
                            .h(relative(1.0))
                            .w_full()
                            .font_family(mono_font_family)
                            .text_size(mono_font_size + px(1.))
                            // CBOR CDN has no language server, so "Go to
                            // Definition" and "Show Code Actions" could never
                            // do anything. Clearing the code-editor flag makes
                            // the built-in menu (labels localised by the app
                            // locale) keep only Cut / Copy / Paste / Select All
                            // with their normal enabled states.
                            .context_menu(move |menu, _window, cx| {
                                let capabilities = editor_for_menu
                                    .read(cx)
                                    .context_menu_capabilities()
                                    .code_editor(false);
                                default_context_menu(menu, capabilities)
                            }),
                    ),
            );

        // The status-bar items follow the quiet look of the rest of the bar:
        // plain muted text with a soft hover background (no colour or pill
        // difference between states). The soft-wrap item toggles directly on
        // click; the separator item opens a small menu with two independent
        // choices (comma yes/no, blank line yes/no), check-marked like an
        // editor's indentation menu.
        let status_item = || {
            ButtonCustomVariant::new(cx)
                .foreground(muted_foreground)
                .hover(muted)
                .active(border)
        };

        let wrap_toggle = Button::new("status-soft-wrap")
            .xsmall()
            .px_1p5()
            .label(if self.soft_wrap {
                "自动换行：开"
            } else {
                "自动换行：关"
            })
            .toggled(self.soft_wrap)
            .tooltip(if self.soft_wrap {
                "自动换行已开启，点击关闭（Alt+Z）"
            } else {
                "自动换行已关闭，点击开启（Alt+Z）"
            })
            .custom(status_item())
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.toggle_soft_wrap(window, cx);
            }));

        let separator_label = match (self.separator.comma, self.separator.blank_line) {
            (true, true) => "分隔：逗号+空行",
            (true, false) => "分隔：逗号",
            (false, true) => "分隔：空行",
            (false, false) => "分隔：无",
        };
        let separator_view = cx.entity();
        let separator_toggle = Button::new("status-separator")
            .xsmall()
            .px_1p5()
            .label(separator_label)
            .tooltip("顶层数据项分隔方式：点击选择是否有逗号、是否有空行")
            .custom(status_item())
            .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, _window, cx| {
                let state = separator_view.read(cx).separator;
                let pick = |style: SeparatorStyle, view: Entity<AppView>| {
                    move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                        view.update(cx, |this, cx| {
                            this.set_separator_style(style, window, cx);
                        });
                    }
                };
                menu.min_w(px(168.))
                    .item(
                        PopupMenuItem::new("有逗号")
                            .checked(state.comma)
                            .on_click(pick(
                                SeparatorStyle {
                                    comma: true,
                                    ..state
                                },
                                separator_view.clone(),
                            )),
                    )
                    .item(
                        PopupMenuItem::new("没逗号")
                            .checked(!state.comma)
                            .on_click(pick(
                                SeparatorStyle {
                                    comma: false,
                                    ..state
                                },
                                separator_view.clone(),
                            )),
                    )
                    .separator()
                    .item(
                        PopupMenuItem::new("有空行")
                            .checked(state.blank_line)
                            .on_click(pick(
                                SeparatorStyle {
                                    blank_line: true,
                                    ..state
                                },
                                separator_view.clone(),
                            )),
                    )
                    .item(
                        PopupMenuItem::new("没空行")
                            .checked(!state.blank_line)
                            .on_click(pick(
                                SeparatorStyle {
                                    blank_line: false,
                                    ..state
                                },
                                separator_view.clone(),
                            )),
                    )
            });

        let status_bar = h_flex()
            .flex_shrink_0()
            .w_full()
            .px_4()
            .py(px(6.))
            .gap_2()
            .items_center()
            .bg(background)
            .border_t_1()
            .border_color(border)
            .child(
                div()
                    .size(px(7.))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(status_color),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(status_text_color)
                    .child(self.status.message.clone()),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_xs()
                    .text_color(muted_foreground)
                    .child(format!(
                        "Ln {}, Col {} · UTF-8 · CDN",
                        self.cursor_line, self.cursor_column
                    )),
            )
            .child(separator_toggle)
            .child(wrap_toggle);

        // Shown while an OS file drag hovers the window. It is a plain visual
        // layer: no id, hover style or listeners, so it never takes a hitbox
        // and the root keeps receiving the drag's mouse moves and the drop.
        let drop_overlay = self.drop_hover.then(|| {
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(background.opacity(0.86))
                .child(
                    div()
                        .px_8()
                        .py_6()
                        .rounded(radius_lg)
                        .border_2()
                        .border_dashed()
                        .border_color(primary)
                        .bg(input)
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_2()
                        .child(
                            Icon::new(IconName::Folder)
                                .with_size(px(30.))
                                .text_color(primary),
                        )
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("松开鼠标以打开文件"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted_foreground)
                                .child("支持 .cbor / .cbor-seq；一次拖入多项时只打开第一个文件"),
                        ),
                )
        });

        let mut root = v_flex()
            .id("cbor-diagnoser")
            .relative()
            .size_full()
            .bg(background)
            .text_color(foreground)
            // Files dropped from the OS file manager open like the Open
            // button does (including the unsaved-edits confirmation).
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.open_dropped(paths, window, cx);
            }))
            // A platform file drag arrives as synthetic left-button mouse
            // moves while `App::active_drag` holds the dropped paths, and
            // `FileDropEvent::Exited` arrives when it leaves. Nothing else in
            // this app starts an internal GPUI drag, so this tracks when the
            // drop overlay should be painted.
            .on_mouse_move(cx.listener(|this, _: &MouseMoveEvent, _window, cx| {
                let hovering = cx.has_active_drag();
                this.set_drop_hover(hovering, cx);
            }))
            .on_file_drop_exit(cx.listener(|this, _: &FileDropEvent, _window, cx| {
                this.set_drop_hover(false, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenFile, window, cx| {
                this.request_open(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SaveFile, window, cx| {
                this.save(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SaveAsFile, window, cx| {
                this.save_as(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleSoftWrap, window, cx| {
                this.toggle_soft_wrap(window, cx);
            }))
            .child(header)
            .child(subbar)
            .child(editor_frame)
            .child(status_bar);

        if let Some(overlay) = drop_overlay {
            root = root.child(overlay);
        }
        root
    }
}

#[cfg(test)]
mod tests {
    // Import explicitly instead of `use super::*`: the parent module
    // glob-imports `gpui_kit::*`, whose `test` attribute macro would otherwise
    // shadow the built-in `#[test]` here.
    use super::{AppView, StatusKind, pick_dropped_file};
    use gpui_kit::component::WindowExt as _;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AnyWindowHandle, AppContext as _, Entity, ExternalPaths, FileDropEvent, Modifiers,
        MouseMoveEvent, PlatformInput, Point, Pixels, TestAppContext, point, px, size,
    };
    use std::path::PathBuf;

    /// A scratch folder with two `.cbor-seq` files and one sub-folder, removed
    /// when the test ends.
    struct DropTree(PathBuf);

    impl DropTree {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "cbor-diagnoser-drop-{tag}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("folder")).unwrap();
            std::fs::write(root.join("first.cbor-seq"), [0x01]).unwrap();
            std::fs::write(root.join("second.cbor-seq"), [0x02]).unwrap();
            Self(root)
        }

        fn folder(&self) -> PathBuf {
            self.0.join("folder")
        }

        fn first(&self) -> PathBuf {
            self.0.join("first.cbor-seq")
        }

        fn second(&self) -> PathBuf {
            self.0.join("second.cbor-seq")
        }
    }

    impl Drop for DropTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_single_dropped_file_is_opened() {
        let tree = DropTree::new("single");
        assert_eq!(pick_dropped_file(&[tree.first()]), Ok((tree.first(), 1)));
    }

    #[test]
    fn the_first_non_directory_entry_wins_and_the_total_is_reported() {
        let tree = DropTree::new("mixed");
        let picked = pick_dropped_file(&[tree.folder(), tree.second(), tree.first()]);
        assert_eq!(picked, Ok((tree.second(), 3)));
    }

    #[test]
    fn dropped_folders_are_rejected_with_a_clear_message() {
        let tree = DropTree::new("folders");
        let single = pick_dropped_file(&[tree.folder()]).unwrap_err();
        assert!(single.contains("“folder”是文件夹"), "{single}");
        assert!(single.contains(".cbor-seq"), "{single}");
        let many = pick_dropped_file(&[tree.folder(), tree.folder()]).unwrap_err();
        assert!(many.contains("2 项都是文件夹"), "{many}");
    }

    #[test]
    fn an_empty_drop_is_rejected() {
        assert_eq!(
            pick_dropped_file(&[]),
            Err("没有可打开的文件".to_owned())
        );
    }

    // ---- Drag-and-drop through GPUI's platform file-drop events -------------
    //
    // The Windows backend turns OLE's IDropTarget callbacks into
    // `PlatformInput::FileDrop` events: Entered carries the paths and is
    // rewritten to a synthetic left-button mouse move (with `active_drag` set),
    // Submit becomes a synthetic left-button mouse up that fires `on_drop`, and
    // Exited clears the drag. Dispatching the same events into a headless test
    // window exercises the app's real handlers end to end.

    fn init_test_app(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::component::set_locale("zh-CN");
            crate::cdn_highlighter::init(cx);
        });
    }

    fn open_test_window(
        cx: &mut TestAppContext,
        initial: Option<PathBuf>,
    ) -> (AnyWindowHandle, Entity<AppView>) {
        let mut content = None;
        let window = cx.open_window(size(px(900.), px(640.)), |window, cx| {
            let view = cx.new(|cx| AppView::new(initial, window, cx));
            content = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        (window.into(), content.expect("window builder ran"))
    }

    fn external(paths: &[PathBuf]) -> ExternalPaths {
        ExternalPaths(paths.iter().cloned().collect())
    }

    fn pointer_pos() -> Point<Pixels> {
        point(px(300.), px(300.))
    }

    /// Put the pointer over the window so hover modality is pointer-based.
    fn move_pointer_in(cx: &mut TestAppContext, window: AnyWindowHandle) {
        let pos = pointer_pos();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.dispatch_event(
                PlatformInput::MouseMove(MouseMoveEvent {
                    position: pos,
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }),
                cx,
            );
            window.render_frame(cx);
        })
        .unwrap();
    }

    /// Send `Entered` for `paths`, then either drop them (`Submit`) or leave
    /// the window (`Exited`). Returns whether the overlay was painted after
    /// `Entered`.
    fn drag_and_finish(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        view: &Entity<AppView>,
        paths: &[PathBuf],
        drop_here: bool,
    ) -> bool {
        let pos = pointer_pos();
        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(
                PlatformInput::FileDrop(FileDropEvent::Entered {
                    position: pos,
                    paths: external(paths),
                }),
                cx,
            );
            window.render_frame(cx);
            let overlay = view.read(cx).drop_hover;
            if drop_here {
                window.dispatch_event(
                    PlatformInput::FileDrop(FileDropEvent::Submit { position: pos }),
                    cx,
                );
            } else {
                window.dispatch_event(PlatformInput::FileDrop(FileDropEvent::Exited), cx);
            }
            window.render_frame(cx);
            overlay
        })
        .unwrap()
    }

    #[gpui_kit::test]
    fn dragging_files_over_the_window_paints_the_overlay_and_leaving_hides_it(
        cx: &mut TestAppContext,
    ) {
        init_test_app(cx);
        let tree = DropTree::new("gui-hover");
        let (window, view) = open_test_window(cx, None);
        move_pointer_in(cx, window);
        assert!(!view.read_with(cx, |view, _| view.drop_hover));

        let overlay = drag_and_finish(cx, window, &view, &[tree.first()], false);
        assert!(overlay, "overlay shows while a file drag hovers the window");
        let view_state = view.read_with(cx, |view, _| {
            (view.drop_hover, view.path.clone(), view.doc.is_some())
        });
        assert!(
            !view_state.0,
            "leaving the window (FileDropEvent::Exited) hides the overlay again"
        );
        assert!(view_state.1.is_none() && !view_state.2, "nothing was opened");
    }

    #[gpui_kit::test]
    fn dropping_a_file_opens_it_like_the_open_button(cx: &mut TestAppContext) {
        init_test_app(cx);
        let tree = DropTree::new("gui-open");
        let (window, view) = open_test_window(cx, None);
        move_pointer_in(cx, window);

        let overlay = drag_and_finish(cx, window, &view, &[tree.first()], true);
        assert!(overlay);
        let _ = view.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();

        view.read_with(cx, |view, cx| {
            assert!(!view.drop_hover, "the overlay is gone after the drop");
            assert_eq!(view.path.as_deref(), Some(tree.first().as_path()));
            assert!(!view.dirty);
            assert_eq!(view.editor.read(cx).value().as_ref(), "1");
            assert!(
                view.status.message.starts_with("已打开 · 1 个顶层数据项 · 1 字节"),
                "{}",
                view.status.message
            );
        });
    }

    #[gpui_kit::test]
    fn dropping_several_entries_opens_the_first_file_and_mentions_the_rest(
        cx: &mut TestAppContext,
    ) {
        init_test_app(cx);
        let tree = DropTree::new("gui-multi");
        let (window, view) = open_test_window(cx, None);
        move_pointer_in(cx, window);

        drag_and_finish(
            cx,
            window,
            &view,
            &[tree.folder(), tree.second(), tree.first()],
            true,
        );
        cx.run_until_parked();

        view.read_with(cx, |view, cx| {
            assert_eq!(view.path.as_deref(), Some(tree.second().as_path()));
            assert_eq!(view.editor.read(cx).value().as_ref(), "2");
            assert!(
                view.status
                    .message
                    .starts_with("已打开（拖入 3 项，仅打开第一个文件）"),
                "{}",
                view.status.message
            );
        });
    }

    #[gpui_kit::test]
    fn dropping_only_folders_is_rejected_without_touching_the_document(
        cx: &mut TestAppContext,
    ) {
        init_test_app(cx);
        let tree = DropTree::new("gui-folder");
        let (window, view) = open_test_window(cx, None);
        move_pointer_in(cx, window);

        drag_and_finish(cx, window, &view, &[tree.folder()], true);
        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            assert!(!view.drop_hover);
            assert!(view.path.is_none() && view.doc.is_none());
            assert!(matches!(view.status.kind, StatusKind::Error));
            assert!(
                view.status.message.contains("“folder”是文件夹"),
                "{}",
                view.status.message
            );
        });
    }

    #[gpui_kit::test]
    fn dropping_a_file_over_unsaved_edits_asks_before_replacing_them(
        cx: &mut TestAppContext,
    ) {
        init_test_app(cx);
        let tree = DropTree::new("gui-dirty");
        let (window, view) = open_test_window(cx, None);
        move_pointer_in(cx, window);

        // Type into the focused, untitled editor so the document is dirty.
        // The trailing plain mouse move restores the mouse input modality:
        // keyboard input suppresses `Hitbox::is_hovered`, and a platform
        // file-drop event does not update the modality itself (its synthetic
        // mouse move is created after the modality check in
        // `Window::dispatch_event`), so the drop would never fire.
        cx.update_window(window, |_, window, cx| {
            window.input("a", cx);
            window.dispatch_event(
                PlatformInput::MouseMove(MouseMoveEvent {
                    position: pointer_pos(),
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }),
                cx,
            );
            window.render_frame(cx);
        })
        .unwrap();
        assert!(view.read_with(cx, |view, _| view.dirty));
        assert_eq!(view.read_with(cx, |view, cx| {
            view.editor.read(cx).value().to_string()
        }), "a");

        drag_and_finish(cx, window, &view, &[tree.first()], true);
        cx.run_until_parked();

        // The drop was recognised (overlay gone) but the unsaved text is kept
        // while the confirmation is open.
        let (dialog_open, path, dirty, text) = cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            (
                window.active_dialog(cx).is_some(),
                view.read(cx).path.clone(),
                view.read(cx).dirty,
                view.read(cx).editor.read(cx).value().to_string(),
            )
        })
        .unwrap();
        assert!(dialog_open, "a confirmation dialog is shown for unsaved edits");
        assert!(path.is_none(), "the dropped file is not opened before confirming");
        assert!(dirty);
        assert_eq!(text, "a");
    }
}
