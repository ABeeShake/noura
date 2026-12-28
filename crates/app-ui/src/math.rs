//! LaTeX formula rendering backed by `latex-rust` SVG artwork rasterized
//! through `app-ui`'s existing `resvg`/`tiny-skia` pipeline into cached egui
//! textures.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use editor_egui::{MathMetrics, MathRenderer};
use egui::{Color32, ColorImage, Rect, TextureHandle, TextureOptions, Ui, pos2, vec2};
use latex_rust::{
    BoxContent, Color as LatexColor, Dim, MathBox, MathFont, MathNode, MathStyle, MatrixStyle,
    SvgOptions,
};
use resvg::{tiny_skia, usvg};

const MAX_CACHE_ENTRIES: usize = 256;
const MAX_TEXTURE_DIM: u32 = 4096;
const DARK_MODE_ALPHA_GAMMA: f32 = 0.58;
/// Extra vertical gap (in em) added between rows of tight AMS alignment
/// environments (`align`, `align*`, `gather`, etc.) on top of `latex-rust`'s
/// default `0.2em` `row_sep`, bringing it to `0.5em`.
const ALIGN_EXTRA_ROW_GAP_NUM: i64 = 3;
const ALIGN_EXTRA_ROW_GAP_DEN: i64 = 10;

fn math_font() -> Option<&'static MathFont> {
    static FONT: OnceLock<Option<MathFont>> = OnceLock::new();
    FONT.get_or_init(|| MathFont::stix_two_math().ok()).as_ref()
}

fn dim_to_f32(dim: &Dim) -> f32 {
    f32::from_bits(dim.to_ieee32_bits())
}

fn has_tight_align_env(node: &MathNode) -> bool {
    match node {
        MathNode::Matrix(style, _, _) => matches!(
            style,
            MatrixStyle::Align
                | MatrixStyle::AlignStar
                | MatrixStyle::Alignat
                | MatrixStyle::AlignatStar
                | MatrixStyle::Split
                | MatrixStyle::Eqnarray
                | MatrixStyle::EqnarrayStar
                | MatrixStyle::Gather
                | MatrixStyle::GatherStar
                | MatrixStyle::Multline
                | MatrixStyle::MultlineStar
        ),
        MathNode::Row(items) => items.iter().any(has_tight_align_env),
        _ => false,
    }
}

fn widen_align_row_gaps(bx: &mut MathBox) {
    let extra = Dim::ratio(ALIGN_EXTRA_ROW_GAP_NUM, ALIGN_EXTRA_ROW_GAP_DEN);
    match &mut bx.content {
        BoxContent::VList(children) if bx.shift.is_zero() => {
            let mut added = Dim::zero();
            for child in children {
                if matches!(child.content, BoxContent::Empty)
                    && child.width.is_zero()
                    && child.height.is_zero()
                    && !child.depth.is_zero()
                {
                    child.depth = &child.depth + &extra;
                    added = &added + &extra;
                }
            }
            if !added.is_zero() {
                bx.depth = &bx.depth + &added;
            }
        }
        BoxContent::HList(children) => {
            let mut max_depth = bx.depth.clone();
            for child in children {
                widen_align_row_gaps(child);
                max_depth = max_depth.max(&(&child.depth - &child.shift));
            }
            bx.depth = max_depth;
        }
        BoxContent::Color(_, inner)
        | BoxContent::BackColor(_, inner)
        | BoxContent::Frame { inner, .. } => {
            widen_align_row_gaps(inner);
            bx.depth = bx.depth.max(&inner.depth);
        }
        _ => {}
    }
}

