//! 四套颜色主题（云雾白、暖砂杏、深海蓝、薄荷夜），全部色值照确认过的界面草稿。
//! 两套深色里终端 0 号黑特意留得很深：htop、mc 这类软件拿它当彩色底上的字，调亮了反而看不清。
//! 所以 0 号字直接落在终端默认底色上时，在 term_view 里改用 8 号来画。

use crate::i18n;
use gpui::{App, Global, WindowAppearance};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU8, Ordering};

/// 主按钮、危险按钮和彩色小方块里的白字/白图标，四套主题都一样。
pub const ON_PRIMARY: u32 = 0xffffff;
pub const CHIP_BLUE: (u32, u32) = (0x5c9bff, 0x2a62ea);
pub const CHIP_GREEN: (u32, u32) = (0x25c98c, 0x0a9a63);
pub const CHIP_FOLDER: (u32, u32) = (0x4f94ff, 0x1c55f0);
pub const CHIP_PURPLE: (u32, u32) = (0xa877ff, 0x7440e6);
pub const CHIP_ORANGE: (u32, u32) = (0xffb155, 0xf0831c);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeId {
    #[default]
    Cloud,
    Sand,
    Deepsea,
    Mint,
}

impl ThemeId {
    pub const LIGHT: [Self; 2] = [Self::Cloud, Self::Sand];
    pub const DARK: [Self; 2] = [Self::Deepsea, Self::Mint];
    pub const ALL: [Self; 4] = [Self::Cloud, Self::Sand, Self::Deepsea, Self::Mint];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Cloud => "cloud",
            Self::Sand => "sand",
            Self::Deepsea => "deepsea",
            Self::Mint => "mint",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Cloud => i18n::tr("云雾白", "Cloud"),
            Self::Sand => i18n::tr("暖砂杏", "Sand"),
            Self::Deepsea => i18n::tr("深海蓝", "Deepsea"),
            Self::Mint => i18n::tr("薄荷夜", "Mint"),
        }
    }

    pub const fn is_dark(self) -> bool {
        matches!(self, Self::Deepsea | Self::Mint)
    }

    pub const fn palette(self) -> &'static Palette {
        match self {
            Self::Cloud => &CLOUD,
            Self::Sand => &SAND,
            Self::Deepsea => &DEEPSEA,
            Self::Mint => &MINT,
        }
    }

    const fn index(self) -> u8 {
        match self {
            Self::Cloud => 0,
            Self::Sand => 1,
            Self::Deepsea => 2,
            Self::Mint => 3,
        }
    }

    const fn from_index(index: u8) -> Self {
        match index {
            1 => Self::Sand,
            2 => Self::Deepsea,
            3 => Self::Mint,
            _ => Self::Cloud,
        }
    }
}

/// 界面线程用的当前主题。
#[derive(Clone, Copy, Default)]
pub struct ActiveTheme(pub ThemeId);

impl Global for ActiveTheme {}

/// 后台 SSH 线程回应终端颜色查询（OSC 10/11/12）时用，免得加锁。
static LIVE: AtomicU8 = AtomicU8::new(0);

pub fn set_live(id: ThemeId) {
    LIVE.store(id.index(), Ordering::Relaxed);
}

pub fn live() -> &'static Palette {
    ThemeId::from_index(LIVE.load(Ordering::Relaxed)).palette()
}

pub fn current_id(cx: &App) -> ThemeId {
    cx.try_global::<ActiveTheme>().map_or(ThemeId::Cloud, |theme| theme.0)
}

pub fn current(cx: &App) -> &'static Palette {
    current_id(cx).palette()
}

pub fn is_system_dark(appearance: WindowAppearance) -> bool {
    matches!(appearance, WindowAppearance::Dark | WindowAppearance::VibrantDark)
}

