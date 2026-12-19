use alacritty_terminal::{
    term::{
        cell::{Cell, Flags},
        color::{COUNT as COLOR_COUNT, Colors},
    },
    vte::ansi,
};
use gpui_kit::{Hsla, Rgba};
use std::{cell::RefCell, collections::HashMap};

#[derive(Clone, Copy)]
pub(crate) struct ThemeOverrides {
    pub indexed: [u32; 16],
    pub named: &'static [(ansi::NamedColor, u32)],
    pub default_fg: u32,
    pub default_bg: u32,
    pub border: u32,
}

pub(crate) struct Palette {
    /// Indexed by `alacritty_terminal::term::color` slot: 0..=255 are the
    /// indexed colors, the rest are named colors (foreground, cursor, dims...).
    resolved: Vec<Option<Rgba>>,
    pub(crate) default_fg: Rgba,
    pub(crate) default_bg: Rgba,
    indexed: [u32; 16],
    /// Minimum APCA contrast for text (0: off), see `ensure_contrast`.
    min_contrast: f32,
    /// Adjusted text colors, by (text, background), for this palette's life
    /// (one frame): the same pairs repeat across the screen.
    contrast_cache: RefCell<HashMap<(u32, u32), Rgba>>,
}

impl Palette {
    pub(crate) fn new(colors: &Colors, theme: &'static ThemeOverrides) -> Self {
        let mut palette = Self {
            resolved: vec![None; COLOR_COUNT],
            default_fg: rgba_hex(theme.default_fg),
            default_bg: rgba_hex(theme.default_bg),
            indexed: theme.indexed,
            min_contrast: 0.0,
            contrast_cache: RefCell::default(),
        };
        palette.apply_theme_overrides(theme);
        palette.apply_program_colors(colors);
        palette
    }

    /// Build the palette the terminal draws with: the theme plus any colors a
    /// program set (OSC 4/10/11/12), with per-connection default colors
    /// applied last. Rendering and OSC color replies (`Event::ColorRequest`)
    /// must both use this so programs never see a stale foreground/background.
    pub(crate) fn for_session(
        colors: &Colors,
        theme: &'static ThemeOverrides,
        custom_defaults: Option<(Rgba, Rgba)>,
    ) -> Self {
        let mut palette = Self::new(colors, theme);
        if let Some((fg, bg)) = custom_defaults {
            palette.apply_default_colors(colors, fg, bg);
        }
        palette
    }

    /// Colors a program changed (OSC 4/10/11/12, e.g. base16 shell scripts)
    /// win over the theme; alacritty leaves every other slot unset.
    fn apply_program_colors(&mut self, colors: &Colors) {
        for (slot, color) in self.resolved.iter_mut().enumerate() {
            if let Some(rgb) = colors[slot] {
                *color = Some(to_rgba(rgb));
            }
        }
    }

    /// Replace the theme's default foreground/background with per-connection
    /// colors. Program-driven OSC colors (`colors`) still win over them, as
    /// in `Palette::new`; the 16 ANSI slots are untouched.
    fn apply_default_colors(&mut self, colors: &Colors, fg: Rgba, bg: Rgba) {
        use ansi::NamedColor::*;
        self.default_fg = fg;
        self.default_bg = bg;
        for name in [Foreground, BrightForeground, Cursor] {
            self.resolved[name as usize] = Some(fg);
        }
        self.resolved[Background as usize] = Some(bg);
        self.resolved[DimForeground as usize] = Some(dim(fg, bg));
        self.apply_program_colors(colors);
    }

    pub(crate) fn resolve(&self, color: &ansi::Color) -> Rgba {
        match color {
            ansi::Color::Spec(rgb) => to_rgba(*rgb),
            ansi::Color::Indexed(idx) => self
                .resolved
                .get(*idx as usize)
                .and_then(|c| *c)
                .unwrap_or_else(|| self.resolve_indexed(*idx)),
            // Every named slot is filled by `apply_theme_overrides`.
            ansi::Color::Named(name) => self
                .resolved
                .get(*name as usize)
                .and_then(|c| *c)
                .unwrap_or(self.default_fg),
        }
    }

    /// Color for text with the DIM attribute (SGR 2), following alacritty:
    /// named and base-8 colors use their dim palette entry, anything else is
    /// blended toward the background.
    fn resolve_dim(&self, color: &ansi::Color) -> Rgba {
        match color {
            ansi::Color::Named(name) => self.resolve(&ansi::Color::Named(name.to_dim())),
            ansi::Color::Indexed(idx) if (*idx as usize) < DIMS.len() => {
                self.resolve(&ansi::Color::Named(DIMS[*idx as usize]))
            }
            _ => dim(self.resolve(color), self.default_bg),
        }
    }

    /// "Bold is bright": the 8 base colors (and the foreground) switch to
    /// their bright variant.
    fn resolve_bright(&self, color: &ansi::Color) -> Rgba {
        match color {
            ansi::Color::Named(name) => self.resolve(&ansi::Color::Named(name.to_bright())),
            ansi::Color::Indexed(idx) if *idx < 8 => self.resolve(&ansi::Color::Indexed(idx + 8)),
            _ => self.resolve(color),
        }
    }