fn scan_top_level_breaks(src: &str) -> (bool, bool) {
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut brace_depth = 0usize;
    let mut env_depth = 0usize;
    let mut has_cr = false;
    let mut has_amp = false;

    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'{' => {
                brace_depth += 1;
                i += 1;
            }
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                i += 1;
            }
            b'&' => {
                if brace_depth == 0 && env_depth == 0 {
                    has_amp = true;
                }
                i += 1;
            }
            b'\\' => {
                if bytes.get(i + 1) == Some(&b'\\') {
                    if brace_depth == 0 && env_depth == 0 {
                        has_cr = true;
                    }
                    i += 2;
                } else if bytes[i..].starts_with(b"\\begin{") {
                    env_depth += 1;
                    i = bytes[i + 7..]
                        .iter()
                        .position(|&b| b == b'}')
                        .map_or(bytes.len(), |end| i + 7 + end + 1);
                } else if bytes[i..].starts_with(b"\\end{") {
                    env_depth = env_depth.saturating_sub(1);
                    i = bytes[i + 5..]
                        .iter()
                        .position(|&b| b == b'}')
                        .map_or(bytes.len(), |end| i + 5 + end + 1);
                } else if bytes.get(i + 1).is_some_and(u8::is_ascii_alphabetic) {
                    i += 2;
                    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                } else if i + 1 < bytes.len() {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }

    (has_cr, has_amp)
}

fn parse_and_layout(latex: &str, display: bool) -> Option<MathBox> {
    let trimmed = latex.trim();
    if trimmed.is_empty() {
        return None;
    }
    let font = math_font()?;
    let ast = match latex_rust::parse(trimmed) {
        Ok(ast) => ast,
        Err(_) if display => {
            let (has_cr, has_amp) = scan_top_level_breaks(trimmed);
            if !has_cr && !has_amp {
                return None;
            }
            let env = if has_amp { "aligned" } else { "gathered" };
            let wrapped = format!("\\begin{{{env}}}\n{trimmed}\n\\end{{{env}}}");
            match latex_rust::parse(&wrapped) {
                Ok(ast) => ast,
                Err(_) => {
                    let body = trimmed.trim_end().strip_suffix(r"\\")?.trim_end();
                    let wrapped = format!("\\begin{{{env}}}\n{body}\n\\end{{{env}}}");
                    latex_rust::parse(&wrapped).ok()?
                }
            }
        }
        Err(_) => return None,
    };
    let style = if display {
        MathStyle::Display
    } else {
        MathStyle::Text
    };
    let mut bx = latex_rust::layout(&ast, font, style).ok()?;
    if has_tight_align_env(&ast) {
        widen_align_row_gaps(&mut bx);
    }
    Some(bx)
}

