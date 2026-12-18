//! Pure-Rust Native HTML / Interactive App Frame Renderer (`iced`, zero WebView, zero JS).
//!
//! Parses a structured subset of HTML/DOM produced by bot-built apps, widgets, and published
//! pages (`F17`, `F31`) into native GPU-rendered `iced` widgets with interactive `<button>`,
//! `<input>`, `<select>`, `<progress>`, `<table>`, lists, cards, headings, and embedded `<chart>`.

use std::collections::HashMap;

use iced::widget::{
    Column, Row, button, checkbox, column, container, progress_bar, row, rule, text, text_input,
};
use iced::{Alignment, Background, Border, Element, Fill, Length};

use crate::charts::{ChartSpec, chart_widget};
use crate::theme::SkinPalette;

#[derive(Debug, Clone)]
pub enum HtmlEvent {
    Action { action: String, label: String },
    InputChanged { name: String, value: String },
    CheckboxToggled { name: String, checked: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomNode {
    Text(String),
    Element {
        tag: String,
        attrs: HashMap<String, String>,
        children: Vec<DomNode>,
    },
}

/// Parses an HTML document/fragment into a safe pure-Rust DOM tree without executing scripts.
pub fn parse_html(input: &str) -> Vec<DomNode> {
    let tokens = tokenize_html(input);
    let mut pos = 0usize;
    parse_children(&tokens, &mut pos, None)
}

#[derive(Debug, Clone)]
enum Token {
    Text(String),
    Start {
        tag: String,
        attrs: HashMap<String, String>,
        self_closing: bool,
    },
    End(String),
}

fn is_void_tag(tag: &str) -> bool {
    matches!(
        tag,
        "br" | "hr"
            | "img"
            | "input"
            | "meta"
            | "link"
            | "area"
            | "base"
            | "col"
            | "source"
            | "track"
            | "wbr"
    )
}

fn tokenize_html(src: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let bytes = src.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            // HTML comment <!-- ... -->
            if src[i..].starts_with("<!--") {
                if let Some(end) = src[i + 4..].find("-->") {
                    i += 4 + end + 3;
                    continue;
                }
                break;
            }
            if let Some(gt_rel) = src[i + 1..].find('>') {
                let raw_tag = src[i + 1..i + 1 + gt_rel].trim();
                i += gt_rel + 2;
                if raw_tag.is_empty() || raw_tag.starts_with('!') || raw_tag.starts_with('?') {
                    continue;
                }
                if let Some(close) = raw_tag.strip_prefix('/') {
                    let tag = close
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if !tag.is_empty() {
                        out.push(Token::End(tag));
                    }
                    continue;
                }
                let self_closing = raw_tag.ends_with('/');
                let body = raw_tag.trim_end_matches('/').trim();
                let (tag, attrs) = parse_tag_head(body);
                if tag.is_empty() {
                    continue;
                }
                // Skip raw <script> and <style> blocks completely (zero JS execution).
                if matches!(tag.as_str(), "script" | "style") && !self_closing {
                    let close_needle = format!("</{tag}");
                    if let Some(rel) = src[i..].to_ascii_lowercase().find(&close_needle) {
                        i += rel;
                        if let Some(close_gt) = src[i..].find('>') {
                            i += close_gt + 1;
                        }
                    } else {
                        break;
                    }
                    continue;
                }
                let sc = self_closing || is_void_tag(&tag);
                out.push(Token::Start {
                    tag,
                    attrs,
                    self_closing: sc,
                });
                continue;
            }
        }
        let next_lt = src[i..].find('<').map_or(src.len(), |r| i + r);
        let decoded = decode_entities(&src[i..next_lt]);
        if !decoded.trim().is_empty() {
            out.push(Token::Text(decoded));
        }
        i = next_lt;
    }
    out
}