    /// The color in palette slot `index` (0..=255 indexed, then the named
    /// colors), as reported to programs that query it (OSC 4/10/11/12).
    pub(crate) fn rgb_for_slot(&self, index: usize) -> ansi::Rgb {
        let color = match u8::try_from(index) {
            Ok(idx) => self.resolve(&ansi::Color::Indexed(idx)),
            Err(_) => self
                .resolved
                .get(index)
                .and_then(|c| *c)
                .unwrap_or(self.default_fg),
        };
        let channel = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        ansi::Rgb {
            r: channel(color.r),
            g: channel(color.g),
            b: channel(color.b),
        }
    }

    /// Keep text at least `lc` (APCA) apart from its background; 0 turns it off.
    pub(crate) fn with_min_contrast(mut self, lc: f32) -> Self {
        self.min_contrast = lc;
        self
    }

    pub(crate) fn fg_bg(&self, cell: &Cell, bold_is_bright: bool) -> (Rgba, Rgba) {
        let mut fg = if cell.flags.contains(Flags::DIM) {
            self.resolve_dim(&cell.fg)
        } else if bold_is_bright && cell.flags.contains(Flags::BOLD) {
            self.resolve_bright(&cell.fg)
        } else {
            self.resolve(&cell.fg)
        };
        let mut bg = self.resolve(&cell.bg);
        if cell.flags.contains(Flags::INVERSE) {
            std::mem::swap(&mut fg, &mut bg);
        }
        // Hidden (concealed, SGR 8) text isn't shown: drawn in its background.
        if cell.flags.contains(Flags::HIDDEN) {
            return (bg, bg);
        }
        // Dim text is meant to be faint.
        if self.min_contrast > 0.0 && !cell.flags.contains(Flags::DIM) {
            fg = *self
                .contrast_cache
                .borrow_mut()
                .entry((hex_of(fg), hex_of(bg)))
                .or_insert_with(|| ensure_contrast(fg, bg, self.min_contrast));
        }
        (fg, bg)
    }

    pub(crate) fn cursor_bg(&self) -> Rgba {
        self.resolved
            .get(ansi::NamedColor::Cursor as usize)
            .and_then(|c| *c)
            .unwrap_or(self.default_fg)
    }

    pub(crate) fn cursor_color(&self) -> Rgba {
        self.default_bg
    }

    fn apply_theme_overrides(&mut self, theme: &ThemeOverrides) {
        use ansi::NamedColor::*;

        let bg = rgba_hex(theme.default_bg);
        for name in [Foreground, BrightForeground, Cursor] {
            self.set_named(name, theme.default_fg);
        }
        self.set_named(Background, theme.default_bg);
        // Dim variants default to the base colors faded toward the background.
        for (name, &hex) in DIMS.into_iter().zip(&theme.indexed) {
            self.resolved[name as usize] = Some(dim(rgba_hex(hex), bg));
        }
        self.resolved[DimForeground as usize] = Some(dim(rgba_hex(theme.default_fg), bg));
        // Theme-specific colors win over the defaults above.
        for &(name, hex) in theme.named {
            self.set_named(name, hex);
        }
        // The base 16 always follow `indexed`. Named colors Black..=BrightWhite
        // share slots 0..16 with the indexed palette.
        for (slot, &hex) in theme.indexed.iter().enumerate() {
            self.resolved[slot] = Some(rgba_hex(hex));
        }
    }

    fn set_named(&mut self, name: ansi::NamedColor, hex: u32) {
        self.resolved[name as usize] = Some(rgba_hex(hex));
    }

    fn resolve_indexed(&self, idx: u8) -> Rgba {
        match idx {
            0..16 => rgba_hex(self.indexed[idx as usize]),
            16..=231 => to_rgba(color_cube(idx)),
            _ => to_rgba(grayscale(idx)),
        }
    }
}

const DIMS: [ansi::NamedColor; 8] = [
    ansi::NamedColor::DimBlack,
    ansi::NamedColor::DimRed,
    ansi::NamedColor::DimGreen,
    ansi::NamedColor::DimYellow,
    ansi::NamedColor::DimBlue,
    ansi::NamedColor::DimMagenta,
    ansi::NamedColor::DimCyan,
    ansi::NamedColor::DimWhite,
];

/// How much of the original color a dimmed color keeps (alacritty uses 0.66).
const DIM_FACTOR: f32 = 0.66;

fn dim(color: Rgba, bg: Rgba) -> Rgba {
    let mix = |c: f32, b: f32| c * DIM_FACTOR + b * (1.0 - DIM_FACTOR);
    Rgba {
        r: mix(color.r, bg.r),
        g: mix(color.g, bg.g),
        b: mix(color.b, bg.b),
        a: color.a,
    }
}

fn color_cube(idx: u8) -> ansi::Rgb {
    let idx = idx.saturating_sub(16);
    let r = idx / 36;
    let g = (idx / 6) % 6;
    let b = idx % 6;
    let level = |v: u8| -> u8 { if v == 0 { 0 } else { 55 + v * 40 } };
    ansi::Rgb {
        r: level(r),
        g: level(g),
        b: level(b),
    }
}

fn grayscale(idx: u8) -> ansi::Rgb {
    let value = 8 + 10 * idx.saturating_sub(232);
    ansi::Rgb {
        r: value,
        g: value,
        b: value,
    }
}

fn to_rgba(rgb: ansi::Rgb) -> Rgba {
    Rgba {
        r: rgb.r as f32 / 255.0,
        g: rgb.g as f32 / 255.0,
        b: rgb.b as f32 / 255.0,
        a: 1.0,
    }
}

