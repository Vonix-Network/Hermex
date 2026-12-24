//! Editable text input for the composer and form fields.
//!
//! Mirrors GPUI's `examples/input.rs` platform text-input integration (IME, UTF-16 ranges,
//! clipboard, selection) and extends it with multiline editing, display-line wrapping,
//! undo/redo, scrolling, and a `Submit`/`Newline` action pair for the chat composer.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    actions, div, fill, point, prelude::*, px, relative, size, App, Bounds, ClipboardItem,
    ContentMask, Context, CursorStyle, Element, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, EventEmitter, FocusHandle, Focusable, Font, GlobalElementId, Hsla,
    InspectorElementId, KeyBinding, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, ScrollDelta, ScrollEvent, ShapedLine, SharedString, Style,
    TextAlign, TextRun, UTF16Selection, UnderlineStyle, Window,
};
use unicode_segmentation::UnicodeSegmentation;

actions!(
    editor,
    [
        Backspace,
        Delete,
        Left,
        Right,
        Up,
        Down,
        SelectLeft,
        SelectRight,
        SelectAll,
        Home,
        End,
        ShowCharacterPalette,
        Paste,
        Cut,
        Copy,
        Undo,
        Redo,
        Submit,
        Newline,
    ]
);

/// Events emitted by a [`TextEditor`].
#[derive(Clone, Debug)]
pub enum EditorEvent {
    /// Content changed (typing, paste, cut, undo/redo, programmatic set).
    Changed,
    /// Enter was pressed (single-line always; multiline via unmodified Enter).
    Submit,
}

pub fn init_key_bindings(cx: &mut App) {
    // `cmd` in a static KeyBinding means the Super/Windows key on every
    // platform, not the platform primary modifier (see gpui
    // `Keystroke::parse`). Use Cmd on macOS and Ctrl on Linux/Windows so the
    // standard editing shortcuts actually work.
    macro_rules! editor_bindings {
        ($primary:literal) => {
            vec![
                KeyBinding::new("backspace", Backspace, Some("TextEditor")),
                KeyBinding::new("delete", Delete, Some("TextEditor")),
                KeyBinding::new("left", Left, Some("TextEditor")),
                KeyBinding::new("right", Right, Some("TextEditor")),
                KeyBinding::new("up", Up, Some("TextEditor")),
                KeyBinding::new("down", Down, Some("TextEditor")),
                KeyBinding::new("shift-left", SelectLeft, Some("TextEditor")),
                KeyBinding::new("shift-right", SelectRight, Some("TextEditor")),
                KeyBinding::new(concat!($primary, "-a"), SelectAll, Some("TextEditor")),
                KeyBinding::new(concat!($primary, "-v"), Paste, Some("TextEditor")),
                KeyBinding::new(concat!($primary, "-c"), Copy, Some("TextEditor")),
                KeyBinding::new(concat!($primary, "-x"), Cut, Some("TextEditor")),
                KeyBinding::new(concat!($primary, "-z"), Undo, Some("TextEditor")),
                KeyBinding::new(concat!($primary, "-shift-z"), Redo, Some("TextEditor")),
                KeyBinding::new(concat!($primary, "-y"), Redo, Some("TextEditor")),
                KeyBinding::new("home", Home, Some("TextEditor")),
                KeyBinding::new("end", End, Some("TextEditor")),
                KeyBinding::new("ctrl-cmd-space", ShowCharacterPalette, Some("TextEditor")),
                KeyBinding::new("enter", Submit, Some("TextEditor")),
                KeyBinding::new("shift-enter", Newline, Some("TextEditor")),
            ]
        };
    }
    #[cfg(target_os = "macos")]
    let bindings = editor_bindings!("cmd");
    #[cfg(not(target_os = "macos"))]
    let bindings = editor_bindings!("ctrl");
    cx.bind_keys(bindings);
}

/// Visual appearance applied to a [`TextEditor`].
#[derive(Clone)]
pub struct EditorStyle {
    pub font_family: SharedString,
    pub font_size: Pixels,
    pub line_height: Pixels,
    pub text: Hsla,
    pub placeholder: Hsla,
    pub selection: Hsla,
    pub cursor: Hsla,
    pub underline: Hsla,
}