pub struct Palette {
    pub is_dark: bool,
    // 底色
    pub page: u32,
    pub side: u32,
    pub side_end: u32,
    pub card: u32,
    pub card_line: u32,
    pub tile: u32,
    pub tile_line: u32,
    pub row_alt: u32,
    pub active: u32,
    pub active_hover: u32,
    pub badge: u32,
    pub line: u32,
    pub control: u32,
    pub control_line: u32,
    pub field: u32,
    pub field_line: u32,
    pub pop: u32,
    pub pop_line: u32,
    // 文字
    pub text: u32,
    pub text_2: u32,
    pub text_3: u32,
    pub text_off: u32,
    pub banner_title: u32,
    // 主色
    pub primary: u32,
    pub primary_a: u32,
    pub primary_b: u32,
    // 状态
    pub ok: u32,
    pub ok_text: u32,
    pub ok_soft: u32,
    pub warn: u32,
    pub warn_text: u32,
    pub warn_soft: u32,
    pub danger: u32,
    pub danger_text: u32,
    pub danger_soft: u32,
    pub danger_fill: u32,
    pub idle: u32,
    pub empty_icon: u32,
    // 首页概览图标底色与前景色
    pub tint_blue: (u32, u32),
    pub tint_green: (u32, u32),
    pub tint_purple: (u32, u32),
    pub tint_orange: (u32, u32),
    // 横幅
    pub banner_a: u32,
    pub banner_b: u32,
    pub banner_art: f32,
    // 监控曲线
    pub chart_cpu: u32,
    pub chart_mem: u32,
    pub chart_rx: u32,
    pub chart_tx: u32,
    pub chart_grid: u32,
    pub chart_track: u32,
    // 遮罩和影子（RGBA）
    pub overlay: u32,
    pub shadow_card: u32,
    pub shadow_tab: u32,
    pub shadow_primary: u32,
    pub shadow_menu: u32,
    pub shadow_dialog: u32,
    // 终端
    pub term_bg: u32,
    pub term_fg: u32,
    pub term_cursor: u32,
    pub term_cursor_text: u32,
    pub term_select: u32,
    pub term_find: u32,
    pub term_find_on: u32,
    pub term_find_text: u32,
    pub term_ansi: [u32; 16],
}

pub const CLOUD: Palette = Palette {
    is_dark: false,
    page: 0xf7f9ff,
    side: 0xf9fbff,
    side_end: 0xf3f7ff,
    card: 0xffffff,
    card_line: 0xe9eff9,
    tile: 0xf2f6ff,
    tile_line: 0xe6edfa,
    row_alt: 0xf6f9ff,
    active: 0xe4eeff,
    active_hover: 0xd3e3ff,
    badge: 0xedf2fb,
    line: 0xdfe7f5,
    control: 0xffffff,
    control_line: 0xd9e3f3,
    field: 0xf1f5fd,
    field_line: 0xdbe5f5,
    pop: 0xffffff,
    pop_line: 0xdfe7f5,
    text: 0x1b2540,
    text_2: 0x4a5a7a,
    text_3: 0x5a6882,
    text_off: 0x8592a8,
    banner_title: 0x10204a,
    primary: 0x1858e4,
    primary_a: 0x2b6df2,
    primary_b: 0x1c55f0,
    ok: 0x12a873,
    ok_text: 0x107b57,
    ok_soft: 0xdff6ec,
    warn: 0xe0a020,
    warn_text: 0x8a5b00,
    warn_soft: 0xfdf1d6,
    danger: 0xc92a42,
    danger_text: 0xc92a42,
    danger_soft: 0xfdecef,
    danger_fill: 0xc92a42,
    idle: 0xa9b4c8,
    empty_icon: 0xa9bfe6,
    tint_blue: (0xdfeaff, 0x1858e4),
    tint_green: (0xd9f5ea, 0x0d8a5d),
    tint_purple: (0xece3ff, 0x7440e6),
    tint_orange: (0xffecd6, 0xc96a10),
    banner_a: 0xe9f2ff,
    banner_b: 0xc5d9ff,
    banner_art: 1.0,
    chart_cpu: 0x2f74f6,
    chart_mem: 0x12a873,
    chart_rx: 0x7a54ea,
    chart_tx: 0xd9760b,
    chart_grid: 0xe8eef8,
    chart_track: 0xdfeaff,
    overlay: 0x3a4a6a66,
    shadow_card: 0x2b51960d,
    shadow_tab: 0x2b519614,
    shadow_primary: 0x1c55f040,
    shadow_menu: 0x2b519633,
    shadow_dialog: 0x14274d47,
    term_bg: 0xffffff,
    term_fg: 0x1f2a44,
    term_cursor: 0x1f5bff,
    term_cursor_text: 0xffffff,
    term_select: 0xcfe0ff,
    term_find: 0xffe9a8,
    term_find_on: 0xffb938,
    term_find_text: 0x1f2a44,
    term_ansi: [
        0x24324a, 0xb4233f, 0x0f7a55, 0x96600a, 0x1f56cc, 0x7b35ac, 0x0a7283, 0x64748b,
        0x55637a, 0xd0304f, 0x12845d, 0xa16710, 0x2f6bf0, 0x9147c8, 0x0c7f91, 0x8592a6,
    ],
};