fn hex_of(color: Rgba) -> u32 {
    let channel = |c: f32| (c.clamp(0.0, 1.0) * 255.0).round() as u32;
    channel(color.r) << 24 | channel(color.g) << 16 | channel(color.b) << 8 | channel(color.a)
}

/// APCA lightness contrast (Lc) of `text` on `background`: about 0 (none) to
/// 106, positive for dark text on light, negative the other way (APCA-W3
/// 0.0.98G). Zed's terminal uses the same measure for its minimum contrast.
pub(crate) fn apca_contrast(text: Rgba, background: Rgba) -> f32 {
    fn luminance(color: Rgba) -> f32 {
        let y = 0.2126729 * color.r.powf(2.4)
            + 0.7151522 * color.g.powf(2.4)
            + 0.0721750 * color.b.powf(2.4);
        // Soft clamp near black.
        if y < 0.022 {
            y + (0.022 - y).powf(1.414)
        } else {
            y
        }
    }
    let (text, background) = (luminance(text), luminance(background));
    if (background - text).abs() < 0.0005 {
        return 0.0;
    }
    let contrast = if background > text {
        let sapc = (background.powf(0.56) - text.powf(0.57)) * 1.14;
        if sapc < 0.1 { 0.0 } else { sapc - 0.027 }
    } else {
        let sapc = (background.powf(0.65) - text.powf(0.62)) * 1.14;
        if sapc > -0.1 { 0.0 } else { sapc + 0.027 }
    };
    contrast * 100.0
}

/// `fg`, made lighter or darker (keeping its hue) just enough to stand `min`
/// APCA contrast away from `bg`: away from the background, toward black on
/// light ones and toward white on dark ones.
pub(crate) fn ensure_contrast(fg: Rgba, bg: Rgba, min: f32) -> Rgba {
    if apca_contrast(fg, bg).abs() >= min {
        return fg;
    }
    let black = Rgba {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };
    let white = Rgba {
        r: 1.0,
        g: 1.0,
        b: 1.0,
        a: 1.0,
    };
    let target = if apca_contrast(black, bg).abs() >= apca_contrast(white, bg).abs() {
        0.0
    } else {
        1.0
    };
    let hsla = Hsla::from(fg);
    let at = |t: f32| {
        Hsla {
            l: hsla.l + (target - hsla.l) * t,
            ..hsla
        }
        .to_rgb()
    };
    // The smallest move toward `target` that is enough.
    let (mut low, mut high) = (0.0f32, 1.0f32);
    for _ in 0..16 {
        let mid = (low + high) / 2.0;
        if apca_contrast(at(mid), bg).abs() >= min {
            high = mid;
        } else {
            low = mid;
        }
    }
    at(high)
}

pub(crate) fn rgba_hex(hex: u32) -> Rgba {
    let r = ((hex >> 24) & 0xff) as f32 / 255.0;
    let g = ((hex >> 16) & 0xff) as f32 / 255.0;
    let b = ((hex >> 8) & 0xff) as f32 / 255.0;
    let a = (hex & 0xff) as f32 / 255.0;
    Rgba { r, g, b, a }
}

const DEFAULT_THEME: ThemeOverrides = ThemeOverrides {
    indexed: [
        0x282c33ff, 0xd34949ff, 0x88b292ff, 0xcb9484ff, 0x7490beff, 0x9a5061ff, 0x66a6b0ff,
        0xc8ccd4ff, 0x525561ff, 0xd34949ff, 0x88b292ff, 0xcb9484ff, 0x7490beff, 0x9a5061ff,
        0x66a6b0ff, 0xc8ccd4ff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0xccccccff),
        (ansi::NamedColor::BrightForeground, 0xb3b3b3ff),
        (ansi::NamedColor::Cursor, 0x5c78e2ff),
        (ansi::NamedColor::Black, 0x282c33ff),
        (ansi::NamedColor::BrightBlack, 0x525561ff),
        (ansi::NamedColor::Red, 0xd34949ff),
        (ansi::NamedColor::BrightRed, 0xd34949ff),
        (ansi::NamedColor::Green, 0x88b292ff),
        (ansi::NamedColor::BrightGreen, 0x88b292ff),
        (ansi::NamedColor::Yellow, 0xcb9484ff),
        (ansi::NamedColor::BrightYellow, 0xcb9484ff),
        (ansi::NamedColor::Blue, 0x7490beff),
        (ansi::NamedColor::BrightBlue, 0x7490beff),
        (ansi::NamedColor::Magenta, 0x9a5061ff),
        (ansi::NamedColor::BrightMagenta, 0x9a5061ff),
        (ansi::NamedColor::Cyan, 0x66a6b0ff),
        (ansi::NamedColor::BrightCyan, 0x66a6b0ff),
        (ansi::NamedColor::White, 0xc8ccd4ff),
        (ansi::NamedColor::BrightWhite, 0xc8ccd4ff),
    ],
    default_fg: 0xccccccff,
    default_bg: 0x161616ff,
    border: 0x2a2a2aff,
};

const ROSE_PINE: ThemeOverrides = ThemeOverrides {
    indexed: [
        0x191724ff, 0xeb6f92ff, 0x31748fff, 0xf6c177ff, 0x9ccfd8ff, 0xc4a7e7ff, 0xebbcabff,
        0xe0def4ff, 0x26233aff, 0xeb6f92ff, 0x31748fff, 0xf6c177ff, 0x9ccfd8ff, 0xc4a7e7ff,
        0xebbcabff, 0xe0def4ff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0xe0def4ff),
        (ansi::NamedColor::BrightForeground, 0xe0def4ff),
        (ansi::NamedColor::DimForeground, 0x6e6a86ff),
        (ansi::NamedColor::Background, 0x191724ff),
        (ansi::NamedColor::Cursor, 0xe0def4ff),
    ],
    default_fg: 0xe0def4ff,
    default_bg: 0x191724ff,
    border: 0x1c1c2eff,
};

