//! Loads the Mac's own fonts for egui.
//!
//! The system font is one variable file, and egui can only show its default weight. So the weights
//! that are needed are taken out of it here, at start, as fonts of their own.

use egui::{FontData, FontDefinitions, FontFamily};
use kurbo::BezPath;
use skrifa::instance::{LocationRef, Size};
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::raw::TableProvider;
use skrifa::{FontRef, GlyphId, MetadataProvider};
use write_fonts::tables::cmap::Cmap;
use write_fonts::tables::glyf::{GlyfLocaBuilder, Glyph, SimpleGlyph};
use write_fonts::tables::head::Head;
use write_fonts::tables::hhea::Hhea;
use write_fonts::tables::hmtx::{Hmtx, LongMetric};
use write_fonts::tables::maxp::Maxp;
use write_fonts::FontBuilder;

const SYSTEM_FONT: &str = "/System/Library/Fonts/SFNS.ttf";
/// The system font's design for small text.
const TEXT_OPTICAL_SIZE: f32 = 17.0;
/// Characters taken out in the right weight. Others come from the unchanged file.
const CHARACTERS: [std::ops::RangeInclusive<u32>; 9] = [
    0x20..=0x7E,
    0xA0..=0x17F,
    0x370..=0x45F,
    0x2010..=0x2044,
    0x20AC..=0x20BF,
    0x2122..=0x2122,
    0x2190..=0x2199,
    0x21E7..=0x21E7,
    0x2303..=0x232B,
];

pub fn definitions(semibold: FontFamily, icons: FontFamily) -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    let builtin = fonts.families[&FontFamily::Proportional].clone();
    let (mut regular_list, mut semibold_list) = (Vec::new(), Vec::new());
    let mut add = |name: &str, data: FontData, lists: &mut [&mut Vec<String>]| {
        fonts.font_data.insert(name.into(), data);
        for list in lists {
            list.push(name.into());
        }
    };
    if let Ok(file) = std::fs::read(SYSTEM_FONT) {
        if let Some(font) = instance(&file, 400.0) {
            add("system", FontData::from_owned(font), &mut [&mut regular_list]);
        }
        if let Some(font) = instance(&file, 600.0) {
            add("system_semibold", FontData::from_owned(font), &mut [&mut semibold_list]);
        }
        add("system_full", FontData::from_owned(file), &mut [&mut regular_list, &mut semibold_list]);
    }
    for (name, path) in [
        ("bangla", "/System/Library/Fonts/KohinoorBangla.ttc"),
        ("devanagari", "/System/Library/Fonts/Kohinoor.ttc"),
    ] {
        if let Ok(file) = std::fs::read(path) {
            add(name, FontData::from_owned(file), &mut [&mut regular_list, &mut semibold_list]);
        }
    }
    add("icons", egui_phosphor::Variant::Regular.font_data(), &mut []);
    let mut icon_list = vec!["icons".to_owned()];
    for list in [&mut regular_list, &mut semibold_list, &mut icon_list] {
        list.extend(builtin.iter().cloned());
    }
    fonts.families.insert(FontFamily::Proportional, regular_list);
    fonts.families.insert(semibold, semibold_list);
    fonts.families.insert(icons, icon_list);
    fonts
}

/// A plain font with one weight of a variable font.
fn instance(file: &[u8], weight: f32) -> Option<Vec<u8>> {
    let font = FontRef::new(file).ok()?;
    let location = font.axes().location([("wght", weight), ("opsz", TEXT_OPTICAL_SIZE)]);
    let location = LocationRef::from(&location);
    let (charmap, outlines) = (font.charmap(), font.outline_glyphs());
    let advances = font.glyph_metrics(Size::unscaled(), location);
    let metrics = font.metrics(Size::unscaled(), location);

    let mut glyphs = GlyfLocaBuilder::new();
    let mut widths = Vec::new();
    let mut mappings = Vec::new();
    let mut add = |id: GlyphId| -> Option<()> {
        let mut pen = Pen(BezPath::new());
        outlines.get(id)?.draw(DrawSettings::unhinted(Size::unscaled(), location), &mut pen).ok()?;
        let glyph = if pen.0.elements().is_empty() {
            Glyph::Empty
        } else {
            Glyph::Simple(SimpleGlyph::from_bezpath(&pen.0).ok()?)
        };
        let side = match &glyph {
            Glyph::Simple(g) => g.bbox.x_min,
            _ => 0,
        };
        glyphs.add_glyph(&glyph).ok()?;
        widths.push(LongMetric::new(advances.advance_width(id)?.round() as u16, side));
        Some(())
    };
    add(GlyphId::new(0))?;
    for c in CHARACTERS.into_iter().flatten().filter_map(char::from_u32) {
        // A character that cannot be taken out is left to the next font.
        if let Some(id) = charmap.map(c) {
            if add(id).is_some() {
                mappings.push((c, GlyphId::new(mappings.len() as u32 + 1)));
            }
        }
    }

    let (glyf, loca, format) = glyphs.build();
    let count = widths.len() as u16;
    let head = font.head().ok()?;
    let mut builder = FontBuilder::new();
    let new_head = Head {
        units_per_em: head.units_per_em(),
        x_min: head.x_min(),
        y_min: head.y_min(),
        x_max: head.x_max(),
        y_max: head.y_max(),
        index_to_loc_format: format as i16,
        ..Default::default()
    };
    let hhea = Hhea {
        ascender: (metrics.ascent.round() as i16).into(),
        descender: (metrics.descent.round() as i16).into(),
        line_gap: (metrics.leading.round() as i16).into(),
        number_of_h_metrics: count,
        ..Default::default()
    };
    builder.add_table(&new_head).ok()?;
    builder.add_table(&hhea).ok()?;
    builder.add_table(&Maxp { num_glyphs: count, ..Default::default() }).ok()?;
    builder.add_table(&Hmtx::new(widths, Vec::new())).ok()?;
    builder.add_table(&Cmap::from_mappings(mappings).ok()?).ok()?;
    builder.add_table(&glyf).ok()?;
    builder.add_table(&loca).ok()?;
    Some(builder.build())
}

struct Pen(BezPath);

impl OutlinePen for Pen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.move_to((x, y));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.0.line_to((x, y));
    }
    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        self.0.quad_to((cx, cy), (x, y));
    }
    fn curve_to(&mut self, ax: f32, ay: f32, bx: f32, by: f32, x: f32, y: f32) {
        self.0.curve_to((ax, ay), (bx, by), (x, y));
    }
    fn close(&mut self) {
        self.0.close_path();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_system_font_has_both_weights_with_every_character_the_ui_uses() {
        let file = std::fs::read(SYSTEM_FONT).expect("system font");
        let fonts = [400.0, 600.0].map(|w| instance(&file, w).expect("instance"));
        let [regular, bold] = [&fonts[0], &fonts[1]].map(|f| FontRef::new(f).expect("readable"));
        for c in "Agé×·…’⌃⌘⇧⌥⌫⌥€".chars() {
            assert!(regular.charmap().map(c).is_some(), "{c}");
        }
        let width = |f: &FontRef| {
            let id = f.charmap().map('m').expect("m");
            f.glyph_metrics(Size::unscaled(), LocationRef::default()).advance_width(id)
        };
        assert!(width(&bold) > width(&regular));
    }
}