pub const DEEPSEA: Palette = Palette {
    is_dark: true,
    page: 0x0e2036,
    side: 0x0e223a,
    side_end: 0x0d1e33,
    card: 0x162b46,
    card_line: 0x203955,
    tile: 0x112d45,
    tile_line: 0x21425f,
    row_alt: 0x1a314e,
    active: 0x113d5c,
    active_hover: 0x164668,
    badge: 0x1c3550,
    line: 0x213a56,
    control: 0x12263f,
    control_line: 0x2f4a69,
    field: 0x0a1b2d,
    field_line: 0x233d5a,
    pop: 0x1b3351,
    pop_line: 0x2f4a69,
    text: 0xe9f1fc,
    text_2: 0xb9c7da,
    text_3: 0x93a7c0,
    text_off: 0x6d829c,
    banner_title: 0xf6faff,
    primary: 0x7ab5ff,
    primary_a: 0x2b6df2,
    primary_b: 0x1c55f0,
    ok: 0x34c98f,
    ok_text: 0x5cd9a8,
    ok_soft: 0x123f42,
    warn: 0xe8b04a,
    warn_text: 0xf0c063,
    warn_soft: 0x3a3527,
    danger: 0xff7285,
    danger_text: 0xff8d9c,
    danger_soft: 0x42263a,
    danger_fill: 0xcc3148,
    idle: 0x5f7690,
    empty_icon: 0x4f7299,
    tint_blue: (0x163e6b, 0x7ab5ff),
    tint_green: (0x124443, 0x4fd3a0),
    tint_purple: (0x33336b, 0xb79bff),
    tint_orange: (0x463728, 0xffb566),
    banner_a: 0x11263f,
    banner_b: 0x3a5a8c,
    banner_art: 0.88,
    chart_cpu: 0x4f97f5,
    chart_mem: 0x22a878,
    chart_rx: 0x9a7bf2,
    chart_tx: 0xd9822b,
    chart_grid: 0x223b58,
    chart_track: 0x1d3f63,
    overlay: 0x050d1899,
    shadow_card: 0x00000026,
    shadow_tab: 0x00000033,
    shadow_primary: 0x0a2a8066,
    shadow_menu: 0x00000066,
    shadow_dialog: 0x00000080,
    term_bg: 0x0a1a2c,
    term_fg: 0xdbe7f6,
    term_cursor: 0x5aa9ff,
    term_cursor_text: 0x0a1a2c,
    term_select: 0x1f4a73,
    term_find: 0x5b4a1c,
    term_find_on: 0xffc24d,
    term_find_text: 0x0a1a2c,
    term_ansi: [
        0x21374f, 0xff7d8c, 0x5fd6a2, 0xf0c063, 0x6fb1ff, 0xc79bff, 0x56cfe0, 0xb9c7da,
        0x8297b1, 0xff9aa6, 0x86e6bd, 0xffd588, 0x97c7ff, 0xdabaff, 0x86e2ee, 0xf4f8ff,
    ],
};

pub const MINT: Palette = Palette {
    is_dark: true,
    page: 0x161a23,
    side: 0x171b25,
    side_end: 0x151922,
    card: 0x1f2531,
    card_line: 0x2a3140,
    tile: 0x19282d,
    tile_line: 0x273b3f,
    row_alt: 0x232a37,
    active: 0x183732,
    active_hover: 0x204a42,
    badge: 0x2a313f,
    line: 0x2a3140,
    control: 0x1a1f2a,
    control_line: 0x394252,
    field: 0x11151e,
    field_line: 0x2b3240,
    pop: 0x262d3b,
    pop_line: 0x394252,
    text: 0xeef1f7,
    text_2: 0xbdc4d1,
    text_3: 0x97a0b0,
    text_off: 0x717a8a,
    banner_title: 0xf8fafc,
    primary: 0x7fbcf7,
    primary_a: 0x2b6df2,
    primary_b: 0x1c55f0,
    ok: 0x35cf95,
    ok_text: 0x62dcab,
    ok_soft: 0x1a3d36,
    warn: 0xe3b04f,
    warn_text: 0xecc26c,
    warn_soft: 0x3a3528,
    danger: 0xf77784,
    danger_text: 0xff939d,
    danger_soft: 0x42282f,
    danger_fill: 0xc83347,
    idle: 0x667082,
    empty_icon: 0x4d6b72,
    tint_blue: (0x21395a, 0x7fbcf7),
    tint_green: (0x1a4239, 0x56d8a6),
    tint_purple: (0x372f58, 0xbba0ff),
    tint_orange: (0x453625, 0xffb566),
    banner_a: 0x1a202b,
    banner_b: 0x46596a,
    banner_art: 0.88,
    chart_cpu: 0x4d92ec,
    chart_mem: 0x22a878,
    chart_rx: 0x9a7bf2,
    chart_tx: 0xd9822b,
    chart_grid: 0x2b3341,
    chart_track: 0x2a3d57,
    overlay: 0x07090e99,
    shadow_card: 0x00000026,
    shadow_tab: 0x00000033,
    shadow_primary: 0x0a2a8066,
    shadow_menu: 0x00000066,
    shadow_dialog: 0x00000080,
    term_bg: 0x11151d,
    term_fg: 0xdfe5ee,
    term_cursor: 0x4fd6a8,
    term_cursor_text: 0x11151d,
    term_select: 0x245046,
    term_find: 0x57491f,
    term_find_on: 0xffc857,
    term_find_text: 0x11151d,
    term_ansi: [
        0x2b3240, 0xf7868d, 0x62d9a5, 0xe8c26e, 0x7ab5f7, 0xc9a2f5, 0x5fd0cf, 0xbcc3d0,
        0x8791a2, 0xffa3a6, 0x8cebc3, 0xf7d892, 0xa0cbff, 0xdcbdfd, 0x8de6e3, 0xf5f7fb,
    ],
};