#[derive(Clone)]
struct DisplayLine {
    /// Byte range in the full content.
    range: Range<usize>,
    shaped: ShapedLine,
    /// Top offset relative to content start, in pixels.
    top: Pixels,
}

struct EditorGeometry {
    content: String,
    width: Pixels,
    color: Hsla,
    font_size: Pixels,
    marked: Option<Range<usize>>,
    lines: Vec<DisplayLine>,
    total_height: Pixels,
    scroll_y: Pixels,
    scroll_to_cursor: bool,
    viewport: Bounds<Pixels>,
    placeholder: Option<ShapedLine>,
}

impl Default for EditorGeometry {
    fn default() -> Self {
        Self {
            content: String::new(),
            width: px(0.),
            color: gpui::hsla(0., 0., 0., 0.),
            font_size: px(13.),
            marked: None,
            lines: Vec::new(),
            total_height: px(0.),
            scroll_y: px(0.),
            scroll_to_cursor: false,
            viewport: Bounds::default(),
            placeholder: None,
        }
    }
}

#[derive(Clone)]
struct HistoryEntry {
    content: String,
    selected_range: Range<usize>,
}

pub struct TextEditor {
    focus_handle: FocusHandle,
    content: String,
    placeholder: SharedString,
    multiline: bool,
    height: Pixels,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    is_selecting: bool,
    undo_stack: Vec<HistoryEntry>,
    redo_stack: Vec<HistoryEntry>,
    style: EditorStyle,
    geometry: Rc<RefCell<EditorGeometry>>,
}

impl EventEmitter<EditorEvent> for TextEditor {}

