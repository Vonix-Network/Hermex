//! Chat view: header, transcript, streaming assistant block, composer, model picker.

fn format_attachment_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

use gpui::{
    div, prelude::*, px, rgb, AnyElement, BoxShadow, Context, FontWeight, Hsla, IntoElement,
    ParentElement, SharedString, Styled,
};

use crate::app::{
    now_epoch, AppView, HermexApp, LiveToolCall, SettingsTab, ToolCallItem, UiMessage,
};
use crate::icons::icon;
use crate::markdown::render_markdown;
use crate::style::{display_font, BODY_TEXT, RADIUS, SMALL_TEXT};

/// Human label for a stored model id (`anthropic/claude-sonnet-4.5` -> `Sonnet 4.5`).
pub(crate) fn model_display_name(model: &str) -> String {
    if model.trim().is_empty() {
        return "Sonnet 4.5".to_owned();
    }
    let last = model.rsplit('/').next().unwrap_or(model);
    let cleaned = last.strip_prefix("claude-").unwrap_or(last);
    let parts: Vec<String> = cleaned
        .split('-')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect();
    if parts.is_empty() {
        model.to_owned()
    } else {
        parts.join(" ")
    }
}

impl HermexApp {
    pub(crate) fn active_model_label(&self) -> String {
        model_display_name(&self.active_model)
    }

