//! Small CommonMark-subset renderer for chat transcripts.
//!
//! Supports fenced code blocks with lightweight syntax highlighting, headings, paragraphs,
//! bullet/ordered lists, blockquotes, horizontal rules, GFM pipe tables, and inline code,
//! bold, italic, strikethrough, and links. Built on GPUI's `StyledText` runs so wrapping is
//! handled by the text layout system.

use gpui::{
    div, prelude::*, px, rgb, AnyElement, ClipboardItem, FontStyle, FontWeight, Hsla,
    StrikethroughStyle, StyledText, TextRun, UnderlineStyle,
};

use crate::style::{mono_font, ui_font};
use crate::theme::Theme;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InlineStyle {
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strike: bool,
    pub link: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Block {
    Paragraph(String),
    Heading(u8, String),
    Code {
        language: String,
        code: String,
    },
    Quote(String),
    List {
        ordered: bool,
        items: Vec<String>,
    },
    Rule,
    Table {
        header: Vec<String>,
        rows: Vec<Vec<String>>,
    },
}

/// Render markdown into a column of blocks.
pub fn render_markdown(text: &str, theme: &Theme) -> Vec<AnyElement> {
    render_blocks(text, theme, theme.portal_ink(1.0))
}

fn render_blocks(text: &str, theme: &Theme, base_color: Hsla) -> Vec<AnyElement> {
    let blocks = parse_blocks(text);
    let mut elements = Vec::with_capacity(blocks.len());
    for block in blocks {
        elements.push(render_block(block, theme, base_color));
    }
    elements
}

fn render_block(block: Block, theme: &Theme, base_color: Hsla) -> AnyElement {
    match block {
        Block::Paragraph(text) => div()
            .w_full()
            .child(inline_text(
                &text,
                theme,
                base_color,
                InlineStyle::default(),
            ))
            .into_any_element(),
        Block::Heading(level, text) => {
            let size = match level {
                1 => 20.8,
                2 => 18.2,
                3 => 15.6,
                4 => 14.3,
                5 => 13.0,
                _ => 11.7,
            };
            let style = InlineStyle {
                bold: true,
                ..Default::default()
            };
            div()
                .w_full()
                .text_size(px(size))
                .line_height(px(size * 1.35))
                .child(inline_text(&text, theme, base_color, style))
                .into_any_element()
        }
        Block::Code { language, code } => render_code_block(language, code, theme),
        Block::Quote(text) => div()
            .w_full()
            .pl(px(12.))
            .border_l_2()
            .border_color(theme.border())
            .flex()
            .flex_col()
            .gap(px(6.))
            .children(render_blocks(&text, theme, theme.text_secondary()))
            .into_any_element(),
        Block::List { ordered, items } => {
            // Oracle: `ol { padding-left: 18px; margin: 4px 0 }`, `li { padding-left: 2px;
            // margin: 2px 0 }` with the browser marker outside the li box. Reproduce with an
            // 17px right-aligned marker column + 3px gap so item text starts at +20px
            // (li x595 + 2px padding) and wrapped lines align to that column.
            let mut children = Vec::with_capacity(items.len());
            let mut counter = 0usize;
            for item in items {
                let indent = item.len() - item.trim_start_matches(' ').len();
                let depth = (indent / 2).min(3);
                let body = item.trim_start();
                let marker = if ordered {
                    counter += 1;
                    format!("{counter}.")
                } else {
                    match depth {
                        0 => "\u{2022}".to_string(),
                        1 => "\u{25E6}".to_string(),
                        _ => "\u{25AA}".to_string(),
                    }
                };
                children.push(
                    div()
                        .flex()
                        .flex_row()
                        .w_full()
                        .pl(px(depth as f32 * 20.))
                        .gap(px(3.))
                        .child(
                            div()
                                .w(px(17.))
                                .flex_none()
                                .flex()
                                .justify_end()
                                .text_color(theme.portal_ink(0.56))
                                .child(marker),
                        )
                        .child(div().flex_1().min_w(px(0.)).child(inline_text(
                            body,
                            theme,
                            base_color,
                            InlineStyle::default(),
                        ))),
                );
            }
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(3.25))
                .pb(px(4.))
                .children(children)
                .into_any_element()
        }
        Block::Rule => div()
            .w_full()
            .h(px(1.))
            .my(px(4.))
            .bg(theme.border())
            .into_any_element(),
        Block::Table { header, rows } => {
            let row_count = rows.len();
            let mut all_rows = Vec::with_capacity(row_count + 1);
            let header_cells = header.iter().map(|cell| {
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .px(px(10.))
                    .py(px(6.))
                    .child(inline_text(
                        cell,
                        theme,
                        theme.foreground(),
                        InlineStyle {
                            bold: true,
                            ..Default::default()
                        },
                    ))
            });
            all_rows.push(
                div()
                    .flex()
                    .flex_row()
                    .w_full()
                    .bg(theme.subtle())
                    .border_b_1()
                    .border_color(theme.border())
                    .children(header_cells)
                    .into_any_element(),
            );
            for row in rows {
                let is_last = all_rows.len() == row_count;
                let cells = row.into_iter().map(|cell| {
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .px(px(10.))
                        .py(px(6.))
                        .child(inline_text(
                            &cell,
                            theme,
                            base_color,
                            InlineStyle::default(),
                        ))
                });
                let mut row_el = div().flex().flex_row().w_full().children(cells);
                if !is_last {
                    row_el = row_el.border_b_1().border_color(theme.border());
                }
                all_rows.push(row_el.into_any_element());
            }
            div()
                .w_full()
                .rounded(px(6.))
                .border_1()
                .border_color(theme.border())
                .overflow_hidden()
                .flex()
                .flex_col()
                .children(all_rows)
                .into_any_element()
        }
    }
}

