//! Matchers over painted egui shapes, shared by unit tests and kittests.

use egui::{Color32, Rect, Shape};

/// Whether `shape` strokes an outline around `rect`: of `color` when given,
/// otherwise of any visible colour.
pub fn outlines(shape: &Shape, rect: Rect, color: Option<Color32>) -> bool {
    match shape {
        Shape::Rect(painted) => {
            !painted.stroke.is_empty()
                && color.is_none_or(|color| painted.stroke.color == color)
                && painted.rect.expand(1.0).contains_rect(rect)
                && (painted.rect.size() - rect.size()).length() < 16.0
        }
        Shape::Vec(shapes) => shapes.iter().any(|shape| outlines(shape, rect, color)),
        _ => false,
    }
}

/// Collect the colours `shape` paints the text `label` in, one per section.
pub fn text_colors(shape: &Shape, label: &str, colors: &mut Vec<Color32>) {
    match shape {
        Shape::Text(text) if text.galley.job.text == label => {
            for section in &text.galley.job.sections {
                colors.push(text.override_text_color.unwrap_or_else(|| {
                    if section.format.color == Color32::PLACEHOLDER {
                        text.fallback_color
                    } else {
                        section.format.color
                    }
                }));
            }
        }
        Shape::Vec(shapes) => shapes
            .iter()
            .for_each(|shape| text_colors(shape, label, colors)),
        _ => {}
    }
}
