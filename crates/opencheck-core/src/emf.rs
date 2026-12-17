//! Enhanced metafiles (EMF) as SVG.
//!
//! Word keeps a vector logo as an EMF, which the report's typesetter cannot
//! show. This reads the drawing part of one (filled and stroked lines,
//! curves and paths in plain colours, which is what a logo exported from a
//! drawing program holds) and writes it as SVG. Text, bitmaps, gradients and
//! clipping are not read; a file with nothing this understands gives `None`,
//! so the picture is left out as before instead of shown half.

use std::fmt::Write as _;

/// A point in device units.
type Point = (f64, f64);

#[derive(Clone, Copy)]
enum Object {
    /// `None`: a hollow brush.
    Brush(Option<u32>),
    /// `None`: no line. The width is in logical units.
    Pen(Option<(u32, f64)>),
}

#[derive(Clone)]
struct State {
    window_org: Point,
    window_ext: Point,
    viewport_org: Point,
    viewport_ext: Point,
    /// MM_TEXT: logical units are device units.
    mapped: bool,
    /// World transform: x' = a x + c y + e, y' = b x + d y + f.
    world: [f64; 6],
    brush: Option<u32>,
    pen: Option<(u32, f64)>,
    /// Even-odd filling, not winding.
    alternate: bool,
    position: (f64, f64),
}

impl State {
    fn scale(&self) -> Point {
        if self.mapped && self.window_ext.0 != 0.0 && self.window_ext.1 != 0.0 {
            (
                self.viewport_ext.0 / self.window_ext.0,
                self.viewport_ext.1 / self.window_ext.1,
            )
        } else {
            (1.0, 1.0)
        }
    }

    /// A logical point in device units.
    fn device(&self, (x, y): Point) -> Point {
        let [a, b, c, d, e, f] = self.world;
        let (x, y) = (a * x + c * y + e, b * x + d * y + f);
        if !self.mapped {
            return (x, y);
        }
        let (sx, sy) = self.scale();
        (
            (x - self.window_org.0) * sx + self.viewport_org.0,
            (y - self.window_org.1) * sy + self.viewport_org.1,
        )
    }

    /// A logical width in device units, at least a hairline.
    fn width(&self, width: f64) -> f64 {
        let [a, b, ..] = self.world;
        let (sx, _) = self.scale();
        (width * (a * a + b * b).sqrt() * sx.abs()).max(1.0)
    }
}

struct Reader<'a> {
    data: &'a [u8],
}

impl Reader<'_> {
    fn u32(&self, at: usize) -> Option<u32> {
        let b = self.data.get(at..at + 4)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn i32(&self, at: usize) -> Option<f64> {
        self.u32(at).map(|v| f64::from(v as i32))
    }

    fn i16(&self, at: usize) -> Option<f64> {
        let b = self.data.get(at..at + 2)?;
        Some(f64::from(i16::from_le_bytes([b[0], b[1]])))
    }

    fn f32(&self, at: usize) -> Option<f64> {
        self.u32(at).map(|v| f64::from(f32::from_bits(v)))
    }

    /// `count` points from `at`, 16 or 32 bits a coordinate.
    fn points(&self, at: usize, count: usize, small: bool) -> Option<Vec<Point>> {
        let step = if small { 4 } else { 8 };
        if count > self.data.len() / step {
            return None;
        }
        (0..count)
            .map(|i| {
                let p = at + i * step;
                if small {
                    Some((self.i16(p)?, self.i16(p + 2)?))
                } else {
                    Some((self.i32(p)?, self.i32(p + 4)?))
                }
            })
            .collect()
    }
}

fn colour(c: u32) -> String {
    format!(
        "#{:02x}{:02x}{:02x}",
        c & 0xff,
        (c >> 8) & 0xff,
        (c >> 16) & 0xff
    )
}

fn number(v: f64) -> String {
    let text = format!("{v:.2}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text.is_empty() || text == "-" {
        "0".to_owned()
    } else {
        text.to_owned()
    }
}