impl TextEditor {
    pub fn new(
        placeholder: impl Into<SharedString>,
        multiline: bool,
        height: Pixels,
        style: EditorStyle,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            content: String::new(),
            placeholder: placeholder.into(),
            multiline,
            height,
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            is_selecting: false,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            style,
            geometry: Rc::new(RefCell::new(EditorGeometry::default())),
        }
    }

    pub fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub fn content(&self) -> &str {
        &self.content
    }

    pub fn set_style(&mut self, style: EditorStyle, cx: &mut Context<Self>) {
        self.style = style;
        cx.notify();
    }

    /// Replace content programmatically (clears undo history and selection).
    pub fn set_content(
        &mut self,
        text: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = text.into();
        let len = text.len();
        self.content = text;
        self.selected_range = len..len;
        self.selection_reversed = false;
        self.marked_range = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
        window.notify_text_input_changed(&self.focus_handle);
        cx.emit(EditorEvent::Changed);
        cx.notify();
    }

    /// Replace content programmatically without a focused window notification.
    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        let text = text.into();
        let len = text.len();
        self.content = text;
        self.selected_range = len..len;
        self.selection_reversed = false;
        self.marked_range = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
        cx.emit(EditorEvent::Changed);
        cx.notify();
    }

    /// Clear content and reset scroll/history (used after sending a message).
    pub fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.content.clear();
        self.selected_range = 0..0;
        self.selection_reversed = false;
        self.marked_range = None;
        self.is_selecting = false;
        self.undo_stack.clear();
        self.redo_stack.clear();
        {
            let mut geometry = self.geometry.borrow_mut();
            geometry.scroll_y = px(0.);
            geometry.scroll_to_cursor = false;
        }
        window.notify_text_input_changed(&self.focus_handle);
        cx.emit(EditorEvent::Changed);
        cx.notify();
    }

    fn push_undo(&mut self) {
        if self.undo_stack.len() >= 200 {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(HistoryEntry {
            content: self.content.clone(),
            selected_range: self.selected_range.clone(),
        });
        self.redo_stack.clear();
    }

    fn restore(
        &mut self,
        content: String,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let len = content.len();
        self.content = content;
        let start = range.start.min(len);
        let end = range.end.min(len);
        self.selected_range = start..end.max(start);
        self.selection_reversed = false;
        self.marked_range = None;
        self.geometry.borrow_mut().scroll_to_cursor = true;
        window.notify_text_input_changed(&self.focus_handle);
        cx.emit(EditorEvent::Changed);
        cx.notify();
    }

    fn undo(&mut self, _: &Undo, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.undo_stack.pop() else {
            return;
        };
        self.redo_stack.push(HistoryEntry {
            content: self.content.clone(),
            selected_range: self.selected_range.clone(),
        });
        self.restore(entry.content, entry.selected_range, window, cx);
    }

    fn redo(&mut self, _: &Redo, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.redo_stack.pop() else {
            return;
        };
        self.undo_stack.push(HistoryEntry {
            content: self.content.clone(),
            selected_range: self.selected_range.clone(),
        });
        self.restore(entry.content, entry.selected_range, window, cx);
    }

    fn submit(&mut self, _: &Submit, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(EditorEvent::Submit);
    }

    fn newline(&mut self, _: &Newline, window: &mut Window, cx: &mut Context<Self>) {
        if self.multiline {
            self.replace_text_in_range(None, "\n", window, cx);
        }
    }

    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), window, cx);
        } else {
            self.move_to(self.selected_range.start, window, cx)
        }
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), window, cx);
        } else {
            self.move_to(self.selected_range.end, window, cx);
        }
    }

    fn up(&mut self, _: &Up, window: &mut Window, cx: &mut Context<Self>) {
        if self.multiline {
            self.move_vertical(-1, false, window, cx);
        }
    }

    fn down(&mut self, _: &Down, window: &mut Window, cx: &mut Context<Self>) {
        if self.multiline {
            self.move_vertical(1, false, window, cx);
        }
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
        self.select_to(self.content.len(), window, cx);
    }

    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        let offset = self.line_start(self.cursor_offset());
        self.move_to(offset, window, cx);
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        let offset = self.line_end(self.cursor_offset());
        self.move_to(offset, window, cx);
    }

    fn line_start(&self, offset: usize) -> usize {
        self.content[..offset.min(self.content.len())]
            .rfind('\n')
            .map(|idx| idx + 1)
            .unwrap_or(0)
    }

    fn line_end(&self, offset: usize) -> usize {
        self.content[offset.min(self.content.len())..]
            .find('\n')
            .map(|idx| offset + idx)
            .unwrap_or(self.content.len())
    }

    fn move_vertical(
        &mut self,
        delta: isize,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cursor = self.cursor_offset();
        let (line_idx, x) = {
            let geometry = self.geometry.borrow();
            if geometry.lines.is_empty() {
                return;
            }
            let idx = line_index_for_offset(&geometry.lines, cursor);
            let x = cursor_x_in_line(&geometry.lines[idx], cursor);
            (idx, x)
        };
        let target = {
            let geometry = self.geometry.borrow();
            let max = geometry.lines.len().saturating_sub(1);
            let next = (line_idx as isize + delta).clamp(0, max as isize) as usize;
            let line = &geometry.lines[next];
            let rel = if line.range.is_empty() {
                0
            } else {
                line.shaped
                    .closest_index_for_x(x)
                    .min(line.range.end - line.range.start)
            };
            line.range.start + rel
        };
        if extend {
            self.select_to(target, window, cx);
        } else {
            self.move_to(target, window, cx);
        }
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let prev = self.previous_boundary(self.cursor_offset());
            if self.cursor_offset() == prev {
                window.play_system_bell();
                return;
            }
            self.select_to(prev, window, cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.cursor_offset());
            if self.cursor_offset() == next {
                window.play_system_bell();
                return;
            }
            self.select_to(next, window, cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        self.is_selecting = true;
        window.request_virtual_keyboard();

        let index = self.index_for_mouse_position(event.position);
        if event.click_count >= 2 {
            let (start, end) = self.word_range_at(index);
            if self.content.is_empty() || start == end {
                self.move_to(index, window, cx);
            } else {
                self.selected_range = start..end;
                self.selection_reversed = false;
                window.notify_text_selection_changed(&self.focus_handle);
                cx.notify();
            }
            self.is_selecting = false;
            return;
        }
        if event.modifiers.shift {
            self.select_to(index, window, cx);
        } else {
            self.move_to(index, window, cx);
        }
    }

    fn word_range_at(&self, index: usize) -> (usize, usize) {
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        let before: Vec<(usize, char)> = self.content[..index].char_indices().collect();
        let after: Vec<(usize, char)> = self.content[index..].char_indices().collect();
        let mut start = index;
        let mut end = index;
        let mut any_word = false;
        for &(i, c) in before.iter().rev() {
            if is_word(c) {
                any_word = true;
                start = i;
            } else {
                break;
            }
        }
        for &(i, c) in &after {
            if is_word(c) {
                any_word = true;
                end = index + i + c.len_utf8();
            } else {
                break;
            }
        }
        if !any_word {
            // Select contiguous whitespace / punctuation run instead.
            start = index;
            end = index;
            for &(i, c) in before.iter().rev() {
                if !is_word(c) {
                    start = i;
                } else {
                    break;
                }
            }
            for &(i, c) in &after {
                if !is_word(c) {
                    end = index + i + c.len_utf8();
                } else {
                    break;
                }
            }
        }
        (start, end)
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _cx: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_selecting {
            self.select_to(self.index_for_mouse_position(event.position), window, cx);
        }
    }

    fn on_scroll_wheel(
        &mut self,
        event: &ScrollEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dy = match &event.delta {
            ScrollDelta::Pixels(delta) => f32::from(delta.y),
            ScrollDelta::Lines(delta) => delta.y * 20.0,
        };
        {
            let mut geometry = self.geometry.borrow_mut();
            geometry.scroll_y = px((f32::from(geometry.scroll_y) - dy).max(0.0));
        }
        cx.notify();
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        window.show_character_palette();
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let sanitized = if self.multiline {
                text.replace("\r\n", "\n").replace('\r', "\n")
            } else {
                text.replace("\r\n", " ").replace(['\n', '\r'], " ")
            };
            self.replace_text_in_range(None, &sanitized, window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
            self.replace_text_in_range(None, "", window, cx);
        }
    }

    fn move_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        let offset = offset.min(self.content.len());
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        self.geometry.borrow_mut().scroll_to_cursor = true;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let geometry = self.geometry.borrow();
        if geometry.lines.is_empty() {
            return 0;
        }
        let viewport = geometry.viewport;
        if position.y < viewport.top() {
            return 0;
        }
        if position.y >= viewport.bottom() {
            return self.content.len();
        }
        let local_y = position.y - viewport.top() + geometry.scroll_y;
        let line_idx = ((f32::from(local_y) / f32::from(self.style.line_height)).floor() as isize)
            .clamp(0, geometry.lines.len() as isize - 1) as usize;
        let line = &geometry.lines[line_idx];
        if line.range.is_empty() {
            return line.range.start;
        }
        let local_x = position.x - viewport.left();
        let rel = line.shaped.closest_index_for_x(local_x);
        line.range.start + rel.min(line.range.end - line.range.start)
    }

    fn select_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        let offset = offset.min(self.content.len());
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in self.content.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for ch in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }
        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        let start = self.offset_from_utf16(range_utf16.start);
        let end = self.offset_from_utf16(range_utf16.end);
        start.min(self.content.len())..end.min(self.content.len())
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.content.len())
    }

    fn replace_range_impl(
        &mut self,
        range: Range<usize>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        mark: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let start = range.start.min(self.content.len());
        let end = range.end.clamp(start, self.content.len());
        let mut new_content = String::with_capacity(self.content.len() + new_text.len());
        new_content.push_str(&self.content[..start]);
        new_content.push_str(new_text);
        new_content.push_str(&self.content[end..]);
        if new_content == self.content && !mark {
            self.selected_range = start + new_text.len()..start + new_text.len();
            window.notify_text_input_changed(&self.focus_handle);
            cx.notify();
            return;
        }
        if !mark || self.marked_range.is_none() {
            self.push_undo();
        }
        self.content = new_content;
        if mark {
            if new_text.is_empty() {
                self.marked_range = None;
            } else {
                self.marked_range = Some(start..start + new_text.len());
            }
        } else {
            self.marked_range = None;
        }
        let insertion_start_utf16 = self.offset_to_utf16(start);
        let inserted_length_utf16 = new_text.encode_utf16().count();
        self.selected_range = new_selected_range_utf16
            .map(|selected| {
                let a = insertion_start_utf16 + selected.start.min(inserted_length_utf16);
                let b = insertion_start_utf16 + selected.end.min(inserted_length_utf16);
                self.range_from_utf16(&(a.min(b)..a.max(b)))
            })
            .unwrap_or_else(|| start + new_text.len()..start + new_text.len());
        self.selection_reversed = false;
        self.geometry.borrow_mut().scroll_to_cursor = true;
        window.notify_text_input_changed(&self.focus_handle);
        cx.emit(EditorEvent::Changed);
        cx.notify();
    }
}