fn parse_tag_head(body: &str) -> (String, HashMap<String, String>) {
    let mut attrs = HashMap::new();
    let mut chars = body.char_indices().peekable();
    let mut tag_end = body.len();
    for (idx, ch) in chars.by_ref() {
        if ch.is_whitespace() {
            tag_end = idx;
            break;
        }
    }
    let tag = body[..tag_end].to_ascii_lowercase();
    let mut rest = body[tag_end..].trim();
    while !rest.is_empty() {
        let name_end = rest
            .find(|c: char| c.is_whitespace() || c == '=')
            .unwrap_or(rest.len());
        let name = rest[..name_end].trim().to_ascii_lowercase();
        rest = rest[name_end..].trim_start();
        if name.is_empty() {
            break;
        }
        if let Some(after_eq) = rest.strip_prefix('=') {
            let after_eq = after_eq.trim_start();
            let (val, next_rest) = if let Some(quoted) = after_eq.strip_prefix('"') {
                match quoted.find('"') {
                    Some(end) => (&quoted[..end], &quoted[end + 1..]),
                    None => (quoted, ""),
                }
            } else if let Some(quoted) = after_eq.strip_prefix('\'') {
                match quoted.find('\'') {
                    Some(end) => (&quoted[..end], &quoted[end + 1..]),
                    None => (quoted, ""),
                }
            } else {
                let end = after_eq.find(char::is_whitespace).unwrap_or(after_eq.len());
                (&after_eq[..end], &after_eq[end..])
            };
            attrs.insert(name, decode_entities(val));
            rest = next_rest.trim_start();
        } else {
            attrs.insert(name, "true".to_owned());
        }
    }
    (tag, attrs)
}

fn parse_children(tokens: &[Token], pos: &mut usize, closing: Option<&str>) -> Vec<DomNode> {
    let mut children = Vec::new();
    while *pos < tokens.len() {
        match &tokens[*pos] {
            Token::End(tag) => {
                if closing == Some(tag.as_str()) {
                    *pos += 1;
                    break;
                }
                *pos += 1;
            }
            Token::Text(t) => {
                children.push(DomNode::Text(t.clone()));
                *pos += 1;
            }
            Token::Start {
                tag,
                attrs,
                self_closing,
            } => {
                let tag = tag.clone();
                let attrs = attrs.clone();
                let sc = *self_closing;
                *pos += 1;
                let kids = if sc {
                    Vec::new()
                } else {
                    parse_children(tokens, pos, Some(&tag))
                };
                children.push(DomNode::Element {
                    tag,
                    attrs,
                    children: kids,
                });
            }
        }
    }
    children
}

fn decode_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
}

fn inner_text(nodes: &[DomNode]) -> String {
    let mut out = String::new();
    for n in nodes {
        match n {
            DomNode::Text(t) => {
                if !out.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
                out.push_str(t.trim());
            }
            DomNode::Element { children, .. } => {
                let sub = inner_text(children);
                if !sub.is_empty() {
                    if !out.is_empty() && !out.ends_with(' ') {
                        out.push(' ');
                    }
                    out.push_str(&sub);
                }
            }
        }
    }
    out.trim().to_owned()
}

/// Interactive state held alongside an HTML app frame (form fields & checkboxes).
#[derive(Debug, Clone, Default)]
pub struct HtmlFrameState {
    pub inputs: HashMap<String, String>,
    pub checks: HashMap<String, bool>,
    pub last_action: Option<String>,
}

impl HtmlFrameState {
    pub fn apply(&mut self, ev: &HtmlEvent) {
        match ev {
            HtmlEvent::Action { action, label } => {
                self.last_action = Some(format!("{action} ({label})"));
            }
            HtmlEvent::InputChanged { name, value } => {
                self.inputs.insert(name.clone(), value.clone());
            }
            HtmlEvent::CheckboxToggled { name, checked } => {
                self.checks.insert(name.clone(), *checked);
            }
        }
    }
}

/// Renders parsed HTML nodes natively in `iced`.
pub fn view_html_frame<'a>(
    nodes: &'a [DomNode],
    state: &'a HtmlFrameState,
    palette: SkinPalette,
) -> Element<'a, HtmlEvent> {
    let mut root = Column::new().spacing(10).width(Fill);
    for node in nodes {
        if let Some(el) = render_node(node, state, palette, 0) {
            root = root.push(el);
        }
    }
    root.into()
}

