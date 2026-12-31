//! Pure zero-dependency OKLab/OKLCh/OKHSL color math, WCAG contrast helpers,
//! and terminal-derived `system` theme synthesis.
//!
//! Uses Björn Ottosson's OKLab and OKHSL definitions so contrast adjustments
//! preserve perceived hue and stay within the sRGB gamut.

use std::f64::consts::PI;

use ratatui::style::{Color, Modifier, Style};

use crate::term::ColorDepth;
use crate::term::probe::StartupProbeResult;
use crate::theme::{Background, Theme};

/// Perceptually uniform OKLab color coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Oklab {
    /// Perceived lightness in `[0.0, 1.0]`.
    pub l: f64,
    /// Green-red opponent coordinate.
    pub a: f64,
    /// Blue-yellow opponent coordinate.
    pub b: f64,
}

/// Polar OKLCh representation of an [`Oklab`] color.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Oklch {
    /// Perceived lightness in `[0.0, 1.0]`.
    pub l: f64,
    /// Chroma (distance from the neutral axis, `>= 0.0`).
    pub c: f64,
    /// Hue angle in radians in `[0.0, 2π)`.
    pub h: f64,
}

/// Björn Ottosson's sRGB-gamut-mapped OKHSL color coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Okhsl {
    /// Hue in `[0.0, 1.0)`.
    pub h: f64,
    /// Perceptual saturation in `[0.0, 1.0]`.
    pub s: f64,
    /// Perceptual lightness in `[0.0, 1.0]`.
    pub l: f64,
}

/// Terminal-reported colors captured during startup probing (OSC 10/11/4).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminalPalette {
    /// Default foreground color from OSC 10.
    pub fg: Option<(u8, u8, u8)>,
    /// Default background color from OSC 11.
    pub bg: Option<(u8, u8, u8)>,
    /// ANSI 16-color palette entries from OSC 4;0..15.
    pub ansi: [Option<(u8, u8, u8)>; 16],
}

impl TerminalPalette {
    /// Build a [`TerminalPalette`] from a [`StartupProbeResult`].
    pub fn from_probe(probe: &StartupProbeResult) -> Self {
        Self {
            fg: probe.fg_rgb,
            bg: probe.bg_rgb,
            ansi: probe.ansi_palette,
        }
    }
}

