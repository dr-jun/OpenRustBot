//! All 13 OpenMausBot v0.1.177 skin palettes (`F04`, `11_ui/skin-tokens.json`)
//! rendered natively in pure Rust with `iced::Color` (zero CSS/WebView).

use iced::widget::{button, container, pick_list, progress_bar, text_input};
use iced::{Background, Border, Color, Shadow, Theme, Vector};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SkinId {
    Midnight,
    Atelier,
    Foundry,
    Lagoon,
    Graphite,
    Linen,
    Dusk,
    Daylight,
    Meadow,
    Pop,
    Halloween,
    Diwali,
    Aurora,
}

impl SkinId {
    pub const ALL: [SkinId; 13] = [
        SkinId::Midnight,
        SkinId::Atelier,
        SkinId::Foundry,
        SkinId::Lagoon,
        SkinId::Graphite,
        SkinId::Linen,
        SkinId::Dusk,
        SkinId::Daylight,
        SkinId::Meadow,
        SkinId::Pop,
        SkinId::Halloween,
        SkinId::Diwali,
        SkinId::Aurora,
    ];

    pub fn slug(self) -> &'static str {
        match self {
            SkinId::Midnight => "midnight",
            SkinId::Atelier => "atelier",
            SkinId::Foundry => "foundry",
            SkinId::Lagoon => "lagoon",
            SkinId::Graphite => "graphite",
            SkinId::Linen => "linen",
            SkinId::Dusk => "dusk",
            SkinId::Daylight => "daylight",
            SkinId::Meadow => "meadow",
            SkinId::Pop => "pop",
            SkinId::Halloween => "halloween",
            SkinId::Diwali => "diwali",
            SkinId::Aurora => "aurora",
        }
    }

    pub fn from_slug(s: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|skin| skin.slug().eq_ignore_ascii_case(s.trim()))
    }

    pub fn label(self) -> &'static str {
        match self {
            SkinId::Midnight => "Midnight",
            SkinId::Atelier => "Atelier",
            SkinId::Foundry => "Foundry",
            SkinId::Lagoon => "Lagoon",
            SkinId::Graphite => "Graphite",
            SkinId::Linen => "Linen",
            SkinId::Dusk => "Dusk",
            SkinId::Daylight => "Daylight",
            SkinId::Meadow => "Meadow",
            SkinId::Pop => "Pop",
            SkinId::Halloween => "Halloween",
            SkinId::Diwali => "Diwali",
            SkinId::Aurora => "Aurora",
        }
    }

    pub fn is_dark(self) -> bool {
        matches!(
            self,
            SkinId::Midnight
                | SkinId::Foundry
                | SkinId::Graphite
                | SkinId::Dusk
                | SkinId::Halloween
                | SkinId::Diwali
                | SkinId::Aurora
        )
    }

    /// Based on `11_ui/skin-tokens.json`.
    pub fn palette(self) -> SkinPalette {
        match self {
            SkinId::Midnight => SkinPalette {
                app: hex(0x171718),
                panel: hex(0x121213),
                raised: hex(0x2A2A2C),
                raised_hover: hex(0x343436),
                card: hex(0x222223),
                inset: hex(0x1B1B1C),
                control: hex(0x252526),
                composer: hex(0x242425),
                border: hex_alpha(0xffffff, 0.07),
                ink: hex(0xF6F4EF),
                muted: hex(0xB6B4B2),
                tertiary: hex(0x929295),
                accent: hex(0xFF873F),
                accent_border: hex(0xf97316),
                accent_text: hex(0xfdba74),
                accent_ink: hex(0x29150B),
                bubble_user: hex(0xF5E7D6),
                bubble_user_ink: hex(0x291F18),
                success: hex(0x34d399),
                danger: hex(0xef4444),
                warning: hex(0xf59e0b),
                radius_md: 10.0,
                radius_lg: 16.0,
                radius_xl: 20.0,
                identity: DARK_IDENTITY,
            },
            SkinId::Atelier => SkinPalette {
                app: hex(0xf5f1eb),
                panel: hex(0xfbf8f2),
                raised: hex(0xffffff),
                raised_hover: hex(0xf2e9dc),
                card: hex(0xffffff),
                inset: hex(0xf5f1eb),
                control: hex(0xece4d6),
                composer: hex(0xffffff),
                border: hex(0xc8bda8),
                ink: hex(0x1a1a18),
                muted: hex(0x6b6559),
                tertiary: hex(0x6d685c),
                accent: hex(0xa05f25),
                accent_border: hex(0xb06a2c),
                accent_text: hex(0x96551f),
                accent_ink: hex(0xffffff),
                bubble_user: hex(0xf2e9dc),
                bubble_user_ink: hex(0x1a1a18),
                success: hex(0x3f6b47),
                danger: hex(0xa33a32),
                warning: hex(0x7a5f31),
                radius_md: 6.0,
                radius_lg: 6.0,
                radius_xl: 10.0,
                identity: LIGHT_IDENTITY,
            },
            SkinId::Foundry => SkinPalette {
                app: hex(0x100e0b),
                panel: hex(0x171410),
                raised: hex(0x262019),
                raised_hover: hex(0x322b21),
                card: hex(0x1e1a14),
                inset: hex(0x0b0a08),
                control: hex(0x262019),
                composer: hex(0x262019),
                border: hex(0x3d3529),
                ink: hex(0xf4efe4),
                muted: hex(0xb0a696),
                tertiary: hex(0x9c9384),
                accent: hex(0xd99a3e),
                accent_border: hex(0xe8b25e),
                accent_text: hex(0xe0a44c),
                accent_ink: hex(0x1c150c),
                bubble_user: hex(0x2a2318),
                bubble_user_ink: hex(0xf4efe4),
                success: hex(0x57b078),
                danger: hex(0xe0685e),
                warning: hex(0xdfa441),
                radius_md: 6.0,
                radius_lg: 4.0,
                radius_xl: 8.0,
                identity: DARK_IDENTITY,
            },
            SkinId::Lagoon => SkinPalette {
                app: hex(0xdfeceb),
                panel: hex(0xecf4f3),
                raised: hex(0xffffff),
                raised_hover: hex(0xcfe4e1),
                card: hex(0xffffff),
                inset: hex(0xd5e8e5),
                control: hex(0xc3dcd9),
                composer: hex(0xffffff),
                border: hex(0xaebfbd),
                ink: hex(0x14201f),
                muted: hex(0x4d5c5b),
                tertiary: hex(0x566564),
                accent: hex(0x11736d),
                accent_border: hex(0x14807a),
                accent_text: hex(0x0d5f5a),
                accent_ink: hex(0xffffff),
                bubble_user: hex(0xcfe4e1),
                bubble_user_ink: hex(0x14201f),
                success: hex(0x2f6b4f),
                danger: hex(0xa8382f),
                warning: hex(0x7a5a2a),
                radius_md: 6.0,
                radius_lg: 8.0,
                radius_xl: 14.0,
                identity: LIGHT_IDENTITY,
            },
            SkinId::Graphite => SkinPalette {
                app: hex(0x111214),
                panel: hex(0x181a1d),
                raised: hex(0x2a2d32),
                raised_hover: hex(0x353941),
                card: hex(0x22252a),
                inset: hex(0x0d0e10),
                control: hex(0x2a2d32),
                composer: hex(0x2a2d32),
                border: hex(0x3b4048),
                ink: hex(0xf2f4f7),
                muted: hex(0xb3b8c2),
                tertiary: hex(0x9fa4ad),
                accent: hex(0x4f75a2),
                accent_border: hex(0x698fbb),
                accent_text: hex(0x8fb4df),
                accent_ink: hex(0xffffff),
                bubble_user: hex(0x30343a),
                bubble_user_ink: hex(0xf2f4f7),
                success: hex(0x63b58a),
                danger: hex(0xdd6b73),
                warning: hex(0xd3a150),
                radius_md: 6.0,
                radius_lg: 6.0,
                radius_xl: 10.0,
                identity: DARK_IDENTITY,
            },
            SkinId::Linen => SkinPalette {
                app: hex(0xeceff3),
                panel: hex(0xf5f6f8),
                raised: hex(0xffffff),
                raised_hover: hex(0xe1e6ed),
                card: hex(0xffffff),
                inset: hex(0xe6e9ee),
                control: hex(0xd3d9e1),
                composer: hex(0xffffff),
                border: hex(0xb4bbc5),
                ink: hex(0x1d2229),
                muted: hex(0x59616c),
                tertiary: hex(0x5f6671),
                accent: hex(0x355f8a),
                accent_border: hex(0x4978a6),
                accent_text: hex(0x2c5680),
                accent_ink: hex(0xffffff),
                bubble_user: hex(0xe1e6ed),
                bubble_user_ink: hex(0x1d2229),
                success: hex(0x2f704f),
                danger: hex(0xa83d48),
                warning: hex(0x765b2b),
                radius_md: 6.0,
                radius_lg: 8.0,
                radius_xl: 12.0,
                identity: LIGHT_IDENTITY,
            },
            SkinId::Dusk => SkinPalette {
                app: hex(0x121014),
                panel: hex(0x19161c),
                raised: hex(0x2b2630),
                raised_hover: hex(0x37303d),
                card: hex(0x231f27),
                inset: hex(0x0d0b0f),
                control: hex(0x2b2630),
                composer: hex(0x2b2630),
                border: hex(0x403847),
                ink: hex(0xf4eff6),
                muted: hex(0xb9afbd),
                tertiary: hex(0xa199a5),
                accent: hex(0x765683),
                accent_border: hex(0x9670a3),
                accent_text: hex(0xc49bd2),
                accent_ink: hex(0xffffff),
                bubble_user: hex(0x332b38),
                bubble_user_ink: hex(0xf4eff6),
                success: hex(0x6fad83),
                danger: hex(0xdb727a),
                warning: hex(0xd0a35d),
                radius_md: 6.0,
                radius_lg: 8.0,
                radius_xl: 12.0,
                identity: DARK_IDENTITY,
            },
            SkinId::Daylight => SkinPalette {
                app: hex(0xfcfcfc),
                panel: hex(0xf5f5f5),
                raised: hex(0xe4e4e4),
                raised_hover: hex(0xd8d8d8),
                card: hex(0xefefef),
                inset: hex(0xe9e9e9),
                control: hex(0xe3e3e3),
                composer: hex(0xffffff),
                border: hex_alpha(0x1c1c1c, 0.24),
                ink: hex(0x1c1c1c),
                muted: hex_alpha(0x1c1c1c, 0.68),
                tertiary: hex_alpha(0x1c1c1c, 0.65),
                accent: hex(0x126fd4),
                accent_border: hex(0x1680f3),
                accent_text: hex(0x0b69cc),
                accent_ink: hex(0xffffff),
                bubble_user: hex(0x1c1c1c),
                bubble_user_ink: hex(0xfcfcfc),
                success: hex(0x007a44),
                danger: hex(0xcd2834),
                warning: hex(0x9c5b00),
                radius_md: 6.0,
                radius_lg: 8.0,
                radius_xl: 12.0,
                identity: LIGHT_IDENTITY,
            },
            SkinId::Meadow => SkinPalette {
                app: hex(0xffffff),
                panel: hex(0xf6f8f6),
                raised: hex(0xe9eeea),
                raised_hover: hex(0xd6efdf),
                card: hex(0xf1f5f2),
                inset: hex(0xe7ece8),
                control: hex(0xdce3de),
                composer: hex(0xffffff),
                border: hex(0xc9d3cc),
                ink: hex(0x0f1a13),
                muted: hex(0x3e4a42),
                tertiary: hex(0x4f5c54),
                accent: hex(0x1a7a48),
                accent_border: hex(0x1f8a52),
                accent_text: hex(0x176b3f),
                accent_ink: hex(0xffffff),
                bubble_user: hex(0xe1e9e3),
                bubble_user_ink: hex(0x0f1a13),
                success: hex(0x1a7a48),
                danger: hex(0xc02b3a),
                warning: hex(0x8a5a00),
                radius_md: 6.0,
                radius_lg: 10.0,
                radius_xl: 16.0,
                identity: LIGHT_IDENTITY,
            },
            SkinId::Pop => SkinPalette {
                app: hex(0xfdf5ea),
                panel: hex(0xf6ebdb),
                raised: hex(0xefe3d1),
                raised_hover: hex(0xe4d4bc),
                card: hex(0xffffff),
                inset: hex(0xf2e8d7),
                control: hex(0xece0cc),
                composer: hex(0xffffff),
                border: hex(0x1b1613),
                ink: hex(0x1b1613),
                muted: hex(0x3a322d),
                tertiary: hex(0x5f5650),
                accent: hex(0x7f52f0),
                accent_border: hex(0x8b5cf6),
                accent_text: hex(0x6d28d9),
                accent_ink: hex(0xffffff),
                bubble_user: hex(0x1b1613),
                bubble_user_ink: hex(0xffffff),
                success: hex(0x1f7a4d),
                danger: hex(0xd93a2b),
                warning: hex(0x8a5a00),
                radius_md: 6.0,
                radius_lg: 12.0,
                radius_xl: 18.0,
                identity: LIGHT_IDENTITY,
            },
            SkinId::Halloween => SkinPalette {
                app: hex(0x110d16),
                panel: hex(0x17121e),
                raised: hex(0x262030),
                raised_hover: hex(0x2e2539),
                card: hex(0x201a29),
                inset: hex(0x1b1622),
                control: hex(0x262030),
                composer: hex(0x1d1725),
                border: hex(0x3b3048),
                ink: hex(0xf8efe2),
                muted: hex(0xc2b3cc),
                tertiary: hex(0xa898b4),
                accent: hex(0xff7f1f),
                accent_border: hex(0xff8f3a),
                accent_text: hex(0xffa060),
                accent_ink: hex(0x1d0e02),
                bubble_user: hex(0x3d2818),
                bubble_user_ink: hex(0xfff1e2),
                success: hex(0x7cc48f),
                danger: hex(0xf0727c),
                warning: hex(0xf2b45a),
                radius_md: 6.0,
                radius_lg: 8.0,
                radius_xl: 12.0,
                identity: DARK_IDENTITY,
            },
            SkinId::Diwali => SkinPalette {
                app: hex(0x100d1f),
                panel: hex(0x161229),
                raised: hex(0x282142),
                raised_hover: hex(0x30284d),
                card: hex(0x1f1936),
                inset: hex(0x1a1530),
                control: hex(0x282142),
                composer: hex(0x1c1732),
                border: hex(0x392f5a),
                ink: hex(0xfff3e0),
                muted: hex(0xcdbfdc),
                tertiary: hex(0xab9dc0),
                accent: hex(0xffb22e),
                accent_border: hex(0xffc04f),
                accent_text: hex(0xffc861),
                accent_ink: hex(0x231402),
                bubble_user: hex(0x43301a),
                bubble_user_ink: hex(0xfff3e0),
                success: hex(0x7cc48f),
                danger: hex(0xf0727c),
                warning: hex(0xf2b45a),
                radius_md: 6.0,
                radius_lg: 8.0,
                radius_xl: 12.0,
                identity: DARK_IDENTITY,
            },
            SkinId::Aurora => SkinPalette {
                app: hex(0x0b0c0b),
                panel: hex(0x131413),
                raised: hex(0x1d1f1d),
                raised_hover: hex(0x272a27),
                card: hex(0x1a1c1a),
                inset: hex(0x151715),
                control: hex(0x242724),
                composer: hex(0x161816),
                border: hex(0x343834),
                ink: hex(0xf2f5f2),
                muted: hex_alpha(0xf2f5f2, 0.66),
                tertiary: hex_alpha(0xf2f5f2, 0.56),
                accent: hex(0x3ccf73),
                accent_border: hex(0x5ad98a),
                accent_text: hex(0x6ee69a),
                accent_ink: hex(0x04170b),
                bubble_user: hex(0x18432c),
                bubble_user_ink: hex(0xecfff2),
                success: hex(0x4ade80),
                danger: hex(0xff5f6d),
                warning: hex(0xf5a524),
                radius_md: 6.0,
                radius_lg: 8.0,
                radius_xl: 12.0,
                identity: DARK_IDENTITY,
            },
        }
    }

    pub fn iced_theme(self) -> Theme {
        let p = self.palette();
        Theme::custom(
            self.label().to_string(),
            iced::theme::Palette {
                background: p.app,
                text: p.ink,
                primary: p.accent,
                success: p.success,
                warning: p.warning,
                danger: p.danger,
            },
        )
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SkinPalette {
    pub app: Color,
    pub panel: Color,
    pub raised: Color,
    pub raised_hover: Color,
    pub card: Color,
    pub inset: Color,
    pub control: Color,
    pub composer: Color,
    pub border: Color,
    pub ink: Color,
    pub muted: Color,
    pub tertiary: Color,
    pub accent: Color,
    pub accent_border: Color,
    pub accent_text: Color,
    pub accent_ink: Color,
    pub bubble_user: Color,
    pub bubble_user_ink: Color,
    pub success: Color,
    pub danger: Color,
    pub warning: Color,
    pub radius_md: f32,
    pub radius_lg: f32,
    pub radius_xl: f32,
    pub identity: [Color; 12],
}

impl SkinPalette {
    pub fn series_color(&self, idx: usize) -> Color {
        self.identity[idx % self.identity.len()]
    }

    pub fn card_style(self) -> impl Fn(&Theme) -> container::Style {
        move |_| container::Style {
            background: Some(Background::Color(self.card)),
            border: Border {
                color: self.border,
                width: 1.0,
                radius: self.radius_lg.into(),
            },
            shadow: Shadow {
                color: Color::from_rgba(0.0, 0.0, 0.0, 0.13),
                offset: Vector::new(0.0, 3.0),
                blur_radius: 16.0,
            },
            ..Default::default()
        }
    }

    pub fn inset_style(self) -> impl Fn(&Theme) -> container::Style {
        move |_| container::Style {
            background: Some(Background::Color(self.inset)),
            border: Border {
                color: self.border,
                width: 1.0,
                radius: self.radius_md.into(),
            },
            ..Default::default()
        }
    }

    pub fn panel_style(self) -> impl Fn(&Theme) -> container::Style {
        move |_| container::Style {
            background: Some(Background::Color(self.panel)),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: 0.0.into(),
            },
            ..Default::default()
        }
    }

    pub fn composer_dock_style(self) -> impl Fn(&Theme) -> container::Style {
        move |_| container::Style {
            background: Some(Background::Color(self.composer)),
            border: Border {
                color: Color {
                    a: (self.border.a * 1.9).min(0.18),
                    ..self.ink
                },
                width: 1.0,
                radius: 18.0.into(),
            },
            shadow: Shadow {
                color: Color::from_rgba(0.0, 0.0, 0.0, 0.22),
                offset: Vector::new(0.0, 6.0),
                blur_radius: 24.0,
            },
            ..Default::default()
        }
    }

    pub fn floating_pill_style(self) -> impl Fn(&Theme) -> container::Style {
        move |_| container::Style {
            background: Some(Background::Color(self.inset)),
            border: Border {
                color: self.border,
                width: 1.0,
                radius: self.radius_xl.into(),
            },
            ..Default::default()
        }
    }

    pub fn bot_bubble_style(self) -> impl Fn(&Theme) -> container::Style {
        move |_| container::Style {
            background: Some(Background::Color(self.card)),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: iced::border::radius(16).top_left(5),
            },
            ..Default::default()
        }
    }

    pub fn rail_style(self) -> impl Fn(&Theme) -> container::Style {
        move |_| container::Style {
            background: Some(Background::Color(Color {
                r: (self.panel.r * 0.85).max(0.0),
                g: (self.panel.g * 0.85).max(0.0),
                b: (self.panel.b * 0.85).max(0.0),
                a: 1.0,
            })),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: 0.0.into(),
            },
            ..Default::default()
        }
    }

    pub fn divider_style(self) -> impl Fn(&Theme) -> container::Style {
        move |_| container::Style {
            background: Some(Background::Color(self.border)),
            ..Default::default()
        }
    }

    pub fn rail_button_style(
        self,
        active: bool,
    ) -> impl Fn(&Theme, button::Status) -> button::Style {
        move |_, status| {
            let bg = if active {
                Color {
                    a: 0.14,
                    ..self.accent
                }
            } else {
                match status {
                    button::Status::Hovered | button::Status::Pressed => Color {
                        a: 0.55,
                        ..Color {
                            a: 0.14,
                            ..self.accent
                        }
                    },
                    _ => Color::TRANSPARENT,
                }
            };
            button::Style {
                background: Some(Background::Color(bg)),
                text_color: if active { self.ink } else { self.tertiary },
                border: Border {
                    color: Color::TRANSPARENT,
                    width: 0.0,
                    radius: 10.0.into(),
                },
                ..Default::default()
            }
        }
    }

    pub fn pinned_bot_style(
        self,
        active: bool,
    ) -> impl Fn(&Theme, button::Status) -> button::Style {
        move |_, status| {
            let bg = if active {
                Color {
                    a: 0.085,
                    ..self.accent_border
                }
            } else {
                match status {
                    button::Status::Hovered | button::Status::Pressed => Color {
                        a: 0.55,
                        ..Color {
                            a: 0.085,
                            ..self.accent_border
                        }
                    },
                    _ => Color::TRANSPARENT,
                }
            };
            button::Style {
                background: Some(Background::Color(bg)),
                text_color: if active { self.ink } else { self.muted },
                border: Border {
                    color: Color {
                        a: 0.24,
                        ..self.accent_border
                    },
                    width: if active { 1.0 } else { 0.0 },
                    radius: 14.0.into(),
                },
                ..Default::default()
            }
        }
    }

    pub fn circle_icon_button_style(self) -> impl Fn(&Theme, button::Status) -> button::Style {
        move |_, status| {
            let bg = match status {
                button::Status::Hovered | button::Status::Pressed => self.raised_hover,
                _ => self.raised,
            };
            button::Style {
                background: Some(Background::Color(bg)),
                text_color: self.muted,
                border: Border {
                    color: self.border,
                    width: 1.0,
                    radius: self.radius_xl.into(),
                },
                ..Default::default()
            }
        }
    }

    pub fn user_bubble_style(self) -> impl Fn(&Theme) -> container::Style {
        move |_| container::Style {
            background: Some(Background::Color(self.bubble_user)),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: iced::border::radius(16).bottom_right(5),
            },
            ..Default::default()
        }
    }

    pub fn badge_style(self, fill: Color) -> impl Fn(&Theme) -> container::Style {
        move |_| container::Style {
            background: Some(Background::Color(Color { a: 0.14, ..fill })),
            border: Border {
                color: Color { a: 0.32, ..fill },
                width: 1.0,
                radius: self.radius_xl.into(),
            },
            ..Default::default()
        }
    }

    #[allow(dead_code)]
    pub fn avatar_style(self, fill: Color) -> impl Fn(&Theme) -> container::Style {
        move |_| container::Style {
            background: Some(Background::Color(Color { a: 0.20, ..fill })),
            border: Border {
                color: Color { a: 0.48, ..fill },
                width: 1.0,
                radius: self.radius_xl.into(),
            },
            ..Default::default()
        }
    }

    #[allow(dead_code)]
    pub fn nav_button_style(
        self,
        active: bool,
    ) -> impl Fn(&Theme, button::Status) -> button::Style {
        move |_, status| {
            let bg = if active {
                self.raised
            } else {
                match status {
                    button::Status::Hovered | button::Status::Pressed => Color {
                        a: 0.55,
                        ..self.raised
                    },
                    _ => Color::TRANSPARENT,
                }
            };
            button::Style {
                background: Some(Background::Color(bg)),
                text_color: if active { self.ink } else { self.muted },
                border: Border {
                    color: if active {
                        self.border
                    } else {
                        Color::TRANSPARENT
                    },
                    width: if active { 1.0 } else { 0.0 },
                    radius: self.radius_md.into(),
                },
                ..Default::default()
            }
        }
    }

    pub fn pill_button_style(
        self,
        active: bool,
    ) -> impl Fn(&Theme, button::Status) -> button::Style {
        move |_, status| {
            let bg = if active {
                self.raised_hover
            } else {
                match status {
                    button::Status::Hovered | button::Status::Pressed => Color {
                        a: 0.5,
                        ..self.raised_hover
                    },
                    _ => Color::TRANSPARENT,
                }
            };
            button::Style {
                background: Some(Background::Color(bg)),
                text_color: if active { self.ink } else { self.muted },
                border: Border {
                    color: if active {
                        self.border
                    } else {
                        Color::TRANSPARENT
                    },
                    width: if active { 1.0 } else { 0.0 },
                    radius: self.radius_xl.into(),
                },
                ..Default::default()
            }
        }
    }

    pub fn skin_card_style(self, active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
        move |_, status| {
            let bg = match status {
                button::Status::Hovered | button::Status::Pressed => self.raised,
                _ => self.card,
            };
            button::Style {
                background: Some(Background::Color(bg)),
                text_color: self.ink,
                border: Border {
                    color: if active {
                        self.accent_border
                    } else {
                        self.border
                    },
                    width: if active { 1.5 } else { 1.0 },
                    radius: self.radius_lg.into(),
                },
                ..Default::default()
            }
        }
    }

    pub fn primary_button_style(self) -> impl Fn(&Theme, button::Status) -> button::Style {
        move |_, status| {
            let bg = match status {
                button::Status::Hovered => self.accent_border,
                button::Status::Disabled => self.control,
                _ => self.accent,
            };
            button::Style {
                background: Some(Background::Color(bg)),
                text_color: self.accent_ink,
                border: Border {
                    color: Color::TRANSPARENT,
                    width: 0.0,
                    radius: 12.0.into(),
                },
                ..Default::default()
            }
        }
    }

    pub fn subtle_button_style(self) -> impl Fn(&Theme, button::Status) -> button::Style {
        move |_, status| {
            let bg = match status {
                button::Status::Hovered | button::Status::Pressed => self.raised_hover,
                _ => self.control,
            };
            button::Style {
                background: Some(Background::Color(bg)),
                text_color: self.ink,
                border: Border {
                    color: self.border,
                    width: 1.0,
                    radius: self.radius_md.into(),
                },
                ..Default::default()
            }
        }
    }

    pub fn ghost_button_style(self) -> impl Fn(&Theme, button::Status) -> button::Style {
        move |_, status| {
            let bg = match status {
                button::Status::Hovered | button::Status::Pressed => self.raised,
                _ => Color::TRANSPARENT,
            };
            button::Style {
                background: Some(Background::Color(bg)),
                text_color: self.muted,
                border: Border {
                    color: Color::TRANSPARENT,
                    width: 0.0,
                    radius: self.radius_md.into(),
                },
                ..Default::default()
            }
        }
    }

    pub fn danger_button_style(self) -> impl Fn(&Theme, button::Status) -> button::Style {
        move |_, status| {
            let bg_alpha = match status {
                button::Status::Hovered => 0.24,
                _ => 0.13,
            };
            button::Style {
                background: Some(Background::Color(Color {
                    a: bg_alpha,
                    ..self.danger
                })),
                text_color: Color::from_rgb(0.99, 0.65, 0.65),
                border: Border {
                    color: Color {
                        a: 0.28,
                        ..self.danger
                    },
                    width: 1.0,
                    radius: self.radius_md.into(),
                },
                ..Default::default()
            }
        }
    }

    pub fn input_style(self) -> impl Fn(&Theme, text_input::Status) -> text_input::Style {
        move |_, status| {
            let focused = matches!(status, text_input::Status::Focused { .. });
            text_input::Style {
                background: Background::Color(self.inset),
                border: Border {
                    color: if focused {
                        Color {
                            a: 0.55,
                            ..self.accent_border
                        }
                    } else {
                        self.border
                    },
                    width: 1.0,
                    radius: self.radius_md.into(),
                },
                icon: self.tertiary,
                placeholder: self.tertiary,
                value: self.ink,
                selection: Color {
                    a: 0.30,
                    ..self.accent
                },
            }
        }
    }

    pub fn editor_style(
        self,
    ) -> impl Fn(&Theme, iced::widget::text_editor::Status) -> iced::widget::text_editor::Style
    {
        move |theme, status| {
            let mut style = iced::widget::text_editor::default(theme, status);
            style.background = Background::Color(self.inset);
            style.border = Border {
                color: self.border,
                width: 1.,
                radius: self.radius_md.into(),
            };
            style.value = self.ink;
            style
        }
    }

    pub fn borderless_input_style(
        self,
    ) -> impl Fn(&Theme, text_input::Status) -> text_input::Style {
        move |_, _| text_input::Style {
            background: Background::Color(Color::TRANSPARENT),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: 0.0.into(),
            },
            icon: self.tertiary,
            placeholder: self.tertiary,
            value: self.ink,
            selection: Color {
                a: 0.30,
                ..self.accent
            },
        }
    }

    pub fn pick_list_style(self) -> impl Fn(&Theme, pick_list::Status) -> pick_list::Style {
        move |_, status| {
            let active = matches!(
                status,
                pick_list::Status::Hovered | pick_list::Status::Opened { .. }
            );
            pick_list::Style {
                text_color: self.ink,
                placeholder_color: self.muted,
                handle_color: self.muted,
                background: Background::Color(if active { self.raised } else { self.control }),
                border: Border {
                    color: self.border,
                    width: 1.0,
                    radius: self.radius_md.into(),
                },
            }
        }
    }

    pub fn progress_style(self) -> impl Fn(&Theme) -> progress_bar::Style {
        move |_| progress_bar::Style {
            background: Background::Color(self.raised),
            bar: Background::Color(self.accent_border),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: self.radius_xl.into(),
            },
        }
    }
}