fn latex_color(color: Color32) -> LatexColor {
    let [r, g, b, _] = color.to_srgba_unmultiplied();
    LatexColor::rgb(r, g, b)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SvgCacheKey {
    latex: String,
    display: bool,
    color: [u8; 4],
    font_size_bits: u32,
    ppi_bits: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MeasureCacheKey {
    latex: String,
    display: bool,
    font_size_bits: u32,
}

/// Renders `latex-rust` SVG artwork via `resvg`/`tiny-skia` into cached egui textures.
#[derive(Default)]
pub struct SvgMathRenderer {
    cache: Mutex<HashMap<SvgCacheKey, Option<TextureHandle>>>,
    measure_cache: Mutex<HashMap<MeasureCacheKey, Option<MathMetrics>>>,
}

impl SvgMathRenderer {
    pub fn new() -> Self {
        Self::default()
    }

    fn measure_uncached(latex: &str, display: bool, font_size: f32) -> Option<MathMetrics> {
        if !font_size.is_finite() || font_size <= 0.0 {
            return None;
        }
        let bx = parse_and_layout(latex, display)?;
        let font = math_font()?;
        let options = SvgOptions {
            font_size_pt: Dim::from_ieee32_bits(font_size.to_bits()),
            color: LatexColor::rgb(255, 255, 255),
            display,
        };
        let image = latex_rust::render_svg_with_metrics(&bx, font, &options).ok()?;
        let width = dim_to_f32(&image.width_pt);
        let height = dim_to_f32(&image.height_pt);
        let ascent = dim_to_f32(&image.baseline_pt).max(0.0);
        let descent = (height - ascent).max(0.0);
        if !width.is_finite()
            || !height.is_finite()
            || !ascent.is_finite()
            || !descent.is_finite()
            || width <= 0.0
            || height <= 0.0
        {
            return None;
        }
        Some(MathMetrics {
            width,
            ascent,
            descent,
        })
    }

    fn rasterize(
        latex: &str,
        display: bool,
        font_size: f32,
        color: Color32,
        ppi: f32,
    ) -> Option<(tiny_skia::Pixmap, u32, u32)> {
        let bx = parse_and_layout(latex, display)?;
        let font = math_font()?;
        let options = SvgOptions {
            font_size_pt: Dim::from_ieee32_bits(font_size.to_bits()),
            color: latex_color(color),
            display,
        };
        let image = latex_rust::render_svg_with_metrics(&bx, font, &options).ok()?;
        let tree = usvg::Tree::from_str(&image.svg, &usvg::Options::default()).ok()?;
        let source = tree.size();
        if source.width() <= 0.0 || source.height() <= 0.0 {
            return None;
        }
        let w_pt = dim_to_f32(&image.width_pt);
        let h_pt = dim_to_f32(&image.height_pt);
        let target_w = (w_pt * ppi).round().clamp(1.0, MAX_TEXTURE_DIM as f32) as u32;
        let target_h = (h_pt * ppi).round().clamp(1.0, MAX_TEXTURE_DIM as f32) as u32;
        let mut pixmap = tiny_skia::Pixmap::new(target_w, target_h)?;
        let scale_x = target_w as f32 / source.width();
        let scale_y = target_h as f32 / source.height();
        resvg::render(
            &tree,
            tiny_skia::Transform::from_scale(scale_x, scale_y),
            &mut pixmap.as_mut(),
        );
        boost_light_ink_alpha(&mut pixmap);
        Some((pixmap, target_w, target_h))
    }
}

/// Lift coverage alpha for bright glyphs on dark backgrounds so thin serif
/// strokes stay as crisp and bright as prose text (matching font gamma curves).
fn boost_light_ink_alpha(pixmap: &mut tiny_skia::Pixmap) {
    for px in pixmap.data_mut().as_chunks_mut::<4>().0 {
        let a_u8 = px[3];
        if a_u8 == 0 || a_u8 == 255 {
            continue;
        }
        let a = f32::from(a_u8) / 255.0;
        let r = (f32::from(px[0]) / f32::from(a_u8)).min(1.0);
        let g = (f32::from(px[1]) / f32::from(a_u8)).min(1.0);
        let b = (f32::from(px[2]) / f32::from(a_u8)).min(1.0);
        let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        if luma <= 0.5 {
            continue;
        }
        let strength = ((luma - 0.5) / 0.25).clamp(0.0, 1.0);
        let boosted_a = a + strength * (a.powf(DARK_MODE_ALPHA_GAMMA) - a);
        let new_a = (boosted_a * 255.0).round().clamp(0.0, 255.0) as u8;
        let scale = f32::from(new_a);
        px[0] = (r * scale).round().clamp(0.0, scale) as u8;
        px[1] = (g * scale).round().clamp(0.0, scale) as u8;
        px[2] = (b * scale).round().clamp(0.0, scale) as u8;
        px[3] = new_a;
    }
}

impl MathRenderer for SvgMathRenderer {
    fn measure(&self, latex: &str, display: bool, font_size: f32) -> Option<MathMetrics> {
        let key = MeasureCacheKey {
            latex: latex.to_owned(),
            display,
            font_size_bits: font_size.to_bits(),
        };
        let mut cache = self.measure_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache.get(&key) {
            return *entry;
        }
        let measured = Self::measure_uncached(latex, display, font_size);
        if cache.len() >= MAX_CACHE_ENTRIES {
            cache.clear();
        }
        cache.insert(key, measured);
        measured
    }

    fn show(
        &self,
        ui: &mut Ui,
        latex: &str,
        display: bool,
        font_size: f32,
        color: Color32,
        rect: Rect,
    ) {
        let ppi = ui.ctx().pixels_per_point().max(1.0);
        let key = SvgCacheKey {
            latex: latex.to_owned(),
            display,
            color: color.to_srgba_unmultiplied(),
            font_size_bits: font_size.to_bits(),
            ppi_bits: ppi.to_bits(),
        };
        let texture = {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.get(&key) {
                entry.clone()
            } else {
                let built =
                    Self::rasterize(latex, display, font_size, color, ppi).map(|(pixmap, w, h)| {
                        let image = ColorImage::from_rgba_premultiplied(
                            [w as usize, h as usize],
                            pixmap.data(),
                        );
                        ui.ctx()
                            .load_texture("noura_math_svg", image, TextureOptions::LINEAR)
                    });
                if cache.len() >= MAX_CACHE_ENTRIES {
                    cache.clear();
                }
                cache.insert(key, built.clone());
                built
            }
        };
        if let Some(texture) = texture {
            let [tw, th] = texture.size();
            let tex_size = vec2(tw as f32 / ppi, th as f32 / ppi);
            let paint_rect = if (rect.width() - tex_size.x).abs() <= 1.5
                && (rect.height() - tex_size.y).abs() <= 1.5
            {
                let origin = pos2(
                    (rect.min.x * ppi).round() / ppi,
                    (rect.min.y * ppi).round() / ppi,
                );
                Rect::from_min_size(origin, tex_size)
            } else {
                rect
            };
            ui.painter().image(
                texture.id(),
                paint_rect,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORMULAS: [(&str, bool); 6] = [
        ("x^2 + y^2 = z^2", false),
        ("e^{i\\pi} + 1 = 0", false),
        ("\\frac{-b \\pm \\sqrt{b^2 - 4ac}}{2a}", true),
        (
            "\\int_0^\\infty e^{-x^2}\\,dx = \\frac{\\sqrt{\\pi}}{2}",
            true,
        ),
        (
            "\\sum_{n=1}^\\infty \\frac{1}{n^2} = \\frac{\\pi^2}{6}",
            true,
        ),
        ("\\begin{pmatrix} a & b \\\\ c & d \\end{pmatrix}", true),
    ];

    #[test]
    fn measures_valid_formulas_and_rejects_invalid_latex() {
        let svg = SvgMathRenderer::new();
        for (latex, display) in FORMULAS {
            let metrics = svg.measure(latex, display, 16.0).expect("svg measure");
            assert!(metrics.width > 0.0 && metrics.height() > 0.0, "{latex}");
        }
        for bad in ["", "   ", "\\frac{1", "\\unknowncmd{x}"] {
            assert_eq!(svg.measure(bad, false, 14.0), None, "{bad:?}");
        }
    }

    #[test]
    fn light_ink_alpha_boost_brightens_dark_mode_edges_only() {
        let mut pixmap = tiny_skia::Pixmap::new(4, 1).unwrap();
        let pixels = [
            [0, 0, 0, 0],
            [246, 247, 244, 255],
            [123, 124, 122, 128], // premultiplied #f6f7f4 at a=128
            [17, 15, 15, 128],    // premultiplied #211d1d at a=128
        ];
        pixmap.data_mut().copy_from_slice(pixels.as_flattened());
        boost_light_ink_alpha(&mut pixmap);
        let out = pixmap.data().as_chunks::<4>().0;
        assert_eq!(out[0], [0, 0, 0, 0]);
        assert_eq!(out[1], [246, 247, 244, 255]);
        assert!(
            out[2][3] > 155,
            "expected light edge boost, got {:?}",
            out[2]
        );
        assert!(out[2][0] <= out[2][3] && out[2][1] <= out[2][3] && out[2][2] <= out[2][3]);
        assert_eq!(out[3], [17, 15, 15, 128]);
    }

    #[test]
    fn multiline_and_align_environments_render() {
        let svg = SvgMathRenderer::new();
        let cases = [
            "\\begin{align}\na &= b \\\\\nc &= d\n\\end{align}",
            "\\begin{align*}\nf(x) &= x^2 + 2x + 1 \\\\\n&= (x + 1)^2\n\\end{align*}",
            "\\begin{aligned}\nx &= 1 \\\\\ny &= 2\n\\end{aligned}",
            "\\begin{gather}\na = b \\\\\nc = d\n\\end{gather}",
            "\\begin{cases}\nx & x \\ge 0 \\\\\n-x & x < 0\n\\end{cases}",
            "a = b \\\\\nc = d",
            "a &= b \\\\\nc &= d",
            "a = b \\\\\nc = d \\\\",
        ];
        for latex in cases {
            let metrics = svg
                .measure(latex, true, 16.0)
                .unwrap_or_else(|| panic!("svg measure failed for {latex:?}"));
            assert!(metrics.width > 0.0 && metrics.height() > 0.0, "{latex:?}");
            assert!(
                SvgMathRenderer::rasterize(
                    latex,
                    true,
                    16.0,
                    Color32::from_rgb(246, 247, 244),
                    2.0,
                )
                .is_some(),
                "svg rasterize failed for {latex:?}"
            );
        }

        // Non-top-level breaks, comments, and escaped symbols are ignored.
        assert_eq!(scan_top_level_breaks(r"a \& b"), (false, false));
        assert_eq!(scan_top_level_breaks(r"\{x\}"), (false, false));
        assert_eq!(scan_top_level_breaks("x % \\\\ &\ny"), (false, false));
        assert_eq!(
            scan_top_level_breaks(r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}"),
            (false, false)
        );
        assert_eq!(scan_top_level_breaks("a = b \\\\\nc = d"), (true, false));
        assert_eq!(scan_top_level_breaks("a &= b \\\\\nc &= d"), (true, true));
    }

    #[test]
    fn align_environment_adds_extra_row_spacing_without_affecting_matrices() {
        let svg = SvgMathRenderer::new();
        let font = math_font().expect("stix math font");
        let font_size = 20.0f32;
        let options = SvgOptions {
            font_size_pt: Dim::from_ieee32_bits(font_size.to_bits()),
            color: LatexColor::rgb(255, 255, 255),
            display: true,
        };

        let align_src = "\\begin{align}\na &= b \\\\\nc &= d\n\\end{align}";
        let align_ast = latex_rust::parse(align_src).expect("parse align");
        let align_raw = latex_rust::layout(&align_ast, font, MathStyle::Display).expect("layout");
        let align_raw_img =
            latex_rust::render_svg_with_metrics(&align_raw, font, &options).expect("svg");
        let align_raw_h = dim_to_f32(&align_raw_img.height_pt);
        let align_measured = svg.measure(align_src, true, font_size).expect("measure");
        let delta = align_measured.height() - align_raw_h;
        assert!(
            (delta - 6.0).abs() < 0.5,
            "expected ~6.0pt extra row spacing for 2-row align, got {delta} (raw {align_raw_h}, measured {})",
            align_measured.height()
        );

        let mat_src = "\\begin{pmatrix} a & b \\\\ c & d \\end{pmatrix}";
        let mat_ast = latex_rust::parse(mat_src).expect("parse matrix");
        let mat_raw = latex_rust::layout(&mat_ast, font, MathStyle::Display).expect("layout");
        let mat_raw_img =
            latex_rust::render_svg_with_metrics(&mat_raw, font, &options).expect("svg");
        let mat_raw_h = dim_to_f32(&mat_raw_img.height_pt);
        let mat_measured = svg.measure(mat_src, true, font_size).expect("measure");
        assert!(
            (mat_measured.height() - mat_raw_h).abs() < 0.01,
            "matrix height should be unchanged: raw {mat_raw_h}, measured {}",
            mat_measured.height()
        );
    }

    #[test]
    fn renders_without_panicking_in_light_and_dark_mode() {
        let ctx = egui::Context::default();
        let svg = SvgMathRenderer::new();
        for color in [
            Color32::from_rgb(33, 29, 29),
            Color32::from_rgb(246, 247, 244),
        ] {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                for (latex, display) in FORMULAS {
                    let metrics = svg.measure(latex, display, 16.0).unwrap();
                    let rect =
                        Rect::from_min_size(pos2(0.0, 0.0), vec2(metrics.width, metrics.height()));
                    svg.show(ui, latex, display, 16.0, color, rect);
                }
            });
            output.textures_delta.clear();
        }
    }
}