    pub(crate) fn render_chat(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let is_empty = self.messages.is_empty()
            && self.stream_text.is_empty()
            && self.stream_reasoning.is_empty()
            && self.stream_calls.is_empty()
            && !self.streaming
            && self.messages_error.is_none();
        if is_empty {
            div()
                .relative()
                .flex()
                .flex_col()
                .flex_1()
                .w_full()
                .min_h(px(0.))
                .min_w(px(0.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .w_full()
                        .min_h(px(0.))
                        .items_center()
                        .justify_center()
                        .pb(px(30.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .w(px(650.))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .w_full()
                                        .px(px(5.))
                                        .child(
                                            div()
                                                .relative()
                                                .top(px(1.))
                                                .flex()
                                                .flex_row()
                                                .font(display_font(FontWeight::NORMAL))
                                                .text_size(px(40.))
                                                .line_height(px(44.))
                                                .text_color(theme.portal_ink(1.0))
                                                .whitespace_nowrap()
                                                .child(tracked_heading("Welcome to Hermex Agent")),
                                        )
                                        .child(div().h(px(8.)))
                                        .child(
                                            div()
                                                .text_size(px(14.))
                                                .line_height(px(21.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme.portal_ink(if theme.is_dark {
                                                    0.7
                                                } else {
                                                    0.8
                                                }))
                                                .child(
                                                    "What would you like your agent to work on?",
                                                ),
                                        ),
                                )
                                .child(div().h(px(24.)))
                                .child(self.render_composer(cx, 650.)),
                        ),
                )
                .into_any_element()
        } else {
            div()
                .relative()
                .flex()
                .flex_col()
                .flex_1()
                .w_full()
                .min_h(px(0.))
                .min_w(px(0.))
                .child(self.render_transcript(cx))
                .child(
                    div()
                        .absolute()
                        .bottom(px(0.))
                        .left(px(0.))
                        .right(px(0.))
                        .flex()
                        .justify_center()
                        .pb(px(12.))
                        .child(self.render_composer(cx, 710.)),
                )
                .into_any_element()
        }
    }

    fn render_transcript(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let mut body = div().flex().flex_col().gap(px(17.)).w_full();
        if self.messages_loading && self.messages.is_empty() {
            body = body.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.text_tertiary())
                    .child("Loading messages\u{2026}"),
            );
        }
        for message in &self.messages {
            body = body.child(self.render_message(message, cx));
        }
        if self.has_live_block() {
            body = body.child(self.render_live_block());
        }
        if let Some(error) = &self.stream_error {
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap_2()
                    .px(px(12.))
                    .py(px(9.))
                    .rounded(px(RADIUS))
                    .border_1()
                    .border_color(theme.destructive())
                    .bg(theme.subtle())
                    .child(div().mt(px(1.)).child(icon(
                        "icons/alert.svg",
                        14.0,
                        theme.destructive(),
                    )))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(theme.destructive())
                            .child(error.clone()),
                    ),
            );
        }
        if let Some(error) = &self.messages_error {
            body = body.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.destructive())
                    .child(format!("Could not load messages: {error}")),
            );
        }
        let scroll = div()
            .id("transcript")
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .child(
                div().w_full().flex().justify_center().child(
                    div()
                        .w(px(660.))
                        .flex()
                        .flex_col()
                        .pt(px(1.))
                        .pb(px(130.))
                        .child(body),
                ),
            );
        scroll.into_any_element()
    }

    fn has_live_block(&self) -> bool {
        self.streaming
            || self.pending_finish
            || !self.stream_text.is_empty()
            || !self.stream_reasoning.is_empty()
            || !self.stream_calls.is_empty()
            || self.stream_error.is_some()
    }

    fn render_message(&self, message: &UiMessage, _cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        match message.role.as_str() {
            "user" => {
                let copied = message.content.clone();
                let action_ink = theme.portal_ink(if theme.is_dark { 0.7 } else { 0.8 });
                div()
                    .flex()
                    .flex_col()
                    .w(px(692.))
                    .mx(px(-16.))
                    .px(px(16.))
                    .py(px(12.))
                    .child(
                        div().w_full().flex().justify_end().child(
                            div()
                                .max_w(px(396.))
                                .min_h(px(56.78))
                                .px(px(9.))
                                .py(px(5.))
                                .rounded(px(6.))
                                .bg(theme.user_bubble())
                                .border_1()
                                .border_color(theme.portal_ink(0.0))
                                .text_size(px(BODY_TEXT))
                                .line_height(px(22.4))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.portal_ink(1.0))
                                .child(message.content.clone()),
                        ),
                    )
                    .child(
                        div()
                            .relative()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_end()
                            .h(px(44.))
                            .w_full()
                            .child(
                                div()
                                    .id("user-action-edit")
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size(px(44.))
                                    .rounded(px(3.))
                                    .cursor_pointer()
                                    .hover(|style| style.bg(theme.portal_ink(0.05)))
                                    .child(icon("icons/pencil-pixel.svg", 16.0, action_ink)),
                            )
                            .child(
                                div()
                                    .id("user-action-copy")
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size(px(44.))
                                    .rounded(px(6.))
                                    .cursor_pointer()
                                    .hover(|style| style.bg(theme.portal_ink(0.05)))
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                            copied.clone(),
                                        ));
                                    })
                                    .child(icon("icons/undo.svg", 14.0, action_ink)),
                            )
                            .child(
                                // Reply sits over the edit button (`right:48`, `top:6`,
                                // 32×32) in the oracle action group.
                                div()
                                    .id("user-action-reply")
                                    .absolute()
                                    .top(px(6.))
                                    .right(px(48.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size(px(32.))
                                    .rounded(px(6.))
                                    .cursor_pointer()
                                    .hover(|style| style.bg(theme.portal_ink(0.05)))
                                    .child(icon("icons/corner-up-left.svg", 11.0, action_ink)),
                            ),
                    )
                    .into_any_element()
            }
            "tool" => {
                let name = message
                    .tool_name
                    .clone()
                    .unwrap_or_else(|| "tool".to_owned());
                self.render_tool_card(&name, &message.content, false, false)
            }
            "assistant" => {
                let copied = message.content.clone();
                let action_ink = theme.portal_ink(if theme.is_dark { 0.64 } else { 0.72 });
                let mut column = div().flex().flex_col().gap(px(4.)).w_full().min_w(px(0.));
                if !message.content.trim().is_empty() {
                    column = column.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .w_full()
                            .text_size(px(BODY_TEXT))
                            .line_height(px(22.4))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.portal_ink(0.96))
                            .children(render_markdown(&message.content, theme)),
                    );
                }
                for call in &message.tool_calls {
                    column = column.child(self.render_static_tool_call(call));
                }
                if message.content.trim().is_empty() && message.tool_calls.is_empty() {
                    column = column.child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme.portal_ink(0.6))
                            .child("(empty response)"),
                    );
                }
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .child(column)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_end()
                            .gap(px(4.))
                            .h(px(44.))
                            .w_full()
                            .child(
                                div()
                                    .id("assistant-action-copy")
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size(px(44.))
                                    .rounded(px(6.))
                                    .opacity(0.5)
                                    .cursor_pointer()
                                    .hover(|style| style.bg(theme.portal_ink(0.05)))
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                            copied.clone(),
                                        ));
                                    })
                                    .child(icon("icons/copy.svg", 14.0, action_ink)),
                            )
                            .child(
                                div()
                                    .id("assistant-action-menu")
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size(px(44.))
                                    .rounded(px(6.))
                                    .opacity(0.5)
                                    .cursor_pointer()
                                    .hover(|style| style.bg(theme.portal_ink(0.05)))
                                    .child(icon("icons/dots.svg", 14.0, action_ink)),
                            ),
                    )
                    .into_any_element()
            }
            _ => div()
                .text_size(px(12.))
                .text_color(theme.portal_ink(0.6))
                .child(message.content.clone())
                .into_any_element(),
        }
    }

    fn render_static_tool_call(&self, call: &ToolCallItem) -> AnyElement {
        let theme = &self.theme;
        let args = call.arguments.trim();
        let summary = if args.is_empty() {
            String::new()
        } else if args.chars().count() > 220 {
            let truncated: String = args.chars().take(220).collect();
            format!("{truncated}\u{2026}")
        } else {
            args.to_owned()
        };
        let mut card = div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .px(px(12.))
            .py(px(8.))
            .rounded(px(RADIUS))
            .border_1()
            .border_color(theme.border())
            .bg(theme.card())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(icon("icons/terminal.svg", 13.0, theme.text_secondary()))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(call.name.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(theme.text_tertiary())
                            .child("tool call"),
                    ),
            );
        if !summary.is_empty() {
            card = card.child(
                div()
                    .font_family(crate::style::mono_family())
                    .text_size(px(11.5))
                    .text_color(theme.text_secondary())
                    .child(summary),
            );
        }
        card.into_any_element()
    }

    fn render_tool_card(
        &self,
        name: &str,
        content: &str,
        is_error: bool,
        pending: bool,
    ) -> AnyElement {
        let theme = &self.theme;
        let (icon_path, tint) = if pending {
            ("icons/clock.svg", theme.text_secondary())
        } else if is_error {
            ("icons/alert.svg", theme.destructive())
        } else {
            ("icons/check.svg", theme.success())
        };
        let trimmed = content.trim();
        let body_text = if trimmed.chars().count() > 1200 {
            let truncated: String = trimmed.chars().take(1200).collect();
            format!("{truncated}\u{2026}")
        } else {
            trimmed.to_owned()
        };
        let mut card = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .px(px(12.))
            .py(px(8.))
            .rounded(px(RADIUS))
            .border_1()
            .border_color(if is_error {
                theme.destructive()
            } else {
                theme.border()
            })
            .bg(theme.card())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(icon(icon_path, 13.0, tint))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(name.to_owned()),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(theme.text_tertiary())
                            .child(if pending {
                                "running\u{2026}"
                            } else if is_error {
                                "error"
                            } else {
                                "result"
                            }),
                    ),
            );
        if !body_text.is_empty() {
            card = card.child(
                div()
                    .font_family(crate::style::mono_family())
                    .text_size(px(11.5))
                    .line_height(px(17.))
                    .text_color(theme.text_secondary())
                    .child(body_text),
            );
        }
        card.into_any_element()
    }

    fn render_live_block(&self) -> AnyElement {
        let theme = &self.theme;
        let mut column = div().flex().flex_col().gap(px(8.)).w_full().min_w(px(0.));
        if !self.stream_reasoning.is_empty() {
            column = column.child(
                div()
                    .px(px(10.))
                    .py(px(8.))
                    .border_l_2()
                    .border_color(theme.portal_hairline())
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(theme.portal_ink(0.55))
                    .child(self.stream_reasoning.clone()),
            );
        }
        for call in &self.stream_calls {
            column = column.child(self.render_tool_card(
                &call.name,
                call.result.as_deref().unwrap_or(&call.arguments),
                call.is_error,
                call.pending,
            ));
        }
        if !self.stream_text.is_empty() {
            column = column.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .w_full()
                    .text_size(px(BODY_TEXT))
                    .line_height(px(22.4))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.portal_ink(0.96))
                    .children(render_markdown(&self.stream_text, theme)),
            );
        }
        if self.streaming && self.stream_text.is_empty() && self.stream_calls.is_empty() {
            column = column.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .text_color(theme.text_tertiary())
                    .child(icon("icons/clock.svg", 13.0, theme.text_tertiary()))
                    .child(if self.stream_reasoning.is_empty() {
                        "Thinking\u{2026}"
                    } else {
                        "Reasoning\u{2026}"
                    }),
            );
        }
        div()
            .flex()
            .flex_col()
            .w_full()
            .child(column)
            .into_any_element()
    }

    fn render_composer(&self, cx: &mut Context<Self>, width: f32) -> AnyElement {
        let theme = &self.theme;
        let dark = theme.is_dark;
        let busy = self.streaming || self.pending_finish;

        let mut attachments_row = if self.attachments.is_empty() {
            None
        } else {
            Some(div().flex().flex_row().flex_wrap().gap_2().pb(px(8.)))
        };
        for attachment in &self.attachments {
            let name = attachment.name.clone();
            let size_label = format_attachment_size(attachment.size);
            let chip = div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .px(px(8.))
                .py(px(4.))
                .rounded(px(6.))
                .border_1()
                .border_color(theme.portal_ink(0.10))
                .bg(theme.portal_soft())
                .text_size(px(11.))
                .text_color(theme.portal_ink(0.9))
                .child(icon("icons/file.svg", 12.0, theme.portal_ink(0.64)))
                .child(format!("{name} ({size_label})"))
                .child(
                    div()
                        .id(gpui::SharedString::from(format!("remove-att-{name}")))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(16.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.portal_hover()))
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.remove_attachment(&name, cx)),
                        )
                        .child(icon("icons/x.svg", 11.0, theme.portal_ink(0.64))),
                );
            attachments_row = match attachments_row {
                Some(row) => Some(row.child(chip)),
                None => Some(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap_2()
                        .pb(px(8.))
                        .child(chip),
                ),
            };
        }

        let paperclip = div()
            .id("attach-button")
            .flex()
            .items_center()
            .justify_center()
            .size(px(44.))
            .rounded(px(10.))
            .cursor_pointer()
            .hover(|style| style.bg(theme.portal_ink(0.06)))
            .on_click(cx.listener(|this, _, window, cx| this.pick_attachment(window, cx)))
            .child(icon(
                "icons/plus-composer.svg",
                22.857,
                theme.portal_ink(if dark { 0.7 } else { 0.8 }),
            ));

        let talk_bg = theme.portal_ink(0.9);
        let send_button = if busy {
            div()
                .id("stop-button")
                .flex()
                .items_center()
                .justify_center()
                .size(px(44.))
                .rounded(px(999.))
                .bg(talk_bg)
                .cursor_pointer()
                .hover(|style| style.opacity(0.88))
                .on_click(cx.listener(|this, _, _, cx| this.stop_streaming(cx)))
                .child(icon("icons/stop.svg", 14.0, theme.portal_composer()))
        } else {
            div()
                .id("send-button")
                .flex()
                .items_center()
                .justify_center()
                .size(px(44.))
                .rounded(px(999.))
                .bg(talk_bg)
                .cursor_pointer()
                .hover(|style| style.opacity(0.88))
                .on_click(cx.listener(|this, _, window, cx| this.send_message(window, cx)))
                .child(icon(
                    "icons/waveform-composer.svg",
                    14.0,
                    theme.portal_composer(),
                ))
        };

        let model_pill = div()
            .id("model-picker-trigger")
            .flex()
            .flex_row()
            .items_center()
            .h(px(44.))
            .pl(px(10.))
            .pr(px(6.))
            .rounded(px(8.))
            .cursor_pointer()
            .when(self.model_picker_open, |el| el.bg(theme.portal_ink(0.10)))
            .hover(|style| style.bg(theme.portal_ink(0.04)))
            .on_click(cx.listener(|this, _, _, cx| {
                this.model_picker_open = !this.model_picker_open;
                if this.model_picker_open {
                    this.load_model_options();
                }
                cx.notify();
            }))
            .child(
                div()
                    .text_size(px(14.))
                    .line_height(px(20.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.portal_ink(0.9))
                    .whitespace_nowrap()
                    .child(self.active_model_label()),
            );

        let effort_pill = div()
            .id("effort-picker")
            .flex()
            .flex_row()
            .items_center()
            .h(px(44.))
            .pl(px(10.))
            .pr(px(6.))
            .gap(px(6.))
            .rounded(px(8.))
            .cursor_pointer()
            .hover(|style| style.bg(theme.portal_ink(0.04)))
            .child(
                div()
                    .text_size(px(14.))
                    .line_height(px(20.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.portal_ink(0.72))
                    .whitespace_nowrap()
                    .child("Med"),
            )
            .child(div().opacity(0.5).child(icon(
                "icons/chevron-down-caret.svg",
                10.0,
                theme.portal_ink(0.72),
            )));

        let mic_button = div()
            .id("voice-button")
            .absolute()
            .left(px(0.))
            .top(px(0.))
            .flex()
            .items_center()
            .justify_center()
            .size(px(44.))
            .rounded(px(10.))
            .cursor_pointer()
            .hover(|style| style.bg(theme.portal_ink(0.04)))
            .child(icon(
                "icons/mic-composer.svg",
                14.0,
                theme.portal_ink(if dark { 0.64 } else { 0.72 }),
            ));

        let voice_button = div()
            .id("voice-toggle")
            .absolute()
            .left(px(31.))
            .top(px(0.))
            .flex()
            .items_center()
            .justify_center()
            .size(px(44.))
            .rounded(px(8.))
            .cursor_pointer()
            .hover(|style| style.bg(theme.portal_ink(0.04)))
            .child(icon(
                "icons/chevron-down-composer.svg",
                12.0,
                theme.portal_ink(if dark { 0.64 } else { 0.72 }),
            ));

        // Portal composer surface: 640x62 inner card, 1px stroke, 44px content
        // lane (7/9 vertical padding), opaque fill stopping above the 2px
        // spectrum edge so the edge composites over the stage, per
        // `portal-composer.css` + the live DOM.
        let inner_width = (width - 10.).max(1.);
        let edge_width = (inner_width - 2.).max(1.);
        let shell_bg: Hsla = if !dark && self.current_session_id.is_some() {
            rgb(0xf3f3f4).into()
        } else {
            theme.portal_stage()
        };
        let shell = div()
            .relative()
            .w_full()
            .h(px(62.))
            .pt(px(7.5))
            .pb(px(8.5))
            .px(px(7.))
            .overflow_hidden()
            .rounded(px(12.))
            .bg(shell_bg)
            .border_1()
            .border_color(theme.portal_ink(if dark { 0.10 } else { 0.26 }))
            .when(!dark, |el| {
                el.shadow(vec![BoxShadow::new(
                    px(0.),
                    px(1.),
                    gpui::hsla(0., 0., 0., 0.04),
                )
                .blur_radius(px(1.))])
            })
            .child(
                div()
                    .absolute()
                    .top(px(0.))
                    .left(px(0.))
                    .right(px(0.))
                    .bottom(px(2.))
                    .rounded(px(12.))
                    .bg(theme.portal_composer()),
            )
            .child(
                div()
                    .absolute()
                    .bottom(px(0.))
                    .left(px(0.))
                    .right(px(0.))
                    .h(px(2.))
                    .flex()
                    .flex_col()
                    .child(composer_edge_row(edge_width, 0.4))
                    .child(composer_edge_row(edge_width, 0.4)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .w_full()
                    .h(px(44.))
                    .gap(px(4.))
                    .child(paperclip)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_1()
                            .min_w(px(0.))
                            .h(px(44.))
                            .items_center()
                            .pl(px(4.))
                            .pr(px(4.))
                            .child(self.composer.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(2.))
                            .flex_none()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(2.))
                                    .flex_none()
                                    .child(model_pill)
                                    .child(effort_pill),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(2.))
                                    .flex_none()
                                    .child(
                                        div()
                                            .relative()
                                            .w(px(77.))
                                            .h(px(44.))
                                            .flex_none()
                                            .child(mic_button)
                                            .child(voice_button),
                                    )
                                    .child(send_button),
                            ),
                    ),
            );

        let mut column = div().flex().flex_col().w(px(width)).px(px(5.));
        if let Some(row) = attachments_row {
            column = column.child(row);
        }
        column = column.child(shell);
        if let Some(error) = &self.composer_error {
            column = column.child(
                div()
                    .px(px(12.))
                    .pb(px(10.))
                    .pt(px(6.))
                    .text_size(px(11.5))
                    .text_color(theme.destructive())
                    .child(error.clone()),
            );
        }

        if self.upload_in_flight > 0 {
            column = column.child(
                div()
                    .pt(px(4.))
                    .text_size(px(11.))
                    .text_color(theme.portal_ink(0.6))
                    .child(format!(
                        "Uploading {} file(s)\u{2026}",
                        self.upload_in_flight
                    )),
            );
        }

        div()
            .flex_none()
            .flex()
            .flex_col()
            .child(column)
            .into_any_element()
    }

    pub(crate) fn render_model_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let backdrop = div()
            .id("model-picker-backdrop")
            .absolute()
            .top(px(0.))
            .left(px(0.))
            .size_full()
            .on_click(cx.listener(|this, _, _, cx| {
                this.model_picker_open = false;
                cx.notify();
            }));

        let search = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_1()
            .min_w(px(0.))
            .h(px(40.))
            .gap(px(8.))
            .px(px(10.))
            .rounded(px(8.))
            .border_1()
            .border_color(theme.portal_ink(0.10))
            .child(icon("icons/search-lucide.svg", 16.0, theme.portal_ink(0.6)))
            .child(
                div()
                    .text_size(px(16.))
                    .line_height(px(20.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.portal_ink(0.6))
                    .child("Search models"),
            );

        let filter = div()
            .id("model-picker-filter")
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(6.))
            .w(px(96.))
            .h(px(40.))
            .px(px(10.))
            .rounded(px(8.))
            .border_1()
            .border_color(theme.portal_ink(0.10))
            .child(icon("icons/filter-list.svg", 16.0, theme.portal_ink(0.9)))
            .child(
                div()
                    .text_size(px(14.))
                    .line_height(px(20.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.portal_ink(0.9))
                    .child("Filter"),
            );

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_none()
            .gap(px(8.))
            .p(px(8.))
            .child(search)
            .child(filter);

        let mut list_body = div().flex().flex_col().w_full().py(px(2.));
        if let Some(error) = &self.model_error {
            list_body = list_body.child(
                div()
                    .px(px(14.))
                    .py(px(8.))
                    .text_size(px(12.))
                    .text_color(theme.destructive())
                    .child(error.clone()),
            );
        }
        match &self.model_options {
            None => {
                list_body = list_body.child(
                    div()
                        .px(px(14.))
                        .py(px(10.))
                        .text_size(px(13.))
                        .text_color(theme.portal_ink(0.6))
                        .child("Loading models\u{2026}"),
                );
            }
            Some(options) if options.providers.is_empty() => {
                list_body = list_body.child(
                    div()
                        .px(px(14.))
                        .py(px(10.))
                        .text_size(px(13.))
                        .text_color(theme.portal_ink(0.7))
                        .child(
                            "No providers configured. Add an API key in Settings \u{2192} Environment.",
                        ),
                );
            }
            Some(options) => {
                for provider in &options.providers {
                    let provider_active =
                        options.provider.as_deref() == Some(provider.slug.as_str());
                    let mut group = div().flex().flex_col().w_full().py(px(2.)).child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_none()
                            .h(px(28.))
                            .px(px(10.))
                            .pt(px(8.))
                            .pb(px(4.))
                            .gap(px(10.))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .line_height(px(16.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.portal_ink(0.64))
                                    .child(provider.name.clone()),
                            ),
                    );
                    if provider.models.is_empty() {
                        group = group.child(
                            div()
                                .px(px(10.))
                                .h(px(36.))
                                .flex()
                                .items_center()
                                .text_size(px(12.))
                                .text_color(theme.portal_ink(0.55))
                                .child(format!("Default model ({})", provider.key_env)),
                        );
                    }
                    let mut rows = div().flex().flex_col().w_full();
                    for model in &provider.models {
                        let selected = provider_active
                            && (options.model.as_deref() == Some(model.as_str())
                                || self.active_model == *model);
                        let slug = provider.slug.clone();
                        let model_id = model.clone();
                        rows = rows.child(
                            div()
                                .id(SharedString::from(format!(
                                    "model-{}-{model}",
                                    provider.slug
                                )))
                                .flex()
                                .flex_row()
                                .items_center()
                                .w_full()
                                .h(px(36.))
                                .px(px(10.))
                                .py(px(4.))
                                .gap(px(10.))
                                .rounded(px(3.))
                                .cursor_pointer()
                                .when(selected, |el| el.bg(theme.portal_ink(0.05)))
                                .hover(|style| style.bg(theme.portal_ink(0.03)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_model(slug.clone(), model_id.clone(), cx)
                                }))
                                .child(
                                    div()
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .size(px(16.))
                                        .mx(px(-2.))
                                        .child(icon(
                                            "icons/star-pixel.svg",
                                            12.0,
                                            theme.portal_ink(if selected { 0.64 } else { 0.6 }),
                                        )),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .text_size(px(14.))
                                        .line_height(px(20.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.portal_ink(0.9))
                                        .child(model_display_name(model)),
                                )
                                .when(selected, |el| {
                                    el.child(
                                        div()
                                            .flex()
                                            .flex_none()
                                            .items_center()
                                            .px(px(4.))
                                            .py(px(1.))
                                            .rounded(px(2.))
                                            .border_1()
                                            .border_color(theme.portal_ink(0.14))
                                            .text_size(px(12.))
                                            .line_height(px(17.14))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.portal_ink(0.64))
                                            .child("MED"),
                                    )
                                })
                                .when(selected, |el| {
                                    el.child(icon(
                                        "icons/check-pixel.svg",
                                        16.0,
                                        theme.portal_ink(1.0),
                                    ))
                                })
                                .child(icon(
                                    "icons/chevron-right.svg",
                                    16.0,
                                    theme.portal_ink(0.64),
                                )),
                        );
                    }
                    group = group.child(rows);
                    list_body = list_body.child(group);
                }
            }
        }

        let footer_text_style = |label: &'static str| {
            div()
                .text_size(px(14.))
                .line_height(px(20.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.portal_ink(0.9))
                .child(label)
        };
        let refresh_row = div()
            .id("model-picker-refresh")
            .flex()
            .items_center()
            .flex_none()
            .w_full()
            .h(px(36.))
            .px(px(10.))
            .py(px(4.))
            .gap(px(10.))
            .rounded(px(3.))
            .cursor_pointer()
            .hover(|style| style.bg(theme.portal_ink(0.04)))
            .on_click(cx.listener(|this, _, _, cx| {
                this.load_model_options();
                cx.notify();
            }))
            .child(icon("icons/refresh-sync.svg", 16.0, theme.portal_ink(0.64)))
            .child(footer_text_style("Refresh models"));
        let add_row = div()
            .id("model-picker-add-custom")
            .flex()
            .items_center()
            .flex_none()
            .w_full()
            .h(px(36.))
            .px(px(10.))
            .py(px(4.))
            .gap(px(10.))
            .rounded(px(3.))
            .cursor_pointer()
            .hover(|style| style.bg(theme.portal_ink(0.04)))
            .on_click(cx.listener(|this, _, _, cx| {
                this.model_picker_open = false;
                this.view = AppView::Settings;
                this.settings_tab = SettingsTab::Providers;
                cx.notify();
            }))
            .child(icon("icons/plus.svg", 16.0, theme.portal_ink(0.64)))
            .child(footer_text_style("Add custom model\u{2026}"));
        let edit_row = div()
            .id("model-picker-manage")
            .flex()
            .items_center()
            .flex_none()
            .w_full()
            .h(px(36.))
            .px(px(10.))
            .py(px(4.))
            .gap(px(10.))
            .rounded(px(3.))
            .cursor_pointer()
            .hover(|style| style.bg(theme.portal_ink(0.04)))
            .on_click(cx.listener(|this, _, _, cx| {
                this.model_picker_open = false;
                this.view = AppView::Settings;
                this.settings_tab = SettingsTab::Providers;
                cx.notify();
            }))
            .child(icon("icons/settings-cog.svg", 16.0, theme.portal_ink(0.64)))
            .child(footer_text_style("Edit models\u{2026}"));

        let panel = div()
            .id("model-picker-panel")
            .absolute()
            .top(px(24.))
            .right(px(249.))
            .w(px(416.))
            .h(px(364.))
            .flex()
            .flex_col()
            .occlude()
            .overflow_hidden()
            .p(px(4.))
            .rounded(px(8.))
            .border_1()
            .border_color(theme.portal_ink(0.14))
            .bg(theme.portal_floating())
            .text_color(theme.portal_ink(0.96))
            // CSS `0 8px 24px rgba(0,0,0,.5)`; gpui blur_radius is the gaussian sigma.
            .shadow(vec![BoxShadow::new(
                px(0.),
                px(8.),
                gpui::hsla(0., 0., 0., 0.5),
            )
            .blur_radius(px(12.))])
            .child(header)
            .child(
                div()
                    .h(px(1.))
                    .w_full()
                    .my(px(4.))
                    .flex_none()
                    .bg(theme.portal_ink(0.10)),
            )
            .child(
                div()
                    .id("model-picker-list")
                    .flex_none()
                    .h(px(234.))
                    .w_full()
                    .overflow_y_scroll()
                    .child(list_body),
            )
            .child(
                div()
                    .h(px(1.))
                    .w_full()
                    .my(px(4.))
                    .flex_none()
                    .bg(theme.portal_ink(0.10)),
            )
            .child(refresh_row)
            .child(add_row)
            .child(edit_row);

        div()
            .size_full()
            .absolute()
            .top(px(0.))
            .left(px(0.))
            .child(backdrop)
            .child(panel)
            .into_any_element()
    }
}