fn render_code_block(language: String, code: String, theme: &Theme) -> AnyElement {
    let label = if language.is_empty() {
        "text".to_string()
    } else {
        language.to_ascii_lowercase()
    };
    let copy_code = code.clone();
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .px(px(12.))
        .py(px(6.))
        .border_b_1()
        .border_color(theme.code_border())
        .child(
            div()
                .text_size(px(11.))
                .line_height(px(16.))
                .font(mono_font(FontWeight::MEDIUM))
                .text_color(theme.muted_fg())
                .child(label.clone()),
        )
        .child(
            div()
                .id("copy-code")
                .text_size(px(11.))
                .line_height(px(16.))
                .text_color(theme.text_tertiary())
                .cursor_pointer()
                .hover(|style| style.text_color(theme.foreground()))
                .child("Copy")
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy_code.clone()));
                }),
        );

    let mut lines: Vec<AnyElement> = Vec::new();
    let raw_lines: Vec<&str> = code.split('\n').collect();
    for line in &raw_lines {
        let runs = highlight_code_line(line, &label, theme);
        let text = if line.is_empty() { " " } else { *line };
        let runs = if line.is_empty() {
            vec![code_run(1, theme, theme.muted_fg())]
        } else {
            runs
        };
        lines.push(
            div()
                .w_full()
                .text_size(px(12.5))
                .line_height(px(19.))
                .font(mono_font(FontWeight::NORMAL))
                .child(StyledText::new(text.to_string()).with_runs(runs))
                .into_any_element(),
        );
    }

    div()
        .w_full()
        .rounded(px(8.))
        .border_1()
        .border_color(theme.code_border())
        .bg(theme.code_bg())
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(header)
        .child(
            div()
                .w_full()
                .px(px(12.))
                .py(px(10.))
                .flex()
                .flex_col()
                .children(lines),
        )
        .into_any_element()
}

fn code_run(len: usize, _theme: &Theme, color: Hsla) -> TextRun {
    TextRun {
        len,
        font: mono_font(FontWeight::NORMAL),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    }
}

struct CodeColors {
    keyword: Hsla,
    string: Hsla,
    comment: Hsla,
    number: Hsla,
    function: Hsla,
    kind: Hsla,
    plain: Hsla,
}

fn code_colors(theme: &Theme) -> CodeColors {
    let pick = |dark: u32, light: u32| -> Hsla {
        if theme.is_dark {
            rgb(dark).into()
        } else {
            rgb(light).into()
        }
    };
    CodeColors {
        keyword: pick(0xff7b72, 0xcf222e),
        string: pick(0xa5d6ff, 0x0a3069),
        comment: pick(0x8b949e, 0x6e7781),
        number: pick(0x79c0ff, 0x0550ae),
        function: pick(0xd2a8ff, 0x8250df),
        kind: pick(0xffa657, 0x953800),
        plain: theme.foreground(),
    }
}