const DRACULA: ThemeOverrides = ThemeOverrides {
    indexed: [
        0x282a36ff, 0xff5555ff, 0x50fa7bff, 0xf1fa8cff, 0xbd93f9ff, 0xff79c6ff, 0x8be9fdff,
        0xf8f8f2ff, 0x44475aff, 0xff5555ff, 0x50fa7bff, 0xf1fa8cff, 0xbd93f9ff, 0xff79c6ff,
        0x8be9fdff, 0xf8f8f2ff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0xf8f8f2ff),
        (ansi::NamedColor::BrightForeground, 0xf8f8f2ff),
        (ansi::NamedColor::DimForeground, 0x6272a4ff),
        (ansi::NamedColor::Background, 0x282a36ff),
        (ansi::NamedColor::Cursor, 0xf8f8f2ff),
    ],
    default_fg: 0xf8f8f2ff,
    default_bg: 0x282a36ff,
    border: 0x383a44ff,
};

const GRUVBOX_DARK: ThemeOverrides = ThemeOverrides {
    indexed: [
        0x282828ff, 0xcc241dff, 0x98971aff, 0xd79921ff, 0x458588ff, 0xb16286ff, 0x689d6aff,
        0xa89984ff, 0x3c3836ff, 0xfb4934ff, 0xb8bb26ff, 0xfabd2fff, 0x83a598ff, 0xd3869bff,
        0x8ec07cff, 0xebdbb2ff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0xebdbb2ff),
        (ansi::NamedColor::BrightForeground, 0xebdbb2ff),
        (ansi::NamedColor::DimForeground, 0xa89984ff),
        (ansi::NamedColor::Background, 0x282828ff),
        (ansi::NamedColor::Cursor, 0xebdbb2ff),
    ],
    default_fg: 0xebdbb2ff,
    default_bg: 0x282828ff,
    border: 0x5c534dff,
};

const AYU_DARK: ThemeOverrides = ThemeOverrides {
    indexed: [
        0x0f1419ff, 0xf07178ff, 0x86b300ff, 0xf2ae49ff, 0x36a3d9ff, 0xa37accff, 0x4cbf99ff,
        0xe6e1cfff, 0x131721ff, 0xf07178ff, 0x86b300ff, 0xf2ae49ff, 0x36a3d9ff, 0xa37accff,
        0x4cbf99ff, 0xfff9e5ff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0xe6e1cfff),
        (ansi::NamedColor::BrightForeground, 0xfff9e5ff),
        (ansi::NamedColor::DimForeground, 0x5c6773ff),
        (ansi::NamedColor::Background, 0x0f1419ff),
        (ansi::NamedColor::Cursor, 0xf2ae49ff),
    ],
    default_fg: 0xe6e1cfff,
    default_bg: 0x0f1419ff,
    border: 0x404042ff,
};

// Light themes, from each project's official light variant: Rosé Pine Dawn
// (rose-pine/alacritty), Alucard (draculatheme.com/spec), Gruvbox light and
// Ayu Light (alacritty-theme, after morhetz/gruvbox and ayu-colors/ayu-iTerm),
// Hami Melon Light (isunjn/hami-melon-zed). Borders use each palette's own
// subtle UI color (Ayu's is derived, it has no single one).

const ROSE_PINE_DAWN: ThemeOverrides = ThemeOverrides {
    indexed: [
        0xf2e9e1ff, 0xb4637aff, 0x286983ff, 0xea9d34ff, 0x56949fff, 0x907aa9ff, 0xd7827eff,
        0x575279ff, 0x9893a5ff, 0xb4637aff, 0x286983ff, 0xea9d34ff, 0x56949fff, 0x907aa9ff,
        0xd7827eff, 0x575279ff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0x575279ff),
        (ansi::NamedColor::BrightForeground, 0x575279ff),
        (ansi::NamedColor::DimForeground, 0x797593ff),
        (ansi::NamedColor::Background, 0xfaf4edff),
        (ansi::NamedColor::Cursor, 0x575279ff),
    ],
    default_fg: 0x575279ff,
    default_bg: 0xfaf4edff,
    border: 0xdfdad9ff,
};

const ALUCARD: ThemeOverrides = ThemeOverrides {
    indexed: [
        0xfffbebff, 0xcb3a2aff, 0x14710aff, 0x846e15ff, 0x644ac9ff, 0xa3144dff, 0x036a96ff,
        0x1f1f1fff, 0x6c664bff, 0xd74c3dff, 0x198d0cff, 0x9e841aff, 0x7862d0ff, 0xbf185aff,
        0x047fb4ff, 0x2c2b31ff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0x1f1f1fff),
        (ansi::NamedColor::BrightForeground, 0x1f1f1fff),
        (ansi::NamedColor::DimForeground, 0x6c664bff),
        (ansi::NamedColor::Background, 0xfffbebff),
        (ansi::NamedColor::Cursor, 0x1f1f1fff),
    ],
    default_fg: 0x1f1f1fff,
    default_bg: 0xfffbebff,
    border: 0xdedccfff,
};

