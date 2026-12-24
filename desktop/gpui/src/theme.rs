//! Theme tokens mirroring `apps/shared/src/theme-presets.ts` from the pinned
//! upstream Hermes Desktop v1.1.0 oracle. The preset tables below are direct
//! projections of `THEME_PRESET_PALETTES` (missing optional slots resolved the
//! same way the upstream desktop resolves them: `composerRing` falls back to
//! `midground`, `midgroundForeground` is picked from midground luminance).

use gpui::{rgb, Hsla, Rgba};

pub const FIELD_COUNT: usize = 26;

pub const F_BACKGROUND: usize = 0;
pub const F_FOREGROUND: usize = 1;
pub const F_CARD: usize = 2;
pub const F_MUTED: usize = 4;
pub const F_MUTED_FG: usize = 5;
pub const F_PRIMARY: usize = 8;
pub const F_PRIMARY_FG: usize = 9;
pub const F_ACCENT: usize = 12;
pub const F_BORDER: usize = 14;
pub const F_DESTRUCTIVE: usize = 20;
pub const F_SIDEBAR_BG: usize = 22;
pub const F_SIDEBAR_BORDER: usize = 23;
pub struct PresetEntry {
    pub name: &'static str,
    pub light: [u32; FIELD_COUNT],
    pub dark: [u32; FIELD_COUNT],
}