fn keywords_for(language: &str) -> &'static [&'static str] {
    match language {
        "rust" | "rs" => &[
            "as", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern", "fn",
            "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref",
            "return", "self", "Self", "static", "struct", "super", "trait", "type", "unsafe",
            "use", "where", "while", "async", "await", "true", "false",
        ],
        "js" | "javascript" | "ts" | "typescript" | "tsx" | "jsx" => &[
            "async",
            "await",
            "break",
            "case",
            "catch",
            "class",
            "const",
            "continue",
            "default",
            "delete",
            "do",
            "else",
            "export",
            "extends",
            "false",
            "finally",
            "for",
            "function",
            "if",
            "import",
            "in",
            "instanceof",
            "let",
            "new",
            "null",
            "of",
            "return",
            "static",
            "super",
            "switch",
            "this",
            "throw",
            "true",
            "try",
            "typeof",
            "undefined",
            "var",
            "void",
            "while",
            "yield",
            "interface",
            "type",
        ],
        "python" | "py" => &[
            "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del",
            "elif", "else", "except", "False", "finally", "for", "from", "global", "if", "import",
            "in", "is", "lambda", "None", "nonlocal", "not", "or", "pass", "raise", "return",
            "True", "try", "while", "with", "yield",
        ],
        "bash" | "sh" | "shell" | "zsh" => &[
            "if", "then", "else", "elif", "fi", "for", "while", "do", "done", "case", "esac",
            "function", "in", "export", "local", "return", "exit", "echo", "cd", "set",
        ],
        "json" => &["true", "false", "null"],
        _ => &[],
    }
}

fn highlight_code_line(line: &str, language: &str, theme: &Theme) -> Vec<TextRun> {
    let colors = code_colors(theme);
    let keywords = keywords_for(language);
    let line_comment: Option<&str> = match language {
        "python" | "py" | "bash" | "sh" | "shell" | "zsh" | "toml" | "yaml" | "yml" => Some("#"),
        _ => Some("//"),
    };
    let mut runs: Vec<TextRun> = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0usize;

    let push = |runs: &mut Vec<TextRun>, len: usize, color: Hsla, weight: FontWeight| {
        if len == 0 {
            return;
        }
        let mut font = mono_font(weight);
        font.style = FontStyle::Normal;
        runs.push(TextRun {
            len,
            font,
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        });
    };

    while i < bytes.len() {
        let rest = &line[i..];
        if let Some(marker) = line_comment {
            if rest.starts_with(marker) {
                push(&mut runs, rest.len(), colors.comment, FontWeight::NORMAL);
                break;
            }
        }
        let ch = rest.chars().next().unwrap();
        if ch == '"' || ch == '\'' || ch == '`' {
            let quote = ch;
            let mut end = i + ch.len_utf8();
            let mut escaped = false;
            let mut closed = false;
            while end < bytes.len() {
                let c = line[end..].chars().next().unwrap();
                end += c.len_utf8();
                if escaped {
                    escaped = false;
                    continue;
                }
                if c == '\\' && quote != '`' {
                    escaped = true;
                    continue;
                }
                if c == quote {
                    closed = true;
                    break;
                }
            }
            let _ = closed;
            push(&mut runs, end - i, colors.string, FontWeight::NORMAL);
            i = end;
            continue;
        }
        if ch.is_ascii_digit() {
            let mut end = i + ch.len_utf8();
            while end < bytes.len() {
                let c = line[end..].chars().next().unwrap();
                if c.is_ascii_alphanumeric() || c == '.' || c == '_' {
                    end += c.len_utf8();
                } else {
                    break;
                }
            }
            push(&mut runs, end - i, colors.number, FontWeight::NORMAL);
            i = end;
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            let mut end = i + ch.len_utf8();
            while end < bytes.len() {
                let c = line[end..].chars().next().unwrap();
                if c.is_ascii_alphanumeric() || c == '_' {
                    end += c.len_utf8();
                } else {
                    break;
                }
            }
            let ident = &line[i..end];
            let after = line[end..].trim_start();
            let (color, weight) = if keywords.contains(&ident) {
                (colors.keyword, FontWeight::SEMIBOLD)
            } else if after.starts_with('(') {
                (colors.function, FontWeight::NORMAL)
            } else if ident.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                (colors.kind, FontWeight::NORMAL)
            } else {
                (colors.plain, FontWeight::NORMAL)
            };
            push(&mut runs, end - i, color, weight);
            i = end;
            continue;
        }
        // Consume a run of plain whitespace/punctuation.
        let mut end = i + ch.len_utf8();
        while end < bytes.len() {
            let rest = &line[end..];
            if let Some(marker) = line_comment {
                if rest.starts_with(marker) {
                    break;
                }
            }
            let c = rest.chars().next().unwrap();
            if c.is_ascii_alphanumeric() || c == '_' || c == '"' || c == '\'' || c == '`' {
                break;
            }
            end += c.len_utf8();
        }
        push(&mut runs, end - i, colors.plain, FontWeight::NORMAL);
        i = end;
    }
    if runs.is_empty() {
        push(
            &mut runs,
            line.len().max(1),
            colors.plain,
            FontWeight::NORMAL,
        );
    }
    runs
}

