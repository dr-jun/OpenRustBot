//! Pure-Rust GPU-accelerated Native Charts Widget (`iced::advanced::Widget`, zero JS/WebView).
//!
//! Supports Bar, Grouped Bar, Line, Area, Scatter, Histogram, Pie/Donut, and Heatmap
//! with axes, horizontal gridlines, interactive hover tooltips, and OpenMausBot skin tokens.

use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer::{self, Quad};
use iced::advanced::text::{self, Renderer as TextRenderer};
use iced::advanced::widget::Tree;
use iced::advanced::{Clipboard, Shell, Widget};
use iced::{
    Alignment, Background, Border, Color, Element, Event, Font, Length, Pixels, Point, Rectangle,
    Shadow, Size, Theme, alignment, mouse,
};
use serde::{Deserialize, Serialize};

use crate::theme::SkinPalette;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChartKind {
    Bar,
    Line,
    Area,
    Scatter,
    Histogram,
    Pie,
    Heatmap,
}

impl ChartKind {
    pub const ALL: [ChartKind; 7] = [
        ChartKind::Bar,
        ChartKind::Line,
        ChartKind::Area,
        ChartKind::Scatter,
        ChartKind::Histogram,
        ChartKind::Pie,
        ChartKind::Heatmap,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ChartKind::Bar => "Bar",
            ChartKind::Line => "Line",
            ChartKind::Area => "Area",
            ChartKind::Scatter => "Scatter",
            ChartKind::Histogram => "Histogram",
            ChartKind::Pie => "Pie / Share",
            ChartKind::Heatmap => "Heatmap",
        }
    }
}

impl std::fmt::Display for ChartKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChartSeries {
    pub name: String,
    pub values: Vec<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChartSpec {
    pub title: String,
    pub kind: ChartKind,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub series: Vec<ChartSeries>,
    #[serde(default)]
    pub unit: String,
}

impl ChartSpec {
    /// Parses a JSON chart specification embedded in chat markdown (` ```chart ... ``` `)
    /// or emitted by Data Sheet / Usage analytics.
    pub fn from_json_str(raw: &str) -> Option<Self> {
        serde_json::from_str::<ChartSpec>(raw.trim()).ok()
    }

    pub fn sample_spend_chart() -> Self {
        Self {
            title: "Daily AI Spend & Token Volume".to_string(),
            kind: ChartKind::Bar,
            labels: vec![
                "Mon".into(),
                "Tue".into(),
                "Wed".into(),
                "Thu".into(),
                "Fri".into(),
                "Sat".into(),
                "Sun".into(),
            ],
            series: vec![
                ChartSeries {
                    name: "Claude Sonnet".into(),
                    values: vec![1.4, 2.1, 1.8, 3.2, 2.7, 0.9, 1.6],
                },
                ChartSeries {
                    name: "Claude Opus".into(),
                    values: vec![0.6, 0.9, 1.4, 1.1, 1.5, 0.4, 0.8],
                },
            ],
            unit: "$".into(),
        }
    }
}

pub fn chart_widget<'a, Message: 'a>(
    spec: &'a ChartSpec,
    palette: SkinPalette,
    height: f32,
) -> Element<'a, Message> {
    Element::new(NativeChart {
        spec,
        palette,
        height,
    })
}

struct NativeChart<'a> {
    spec: &'a ChartSpec,
    palette: SkinPalette,
    height: f32,
}

#[derive(Default)]
struct ChartState {
    hovered: Option<Point>,
}