/// Convert an 8-bit sRGB channel (`0..=255`) to linear light (`0.0..=1.0`).
pub fn srgb_to_linear(channel: u8) -> f64 {
    let c = f64::from(channel) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Convert a linear light channel (`0.0..=1.0`, clamped) to 8-bit sRGB.
pub fn linear_to_srgb(value: f64) -> u8 {
    let c = value.clamp(0.0, 1.0);
    let encoded = if c <= 0.0031308 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (encoded * 255.0).round().clamp(0.0, 255.0) as u8
}

/// Convert linear sRGB `(r, g, b)` to [`Oklab`].
pub fn linear_rgb_to_oklab(r: f64, g: f64, b: f64) -> Oklab {
    let l = 0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b;
    let m = 0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b;
    let s = 0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b;

    let l_ = l.cbrt();
    let m_ = m.cbrt();
    let s_ = s.cbrt();

    Oklab {
        l: 0.2104542553 * l_ + 0.7936177850 * m_ - 0.0040720468 * s_,
        a: 1.9779984951 * l_ - 2.4285922050 * m_ + 0.4505937099 * s_,
        b: 0.0259040371 * l_ + 0.7827717662 * m_ - 0.8086757660 * s_,
    }
}

/// Convert [`Oklab`] to unclamped linear sRGB `(r, g, b)`.
pub fn oklab_to_linear_rgb(lab: Oklab) -> (f64, f64, f64) {
    let l_ = lab.l + 0.3963377774 * lab.a + 0.2158037573 * lab.b;
    let m_ = lab.l - 0.1055613458 * lab.a - 0.0638541728 * lab.b;
    let s_ = lab.l - 0.0894841775 * lab.a - 1.2914855480 * lab.b;

    let l = l_ * l_ * l_;
    let m = m_ * m_ * m_;
    let s = s_ * s_ * s_;

    (
        4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s,
    )
}

/// Convert 8-bit sRGB to [`Oklab`].
pub fn rgb_to_oklab(rgb: (u8, u8, u8)) -> Oklab {
    linear_rgb_to_oklab(
        srgb_to_linear(rgb.0),
        srgb_to_linear(rgb.1),
        srgb_to_linear(rgb.2),
    )
}

fn in_unit_gamut(rgb: (f64, f64, f64)) -> bool {
    (0.0..=1.0).contains(&rgb.0) && (0.0..=1.0).contains(&rgb.1) && (0.0..=1.0).contains(&rgb.2)
}

/// Convert [`Oklab`] to 8-bit sRGB, reducing chroma along constant lightness
/// and hue when the color falls outside the sRGB gamut.
pub fn oklab_to_rgb(lab: Oklab) -> (u8, u8, u8) {
    let clamped_l = lab.l.clamp(0.0, 1.0);
    let direct = oklab_to_linear_rgb(Oklab {
        l: clamped_l,
        a: lab.a,
        b: lab.b,
    });
    let linear = if in_unit_gamut(direct) {
        direct
    } else {
        let mut lo = 0.0;
        let mut hi = 1.0;
        for _ in 0..18 {
            let mid = 0.5 * (lo + hi);
            let candidate = oklab_to_linear_rgb(Oklab {
                l: clamped_l,
                a: lab.a * mid,
                b: lab.b * mid,
            });
            if in_unit_gamut(candidate) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        oklab_to_linear_rgb(Oklab {
            l: clamped_l,
            a: lab.a * lo,
            b: lab.b * lo,
        })
    };
    (
        linear_to_srgb(linear.0),
        linear_to_srgb(linear.1),
        linear_to_srgb(linear.2),
    )
}

/// Convert [`Oklab`] to polar [`Oklch`].
pub fn oklab_to_oklch(lab: Oklab) -> Oklch {
    let c = (lab.a * lab.a + lab.b * lab.b).sqrt();
    let h = lab.b.atan2(lab.a).rem_euclid(2.0 * PI);
    Oklch { l: lab.l, c, h }
}

/// Convert polar [`Oklch`] to [`Oklab`].
pub fn oklch_to_oklab(lch: Oklch) -> Oklab {
    Oklab {
        l: lch.l,
        a: lch.c * lch.h.cos(),
        b: lch.c * lch.h.sin(),
    }
}

fn toe(x: f64) -> f64 {
    const K1: f64 = 0.206;
    const K2: f64 = 0.03;
    const K3: f64 = (1.0 + K1) / (1.0 + K2);
    0.5 * (K3 * x - K1 + ((K3 * x - K1).powi(2) + 4.0 * K2 * K3 * x).sqrt())
}

fn toe_inv(x: f64) -> f64 {
    const K1: f64 = 0.206;
    const K2: f64 = 0.03;
    const K3: f64 = (1.0 + K1) / (1.0 + K2);
    (x * x + K1 * x) / (K3 * (x + K2))
}

fn compute_max_saturation(a: f64, b: f64) -> f64 {
    let (k0, k1, k2, k3, k4, wl, wm, ws) = if -1.88170328 * a - 0.80936493 * b > 1.0 {
        (
            1.19086277,
            1.76576728,
            0.59662641,
            0.75515197,
            0.56771245,
            4.0767416621,
            -3.3077115913,
            0.2309699292,
        )
    } else if 1.81444104 * a - 1.19445276 * b > 1.0 {
        (
            0.73956515,
            -0.45954404,
            0.08285427,
            0.12541070,
            0.14503204,
            -1.2684380046,
            2.6097574011,
            -0.3413193965,
        )
    } else {
        (
            1.35733652,
            -0.00915799,
            -1.15130210,
            -0.50559606,
            0.00692167,
            -0.0041960863,
            -0.7034186147,
            1.7076147010,
        )
    };

    let mut sat = k0 + k1 * a + k2 * b + k3 * a * a + k4 * a * b;
    let k_l = 0.3963377774 * a + 0.2158037573 * b;
    let k_m = -0.1055613458 * a - 0.0638541728 * b;
    let k_s = -0.0894841775 * a - 1.2914855480 * b;

    let l_ = 1.0 + sat * k_l;
    let m_ = 1.0 + sat * k_m;
    let s_ = 1.0 + sat * k_s;

    let l = l_ * l_ * l_;
    let m = m_ * m_ * m_;
    let s = s_ * s_ * s_;

    let l_ds = 3.0 * k_l * l_ * l_;
    let m_ds = 3.0 * k_m * m_ * m_;
    let s_ds = 3.0 * k_s * s_ * s_;

    let l_ds2 = 6.0 * k_l * k_l * l_;
    let m_ds2 = 6.0 * k_m * k_m * m_;
    let s_ds2 = 6.0 * k_s * k_s * s_;

    let f = wl * l + wm * m + ws * s;
    let f1 = wl * l_ds + wm * m_ds + ws * s_ds;
    let f2 = wl * l_ds2 + wm * m_ds2 + ws * s_ds2;
    let denom = f1 * f1 - 0.5 * f * f2;
    if denom.abs() > 1e-12 {
        sat -= f * f1 / denom;
    }
    sat
}

fn find_cusp(a: f64, b: f64) -> (f64, f64) {
    let s_cusp = compute_max_saturation(a, b);
    let (r, g, b_lin) = oklab_to_linear_rgb(Oklab {
        l: 1.0,
        a: s_cusp * a,
        b: s_cusp * b,
    });
    let l_cusp = (1.0 / r.max(g).max(b_lin)).cbrt();
    let c_cusp = l_cusp * s_cusp;
    (l_cusp, c_cusp)
}

fn find_gamut_intersection(a: f64, b: f64, l1: f64, c1: f64, l0: f64, cusp: (f64, f64)) -> f64 {
    let (cusp_l, cusp_c) = cusp;
    if (l1 - l0) * cusp_c - (cusp_l - l0) * c1 <= 0.0 {
        return cusp_c * l0 / (c1 * cusp_l + cusp_c * (l0 - l1));
    }
    let mut t = cusp_c * (l0 - 1.0) / (c1 * (cusp_l - 1.0) + cusp_c * (l0 - l1));
    let d_l = l1 - l0;
    let d_c = c1;
    let k_l = 0.3963377774 * a + 0.2158037573 * b;
    let k_m = -0.1055613458 * a - 0.0638541728 * b;
    let k_s = -0.0894841775 * a - 1.2914855480 * b;
    let l_dt = d_l + d_c * k_l;
    let m_dt = d_l + d_c * k_m;
    let s_dt = d_l + d_c * k_s;

    let l = l0 * (1.0 - t) + t * l1;
    let c = t * c1;
    let l_ = l + c * k_l;
    let m_ = l + c * k_m;
    let s_ = l + c * k_s;

    let lv = l_ * l_ * l_;
    let mv = m_ * m_ * m_;
    let sv = s_ * s_ * s_;

    let ldt = 3.0 * l_dt * l_ * l_;
    let mdt = 3.0 * m_dt * m_ * m_;
    let sdt = 3.0 * s_dt * s_ * s_;

    let ldt2 = 6.0 * l_dt * l_dt * l_;
    let mdt2 = 6.0 * m_dt * m_dt * m_;
    let sdt2 = 6.0 * s_dt * s_dt * s_;

    let r = 4.0767416621 * lv - 3.3077115913 * mv + 0.2309699292 * sv - 1.0;
    let r1 = 4.0767416621 * ldt - 3.3077115913 * mdt + 0.2309699292 * sdt;
    let r2 = 4.0767416621 * ldt2 - 3.3077115913 * mdt2 + 0.2309699292 * sdt2;
    let u_r = r1 / (r1 * r1 - 0.5 * r * r2);
    let t_r = if u_r >= 0.0 { -r * u_r } else { f64::MAX };

    let g = -1.2684380046 * lv + 2.6097574011 * mv - 0.3413193965 * sv - 1.0;
    let g1 = -1.2684380046 * ldt + 2.6097574011 * mdt - 0.3413193965 * sdt;
    let g2 = -1.2684380046 * ldt2 + 2.6097574011 * mdt2 - 0.3413193965 * sdt2;
    let u_g = g1 / (g1 * g1 - 0.5 * g * g2);
    let t_g = if u_g >= 0.0 { -g * u_g } else { f64::MAX };

    let bl = -0.0041960863 * lv - 0.7034186147 * mv + 1.7076147010 * sv - 1.0;
    let b1 = -0.0041960863 * ldt - 0.7034186147 * mdt + 1.7076147010 * sdt;
    let b2 = -0.0041960863 * ldt2 - 0.7034186147 * mdt2 + 1.7076147010 * sdt2;
    let u_b = b1 / (b1 * b1 - 0.5 * bl * b2);
    let t_b = if u_b >= 0.0 { -bl * u_b } else { f64::MAX };

    t += t_r.min(t_g.min(t_b));
    t
}

fn get_st_mid(a_: f64, b_: f64) -> (f64, f64) {
    let s = 0.11516993
        + 1.0
            / (7.44778970
                + 4.15901240 * b_
                + a_ * (-2.19557347
                    + 1.75198401 * b_
                    + a_ * (-2.13704948 - 10.02301043 * b_
                        + a_ * (-4.24894561 + 5.38770819 * b_ + 4.69891013 * a_))));
    let t = 0.11239642
        + 1.0
            / (1.61320320 - 0.68124379 * b_
                + a_ * (0.40370612
                    + 0.90148123 * b_
                    + a_ * (-0.27087943
                        + 0.61223990 * b_
                        + a_ * (0.00299215 - 0.45399568 * b_ - 0.14661872 * a_))));
    (s, t)
}

fn get_cs(l: f64, a_: f64, b_: f64) -> (f64, f64, f64) {
    let cusp = find_cusp(a_, b_);
    let c_max = find_gamut_intersection(a_, b_, l, 1.0, l, cusp);
    let st_max = (cusp.1 / cusp.0, cusp.1 / (1.0 - cusp.0));
    let k = c_max / (l * st_max.0).min((1.0 - l) * st_max.1);
    let (mid_s, mid_t) = get_st_mid(a_, b_);
    let c_a = l * mid_s;
    let c_b = (1.0 - l) * mid_t;
    let c_mid = 0.9 * k * ((1.0 / (c_a.powi(-4) + c_b.powi(-4))).powf(0.25));
    let c_a0 = l * 0.4;
    let c_b0 = (1.0 - l) * 0.8;
    let c_0 = (1.0 / (c_a0.powi(-2) + c_b0.powi(-2))).sqrt();
    (c_0, c_mid, c_max)
}

/// Convert 8-bit sRGB to [`Okhsl`].
pub fn rgb_to_okhsl(rgb: (u8, u8, u8)) -> Okhsl {
    let lab = rgb_to_oklab(rgb);
    let c = (lab.a * lab.a + lab.b * lab.b).sqrt();
    let l = toe(lab.l).clamp(0.0, 1.0);
    if c < 1e-6 || l <= 1e-6 || l >= 1.0 - 1e-6 {
        return Okhsl { h: 0.0, s: 0.0, l };
    }
    let a_ = lab.a / c;
    let b_ = lab.b / c;
    let h = (0.5 + 0.5 * (-lab.b).atan2(-lab.a) / PI).rem_euclid(1.0);
    let (c_0, c_mid, c_max) = get_cs(lab.l, a_, b_);
    let s = if c < c_mid {
        let k_1 = 0.8 * c_0;
        let k_2 = 1.0 - k_1 / c_mid;
        let t = c / (k_1 + k_2 * c);
        t * 0.8
    } else {
        let k_0 = c_mid;
        let k_1 = (0.2 * c_mid * c_mid * 1.25 * 1.25) / c_0;
        let k_2 = 1.0 - k_1 / (c_max - c_mid).max(1e-9);
        let t = (c - k_0) / (k_1 + k_2 * (c - k_0)).max(1e-9);
        0.8 + 0.2 * t
    };
    Okhsl {
        h,
        s: s.clamp(0.0, 1.0),
        l,
    }
}

/// Convert [`Okhsl`] to 8-bit sRGB.
pub fn okhsl_to_rgb(hsl: Okhsl) -> (u8, u8, u8) {
    let l_in = hsl.l.clamp(0.0, 1.0);
    let s = hsl.s.clamp(0.0, 1.0);
    if l_in >= 1.0 {
        return (255, 255, 255);
    }
    if l_in <= 0.0 {
        return (0, 0, 0);
    }
    let l = toe_inv(l_in);
    if s <= 1e-6 {
        return oklab_to_rgb(Oklab { l, a: 0.0, b: 0.0 });
    }
    let angle = 2.0 * PI * hsl.h;
    let a_ = angle.cos();
    let b_ = angle.sin();
    let (c_0, c_mid, c_max) = get_cs(l, a_, b_);
    let c = if s < 0.8 {
        let t = 1.25 * s;
        let k_1 = 0.8 * c_0;
        let k_2 = 1.0 - k_1 / c_mid;
        t * k_1 / (1.0 - k_2 * t).max(1e-9)
    } else {
        let t = 5.0 * (s - 0.8);
        let k_0 = c_mid;
        let k_1 = (0.2 * c_mid * c_mid * 1.25 * 1.25) / c_0;
        let k_2 = 1.0 - k_1 / (c_max - c_mid).max(1e-9);
        k_0 + t * k_1 / (1.0 - k_2 * t).max(1e-9)
    };
    oklab_to_rgb(Oklab {
        l,
        a: c * a_,
        b: c * b_,
    })
}

/// WCAG 2.1 relative luminance for an 8-bit sRGB color (`0.0..=1.0`).
pub fn relative_luminance(rgb: (u8, u8, u8)) -> f64 {
    0.2126 * srgb_to_linear(rgb.0) + 0.7152 * srgb_to_linear(rgb.1) + 0.0722 * srgb_to_linear(rgb.2)
}

/// WCAG 2.1 contrast ratio between two 8-bit sRGB colors (`1.0..=21.0`).
pub fn contrast_ratio(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Mix two 8-bit sRGB colors linearly in OKLab space (`t = 0.0` returns `a`,
/// `t = 1.0` returns `b`).
pub fn mix_oklab(a: (u8, u8, u8), b: (u8, u8, u8), t: f64) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let la = rgb_to_oklab(a);
    let lb = rgb_to_oklab(b);
    oklab_to_rgb(Oklab {
        l: la.l + (lb.l - la.l) * t,
        a: la.a + (lb.a - la.a) * t,
        b: la.b + (lb.b - la.b) * t,
    })
}

/// Adjust `color` along OKLab lightness until its contrast ratio against `bg`
/// reaches at least `min_ratio`, preserving hue and chroma as much as the sRGB
/// gamut allows.
pub fn ensure_contrast(color: (u8, u8, u8), bg: (u8, u8, u8), min_ratio: f64) -> (u8, u8, u8) {
    if contrast_ratio(color, bg) >= min_ratio {
        return color;
    }
    let lab = rgb_to_oklab(color);
    let lighten = search_contrast_direction(lab, bg, min_ratio, true);
    let darken = search_contrast_direction(lab, bg, min_ratio, false);
    let bg_is_dark = relative_luminance(bg) < 0.179;
    let (primary, secondary) = if bg_is_dark {
        (lighten, darken)
    } else {
        (darken, lighten)
    };
    if contrast_ratio(primary, bg) >= min_ratio {
        return primary;
    }
    if contrast_ratio(secondary, bg) >= min_ratio {
        return secondary;
    }
    if contrast_ratio(primary, bg) >= contrast_ratio(secondary, bg) {
        primary
    } else {
        secondary
    }
}

fn search_contrast_direction(
    lab: Oklab,
    bg: (u8, u8, u8),
    min_ratio: f64,
    toward_white: bool,
) -> (u8, u8, u8) {
    let target_l = if toward_white { 1.0 } else { 0.0 };
    let endpoint = oklab_to_rgb(Oklab {
        l: target_l,
        a: lab.a,
        b: lab.b,
    });
    if contrast_ratio(endpoint, bg) < min_ratio {
        return endpoint;
    }
    let (mut lo, mut hi) = if toward_white {
        (lab.l.clamp(0.0, 1.0), 1.0)
    } else {
        (0.0, lab.l.clamp(0.0, 1.0))
    };
    let mut best = endpoint;
    for _ in 0..18 {
        let mid = 0.5 * (lo + hi);
        let candidate = oklab_to_rgb(Oklab {
            l: mid,
            a: lab.a,
            b: lab.b,
        });
        if contrast_ratio(candidate, bg) >= min_ratio {
            best = candidate;
            if toward_white {
                hi = mid;
            } else {
                lo = mid;
            }
        } else if toward_white {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    best
}

fn pick_ansi(
    palette: &TerminalPalette,
    normal: usize,
    bright: usize,
    prefer_bright: bool,
    fallback: (u8, u8, u8),
) -> (u8, u8, u8) {
    let (first, second) = if prefer_bright {
        (bright, normal)
    } else {
        (normal, bright)
    };
    palette
        .ansi
        .get(first)
        .copied()
        .flatten()
        .or_else(|| palette.ansi.get(second).copied().flatten())
        .unwrap_or(fallback)
}

/// Synthesize a contrast-verified [`Theme`] from a terminal's reported
/// foreground, background, and ANSI 16-color palette.
///
/// Missing colors fall back to built-in dark or light palette defaults. All
/// text and semantic colors are adjusted along OKLab lightness to reach at
/// least `4.5:1` contrast against their effective background; dim/footer/border
/// colors target at least `3.0:1`.
pub fn synthesize_system_theme(palette: &TerminalPalette) -> Theme {
    const TEXT_CONTRAST: f64 = 4.5;
    const SUBTLE_CONTRAST: f64 = 3.0;

    let bg = palette.bg.unwrap_or_else(|| {
        if let Some(fg) = palette.fg
            && relative_luminance(fg) <= 0.179
        {
            (250, 250, 248)
        } else {
            (18, 20, 26)
        }
    });
    let is_light = crate::term::classify_background(bg) == Background::Light;
    let raw_fg = palette.fg.unwrap_or(if is_light {
        (34, 39, 46)
    } else {
        (226, 230, 236)
    });
    let fg = ensure_contrast(raw_fg, bg, TEXT_CONTRAST);

    let prefer_bright = !is_light;
    let (red_fb, green_fb, yellow_fb, blue_fb, magenta_fb, cyan_fb) = if is_light {
        (
            (190, 32, 48),
            (28, 132, 56),
            (156, 92, 0),
            (38, 84, 196),
            (112, 58, 178),
            (14, 110, 160),
        )
    } else {
        (
            (247, 118, 142),
            (115, 218, 138),
            (224, 175, 104),
            (122, 162, 247),
            (187, 154, 247),
            (125, 207, 255),
        )
    };

    let red_raw = pick_ansi(palette, 1, 9, prefer_bright, red_fb);
    let green_raw = pick_ansi(palette, 2, 10, prefer_bright, green_fb);
    let yellow_raw = pick_ansi(palette, 3, 11, prefer_bright, yellow_fb);
    let blue_raw = pick_ansi(palette, 4, 12, prefer_bright, blue_fb);
    let magenta_raw = pick_ansi(palette, 5, 13, prefer_bright, magenta_fb);
    let cyan_raw = pick_ansi(palette, 6, 14, prefer_bright, cyan_fb);

    let accent_fg = ensure_contrast(blue_raw, bg, TEXT_CONTRAST);
    let user_fg = ensure_contrast(green_raw, bg, TEXT_CONTRAST);
    let assistant_raw = mix_oklab(fg, blue_raw, 0.08);
    let assistant_fg = ensure_contrast(assistant_raw, bg, TEXT_CONTRAST);
    let tool_fg = ensure_contrast(magenta_raw, bg, TEXT_CONTRAST);
    let success_fg = ensure_contrast(green_raw, bg, TEXT_CONTRAST);
    let warning_fg = ensure_contrast(yellow_raw, bg, TEXT_CONTRAST);
    let error_fg = ensure_contrast(red_raw, bg, TEXT_CONTRAST);
    let status_fg = ensure_contrast(cyan_raw, bg, TEXT_CONTRAST);
    let link_fg = ensure_contrast(blue_raw, bg, TEXT_CONTRAST);

    let dim_base = mix_oklab(fg, bg, 0.42);
    let dim_fg = ensure_contrast(dim_base, bg, SUBTLE_CONTRAST);
    let thinking_fg = ensure_contrast(mix_oklab(fg, bg, 0.48), bg, SUBTLE_CONTRAST);
    let footer_fg = ensure_contrast(mix_oklab(fg, bg, 0.38), bg, SUBTLE_CONTRAST);
    let border_fg = ensure_contrast(mix_oklab(bg, fg, 0.32), bg, SUBTLE_CONTRAST);

    let code_block_bg = mix_oklab(bg, fg, if is_light { 0.06 } else { 0.07 });
    let code_block_fg = ensure_contrast(assistant_raw, code_block_bg, TEXT_CONTRAST);
    let code_inline_bg = mix_oklab(bg, fg, if is_light { 0.09 } else { 0.11 });
    let code_inline_fg = ensure_contrast(yellow_raw, code_inline_bg, TEXT_CONTRAST);
    let selection_bg = mix_oklab(bg, blue_raw, if is_light { 0.20 } else { 0.26 });
    let selection_fg = ensure_contrast(fg, selection_bg, TEXT_CONTRAST);
    let diff_add_bg = mix_oklab(bg, green_raw, if is_light { 0.12 } else { 0.16 });
    let diff_add_fg = ensure_contrast(green_raw, diff_add_bg, TEXT_CONTRAST);
    let diff_del_bg = mix_oklab(bg, red_raw, if is_light { 0.12 } else { 0.16 });
    let diff_del_fg = ensure_contrast(red_raw, diff_del_bg, TEXT_CONTRAST);

    let rgb = |(r, g, b): (u8, u8, u8)| Color::Rgb(r, g, b);

    Theme {
        color_depth: ColorDepth::TrueColor,
        base: Style::default().fg(rgb(fg)).bg(rgb(bg)),
        dim: Style::default().fg(rgb(dim_fg)),
        accent: Style::default()
            .fg(rgb(accent_fg))
            .add_modifier(Modifier::BOLD),
        user: Style::default()
            .fg(rgb(user_fg))
            .add_modifier(Modifier::BOLD),
        assistant: Style::default().fg(rgb(assistant_fg)),
        thinking: Style::default()
            .fg(rgb(thinking_fg))
            .add_modifier(Modifier::ITALIC),
        tool: Style::default().fg(rgb(tool_fg)),
        success: Style::default().fg(rgb(success_fg)),
        warning: Style::default().fg(rgb(warning_fg)),
        error: Style::default()
            .fg(rgb(error_fg))
            .add_modifier(Modifier::BOLD),
        border: Style::default().fg(rgb(border_fg)),
        selection: Style::default().fg(rgb(selection_fg)).bg(rgb(selection_bg)),
        footer: Style::default().fg(rgb(footer_fg)),
        status: Style::default().fg(rgb(status_fg)),
        code_block: Style::default()
            .fg(rgb(code_block_fg))
            .bg(rgb(code_block_bg)),
        code_inline: Style::default()
            .fg(rgb(code_inline_fg))
            .bg(rgb(code_inline_bg)),
        link: Style::default()
            .fg(rgb(link_fg))
            .add_modifier(Modifier::UNDERLINED),
        tool_diff_add: Style::default().fg(rgb(diff_add_fg)).bg(rgb(diff_add_bg)),
        tool_diff_del: Style::default().fg(rgb(diff_del_fg)).bg(rgb(diff_del_bg)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn as_rgb(color: Option<Color>) -> (u8, u8, u8) {
        match color {
            Some(Color::Rgb(r, g, b)) => (r, g, b),
            other => panic!("expected RGB color, got {other:?}"),
        }
    }

    fn assert_channel_close(a: (u8, u8, u8), b: (u8, u8, u8), tol: i16) {
        assert!(
            (i16::from(a.0) - i16::from(b.0)).abs() <= tol
                && (i16::from(a.1) - i16::from(b.1)).abs() <= tol
                && (i16::from(a.2) - i16::from(b.2)).abs() <= tol,
            "expected {a:?} close to {b:?} within {tol}"
        );
    }

    #[test]
    fn oklab_and_okhsl_roundtrip_primary_and_neutral_colors() {
        let samples = [
            (0, 0, 0),
            (255, 255, 255),
            (128, 128, 128),
            (220, 60, 60),
            (60, 190, 90),
            (50, 110, 230),
            (230, 190, 40),
        ];
        for rgb in samples {
            let lab = rgb_to_oklab(rgb);
            assert_channel_close(oklab_to_rgb(lab), rgb, 1);

            let lch = oklab_to_oklch(lab);
            assert_channel_close(oklab_to_rgb(oklch_to_oklab(lch)), rgb, 1);

            let hsl = rgb_to_okhsl(rgb);
            assert!((0.0..=1.0).contains(&hsl.h));
            assert!((0.0..=1.0).contains(&hsl.s));
            assert!((0.0..=1.0).contains(&hsl.l));
            assert_channel_close(okhsl_to_rgb(hsl), rgb, 2);
        }
    }

    #[test]
    fn wcag_contrast_ratio_matches_endpoints_and_symmetry() {
        let bw = contrast_ratio((0, 0, 0), (255, 255, 255));
        assert!((bw - 21.0).abs() < 0.01);
        assert!((contrast_ratio((255, 255, 255), (0, 0, 0)) - bw).abs() < 1e-9);
        assert!((contrast_ratio((40, 80, 120), (40, 80, 120)) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn synthesized_dark_terminal_theme_guarantees_readable_contrast() {
        // Deliberately dim ANSI colors against a dark background must be lifted.
        let mut ansi = [None; 16];
        ansi[1] = Some((90, 20, 20));
        ansi[2] = Some((20, 80, 30));
        ansi[3] = Some((80, 70, 15));
        ansi[4] = Some((25, 35, 110));
        ansi[5] = Some((75, 20, 95));
        ansi[6] = Some((15, 70, 85));
        let palette = TerminalPalette {
            fg: Some((120, 120, 130)),
            bg: Some((20, 22, 28)),
            ansi,
        };
        let theme = synthesize_system_theme(&palette);
        assert!(!theme.is_light());
        let bg = as_rgb(theme.base.bg);
        assert_eq!(bg, (20, 22, 28));

        for style in [
            theme.base,
            theme.accent,
            theme.user,
            theme.assistant,
            theme.tool,
            theme.success,
            theme.warning,
            theme.error,
            theme.status,
            theme.link,
        ] {
            let ratio = contrast_ratio(as_rgb(style.fg), bg);
            assert!(ratio >= 4.5, "text ratio too low: {ratio:.2} for {style:?}");
        }
        for style in [theme.dim, theme.thinking, theme.footer, theme.border] {
            let ratio = contrast_ratio(as_rgb(style.fg), bg);
            assert!(
                ratio >= 3.0,
                "subtle ratio too low: {ratio:.2} for {style:?}"
            );
        }
        assert!(contrast_ratio(as_rgb(theme.selection.fg), as_rgb(theme.selection.bg)) >= 4.5);
        assert!(contrast_ratio(as_rgb(theme.code_block.fg), as_rgb(theme.code_block.bg)) >= 4.5);
        assert!(contrast_ratio(as_rgb(theme.code_inline.fg), as_rgb(theme.code_inline.bg)) >= 4.5);
        assert!(
            contrast_ratio(
                as_rgb(theme.tool_diff_add.fg),
                as_rgb(theme.tool_diff_add.bg)
            ) >= 4.5
        );
        assert!(
            contrast_ratio(
                as_rgb(theme.tool_diff_del.fg),
                as_rgb(theme.tool_diff_del.bg)
            ) >= 4.5
        );
    }

    #[test]
    fn synthesized_light_terminal_theme_guarantees_readable_contrast() {
        // Deliberately pale ANSI colors against a light background must be darkened.
        let mut ansi = [None; 16];
        ansi[1] = Some((255, 190, 190));
        ansi[2] = Some((190, 250, 200));
        ansi[3] = Some((250, 240, 150));
        ansi[4] = Some((185, 205, 255));
        ansi[5] = Some((235, 190, 255));
        ansi[6] = Some((175, 240, 250));
        let palette = TerminalPalette {
            fg: Some((170, 170, 175)),
            bg: Some((248, 247, 244)),
            ansi,
        };
        let theme = synthesize_system_theme(&palette);
        assert!(theme.is_light());
        let bg = as_rgb(theme.base.bg);
        assert_eq!(bg, (248, 247, 244));

        for style in [
            theme.base,
            theme.accent,
            theme.user,
            theme.assistant,
            theme.tool,
            theme.success,
            theme.warning,
            theme.error,
            theme.status,
            theme.link,
        ] {
            let ratio = contrast_ratio(as_rgb(style.fg), bg);
            assert!(ratio >= 4.5, "text ratio too low: {ratio:.2} for {style:?}");
        }
        for style in [theme.dim, theme.thinking, theme.footer, theme.border] {
            let ratio = contrast_ratio(as_rgb(style.fg), bg);
            assert!(
                ratio >= 3.0,
                "subtle ratio too low: {ratio:.2} for {style:?}"
            );
        }
        assert!(contrast_ratio(as_rgb(theme.selection.fg), as_rgb(theme.selection.bg)) >= 4.5);
        assert!(contrast_ratio(as_rgb(theme.code_block.fg), as_rgb(theme.code_block.bg)) >= 4.5);
        assert!(contrast_ratio(as_rgb(theme.code_inline.fg), as_rgb(theme.code_inline.bg)) >= 4.5);
        assert!(
            contrast_ratio(
                as_rgb(theme.tool_diff_add.fg),
                as_rgb(theme.tool_diff_add.bg)
            ) >= 4.5
        );
        assert!(
            contrast_ratio(
                as_rgb(theme.tool_diff_del.fg),
                as_rgb(theme.tool_diff_del.bg)
            ) >= 4.5
        );
    }

    #[test]
    fn missing_palette_slots_fall_back_gracefully() {
        let empty = TerminalPalette::default();
        let dark_fallback = synthesize_system_theme(&empty);
        assert!(!dark_fallback.is_light());
        assert!(
            contrast_ratio(as_rgb(dark_fallback.base.fg), as_rgb(dark_fallback.base.bg)) >= 4.5
        );

        // Dark fg without explicit bg infers a light background to stay readable.
        let light_hint = TerminalPalette {
            fg: Some((20, 24, 30)),
            bg: None,
            ansi: [None; 16],
        };
        let inferred_light = synthesize_system_theme(&light_hint);
        assert!(inferred_light.is_light());
        assert!(
            contrast_ratio(
                as_rgb(inferred_light.base.fg),
                as_rgb(inferred_light.base.bg)
            ) >= 4.5
        );

        let probe = StartupProbeResult {
            fg_rgb: Some((230, 230, 230)),
            bg_rgb: Some((16, 18, 24)),
            ..StartupProbeResult::default()
        };
        let from_probe = TerminalPalette::from_probe(&probe);
        assert_eq!(from_probe.fg, probe.fg_rgb);
        assert_eq!(from_probe.bg, probe.bg_rgb);
        assert_eq!(
            Theme::from_terminal_palette(&from_probe),
            synthesize_system_theme(&from_probe)
        );
    }

    #[test]
    fn theme_pair_and_extended_osc11_specs_resolve_consistently() {
        use crate::theme::{ThemePair, parse_osc11_background};

        let default_pair = ThemePair::from_options(None, Some("  "));
        assert_eq!(default_pair.theme_for(Background::Light), "light");
        assert_eq!(default_pair.theme_for(Background::Dark), "dark");

        let custom = ThemePair::new("day-theme", "night-theme");
        assert_eq!(custom.theme_for(Background::Light), "day-theme");
        assert_eq!(custom.theme_for(Background::Dark), "night-theme");

        // 1-, 2-, 3-, 4-digit rgb:/rgba: and #rrggbb/#rrrrggggbbbb specs.
        assert_eq!(
            parse_osc11_background("\x1b]11;rgb:f/f/f\x07"),
            Some(Background::Light)
        );
        assert_eq!(
            parse_osc11_background("\x1b]11;rgb:0/0/0\x1b\\"),
            Some(Background::Dark)
        );
        assert_eq!(
            parse_osc11_background("\x1b]11;rgb:fff/fff/fff\x07"),
            Some(Background::Light)
        );
        assert_eq!(
            parse_osc11_background("\x1b]11;rgba:10/10/10/ff\x07"),
            Some(Background::Dark)
        );
        assert_eq!(
            parse_osc11_background("\x1b]11;#f8f8f8\x07"),
            Some(Background::Light)
        );
        assert_eq!(
            parse_osc11_background("\x1b]11;#101012121818\x07"),
            Some(Background::Dark)
        );
        assert_eq!(
            parse_osc11_background("\x1b]11;rgba:ffff/ffff/ffff\x07"),
            None
        );
        assert_eq!(parse_osc11_background("rgb:ffff/ffff/ffff/ffff"), None);
    }
}