fn inline_text(text: &str, theme: &Theme, base_color: Hsla, base: InlineStyle) -> StyledText {
    let mut spans: Vec<(String, InlineStyle)> = Vec::new();
    parse_inline(text, base, &mut spans);
    // Merge adjacent spans with identical styles.
    let mut merged: Vec<(String, InlineStyle)> = Vec::new();
    for (text, style) in spans {
        if text.is_empty() {
            continue;
        }
        if let Some(last) = merged.last_mut() {
            if last.1 == style {
                last.0.push_str(&text);
                continue;
            }
        }
        merged.push((text, style));
    }
    if merged.is_empty() {
        merged.push((" ".to_string(), base));
    }
    let plain: String = merged.iter().map(|(text, _)| text.as_str()).collect();
    let mut runs = Vec::with_capacity(merged.len());
    for (text, style) in &merged {
        // Oracle prose is fw500 (Mona Sans medium); `<strong>` is fw600 (semibold).
        let weight = if style.bold {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        };
        let mut font = if style.code {
            mono_font(weight)
        } else {
            ui_font(weight)
        };
        if style.italic {
            font.style = FontStyle::Italic;
        }
        let color = if style.code {
            if theme.is_dark {
                rgb(0xffffff).opacity(0.88).into()
            } else {
                rgb(0x141414).opacity(0.88).into()
            }
        } else if style.link {
            theme.primary()
        } else {
            base_color
        };
        runs.push(TextRun {
            len: text.len(),
            font,
            color,
            background_color: style
                .code
                .then(|| theme.portal_ink(if theme.is_dark { 0.05 } else { 0.02 })),
            underline: style.link.then(|| UnderlineStyle {
                color: Some(color),
                thickness: px(1.),
                wavy: false,
            }),
            strikethrough: style.strike.then(|| StrikethroughStyle {
                thickness: px(1.),
                color: Some(color),
            }),
        });
    }
    StyledText::new(plain).with_runs(runs)
}