const GRUVBOX_LIGHT: ThemeOverrides = ThemeOverrides {
    indexed: [
        0xfbf1c7ff, 0xcc241dff, 0x98971aff, 0xd79921ff, 0x458588ff, 0xb16286ff, 0x689d6aff,
        0x7c6f64ff, 0x928374ff, 0x9d0006ff, 0x79740eff, 0xb57614ff, 0x076678ff, 0x8f3f71ff,
        0x427b58ff, 0x3c3836ff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0x3c3836ff),
        (ansi::NamedColor::BrightForeground, 0x3c3836ff),
        (ansi::NamedColor::DimForeground, 0x7c6f64ff),
        (ansi::NamedColor::Background, 0xfbf1c7ff),
        (ansi::NamedColor::Cursor, 0x3c3836ff),
    ],
    default_fg: 0x3c3836ff,
    default_bg: 0xfbf1c7ff,
    border: 0xd5c4a1ff,
};

const AYU_LIGHT: ThemeOverrides = ThemeOverrides {
    indexed: [
        0x010101ff, 0xe7666aff, 0x80ab24ff, 0xeba54dff, 0x4196dfff, 0x9870c3ff, 0x51b891ff,
        0xc1c1c1ff, 0x343434ff, 0xee9295ff, 0x9fd32fff, 0xf0bc7bff, 0x6daee6ff, 0xb294d2ff,
        0x75c7a8ff, 0xdbdbdbff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0x5c6166ff),
        (ansi::NamedColor::BrightForeground, 0x5c6166ff),
        (ansi::NamedColor::Background, 0xfcfcfcff),
        (ansi::NamedColor::Cursor, 0x5c6166ff),
    ],
    default_fg: 0x5c6166ff,
    default_bg: 0xfcfcfcff,
    border: 0xe6e7e9ff,
};

const HAMI_MELON_LIGHT: ThemeOverrides = ThemeOverrides {
    indexed: [
        0x585550ff, 0xd36151ff, 0x598e66ff, 0xe98266ff, 0x5c78e2ff, 0x984ea5ff, 0x46aeb1ff,
        0xeeeeeeff, 0x909090ff, 0xd36151ff, 0x598e66ff, 0xe98266ff, 0x5c78e2ff, 0x984ea5ff,
        0x46aeb1ff, 0xe0e0e0ff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0x585550ff),
        (ansi::NamedColor::BrightForeground, 0x585550ff),
        (ansi::NamedColor::DimForeground, 0x78797aff),
        (ansi::NamedColor::Background, 0xfafafaff),
        (ansi::NamedColor::Cursor, 0x5c78e2ff),
    ],
    default_fg: 0x585550ff,
    default_bg: 0xfafafaff,
    border: 0xdfdfe0ff,
};

// sshterm's seven product themes. The Catppuccin flavors follow the official
// palette (https://catppuccin.com/palette) with the mapping the Svelte
// frontend uses (src/lib/theme.ts): black=surface1, brightBlack=surface2,
// white=subtext1, brightWhite=subtext0, magenta=pink, cyan=teal,
// cursor=rosewater. Dark, Light and Nord are sshterm's own palettes.

const CATPPUCCIN_MOCHA: ThemeOverrides = ThemeOverrides {
    indexed: [
        0x45475aff, 0xf38ba8ff, 0xa6e3a1ff, 0xf9e2afff, 0x89b4faff, 0xf5c2e7ff, 0x94e2d5ff,
        0xbac2deff, 0x585b70ff, 0xf38ba8ff, 0xa6e3a1ff, 0xf9e2afff, 0x89b4faff, 0xf5c2e7ff,
        0x94e2d5ff, 0xa6adc8ff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0xcdd6f4ff),
        (ansi::NamedColor::BrightForeground, 0xcdd6f4ff),
        (ansi::NamedColor::DimForeground, 0x7f849cff),
        (ansi::NamedColor::Background, 0x1e1e2eff),
        (ansi::NamedColor::Cursor, 0xf5e0dcff),
    ],
    default_fg: 0xcdd6f4ff,
    default_bg: 0x1e1e2eff,
    border: 0x313244ff,
};

const CATPPUCCIN_MACCHIATO: ThemeOverrides = ThemeOverrides {
    indexed: [
        0x494d64ff, 0xed8796ff, 0xa6da95ff, 0xeed49fff, 0x8aadf4ff, 0xf5bde6ff, 0x8bd5caff,
        0xb8c0e0ff, 0x5b6078ff, 0xed8796ff, 0xa6da95ff, 0xeed49fff, 0x8aadf4ff, 0xf5bde6ff,
        0x8bd5caff, 0xa5adcbff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0xcad3f5ff),
        (ansi::NamedColor::BrightForeground, 0xcad3f5ff),
        (ansi::NamedColor::DimForeground, 0x8087a2ff),
        (ansi::NamedColor::Background, 0x24273aff),
        (ansi::NamedColor::Cursor, 0xf4dbd6ff),
    ],
    default_fg: 0xcad3f5ff,
    default_bg: 0x24273aff,
    border: 0x363a4fff,
};

