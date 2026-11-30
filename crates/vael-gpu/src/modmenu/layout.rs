use super::{Right, View};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Font {
    Body,
    Title,
    Symbol,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Shape {
    Rect { at: [f32; 4], colour: [f32; 4] },
    Text { x: f32, y: f32, font: Font, text: String, colour: [f32; 4] },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Geometry {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) w: f32,
    pub(crate) header: f32,
    pub(crate) sub: f32,
    pub(crate) row: f32,
    pub(crate) pad: f32,
    pub(crate) body_px: u32,
    pub(crate) title_px: u32,
}

pub(crate) const TICK: &str = "\u{2714}";
pub(crate) const HEADER_COLOURS: [[f32; 3]; 5] = [
    [0x2E as f32 / 255.0, 0x6B as f32 / 255.0, 0xD8 as f32 / 255.0],
    [0xC8 as f32 / 255.0, 0x32 as f32 / 255.0, 0x3C as f32 / 255.0],
    [0x2E as f32 / 255.0, 0x9E as f32 / 255.0, 0x50 as f32 / 255.0],
    [0x7B as f32 / 255.0, 0x3F as f32 / 255.0, 0xC4 as f32 / 255.0],
    [0xE0 as f32 / 255.0, 0x7A as f32 / 255.0, 0x1F as f32 / 255.0],
];
const WHITE: [f32; 4] = [1.0, 1.0, 1.0, 1.0];
const ROWS_BACK: [f32; 4] = [0.0, 0.0, 0.0, 0.70];
const SUB_BACK: [f32; 4] = [0.04, 0.04, 0.05, 0.90];
const SELECTED: [f32; 4] = [0.60, 0.60, 0.62, 0.42];

pub(crate) fn geometry(view: &View, width: u32, height: u32) -> Geometry {
    let scale = [0.85, 1.0, 1.2][view.size.min(2)];
    let (fw, fh) = (width as f32, height as f32);
    let w = (fw * 0.22 * scale).round().max(160.0).min(fw);
    let header = (fh * 0.085 * scale).round().max(24.0);
    let sub = (fh * 0.032 * scale).round().max(12.0);
    let row = (fh * 0.03 * scale).round().max(12.0);
    let margin = (fw * 0.02).round();
    let x = if view.side == 1 { (fw - w - margin).max(0.0) } else { margin.min((fw - w).max(0.0)) };
    let y = (fh * 0.05).round();
    Geometry {
        x,
        y,
        w,
        header,
        sub,
        row,
        pad: (row * 0.4).round(),
        body_px: (row * 0.6).round().max(8.0) as u32,
        title_px: (header * 0.58).round().max(12.0) as u32,
    }
}

fn fit(text: &str, room: f32, font: Font, measure: &dyn Fn(Font, &str) -> f32) -> String {
    if measure(font, text) <= room {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    for n in (0..chars.len()).rev() {
        let s: String = chars[..n].iter().collect::<String>().trim_end().to_owned() + "...";
        if measure(font, &s) <= room {
            return s;
        }
    }
    String::new()
}

pub(crate) fn wrap(text: &str, room: f32, font: Font, measure: &dyn Fn(Font, &str) -> f32) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let tried = if line.is_empty() { word.to_owned() } else { format!("{line} {word}") };
        if measure(font, &tried) <= room || line.is_empty() {
            line = tried;
        } else {
            lines.push(std::mem::take(&mut line));
            line = word.to_owned();
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines.into_iter().map(|l| fit(&l, room, font, measure)).collect()
}

pub(crate) fn layout(
    view: &View,
    width: u32,
    height: u32,
    measure: &dyn Fn(Font, &str) -> f32,
    line: &dyn Fn(Font) -> f32,
) -> Vec<Shape> {
    let g = geometry(view, width, height);
    let accent = HEADER_COLOURS[view.colour % HEADER_COLOURS.len()];
    let accent = [accent[0], accent[1], accent[2], 1.0];
    let mut out = Vec::new();
    let rect = |out: &mut Vec<Shape>, x: f32, y: f32, w: f32, h: f32, colour: [f32; 4]| {
        out.push(Shape::Rect { at: [x.round(), y.round(), w.round(), h.round()], colour });
    };
    let text = |out: &mut Vec<Shape>, x: f32, top: f32, h: f32, font: Font, s: String, colour: [f32; 4]| {
        if !s.is_empty() {
            out.push(Shape::Text { x: x.round(), y: (top + (h - line(font)) / 2.0).round(), font, text: s, colour });
        }
    };
    let inner = g.w - 2.0 * g.pad;
    rect(&mut out, g.x, g.y, g.w, g.header, accent);
    let title = fit(&view.title, inner, Font::Title, measure);
    text(&mut out, g.x + g.pad, g.y, g.header, Font::Title, title, WHITE);
    let mut y = g.y + g.header;
    rect(&mut out, g.x, y, g.w, g.sub, SUB_BACK);
    let count = format!("{}/{}", view.position.0, view.position.1);
    let count_w = measure(Font::Body, &count);
    text(&mut out, g.x + g.w - g.pad - count_w, y, g.sub, Font::Body, count, WHITE);
    let caption = fit(&view.caption, inner - count_w - g.pad, Font::Body, measure);
    text(&mut out, g.x + g.pad, y, g.sub, Font::Body, caption, WHITE);
    y += g.sub;
    rect(&mut out, g.x, y, g.w, g.row * view.rows.len() as f32, ROWS_BACK);
    let stroke = (g.row / 16.0).round().max(1.0);
    for r in &view.rows {
        if r.selected {
            rect(&mut out, g.x, y, g.w, g.row, SELECTED);
        }
        let colour = WHITE;
        let right_edge = g.x + g.w - g.pad;
        let used = match &r.right {
            Right::None => 0.0,
            Right::Arrow => {
                let w = measure(Font::Body, ">");
                text(&mut out, right_edge - w, y, g.row, Font::Body, ">".into(), colour);
                w
            }
            Right::Check(on) => {
                let s = (g.row * 0.52).round();
                let (bx, by) = (right_edge - s, y + ((g.row - s) / 2.0).round());
                if *on {
                    rect(&mut out, bx, by, s, s, accent);
                    let tw = measure(Font::Symbol, TICK);
                    text(&mut out, bx + (s - tw) / 2.0, by, s, Font::Symbol, TICK.into(), WHITE);
                } else {
                    rect(&mut out, bx, by, s, stroke, WHITE);
                    rect(&mut out, bx, by + s - stroke, s, stroke, WHITE);
                    rect(&mut out, bx, by, stroke, s, WHITE);
                    rect(&mut out, bx + s - stroke, by, stroke, s, WHITE);
                }
                s
            }
            Right::Value(v) => {
                let s = if r.selected { format!("< {v} >") } else { v.clone() };
                let w = measure(Font::Body, &s);
                text(&mut out, right_edge - w, y, g.row, Font::Body, s, colour);
                w
            }
        };
        let room = inner - if used > 0.0 { used + g.pad } else { 0.0 };
        let label = fit(&r.label, room, Font::Body, measure);
        text(&mut out, g.x + g.pad, y, g.row, Font::Body, label, colour);
        y += g.row;
    }
    if let Some(note) = &view.note {
        let lines = wrap(note, inner, Font::Body, measure);
        let lh = line(Font::Body).max(1.0).ceil();
        let h = lines.len() as f32 * lh + g.pad;
        rect(&mut out, g.x, y, g.w, stroke * 2.0, accent);
        y += stroke * 2.0;
        rect(&mut out, g.x, y, g.w, h, ROWS_BACK);
        let mut ly = y + g.pad / 2.0;
        for l in lines {
            text(&mut out, g.x + g.pad, ly, lh, Font::Body, l, WHITE);
            ly += lh;
        }
    }
    out
}

#[cfg(test)]
pub(crate) fn bounds(shapes: &[Shape]) -> Option<[f32; 4]> {
    let mut b: Option<[f32; 4]> = None;
    for s in shapes {
        if let Shape::Rect { at, .. } = s {
            let e = b.get_or_insert([at[0], at[1], at[0] + at[2], at[1] + at[3]]);
            e[0] = e[0].min(at[0]);
            e[1] = e[1].min(at[1]);
            e[2] = e[2].max(at[0] + at[2]);
            e[3] = e[3].max(at[1] + at[3]);
        }
    }
    b
}

#[cfg(test)]
mod tests {
    use super::super::{Menu, Row};
    use super::*;

    fn measure(font: Font, s: &str) -> f32 {
        s.chars().count() as f32 * if font == Font::Title { 20.0 } else { 9.0 }
    }

    fn line(font: Font) -> f32 {
        if font == Font::Title { 40.0 } else { 18.0 }
    }

    fn view() -> View {
        let mut v = Menu::new().view(std::time::Instant::now());
        v.rows = vec![
            Row { label: "Change Model".into(), right: Right::Arrow, selected: true },
            Row { label: "Invincible".into(), right: Right::Check(true), selected: false },
            Row { label: "Never Wanted".into(), right: Right::Check(false), selected: false },
            Row { label: "Run Speed".into(), right: Right::Value("Medium".into()), selected: false },
            Row { label: "A very long label that cannot fit in the panel at all".into(), right: Right::Value("Fastest".into()), selected: false },
        ];
        v
    }

    #[test]
    fn panel_is_upper_left_and_about_a_fifth_wide() {
        let v = view();
        let g = geometry(&v, 1920, 1080);
        assert!(g.x < 1920.0 * 0.05 && g.y < 1080.0 * 0.1);
        assert!((g.w / 1920.0 - 0.22).abs() < 0.01);
        assert!((g.row / 1080.0 - 0.03).abs() < 0.002);
        let mut r = v.clone();
        r.side = 1;
        let g = geometry(&r, 1920, 1080);
        assert!(g.x + g.w > 1920.0 * 0.95);
    }

    #[test]
    fn everything_stays_inside_the_panel_and_the_screen() {
        for (w, h) in [(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160), (800, 600)] {
            for size in 0..3 {
                let mut v = view();
                v.size = size;
                v.note = Some("A long note that has to wrap over several lines in the box below the rows.".into());
                let shapes = layout(&v, w, h, &measure, &line);
                let b = bounds(&shapes).unwrap();
                assert!(b[0] >= 0.0 && b[1] >= 0.0 && b[2] <= w as f32 && b[3] <= h as f32, "{b:?} at {w}x{h}");
                for s in &shapes {
                    if let Shape::Text { x, font, text, .. } = s {
                        assert!(*x >= b[0] && x + measure(*font, text) <= b[2] + 0.5, "{text} at {w}x{h}");
                    }
                }
            }
        }
    }

    #[test]
    fn rows_are_stacked_with_one_highlight() {
        let v = view();
        let g = geometry(&v, 1920, 1080);
        let shapes = layout(&v, 1920, 1080, &measure, &line);
        let highlights: Vec<_> = shapes.iter().filter(|s| matches!(s, Shape::Rect { colour, .. } if *colour == SELECTED)).collect();
        assert_eq!(highlights.len(), 1);
        let rows_top = g.y + g.header + g.sub;
        let back = shapes.iter().find_map(|s| match s {
            Shape::Rect { at, colour } if *colour == ROWS_BACK => Some(*at),
            _ => None,
        });
        assert_eq!(back.unwrap()[1], rows_top);
        assert_eq!(back.unwrap()[3], g.row * 5.0);
        assert!(shapes.iter().any(|s| matches!(s, Shape::Text { text, .. } if text == "Fastest")));
        assert!(shapes.iter().any(|s| matches!(s, Shape::Text { text, .. } if text.ends_with("..."))));
        assert!(shapes.iter().any(|s| matches!(s, Shape::Text { text, font: Font::Symbol, .. } if text == TICK)));
    }

    #[test]
    fn wrapping_keeps_words_and_width() {
        let lines = wrap("one two three four five six", 9.0 * 9.0, Font::Body, &measure);
        assert_eq!(lines, vec!["one two", "three", "four five", "six"]);
    }
}
