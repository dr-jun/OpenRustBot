//! 100% Pure-Rust GPU-rendered playful Bot Character Avatars & Minimal Rail Icons
//! (`iced::advanced::Widget`, `#![forbid(unsafe_code)]`, zero PNG/SVG assets, zero JS).
//!
//! Inspired by the warm, expressive companion identities of modern AI agent apps:
//! colorful geometric character blobs with friendly eyes rendered natively on Metal `wgpu`.

use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer::{self, Quad};
use iced::advanced::widget::Tree;
use iced::advanced::{
    Renderer as _, Widget,
    graphics::{
        color,
        mesh::{self, Mesh, Renderer as _, SolidVertex2D},
    },
};
use iced::{Color, Element, Length, Point, Rectangle, Size, Theme, Transformation, mouse};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    Fold,
    Anvil,
    Quarry,
    Prism,
    Loom,
    Vesper,
    Drift,
}
use Form::*;

const CAST: [(&str, Form); 6] = [
    ("anvil", Anvil),
    ("quarry", Quarry),
    ("prism", Prism),
    ("loom", Loom),
    ("vesper", Vesper),
    ("drift", Drift),
];

fn character_for_bot(name: &str, id: &str) -> Form {
    let index = CAST
        .iter()
        .position(|s| name.trim().eq_ignore_ascii_case(s.0))
        .unwrap_or_else(|| {
            id.bytes().fold(2166136261u32, |v, b| {
                v.wrapping_mul(16777619) ^ u32::from(b)
            }) as usize
                % CAST.len()
        });
    CAST[index].1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotStyle {
    Soft,
    Swift,
}
impl BotStyle {
    pub fn brand<'a, Message: 'a>(self, size: f32) -> Element<'a, Message> {
        Element::new(Symbol {
            art: Art::Face(self, Fold, false),
            size,
        })
    }

    pub fn bot<'a, Message: 'a>(
        self,
        name: &str,
        id: &str,
        size: f32,
        unread_dot: bool,
    ) -> Element<'a, Message> {
        Element::new(Symbol {
            art: Art::Face(self, character_for_bot(name, id), unread_dot),
            size,
        })
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RailIconKind {
    Chat,
    Inbox,
    Team,
    Automations,
    DataSql,
    AppsHtml,
    RemoteScreen,
    Pairing,
    Settings,
    Plus,
    Send,
    Search,
    Check,
    Chevron,
}

pub fn rail_icon_widget<'a, Message: 'a>(
    kind: RailIconKind,
    size: f32,
    color: Color,
) -> Element<'a, Message> {
    Element::new(Symbol {
        art: Art::Line(kind, color),
        size,
    })
}

const fn hex(rgb: u32) -> Color {
    Color::from_rgb(
        ((rgb >> 16) & 0xFF) as f32 / 255.0,
        ((rgb >> 8) & 0xFF) as f32 / 255.0,
        (rgb & 0xFF) as f32 / 255.0,
    )
}

enum Art {
    Face(BotStyle, Form, bool),
    Line(RailIconKind, Color),
}
struct Symbol {
    art: Art,
    size: f32,
}

impl<Message> Widget<Message, Theme, iced::Renderer> for Symbol {
    fn size(&self) -> Size<Length> {
        Size::new(self.size.into(), self.size.into())
    }
    fn layout(
        &mut self,
        _: &mut Tree,
        _: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::Node::new(limits.resolve(
            Length::Fixed(self.size),
            Length::Fixed(self.size),
            Size::ZERO,
        ))
    }
    fn draw(
        &self,
        _: &Tree,
        renderer: &mut iced::Renderer,
        _: &Theme,
        _: &renderer::Style,
        layout: Layout<'_>,
        _: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        if !viewport.intersects(&bounds) {
            return;
        }
        let mut pen = Pen {
            bounds,
            renderer,
            vertices: vec![],
            indices: vec![],
        };
        match self.art {
            Art::Face(style, spec, unread) => {
                match style {
                    BotStyle::Soft => pen.face(spec),
                    BotStyle::Swift => pen.swift_face(spec),
                }
                if unread {
                    pen.fill([85., 15.], &circle(85., 15., 14.), hex(0x221D29), false);
                    pen.fill([85., 15.], &circle(85., 15., 9.5), hex(0x55C5FF), false);
                }
            }
            Art::Line(kind, color) => pen.icon(kind, color),
        }
        pen.flush();
    }
}