const CATPPUCCIN_FRAPPE: ThemeOverrides = ThemeOverrides {
    indexed: [
        0x51576dff, 0xe78284ff, 0xa6d189ff, 0xe5c890ff, 0x8caaeeff, 0xf4b8e4ff, 0x81c8beff,
        0xb5bfe2ff, 0x626880ff, 0xe78284ff, 0xa6d189ff, 0xe5c890ff, 0x8caaeeff, 0xf4b8e4ff,
        0x81c8beff, 0xa5adceff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0xc6d0f5ff),
        (ansi::NamedColor::BrightForeground, 0xc6d0f5ff),
        (ansi::NamedColor::DimForeground, 0x838ba7ff),
        (ansi::NamedColor::Background, 0x303446ff),
        (ansi::NamedColor::Cursor, 0xf2d5cfff),
    ],
    default_fg: 0xc6d0f5ff,
    default_bg: 0x303446ff,
    border: 0x414559ff,
};

const CATPPUCCIN_LATTE: ThemeOverrides = ThemeOverrides {
    indexed: [
        0xbcc0ccff, 0xd20f39ff, 0x40a02bff, 0xdf8e1dff, 0x1e66f5ff, 0xea76cbff, 0x179299ff,
        0x5c5f77ff, 0xacb0beff, 0xd20f39ff, 0x40a02bff, 0xdf8e1dff, 0x1e66f5ff, 0xea76cbff,
        0x179299ff, 0x6c6f85ff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0x4c4f69ff),
        (ansi::NamedColor::BrightForeground, 0x4c4f69ff),
        (ansi::NamedColor::DimForeground, 0x8c8fa1ff),
        (ansi::NamedColor::Background, 0xeff1f5ff),
        (ansi::NamedColor::Cursor, 0xdc8a78ff),
    ],
    default_fg: 0x4c4f69ff,
    default_bg: 0xeff1f5ff,
    border: 0xccd0daff,
};

const SSHTERM_DARK: ThemeOverrides = ThemeOverrides {
    indexed: [
        0x1a1f29ff, 0xf08a7aff, 0x78bfa5ff, 0xe3b341ff, 0x8fb4e8ff, 0xc49bd2ff, 0x75c6d1ff,
        0xdfe4ecff, 0x788397ff, 0xff9c8fff, 0x91d6b8ff, 0xf3ca6bff, 0xaac9f2ff, 0xd8b1e3ff,
        0x8ad9e2ff, 0xffffffff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0xdfe4ecff),
        (ansi::NamedColor::BrightForeground, 0xdfe4ecff),
        (ansi::NamedColor::DimForeground, 0x8d97a8ff),
        (ansi::NamedColor::Background, 0x161a22ff),
        (ansi::NamedColor::Cursor, 0x8fb4e8ff),
    ],
    default_fg: 0xdfe4ecff,
    default_bg: 0x161a22ff,
    border: 0x2f3847ff,
};

const SSHTERM_LIGHT: ThemeOverrides = ThemeOverrides {
    indexed: [
        0x263445ff, 0xbd3c45ff, 0x267a52ff, 0x946200ff, 0x356bb3ff, 0x8752a1ff, 0x1e7f8eff,
        0xe5eaf1ff, 0x69788eff, 0xd64c55ff, 0x358b62ff, 0xad780dff, 0x4c82c8ff, 0x9b68b5ff,
        0x2c98a8ff, 0xffffffff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0x243247ff),
        (ansi::NamedColor::BrightForeground, 0x243247ff),
        (ansi::NamedColor::DimForeground, 0x6b788cff),
        (ansi::NamedColor::Background, 0xffffffff),
        (ansi::NamedColor::Cursor, 0x356bb3ff),
    ],
    default_fg: 0x243247ff,
    default_bg: 0xffffffff,
    border: 0xcbd5e2ff,
};

const NORD: ThemeOverrides = ThemeOverrides {
    indexed: [
        0x3b4252ff, 0xbf616aff, 0xa3be8cff, 0xebcb8bff, 0x81a1c1ff, 0xb48eadff, 0x88c0d0ff,
        0xe5e9f0ff, 0x616e84ff, 0xd57780ff, 0xb7d29fff, 0xf2d59aff, 0x8fb0d0ff, 0xc69fbeff,
        0x9bd0dfff, 0xeceff4ff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0xeceff4ff),
        (ansi::NamedColor::BrightForeground, 0xeceff4ff),
        (ansi::NamedColor::DimForeground, 0xa3b0c2ff),
        (ansi::NamedColor::Background, 0x2e3440ff),
        (ansi::NamedColor::Cursor, 0x88c0d0ff),
    ],
    default_fg: 0xeceff4ff,
    default_bg: 0x2e3440ff,
    border: 0x434c5eff,
};

// Tokyo Night's dark (Night) and light (Day) styles, from folke/tokyonight.nvim
// (extras/alacritty); borders use each style's highlight background.

const TOKYO_NIGHT: ThemeOverrides = ThemeOverrides {
    indexed: [
        0x15161eff, 0xf7768eff, 0x9ece6aff, 0xe0af68ff, 0x7aa2f7ff, 0xbb9af7ff, 0x7dcfffff,
        0xa9b1d6ff, 0x414868ff, 0xff899dff, 0x9fe044ff, 0xfaba4aff, 0x8db0ffff, 0xc7a9ffff,
        0xa4daffff, 0xc0caf5ff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0xc0caf5ff),
        (ansi::NamedColor::BrightForeground, 0xc0caf5ff),
        (ansi::NamedColor::Background, 0x1a1b26ff),
        (ansi::NamedColor::Cursor, 0xc0caf5ff),
    ],
    default_fg: 0xc0caf5ff,
    default_bg: 0x1a1b26ff,
    border: 0x292e42ff,
};