impl EntityInputHandler for TextEditor {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_range = self.range_from_utf16(&range_utf16);
        self.selection_reversed = false;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.content.encode_utf16().count())
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());
        self.replace_range_impl(range, new_text, None, false, window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());
        self.replace_range_impl(range, new_text, new_selected_range_utf16, true, window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let geometry = self.geometry.borrow();
        if geometry.lines.is_empty() || geometry.content != self.content {
            return Some(bounds);
        }
        let range = self.range_from_utf16(&range_utf16);
        let start_line_idx = line_index_for_offset(&geometry.lines, range.start);
        let end_line_idx = line_index_for_offset(&geometry.lines, range.end);
        let start_line = &geometry.lines[start_line_idx];
        let end_line = &geometry.lines[end_line_idx];
        let x1 = bounds.left() + cursor_x_in_line(start_line, range.start);
        let x2 = bounds.left() + cursor_x_in_line(end_line, range.end);
        let y1 = bounds.top() + start_line.top - geometry.scroll_y;
        let y2 = y1 + self.style.line_height;
        let top = y1.min(y2);
        let bottom = y1.max(y2);
        Some(Bounds::from_corners(
            point(x1.min(x2), top),
            point(x1.max(x2).max(x1.min(x2) + px(1.)), bottom),
        ))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        self.bounds_for_range(range_utf16, bounds, window, cx)
            .into_iter()
            .collect()
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let geometry = self.geometry.borrow();
        if geometry.lines.is_empty() || geometry.content != self.content {
            return None;
        }
        let local = geometry.viewport.localize(&point)?;
        let local_y = local.y + geometry.scroll_y;
        let line_idx = ((f32::from(local_y) / f32::from(self.style.line_height)).floor() as isize)
            .clamp(0, geometry.lines.len() as isize - 1) as usize;
        let line = &geometry.lines[line_idx];
        let rel = if line.range.is_empty() {
            0
        } else {
            line.shaped
                .closest_index_for_x(local.x)
                .min(line.range.end - line.range.start)
        };
        Some(self.offset_to_utf16(line.range.start + rel))
    }
}

