//! Left chat sidebar: Chats title, new-chat row, pinned and agent sessions.

use gpui::FontWeight;
use gpui::{
    div, prelude::*, px, AnyElement, BoxShadow, Context, IntoElement, ParentElement, SharedString,
    Styled,
};

use crate::app::{relative_time, AppView, HermexApp, SessionRow};
use crate::icons::{icon, noise_grid};
use crate::style::{display_font, mono_font, tabular_nums, ui_font, SIDEBAR_WIDTH};
use crate::theme::Theme;

/// Selected / hovered chat pill: inset 2px inside the 44px row, Solid Slate D.
fn row_pill(theme: &Theme, group: SharedString, selected: bool) -> gpui::Div {
    div()
        .absolute()
        .left(px(0.))
        .right(px(0.))
        .top(px(2.))
        .bottom(px(2.))
        .rounded(px(6.))
        .when(selected, |el| {
            if theme.is_dark {
                el.bg(theme.portal_slate_selected()).shadow(vec![
                    BoxShadow::new(px(0.), px(1.), theme.portal_slate_highlight()).inset(),
                    BoxShadow::new(px(0.), px(0.), theme.portal_slate_rule())
                        .spread_radius(px(1.))
                        .inset(),
                    BoxShadow::new(px(0.), px(2.), theme.portal_slate_shadow()).blur_radius(px(6.)),
                ])
            } else {
                el.bg(theme.portal_slate_selected())
                    .border_1()
                    .border_color(theme.portal_slate_rule())
            }
        })
        .when(!selected, |el| {
            el.group_hover(group, |style| style.bg(theme.portal_ink(0.04)))
        })
}