const TOKYO_NIGHT_DAY: ThemeOverrides = ThemeOverrides {
    indexed: [
        0xb4b5b9ff, 0xf52a65ff, 0x587539ff, 0x8c6c3eff, 0x2e7de9ff, 0x9854f1ff, 0x007197ff,
        0x6172b0ff, 0xa1a6c5ff, 0xff4774ff, 0x5c8524ff, 0xa27629ff, 0x358affff, 0xa463ffff,
        0x007ea8ff, 0x3760bfff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0x3760bfff),
        (ansi::NamedColor::BrightForeground, 0x3760bfff),
        (ansi::NamedColor::Background, 0xe1e2e7ff),
        (ansi::NamedColor::Cursor, 0x3760bfff),
    ],
    default_fg: 0x3760bfff,
    default_bg: 0xe1e2e7ff,
    border: 0xc4c8daff,
};

// Solarized, Ethan Schoonover's canonical terminal mapping (as in
// alacritty-theme): one ANSI palette for both; body text is base0 on base03
// (dark) and base00 on base3 (light), borders the base02/base2 highlights.

const SOLARIZED_ANSI: [u32; 16] = [
    0x073642ff, 0xdc322fff, 0x859900ff, 0xb58900ff, 0x268bd2ff, 0xd33682ff, 0x2aa198ff, 0xeee8d5ff,
    0x002b36ff, 0xcb4b16ff, 0x586e75ff, 0x657b83ff, 0x839496ff, 0x6c71c4ff, 0x93a1a1ff, 0xfdf6e3ff,
];

const SOLARIZED_DARK: ThemeOverrides = ThemeOverrides {
    indexed: SOLARIZED_ANSI,
    named: &[
        (ansi::NamedColor::Foreground, 0x839496ff),
        (ansi::NamedColor::BrightForeground, 0x93a1a1ff),
        (ansi::NamedColor::DimForeground, 0x586e75ff),
        (ansi::NamedColor::Background, 0x002b36ff),
        (ansi::NamedColor::Cursor, 0x839496ff),
    ],
    default_fg: 0x839496ff,
    default_bg: 0x002b36ff,
    border: 0x073642ff,
};

const SOLARIZED_LIGHT: ThemeOverrides = ThemeOverrides {
    indexed: SOLARIZED_ANSI,
    named: &[
        (ansi::NamedColor::Foreground, 0x657b83ff),
        (ansi::NamedColor::BrightForeground, 0x586e75ff),
        (ansi::NamedColor::DimForeground, 0x93a1a1ff),
        (ansi::NamedColor::Background, 0xfdf6e3ff),
        (ansi::NamedColor::Cursor, 0x657b83ff),
    ],
    default_fg: 0x657b83ff,
    default_bg: 0xfdf6e3ff,
    border: 0xeee8d5ff,
};

// Kanagawa's dark (Wave) and light (Lotus) themes, from rebelot/kanagawa.nvim
// (extras/alacritty); borders are subtle tones of its palette (sumiInk4,
// lotusWhite4), which those files don't define.

const KANAGAWA_WAVE: ThemeOverrides = ThemeOverrides {
    indexed: [
        0x090618ff, 0xc34043ff, 0x76946aff, 0xc0a36eff, 0x7e9cd8ff, 0x957fb8ff, 0x6a9589ff,
        0xc8c093ff, 0x727169ff, 0xe82424ff, 0x98bb6cff, 0xe6c384ff, 0x7fb4caff, 0x938aa9ff,
        0x7aa89fff, 0xdcd7baff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0xdcd7baff),
        (ansi::NamedColor::BrightForeground, 0xdcd7baff),
        (ansi::NamedColor::Background, 0x1f1f28ff),
        (ansi::NamedColor::Cursor, 0xdcd7baff),
    ],
    default_fg: 0xdcd7baff,
    default_bg: 0x1f1f28ff,
    border: 0x2a2a37ff,
};

const KANAGAWA_LOTUS: ThemeOverrides = ThemeOverrides {
    indexed: [
        0x1f1f28ff, 0xc84053ff, 0x6f894eff, 0x77713fff, 0x4d699bff, 0xb35b79ff, 0x597b75ff,
        0x545464ff, 0x8a8980ff, 0xd7474bff, 0x6e915fff, 0x836f4aff, 0x6693bfff, 0x624c83ff,
        0x5e857aff, 0x43436cff,
    ],
    named: &[
        (ansi::NamedColor::Foreground, 0x545464ff),
        (ansi::NamedColor::BrightForeground, 0x545464ff),
        (ansi::NamedColor::Background, 0xf2ecbcff),
        (ansi::NamedColor::Cursor, 0x545464ff),
    ],
    default_fg: 0x545464ff,
    default_bg: 0xf2ecbcff,
    border: 0xe7dba0ff,
};