pub const SAND: Palette = Palette {
    is_dark: false,
    page: 0xfcf6ea,
    side: 0xfdf7eb,
    side_end: 0xfbf2e3,
    card: 0xfffefa,
    card_line: 0xf1e7d7,
    tile: 0xfbeddf,
    tile_line: 0xf2dfca,
    row_alt: 0xfdf7ee,
    active: 0xf8e3cd,
    active_hover: 0xf3d5b7,
    badge: 0xf4e9d9,
    line: 0xeee2cf,
    control: 0xfffdf7,
    control_line: 0xe3d5c0,
    field: 0xf7efe3,
    field_line: 0xe8dbc7,
    pop: 0xfffefa,
    pop_line: 0xe8dbc7,
    text: 0x32261c,
    text_2: 0x5d5044,
    text_3: 0x726454,
    text_off: 0x9d9081,
    banner_title: 0x2c2017,
    primary: 0x1b607b,
    primary_a: 0x2b6df2,
    primary_b: 0x1c55f0,
    ok: 0x159a68,
    ok_text: 0x14704c,
    ok_soft: 0xe0f1e2,
    warn: 0xd9921a,
    warn_text: 0x875400,
    warn_soft: 0xfcebc8,
    danger: 0xc0303f,
    danger_text: 0xb62a3a,
    danger_soft: 0xfbe6e2,
    danger_fill: 0xc0303f,
    idle: 0xbfb3a3,
    empty_icon: 0xd3b999,
    tint_blue: (0xdde8ec, 0x1b607b),
    tint_green: (0xdcefdf, 0x14784f),
    tint_purple: (0xece2f3, 0x7440c4),
    tint_orange: (0xfbdfbd, 0xb05a0c),
    banner_a: 0xfdf5e6,
    banner_b: 0xf5e2ca,
    banner_art: 1.0,
    chart_cpu: 0x2f74d8,
    chart_mem: 0x159a68,
    chart_rx: 0x7a54d6,
    chart_tx: 0xd0700f,
    chart_grid: 0xf1e8da,
    chart_track: 0xe2eaf0,
    overlay: 0x4a3a2866,
    shadow_card: 0x7a552012,
    shadow_tab: 0x7a55201a,
    shadow_primary: 0x1c55f033,
    shadow_menu: 0x7a552033,
    shadow_dialog: 0x4a33144d,
    term_bg: 0xfffefa,
    term_fg: 0x33291f,
    term_cursor: 0xb85c1e,
    term_cursor_text: 0xffffff,
    term_select: 0xf6dcc0,
    term_find: 0xfbe3a0,
    term_find_on: 0xffb648,
    term_find_text: 0x33291f,
    term_ansi: [
        0x3a2f25, 0xb02a37, 0x2f7042, 0x8f5a00, 0x1f5fa8, 0x8a3f9c, 0x0b6f7a, 0x776a5c,
        0x6b5d4f, 0xc63a45, 0x357a49, 0x9a6200, 0x2c6cba, 0x9a4fae, 0x0e7985, 0x7c6e60,
    ],
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_themes_match_their_light_or_dark_side() {
        for id in ThemeId::LIGHT {
            assert!(!id.is_dark());
            assert!(!id.palette().is_dark);
        }
        for id in ThemeId::DARK {
            assert!(id.is_dark());
            assert!(id.palette().is_dark);
        }
        assert_eq!(ThemeId::ALL.len(), 4);
        for id in ThemeId::ALL {
            assert_eq!(ThemeId::from_index(id.index()), id);
        }
    }
}