/// Path data of lines or Bézier curves through `points`, begun with a move
/// to the first point, or carried on from the current position.
fn segments(d: &mut String, state: &State, points: &[Point], curve: bool, carry_on: bool) {
    let letter = |d: &mut String, c: char, p: Point| {
        let (x, y) = state.device(p);
        let _ = write!(d, "{c}{} {}", number(x), number(y));
    };
    let mut rest = points;
    if !carry_on {
        let Some((first, tail)) = points.split_first() else {
            return;
        };
        letter(d, 'M', *first);
        rest = tail;
    }
    if curve {
        for triple in rest.chunks_exact(3) {
            letter(d, 'C', triple[0]);
            letter(d, ' ', triple[1]);
            letter(d, ' ', triple[2]);
        }
    } else {
        for p in rest {
            letter(d, 'L', *p);
        }
    }
}

struct Svg {
    body: String,
    shapes: usize,
}

impl Svg {
    fn draw(&mut self, d: &str, state: &State, fill: bool, stroke: bool) {
        let fill = state.brush.filter(|_| fill);
        let stroke = state.pen.filter(|_| stroke);
        if d.is_empty() || (fill.is_none() && stroke.is_none()) {
            return;
        }
        let _ = write!(self.body, "<path d=\"{d}\"");
        match fill {
            Some(c) => {
                let _ = write!(self.body, " fill=\"{}\"", colour(c));
                if state.alternate {
                    self.body.push_str(" fill-rule=\"evenodd\"");
                }
            }
            None => self.body.push_str(" fill=\"none\""),
        }
        if let Some((c, width)) = stroke {
            let _ = write!(
                self.body,
                " stroke=\"{}\" stroke-width=\"{}\"",
                colour(c),
                number(state.width(width))
            );
        }
        self.body.push_str("/>");
        self.shapes += 1;
    }
}

/// The objects every metafile has without making them.
fn stock(index: u32) -> Option<Object> {
    Some(match index {
        0 => Object::Brush(Some(0x00ff_ffff)),
        1 => Object::Brush(Some(0x00c0_c0c0)),
        2 => Object::Brush(Some(0x0080_8080)),
        3 => Object::Brush(Some(0x0040_4040)),
        4 => Object::Brush(Some(0)),
        5 => Object::Brush(None),
        6 => Object::Pen(Some((0x00ff_ffff, 0.0))),
        7 => Object::Pen(Some((0, 0.0))),
        8 => Object::Pen(None),
        _ => return None,
    })
}

/// Whether the bytes are an enhanced metafile.
pub fn is_emf(data: &[u8]) -> bool {
    data.len() >= 88 && data[..4] == [1, 0, 0, 0] && &data[40..44] == b" EMF"
}