impl<'a, Message> Widget<Message, Theme, iced::Renderer> for NativeChart<'a> {
    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<ChartState>()
    }

    fn state(&self) -> iced::advanced::widget::tree::State {
        iced::advanced::widget::tree::State::new(ChartState::default())
    }

    fn size(&self) -> Size<Length> {
        Size {
            width: Length::Fill,
            height: Length::Fixed(self.height),
        }
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let size = limits.resolve(Length::Fill, Length::Fixed(self.height), Size::ZERO);
        layout::Node::new(size)
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &iced::Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        if let Event::Mouse(mouse::Event::CursorMoved { .. }) = event {
            let state = tree.state.downcast_mut::<ChartState>();
            let next = cursor.position_in(layout.bounds());
            if state.hovered != next {
                state.hovered = next;
                shell.request_redraw();
            }
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let state = tree.state.downcast_ref::<ChartState>();
        let p = self.palette;

        // Outer card background
        fill_rect(renderer, bounds, p.card, p.border, 1.0, p.radius_lg);

        // Title & legend header
        let pad = 18.0;
        draw_text(
            renderer,
            &self.spec.title,
            Point::new(bounds.x + pad, bounds.y + 14.0),
            Size::new((bounds.width - pad * 2.0).max(40.0), 22.0),
            13.5,
            p.ink,
            Alignment::Start,
            bounds,
        );

        let mut legend_x = bounds.x + pad;
        let legend_y = bounds.y + 36.0;
        for (idx, series) in self.spec.series.iter().enumerate() {
            let color = p.series_color(idx);
            fill_rect(
                renderer,
                Rectangle::new(Point::new(legend_x, legend_y + 3.0), Size::new(10.0, 10.0)),
                color,
                Color::TRANSPARENT,
                0.0,
                5.0,
            );
            let label_w = (series.name.len() as f32 * 7.4 + 8.0).clamp(44.0, 220.0);
            draw_text(
                renderer,
                &series.name,
                Point::new(legend_x + 15.0, legend_y),
                Size::new(label_w, 16.0),
                11.5,
                p.muted,
                Alignment::Start,
                bounds,
            );
            legend_x += 24.0 + label_w;
            if legend_x > bounds.x + bounds.width - 80.0 {
                break;
            }
        }

        let plot = Rectangle::new(
            Point::new(bounds.x + 70.0, bounds.y + 62.0),
            Size::new(
                (bounds.width - 92.0).max(60.0),
                (bounds.height - 96.0).max(40.0),
            ),
        );

        let (min_val, max_val) = value_range(self.spec);
        let span = (max_val - min_val).max(1e-6);

        // Draw horizontal gridlines + Y ticks (except Pie / Heatmap)
        if !matches!(self.spec.kind, ChartKind::Pie | ChartKind::Heatmap) {
            let ticks = 4usize;
            for t in 0..=ticks {
                let frac = t as f32 / ticks as f32;
                let y = plot.y + plot.height - frac * plot.height;
                fill_rect(
                    renderer,
                    Rectangle::new(Point::new(plot.x, y), Size::new(plot.width, 1.0)),
                    Color {
                        a: if t == 0 { 0.45 } else { 0.18 },
                        ..p.border
                    },
                    Color::TRANSPARENT,
                    0.0,
                    0.0,
                );
                let val = min_val + (frac as f64) * span;
                let lbl = format_metric(val, &self.spec.unit);
                draw_text(
                    renderer,
                    &lbl,
                    Point::new(plot.x - 10.0, y - 6.0),
                    Size::new(58.0, 14.0),
                    10.5,
                    p.tertiary,
                    Alignment::End,
                    bounds,
                );
            }
        }

        let mut hover_tip: Option<(Point, String)> = None;
        let hover_abs = state
            .hovered
            .map(|pt| Point::new(bounds.x + pt.x, bounds.y + pt.y));

        match self.spec.kind {
            ChartKind::Bar | ChartKind::Histogram => {
                let cols = col_count(self.spec);
                if cols > 0 {
                    let s_count = self.spec.series.len().max(1);
                    let group_w = plot.width / cols as f32;
                    let inner_pad = if self.spec.kind == ChartKind::Histogram {
                        2.0
                    } else {
                        (group_w * 0.16).clamp(3.0, 14.0)
                    };
                    let usable = (group_w - inner_pad * 2.0).max(4.0);
                    let bar_w = (usable / s_count as f32).max(2.0);
                    for c in 0..cols {
                        for (s_idx, series) in self.spec.series.iter().enumerate() {
                            let val = series.values.get(c).copied().unwrap_or(0.0);
                            let h = (((val - min_val) / span).clamp(0.0, 1.0) as f32) * plot.height;
                            let bx = plot.x + c as f32 * group_w + inner_pad + s_idx as f32 * bar_w;
                            let by = plot.y + plot.height - h;
                            let bar = Rectangle::new(
                                Point::new(bx + 2.0, by),
                                Size::new((bar_w - 6.0).max(3.0), h.max(3.0)),
                            );
                            let mut color = p.series_color(s_idx);
                            if hover_abs.is_some_and(|hp| bar.contains(hp)) {
                                color = brighten(color, 0.15);
                                let cat =
                                    self.spec.labels.get(c).map(String::as_str).unwrap_or("#");
                                hover_tip = Some((
                                    Point::new(bar.x + bar.width * 0.5, bar.y),
                                    format!(
                                        "{cat} · {}: {}",
                                        series.name,
                                        format_metric(val, &self.spec.unit)
                                    ),
                                ));
                            }
                            fill_rect(renderer, bar, color, Color::TRANSPARENT, 0.0, 5.0);
                        }
                        if let Some(lbl) = self.spec.labels.get(c) {
                            draw_text(
                                renderer,
                                lbl,
                                Point::new(
                                    plot.x + (c as f32 + 0.5) * group_w,
                                    plot.y + plot.height + 8.0,
                                ),
                                Size::new(group_w.max(36.0), 16.0),
                                11.0,
                                p.muted,
                                Alignment::Center,
                                bounds,
                            );
                        }
                    }
                }
            }
            ChartKind::Line | ChartKind::Area | ChartKind::Scatter => {
                let cols = col_count(self.spec);
                if cols > 0 {
                    let step_x = if cols > 1 {
                        plot.width / (cols - 1) as f32
                    } else {
                        0.0
                    };
                    for (s_idx, series) in self.spec.series.iter().enumerate() {
                        let color = p.series_color(s_idx);
                        let points: Vec<Point> = series
                            .values
                            .iter()
                            .enumerate()
                            .map(|(i, &v)| {
                                let x = if cols == 1 {
                                    plot.x + plot.width * 0.5
                                } else {
                                    plot.x + i as f32 * step_x
                                };
                                let y = plot.y + plot.height
                                    - (((v - min_val) / span).clamp(0.0, 1.0) as f32) * plot.height;
                                Point::new(x, y)
                            })
                            .collect();

                        // Area fill using dense vertical strips (zero extra geometry crate)
                        if self.spec.kind == ChartKind::Area && points.len() >= 2 {
                            let fill_col = Color { a: 0.22, ..color };
                            for seg in points.windows(2) {
                                let (a, b) = (seg[0], seg[1]);
                                let steps = ((b.x - a.x).abs() / 3.0).ceil().max(1.0) as usize;
                                for k in 0..steps {
                                    let t = k as f32 / steps as f32;
                                    let x = a.x + (b.x - a.x) * t;
                                    let y = a.y + (b.y - a.y) * t;
                                    let strip = Rectangle::new(
                                        Point::new(x, y),
                                        Size::new(3.5, (plot.y + plot.height - y).max(1.0)),
                                    );
                                    fill_rect(
                                        renderer,
                                        strip,
                                        fill_col,
                                        Color::TRANSPARENT,
                                        0.0,
                                        0.0,
                                    );
                                }
                            }
                        }

                        // Line segments via Bresenham-stepped GPU micro-quads
                        if matches!(self.spec.kind, ChartKind::Line | ChartKind::Area)
                            && points.len() >= 2
                        {
                            for seg in points.windows(2) {
                                draw_segment(renderer, seg[0], seg[1], color, 2.4);
                            }
                        }

                        // Data points + hover detection
                        let r = if self.spec.kind == ChartKind::Scatter {
                            5.0
                        } else {
                            3.8
                        };
                        for (i, pt) in points.iter().enumerate() {
                            let hit = Rectangle::new(
                                Point::new(pt.x - r - 4.0, pt.y - r - 4.0),
                                Size::new((r + 4.0) * 2.0, (r + 4.0) * 2.0),
                            );
                            let is_hot = hover_abs.is_some_and(|hp| hit.contains(hp));
                            let dot_r = if is_hot { r + 2.0 } else { r };
                            fill_rect(
                                renderer,
                                Rectangle::new(
                                    Point::new(pt.x - dot_r, pt.y - dot_r),
                                    Size::new(dot_r * 2.0, dot_r * 2.0),
                                ),
                                if is_hot { brighten(color, 0.2) } else { color },
                                p.card,
                                1.2,
                                dot_r,
                            );
                            if is_hot {
                                let val = series.values.get(i).copied().unwrap_or(0.0);
                                let cat =
                                    self.spec.labels.get(i).map(String::as_str).unwrap_or("#");
                                hover_tip = Some((
                                    *pt,
                                    format!(
                                        "{cat} · {}: {}",
                                        series.name,
                                        format_metric(val, &self.spec.unit)
                                    ),
                                ));
                            }
                        }
                    }

                    // X-axis labels
                    let label_step = (cols / 7).max(1);
                    for (i, lbl) in self.spec.labels.iter().enumerate() {
                        if i % label_step != 0 && i + 1 != cols {
                            continue;
                        }
                        let x = if cols == 1 {
                            plot.x + plot.width * 0.5
                        } else {
                            plot.x + i as f32 * step_x
                        };
                        draw_text(
                            renderer,
                            lbl,
                            Point::new(x - 24.0, plot.y + plot.height + 6.0),
                            Size::new(48.0, 16.0),
                            10.5,
                            p.tertiary,
                            Alignment::Center,
                            bounds,
                        );
                    }
                }
            }
            ChartKind::Pie => {
                // Proportional segmented bar / waffle ring rendered cleanly with native quads
                let vals: Vec<(String, f64)> = if let Some(first) = self.spec.series.first() {
                    first
                        .values
                        .iter()
                        .enumerate()
                        .map(|(i, &v)| {
                            let lbl = self
                                .spec
                                .labels
                                .get(i)
                                .cloned()
                                .unwrap_or_else(|| format!("Slice {}", i + 1));
                            (lbl, v.max(0.0))
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let total: f64 = vals.iter().map(|(_, v)| *v).sum::<f64>().max(1e-6);
                let bar_rect = Rectangle::new(
                    Point::new(plot.x, plot.y + 14.0),
                    Size::new(plot.width, 34.0),
                );
                let mut cursor_x = bar_rect.x;
                for (i, (lbl, v)) in vals.iter().enumerate() {
                    let frac = (*v / total) as f32;
                    let w = (frac * bar_rect.width).max(2.0);
                    let seg = Rectangle::new(
                        Point::new(cursor_x, bar_rect.y),
                        Size::new(w, bar_rect.height),
                    );
                    let col = p.series_color(i);
                    let hot = hover_abs.is_some_and(|hp| seg.contains(hp));
                    fill_rect(
                        renderer,
                        seg,
                        if hot { brighten(col, 0.16) } else { col },
                        p.card,
                        1.0,
                        4.0,
                    );
                    if hot {
                        hover_tip = Some((
                            Point::new(seg.x + seg.width * 0.5, seg.y),
                            format!(
                                "{lbl}: {} ({:.1}%)",
                                format_metric(*v, &self.spec.unit),
                                frac * 100.0
                            ),
                        ));
                    }
                    // Breakdown row below the stacked bar
                    let row_y = bar_rect.y + 46.0 + (i as f32) * 18.0;
                    if row_y + 16.0 < bounds.y + bounds.height - 6.0 {
                        fill_rect(
                            renderer,
                            Rectangle::new(Point::new(plot.x, row_y + 3.0), Size::new(10.0, 10.0)),
                            col,
                            Color::TRANSPARENT,
                            0.0,
                            3.0,
                        );
                        draw_text(
                            renderer,
                            &format!(
                                "{lbl} — {} ({:.1}%)",
                                format_metric(*v, &self.spec.unit),
                                frac * 100.0
                            ),
                            Point::new(plot.x + 16.0, row_y),
                            Size::new(plot.width - 20.0, 16.0),
                            11.5,
                            p.ink,
                            Alignment::Start,
                            bounds,
                        );
                    }
                    cursor_x += w;
                }
            }
            ChartKind::Heatmap => {
                let rows = self.spec.series.len().max(1);
                let cols = col_count(self.spec).max(1);
                let cell_w = plot.width / cols as f32;
                let cell_h = plot.height / rows as f32;
                for (r, series) in self.spec.series.iter().enumerate() {
                    draw_text(
                        renderer,
                        &series.name,
                        Point::new(bounds.x + 4.0, plot.y + r as f32 * cell_h + cell_h * 0.3),
                        Size::new(44.0, 16.0),
                        10.0,
                        p.tertiary,
                        Alignment::End,
                        bounds,
                    );
                    for c in 0..cols {
                        let v = series.values.get(c).copied().unwrap_or(0.0);
                        let intensity = (((v - min_val) / span).clamp(0.0, 1.0) as f32).max(0.08);
                        let cell = Rectangle::new(
                            Point::new(
                                plot.x + c as f32 * cell_w + 1.5,
                                plot.y + r as f32 * cell_h + 1.5,
                            ),
                            Size::new((cell_w - 3.0).max(2.0), (cell_h - 3.0).max(2.0)),
                        );
                        let col = Color {
                            a: 0.15 + intensity * 0.85,
                            ..p.accent
                        };
                        fill_rect(renderer, cell, col, p.card, 0.5, 4.0);
                        if hover_abs.is_some_and(|hp| cell.contains(hp)) {
                            let lbl = self.spec.labels.get(c).map(String::as_str).unwrap_or("#");
                            hover_tip = Some((
                                Point::new(cell.x + cell.width * 0.5, cell.y),
                                format!(
                                    "{} / {lbl}: {}",
                                    series.name,
                                    format_metric(v, &self.spec.unit)
                                ),
                            ));
                        }
                    }
                }
            }
        }

        // Hover tooltip badge
        if let Some((anchor, tip)) = hover_tip {
            let tip_w = (tip.len() as f32 * 7.2 + 20.0).clamp(90.0, bounds.width - 16.0);
            let tip_h = 24.0;
            let tx = (anchor.x - tip_w * 0.5)
                .clamp(bounds.x + 8.0, bounds.x + bounds.width - tip_w - 8.0);
            let ty = (anchor.y - tip_h - 6.0).max(bounds.y + 6.0);
            let box_rect = Rectangle::new(Point::new(tx, ty), Size::new(tip_w, tip_h));
            fill_rect(renderer, box_rect, p.raised, p.accent_border, 1.0, 6.0);
            draw_text(
                renderer,
                &tip,
                Point::new(tx + 8.0, ty + 5.0),
                Size::new(tip_w - 16.0, 16.0),
                11.5,
                p.ink,
                Alignment::Center,
                bounds,
            );
        }
    }
}

fn col_count(spec: &ChartSpec) -> usize {
    let max_series = spec
        .series
        .iter()
        .map(|s| s.values.len())
        .max()
        .unwrap_or(0);
    spec.labels.len().max(max_series)
}

fn value_range(spec: &ChartSpec) -> (f64, f64) {
    let mut min_v = f64::INFINITY;
    let mut max_v = f64::NEG_INFINITY;
    for s in &spec.series {
        for &v in &s.values {
            if v.is_finite() {
                min_v = min_v.min(v);
                max_v = max_v.max(v);
            }
        }
    }
    if !min_v.is_finite() || !max_v.is_finite() {
        return (0.0, 1.0);
    }
    if matches!(
        spec.kind,
        ChartKind::Bar | ChartKind::Histogram | ChartKind::Area
    ) {
        min_v = min_v.min(0.0);
    }
    if (max_v - min_v).abs() < 1e-9 {
        (min_v.min(0.0), max_v + 1.0)
    } else {
        (min_v, max_v * 1.08)
    }
}

fn format_metric(v: f64, unit: &str) -> String {
    let body = if v.abs() >= 1_000_000.0 {
        format!("{:.1}M", v / 1_000_000.0)
    } else if v.abs() >= 1_000.0 {
        format!("{:.1}k", v / 1_000.0)
    } else if (v - v.round()).abs() < 0.01 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v:.2}")
    };
    if unit == "$" {
        format!("${body}")
    } else if unit.is_empty() {
        body
    } else {
        format!("{body}{unit}")
    }
}

fn brighten(c: Color, delta: f32) -> Color {
    Color {
        r: (c.r + delta).min(1.0),
        g: (c.g + delta).min(1.0),
        b: (c.b + delta).min(1.0),
        a: c.a,
    }
}

fn fill_rect(
    renderer: &mut iced::Renderer,
    bounds: Rectangle,
    bg: Color,
    border_color: Color,
    border_width: f32,
    radius: f32,
) {
    <iced::Renderer as iced::advanced::Renderer>::fill_quad(
        renderer,
        Quad {
            bounds,
            border: Border {
                color: border_color,
                width: border_width,
                radius: radius.into(),
            },
            shadow: Shadow::default(),
            snap: true,
        },
        Background::Color(bg),
    );
}

fn draw_segment(renderer: &mut iced::Renderer, a: Point, b: Point, color: Color, thickness: f32) {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let dist = (dx * dx + dy * dy).sqrt();
    let steps = (dist / 1.5).ceil().max(1.0) as usize;
    let half = thickness * 0.5;
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let x = a.x + dx * t - half;
        let y = a.y + dy * t - half;
        fill_rect(
            renderer,
            Rectangle::new(Point::new(x, y), Size::new(thickness, thickness)),
            color,
            Color::TRANSPARENT,
            0.0,
            half,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text(
    renderer: &mut iced::Renderer,
    content: &str,
    position: Point,
    bounds: Size,
    size: f32,
    color: Color,
    align_x: Alignment,
    clip: Rectangle,
) {
    renderer.fill_text(
        text::Text {
            content: content.to_owned(),
            bounds,
            size: Pixels(size),
            line_height: text::LineHeight::default(),
            font: Font::DEFAULT,
            align_x: align_x.into(),
            align_y: alignment::Vertical::Top,
            shaping: text::Shaping::Advanced,
            wrapping: text::Wrapping::None,
        },
        position,
        color,
        clip,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chart_json_spec_and_computes_bounds() {
        let raw = r#"{"title":"Latency","kind":"line","labels":["t1","t2"],"series":[{"name":"p95","values":[12.5, 44.0]}],"unit":"ms"}"#;
        let spec = ChartSpec::from_json_str(raw).expect("valid chart JSON");
        assert_eq!(spec.kind, ChartKind::Line);
        assert_eq!(col_count(&spec), 2);
        let (min_v, max_v) = value_range(&spec);
        assert!(min_v <= 12.5 && max_v >= 44.0);
        assert_eq!(format_metric(1250.0, "ms"), "1.2k ms".replace(" ", ""));
        assert_eq!(format_metric(2.5, "$"), "$2.50");
    }
}