/// Oswald Regular hmtx advances in 1/1000 em for the landing heading, laid out
/// with the portal's `letter-spacing: -1px` (gpui has no letter-spacing).
/// Each glyph gets a fixed width so the row matches the browser's 360px width.
fn landing_heading_advance(ch: char) -> u32 {
    match ch {
        'W' => 729,
        'e' => 421,
        'l' => 229,
        'c' => 411,
        'o' => 425,
        'm' => 680,
        ' ' => 229,
        't' => 308,
        'H' => 561,
        'r' => 321,
        'x' => 389,
        'A' => 492,
        'g' => 441,
        'n' => 439,
        _ => 0,
    }
}

fn tracked_heading(text: &str) -> AnyElement {
    let mut row = div().flex().flex_row().items_center();
    for (index, ch) in text.chars().enumerate() {
        // -1.1px tracking: compensates gpui's per-span pixel snap drift of ~0.1px.
        let mut advance = landing_heading_advance(ch) as f32 / 1000. * 40. - 1.1;
        // Browser GPOS kerning (Oswald) folds into per-glyph spans: W→e pulls
        // in 1px, space→H opens 1px, and in "Agent" e→n pulls 1px with n→t
        // giving it back. Tuned against the oracle glyph starts.
        advance += match index {
            0 => -1.0,
            10 => 1.0,
            20 => -1.0,
            21 => 1.0,
            _ => 0.0,
        };
        row = row.child(div().flex_none().w(px(advance)).child(ch.to_string()));
    }
    row.into_any_element()
}