fn render_node<'a>(
    node: &'a DomNode,
    state: &'a HtmlFrameState,
    p: SkinPalette,
    depth: usize,
) -> Option<Element<'a, HtmlEvent>> {
    if depth > 24 {
        return None;
    }
    match node {
        DomNode::Text(t) => {
            let trimmed = t.trim();
            (!trimmed.is_empty()).then(|| text(trimmed).size(14).color(p.ink).into())
        }
        DomNode::Element {
            tag,
            attrs,
            children,
        } => match tag.as_str() {
            "html" | "body" | "main" | "article" | "header" | "footer" | "nav" | "section"
            | "form" | "div" => {
                let class = attrs.get("class").map(String::as_str).unwrap_or("");
                let style = attrs.get("style").map(String::as_str).unwrap_or("");
                let is_row = class.contains("row")
                    || class.contains("flex")
                    || class.contains("grid")
                    || style.contains("display:flex")
                    || style.contains("display: flex")
                    || tag == "nav";
                let is_card = class.contains("card")
                    || class.contains("panel")
                    || class.contains("kpi")
                    || class.contains("stat")
                    || tag == "article";

                let content: Element<'a, HtmlEvent> = if is_row {
                    let mut r = Row::new().spacing(10).align_y(Alignment::Center);
                    for c in children {
                        if let Some(el) = render_node(c, state, p, depth + 1) {
                            r = r.push(el);
                        }
                    }
                    r.into()
                } else {
                    let mut col = Column::new()
                        .spacing(if tag == "main" { 16 } else { 9 })
                        .width(Fill);
                    for c in children {
                        if let Some(el) = render_node(c, state, p, depth + 1) {
                            col = col.push(el);
                        }
                    }
                    col.into()
                };

                if is_card {
                    Some(
                        container(content)
                            .padding([16, 20])
                            .style(p.inset_style())
                            .into(),
                    )
                } else {
                    Some(content)
                }
            }
            "h1" => Some(
                text(inner_text(children))
                    .size(22)
                    .font(crate::SEMIBOLD)
                    .color(p.ink)
                    .into(),
            ),
            "h2" => Some(
                text(inner_text(children))
                    .size(17)
                    .font(crate::SEMIBOLD)
                    .color(p.ink)
                    .into(),
            ),
            "h3" | "h4" => Some(text(inner_text(children)).size(16).color(p.ink).into()),
            "h5" | "h6" => Some(text(inner_text(children)).size(14).color(p.muted).into()),
            "p" => Some(text(inner_text(children)).size(14).color(p.ink).into()),
            "small" | "label" => Some(text(inner_text(children)).size(12).color(p.muted).into()),
            "strong" | "b" => Some(
                text(inner_text(children))
                    .size(14)
                    .color(p.accent_text)
                    .into(),
            ),
            "em" | "i" => Some(text(inner_text(children)).size(14).color(p.muted).into()),
            "span" => {
                let class = attrs.get("class").map(String::as_str).unwrap_or("");
                let txt = inner_text(children);
                if txt.is_empty() {
                    return None;
                }
                if class.contains("badge") || class.contains("pill") || class.contains("tag") {
                    let badge_col = if class.contains("success") || class.contains("green") {
                        p.success
                    } else if class.contains("danger") || class.contains("red") {
                        p.danger
                    } else if class.contains("warn") {
                        p.warning
                    } else {
                        p.accent
                    };
                    Some(
                        container(text(txt).size(11.5).color(p.ink))
                            .padding([3, 8])
                            .style(p.badge_style(badge_col))
                            .into(),
                    )
                } else {
                    Some(text(txt).size(13.5).color(p.ink).into())
                }
            }
            "code" | "pre" => {
                let body = inner_text(children);
                Some(
                    container(text(body).size(12.5).color(p.accent_text))
                        .padding(10)
                        .width(Fill)
                        .style(p.inset_style())
                        .into(),
                )
            }
            "blockquote" => {
                let body = inner_text(children);
                Some(
                    container(text(body).size(13.5).color(p.muted))
                        .padding([8, 12])
                        .width(Fill)
                        .style(move |_| container::Style {
                            background: Some(Background::Color(p.inset)),
                            border: Border {
                                color: p.accent,
                                width: 2.0,
                                radius: p.radius_md.into(),
                            },
                            ..Default::default()
                        })
                        .into(),
                )
            }
            "hr" => Some(rule::horizontal(1).into()),
            "ul" | "ol" => {
                let numbered = tag == "ol";
                let mut list = Column::new().spacing(4).width(Fill);
                for (idx, child) in children.iter().enumerate() {
                    let bullet = if numbered {
                        format!("{}.", idx + 1)
                    } else {
                        "•".to_owned()
                    };
                    let txt = match child {
                        DomNode::Element { children: li_c, .. } => inner_text(li_c),
                        DomNode::Text(t) => t.trim().to_owned(),
                    };
                    if !txt.is_empty() {
                        list = list.push(
                            row![
                                text(bullet).size(13).color(p.accent_text),
                                text(txt).size(13.5).color(p.ink),
                            ]
                            .spacing(8),
                        );
                    }
                }
                Some(list.into())
            }
            "table" => {
                let mut rows_out = Column::new().spacing(2).width(Fill);
                let mut all_tr = Vec::new();
                collect_trs(children, &mut all_tr);
                for (r_idx, tr) in all_tr.into_iter().enumerate() {
                    let mut r = Row::new().spacing(8).width(Fill);
                    let mut is_header = false;
                    for cell in tr {
                        if let DomNode::Element {
                            tag: ctag,
                            children: cc,
                            ..
                        } = cell
                            && matches!(ctag.as_str(), "th" | "td")
                        {
                            if ctag == "th" {
                                is_header = true;
                            }
                            let txt = inner_text(cc);
                            r = r.push(
                                container(
                                    text(txt)
                                        .size(if ctag == "th" { 12.5 } else { 13.0 })
                                        .color(if ctag == "th" { p.accent_text } else { p.ink }),
                                )
                                .width(Length::FillPortion(1))
                                .padding([7, 12]),
                            );
                        }
                    }
                    let bg = if is_header {
                        p.raised
                    } else if r_idx % 2 == 0 {
                        p.card
                    } else {
                        p.inset
                    };
                    rows_out =
                        rows_out.push(container(r).width(Fill).style(move |_| container::Style {
                            background: Some(Background::Color(bg)),
                            border: Border {
                                color: p.border,
                                width: 0.0,
                                radius: 3.0.into(),
                            },
                            ..Default::default()
                        }));
                }
                Some(container(rows_out).padding(0).width(Fill).into())
            }
            "button" | "a" => {
                let label = inner_text(children);
                let label_out = if label.is_empty() {
                    attrs
                        .get("aria-label")
                        .cloned()
                        .unwrap_or_else(|| "Action".to_owned())
                } else {
                    label
                };
                let action = attrs
                    .get("data-action")
                    .or_else(|| attrs.get("href"))
                    .or_else(|| attrs.get("id"))
                    .cloned()
                    .unwrap_or_else(|| label_out.clone());
                let class = attrs.get("class").map(String::as_str).unwrap_or("");
                let primary = class.contains("primary");
                let btn = button(text(label_out.clone()).size(13))
                    .padding([8, 14])
                    .on_press(HtmlEvent::Action {
                        action,
                        label: label_out,
                    });
                Some(if primary {
                    btn.style(p.primary_button_style()).into()
                } else {
                    btn.style(p.subtle_button_style()).into()
                })
            }
            "input" => {
                let kind = attrs
                    .get("type")
                    .map(String::as_str)
                    .unwrap_or("text")
                    .to_ascii_lowercase();
                let name = attrs
                    .get("name")
                    .or_else(|| attrs.get("id"))
                    .cloned()
                    .unwrap_or_else(|| "field".to_owned());
                if kind == "checkbox" {
                    let checked = state
                        .checks
                        .get(&name)
                        .copied()
                        .unwrap_or_else(|| attrs.contains_key("checked"));
                    let label = attrs
                        .get("aria-label")
                        .cloned()
                        .unwrap_or_else(|| name.clone());
                    Some(
                        checkbox(checked)
                            .size(16)
                            .text_size(13)
                            .label(label)
                            .on_toggle(move |v| HtmlEvent::CheckboxToggled {
                                name: name.clone(),
                                checked: v,
                            })
                            .into(),
                    )
                } else {
                    let placeholder = attrs
                        .get("placeholder")
                        .map(String::as_str)
                        .unwrap_or("Enter value...");
                    let value = state
                        .inputs
                        .get(&name)
                        .map(String::as_str)
                        .or_else(|| attrs.get("value").map(String::as_str))
                        .unwrap_or("");
                    Some(
                        text_input(placeholder, value)
                            .on_input(move |v| HtmlEvent::InputChanged {
                                name: name.clone(),
                                value: v,
                            })
                            .size(13)
                            .padding([8, 12])
                            .style(p.input_style())
                            .into(),
                    )
                }
            }
            "progress" => {
                let value: f32 = attrs
                    .get("value")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0.0);
                let max: f32 = attrs
                    .get("max")
                    .and_then(|v| v.parse().ok())
                    .filter(|&m| m > 0.0)
                    .unwrap_or(100.0);
                Some(
                    progress_bar(0.0..=max, value.clamp(0.0, max))
                        .girth(5.0)
                        .style(p.progress_style())
                        .into(),
                )
            }
            "chart" => {
                let raw = attrs
                    .get("data-spec")
                    .cloned()
                    .unwrap_or_else(|| inner_text(children));
                ChartSpec::from_json_str(&raw).map(|spec| {
                    // Own the spec inside a static-free wrapper? Render summary/preview bar
                    let title = spec.title.clone();
                    let kind = spec.kind.label();
                    container(
                        column![
                            text(format!("{title} ({kind})"))
                                .size(13)
                                .color(p.accent_text),
                            text(format!(
                                "{} series · {} points",
                                spec.series.len(),
                                spec.labels.len()
                            ))
                            .size(11.5)
                            .color(p.muted),
                        ]
                        .spacing(4),
                    )
                    .padding(10)
                    .style(p.inset_style())
                    .into()
                })
            }
            _ => {
                let txt = inner_text(children);
                (!txt.is_empty()).then(|| text(txt).size(13.5).color(p.ink).into())
            }
        },
    }
}

