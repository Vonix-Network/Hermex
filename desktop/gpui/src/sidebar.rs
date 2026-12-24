//! Left navigation sidebar: new chat, recent sessions, model badge, settings entry.

use gpui::FontWeight;
use gpui::{
    div, prelude::*, px, AnyElement, Context, IntoElement, ParentElement, SharedString, Styled,
};

use crate::app::{relative_time, AppView, HermexApp, SettingsTab};
use crate::icons::icon;
use crate::style::{RADIUS, SIDEBAR_WIDTH, SMALL_TEXT};

impl HermexApp {
    pub(crate) fn render_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;

        let new_chat = div()
            .id("new-chat")
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .mx(px(10.))
            .mt(px(10.))
            .px(px(10.))
            .py(px(8.))
            .rounded(px(RADIUS))
            .border_1()
            .border_color(theme.border())
            .bg(theme.card())
            .text_color(theme.foreground())
            .text_size(px(12.5))
            .font_weight(FontWeight::MEDIUM)
            .cursor_pointer()
            .hover(|style| style.bg(theme.hover()))
            .on_click(cx.listener(|this, _, window, cx| this.new_chat(window, cx)))
            .child(icon("icons/plus.svg", 15.0, theme.foreground()))
            .child("New chat");

        let recents_header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px(px(16.))
            .pt(px(16.))
            .pb(px(6.))
            .child(
                div()
                    .text_size(px(SMALL_TEXT))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text_tertiary())
                    .child("Recents"),
            )
            .child(
                div()
                    .id("refresh-sessions")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(22.))
                    .rounded(px(5.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.hover()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.load_sessions();
                        cx.notify();
                    }))
                    .child(icon("icons/refresh.svg", 13.0, theme.text_tertiary())),
            );

        let mut list = div().flex().flex_col().gap(px(2.)).px(px(6.)).pb(px(8.));
        if let Some(error) = &self.sessions_error {
            list = list.child(
                div()
                    .mx(px(8.))
                    .my(px(6.))
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .bg(theme.subtle())
                    .text_size(px(SMALL_TEXT))
                    .text_color(theme.destructive())
                    .child(format!("Could not load sessions: {error}")),
            );
        } else if self.sessions.is_empty() && self.sessions_loaded {
            list = list.child(
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .text_size(px(SMALL_TEXT))
                    .text_color(theme.text_tertiary())
                    .child("No conversations yet"),
            );
        }
        for row in &self.sessions {
            let active = self.current_session_id.as_deref() == Some(row.id.as_str());
            let title = row.display_title();
            let model_short = row.model.rsplit('/').next().unwrap_or("").trim().to_owned();
            let time = relative_time(row.last_active_at);
            let meta = match (model_short.is_empty(), time.is_empty()) {
                (false, false) => format!("{model_short} \u{00b7} {time}"),
                (false, true) => model_short,
                (true, false) => time,
                (true, true) => format!("{} messages", row.message_count),
            };
            let element_id = SharedString::from(format!("session-{}", row.id));
            let session_id = row.id.clone();
            let row_el = div()
                .id(element_id)
                .flex()
                .flex_col()
                .gap(px(2.))
                .px(px(10.))
                .py(px(7.))
                .rounded(px(6.))
                .cursor_pointer()
                .when(active, |el| el.bg(theme.active()))
                .hover(|style| style.bg(theme.hover()))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.select_session(session_id.clone(), cx);
                    let composer = this.composer.clone();
                    cx.focus_view(&composer, window);
                }))
                .child(
                    div()
                        .w_full()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(12.5))
                        .font_weight(if active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if active {
                            theme.foreground()
                        } else {
                            theme.foreground().opacity(0.9)
                        })
                        .child(title),
                )
                .child(
                    div()
                        .w_full()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(10.5))
                        .text_color(theme.text_tertiary())
                        .child(meta),
                );
            list = list.child(row_el);
        }

        let session_list = div()
            .id("session-list")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .child(list);

        // Footer: model badge + settings toggle + status.
        let model_label = if self.active_model.is_empty() {
            "Select model".to_owned()
        } else {
            self.active_model.clone()
        };
        let model_button = div()
            .id("sidebar-model")
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px(px(10.))
            .py(px(7.))
            .rounded(px(6.))
            .cursor_pointer()
            .hover(|style| style.bg(theme.hover()))
            .on_click(cx.listener(|this, _, _, cx| {
                this.model_picker_open = !this.model_picker_open;
                this.view = AppView::Chat;
                this.load_model_options();
                cx.notify();
            }))
            .child(icon("icons/bot.svg", 15.0, theme.text_secondary()))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(11.5))
                    .text_color(theme.text_secondary())
                    .child(model_label),
            )
            .child(icon("icons/chevron-down.svg", 12.0, theme.text_tertiary()));

        let settings_active = self.view == AppView::Settings;
        let settings_button = div()
            .id("sidebar-settings")
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px(px(10.))
            .py(px(7.))
            .rounded(px(6.))
            .cursor_pointer()
            .when(settings_active, |el| el.bg(theme.active()))
            .hover(|style| style.bg(theme.hover()))
            .on_click(cx.listener(|this, _, _, cx| {
                if this.view == AppView::Settings {
                    this.view = AppView::Chat;
                } else {
                    this.view = AppView::Settings;
                    if !this.settings_loaded {
                        this.load_settings();
                    }
                }
                this.model_picker_open = false;
                cx.notify();
            }))
            .child(icon("icons/settings.svg", 15.0, theme.text_secondary()))
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if settings_active {
                        theme.foreground()
                    } else {
                        theme.text_secondary()
                    })
                    .child("Settings"),
            );

        let footer = div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(2.))
            .px(px(8.))
            .py(px(8.))
            .border_t_1()
            .border_color(theme.sidebar_border())
            .child(model_button)
            .child(settings_button)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .px(px(10.))
                    .pt(px(4.))
                    .child(div().size(px(6.)).rounded(px(3.)).bg(
                        if self.status_loaded && self.provider_configured {
                            theme.success()
                        } else {
                            theme.text_tertiary()
                        },
                    ))
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(theme.text_tertiary())
                            .child(if self.is_fixture_profile() {
                                "Fixture profile".to_owned()
                            } else if self.provider_configured {
                                "Connected".to_owned()
                            } else {
                                "No provider configured".to_owned()
                            }),
                    ),
            );

        div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .min_h(px(0.))
            .bg(theme.sidebar_bg())
            .border_r_1()
            .border_color(theme.sidebar_border())
            .child(new_chat)
            .child(recents_header)
            .child(session_list)
            .child(footer)
            .into_any_element()
    }

    fn is_fixture_profile(&self) -> bool {
        self.backend.is_fixture()
    }
}

const _: SettingsTab = SettingsTab::Appearance;
