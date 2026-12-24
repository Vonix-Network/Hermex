//! Settings view: Appearance, General, Providers & Models, Skills, Cron, Logs, Environment.

use gpui::{
    div, prelude::*, px, rgb, AnyElement, Context, FontWeight, IntoElement, ParentElement, Styled,
};
use serde_json::Value;

use crate::app::{AppView, HermexApp, SettingsTab};
use crate::icons::icon;
use crate::style::{
    display_font, mono_family, tabular_nums, ui_font, PAGE_PADDING, RADIUS, SMALL_TEXT,
};
use crate::theme::{Theme, ThemeMode, PRESET_PALETTES};

#[derive(Clone, Copy)]
struct SettingsHomeRow {
    icon: &'static str,
    title: &'static str,
    description: &'static str,
    tab: Option<SettingsTab>,
    trailing: Option<&'static str>,
}

#[derive(Clone, Copy)]
struct SettingsHomeSection {
    title: &'static str,
    description: &'static str,
    rows: &'static [SettingsHomeRow],
}

const SETTINGS_HOME_SECTIONS: [SettingsHomeSection; 5] = [
    SettingsHomeSection {
        title: "Your account and data",
        description: "Who is signed in, your plan, what you have used, and your past chats.",
        rows: &[
            SettingsHomeRow {
                icon: "icons/users.svg",
                title: "Account & Plan",
                description: "Your Nous account, plan and billing",
                tab: Some(SettingsTab::General),
                trailing: None,
            },
            SettingsHomeRow {
                icon: "icons/coins.svg",
                title: "Usage",
                description: "How much AI you have used, by model and by agent",
                tab: Some(SettingsTab::Logs),
                trailing: None,
            },
            SettingsHomeRow {
                icon: "icons/archive.svg",
                title: "Chats & History",
                description: "Archiving old chats, and where new chats start",
                tab: Some(SettingsTab::General),
                trailing: None,
            },
            SettingsHomeRow {
                icon: "icons/upload.svg",
                title: "Backup & Transfer",
                description: "Back up your settings, or move them to another computer",
                tab: Some(SettingsTab::Environment),
                trailing: None,
            },
        ],
    },
    SettingsHomeSection {
        title: "Models",
        description: "Choose the main model, backup fallbacks, subagents, and provider keys.",
        rows: &[
            SettingsHomeRow {
                icon: "icons/cpu.svg",
                title: "Models & fallbacks",
                description:
                    "Main model, fallback chain, subagent delegation, and auxiliary models",
                tab: Some(SettingsTab::Providers),
                trailing: None,
            },
            SettingsHomeRow {
                icon: "icons/zap.svg",
                title: "Providers & Keys",
                description:
                    "Manage the accounts and API keys the active agent uses to access AI models.",
                tab: Some(SettingsTab::Providers),
                trailing: None,
            },
        ],
    },
    SettingsHomeSection {
        title: "Look and feel",
        description: "How Hermex looks, and how it gets your attention.",
        rows: &[
            SettingsHomeRow {
                icon: "icons/colors-swatch.svg",
                title: "Appearance",
                description: "Light or dark, text size, language and background",
                tab: Some(SettingsTab::Appearance),
                trailing: None,
            },
            SettingsHomeRow {
                icon: "icons/bell.svg",
                title: "Notifications",
                description: "Alerts when Hermex needs you, and its sounds",
                tab: Some(SettingsTab::Appearance),
                trailing: None,
            },
            SettingsHomeRow {
                icon: "icons/keyboard.svg",
                title: "Keyboard Shortcuts",
                description: "Keys for common actions, and how to change them",
                tab: Some(SettingsTab::General),
                trailing: None,
            },
        ],
    },
    SettingsHomeSection {
        title: "Your computers",
        description: "Where your agents run, and whether Hermex is running well there.",
        rows: &[
            SettingsHomeRow {
                icon: "icons/server.svg",
                title: "Machines",
                description: "Computers your agents run on, and connecting more of them",
                tab: Some(SettingsTab::Environment),
                trailing: None,
            },
            SettingsHomeRow {
                icon: "icons/chart-line.svg",
                title: "System",
                description: "Check that Hermex is running well on this computer, and fix problems",
                tab: Some(SettingsTab::Logs),
                trailing: None,
            },
        ],
    },
    SettingsHomeSection {
        title: "Help and advanced",
        description:
            "Updates, guides, and options for power users. Most people never need Advanced.",
        rows: &[
            SettingsHomeRow {
                icon: "icons/circle-info.svg",
                title: "About & Updates",
                description: "Your version, and getting the latest one",
                tab: Some(SettingsTab::General),
                trailing: None,
            },
            SettingsHomeRow {
                icon: "icons/book-open.svg",
                title: "Documentation",
                description: "Guides and answers on the Hermex website",
                tab: None,
                trailing: Some("icons/external-link.svg"),
            },
            SettingsHomeRow {
                icon: "icons/settings-cog.svg",
                title: "Advanced",
                description: "Startup, limits, import and export, and other technical options",
                tab: Some(SettingsTab::Environment),
                trailing: None,
            },
        ],
    },
];