// All paths share a 100-unit artboard. Curves are sampled in the local coordinate
// system, so toolbar and conversation avatars use exactly the same silhouette.
type Pt = [f32; 2];
fn mix(a: Pt, b: Pt, t: f32) -> Pt {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
}
fn cubic(start: Pt, segments: &[[f32; 6]]) -> Vec<Pt> {
    let mut pts = vec![start];
    for &[x1, y1, x2, y2, x3, y3] in segments {
        let a = *pts.last().unwrap();
        for i in 1..=14 {
            let t = i as f32 / 14.;
            let b = mix([x1, y1], [x2, y2], t);
            pts.push(mix(
                mix(mix(a, [x1, y1], t), b, t),
                mix(b, mix([x2, y2], [x3, y3], t), t),
                t,
            ));
        }
    }
    pts
}
fn rounded(x: f32, y: f32, w: f32, h: f32, r: f32) -> Vec<Pt> {
    let mut pts = Vec::new();
    for (q, [cx, cy]) in [
        [x + w - r, y + r],
        [x + w - r, y + h - r],
        [x + r, y + h - r],
        [x + r, y + r],
    ]
    .into_iter()
    .enumerate()
    {
        for i in 0..=10 {
            let a = (q as f32 - 1. + i as f32 / 10.) * std::f32::consts::FRAC_PI_2;
            pts.push([cx + r * a.cos(), cy + r * a.sin()]);
        }
    }
    pts.push(pts[0]);
    pts
}
fn circle(x: f32, y: f32, r: f32) -> Vec<Pt> {
    rounded(x - r, y - r, 2. * r, 2. * r, r)
}
// Split non-convex silhouettes at their vertices. Between consecutive y
// coordinates, a line crosses the same edges in the same order. Each pair of
// crossings describes one trapezoid, including the cutouts in the tails.
fn tessellate(path: &[Pt], mut emit: impl FnMut([Pt; 4])) {
    let mut levels: Vec<_> = path.iter().map(|p| p[1]).collect();
    levels.sort_by(f32::total_cmp);
    levels.dedup();
    let mut edges = Vec::new();
    for band in levels.windows(2) {
        let (low, high) = (band[0], band[1]);
        edges.clear();
        for (&[x0, y0], &[x1, y1]) in path.iter().zip(path.iter().cycle().skip(1)) {
            if y0.min(y1) <= low && y0.max(y1) >= high {
                let x = |y| x0 + (x1 - x0) * ((y - y0) / (y1 - y0));
                edges.push([x(low), x(high)]);
            }
        }
        edges.sort_by(|a, b| (a[0] + a[1]).total_cmp(&(b[0] + b[1])));
        for sides in edges.as_chunks::<2>().0 {
            let [l, t] = sides[0];
            let [r, b] = sides[1];
            emit([[l, low], [r, low], [b, high], [t, high]]);
        }
    }
}

fn rotate(p: Pt, angle: f32) -> Pt {
    let (s, c) = angle.sin_cos();
    [
        50. + (p[0] - 50.) * c - (p[1] - 50.) * s,
        50. + (p[0] - 50.) * s + (p[1] - 50.) * c,
    ]
}

fn appearance(shape: Form) -> (Color, f32) {
    let (rgb, tilt) = match shape {
        Fold => (0xFF742C, 0.),
        Anvil => (0xFF8137, -0.06),
        Quarry => (0x47D1E4, 0.09),
        Prism => (0xA98AFF, 0.12),
        Loom => (0x4BD39C, -0.12),
        Vesper => (0xFFBE40, 0.07),
        Drift => (0x629FFF, -0.13),
    };
    (hex(rgb), tilt)
}