impl HermexApp {
    fn sidebar_session_row(
        &self,
        row: &SessionRow,
        selected: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme;
        let title = row.display_title();
        let is_draft = row.id == "__draft__" || row.title.trim().is_empty();
        let weight = if selected {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        };
        let age = relative_time(row.last_active_at);
        let id = row.id.clone();
        let group = SharedString::from(format!("agent-row-{}", row.id));
        div()
            .id(SharedString::from(format!("session-{}", row.id)))
            .group(group.clone())
            .relative()
            .flex()
            .flex_row()
            .items_center()
            .h(px(44.))
            .w_full()
            .rounded(px(6.))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                if id == "__draft__" {
                    this.new_chat(window, cx);
                } else {
                    this.select_session(id.clone(), cx);
                }
            }))
            .child(row_pill(&theme, group, selected))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_1()
                    .min_w(px(0.))
                    .h_full()
                    .gap(px(10.))
                    .pl(px(12.))
                    .child(div().flex_none().w(px(5.)).h(px(5.)))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_1()
                            .min_w(px(0.))
                            .h_full()
                            // Oracle: 10px flex gap + 16px meta start margin.
                            .gap(px(26.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(px(14.))
                                    .line_height(px(20.))
                                    .font_weight(weight)
                                    .when(is_draft, |el| el.italic())
                                    .text_color(if selected {
                                        theme.portal_ink(1.0)
                                    } else {
                                        theme.portal_ink(0.6)
                                    })
                                    .child(title),
                            )
                            .when(!is_draft, |el| {
                                el.child(
                                    div()
                                        .flex_none()
                                        .min_w(px(24.))
                                        .flex()
                                        .justify_end()
                                        .whitespace_nowrap()
                                        .text_size(px(12.))
                                        .line_height(px(16.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.portal_ink(0.6))
                                        .child(age),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .id(SharedString::from(format!("session-menu-{}", row.id)))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(44.))
                    .h(px(44.))
                    .rounded(px(3.))
                    .hover(|style| style.bg(theme.portal_hover()))
                    .child(icon("icons/dots.svg", 14.0, theme.portal_ink(0.64))),
            )
            .into_any_element()
    }

    fn sidebar_pinned_row(&self, row: &SessionRow, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme;
        let selected = self.current_session_id.as_deref() == Some(row.id.as_str());
        let title = row.display_title();
        let age = relative_time(row.last_active_at);
        let id = row.id.clone();
        let group = SharedString::from(format!("pinned-row-{}", row.id));
        let weight = if selected {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        };
        div()
            .id(SharedString::from(format!("pinned-{}", row.id)))
            .group(group.clone())
            .relative()
            .flex()
            .flex_row()
            .items_center()
            .h(px(44.))
            .w_full()
            .rounded(px(6.))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.select_session(id.clone(), cx);
            }))
            .child(row_pill(&theme, group, selected))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_1()
                    .min_w(px(0.))
                    .h_full()
                    .gap(px(12.))
                    .pl(px(12.))
                    .child(div().flex_none().w(px(5.)).h(px(5.)))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_1()
                            .min_w(px(0.))
                            .h_full()
                            .gap(px(12.))
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(130.5))
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(px(14.))
                                    .line_height(px(20.))
                                    .font_weight(weight)
                                    .text_color(theme.portal_ink(1.0))
                                    .child(title),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_end()
                                    .gap(px(6.))
                                    .relative()
                                    .top(px(-1.))
                                    .whitespace_nowrap()
                                    .text_size(px(12.5))
                                    .line_height(px(16.))
                                    .font(ui_font(FontWeight::NORMAL))
                                    .font_features(tabular_nums())
                                    .text_color(theme.portal_ink(0.6))
                                    .child("Hermex")
                                    .child("\u{00b7}")
                                    .child(age),
                            ),
                    ),
            )
            .child(
                div()
                    .id(SharedString::from(format!("pinned-menu-{}", row.id)))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(44.))
                    .h(px(44.))
                    .rounded(px(3.))
                    .hover(|style| style.bg(theme.portal_hover()))
                    .child(icon("icons/dots.svg", 14.0, theme.portal_ink(0.64))),
            )
            .into_any_element()
    }

    pub(crate) fn render_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme;
        let mut pinned: Vec<&SessionRow> = self.sessions.iter().filter(|row| row.pinned).collect();
        pinned.sort_by_key(|row| std::cmp::Reverse(row.last_active_at));
        let mut recent: Vec<&SessionRow> = self.sessions.iter().filter(|row| !row.pinned).collect();
        recent.sort_by_key(|row| std::cmp::Reverse(row.last_active_at));

        // Header: "Chats" display title + filter/search buttons.
        // Upstream `--portal-sidebar-action`: ink 2% light, 5% dark.
        let sidebar_action = theme.portal_ink(if theme.is_dark { 0.05 } else { 0.02 });
        // Oswald 32/36 with the browser's -1px display tracking, one fixed
        // advance per glyph (gpui has no letter-spacing).
        let mut title_row = div()
            .flex()
            .flex_row()
            .items_center()
            .text_color(theme.portal_ink(1.0))
            .whitespace_nowrap();
        for (ch, advance) in [
            ('C', 515u32),
            ('h', 445),
            ('a', 409),
            ('t', 339),
            ('s', 374),
        ] {
            title_row = title_row.child(
                div()
                    .flex_none()
                    .w(px(advance as f32 / 1000. * 32. - 1.0))
                    .child(ch.to_string()),
            );
        }
        let header = div()
            .flex()
            .flex_row()
            .items_start()
            .flex_none()
            .h(px(86.))
            .pt(px(30.))
            .pb(px(12.))
            .pl(px(30.))
            .pr(px(28.))
            .gap(px(10.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .font(display_font(FontWeight::NORMAL))
                    .text_size(px(32.))
                    .line_height(px(36.))
                    .child(title_row),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.))
                    .child(
                        div()
                            .id("sidebar-filter")
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(44.))
                            .h(px(44.))
                            .rounded(px(3.))
                            .bg(sidebar_action)
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.portal_ink(0.04)))
                            .child(icon("icons/filter.svg", 16.0, theme.portal_ink(0.7))),
                    )
                    .child(
                        div()
                            .id("sidebar-search")
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(44.))
                            .h(px(44.))
                            .rounded(px(3.))
                            .bg(sidebar_action)
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.portal_ink(0.04)))
                            .child(icon("icons/search.svg", 16.0, theme.portal_ink(0.7))),
                    ),
            );

        // New chat row + ALT+N keycaps.
        let keycap = |label: &'static str| {
            div()
                .flex()
                .items_center()
                .justify_center()
                .h(px(20.))
                .min_w(px(22.))
                .px(px(4.))
                .rounded(px(3.))
                .bg(theme.portal_ink(0.05))
                .font(mono_font(FontWeight::NORMAL))
                .text_size(px(12.))
                .line_height(px(20.))
                .font_weight(FontWeight::NORMAL)
                .text_color(theme.portal_ink(0.64))
                .child(label)
        };
        let new_chat = div()
            .id("new-chat")
            .flex()
            .flex_row()
            .items_center()
            .h(px(44.))
            .w_full()
            .px(px(12.))
            .py(px(6.))
            .gap(px(10.))
            .rounded(px(3.))
            .bg(sidebar_action)
            .cursor_pointer()
            .hover(|style| style.bg(theme.portal_ink(0.04)))
            .on_click(cx.listener(|this, _, window, cx| {
                this.new_chat(window, cx);
            }))
            .child(icon("icons/message.svg", 16.0, theme.portal_ink(1.0)))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(px(14.))
                    .line_height(px(20.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.portal_ink(1.0))
                    .child("New chat"),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.))
                    .child(keycap("ALT"))
                    .child(keycap("N")),
            );

        // Pinned section.
        let mut pinned_section = div().flex().flex_col().w_full().pb(px(44.)).child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .h(px(62.))
                .pt(px(10.))
                .pb(px(8.))
                .pl(px(12.))
                .pr(px(4.))
                .gap(px(4.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .flex_1()
                        .h(px(44.))
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(px(14.))
                                .line_height(px(16.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.portal_ink(0.6))
                                .child("Pinned"),
                        )
                        .child(div().ml(px(-1.)).child(icon(
                            "icons/chevron-down.svg",
                            16.0,
                            theme.portal_ink(0.6),
                        ))),
                )
                .child(
                    div()
                        .id("pinned-toggle")
                        .flex()
                        .items_center()
                        .justify_center()
                        .w(px(44.))
                        .h(px(44.))
                        .rounded(px(3.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.portal_hover()))
                        .child(icon("icons/eye.svg", 14.0, theme.portal_ink(0.6))),
                ),
        );
        for row in &pinned {
            pinned_section = pinned_section.child(self.sidebar_pinned_row(row, cx));
        }

        // Agents section.
        let total_chats = self.sessions.len();
        let mut agent_rows: Vec<AnyElement> = Vec::new();
        let has_draft = self.current_session_id.is_none();
        if has_draft {
            let draft = SessionRow {
                id: "__draft__".to_owned(),
                title: String::new(),
                message_count: 0,
                last_active_at: crate::app::now_epoch(),
                pinned: false,
            };
            agent_rows.push(self.sidebar_session_row(&draft, true, cx));
        }
        let recent_limit = if has_draft { 1 } else { 2 };
        for row in recent.iter().take(recent_limit) {
            let selected = self.current_session_id.as_deref() == Some(row.id.as_str());
            agent_rows.push(self.sidebar_session_row(row, selected, cx));
        }

        // The open-chat agent card ground is a 115deg cobalt ramp with a bright
        // rim, 1px top highlight and soft drop shadow; baked at its fixed 288x68
        // size with 8px bleed so the diagonal ramp and rim match the oracle.
        // Card ground + CRT color-dodge texture + 1px brand outline, baked at its
        // fixed 288x68 size with 8px bleed so the texture and rounded rim match.
        let card_fill: AnyElement = gpui::img(if theme.is_dark {
            "icons/agent-card.png"
        } else {
            "icons/agent-card-light.png"
        })
        .absolute()
        .left(px(-8.))
        .top(px(-8.))
        .w(px(304.))
        .h(px(84.))
        .flex_none()
        .into_any_element();

        let agent_header = div()
            .relative()
            .flex()
            .flex_row()
            .items_center()
            .w_full()
            .h(px(68.))
            .pl(px(10.))
            .pr(px(8.))
            .py(px(12.))
            .gap(px(6.))
            .child(card_fill)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_1()
                    .min_w(px(0.))
                    .gap(px(12.))
                    .child(gpui::img("icons/agent-orb.png").w(px(32.)).h(px(32.)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.))
                            .gap(px(4.))
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .line_height(px(16.8))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.portal_ink(1.0))
                                    .truncate()
                                    .child("Hermex"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .line_height(px(14.4))
                                    .font(ui_font(FontWeight::MEDIUM))
                                    .text_color(theme.portal_ink(0.70))
                                    .truncate()
                                    .child(format!("{total_chats} chats")),
                            ),
                    ),
            )
            .child(
                div()
                    .id("agent-menu")
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(44.))
                    .h(px(44.))
                    .rounded(px(3.))
                    .hover(|style| style.bg(theme.portal_hover()))
                    .child(icon("icons/dots-vertical.svg", 14.0, theme.portal_ink(0.7))),
            )
            .child(
                div()
                    .id("agent-collapse")
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(44.))
                    .h(px(44.))
                    .rounded(px(3.))
                    .hover(|style| style.bg(theme.portal_hover()))
                    .child(icon("icons/chevron-down.svg", 14.0, theme.portal_ink(0.7))),
            );

        let mut agent_sessions = div()
            .flex()
            .flex_col()
            .w_full()
            .h(px(100.))
            .pt(px(6.))
            .overflow_hidden();
        for row in agent_rows {
            agent_sessions = agent_sessions.child(row);
        }
        let machine_agents = div()
            .flex()
            .flex_col()
            .w_full()
            .px(px(11.))
            .py(px(5.))
            .child(agent_header)
            .child(agent_sessions);

        let device_card = div()
            .flex()
            .flex_col()
            // Sidebar content is 40px narrower than the panel; negative 5px
            // side margins widen the card by 10px to 310 (oracle x216..526).
            .w(px(SIDEBAR_WIDTH - 30.))
            .mx(px(-5.))
            .rounded(px(12.))
            .bg(theme.portal_machine_fill())
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .h(px(44.))
                    .w_full()
                    .px(px(5.))
                    .gap(px(4.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_1()
                            .min_w(px(0.))
                            .h(px(40.))
                            .pl(px(12.))
                            .pr(px(4.))
                            .gap(px(8.))
                            .rounded(px(3.))
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.portal_hover()))
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(6.))
                                    .h(px(6.))
                                    .rounded(px(999.))
                                    .bg(theme.portal_online()),
                            )
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .line_height(px(20.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.portal_ink(1.0))
                                    .child("This device"),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(28.))
                            .h(px(44.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon("icons/dots.svg", 16.0, theme.portal_ink(0.6))),
                    )
                    .child(
                        div()
                            .id("device-add-agent")
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(44.))
                            .h(px(44.))
                            .rounded(px(3.))
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.portal_hover()))
                            .child(icon("icons/plus.svg", 16.0, theme.portal_ink(0.6))),
                    )
                    .child(
                        div()
                            .id("device-collapse")
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(24.))
                            .h(px(28.))
                            .rounded(px(3.))
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.portal_hover()))
                            .child(icon("icons/chevron-up.svg", 16.0, theme.portal_ink(0.64))),
                    ),
            )
            .child(machine_agents);

        let agents_header = div()
            .flex()
            .flex_row()
            .items_center()
            .h(px(62.))
            .pt(px(10.))
            .pb(px(8.))
            .pl(px(12.))
            .pr(px(4.))
            .gap(px(4.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_1()
                    .h(px(44.))
                    .gap(px(4.))
                    .child(
                        div()
                            .text_size(px(14.))
                            .line_height(px(16.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.portal_ink(0.6))
                            .child("Agents"),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(10.))
                    .w(px(23.2))
                    .h(px(20.4))
                    .bg(theme.portal_brand_selected())
                    .font(ui_font(FontWeight::SEMIBOLD))
                    .font_features(tabular_nums())
                    .text_size(px(12.))
                    .line_height(px(14.4))
                    .text_color(theme.portal_brand_ink())
                    .child(div().relative().top(px(-1.)).child("1")),
            )
            .child(
                div()
                    .id("agents-add")
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(44.))
                    .h(px(44.))
                    .rounded(px(3.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.portal_hover()))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.view = AppView::Chat;
                        this.new_chat(window, cx);
                    }))
                    .child(icon("icons/message-plus.svg", 14.0, theme.portal_ink(0.6))),
            );

        let mut root = div()
            .relative()
            .overflow_hidden()
            .flex()
            .flex_col()
            .flex_none()
            .gap(px(12.))
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .bg(theme.portal_sidebar());
        root = root.child(noise_grid(
            if theme.is_dark {
                "icons/noise-sidebar-dark.png"
            } else {
                "icons/noise-sidebar-light.png"
            },
            6,
            3,
        ));
        root.child(header)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_hidden()
                    .gap(px(12.))
                    .px(px(20.))
                    .child(new_chat)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .w_full()
                            .gap(px(8.))
                            .child(pinned_section)
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .w_full()
                                    .child(agents_header)
                                    .child(device_card),
                            ),
                    ),
            )
            .into_any_element()
    }
}