struct TextElement {
    input: Entity<TextEditor>,
}

struct PrepaintState {
    lines: Rc<RefCell<EditorGeometry>>,
}

fn line_index_for_offset(lines: &[DisplayLine], offset: usize) -> usize {
    let mut chosen = 0;
    for (i, line) in lines.iter().enumerate() {
        if offset >= line.range.start && offset <= line.range.end {
            chosen = i;
        } else if offset < line.range.start {
            if i == 0 {
                chosen = 0;
            }
            break;
        }
    }
    chosen
}

fn cursor_x_in_line(line: &DisplayLine, offset: usize) -> Pixels {
    if line.range.is_empty() {
        return px(0.);
    }
    let rel = offset
        .saturating_sub(line.range.start)
        .min(line.range.end - line.range.start);
    line.shaped.x_for_index(rel)
}

fn single_run(len: usize, font: Font, color: Hsla) -> TextRun {
    TextRun {
        len,
        font,
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    }
}

fn line_runs(
    slice: &str,
    base: usize,
    font: &Font,
    color: Hsla,
    marked: Option<&Range<usize>>,
    underline: Hsla,
) -> Vec<TextRun> {
    let len = slice.len();
    let Some(marked) = marked else {
        return vec![single_run(len, font.clone(), color)];
    };
    let local_start = marked.start.saturating_sub(base).min(len);
    let local_end = marked.end.saturating_sub(base).min(len);
    if local_start >= local_end {
        return vec![single_run(len, font.clone(), color)];
    }
    let mut runs = Vec::new();
    if local_start > 0 {
        runs.push(single_run(local_start, font.clone(), color));
    }
    runs.push(TextRun {
        len: local_end - local_start,
        font: font.clone(),
        color,
        background_color: None,
        underline: Some(UnderlineStyle {
            color: Some(underline),
            thickness: px(1.),
            wavy: false,
        }),
        strikethrough: None,
    });
    if local_end < len {
        runs.push(single_run(len - local_end, font.clone(), color));
    }
    runs
}