fn outline(shape: Form) -> Vec<Pt> {
    match shape {
        Fold => cubic(
            [49., 5.],
            &[
                [59., 2., 88., 22., 93., 32.],
                [98., 42., 88., 75., 79., 84.],
                [69., 94., 32., 98., 21., 88.],
                [10., 78., 3., 49., 7., 37.],
                [11., 25., 38., 8., 49., 5.],
            ],
        ),
        Anvil => cubic(
            [12., 22.],
            &[
                [22., 12., 69., 8., 86., 14.],
                [99., 19., 96., 34., 87., 45.],
                [77., 57., 80., 62., 83., 73.],
                [89., 91., 68., 91., 50., 91.],
                [30., 91., 10., 89., 17., 71.],
                [21., 60., 22., 54., 13., 44.],
                [5., 35., 5., 28., 12., 22.],
            ],
        ),
        Quarry => cubic(
            [50., 9.],
            &[
                [76., 9., 94., 21., 88., 41.],
                [84., 53., 99., 59., 94., 73.],
                [87., 96., 18., 99., 7., 76.],
                [0., 61., 16., 52., 12., 39.],
                [6., 21., 26., 9., 50., 9.],
            ],
        ),
        Prism => cubic(
            [50., 4.],
            &[
                [62., 4., 96., 36., 96., 50.],
                [96., 65., 64., 95., 50., 95.],
                [35., 95., 4., 65., 4., 50.],
                [4., 35., 37., 4., 50., 4.],
            ],
        ),
        Loom => cubic(
            [48., 21.],
            &[
                [82., -13., 107., 28., 85., 54.],
                [80., 60., 93., 70., 78., 84.],
                [65., 96., 24., 94., 13., 76.],
                [4., 62., 15., 50., 12., 39.],
                [5., 12., 29., 4., 48., 21.],
            ],
        ),
        Vesper => cubic(
            [50., 7.],
            &[
                [73., 9., 94., 17., 93., 38.],
                [92., 68., 63., 95., 50., 95.],
                [34., 95., 8., 65., 7., 38.],
                [6., 17., 27., 9., 50., 7.],
            ],
        ),
        Drift => cubic(
            [78., 10.],
            &[
                [94., 5., 87., 28., 90., 40.],
                [99., 80., 76., 94., 47., 91.],
                [23., 89., 3., 76., 5., 57.],
                [7., 37., 43., 22., 78., 10.],
            ],
        ),
    }
}

fn shade(base: Color, [x, y]: Pt, r: f32) -> Color {
    let light = (0.48 - y / 100.) * 0.43 + (0.5 - x / 100.) * 0.12;
    let glint = 0.12 * (-((x - 32.) / 32.).powi(2) - ((y - 18.) / 14.).powi(2)).exp();
    let edge = r.powi(9);
    let gain = 1. + light.min(0.) * 0.72 - edge * 0.095;
    let tint = light.max(0.) + glint + edge * light.max(0.) * 0.6;
    let channel = |v: f32| (v * gain + (1. - v) * tint).clamp(0., 1.);
    Color::from_rgb(channel(base.r), channel(base.g), channel(base.b))
}

fn append_band(indices: &mut Vec<u32>, start: u32, ring: u32, n: u32) {
    let offset = start + 1 + (ring - 1) * n;
    for i in 0..n {
        let a = offset + i;
        let b = offset + (i + 1) % n;
        if ring == 1 {
            indices.extend([start, a, b]);
        } else {
            indices.extend([a - n, a, b, b, b - n, a - n]);
        }
    }
}