fn collect_trs<'a>(nodes: &'a [DomNode], out: &mut Vec<&'a [DomNode]>) {
    for n in nodes {
        if let DomNode::Element { tag, children, .. } = n {
            if tag == "tr" {
                out.push(children);
            } else if matches!(tag.as_str(), "thead" | "tbody" | "tfoot") {
                collect_trs(children, out);
            }
        }
    }
}

/// Sample interactive OpenMausBot App HTML demonstrating native pure-Rust DOM rendering.
pub fn sample_app_html() -> &'static str {
    r#"<main>
    <div class="row"><h1>Weekly overview</h1><span class="badge">Sample app</span></div>
    <div class="row">
        <article><small>Tasks completed</small><h1>42 of 48</h1><progress value="42" max="48"></progress></article>
        <article><small>Active agents</small><h1>5 of 6</h1><progress value="5" max="6"></progress></article>
        <article><small>Weekly budget</small><h1>$20.40 of $30</h1><progress value="20.4" max="30"></progress></article>
    </div>
    <h2>Recent runs</h2>
    <table>
        <thead><tr><th>Routine</th><th>Agent</th><th>Status</th><th>Duration</th></tr></thead>
        <tbody>
            <tr><td>Build check</td><td>Anvil</td><td>Complete</td><td>18.4 s</td></tr>
            <tr><td>Search index</td><td>Quarry</td><td>Complete</td><td>2.1 s</td></tr>
            <tr><td>Release notes</td><td>Loom</td><td>In review</td><td>4.8 s</td></tr>
        </tbody>
    </table>
    <div class="row">
        <input name="note" placeholder="Add a note to the weekly report…" />
        <input type="checkbox" name="details" checked aria-label="Include details" />
        <button class="primary" data-action="preview">Preview report</button>
    </div>
</main>"#
}

/// Helper to render a live native chart directly alongside an HTML frame when present.
pub fn embedded_chart_preview<'a>(spec: &'a ChartSpec, p: SkinPalette) -> Element<'a, HtmlEvent> {
    chart_widget(spec, p, 220.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_html_strips_scripts_and_extracts_table_and_controls() {
        let html = r#"<div><h1>Title</h1><script>alert(1)</script><button data-action="go">Go</button><table><tr><th>A</th></tr><tr><td>1</td></tr></table></div>"#;
        let dom = parse_html(html);
        assert_eq!(dom.len(), 1);
        let text_all = inner_text(&dom);
        assert!(text_all.contains("Title"));
        assert!(text_all.contains("Go"));
        assert!(!text_all.contains("alert"));
    }
}