impl HermexApp {
    pub(crate) fn render_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.settings_tab == SettingsTab::Home {
            return self.render_settings_home(cx);
        }
        let theme = &self.theme;
        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .flex_none()
            .h(px(52.))
            .px(px(PAGE_PADDING))
            .border_b_1()
            .border_color(theme.border())
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Settings"),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .text_size(px(11.))
                    .text_color(theme.text_tertiary())
                    .child(format!("Profile: {}", self.profile_name))
                    .when(!self.version.is_empty(), |el| {
                        el.child(format!("v{}", self.version))
                    }),
            );

        let mut rail = div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(200.))
            .h_full()
            .gap(px(2.))
            .p(px(10.))
            .border_r_1()
            .border_color(theme.border())
            .child(
                div()
                    .id("settings-tab-home")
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
                        this.settings_tab = SettingsTab::Home;
                        cx.notify();
                    }))
                    .child(icon("icons/settings.svg", 14.0, theme.text_secondary()))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::NORMAL)
                            .text_color(theme.text_secondary())
                            .child("All settings"),
                    ),
            )
            .child(div().h(px(1.)).w_full().my(px(4.)).bg(theme.border()));
        for tab in SettingsTab::ALL {
            let active = self.settings_tab == tab;
            rail = rail.child(
                div()
                    .id(gpui::SharedString::from(format!(
                        "settings-tab-{}",
                        tab.label()
                    )))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .when(active, |el| el.bg(theme.active()))
                    .hover(|style| style.bg(theme.hover()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.settings_tab = tab;
                        cx.notify();
                    }))
                    .child(icon(
                        tab.icon_path(),
                        14.0,
                        if active {
                            theme.foreground()
                        } else {
                            theme.text_secondary()
                        },
                    ))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(if active {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if active {
                                theme.foreground()
                            } else {
                                theme.text_secondary()
                            })
                            .child(tab.label()),
                    ),
            );
        }

        let content = match self.settings_tab {
            SettingsTab::Home => self.render_settings_home(cx),
            SettingsTab::Appearance => self.render_appearance(cx),
            SettingsTab::General => self.render_general(cx),
            SettingsTab::Providers => self.render_providers(cx),
            SettingsTab::Skills => self.render_skills(cx),
            SettingsTab::Cron => self.render_cron(cx),
            SettingsTab::Logs => self.render_logs(cx),
            SettingsTab::Environment => self.render_environment(cx),
        };

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .min_w(px(0.))
            .h_full()
            .child(header)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h(px(0.))
                    .child(rail)
                    .child(
                        div()
                            .id("settings-content")
                            .flex_1()
                            .min_w(px(0.))
                            .min_h(px(0.))
                            .h_full()
                            .overflow_y_scroll()
                            .child(div().max_w(px(820.)).px(px(24.)).py(px(20.)).child(content)),
                    ),
            )
            .into_any_element()
    }

    fn render_settings_home(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let primary = theme.portal_text();
        let banner_bg: gpui::Hsla = if theme.is_dark {
            gpui::Hsla::from(rgb(0x0c0c30))
        } else {
            rgb(0x0000f2).opacity(0.10).into()
        };
        let card_bg: gpui::Hsla = if theme.is_dark {
            rgb(0x16162e).into()
        } else {
            rgb(0xffffff).into()
        };

        // Settings display title: Oswald 40/48 with the browser's -1px
        // display tracking, one fixed advance per glyph (gpui has no
        // letter-spacing).
        let mut title_row = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_none()
            .text_color(primary)
            .whitespace_nowrap();
        for (ch, advance) in [
            ('S', 473u32),
            ('e', 421),
            ('t', 308),
            ('t', 308),
            ('i', 229),
            ('n', 439),
            ('g', 441),
            ('s', 374),
        ] {
            title_row = title_row.child(
                div()
                    .flex_none()
                    .w(px(advance as f32 / 1000. * 40. - 1.0))
                    .child(ch.to_string()),
            );
        }
        let heading = div()
            .font(display_font(FontWeight::NORMAL))
            .text_size(px(40.))
            .line_height(px(48.))
            .child(title_row);

        let search = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_none()
            .w(px(288.))
            .h(px(44.))
            .gap(px(8.))
            .px(px(12.))
            .rounded(px(3.))
            .border_1()
            .border_color(theme.portal_ink(0.24))
            .bg(if theme.is_dark {
                gpui::Hsla::from(rgb(0x161621))
            } else {
                theme.portal_ink(0.04)
            })
            .child(icon("icons/search.svg", 16., theme.portal_ink(0.7)))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .font(ui_font(FontWeight::MEDIUM))
                    .text_size(px(14.))
                    .line_height(px(20.))
                    .text_color(theme.portal_ink(0.7))
                    .child("Search settings…"),
            )
            .child(
                div()
                    .flex_none()
                    .font(ui_font(FontWeight::MEDIUM))
                    .text_size(px(14.))
                    .line_height(px(20.))
                    .font_features(tabular_nums())
                    .text_color(theme.portal_ink(0.64))
                    .child("Ctrl K"),
            );

        let header = div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(578.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .w_full()
                    .child(heading)
                    .child(search),
            )
            .child(
                div()
                    .mt(px(6.))
                    .w_full()
                    .font(ui_font(FontWeight::MEDIUM))
                    .text_size(px(14.))
                    .line_height(px(20.))
                    .text_color(theme.portal_ink(0.72))
                    .child(
                        "How Hermex works for you, across every agent. Settings for a \
                         single agent live on that agent’s page.",
                    ),
            );

        let banner = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(22.))
            .w(px(626.))
            .ml(px(-24.))
            .flex_none()
            .rounded(px(15.))
            .bg(banner_bg)
            .px(px(24.))
            .py(px(24.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.))
                    .gap(px(2.))
                    .child(
                        div()
                            .font(ui_font(FontWeight::SEMIBOLD))
                            .text_size(px(14.))
                            .line_height(px(20.))
                            .text_color(primary)
                            .child("These settings apply to every agent"),
                    )
                    .child(
                        div()
                            .relative()
                            .top(px(-2.))
                            .font(ui_font(FontWeight::MEDIUM))
                            .text_size(px(12.))
                            .line_height(px(16.))
                            .text_color(theme.portal_ink(0.7))
                            .child(
                                "Each agent also has its own settings: its AI model, \
                                 instructions, tools, and when it asks you first. Change \
                                 those on the agent’s page.",
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_none()
                    .gap(px(12.))
                    .child(
                        div()
                            .id("settings-banner-dismiss")
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_none()
                            .w(px(52.2))
                            .h(px(44.))
                            .rounded(px(3.))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.settings_banner_dismissed = true;
                                cx.notify();
                            }))
                            .font(ui_font(FontWeight::SEMIBOLD))
                            .text_size(px(12.))
                            .line_height(px(16.))
                            .text_color(theme.portal_ink(0.7))
                            .child(div().relative().left(px(1.)).top(px(-1.)).child("Got it")),
                    )
                    .child(
                        div()
                            .id("settings-banner-agent")
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_none()
                            .w(px(136.2))
                            .h(px(44.))
                            .rounded(px(3.))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.view = AppView::Chat;
                                cx.notify();
                            }))
                            .border_1()
                            .border_color(theme.portal_ink(0.18))
                            .bg(if theme.is_dark {
                                gpui::Hsla::from(rgb(0x171739))
                            } else {
                                theme.portal_ink(0.05)
                            })
                            .font(ui_font(FontWeight::SEMIBOLD))
                            .text_size(px(12.))
                            .line_height(px(16.))
                            .text_color(primary)
                            .child(
                                div()
                                    .relative()
                                    .left(px(1.))
                                    .top(px(-1.))
                                    .child("Go to agent settings"),
                            ),
                    ),
            );

        let mut sections = div()
            .flex()
            .flex_col()
            .w(px(578.))
            .gap(px(40.))
            .pt(px(8.))
            .pb(px(32.))
            .when(!self.settings_banner_dismissed, |el| el.child(banner));

        for section in &SETTINGS_HOME_SECTIONS {
            let head = div()
                .flex()
                .flex_col()
                .w_full()
                .gap(px(4.))
                .child(
                    div()
                        .font(ui_font(FontWeight::SEMIBOLD))
                        .text_size(px(14.))
                        .line_height(px(20.))
                        .text_color(theme.portal_ink(0.8))
                        .child(section.title),
                )
                .child(
                    div()
                        .relative()
                        .top(px(-2.))
                        .font(ui_font(FontWeight::MEDIUM))
                        .text_size(px(12.))
                        .line_height(px(16.8))
                        .text_color(theme.portal_ink(0.64))
                        .child(section.description),
                );

            let mut card = div()
                .flex()
                .flex_col()
                .w(px(626.))
                .ml(px(-24.))
                .rounded(px(15.))
                .bg(card_bg)
                .px(px(24.))
                .py(px(8.));
            for (index, row) in section.rows.iter().enumerate() {
                let id = gpui::SharedString::from(format!("settings-home-row-{}", row.title));
                let mut row_el = div()
                    .id(id)
                    .flex()
                    .flex_row()
                    .items_center()
                    .w_full()
                    .gap(px(12.))
                    .py(px(12.))
                    .when(index == 1, |el| el.pb(px(13.)))
                    .when(index > 0, |el| {
                        el.border_t_1().border_color(theme.portal_ink(0.10))
                    })
                    .child(icon(row.icon, 16., theme.portal_ink(0.7)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.))
                            .gap(px(2.))
                            .child(
                                div()
                                    .font(ui_font(FontWeight::SEMIBOLD))
                                    .text_size(px(14.))
                                    .line_height(px(19.6))
                                    .text_color(primary)
                                    .child(row.title),
                            )
                            .child(
                                div()
                                    .relative()
                                    .top(px(match index {
                                        1 | 3 => -2.,
                                        _ => -3.,
                                    }))
                                    .font(ui_font(FontWeight::MEDIUM))
                                    .text_size(px(12.))
                                    .line_height(px(16.))
                                    .text_color(theme.portal_ink(0.64))
                                    .child(row.description),
                            ),
                    )
                    .child(icon(
                        row.trailing.unwrap_or("icons/chevron-right.svg"),
                        16.,
                        theme.portal_ink(0.64),
                    ));
                if let Some(tab) = row.tab {
                    row_el =
                        row_el
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.settings_tab = tab;
                                cx.notify();
                            }));
                }
                card = card.child(row_el);
            }

            sections = sections.child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .gap(px(12.))
                    .child(head)
                    .child(card),
            );
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .w_full()
            .h_full()
            .pt(px(48.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .flex_none()
                    .w_full()
                    .pr(px(14.))
                    .mb(px(24.))
                    .child(header),
            )
            .child(
                div()
                    .id("settings-home-scroll")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.))
                    .w_full()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .w_full()
                            .pr(px(14.))
                            .child(sections),
                    ),
            )
            .into_any_element()
    }

    fn section_heading(&self, title: &str, description: &str) -> AnyElement {
        let theme = &self.theme;
        div()
            .flex()
            .flex_col()
            .gap(px(3.))
            .mb(px(14.))
            .child(
                div()
                    .text_size(px(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title.to_owned()),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.text_secondary())
                    .child(description.to_owned()),
            )
            .into_any_element()
    }

    fn render_appearance(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let mode = self.theme_mode;
        let system_dark = self.system_dark;

        let mut mode_row = div().flex().flex_row().gap_2().mb(px(18.));
        for option in [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark] {
            let active = mode == option;
            let icon_path = match option {
                ThemeMode::System => "icons/monitor.svg",
                ThemeMode::Light => "icons/sun.svg",
                ThemeMode::Dark => "icons/moon.svg",
            };
            mode_row = mode_row.child(
                div()
                    .id(gpui::SharedString::from(format!(
                        "mode-{}",
                        option.as_str()
                    )))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(12.))
                    .py(px(7.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(if active {
                        theme.primary()
                    } else {
                        theme.border()
                    })
                    .bg(if active { theme.subtle() } else { theme.card() })
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.hover()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let preset = this.theme_preset.clone();
                        this.apply_theme(preset, option, window, cx);
                    }))
                    .child(icon(
                        icon_path,
                        14.0,
                        if active {
                            theme.foreground()
                        } else {
                            theme.text_secondary()
                        },
                    ))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(if active {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .child(option.label()),
                    ),
            );
        }

        let mut grid = div().flex().flex_row().flex_wrap().gap_3();
        for entry in PRESET_PALETTES {
            let selected = self.theme_preset == entry.name;
            let preview = Theme::resolve(entry.name, mode, system_dark);
            let card_id = gpui::SharedString::from(format!("preset-{}", entry.name));
            let preset_name = entry.name.to_owned();
            let card = div()
                .id(card_id)
                .flex()
                .flex_col()
                .w(px(168.))
                .rounded(px(10.))
                .border_1()
                .border_color(if selected {
                    theme.primary()
                } else {
                    theme.border()
                })
                .bg(theme.card())
                .overflow_hidden()
                .cursor_pointer()
                .hover(|style| style.border_color(theme.primary()))
                .on_click(cx.listener(move |this, _, window, cx| {
                    let mode = this.theme_mode;
                    this.apply_theme(preset_name.clone(), mode, window, cx);
                }))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .w_full()
                        .h(px(64.))
                        .bg(preview.background())
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(5.))
                                .w(px(48.))
                                .h_full()
                                .p(px(6.))
                                .bg(preview.sidebar_bg())
                                .border_r_1()
                                .border_color(preview.sidebar_border())
                                .child(
                                    div()
                                        .w_full()
                                        .h(px(5.))
                                        .rounded(px(2.))
                                        .bg(preview.primary()),
                                )
                                .child(
                                    div()
                                        .w(px(24.))
                                        .h(px(4.))
                                        .rounded(px(2.))
                                        .bg(preview.text_tertiary()),
                                )
                                .child(
                                    div()
                                        .w(px(30.))
                                        .h(px(4.))
                                        .rounded(px(2.))
                                        .bg(preview.text_tertiary()),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .gap(px(6.))
                                .p(px(8.))
                                .child(
                                    div()
                                        .w_full()
                                        .h(px(7.))
                                        .rounded(px(3.))
                                        .bg(preview.foreground().opacity(0.25)),
                                )
                                .child(
                                    div()
                                        .w(px(50.))
                                        .h(px(6.))
                                        .rounded(px(3.))
                                        .bg(preview.primary()),
                                )
                                .child(
                                    div()
                                        .w(px(36.))
                                        .h(px(6.))
                                        .rounded(px(3.))
                                        .bg(preview.accent()),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .px(px(10.))
                        .py(px(7.))
                        .border_t_1()
                        .border_color(theme.border())
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(if selected {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .child(match entry.name {
                                    "nous" => "Nous",
                                    "github" => "GitHub",
                                    "catppuccin" => "Catppuccin",
                                    "everforest" => "Everforest",
                                    "solarized" => "Solarized",
                                    "midnight" => "Midnight",
                                    "ember" => "Ember",
                                    "mono" => "Mono",
                                    "cyberpunk" => "Cyberpunk",
                                    "slate" => "Slate",
                                    other => other,
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(theme.text_tertiary())
                                .child(if preview.is_dark_surface() {
                                    "dark"
                                } else {
                                    "light"
                                }),
                        )
                        .when(selected, |el| {
                            el.child(icon("icons/check.svg", 13.0, theme.primary()))
                        }),
                );
            grid = grid.child(card);
        }

        let summary = div()
            .mt(px(16.))
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .text_size(px(11.5))
            .text_color(theme.text_tertiary())
            .child("Active:")
            .child(
                div()
                    .px(px(6.))
                    .py(px(2.))
                    .rounded(px(5.))
                    .bg(theme.subtle())
                    .text_color(theme.text_secondary())
                    .child(format!(
                        "{} / {}",
                        theme.preset,
                        theme.resolved_mode.as_str()
                    )),
            );

        div()
            .flex()
            .flex_col()
            .child(self.section_heading(
                "Appearance",
                "Choose a color preset and light/dark mode. Saved to the profile home.",
            ))
            .child(self.section_heading("Mode", "Follow the system or pin a mode."))
            .child(mode_row)
            .child(self.section_heading("Color preset", "Ten palettes ported from Hermes Desktop."))
            .child(grid)
            .child(summary)
            .into_any_element()
    }

    fn render_general(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let editor = div()
            .w_full()
            .rounded(px(RADIUS))
            .border_1()
            .border_color(theme.border())
            .bg(theme.card())
            .p(px(8.))
            .child(self.config_editor.clone());

        let buttons = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .mt(px(12.))
            .child(
                div()
                    .id("config-save")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(12.))
                    .py(px(7.))
                    .rounded(px(8.))
                    .bg(theme.primary())
                    .text_color(theme.primary_fg())
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .hover(|style| style.opacity(0.9))
                    .on_click(cx.listener(|this, _, _, cx| this.save_config(cx)))
                    .child(icon("icons/check.svg", 13.0, theme.primary_fg()))
                    .child("Save config"),
            )
            .child(
                div()
                    .id("config-reload")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(12.))
                    .py(px(7.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(theme.border())
                    .bg(theme.card())
                    .text_size(px(12.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.hover()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.load_config();
                        this.config_status = Some("Reloading\u{2026}".to_owned());
                        cx.notify();
                    }))
                    .child(icon("icons/refresh.svg", 13.0, theme.text_secondary()))
                    .child("Reload"),
            )
            .when_some(self.config_status.clone(), |el, status| {
                el.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme.text_secondary())
                        .child(status),
                )
            });

        div()
            .flex()
            .flex_col()
            .child(self.section_heading(
                "General",
                "Edit the merged Hermex profile config (config.yaml) as JSON. Saving writes the keys to the raw profile config.",
            ))
            .child(editor)
            .child(buttons)
            .into_any_element()
    }

    fn render_providers(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let mut column = div().flex().flex_col().gap_2().child(self.section_heading(
            "Providers & Models",
            "Providers with credentials in the profile .env. Pick the active model here or from the chat header.",
        ));

        let header_row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .mb(px(6.))
            .child(
                div()
                    .id("providers-refresh")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(7.))
                    .border_1()
                    .border_color(theme.border())
                    .bg(theme.card())
                    .text_size(px(11.5))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.hover()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.load_model_options();
                        cx.notify();
                    }))
                    .child(icon("icons/refresh.svg", 12.0, theme.text_secondary()))
                    .child("Refresh"),
            )
            .when_some(
                self.model_options.as_ref().and_then(|o| o.provider.clone()),
                |el, provider| {
                    el.child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.text_tertiary())
                            .child(format!("Active provider: {provider}")),
                    )
                },
            );
        column = column.child(header_row);

        if let Some(error) = &self.model_error {
            column = column.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.destructive())
                    .child(error.clone()),
            );
        }
        match &self.model_options {
            None => {
                column = column.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme.text_tertiary())
                        .child("Loading model options\u{2026}"),
                );
            }
            Some(options) if options.providers.is_empty() => {
                column = column.child(
                    div()
                        .px(px(12.))
                        .py(px(14.))
                        .rounded(px(RADIUS))
                        .border_1()
                        .border_color(theme.border())
                        .bg(theme.card())
                        .text_size(px(12.))
                        .text_color(theme.text_secondary())
                        .child("No providers configured. Add an API key under Environment."),
                );
            }
            Some(options) => {
                for provider in &options.providers {
                    let provider_active =
                        options.provider.as_deref() == Some(provider.slug.as_str());
                    let mut models = div().flex().flex_col().gap(px(4.));
                    if provider.models.is_empty() {
                        models = models.child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme.text_tertiary())
                                .child(
                                    "No model list returned; configure model.default in General.",
                                ),
                        );
                    }
                    for model in &provider.models {
                        let selected = provider_active
                            && (options.model.as_deref() == Some(model.as_str())
                                || self.active_model == *model);
                        let slug = provider.slug.clone();
                        let model_id = model.clone();
                        models = models.child(
                            div()
                                .id(gpui::SharedString::from(format!(
                                    "provider-{}-{model}",
                                    provider.slug
                                )))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .px(px(10.))
                                .py(px(7.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(if selected {
                                    theme.primary()
                                } else {
                                    theme.border()
                                })
                                .bg(if selected {
                                    theme.subtle()
                                } else {
                                    theme.card()
                                })
                                .cursor_pointer()
                                .hover(|style| style.bg(theme.hover()))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_model(slug.clone(), model_id.clone(), cx)
                                }))
                                .child(
                                    div()
                                        .font_family(mono_family())
                                        .text_size(px(12.))
                                        .child(model.clone()),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .text_size(px(11.))
                                        .text_color(if selected {
                                            theme.primary()
                                        } else {
                                            theme.text_secondary()
                                        })
                                        .when(selected, |el| {
                                            el.child(icon("icons/check.svg", 12.0, theme.primary()))
                                        })
                                        .child(if selected { "Selected" } else { "Use" }),
                                ),
                        );
                    }
                    column = column.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(8.))
                            .p(px(12.))
                            .mb(px(4.))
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
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(provider.name.clone()),
                                    )
                                    .child(div().size(px(6.)).rounded(px(3.)).bg(
                                        if provider.authenticated {
                                            theme.success()
                                        } else {
                                            theme.text_tertiary()
                                        },
                                    ))
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(theme.text_tertiary())
                                            .child(if provider.key_env.is_empty() {
                                                provider.slug.clone()
                                            } else {
                                                format!(
                                                    "{} \u{00b7} {}",
                                                    provider.slug, provider.key_env
                                                )
                                            }),
                                    ),
                            )
                            .child(models),
                    );
                }
            }
        }
        column.into_any_element()
    }

    fn render_skills(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let mut column = div().flex().flex_col().gap_2().child(self.section_heading(
            "Skills",
            "Skills discovered in the profile skills directory.",
        ));
        column = column.child(
            div()
                .id("skills-refresh")
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px(px(10.))
                .py(px(6.))
                .mb(px(4.))
                .rounded(px(7.))
                .border_1()
                .border_color(theme.border())
                .bg(theme.card())
                .text_size(px(11.5))
                .cursor_pointer()
                .hover(|style| style.bg(theme.hover()))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.spawn_get("/api/skills", crate::app::UiEvent::Skills);
                    cx.notify();
                }))
                .child(icon("icons/refresh.svg", 12.0, theme.text_secondary()))
                .child("Refresh"),
        );
        match &self.skills {
            None => {
                column = column.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme.text_tertiary())
                        .child("Loading skills\u{2026}"),
                );
            }
            Some(skills) if skills.is_empty() => {
                column = column.child(
                    div()
                        .px(px(12.))
                        .py(px(14.))
                        .rounded(px(RADIUS))
                        .border_1()
                        .border_color(theme.border())
                        .bg(theme.card())
                        .text_size(px(12.))
                        .text_color(theme.text_secondary())
                        .child("No skills installed in this profile."),
                );
            }
            Some(skills) => {
                for skill in skills {
                    let name = value_str(skill, "name").unwrap_or_else(|| "skill".to_owned());
                    let category =
                        value_str(skill, "category").unwrap_or_else(|| "general".to_owned());
                    let description = value_str(skill, "description").unwrap_or_default();
                    let provenance =
                        value_str(skill, "provenance").unwrap_or_else(|| "agent".to_owned());
                    let enabled = skill
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let usage = skill.get("usage").and_then(Value::as_i64).unwrap_or(0);
                    let mut card = div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .px(px(12.))
                        .py(px(10.))
                        .mb(px(4.))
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
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(name),
                                )
                                .child(badge(
                                    theme,
                                    provenance.as_str(),
                                    theme.subtle(),
                                    theme.text_secondary(),
                                ))
                                .child(badge(
                                    theme,
                                    category.as_str(),
                                    theme.subtle(),
                                    theme.text_secondary(),
                                ))
                                .child(badge(
                                    theme,
                                    if enabled { "enabled" } else { "disabled" },
                                    theme.subtle(),
                                    if enabled {
                                        theme.success()
                                    } else {
                                        theme.text_tertiary()
                                    },
                                )),
                        );
                    if !description.is_empty() {
                        card = card.child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme.text_secondary())
                                .child(description),
                        );
                    }
                    card = card.child(
                        div()
                            .text_size(px(10.5))
                            .text_color(theme.text_tertiary())
                            .child(format!("used {usage} time(s)")),
                    );
                    column = column.child(card);
                }
            }
        }
        column.into_any_element()
    }

    fn render_cron(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let mut column = div().flex().flex_col().gap_2().child(
            self.section_heading("Cron", "Scheduled jobs registered with the Hermex gateway."),
        );
        column = column.child(
            div()
                .id("cron-refresh")
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px(px(10.))
                .py(px(6.))
                .mb(px(4.))
                .rounded(px(7.))
                .border_1()
                .border_color(theme.border())
                .bg(theme.card())
                .text_size(px(11.5))
                .cursor_pointer()
                .hover(|style| style.bg(theme.hover()))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.spawn_get("/api/cron/jobs", crate::app::UiEvent::Cron);
                    cx.notify();
                }))
                .child(icon("icons/refresh.svg", 12.0, theme.text_secondary()))
                .child("Refresh"),
        );
        match &self.cron_jobs {
            None => {
                column = column.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme.text_tertiary())
                        .child("Loading cron jobs\u{2026}"),
                );
            }
            Some(jobs) if jobs.is_empty() => {
                column = column.child(
                    div()
                        .px(px(12.))
                        .py(px(14.))
                        .rounded(px(RADIUS))
                        .border_1()
                        .border_color(theme.border())
                        .bg(theme.card())
                        .text_size(px(12.))
                        .text_color(theme.text_secondary())
                        .child("No scheduled jobs."),
                );
            }
            Some(jobs) => {
                let text = serde_json::to_string_pretty(jobs).unwrap_or_default();
                column = column.child(
                    div()
                        .p(px(12.))
                        .rounded(px(RADIUS))
                        .border_1()
                        .border_color(theme.border())
                        .bg(theme.code_bg())
                        .font_family(mono_family())
                        .text_size(px(11.5))
                        .child(text),
                );
            }
        }
        column.into_any_element()
    }

    fn render_logs(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let mut column = div().flex().flex_col().gap_2().child(self.section_heading(
            "Logs",
            "Profile log stream exposed by the in-process backend.",
        ));
        column = column.child(
            div()
                .id("logs-refresh")
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px(px(10.))
                .py(px(6.))
                .mb(px(4.))
                .rounded(px(7.))
                .border_1()
                .border_color(theme.border())
                .bg(theme.card())
                .text_size(px(11.5))
                .cursor_pointer()
                .hover(|style| style.bg(theme.hover()))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.spawn_get("/api/logs", crate::app::UiEvent::Logs);
                    cx.notify();
                }))
                .child(icon("icons/refresh.svg", 12.0, theme.text_secondary()))
                .child("Refresh"),
        );
        match &self.logs {
            None => {
                column = column.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme.text_tertiary())
                        .child("Loading logs\u{2026}"),
                );
            }
            Some(logs) => {
                let file = value_str(logs, "file").unwrap_or_default();
                let lines: Vec<String> = logs
                    .get("lines")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .map(|item| match item {
                                Value::String(text) => text.clone(),
                                other => other.to_string(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if !file.is_empty() {
                    column = column.child(
                        div()
                            .font_family(mono_family())
                            .text_size(px(11.))
                            .text_color(theme.text_tertiary())
                            .child(file),
                    );
                }
                let body = if lines.is_empty() {
                    "No log lines recorded yet.".to_owned()
                } else {
                    lines.join("\n")
                };
                column = column.child(
                    div()
                        .p(px(12.))
                        .rounded(px(RADIUS))
                        .border_1()
                        .border_color(theme.border())
                        .bg(theme.code_bg())
                        .font_family(mono_family())
                        .text_size(px(11.5))
                        .line_height(px(17.))
                        .text_color(theme.text_secondary())
                        .child(body),
                );
            }
        }
        column.into_any_element()
    }

    fn render_environment(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let mut column = div().flex().flex_col().gap_2().child(self.section_heading(
            "Environment",
            "Secrets in the profile .env. Values stay masked until revealed.",
        ));

        if let Some(error) = &self.env_error {
            column = column.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.destructive())
                    .child(error.clone()),
            );
        }

        // Add / update key row.
        let key_input = div()
            .flex()
            .items_center()
            .w(px(210.))
            .px(px(8.))
            .rounded(px(7.))
            .border_1()
            .border_color(theme.border())
            .bg(theme.card())
            .child(self.env_new_key.clone());
        let value_input = div()
            .flex()
            .items_center()
            .flex_1()
            .px(px(8.))
            .rounded(px(7.))
            .border_1()
            .border_color(theme.border())
            .bg(theme.card())
            .child(self.env_new_value.clone());
        column = column.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .mb(px(6.))
                .child(key_input)
                .child(value_input)
                .child(
                    div()
                        .id("env-save")
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .px(px(12.))
                        .py(px(7.))
                        .rounded(px(8.))
                        .bg(theme.primary())
                        .text_color(theme.primary_fg())
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .cursor_pointer()
                        .hover(|style| style.opacity(0.9))
                        .on_click(cx.listener(|this, _, window, cx| this.save_env(window, cx)))
                        .child(icon("icons/plus.svg", 13.0, theme.primary_fg()))
                        .child("Save key"),
                ),
        );

        match &self.env_vars {
            None => {
                column = column.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme.text_tertiary())
                        .child("Loading environment\u{2026}"),
                );
            }
            Some(keys) if keys.is_empty() => {
                column = column.child(
                    div()
                        .px(px(12.))
                        .py(px(14.))
                        .rounded(px(RADIUS))
                        .border_1()
                        .border_color(theme.border())
                        .bg(theme.card())
                        .text_size(px(12.))
                        .text_color(theme.text_secondary())
                        .child("No environment keys configured."),
                );
            }
            Some(keys) => {
                for key in keys {
                    let revealed = self.env_revealed.get(key).cloned();
                    let shown = match &revealed {
                        Some(secret) => secret.clone(),
                        None => "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}"
                            .to_owned(),
                    };
                    let key_for_reveal = key.clone();
                    let key_for_delete = key.clone();
                    let eye_icon = if revealed.is_some() {
                        "icons/eye-off.svg"
                    } else {
                        "icons/eye.svg"
                    };
                    column = column.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .px(px(12.))
                            .py(px(8.))
                            .mb(px(2.))
                            .rounded(px(RADIUS))
                            .border_1()
                            .border_color(theme.border())
                            .bg(theme.card())
                            .child(
                                div()
                                    .font_family(mono_family())
                                    .text_size(px(12.))
                                    .child(key.clone()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .font_family(mono_family())
                                            .text_size(px(11.5))
                                            .text_color(theme.text_secondary())
                                            .child(shown),
                                    )
                                    .child(
                                        div()
                                            .id(gpui::SharedString::from(format!(
                                                "env-reveal-{key}"
                                            )))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .size(px(24.))
                                            .rounded(px(6.))
                                            .cursor_pointer()
                                            .hover(|style| style.bg(theme.hover()))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.reveal_env(key_for_reveal.clone(), cx)
                                            }))
                                            .child(icon(eye_icon, 14.0, theme.text_secondary())),
                                    )
                                    .child(
                                        div()
                                            .id(gpui::SharedString::from(format!(
                                                "env-delete-{key}"
                                            )))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .size(px(24.))
                                            .rounded(px(6.))
                                            .cursor_pointer()
                                            .hover(|style| style.bg(theme.hover()))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.delete_env(key_for_delete.clone(), cx)
                                            }))
                                            .child(icon(
                                                "icons/trash.svg",
                                                14.0,
                                                theme.text_secondary(),
                                            )),
                                    ),
                            ),
                    );
                }
            }
        }
        column.into_any_element()
    }
}

fn value_str(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn badge(theme: &Theme, label: &str, bg: gpui::Hsla, fg: gpui::Hsla) -> AnyElement {
    let _ = theme;
    div()
        .px(px(6.))
        .py(px(1.))
        .rounded(px(5.))
        .bg(bg)
        .text_size(px(10.))
        .text_color(fg)
        .child(label.to_owned())
        .into_any_element()
}

const _: f32 = SMALL_TEXT;