struct Pen<'a> {
    bounds: Rectangle,
    renderer: &'a mut iced::Renderer,
    vertices: Vec<SolidVertex2D>,
    indices: Vec<u32>,
}
impl Pen<'_> {
    fn point(&self, p: Pt) -> Pt {
        [
            self.bounds.x + p[0] * self.bounds.width / 100.,
            self.bounds.y + p[1] * self.bounds.height / 100.,
        ]
    }
    fn vertex(&mut self, p: Pt, c: Color) {
        self.vertices.push(SolidVertex2D {
            position: self.point(p),
            color: color::pack(c),
        });
    }
    fn flush(self) {
        if self.indices.is_empty() {
            return;
        }
        self.renderer.draw_mesh(Mesh::Solid {
            buffers: mesh::Indexed {
                vertices: self.vertices,
                indices: self.indices,
            },
            transformation: Transformation::IDENTITY,
            clip_bounds: self.bounds,
        });
    }
    fn fill(&mut self, center: Pt, path: &[Pt], color: Color, lit: bool) {
        if matches!(self.renderer, iced::Renderer::Secondary(_)) {
            self.software_fill(path, color);
            return;
        }
        let start = self.vertices.len() as u32;
        self.vertex(center, if lit { shade(color, center, 0.) } else { color });
        let rings = if lit { 7 } else { 1 };
        let n = path.len() as u32;
        for ring in 1..=rings {
            let r = ring as f32 / rings as f32;
            for &p in path {
                let pt = mix(center, p, r);
                self.vertex(pt, if lit { shade(color, pt, r) } else { color });
            }
            append_band(&mut self.indices, start, ring, n);
        }
    }
    // tiny-skia has no mesh support. Scan convert the same outlines when the GPU is unavailable.
    fn software_fill(&mut self, path: &[Pt], color: Color) {
        let mut xs = Vec::new();
        let scale = self.bounds.width / 100.;
        if scale <= 0. {
            return;
        }
        for i in 0..self.bounds.height.ceil() as usize {
            let y = (i as f32 + 0.5) / scale;
            xs.clear();
            for (&[x0, y0], &[x1, y1]) in path.iter().zip(path.iter().cycle().skip(1)) {
                if (y0 > y) != (y1 > y) {
                    xs.push(x0 + (x1 - x0) * (y - y0) / (y1 - y0));
                }
            }
            xs.sort_by(f32::total_cmp);
            for pair in xs.as_chunks::<2>().0 {
                let bounds = Rectangle::new(
                    Point::new(self.bounds.x + pair[0] * scale, self.bounds.y + i as f32),
                    Size::new((pair[1] - pair[0]) * scale, 1.),
                );
                self.renderer.fill_quad(
                    Quad {
                        bounds,
                        ..Default::default()
                    },
                    color,
                );
            }
        }
    }
    fn stroke(&mut self, path: &[Pt], width: f32, color: Color) {
        let r = width * 0.5;
        for pair in path.windows(2) {
            let [a, b] = [pair[0], pair[1]];
            let dx = b[0] - a[0];
            let dy = b[1] - a[1];
            let d = dx.hypot(dy);
            if d < 0.001 {
                continue;
            }
            let side = |[x, y]: Pt, f: f32| [x - dy * r * f / d, y + dx * r * f / d];
            self.fill(
                mix(a, b, 0.5),
                &[side(a, 1.), side(b, 1.), side(b, -1.), side(a, -1.)],
                color,
                false,
            );
        }
        for &[x, y] in path {
            let ring = std::array::from_fn::<_, 12, _>(|i| {
                let a = i as f32 * std::f32::consts::TAU / 12.;
                [x + r * a.cos(), y + r * a.sin()]
            });
            self.fill([x, y], &ring, color, false);
        }
    }
    fn face(&mut self, shape: Form) {
        let (base, tilt) = appearance(shape);
        let mut path = outline(shape);
        for pt in &mut path {
            *pt = rotate(*pt, tilt);
        }
        self.fill([50., 50.], &path, base, true);
        let (start, curve) = match shape {
            Fold => ([54., 12.], [64., 18., 74., 27., 82., 38.]),
            Drift => ([39., 33.], [49., 27., 64., 22., 75., 19.]),
            Prism => ([20., 46.], [23., 38., 35., 26., 44., 21.]),
            Quarry => ([24., 32.], [31., 19., 59., 17., 70., 21.]),
            Loom => ([58., 23.], [66., 15., 75., 14., 80., 21.]),
            Anvil => ([17., 30.], [21., 21., 46., 20., 63., 19.]),
            Vesper => ([19., 30.], [21., 23., 35., 18., 46., 16.]),
        };
        let mut sheen = cubic(start, &[curve]);
        for pt in &mut sheen {
            *pt = rotate(*pt, tilt);
        }
        let glint = Color::from_rgb(
            0.56 + base.r * 0.44,
            0.56 + base.g * 0.44,
            0.56 + base.b * 0.44,
        );
        self.stroke(&sheen, 3.3, glint);
        let ink = hex(0x221D29);
        let (cx, cy) = match shape {
            Anvil => (53., 50.),
            Drift => (46., 58.),
            Loom => (51., 54.),
            Vesper => (48., 44.),
            Quarry => (46., 48.),
            _ => (51., 51.),
        };
        for side in [-1., 1.] {
            let x = cx + side * 12.8;
            let y = cy;
            if shape == Loom || (shape == Drift && side > 0.) {
                let mut arc = cubic(
                    [x - 6., y + 3.],
                    &[[x - 5., y - 7., x + 5., y - 7., x + 6., y + 3.]],
                );
                for pt in &mut arc {
                    *pt = rotate(*pt, tilt);
                }
                self.stroke(&arc, 6.2, ink);
            } else {
                let half = match shape {
                    Quarry => 2. + side * 1.3,
                    Vesper => 3.,
                    _ => 4.,
                };
                let mut eye = rounded(x - 6., y - half - 6., 12., 12. + 2. * half, 6.);
                for pt in &mut eye {
                    *pt = rotate(*pt, tilt);
                }
                self.fill(rotate([x, y], tilt), &eye, ink, false);
                if self.bounds.width >= 30. {
                    let [a, b] = rotate([x - 1.8, y - half], tilt);
                    self.fill([a, b], &circle(a, b, 1.85), hex(0xFFEDCF), false);
                }
            }
        }
    }
    fn silhouette(&mut self, start: Pt, segments: &[[f32; 6]], rgb: u32) {
        let path = cubic(start, segments);
        if matches!(self.renderer, iced::Renderer::Secondary(_)) {
            self.software_fill(&path, hex(rgb));
            return;
        }
        tessellate(&path, |points| {
            let i = self.vertices.len() as u32;
            for pt in points {
                self.vertex(pt, shade(hex(rgb), pt, 0.));
            }
            self.indices.extend([i, i + 1, i + 2, i, i + 2, i + 3]);
        });
    }
    fn eye(&mut self, x: f32, y: f32, w: f32, h: f32) {
        self.fill(
            [x, y],
            &rounded(x - w / 2., y - h / 2., w, h, w / 2.),
            hex(0x171622),
            false,
        );
    }
    fn swift_face(&mut self, shape: Form) {
        let ink = hex(0x171622);
        match shape {
            Fold => {
                self.silhouette(
                    [21., 20.],
                    &[
                        [34., 9., 89., 16., 95., 39.],
                        [101., 59., 62., 84., 39., 90.],
                        [32., 92., 32., 87., 36., 82.],
                        [39., 78., 42., 74., 43., 69.],
                        [24., 73., 9., 67., 3., 59.],
                        [19., 62., 33., 56., 38., 43.],
                        [33., 34., 14., 26., 21., 20.],
                    ],
                    0xFF740F,
                );
                for (x, y) in [(64., 45.), (82., 41.)] {
                    self.stroke(&[[x - 1., y - 4.], [x + 1., y + 4.]], 8.5, ink);
                }
            }
            Anvil => {
                self.silhouette(
                    [8., 32.],
                    &[
                        [25., 27., 66., 16., 87., 10.],
                        [94., 8., 97., 12., 95., 18.],
                        [91., 34., 87., 52., 84., 60.],
                        [83., 64., 80., 66., 76., 68.],
                        [60., 76., 42., 85., 32., 90.],
                        [26., 93., 23., 89., 25., 83.],
                        [27., 75., 31., 65., 31., 60.],
                        [31., 53., 15., 49., 7., 43.],
                        [2., 40., 2., 34., 8., 32.],
                    ],
                    0xFF7818,
                );
                self.silhouette(
                    [6., 42.],
                    &[
                        [15., 46., 38., 48., 42., 54.],
                        [46., 59., 30., 86., 28., 90.],
                        [23., 89., 23., 87., 25., 81.],
                        [28., 70., 33., 60., 30., 57.],
                        [27., 52., 11., 47., 6., 42.],
                    ],
                    0xDB5416,
                );
                for x in [55., 76.] {
                    self.eye(x, 46., 10., 12.);
                }
                self.stroke(&[[47., 39.], [60., 45.]], 3.8, ink);
                self.stroke(&[[70., 45.], [83., 38.]], 3.8, ink);
                self.stroke(&[[73., 21.], [87., 18.], [85., 29.]], 3., hex(0xFFB768));
            }
            Quarry => {
                for (y, rgb) in [(34., 0x27C4E8), (18., 0x149ABE), (8., 0x36D5F2)] {
                    self.silhouette(
                        [43., y],
                        &[
                            [48., y - 2., 52., y - 2., 57., y],
                            [66., y + 4., 84., y + 13., 90., y + 16.],
                            [96., y + 19., 96., y + 36., 90., y + 40.],
                            [80., y + 45., 66., y + 52., 56., y + 57.],
                            [52., y + 59., 48., y + 59., 44., y + 57.],
                            [34., y + 52., 20., y + 45., 10., y + 40.],
                            [4., y + 36., 4., y + 19., 10., y + 16.],
                            [18., y + 12., 34., y + 4., 43., y],
                        ],
                        rgb,
                    );
                }
                self.stroke(&[[14., 34.], [46., 49.], [52., 49.]], 3., hex(0x8CEFFF));
                self.eye(64., 45., 11., 16.);
                self.eye(81., 38., 8., 10.);
            }
            Prism => {
                self.silhouette(
                    [44., 6.],
                    &[
                        [47., 3., 53., 3., 56., 6.],
                        [70., 20., 79., 29., 94., 44.],
                        [97., 47., 97., 53., 94., 56.],
                        [81., 69., 69., 81., 56., 94.],
                        [53., 97., 47., 97., 44., 94.],
                        [30., 80., 20., 70., 6., 56.],
                        [3., 53., 3., 47., 6., 44.],
                        [22., 28., 31., 19., 44., 6.],
                    ],
                    0x9872F3,
                );
                self.fill(
                    [51., 48.],
                    &[[50., 5.], [74., 57.], [50., 95.], [26., 57.]],
                    hex(0xBA98FF),
                    true,
                );
                self.fill(
                    [29., 39.],
                    &[[50., 5.], [26., 57.], [5., 50.]],
                    hex(0xD8C3FF),
                    true,
                );
                self.fill(
                    [53., 69.],
                    &[[26., 57.], [74., 57.], [50., 95.]],
                    hex(0xA57EF8),
                    false,
                );
                self.eye(40., 47., 8., 14.);
                self.stroke(&[[64., 43.], [56., 48.], [65., 50.]], 4., ink);
            }
            Loom => {
                self.silhouette(
                    [7., 83.],
                    &[
                        [0., 57., 36., 67., 52., 51.],
                        [50., 73., 34., 93., 18., 92.],
                        [13., 92., 9., 89., 7., 83.],
                    ],
                    0x1D9E7C,
                );
                self.silhouette(
                    [18., 92.],
                    &[
                        [41., 83., 31., 36., 51., 17.],
                        [69., 0., 95., 12., 95., 37.],
                        [94., 63., 78., 77., 58., 77.],
                        [34., 76., 34., 91., 18., 92.],
                    ],
                    0x36DA9F,
                );
                for x in [63., 82.] {
                    self.stroke(
                        &cubic([x - 5., 42.], &[[x - 4., 35., x + 4., 35., x + 5., 42.]]),
                        3.9,
                        ink,
                    );
                }
                self.stroke(
                    &cubic([47., 40.], &[[49., 27., 55., 21., 64., 19.]]),
                    3.2,
                    hex(0xA3F9D5),
                );
            }
            Vesper => {
                self.silhouette(
                    [46., 7.],
                    &[
                        [49., 5., 51., 5., 54., 7.],
                        [64., 14., 75., 19., 87., 21.],
                        [91., 22., 91., 26., 90., 35.],
                        [89., 66., 77., 79., 53., 94.],
                        [51., 95., 49., 95., 47., 94.],
                        [23., 79., 11., 66., 10., 35.],
                        [9., 26., 9., 22., 13., 21.],
                        [25., 19., 36., 14., 46., 7.],
                    ],
                    0xFFBC32,
                );
                let rim = cubic(
                    [50., 18.],
                    &[
                        [60., 25., 70., 28., 81., 30.],
                        [79., 56., 74., 67., 50., 83.],
                        [26., 67., 21., 56., 19., 30.],
                        [30., 28., 40., 25., 50., 18.],
                    ],
                );
                self.stroke(&rim, 4.4, hex(0xFFE8A3));
                for x in [37., 63.] {
                    self.fill(
                        [x, 46.],
                        &cubic([x - 6., 43.], &[[x - 6., 55., x + 6., 55., x + 6., 43.]]),
                        ink,
                        false,
                    );
                    self.stroke(&[[x - 7., 43.], [x + 7., 43.]], 3.2, ink);
                }
            }
            Drift => {
                self.silhouette(
                    [5., 88.],
                    &[
                        [15., 72., 25., 58., 29., 49.],
                        [21., 50., 10., 56., 18., 46.],
                        [27., 34., 39., 18., 48., 12.],
                        [66., 0., 96., 10., 95., 36.],
                        [95., 56., 68., 69., 52., 81.],
                        [45., 86., 48., 77., 50., 71.],
                        [34., 78., 19., 87., 8., 92.],
                        [4., 94., 3., 91., 5., 88.],
                    ],
                    0x529BFF,
                );
                self.silhouette(
                    [27., 69.],
                    &[
                        [31., 58., 41., 25., 57., 15.],
                        [76., 3., 98., 27., 86., 46.],
                        [80., 56., 69., 63., 53., 57.],
                        [40., 62., 28., 72., 27., 69.],
                    ],
                    0x7ABCFF,
                );
                for x in [60., 81.] {
                    self.eye(x, 33., 11.5, 16.);
                    self.fill(
                        [x + 1.5, 30.],
                        &circle(x + 1.5, 30., 2.7),
                        hex(0xFBFBFF),
                        false,
                    );
                }
                self.stroke(&[[7., 68.], [15., 60.]], 3., hex(0x5196D8));
                self.stroke(&[[30., 91.], [41., 84.]], 3., hex(0x5196D8));
            }
        }
    }
    fn icon(&mut self, kind: RailIconKind, color: Color) {
        use RailIconKind::*;
        let mut line = |pts: &[Pt]| self.stroke(pts, 8.3, color);
        match kind {
            Chat => {
                let mut path = cubic(
                    [30., 75.],
                    &[
                        [6., 64., 7., 13., 49., 13.],
                        [100., 13., 99., 80., 53., 80.],
                    ],
                );
                path.extend([[45., 79.], [24., 89.], [30., 75.]]);
                line(&path);
            }
            Inbox => {
                line(&[
                    [10., 53.],
                    [24., 18.],
                    [76., 18.],
                    [90., 53.],
                    [90., 76.],
                    [85., 82.],
                    [15., 82.],
                    [10., 76.],
                    [10., 53.],
                    [34., 53.],
                    [41., 64.],
                    [59., 64.],
                    [66., 53.],
                    [90., 53.],
                ]);
            }
            Team => {
                line(&circle(39., 33., 17.));
                line(&cubic([9., 83.], &[[9., 51., 68., 51., 68., 83.]]));
                line(&cubic([68., 19.], &[[84., 23., 84., 45., 69., 49.]]));
                line(&cubic([74., 61.], &[[86., 64., 91., 72., 91., 82.]]));
            }
            Automations => {
                line(&circle(50., 50., 37.));
                line(&[[50., 28.], [50., 51.], [65., 59.]]);
            }
            DataSql => {
                line(&rounded(11., 15., 78., 70., 12.));
                line(&[[11., 39.], [89., 39.]]);
                line(&[[11., 61.], [89., 61.]]);
                line(&[[39., 39.], [39., 85.]]);
            }
            AppsHtml => {
                for x in [12., 58.] {
                    for y in [12., 58.] {
                        line(&rounded(x, y, 30., 30., 8.));
                    }
                }
            }
            RemoteScreen => {
                line(&rounded(9., 15., 82., 55., 10.));
                line(&[[50., 70.], [50., 86.]]);
                line(&[[34., 86.], [66., 86.]]);
            }
            Pairing => {
                line(&rounded(26., 8., 48., 84., 11.));
                line(&[[45., 78.], [55., 78.]]);
            }
            Settings => {
                for (y, x) in [(24., 36.), (50., 66.), (76., 42.)] {
                    line(&[[12., y], [x - 9., y]]);
                    line(&circle(x, y, 9.));
                    line(&[[x + 9., y], [88., y]]);
                }
            }
            Plus => {
                line(&[[16., 50.], [84., 50.]]);
                line(&[[50., 16.], [50., 84.]]);
            }
            Send => {
                line(&[[50., 15.], [50., 85.]]);
                line(&[[20., 45.], [50., 15.], [80., 45.]]);
            }
            Search => {
                line(&circle(42., 42., 30.));
                line(&[[64., 64.], [88., 88.]]);
            }
            Check => line(&[[13., 52.], [39., 78.], [87., 23.]]),
            Chevron => line(&[[36., 18.], [68., 50.], [36., 82.]]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn folded_silhouette_preserves_notch_area() {
        let mut area = 0.;
        tessellate(
            &[[0., 0.], [4., 0.], [4., 4.], [2., 2.], [0., 4.]],
            |[a, b, c, d]| {
                area += ((b[0] - a[0]) + (c[0] - d[0])) * (d[1] - a[1]) / 2.;
            },
        );
        assert_eq!(area, 12.);
    }
    #[test]
    fn each_contour_band_has_two_triangles_per_edge() {
        let mut indices = vec![];
        for ring in 1..=7 {
            append_band(&mut indices, 0, ring, 9);
        }
        assert_eq!(indices.len(), 9 * 3 * (1 + 2 * 6));
        assert!(indices.iter().all(|&v| v <= 7 * 9));
    }
    #[test]
    fn contours_wind_around_the_shading_origin() {
        for shape in CAST.iter().map(|s| s.1).chain([Fold]) {
            let [x, y] = [50., 50.];
            for pair in outline(shape).windows(2) {
                let [a, b] = pair[0];
                let [c, d] = pair[1];
                assert!(
                    (a - x) * (d - y) - (b - y) * (c - x) > -0.01,
                    "{shape:?} {pair:?}"
                );
            }
        }
    }
    #[test]
    fn distinct_cast_and_stable_custom_identity() {
        for (name, form) in CAST {
            assert_eq!(character_for_bot(&name.to_uppercase(), "id"), form);
        }
        assert_eq!(
            character_for_bot("one", "id"),
            character_for_bot("two", "id")
        );
    }
}