fn parse_inline(text: &str, style: InlineStyle, out: &mut Vec<(String, InlineStyle)>) {
    let mut buf = String::new();
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        let ch = rest.chars().next().unwrap();
        if ch == '\\' {
            if let Some(next) = rest[1..].chars().next() {
                buf.push(next);
                i += 1 + next.len_utf8();
                continue;
            }
        }
        if ch == '`' {
            if let Some(end) = rest[1..].find('`') {
                if !buf.is_empty() {
                    out.push((std::mem::take(&mut buf), style));
                }
                let mut code_style = style;
                code_style.code = true;
                out.push((rest[1..1 + end].to_string(), code_style));
                i += 1 + end + 1;
                continue;
            }
        }
        if rest.starts_with("**") || rest.starts_with("__") {
            let marker = &rest[..2];
            if let Some(end) = rest[2..].find(marker) {
                if !buf.is_empty() {
                    out.push((std::mem::take(&mut buf), style));
                }
                let mut inner = style;
                inner.bold = true;
                parse_inline(&rest[2..2 + end], inner, out);
                i += 2 + end + 2;
                continue;
            }
        }
        if let Some(after) = rest.strip_prefix("~~") {
            if let Some(end) = after.find("~~") {
                if !buf.is_empty() {
                    out.push((std::mem::take(&mut buf), style));
                }
                let mut inner = style;
                inner.strike = true;
                parse_inline(&after[..end], inner, out);
                i += 2 + end + 2;
                continue;
            }
        }
        if ch == '*' || ch == '_' {
            let prev_alnum = text[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric());
            let allow = ch != '_' || !prev_alnum;
            if allow {
                if let Some(end) = rest[1..].find(ch) {
                    let inner_text = &rest[1..1 + end];
                    let after_alnum = rest[1 + end + 1..]
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_alphanumeric());
                    if !inner_text.is_empty() && !(ch == '_' && after_alnum) {
                        if !buf.is_empty() {
                            out.push((std::mem::take(&mut buf), style));
                        }
                        let mut inner = style;
                        inner.italic = true;
                        parse_inline(inner_text, inner, out);
                        i += 1 + end + 1;
                        continue;
                    }
                }
            }
        }
        if ch == '[' {
            if let Some(label_end) = rest[1..].find("](") {
                let after = &rest[1 + label_end + 2..];
                if let Some(url_end) = after.find(')') {
                    if !buf.is_empty() {
                        out.push((std::mem::take(&mut buf), style));
                    }
                    let mut link_style = style;
                    link_style.link = true;
                    parse_inline(&rest[1..1 + label_end], link_style, out);
                    i += 1 + label_end + 2 + url_end + 1;
                    continue;
                }
            }
        }
        buf.push(ch);
        i += ch.len_utf8();
    }
    if !buf.is_empty() {
        out.push((buf, style));
    }
}

fn is_table_separator(line: &str) -> bool {
    let trimmed = line.trim();
    if !trimmed.contains('-') || !trimmed.contains('|') {
        return false;
    }
    trimmed
        .chars()
        .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

fn split_table_row(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let trimmed = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let trimmed = trimmed.strip_suffix('|').unwrap_or(trimmed);
    trimmed
        .split('|')
        .map(|cell| cell.trim().to_string())
        .collect()
}

fn is_block_start(lines: &[&str], i: usize) -> bool {
    let line = lines[i];
    let trimmed = line.trim_start();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
        return true;
    }
    if trimmed.starts_with('#') {
        let hashes = trimmed.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
            return true;
        }
    }
    if trimmed.starts_with("> ") || trimmed == ">" {
        return true;
    }
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return true;
    }
    if is_ordered_item(trimmed).is_some() {
        return true;
    }
    if trimmed == "---" || trimmed == "***" || trimmed == "___" {
        return true;
    }
    if trimmed.contains('|') && i + 1 < lines.len() && is_table_separator(lines[i + 1]) {
        return true;
    }
    false
}

fn is_ordered_item(trimmed: &str) -> Option<(usize, &str, usize)> {
    let digits = trimmed.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let rest = &trimmed[digits..];
    let rest = rest.strip_prefix(". ")?.to_string();
    let _ = rest;
    let content = &trimmed[digits + 2..];
    let indent = trimmed.len() - trimmed.trim_start_matches(' ').len();
    Some((digits, content, indent))
}