fn build_display_lines(
    content: &str,
    width: Pixels,
    style: &EditorStyle,
    font: &Font,
    window: &mut Window,
    marked: Option<&Range<usize>>,
) -> Vec<DisplayLine> {
    let text_system = window.text_system();
    let font_size = style.font_size;
    let line_height = style.line_height;
    let max_width = width.max(px(24.));
    let mut result: Vec<DisplayLine> = Vec::new();
    let mut logical_start = 0usize;
    for raw_line in content.split('\n') {
        let line_start = logical_start;
        let line_end = logical_start + raw_line.len();
        logical_start = line_end + 1;

        if raw_line.is_empty() {
            let runs = line_runs(" ", line_start, font, style.text, None, style.underline);
            let shaped = text_system.shape_line(" ".into(), font_size, &runs, None);
            let top = line_height * (result.len() as f32);
            result.push(DisplayLine {
                range: line_start..line_start,
                shaped,
                top,
            });
            continue;
        }

        let measure_runs = vec![single_run(raw_line.len(), font.clone(), style.text)];
        let full =
            text_system.shape_line(raw_line.to_owned().into(), font_size, &measure_runs, None);
        let mut seg_start = 0usize;
        let mut last_space_end = 0usize;
        let mut x_base = px(0.);
        let mut break_points: Vec<(usize, usize)> = Vec::new();

        for (idx, grapheme) in raw_line.grapheme_indices(true) {
            let end = idx + grapheme.len();
            let x = full.x_for_index(end);
            if x - x_base > max_width && idx > seg_start {
                let break_pos = if last_space_end > seg_start && last_space_end <= idx {
                    last_space_end
                } else {
                    idx
                };
                break_points.push((seg_start, break_pos));
                seg_start = break_pos;
                x_base = full.x_for_index(seg_start);
                last_space_end = 0;
            }
            if grapheme.chars().all(char::is_whitespace) && end > seg_start {
                last_space_end = end;
            }
        }
        break_points.push((seg_start, raw_line.len()));

        for (seg_start, seg_end) in break_points {
            let slice = &raw_line[seg_start..seg_end];
            let abs_start = line_start + seg_start;
            let abs_end = line_start + seg_end;
            // Trim a lone space used as line filler for measurement only when the display
            // segment is empty after wrapping; otherwise shape the exact slice.
            let display_slice = if slice.is_empty() { " " } else { slice };
            let runs = line_runs(
                display_slice,
                abs_start,
                font,
                style.text,
                marked,
                style.underline,
            );
            let shaped =
                text_system.shape_line(display_slice.to_owned().into(), font_size, &runs, None);
            let top = line_height * (result.len() as f32);
            result.push(DisplayLine {
                range: abs_start..abs_end,
                shaped,
                top,
            });
        }
    }
    if result.is_empty() {
        let runs = line_runs(" ", 0, font, style.text, None, style.underline);
        let shaped = text_system.shape_line(" ".into(), font_size, &runs, None);
        result.push(DisplayLine {
            range: 0..0,
            shaped,
            top: px(0.),
        });
    }
    result
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let height = self.input.read(cx).height;
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = height.into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let editor = self.input.read(cx);
        let content = editor.content.clone();
        let style = editor.style.clone();
        let marked = editor.marked_range.clone();
        let cursor = editor.cursor_offset();
        let geometry_rc = editor.geometry.clone();
        let placeholder = editor.placeholder.clone();
        let mut geometry = geometry_rc.borrow_mut();

        let width = bounds.size.width;
        let mut font = gpui::font(style.font_family.clone());
        font.weight = gpui::FontWeight::NORMAL;
        let stale = geometry.content != content
            || geometry.width != width
            || geometry.marked != marked
            || geometry.color != style.text
            || geometry.font_size != style.font_size;
        if stale || geometry.lines.is_empty() {
            let lines =
                build_display_lines(&content, width, &style, &font, window, marked.as_ref());
            let total_height = style.line_height * (lines.len() as f32);
            geometry.lines = lines;
            geometry.total_height = total_height;
            geometry.content = content.clone();
            geometry.width = width;
            geometry.marked = marked.clone();
            geometry.color = style.text;
            geometry.font_size = style.font_size;
        }
        if content.is_empty() {
            // `shape_line` accepts a single line only; flatten multi-line placeholder hints.
            let placeholder_text: gpui::SharedString = placeholder.replace('\n', " ").into();
            let runs = vec![single_run(
                placeholder_text.len(),
                font.clone(),
                style.placeholder,
            )];
            geometry.placeholder = Some(window.text_system().shape_line(
                placeholder_text,
                style.font_size,
                &runs,
                None,
            ));
        } else {
            geometry.placeholder = None;
        }
        geometry.viewport = bounds;
        let max_scroll =
            (f32::from(geometry.total_height) - f32::from(bounds.size.height)).max(0.0);
        if geometry.scroll_to_cursor {
            let idx = line_index_for_offset(&geometry.lines, cursor);
            let line = &geometry.lines[idx];
            let line_top = f32::from(line.top);
            let line_bottom = line_top + f32::from(style.line_height);
            let mut scroll = f32::from(geometry.scroll_y);
            let view_h = f32::from(bounds.size.height);
            if line_bottom > scroll + view_h {
                scroll = line_bottom - view_h;
            }
            if line_top < scroll {
                scroll = line_top;
            }
            geometry.scroll_y = px(scroll.clamp(0.0, max_scroll));
            geometry.scroll_to_cursor = false;
        } else {
            let clamped = f32::from(geometry.scroll_y).clamp(0.0, max_scroll);
            geometry.scroll_y = px(clamped);
        }
        PrepaintState {
            lines: geometry_rc.clone(),
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let (focus_handle, style, selected_range, cursor) = {
            let editor = self.input.read(cx);
            (
                editor.focus_handle.clone(),
                editor.style.clone(),
                editor.selected_range.clone(),
                editor.cursor_offset(),
            )
        };
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        let geometry = prepaint.lines.clone();
        let geometry = geometry.borrow();

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            // Selection backgrounds.
            if !selected_range.is_empty() {
                for line in &geometry.lines {
                    let start = selected_range.start.max(line.range.start);
                    let end = selected_range.end.min(line.range.end);
                    if start < end {
                        let x1 = bounds.left() + cursor_x_in_line(line, start);
                        let x2 = bounds.left() + cursor_x_in_line(line, end);
                        let top = bounds.top() + line.top - geometry.scroll_y + px(1.);
                        let bottom = top + style.line_height - px(2.);
                        window.paint_quad(fill(
                            Bounds::from_corners(point(x1, top), point(x2.max(x1), bottom)),
                            style.selection,
                        ));
                    }
                }
            }

            // Placeholder.
            if let Some(placeholder_line) = geometry.placeholder.as_ref() {
                if geometry.content.is_empty() {
                    let _ = placeholder_line.paint(
                        point(bounds.left(), bounds.top()),
                        style.line_height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                }
            }

            // Text lines.
            for line in &geometry.lines {
                let origin = point(bounds.left(), bounds.top() + line.top - geometry.scroll_y);
                if origin.y + style.line_height < bounds.top() || origin.y > bounds.bottom() {
                    continue;
                }
                let _ =
                    line.shaped
                        .paint(origin, style.line_height, TextAlign::Left, None, window, cx);
            }

            // Cursor.
            if focus_handle.is_focused(window) && !geometry.lines.is_empty() {
                let idx = line_index_for_offset(&geometry.lines, cursor);
                let line = &geometry.lines[idx];
                let x = bounds.left() + cursor_x_in_line(line, cursor);
                let top = bounds.top() + line.top - geometry.scroll_y + px(2.);
                let bottom = top + style.line_height - px(4.);
                window.paint_quad(fill(
                    Bounds::new(point(x, top), size(px(1.5), bottom - top)),
                    style.cursor,
                ));
            }
        });
    }
}

impl Render for TextEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("text-editor")
            .key_context("TextEditor")
            .track_focus(&self.focus_handle(cx))
            .cursor(CursorStyle::IBeam)
            .w_full()
            .h(self.height)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::show_character_palette))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::newline))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_scroll(cx.listener(Self::on_scroll_wheel))
            .child(TextElement { input: cx.entity() })
    }
}

impl Focusable for TextEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}