/// sRGB color along the portal composer edge spectrum:
/// brand blue -> spectrum red at 84.135% -> spectrum yellow.
fn composer_edge_rgb(t: f32) -> u32 {
    const BRAND: (f32, f32, f32) = (0., 0., 242.);
    const RED: (f32, f32, f32) = (170., 21., 21.);
    const YELLOW: (f32, f32, f32) = (221., 214., 28.);
    let (from, to, u) = if t <= 0.84135 {
        (BRAND, RED, t / 0.84135)
    } else {
        (RED, YELLOW, (t - 0.84135) / (1. - 0.84135))
    };
    let channel = |a: f32, b: f32| (a + (b - a) * u).round().clamp(0., 255.) as u32;
    (channel(from.0, to.0) << 16) | (channel(from.1, to.1) << 8) | channel(from.2, to.2)
}

/// One horizontal row of the composer edge gradient, built from 4px solid
/// segments. gpui's `linear_gradient` interpolates through a gamma-mangled
/// linear-light path, so it cannot reproduce the browser's sRGB gradient.
fn composer_edge_row(outer_width: f32, alpha: f32) -> AnyElement {
    let segments = (outer_width / 4.).round().max(1.) as usize;
    let segment_width = outer_width / segments as f32;
    let mut row = div().flex().flex_row().w_full().h(px(1.)).flex_none();
    for index in 0..segments {
        let t = (index as f32 + 0.5) / segments as f32;
        row = row.child(
            div()
                .w(px(segment_width))
                .h_full()
                .flex_none()
                .bg(rgb(composer_edge_rgb(t)).opacity(alpha)),
        );
    }
    row.into_any_element()
}

const _: f32 = SMALL_TEXT;
const _: fn() -> i64 = now_epoch;
const _: fn(&LiveToolCall) = |_| {};