const DARK_IDENTITY: [Color; 12] = [
    hex(0xf97316),
    hex(0x60a5fa),
    hex(0x34d399),
    hex(0xa78bfa),
    hex(0xf472b6),
    hex(0x38bdf8),
    hex(0xfbbf24),
    hex(0x2dd4bf),
    hex(0xfb7185),
    hex(0x818cf8),
    hex(0x94a3b8),
    hex(0xcbd5e1),
];

const LIGHT_IDENTITY: [Color; 12] = [
    hex(0x00864c),
    hex(0x2271e3),
    hex(0xd63a42),
    hex(0xb35e15),
    hex(0x8057C8),
    hex(0x0b7f99),
    hex(0xd2357a),
    hex(0x91701b),
    hex(0x018375),
    hex(0xd83920),
    hex(0x6e7580),
    hex(0x697688),
];

const fn hex(rgb: u32) -> Color {
    Color::from_rgb(
        ((rgb >> 16) & 0xFF) as f32 / 255.0,
        ((rgb >> 8) & 0xFF) as f32 / 255.0,
        (rgb & 0xFF) as f32 / 255.0,
    )
}

const fn hex_alpha(rgb: u32, a: f32) -> Color {
    Color::from_rgba(
        ((rgb >> 16) & 0xFF) as f32 / 255.0,
        ((rgb >> 8) & 0xFF) as f32 / 255.0,
        (rgb & 0xFF) as f32 / 255.0,
        a,
    )
}