/// The drawing of an enhanced metafile as SVG; `None` when it is not one or
/// holds nothing that is read here.
pub fn to_svg(data: &[u8]) -> Option<String> {
    if !is_emf(data) {
        return None;
    }
    let r = Reader { data };
    // The picture's frame in 0.01 mm, and the device it was drawn for.
    let frame = [r.i32(24)?, r.i32(28)?, r.i32(32)?, r.i32(36)?];
    let (device, millimetres) = ((r.i32(72)?, r.i32(76)?), (r.i32(80)?, r.i32(84)?));
    let view =
        if millimetres.0 > 0.0 && millimetres.1 > 0.0 && frame[2] > frame[0] && frame[3] > frame[1]
        {
            let (px, py) = (
                device.0 / millimetres.0 / 100.0,
                device.1 / millimetres.1 / 100.0,
            );
            [
                frame[0] * px,
                frame[1] * py,
                (frame[2] - frame[0]) * px,
                (frame[3] - frame[1]) * py,
            ]
        } else {
            let bounds = [r.i32(8)?, r.i32(12)?, r.i32(16)?, r.i32(20)?];
            [
                bounds[0],
                bounds[1],
                bounds[2] - bounds[0] + 1.0,
                bounds[3] - bounds[1] + 1.0,
            ]
        };
    if view[2] <= 0.0 || view[3] <= 0.0 {
        return None;
    }

    let mut state = State {
        window_org: (0.0, 0.0),
        window_ext: (1.0, 1.0),
        viewport_org: (0.0, 0.0),
        viewport_ext: (1.0, 1.0),
        mapped: false,
        world: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        brush: Some(0x00ff_ffff),
        pen: Some((0, 0.0)),
        alternate: true,
        position: (0.0, 0.0),
    };
    let mut saved: Vec<State> = Vec::new();
    let mut objects: Vec<(u32, Object)> = Vec::new();
    let mut svg = Svg {
        body: String::new(),
        shapes: 0,
    };
    // The path being built between BEGINPATH and ENDPATH, then the one
    // that is filled or stroked.
    let mut building: Option<String> = None;
    let mut path = String::new();

    let mut at = 0;
    while at + 8 <= data.len() {
        let (kind, size) = (r.u32(at)?, r.u32(at + 4)? as usize);
        if size < 8 || at + size > data.len() {
            break;
        }
        let b = at + 8;
        match kind {
            // EOF
            0x0e => break,
            0x09 => state.window_ext = (r.i32(b)?, r.i32(b + 4)?),
            0x0a => state.window_org = (r.i32(b)?, r.i32(b + 4)?),
            0x0b => state.viewport_ext = (r.i32(b)?, r.i32(b + 4)?),
            0x0c => state.viewport_org = (r.i32(b)?, r.i32(b + 4)?),
            // SETMAPMODE: 1 is MM_TEXT.
            0x11 => state.mapped = r.u32(b)? != 1,
            // SETPOLYFILLMODE: 1 alternate, 2 winding.
            0x13 => state.alternate = r.u32(b)? != 2,
            0x21 => saved.push(state.clone()),
            0x22 => {
                // Relative (-1: the last saved) or absolute from 1.
                let n = r.i32(b)? as i64;
                let keep = if n < 0 { saved.len() as i64 + n } else { n - 1 };
                if keep >= 0 && (keep as usize) < saved.len() {
                    saved.truncate(keep as usize + 1);
                    if let Some(back) = saved.pop() {
                        state = back;
                    }
                }
            }
            // SETWORLDTRANSFORM, MODIFYWORLDTRANSFORM
            0x23 | 0x24 => {
                let mut m = [0.0; 6];
                for (i, v) in m.iter_mut().enumerate() {
                    *v = r.f32(b + i * 4)?;
                }
                let mode = if kind == 0x23 { 4 } else { r.u32(b + 24)? };
                // `first` then `then`, as one transform.
                let join = |first: [f64; 6], then: [f64; 6]| {
                    [
                        first[0] * then[0] + first[1] * then[2],
                        first[0] * then[1] + first[1] * then[3],
                        first[2] * then[0] + first[3] * then[2],
                        first[2] * then[1] + first[3] * then[3],
                        first[4] * then[0] + first[5] * then[2] + then[4],
                        first[4] * then[1] + first[5] * then[3] + then[5],
                    ]
                };
                state.world = match mode {
                    1 => [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                    2 => join(m, state.world),
                    3 => join(state.world, m),
                    _ => m,
                };
            }
            // SELECTOBJECT
            0x25 => {
                let index = r.u32(b)?;
                let object = if index & 0x8000_0000 != 0 {
                    stock(index & 0x7fff_ffff)
                } else {
                    objects
                        .iter()
                        .rev()
                        .find(|(i, _)| *i == index)
                        .map(|(_, o)| *o)
                };
                match object {
                    Some(Object::Brush(brush)) => state.brush = brush,
                    Some(Object::Pen(pen)) => state.pen = pen,
                    None => {}
                }
            }
            // CREATEPEN: style, width, colour.
            0x26 => {
                let style = r.u32(b + 4)? & 0xf;
                let pen = (style != 5).then_some((r.u32(b + 16)?, r.i32(b + 8)?));
                objects.push((r.u32(b)?, Object::Pen(pen)));
            }
            // CREATEBRUSHINDIRECT: style (1 hollow), colour.
            0x27 => {
                let brush = (r.u32(b + 4)? != 1).then_some(r.u32(b + 8)?);
                objects.push((r.u32(b)?, Object::Brush(brush)));
            }
            0x28 => {
                let index = r.u32(b)?;
                objects.retain(|(i, _)| *i != index);
            }
            // EXTCREATEPEN: the pen follows four offsets and sizes.
            0x5f => {
                let style = r.u32(b + 20)? & 0xf;
                let pen = (style != 5).then_some((r.u32(b + 32)?, f64::from(r.u32(b + 24)?)));
                objects.push((r.u32(b)?, Object::Pen(pen)));
            }
            // MOVETOEX
            0x1b => {
                state.position = (r.i32(b)?, r.i32(b + 4)?);
                if let Some(d) = &mut building {
                    segments(d, &state, &[state.position], false, false);
                }
            }
            // LINETO
            0x36 => {
                let to = (r.i32(b)?, r.i32(b + 4)?);
                match &mut building {
                    Some(d) => segments(d, &state, &[to], false, true),
                    None => {
                        let mut d = String::new();
                        segments(&mut d, &state, &[state.position, to], false, false);
                        svg.draw(&d, &state, false, true);
                    }
                }
                state.position = to;
            }
            // One figure: POLYBEZIER, POLYGON, POLYLINE, POLYBEZIERTO,
            // POLYLINETO, in 32 and in 16 bits.
            0x02..=0x06 | 0x55..=0x59 => {
                let small = kind >= 0x55;
                let shape = if small { kind - 0x53 } else { kind };
                let count = r.u32(b + 16)? as usize;
                let points = r.points(b + 20, count, small)?;
                let curve = shape == 2 || shape == 5;
                let carry_on = shape == 5 || shape == 6;
                let mut d = String::new();
                let target = match &mut building {
                    Some(d) => d,
                    None => {
                        if carry_on {
                            segments(&mut d, &state, &[state.position], false, false);
                        }
                        &mut d
                    }
                };
                segments(target, &state, &points, curve, carry_on);
                if shape == 3 {
                    target.push('Z');
                }
                if building.is_none() {
                    svg.draw(&d, &state, shape == 3, true);
                }
                if carry_on && let Some(last) = points.last() {
                    state.position = *last;
                }
            }
            // Several figures: POLYPOLYLINE, POLYPOLYGON.
            0x07 | 0x08 | 0x5a | 0x5b => {
                let small = kind >= 0x5a;
                let closed = kind == 0x08 || kind == 0x5b;
                let figures = r.u32(b + 16)? as usize;
                let total = r.u32(b + 20)? as usize;
                if figures > size / 4 {
                    return None;
                }
                let points = r.points(b + 24 + figures * 4, total, small)?;
                let mut d = String::new();
                let target = building.as_mut().unwrap_or(&mut d);
                let mut from = 0;
                for i in 0..figures {
                    let n = r.u32(b + 24 + i * 4)? as usize;
                    let figure = points.get(from..from + n)?;
                    segments(target, &state, figure, false, false);
                    if closed {
                        target.push('Z');
                    }
                    from += n;
                }
                if building.is_none() {
                    svg.draw(&d, &state, closed, true);
                }
            }
            // ELLIPSE, RECTANGLE: the box.
            0x2a | 0x2b => {
                let (l, t, rr, bb) = (r.i32(b)?, r.i32(b + 4)?, r.i32(b + 8)?, r.i32(b + 12)?);
                let mut d = String::new();
                if kind == 0x2b {
                    segments(
                        &mut d,
                        &state,
                        &[(l, t), (rr, t), (rr, bb), (l, bb)],
                        false,
                        false,
                    );
                } else {
                    // Four Bézier quarters.
                    let (cx, cy, rx, ry) = (
                        (l + rr) / 2.0,
                        (t + bb) / 2.0,
                        (rr - l) / 2.0,
                        (bb - t) / 2.0,
                    );
                    let k = 0.552_284_75;
                    let p = |x: f64, y: f64| (cx + x * rx, cy + y * ry);
                    let points = [
                        p(1.0, 0.0),
                        p(1.0, k),
                        p(k, 1.0),
                        p(0.0, 1.0),
                        p(-k, 1.0),
                        p(-1.0, k),
                        p(-1.0, 0.0),
                        p(-1.0, -k),
                        p(-k, -1.0),
                        p(0.0, -1.0),
                        p(k, -1.0),
                        p(1.0, -k),
                        p(1.0, 0.0),
                    ];
                    segments(&mut d, &state, &points, true, false);
                }
                d.push('Z');
                match &mut building {
                    Some(path) => path.push_str(&d),
                    None => svg.draw(&d, &state, true, true),
                }
            }
            0x3b => building = Some(String::new()),
            0x3c => path = building.take().unwrap_or_default(),
            // CLOSEFIGURE
            0x3d => {
                if let Some(d) = &mut building {
                    d.push('Z');
                }
            }
            // FILLPATH, STROKEANDFILLPATH, STROKEPATH
            0x3e..=0x40 => {
                svg.draw(&path, &state, kind != 0x40, kind != 0x3e);
                path.clear();
            }
            _ => {}
        }
        at += size;
    }
    if svg.shapes == 0 {
        return None;
    }
    Some(format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"{} {} {} {}\" \
         preserveAspectRatio=\"none\">{}</svg>",
        number(view[0]),
        number(view[1]),
        number(view[2]),
        number(view[3]),
        svg.body
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(kind: u32, body: &[u8]) -> Vec<u8> {
        let mut out = kind.to_le_bytes().to_vec();
        out.extend((body.len() as u32 + 8).to_le_bytes());
        out.extend(body);
        out
    }

    fn ints(values: &[i32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    /// A metafile of 100 x 50 device units, a pixel to the 0.01 mm.
    fn emf(records: &[Vec<u8>]) -> Vec<u8> {
        let mut header = ints(&[0, 0, 99, 49, 0, 0, 100, 50]);
        header.extend(b" EMF");
        header.extend(ints(&[0x10000, 0, 0, 0, 0, 0, 0]));
        // The device: 1000 x 1000 pixels on 10 x 10 mm.
        header.extend(ints(&[1000, 1000, 10, 10]));
        let mut out = record(1, &header);
        for r in records {
            out.extend(r);
        }
        out.extend(record(0x0e, &ints(&[0, 16, 20])));
        out
    }

    #[test]
    fn a_filled_polygon_and_a_path_become_svg_paths() {
        let red_brush = record(0x27, &ints(&[1, 0, 0x0018_0db7, 0]));
        let no_pen = record(0x5f, &ints(&[2, 0, 0, 0, 0, 5, 0, 0, 0, 0, 0]));
        let select = |i: i32| record(0x25, &ints(&[i]));
        let mut polygon = ints(&[0, 0, 0, 0, 1, 3, 3]);
        for v in [10i16, 10, 90, 10, 50, 40] {
            polygon.extend(v.to_le_bytes());
        }
        let mut curve = ints(&[0, 0, 0, 0, 3]);
        for v in [20i16, 0, 30, 10, 40, 20] {
            curve.extend(v.to_le_bytes());
        }
        let svg = to_svg(&emf(&[
            red_brush,
            select(1),
            no_pen,
            select(2),
            record(0x5b, &polygon),
            record(0x3b, &[]),
            record(0x1b, &ints(&[5, 5])),
            record(0x58, &curve),
            record(0x3d, &[]),
            record(0x3c, &[]),
            record(0x3e, &[]),
        ]))
        .expect("svg");
        assert!(svg.contains("viewBox=\"0 0 100 50\""), "{svg}");
        assert!(
            svg.contains("<path d=\"M10 10L90 10L50 40Z\" fill=\"#b70d18\""),
            "{svg}"
        );
        assert!(
            svg.contains("<path d=\"M5 5C20 0 30 10 40 20Z\" fill=\"#b70d18\""),
            "{svg}"
        );
        // The pen is PS_NULL: nothing is stroked.
        assert!(!svg.contains("stroke"), "{svg}");
    }

    #[test]
    fn the_window_is_mapped_onto_the_viewport() {
        let mut polygon = ints(&[0, 0, 0, 0, 3]);
        for v in [0i16, 0, 300, 0, 300, 150] {
            polygon.extend(v.to_le_bytes());
        }
        let svg = to_svg(&emf(&[
            record(0x11, &ints(&[8])),
            record(0x09, &ints(&[300, 150])),
            record(0x0b, &ints(&[100, 50])),
            record(0x56, &polygon),
        ]))
        .expect("svg");
        assert!(svg.contains("M0 0L100 0L100 50Z"), "{svg}");
        // The stock objects: a white brush and a black hairline.
        assert!(
            svg.contains(
                "fill=\"#ffffff\" fill-rule=\"evenodd\" stroke=\"#000000\" stroke-width=\"1\""
            ),
            "{svg}"
        );
    }

    #[test]
    fn what_is_not_a_drawing_gives_nothing() {
        assert!(to_svg(b"not a metafile").is_none());
        assert!(to_svg(&emf(&[])).is_none());
    }
}