fn parse_blocks(text: &str) -> Vec<Block> {
    let lines: Vec<&str> = text.lines().collect();
    let mut blocks = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let fence = &trimmed[..3];
            let language = trimmed[3..].trim().to_string();
            let mut code_lines = Vec::new();
            i += 1;
            while i < lines.len() && !lines[i].trim_start().starts_with(fence) {
                code_lines.push(lines[i]);
                i += 1;
            }
            if i < lines.len() {
                i += 1;
            }
            blocks.push(Block::Code {
                language,
                code: code_lines.join("\n"),
            });
            continue;
        }
        if trimmed.starts_with('#') {
            let hashes = trimmed.chars().take_while(|c| *c == '#').count();
            if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
                blocks.push(Block::Heading(
                    hashes as u8,
                    trimmed[hashes..]
                        .trim_start()
                        .trim_end_matches('#')
                        .trim()
                        .to_string(),
                ));
                i += 1;
                continue;
            }
        }
        if trimmed == "---" || trimmed == "***" || trimmed == "___" {
            blocks.push(Block::Rule);
            i += 1;
            continue;
        }
        if trimmed.starts_with('>') {
            let mut quote_lines = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('>') {
                let stripped = lines[i].trim_start().strip_prefix('>').unwrap_or(lines[i]);
                quote_lines.push(stripped.strip_prefix(' ').unwrap_or(stripped));
                i += 1;
            }
            blocks.push(Block::Quote(quote_lines.join("\n")));
            continue;
        }
        if trimmed.contains('|') && i + 1 < lines.len() && is_table_separator(lines[i + 1]) {
            let header = split_table_row(line);
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() && lines[i].contains('|') && !lines[i].trim().is_empty() {
                rows.push(split_table_row(lines[i]));
                i += 1;
            }
            blocks.push(Block::Table { header, rows });
            continue;
        }
        let is_bullet =
            trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ");
        if is_bullet || is_ordered_item(trimmed).is_some() {
            let ordered = !is_bullet;
            let mut items = Vec::new();
            while i < lines.len() {
                let current = lines[i];
                let current_trimmed = current.trim_start();
                let indent = current.len() - current_trimmed.len();
                if current_trimmed.starts_with("- ")
                    || current_trimmed.starts_with("* ")
                    || current_trimmed.starts_with("+ ")
                {
                    if ordered {
                        break;
                    }
                    let body = &current_trimmed[2..];
                    items.push(format!("{}{}", " ".repeat(indent.min(6)), body));
                    i += 1;
                } else if let Some((_digits, content, _indent)) = is_ordered_item(current_trimmed) {
                    if !ordered {
                        break;
                    }
                    items.push(format!("{}{}", " ".repeat(indent.min(6)), content));
                    i += 1;
                } else if !current_trimmed.is_empty() && indent >= 2 && !items.is_empty() {
                    // Lazy continuation of the previous item.
                    if let Some(last) = items.last_mut() {
                        last.push(' ');
                        last.push_str(current_trimmed);
                    }
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(Block::List { ordered, items });
            continue;
        }
        // Paragraph: gather until blank line or another block opener.
        let mut paragraph = Vec::new();
        while i < lines.len() {
            if !paragraph.is_empty() && is_block_start(&lines, i) {
                break;
            }
            let current = lines[i].trim();
            if current.is_empty() {
                break;
            }
            paragraph.push(current);
            i += 1;
        }
        blocks.push(Block::Paragraph(paragraph.join(" ")));
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_parser_handles_code_bold_italic_links_and_strike() {
        let mut spans = Vec::new();
        parse_inline(
            "hello **bold** and `code` and *em* and [link](https://x) and ~~gone~~",
            InlineStyle::default(),
            &mut spans,
        );
        assert!(spans.iter().any(|(t, s)| t == "bold" && s.bold));
        assert!(spans.iter().any(|(t, s)| t == "code" && s.code));
        assert!(spans.iter().any(|(t, s)| t == "em" && s.italic));
        assert!(spans.iter().any(|(t, s)| t == "link" && s.link));
        assert!(spans.iter().any(|(t, s)| t == "gone" && s.strike));
        let joined: String = spans.iter().map(|(t, _)| t.as_str()).collect();
        assert!(joined.contains("hello ") && !joined.contains('*') && !joined.contains('`'));
    }

    #[test]
    fn block_parser_recognizes_fences_headings_lists_quotes_tables() {
        let blocks = parse_blocks(
            "# Title\n\nIntro text.\n\n- one\n- two\n\n> quoted\n\n```rust\nfn main() {}\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n",
        );
        assert!(matches!(&blocks[0], Block::Heading(1, t) if t == "Title"));
        assert!(matches!(&blocks[1], Block::Paragraph(t) if t == "Intro text."));
        assert!(matches!(&blocks[2], Block::List { ordered: false, items } if items.len() == 2));
        assert!(matches!(&blocks[3], Block::Quote(t) if t == "quoted"));
        assert!(
            matches!(&blocks[4], Block::Code { language, code } if language == "rust" && code == "fn main() {}")
        );
        assert!(
            matches!(&blocks[5], Block::Table { header, rows } if header == &vec!["a".to_string(), "b".to_string()] && rows.len() == 1)
        );
    }

    #[test]
    fn rust_highlighter_preserves_byte_lengths() {
        let theme = Theme::default();
        let line = "fn main() { let s = \"hi\"; // comment";
        let runs = highlight_code_line(line, "rust", &theme);
        let total: usize = runs.iter().map(|r| r.len).sum();
        assert_eq!(total, line.len());
        assert!(runs.len() >= 4);
    }
}