pub(crate) fn palette_for(theme: crate::theme::ThemeChoice) -> &'static ThemeOverrides {
    use crate::theme::ThemeChoice::*;
    match theme {
        RosePine => &ROSE_PINE,
        Dracula => &DRACULA,
        GruvboxDark => &GRUVBOX_DARK,
        AyuDark => &AYU_DARK,
        HamiMelonDark => &DEFAULT_THEME,
        RosePineDawn => &ROSE_PINE_DAWN,
        Alucard => &ALUCARD,
        GruvboxLight => &GRUVBOX_LIGHT,
        AyuLight => &AYU_LIGHT,
        HamiMelonLight => &HAMI_MELON_LIGHT,
        CatppuccinMocha => &CATPPUCCIN_MOCHA,
        CatppuccinMacchiato => &CATPPUCCIN_MACCHIATO,
        CatppuccinFrappe => &CATPPUCCIN_FRAPPE,
        CatppuccinLatte => &CATPPUCCIN_LATTE,
        SshTermDark => &SSHTERM_DARK,
        SshTermLight => &SSHTERM_LIGHT,
        Nord => &NORD,
        TokyoNight => &TOKYO_NIGHT,
        TokyoNightDay => &TOKYO_NIGHT_DAY,
        SolarizedDark => &SOLARIZED_DARK,
        SolarizedLight => &SOLARIZED_LIGHT,
        KanagawaWave => &KANAGAWA_WAVE,
        KanagawaLotus => &KANAGAWA_LOTUS,
    }
}

pub fn theme_background(theme: crate::theme::ThemeChoice) -> Rgba {
    rgba_hex(palette_for(theme).default_bg)
}

pub fn theme_foreground(theme: crate::theme::ThemeChoice) -> Rgba {
    rgba_hex(palette_for(theme).default_fg)
}

pub fn theme_border(theme: crate::theme::ThemeChoice) -> Rgba {
    rgba_hex(palette_for(theme).border)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ThemeChoice;

    #[test]
    fn apca_matches_reference_values() {
        let black = rgba_hex(0x000000ff);
        let white = rgba_hex(0xffffffff);
        // APCA-W3 reference: black on white 106.04, white on black -107.88.
        assert!((apca_contrast(black, white) - 106.04).abs() < 0.1);
        assert!((apca_contrast(white, black) + 107.88).abs() < 0.1);
        assert_eq!(apca_contrast(white, white), 0.0);
    }

    #[test]
    fn faint_text_gets_the_minimum_contrast() {
        // Hami Melon Light's ANSI white on its background: nearly invisible.
        let (white, bg) = (rgba_hex(0xeeeeeeff), rgba_hex(0xfafafaff));
        assert!(apca_contrast(white, bg).abs() < 10.0);
        let fixed = ensure_contrast(white, bg, 45.0);
        assert!(apca_contrast(fixed, bg) >= 45.0);
        // Just enough: darker than before, but not black.
        assert!(fixed.r < white.r && fixed.r > 0.3);
        // Readable text is left alone.
        let text = rgba_hex(0x585550ff);
        assert_eq!(ensure_contrast(text, bg, 45.0), text);
    }

    #[test]
    fn minimum_contrast_spares_dim_text_and_can_be_off() {
        let colors = Colors::default();
        let theme = palette_for(ThemeChoice::HamiMelonLight);
        let white = ansi::Color::Named(ansi::NamedColor::White);
        let on = Palette::new(&colors, theme).with_min_contrast(45.0);
        let off = Palette::new(&colors, theme);
        let raw = off.fg_bg(&cell(white, Flags::empty()), false).0;
        assert_ne!(on.fg_bg(&cell(white, Flags::empty()), false).0, raw);
        assert_eq!(off.fg_bg(&cell(white, Flags::empty()), false).0, raw);
        let dim = cell(white, Flags::DIM);
        assert_eq!(on.fg_bg(&dim, false).0, off.fg_bg(&dim, false).0);
    }

    #[test]
    fn hidden_text_is_drawn_in_its_background() {
        let palette = Palette::new(&Colors::default(), palette_for(ThemeChoice::Dracula));
        let red = ansi::Color::Named(ansi::NamedColor::Red);
        let (fg, bg) = palette.fg_bg(&cell(red, Flags::HIDDEN), false);
        assert_eq!(fg, bg);
    }

    fn cell(fg: ansi::Color, flags: Flags) -> Cell {
        Cell {
            fg,
            flags,
            ..Cell::default()
        }
    }

    #[test]
    fn colors_set_by_programs_win_over_the_theme() {
        let theme = palette_for(ThemeChoice::Dracula);
        let mut colors = Colors::default();
        colors[ansi::NamedColor::Red] = Some(ansi::Rgb { r: 1, g: 2, b: 3 });
        let palette = Palette::new(&colors, theme);

        let red = palette.resolve(&ansi::Color::Named(ansi::NamedColor::Red));
        assert_eq!(red, to_rgba(ansi::Rgb { r: 1, g: 2, b: 3 }));
        // Untouched slots keep the theme.
        let green = palette.resolve(&ansi::Color::Named(ansi::NamedColor::Green));
        assert_eq!(green, rgba_hex(theme.indexed[2]));
    }

    #[test]
    fn bold_is_bright() {
        let theme = palette_for(ThemeChoice::Dracula);
        let palette = Palette::new(&Colors::default(), theme);
        let red = ansi::Color::Named(ansi::NamedColor::Red);
        let bright_red = rgba_hex(theme.indexed[9]);
        let bold_red = cell(red, Flags::BOLD);

        assert_eq!(palette.fg_bg(&bold_red, true).0, bright_red);
        assert_eq!(
            palette.fg_bg(&bold_red, false).0,
            rgba_hex(theme.indexed[1])
        );
        assert_eq!(
            palette
                .fg_bg(&cell(ansi::Color::Indexed(1), Flags::BOLD), true)
                .0,
            bright_red
        );
        // 256-color and truecolor are left alone.
        let orange = ansi::Color::Indexed(208);
        assert_eq!(
            palette.fg_bg(&cell(orange, Flags::BOLD), true).0,
            palette.resolve(&orange)
        );
    }
}
