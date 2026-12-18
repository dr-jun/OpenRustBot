//! Pure-Rust Native Markdown Renderer for OpenMausBot chat messages (zero WebView/HTML).
//!
//! Renders headings, fenced code blocks (plus embedded ` ```chart ` native GPU charts),
//! blockquotes, bullet/numbered lists, horizontal rules, markdown tables, and inline spans.

use iced::widget::{Column, Row, column, container, rich_text, rule, span, text};
use iced::{Background, Border, Element, Fill, Font, Length};

use crate::charts::{ChartSpec, chart_widget};
use crate::theme::SkinPalette;

#[derive(Debug, Clone)]
pub enum MdBlock {
    Heading {
        level: u8,
        text: String,
    },
    Paragraph(String),
    Code {
        lang: String,
        body: String,
    },
    Chart(ChartSpec),
    Quote(String),
    List {
        ordered: bool,
        items: Vec<String>,
    },
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    Rule,
}

pub fn parse_markdown(input: &str) -> Vec<MdBlock> {
    let mut blocks = Vec::new();
    let lines: Vec<&str> = input.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        // Fenced code or chart block
        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            let lang = fence_rest.trim().to_owned();
            i += 1;
            let mut body_lines = Vec::new();
            while i < lines.len() && !lines[i].trim().starts_with("```") {
                body_lines.push(lines[i]);
                i += 1;
            }
            if i < lines.len() {
                i += 1;
            }
            let body = body_lines.join("\n");
            if lang.eq_ignore_ascii_case("chart")
                && let Some(spec) = ChartSpec::from_json_str(&body)
            {
                blocks.push(MdBlock::Chart(spec));
            } else {
                blocks.push(MdBlock::Code { lang, body });
            }
            continue;
        }
        // Horizontal rule
        if trimmed == "---" || trimmed == "***" || trimmed == "___" {
            blocks.push(MdBlock::Rule);
            i += 1;
            continue;
        }
        // Heading
        if let Some(rest) = trimmed.strip_prefix("### ") {
            blocks.push(MdBlock::Heading {
                level: 3,
                text: rest.trim().to_owned(),
            });
            i += 1;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("## ") {
            blocks.push(MdBlock::Heading {
                level: 2,
                text: rest.trim().to_owned(),
            });
            i += 1;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("# ") {
            blocks.push(MdBlock::Heading {
                level: 1,
                text: rest.trim().to_owned(),
            });
            i += 1;
            continue;
        }
        // Blockquote
        if trimmed.starts_with("> ") {
            let mut q = Vec::new();
            while i < lines.len() {
                if let Some(rest) = lines[i].trim().strip_prefix("> ") {
                    q.push(rest);
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(MdBlock::Quote(q.join("\n")));
            continue;
        }
        // Markdown table
        if trimmed.contains('|') && i + 1 < lines.len() && is_table_separator(lines[i + 1].trim()) {
            let headers = split_table_row(trimmed);
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() && lines[i].trim().contains('|') {
                rows.push(split_table_row(lines[i].trim()));
                i += 1;
            }
            blocks.push(MdBlock::Table { headers, rows });
            continue;
        }
        // Unordered list
        if trimmed.starts_with("- ") || trimmed.starts_with("* ") {
            let mut items = Vec::new();
            while i < lines.len() {
                let t = lines[i].trim();
                if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
                    items.push(rest.to_owned());
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(MdBlock::List {
                ordered: false,
                items,
            });
            continue;
        }
        // Ordered list
        if parse_ordered_prefix(trimmed).is_some() {
            let mut items = Vec::new();
            while i < lines.len() {
                if let Some(rest) = parse_ordered_prefix(lines[i].trim()) {
                    items.push(rest.to_owned());
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(MdBlock::List {
                ordered: true,
                items,
            });
            continue;
        }
        // Paragraph
        let mut para = vec![line];
        i += 1;
        while i < lines.len() {
            let t = lines[i].trim();
            if t.is_empty()
                || t.starts_with("```")
                || t.starts_with('#')
                || t.starts_with("> ")
                || t.starts_with("- ")
                || t.starts_with("* ")
                || t == "---"
                || parse_ordered_prefix(t).is_some()
            {
                break;
            }
            para.push(lines[i]);
            i += 1;
        }
        blocks.push(MdBlock::Paragraph(para.join("\n")));
    }
    blocks
}

fn parse_ordered_prefix(s: &str) -> Option<&str> {
    let dot = s.find(". ")?;
    (dot > 0 && dot <= 4 && s[..dot].bytes().all(|b| b.is_ascii_digit())).then(|| &s[dot + 2..])
}

fn is_table_separator(s: &str) -> bool {
    let stripped = s.trim_matches('|').trim();
    !stripped.is_empty()
        && stripped.chars().all(|c| matches!(c, '-' | ':' | '|' | ' '))
        && stripped.contains('-')
}

fn split_table_row(s: &str) -> Vec<String> {
    s.trim_matches('|')
        .split('|')
        .map(|cell| cell.trim().to_owned())
        .collect()
}

/// Renders parsed markdown blocks cleanly into `iced`.
pub fn view_markdown<'a, Message: 'a>(
    blocks: &'a [MdBlock],
    p: SkinPalette,
    ink_override: Option<iced::Color>,
) -> Element<'a, Message> {
    let ink = ink_override.unwrap_or(p.ink);
    let is_inverted = ink_override.is_some();
    let needs_fill = blocks.iter().any(|b| {
        matches!(
            b,
            MdBlock::Chart(_) | MdBlock::Code { .. } | MdBlock::Table { .. } | MdBlock::Rule
        )
    });
    let mut col = Column::new()
        .spacing(10)
        .width(if needs_fill { Fill } else { Length::Shrink });
    for block in blocks {
        match block {
            MdBlock::Heading { level, text: t } => {
                let sz = match level {
                    1 => 19.0,
                    2 => 16.5,
                    _ => 15.0,
                };
                col = col.push(
                    text(t)
                        .size(sz)
                        .font(Font {
                            weight: iced::font::Weight::Semibold,
                            ..Font::DEFAULT
                        })
                        .color(ink),
                );
            }
            MdBlock::Paragraph(body) => {
                col = col.push(inline_rich_text(body, p, ink, is_inverted));
            }
            MdBlock::Code { lang, body } => {
                let header = if lang.is_empty() {
                    "code".to_owned()
                } else {
                    lang.clone()
                };
                col = col.push(
                    container(
                        column![
                            container(text(header).size(11).font(Font::MONOSPACE).color(p.muted))
                                .padding([5, 12])
                                .width(Fill)
                                .style(move |_| container::Style {
                                    background: Some(Background::Color(p.raised)),
                                    border: Border {
                                        color: p.border,
                                        width: 0.0,
                                        radius: 0.0.into(),
                                    },
                                    ..Default::default()
                                }),
                            container(
                                text(body)
                                    .size(12.5)
                                    .font(Font::MONOSPACE)
                                    .color(p.accent_text)
                            )
                            .padding([12, 14])
                            .width(Fill),
                        ]
                        .spacing(0),
                    )
                    .width(Fill)
                    .style(p.inset_style()),
                );
            }
            MdBlock::Chart(spec) => {
                col = col.push(chart_widget(spec, p, 204.0));
            }
            MdBlock::Quote(body) => {
                col = col.push(
                    container(text(body).size(13.5).color(p.muted))
                        .padding([6, 10])
                        .width(Fill)
                        .style(move |_| container::Style {
                            background: Some(Background::Color(p.inset)),
                            border: Border {
                                color: p.accent,
                                width: 2.0,
                                radius: p.radius_md.into(),
                            },
                            ..Default::default()
                        }),
                );
            }
            MdBlock::List { ordered, items } => {
                let mut list =
                    Column::new()
                        .spacing(5)
                        .width(if needs_fill { Fill } else { Length::Shrink });
                for (idx, item) in items.iter().enumerate() {
                    let checked = item
                        .strip_prefix("[x] ")
                        .or_else(|| item.strip_prefix("[X] "))
                        .filter(|_| !*ordered);
                    let marker = if checked.is_some() {
                        "✓".to_owned()
                    } else if *ordered {
                        format!("{}.", idx + 1)
                    } else {
                        "•".to_owned()
                    };
                    list = list.push(
                        Row::new()
                            .spacing(7)
                            .push(text(marker).size(14).color(if checked.is_some() {
                                p.success
                            } else {
                                p.muted
                            }))
                            .push(inline_rich_text(
                                checked.unwrap_or(item),
                                p,
                                ink,
                                is_inverted,
                            )),
                    );
                }
                col = col.push(list);
            }
            MdBlock::Table { headers, rows } => {
                let mut tbl = Column::new().spacing(2).width(Fill);
                let mut hdr = Row::new().spacing(6).width(Fill);
                for h in headers {
                    hdr = hdr.push(
                        container(text(h).size(12).color(p.accent_text))
                            .width(Length::FillPortion(1))
                            .padding([4, 6]),
                    );
                }
                tbl = tbl.push(container(hdr).width(Fill).style(move |_| container::Style {
                    background: Some(Background::Color(p.raised)),
                    ..Default::default()
                }));
                for (r_idx, r_cells) in rows.iter().enumerate() {
                    let mut r = Row::new().spacing(6).width(Fill);
                    for cell in r_cells {
                        r = r.push(
                            container(text(cell).size(12.5).color(ink))
                                .width(Length::FillPortion(1))
                                .padding([4, 6]),
                        );
                    }
                    let bg = if r_idx % 2 == 0 { p.card } else { p.inset };
                    tbl = tbl.push(container(r).width(Fill).style(move |_| container::Style {
                        background: Some(Background::Color(bg)),
                        ..Default::default()
                    }));
                }
                col = col.push(container(tbl).padding(4).width(Fill).style(p.inset_style()));
            }
            MdBlock::Rule => {
                col = col.push(rule::horizontal(1));
            }
        }
    }
    col.into()
}

fn inline_rich_text<'a, Message: 'a>(
    input: &'a str,
    p: SkinPalette,
    ink: iced::Color,
    is_inverted: bool,
) -> Element<'a, Message> {
    let mut spans: Vec<iced::advanced::text::Span<'a, ()>> = Vec::new();
    let mut rest = input;
    while !rest.is_empty() {
        let next_code = rest.find('`');
        let next_bold = rest.find("**");
        let next = match (next_code, next_bold) {
            (Some(a), Some(b)) => Some((a.min(b), a <= b)),
            (Some(a), None) => Some((a, true)),
            (None, Some(b)) => Some((b, false)),
            (None, None) => None,
        };
        let Some((idx, is_code)) = next else {
            spans.push(span(rest).color(ink));
            break;
        };
        if idx > 0 {
            spans.push(span(&rest[..idx]).color(ink));
        }
        if is_code {
            let after = &rest[idx + 1..];
            if let Some(end) = after.find('`') {
                let code_bg = if is_inverted {
                    iced::Color::from_rgba(0.0, 0.0, 0.0, 0.08)
                } else {
                    iced::Color { a: 0.095, ..p.ink }
                };
                spans.push(
                    span(format!(" {} ", &after[..end]))
                        .font(Font::MONOSPACE)
                        .size(13)
                        .color(if is_inverted { ink } else { p.accent_text })
                        .background(code_bg)
                        .border(iced::border::rounded(5))
                        .padding([0, 2]),
                );
                rest = &after[end + 1..];
            } else {
                spans.push(span(&rest[idx..]).color(ink));
                break;
            }
        } else {
            let after = &rest[idx + 2..];
            if let Some(end) = after.find("**") {
                spans.push(
                    span(&after[..end])
                        .font(Font {
                            weight: iced::font::Weight::Semibold,
                            ..Font::DEFAULT
                        })
                        .color(ink),
                );
                rest = &after[end + 2..];
            } else {
                spans.push(span(&rest[idx..]).color(ink));
                break;
            }
        }
    }
    if spans.is_empty() {
        text("").size(14).into()
    } else {
        rich_text(spans).size(14.5).line_height(1.42).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headings_tables_code_and_embedded_chart() {
        let md = "# Report\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n```chart\n{\"title\":\"Q1\",\"kind\":\"bar\",\"labels\":[\"Jan\"],\"series\":[{\"name\":\"Rev\",\"values\":[10]}]}\n```";
        let blocks = parse_markdown(md);
        assert!(matches!(blocks[0], MdBlock::Heading { level: 1, .. }));
        assert!(matches!(blocks[1], MdBlock::Table { .. }));
        assert!(matches!(blocks[2], MdBlock::Chart(_)));
    }
}
