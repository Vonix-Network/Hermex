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
    div, prelude::*, px, AnyElement, Context, FontWeight, IntoElement, ParentElement, Styled,
};

use crate::app::{now_epoch, HermexApp, LiveToolCall, ToolCallItem, UiMessage};
use crate::icons::icon;
use crate::markdown::render_markdown;
use crate::style::{BODY_LINE_HEIGHT, BODY_TEXT, RADIUS, SMALL_TEXT};

impl HermexApp {
    pub(crate) fn render_chat(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let title = self
            .current_session_id
            .as_deref()
            .and_then(|id| self.sessions.iter().find(|row| row.id == id))
            .map(|row| row.display_title())
            .unwrap_or_else(|| "New chat".to_owned());

        let model_label = if self.active_model.is_empty() {
            "Select model".to_owned()
        } else {
            self.active_model.clone()
        };
        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .flex_none()
            .h(px(52.))
            .px(px(20.))
            .border_b_1()
            .border_color(theme.border())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .min_w(px(0.))
                    .child(
                        div()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(14.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    ),
            )
            .child(
                div()
                    .id("model-picker-trigger")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(theme.border())
                    .bg(theme.card())
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.hover()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.model_picker_open = !this.model_picker_open;
                        if this.model_picker_open {
                            this.load_model_options();
                        }
                        cx.notify();
                    }))
                    .child(icon("icons/bot.svg", 14.0, theme.text_secondary()))
                    .child(
                        div()
                            .max_w(px(260.))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(12.))
                            .text_color(theme.foreground())
                            .child(model_label),
                    )
                    .child(icon("icons/chevron-down.svg", 12.0, theme.text_tertiary())),
            );

        let transcript = if self.messages.is_empty()
            && self.stream_text.is_empty()
            && self.stream_reasoning.is_empty()
            && self.stream_calls.is_empty()
            && !self.streaming
            && self.messages_error.is_none()
        {
            self.render_empty_state(cx)
        } else {
            self.render_transcript(cx)
        };

        let composer = self.render_composer(cx);

        let mut root = div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .size_full()
            .min_h(px(0.))
            .min_w(px(0.))
            .child(header)
            .child(transcript)
            .child(composer);
        if self.model_picker_open {
            root = root.child(self.render_model_picker(cx));
        }
        root.into_any_element()
    }

    fn render_empty_state(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let suggestions = [
            "Summarize this document",
            "Write a Rust function",
            "Explain this codebase",
        ];
        let mut chips = div().flex().flex_row().flex_wrap().gap_2().justify_center();
        for suggestion in suggestions {
            let prompt = suggestion.to_owned();
            chips = chips.child(
                div()
                    .id(gpui::SharedString::from(format!("suggest-{suggestion}")))
                    .px(px(12.))
                    .py(px(7.))
                    .rounded(px(16.))
                    .border_1()
                    .border_color(theme.border())
                    .bg(theme.card())
                    .text_size(px(12.))
                    .text_color(theme.text_secondary())
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.hover()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.composer.update(cx, |editor, cx| {
                            editor.set_content(prompt.clone(), window, cx)
                        });
                        let composer = this.composer.clone();
                        cx.focus_view(&composer, window);
                    }))
                    .child(suggestion.to_string()),
            );
        }
        div()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(52.))
                    .rounded(px(14.))
                    .bg(theme.subtle())
                    .child(icon("icons/logo.svg", 26.0, theme.primary())),
            )
            .child(
                div()
                    .text_size(px(20.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("How can I help you today?"),
            )
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(theme.text_secondary())
                    .child("Ask Hermex anything, or pick a starting point."),
            )
            .child(chips)
            .into_any_element()
    }

    fn render_transcript(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let mut body = div().flex().flex_col().gap(px(16.)).w_full();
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
                div()
                    .w_full()
                    .max_w(px(820.))
                    .mx_auto()
                    .px(px(20.))
                    .py(px(20.))
                    .child(body),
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
            "user" => div()
                .flex()
                .w_full()
                .justify_end()
                .child(
                    div()
                        .max_w(px(640.))
                        .px(px(14.))
                        .py(px(9.))
                        .rounded(px(14.))
                        .bg(theme.user_bubble())
                        .border_1()
                        .border_color(theme.user_bubble_border())
                        .text_size(px(BODY_TEXT))
                        .line_height(px(BODY_LINE_HEIGHT))
                        .child(message.content.clone()),
                )
                .into_any_element(),
            "tool" => {
                let name = message
                    .tool_name
                    .clone()
                    .unwrap_or_else(|| "tool".to_owned());
                self.render_tool_card(&name, &message.content, false, false)
            }
            "assistant" => {
                let mut column = div().flex().flex_col().gap(px(8.)).flex_1().min_w(px(0.));
                if !message.content.trim().is_empty() {
                    column = column.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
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
                            .text_color(theme.text_tertiary())
                            .child("(empty response)"),
                    );
                }
                div()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap_3()
                    .w_full()
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(24.))
                            .rounded(px(6.))
                            .bg(theme.subtle())
                            .child(icon("icons/logo.svg", 14.0, theme.primary())),
                    )
                    .child(column)
                    .into_any_element()
            }
            _ => div()
                .text_size(px(12.))
                .text_color(theme.text_tertiary())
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
        let mut column = div().flex().flex_col().gap(px(8.)).flex_1().min_w(px(0.));
        if !self.stream_reasoning.is_empty() {
            column = column.child(
                div()
                    .px(px(10.))
                    .py(px(8.))
                    .border_l_2()
                    .border_color(theme.border())
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(theme.text_tertiary())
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
            .flex_row()
            .items_start()
            .gap_3()
            .w_full()
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(24.))
                    .rounded(px(6.))
                    .bg(theme.subtle())
                    .child(icon("icons/logo.svg", 14.0, theme.primary())),
            )
            .child(column)
            .into_any_element()
    }

    fn render_composer(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let busy = self.streaming || self.pending_finish;
        let has_content = !self.composer.read(cx).content().trim().is_empty();

        let mut attachments_row = div().flex().flex_row().flex_wrap().gap_2().pb(px(8.));
        for attachment in &self.attachments {
            let name = attachment.name.clone();
            let size_label = format_attachment_size(attachment.size);
            attachments_row =
                attachments_row.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .px(px(8.))
                        .py(px(4.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme.border())
                        .bg(theme.card())
                        .text_size(px(11.))
                        .child(icon("icons/file.svg", 12.0, theme.text_secondary()))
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
                                .hover(|style| style.bg(theme.hover()))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.remove_attachment(&name, cx)
                                }))
                                .child(icon("icons/x.svg", 11.0, theme.text_tertiary())),
                        ),
                );
        }

        let paperclip = div()
            .id("attach-button")
            .flex()
            .items_center()
            .justify_center()
            .size(px(28.))
            .rounded(px(7.))
            .cursor_pointer()
            .hover(|style| style.bg(theme.hover()))
            .on_click(cx.listener(|this, _, window, cx| this.pick_attachment(window, cx)))
            .child(icon("icons/paperclip.svg", 16.0, theme.text_secondary()));

        let send_button = if busy {
            div()
                .id("stop-button")
                .flex()
                .items_center()
                .justify_center()
                .size(px(30.))
                .rounded(px(15.))
                .bg(theme.secondary())
                .cursor_pointer()
                .hover(|style| style.opacity(0.85))
                .on_click(cx.listener(|this, _, _, cx| this.stop_streaming(cx)))
                .child(icon("icons/stop.svg", 13.0, theme.foreground()))
        } else {
            div()
                .id("send-button")
                .flex()
                .items_center()
                .justify_center()
                .size(px(30.))
                .rounded(px(15.))
                .bg(if has_content || !self.attachments.is_empty() {
                    theme.primary()
                } else {
                    theme.muted()
                })
                .cursor_pointer()
                .hover(|style| style.opacity(0.9))
                .on_click(cx.listener(|this, _, window, cx| this.send_message(window, cx)))
                .child(icon(
                    "icons/arrow-up.svg",
                    16.0,
                    if has_content || !self.attachments.is_empty() {
                        theme.primary_fg()
                    } else {
                        theme.text_tertiary()
                    },
                ))
        };

        let mut input_box = div()
            .flex()
            .flex_col()
            .w_full()
            .rounded(px(14.))
            .border_1()
            .border_color(theme.composer_ring())
            .bg(theme.card())
            .px(px(12.))
            .pt(px(8.))
            .pb(px(8.))
            .child(div().w_full().px(px(2.)).child(self.composer.clone()))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .w_full()
                    .pt(px(4.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(paperclip)
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(theme.text_tertiary())
                                    .child("Enter to send \u{00b7} Shift+Enter for newline"),
                            ),
                    )
                    .child(send_button),
            );

        if let Some(error) = &self.composer_error {
            input_box = input_box.child(
                div()
                    .pt(px(6.))
                    .text_size(px(11.5))
                    .text_color(theme.destructive())
                    .child(error.clone()),
            );
        }

        let mut column = div()
            .w_full()
            .max_w(px(820.))
            .mx_auto()
            .flex()
            .flex_col()
            .child(attachments_row)
            .child(input_box);

        if self.upload_in_flight > 0 {
            column = column.child(
                div()
                    .pt(px(4.))
                    .text_size(px(11.))
                    .text_color(theme.text_tertiary())
                    .child(format!(
                        "Uploading {} file(s)\u{2026}",
                        self.upload_in_flight
                    )),
            );
        }

        div()
            .flex_none()
            .flex()
            .w_full()
            .justify_center()
            .px(px(20.))
            .pt(px(8.))
            .pb(px(14.))
            .border_t_1()
            .border_color(theme.border())
            .child(column)
            .into_any_element()
    }

    fn render_model_picker(&self, cx: &mut Context<Self>) -> AnyElement {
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

        let mut panel_body = div().flex().flex_col().gap(px(2.)).p(px(6.));
        if let Some(error) = &self.model_error {
            panel_body = panel_body.child(
                div()
                    .px(px(8.))
                    .py(px(6.))
                    .text_size(px(11.5))
                    .text_color(theme.destructive())
                    .child(error.clone()),
            );
        }
        match &self.model_options {
            None => {
                panel_body = panel_body.child(
                    div()
                        .px(px(8.))
                        .py(px(8.))
                        .text_size(px(12.))
                        .text_color(theme.text_tertiary())
                        .child("Loading models\u{2026}"),
                );
            }
            Some(options) if options.providers.is_empty() => {
                panel_body = panel_body.child(
                    div()
                        .px(px(8.))
                        .py(px(8.))
                        .text_size(px(12.))
                        .text_color(theme.text_secondary())
                        .child("No providers configured. Add an API key in Settings \u{2192} Environment."),
                );
            }
            Some(options) => {
                for provider in &options.providers {
                    let provider_active =
                        options.provider.as_deref() == Some(provider.slug.as_str());
                    panel_body = panel_body.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .px(px(8.))
                            .pt(px(8.))
                            .pb(px(4.))
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text_tertiary())
                                    .child(provider.name.clone().to_uppercase()),
                            )
                            .child(div().size(px(5.)).rounded(px(3.)).bg(
                                if provider.authenticated {
                                    theme.success()
                                } else {
                                    theme.text_tertiary()
                                },
                            ))
                            .when(provider_active, |el| {
                                el.child(
                                    div()
                                        .text_size(px(10.))
                                        .text_color(theme.primary())
                                        .child("active"),
                                )
                            }),
                    );
                    if provider.models.is_empty() {
                        panel_body = panel_body.child(
                            div()
                                .px(px(8.))
                                .py(px(5.))
                                .text_size(px(11.5))
                                .text_color(theme.text_tertiary())
                                .child(format!("Default model ({})", provider.key_env)),
                        );
                    }
                    for model in &provider.models {
                        let selected = provider_active
                            && (options.model.as_deref() == Some(model.as_str())
                                || self.active_model == *model);
                        let slug = provider.slug.clone();
                        let model_id = model.clone();
                        panel_body = panel_body.child(
                            div()
                                .id(gpui::SharedString::from(format!(
                                    "model-{}-{model}",
                                    provider.slug
                                )))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .px(px(10.))
                                .py(px(7.))
                                .rounded(px(6.))
                                .cursor_pointer()
                                .when(selected, |el| el.bg(theme.active()))
                                .hover(|style| style.bg(theme.hover()))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_model(slug.clone(), model_id.clone(), cx)
                                }))
                                .child(
                                    div()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .text_size(px(12.))
                                        .child(model.clone()),
                                )
                                .when(selected, |el| {
                                    el.child(icon("icons/check.svg", 13.0, theme.primary()))
                                }),
                        );
                    }
                }
            }
        }

        let panel = div()
            .id("model-picker-panel")
            .absolute()
            .top(px(48.))
            .right(px(16.))
            .w(px(340.))
            .max_h(px(460.))
            .flex()
            .flex_col()
            .occlude()
            .rounded(px(10.))
            .border_1()
            .border_color(theme.border())
            .bg(theme.popover())
            .text_color(theme.popover_fg())
            .shadow_lg()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px(px(12.))
                    .py(px(9.))
                    .border_b_1()
                    .border_color(theme.border())
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Model"),
                    )
                    .child(
                        div()
                            .id("model-picker-close")
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(20.))
                            .rounded(px(5.))
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.hover()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.model_picker_open = false;
                                cx.notify();
                            }))
                            .child(icon("icons/x.svg", 13.0, theme.text_tertiary())),
                    ),
            )
            .child(
                div()
                    .id("model-picker-list")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .child(panel_body),
            );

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

const _: f32 = SMALL_TEXT;
const _: fn() -> i64 = now_epoch;
const _: fn(&LiveToolCall) = |_| {};