pub const PRESET_PALETTES: &[PresetEntry] = &[
    PresetEntry {
        name: "nous",
        light: [
            16777215, 2040616, 16185594, 2040616, 16185078, 6647158, 16777215, 2040616, 21501,
            16777215, 14609151, 2040616, 14937599, 2040616, 13686750, 16777215, 21501, 21501,
            16777215, 21501, 13574702, 16777215, 16185594, 13686750, 14346237, 13686750,
        ],
        dark: [
            856343, 15134195, 66569, 15134195, 1711652, 8226192, 1448738, 15134195, 4883710,
            1447446, 1912399, 15134195, 1516602, 15134195, 3159613, 856343, 4883710, 4883710,
            1447446, 4883710, 16273737, 16777215, 66569, 3159613, 464428, 3159613,
        ],
    },
    PresetEntry {
        name: "github",
        light: [
            16777215, 2040616, 16185594, 2040616, 16185078, 6647158, 16777215, 2040616, 1666353,
            16777215, 14674914, 2040616, 14937574, 2040616, 13686750, 16777215, 1666353, 1666353,
            16777215, 1666353, 13574702, 16777215, 16185594, 13686750, 14411746, 13686750,
        ],
        dark: [
            856343, 15134195, 66569, 15134195, 1711652, 8226192, 1448738, 15134195, 5217886,
            16777215, 2045995, 15134195, 1649188, 15134195, 3159613, 856343, 5217886, 5217886,
            16777215, 5217886, 16273737, 16777215, 66569, 3159613, 991256, 3159613,
        ],
    },
    PresetEntry {
        name: "catppuccin",
        light: [
            15725045, 5001065, 15133167, 5001065, 15264751, 5001065, 15133167, 5001065, 7155391,
            16777215, 14538477, 5001065, 14670575, 5001065, 11317438, 13422810, 7155391, 7155391,
            16777215, 7155391, 13766457, 16777215, 15133167, 11317438, 14144489, 11317438,
        ],
        dark: [
            1973806, 13489908, 1579045, 13489908, 2697530, 13489908, 1579045, 13489908, 13346551,
            16777215, 5129318, 13489908, 4011602, 13489908, 5790576, 3224132, 13346551, 13346551,
            16777215, 13346551, 15961000, 16777215, 1579045, 5790576, 3682891, 5790576,
        ],
    },
    PresetEntry {
        name: "everforest",
        light: [
            16643811, 6056562, 16643811, 6056562, 16249054, 9674641, 16643811, 6056562, 5794613,
            16777215, 15131595, 6056562, 15328718, 6056562, 16643811, 16643811, 5794613, 5794613,
            16777215, 5794613, 15822959, 16777215, 16643811, 16643811, 15328718, 16643811,
        ],
        dark: [
            2962747, 13878954, 2962747, 13878954, 3620418, 8753801, 2962747, 13878954, 10993792,
            16777215, 5200974, 13878954, 4410951, 13878954, 2962747, 2962747, 10993792, 10993792,
            16777215, 10993792, 14312290, 16777215, 2962747, 2962747, 4410951, 2962747,
        ],
    },
    PresetEntry {
        name: "solarized",
        light: [
            16643811, 2039583, 13880247, 2039583, 16051675, 10266790, 15657173, 2039583, 6774324,
            16777215, 15262155, 2039583, 15459534, 2039583, 14538433, 14538433, 6774324, 6774324,
            16777215, 6774324, 14832995, 16777215, 15657173, 14538433, 13024935, 14538433,
        ],
        dark: [
            11062, 8623254, 11062, 8623254, 536892, 5795445, 7974, 8623254, 7250372, 16777215,
            2051166, 8623254, 1327184, 8623254, 2312017, 472642, 7250372, 7250372, 16777215,
            7250372, 14899543, 16777215, 7974, 2312017, 1327184, 2312017,
        ],
    },
    PresetEntry {
        name: "midnight",
        light: [
            526364, 14538495, 855336, 14538495, 1250106, 8157872, 986926, 14538495, 14538495,
            526364, 1710666, 12894192, 1710660, 13682943, 1973842, 1973842, 9142504, 9142504,
            1118481, 9142504, 11546720, 16708338, 394778, 1184314, 1315898, 2368614,
        ],
        dark: [
            526364, 14538495, 855336, 14538495, 1250106, 8157872, 986926, 14538495, 14538495,
            526364, 1710666, 12894192, 1710660, 13682943, 1973842, 1973842, 9142504, 9142504,
            1118481, 9142504, 11546720, 16708338, 394778, 1184314, 1315898, 2368614,
        ],
    },
    PresetEntry {
        name: "ember",
        light: [
            1443840, 16767152, 1969668, 16767152, 2757640, 11172438, 2232328, 16767152, 16767152,
            1443840, 3414016, 15777936, 3151360, 15253632, 3808264, 3808264, 14250774, 14250774,
            1118481, 14250774, 12857360, 16708338, 1050112, 2756612, 2756608, 4857872,
        ],
        dark: [
            1443840, 16767152, 1969668, 16767152, 2757640, 11172438, 2232328, 16767152, 16767152,
            1443840, 3414016, 15777936, 3151360, 15253632, 3808264, 3808264, 14250774, 14250774,
            1118481, 14250774, 12857360, 16708338, 1050112, 2756612, 2756608, 4857872,
        ],
    },
    PresetEntry {
        name: "mono",
        light: [
            921102, 15395562, 1315860, 15395562, 1973790, 8421504, 1579032, 15395562, 15395562,
            921102, 2500134, 13158600, 2236962, 14211288, 2763306, 2763306, 10132122, 10132122,
            1118481, 10132122, 11026496, 16708338, 657930, 2105376, 1710618, 3552822,
        ],
        dark: [
            921102, 15395562, 1315860, 15395562, 1973790, 8421504, 1579032, 15395562, 15395562,
            921102, 2500134, 13158600, 2236962, 14211288, 2763306, 2763306, 10132122, 10132122,
            1118481, 10132122, 11026496, 16708338, 657930, 2105376, 1710618, 3552822,
        ],
    },
    PresetEntry {
        name: "cyberpunk",
        light: [
            2560, 65345, 4608, 65345, 6656, 1739312, 4096, 65345, 65345, 2560, 10240, 52276, 8192,
            57400, 12288, 12288, 65345, 65345, 1118481, 65345, 16711740, 2560, 1536, 6144, 5120,
            18432,
        ],
        dark: [
            2560, 65345, 4608, 65345, 6656, 1739312, 4096, 65345, 65345, 2560, 10240, 52276, 8192,
            57400, 12288, 12288, 65345, 65345, 1118481, 65345, 16711740, 2560, 1536, 6144, 5120,
            18432,
        ],
    },
    PresetEntry {
        name: "slate",
        light: [
            856343, 13226457, 1448738, 13226457, 2172461, 9147550, 1843496, 13226457, 13226457,
            856343, 2764856, 11384255, 1975600, 12634320, 3159613, 3159613, 5809919, 5809919,
            1118481, 5809919, 13584456, 16708338, 593171, 1843752, 1976888, 3031136,
        ],
        dark: [
            856343, 13226457, 1448738, 13226457, 2172461, 9147550, 1843496, 13226457, 13226457,
            856343, 2764856, 11384255, 1975600, 12634320, 3159613, 3159613, 5809919, 5809919,
            1118481, 5809919, 13584456, 16708338, 593171, 1843752, 1976888, 3031136,
        ],
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeMode {
    System,
    Light,
    Dark,
}

impl ThemeMode {
    pub fn label(self) -> &'static str {
        match self {
            ThemeMode::System => "System",
            ThemeMode::Light => "Light",
            ThemeMode::Dark => "Dark",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ThemeMode::System => "system",
            ThemeMode::Light => "light",
            ThemeMode::Dark => "dark",
        }
    }

    pub fn from_str(value: &str) -> Self {
        match value {
            "light" => ThemeMode::Light,
            "dark" => ThemeMode::Dark,
            _ => ThemeMode::System,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub colors: [u32; FIELD_COUNT],
}

impl Palette {
    pub fn hex(&self, field: usize) -> Rgba {
        rgb(self.colors[field])
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub preset: &'static str,
    pub resolved_mode: ThemeMode,
    pub is_dark: bool,
    pub palette: Palette,
}

impl Default for Theme {
    fn default() -> Self {
        Theme::resolve("nous", ThemeMode::System, true)
    }
}

impl Theme {
    pub fn resolve(preset: &str, mode: ThemeMode, system_dark: bool) -> Self {
        let entry = PRESET_PALETTES
            .iter()
            .find(|entry| entry.name == preset)
            .unwrap_or(&PRESET_PALETTES[0]);
        let resolved_mode = match mode {
            ThemeMode::System => {
                if system_dark {
                    ThemeMode::Dark
                } else {
                    ThemeMode::Light
                }
            }
            other => other,
        };
        let colors = if resolved_mode == ThemeMode::Dark {
            entry.dark
        } else {
            entry.light
        };
        let bg = colors[F_BACKGROUND];
        let luminance = 0.2126 * ((bg >> 16) & 0xff) as f32
            + 0.7152 * ((bg >> 8) & 0xff) as f32
            + 0.0722 * (bg & 0xff) as f32;
        let is_dark = luminance < 128.0;
        Self {
            preset: entry.name,
            resolved_mode,
            is_dark,
            palette: Palette { colors },
        }
    }

    #[inline]
    fn c(&self, field: usize) -> Hsla {
        rgb(self.palette.colors[field]).into()
    }

    #[inline]
    fn c_op(&self, field: usize, alpha: f32) -> Hsla {
        self.palette.hex(field).opacity(alpha).into()
    }

    /// Whether the resolved background surface is dark, independent of the selected UI mode.
    pub fn is_dark_surface(&self) -> bool {
        self.is_dark
    }

    pub fn background(&self) -> Hsla {
        self.c(F_BACKGROUND)
    }
    pub fn foreground(&self) -> Hsla {
        self.c(F_FOREGROUND)
    }
    pub fn card(&self) -> Hsla {
        self.c(F_CARD)
    }
    pub fn muted_fg(&self) -> Hsla {
        self.c(F_MUTED_FG)
    }
    pub fn primary(&self) -> Hsla {
        self.c(F_PRIMARY)
    }
    pub fn primary_fg(&self) -> Hsla {
        self.c(F_PRIMARY_FG)
    }
    pub fn accent(&self) -> Hsla {
        self.c(F_ACCENT)
    }
    pub fn border(&self) -> Hsla {
        self.c(F_BORDER)
    }
    pub fn destructive(&self) -> Hsla {
        self.c(F_DESTRUCTIVE)
    }
    pub fn sidebar_bg(&self) -> Hsla {
        self.c(F_SIDEBAR_BG)
    }
    pub fn sidebar_border(&self) -> Hsla {
        self.c(F_SIDEBAR_BORDER)
    }
    /// User-message bubble fill: `--dt-user-bubble` = ink at 5% (dark) / 3% (light).
    pub fn user_bubble(&self) -> Hsla {
        self.portal_ink(if self.is_dark { 0.05 } else { 0.03 })
    }

    // Derived interaction tokens (same alpha ladder the upstream CSS uses).
    pub fn text_secondary(&self) -> Hsla {
        self.c_op(F_FOREGROUND, 0.72)
    }
    pub fn text_tertiary(&self) -> Hsla {
        self.c_op(F_FOREGROUND, 0.56)
    }
    pub fn hover(&self) -> Hsla {
        self.c_op(F_FOREGROUND, if self.is_dark { 0.08 } else { 0.06 })
    }
    pub fn active(&self) -> Hsla {
        self.c_op(F_FOREGROUND, if self.is_dark { 0.13 } else { 0.10 })
    }
    pub fn subtle(&self) -> Hsla {
        self.c_op(F_FOREGROUND, if self.is_dark { 0.05 } else { 0.035 })
    }
    pub fn code_bg(&self) -> Hsla {
        self.c(F_MUTED)
    }
    pub fn code_border(&self) -> Hsla {
        self.c_op(F_BORDER, if self.is_dark { 0.75 } else { 1.0 })
    }
    pub fn success(&self) -> Hsla {
        if self.is_dark {
            gpui::hsla(0.36, 0.62, 0.52, 1.0)
        } else {
            gpui::hsla(0.36, 0.62, 0.34, 1.0)
        }
    }

    // ---------------------------------------------------------- portal shell tokens
    // Fixed redesign palette (dark #06060a/#07071a family, light #f2f2f2 family)
    // keyed off the resolved mode, independent of the user's preset.

    /// Base foreground ink (`#f2f2f2` dark, `#171718` light).
    pub fn portal_ink(&self, alpha: f32) -> Hsla {
        if self.is_dark {
            rgb(0xf2f2f2).opacity(alpha).into()
        } else {
            rgb(0x171718).opacity(alpha).into()
        }
    }

    /// Primary ink at 98% (brand text, headings).
    pub fn portal_text(&self) -> Hsla {
        self.portal_ink(1.0)
    }

    /// Window canvas behind the rail and tab bar.
    pub fn portal_canvas(&self) -> Hsla {
        if self.is_dark {
            rgb(0x050509).into()
        } else {
            rgb(0xf2f2f2).into()
        }
    }

    /// Global nav rail background.
    pub fn portal_rail(&self) -> Hsla {
        self.portal_canvas()
    }

    /// Chat sidebar background.
    pub fn portal_sidebar(&self) -> Hsla {
        if self.is_dark {
            rgb(0x10101c).into()
        } else {
            rgb(0xffffff).into()
        }
    }

    /// Opaque device-group surface (`ink` at 2% over the sidebar).
    pub fn portal_machine_fill(&self) -> Hsla {
        self.portal_ink(0.02)
    }

    /// Chat / page stage background.
    pub fn portal_stage(&self) -> Hsla {
        if self.is_dark {
            rgb(0x0d0d1a).into()
        } else {
            rgb(0xf6f6f7).into()
        }
    }

    /// Active pane-tab background (`--tab-bg` = ink 10% composited over the stage), opaque so
    /// the right-edge title fade can gradient into it.
    pub fn portal_tab_bg(&self) -> Hsla {
        if self.is_dark {
            rgb(0x242430).into()
        } else {
            rgb(0xdfdfe0).into()
        }
    }

    /// Workspace frame / composer shadow.
    pub fn portal_frame_shadow(&self) -> Hsla {
        if self.is_dark {
            rgb(0x000000).opacity(0.20).into()
        } else {
            rgb(0x121426).opacity(0.10).into()
        }
    }

    /// Opaque composer card fill.
    pub fn portal_composer(&self) -> Hsla {
        if self.is_dark {
            rgb(0x17172f).into()
        } else {
            rgb(0xffffff).into()
        }
    }

    /// Floating menu / popover fill.
    pub fn portal_floating(&self) -> Hsla {
        if self.is_dark {
            rgb(0x202033).into()
        } else {
            rgb(0xffffff).into()
        }
    }

    /// Divider / hairline.
    pub fn portal_hairline(&self) -> Hsla {
        self.portal_ink(if self.is_dark { 0.08 } else { 0.10 })
    }

    /// Brand ink for thin marks/links (lightened on dark).
    pub fn portal_brand_ink(&self) -> Hsla {
        if self.is_dark {
            rgb(0x8585ff).into()
        } else {
            rgb(0x0000f2).into()
        }
    }

    /// Brand-tinted pill background (`raw-brand-10` light, `raw-brand-25` dark).
    pub fn portal_brand_selected(&self) -> Hsla {
        rgb(0x0000f2)
            .opacity(if self.is_dark { 0.25 } else { 0.10 })
            .into()
    }

    /// Connected / online ink.
    pub fn portal_online(&self) -> Hsla {
        if self.is_dark {
            rgb(0x00f279).opacity(0.6).into()
        } else {
            rgb(0x0f6d4a).into()
        }
    }

    /// Warning / offline amber.
    pub fn portal_warn(&self) -> Hsla {
        if self.is_dark {
            rgb(0xf2c230).into()
        } else {
            rgb(0x8a4b00).into()
        }
    }

    /// Warning chip fill (warm brown in dark mode).
    pub fn portal_warn_chip(&self) -> Hsla {
        if self.is_dark {
            rgb(0x2e2723).into()
        } else {
            rgb(0xebe2d7).into()
        }
    }

    /// Status-bar / control chip fill.
    pub fn portal_chip(&self) -> Hsla {
        if self.is_dark {
            rgb(0x0d0d21).into()
        } else {
            rgb(0xffffff).opacity(0.60).into()
        }
    }

    /// Selected nav / tab / pill fill (ink at 10%).
    pub fn portal_selected(&self) -> Hsla {
        self.portal_ink(0.10)
    }

    /// Soft control / button fill (ink at 5%).
    pub fn portal_soft(&self) -> Hsla {
        self.portal_ink(0.05)
    }

    /// Hover fill (ink at 7%).
    pub fn portal_hover(&self) -> Hsla {
        self.portal_ink(0.07)
    }

    /// Selected chat pill in the dark portal sidebar (`#1f202c` Solid Slate D).
    pub fn portal_slate_selected(&self) -> Hsla {
        if self.is_dark {
            rgb(0x1f202c).into()
        } else {
            rgb(0xdadaf7).into()
        }
    }

    /// Top inner highlight on the selected chat pill.
    pub fn portal_slate_highlight(&self) -> Hsla {
        if self.is_dark {
            rgb(0xf2f2f2).opacity(0.14).into()
        } else {
            rgb(0x0000f2).opacity(0.14).into()
        }
    }

    /// Inner rim on the selected chat pill.
    pub fn portal_slate_rule(&self) -> Hsla {
        if self.is_dark {
            rgb(0xf2f2f2).opacity(0.16).into()
        } else {
            rgb(0x8888f6).into()
        }
    }

    /// Short drop under the selected chat pill.
    pub fn portal_slate_shadow(&self) -> Hsla {
        if self.is_dark {
            rgb(0x000000).opacity(0.45).into()
        } else {
            rgb(0x000000).opacity(0.15).into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_preset_has_visible_contrast_between_bg_and_fg() {
        for entry in PRESET_PALETTES {
            for colors in [entry.light, entry.dark] {
                let (bg, fg) = (colors[F_BACKGROUND], colors[F_FOREGROUND]);
                assert_ne!(bg, fg, "{} bg == fg", entry.name);
            }
        }
    }

    #[test]
    fn nous_light_and_dark_match_upstream_tokens() {
        let light = Theme::resolve("nous", ThemeMode::Light, true);
        assert_eq!(light.preset, "nous");
        assert_eq!(light.palette.colors[F_BACKGROUND], 0xffffff);
        assert_eq!(light.palette.colors[F_PRIMARY], 0x0053fd);
        let dark = Theme::resolve("nous", ThemeMode::Dark, false);
        assert_eq!(dark.palette.colors[F_BACKGROUND], 0x0d1117);
        assert_eq!(dark.palette.colors[F_PRIMARY], 0x4a84fe);
    }

    #[test]
    fn system_mode_follows_platform_flag() {
        assert!(Theme::resolve("nous", ThemeMode::System, true).is_dark);
        assert!(!Theme::resolve("nous", ThemeMode::System, false).is_dark);
    }
}
