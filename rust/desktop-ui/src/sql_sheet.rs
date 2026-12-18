//! Pure-Rust Native Data Sheet & SQL Editor Widget (`F29`, `iced 0.14`, zero WebView/JS).
//!
//! Features:
//! - Table list sidebar + column schema preview
//! - Sortable, filterable, paginated native data grid
//! - Multi-line `iced::widget::text_editor` SQL editor with local query evaluation (`SELECT`,
//!   `WHERE`, `ORDER BY`, `LIMIT`, `COUNT(*)`) and quick query templates
//! - One-click **Plot as Native Chart** feeding result columns directly into `crate::charts`

use iced::widget::{
    Column, Row, button, column, container, pick_list, row, scrollable, space, text, text_editor,
    text_input,
};
use iced::{Alignment, Background, Border, Element, Fill, Font, Length};

use crate::charts::{ChartKind, ChartSeries, ChartSpec, chart_widget};
use crate::theme::SkinPalette;

#[derive(Debug, Clone)]
pub struct DataTable {
    pub name: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

#[derive(Debug, Clone)]
pub enum SqlEvent {
    SelectTable(usize),
    FilterChanged(String),
    SortColumn(usize),
    PagePrev,
    PageNext,
    EditorAction(text_editor::Action),
    RunQuery,
    ApplyPreset(&'static str),
    ToggleChart,
    ChartKindSelected(ChartKind),
    ReloadFromServer,
}

pub struct SqlSheetState {
    pub tables: Vec<DataTable>,
    pub selected_table: usize,
    pub filter: String,
    pub sort_col: Option<(usize, bool)>,
    pub page: usize,
    pub page_size: usize,
    pub editor: text_editor::Content,
    pub query_result: Option<Result<DataTable, String>>,
    pub show_chart: bool,
    pub chart_kind: ChartKind,
    pub chart_cache: Option<ChartSpec>,
    pub status: String,
}

impl Default for SqlSheetState {
    fn default() -> Self {
        let tables = sample_tables();
        let initial_sql = "SELECT day, turns\nFROM bot_metrics\nLIMIT 7;";
        let mut s = Self {
            tables,
            selected_table: 0,
            filter: String::new(),
            sort_col: None,
            page: 0,
            page_size: 12,
            editor: text_editor::Content::with_text(initial_sql),
            query_result: None,
            show_chart: true,
            chart_kind: ChartKind::Bar,
            chart_cache: None,
            status: "Ready".into(),
        };
        s.run_current_query();
        s
    }
}

impl SqlSheetState {
    pub fn load_tables(&mut self, tables: Vec<DataTable>, note: String) {
        if !tables.is_empty() {
            self.tables = tables;
            self.selected_table = 0;
            self.page = 0;
            self.sort_col = None;
            self.query_result = None;
        }
        self.status = note;
        self.rebuild_chart();
    }

    pub fn update(&mut self, event: SqlEvent) {
        match event {
            SqlEvent::SelectTable(idx) => {
                if idx < self.tables.len() {
                    self.selected_table = idx;
                    self.page = 0;
                    self.sort_col = None;
                    self.query_result = None;
                    let name = self.tables[idx].name.clone();
                    self.editor =
                        text_editor::Content::with_text(&format!("SELECT * FROM {name} LIMIT 50;"));
                    self.status = format!("Viewing table `{name}`");
                    self.rebuild_chart();
                }
            }
            SqlEvent::FilterChanged(q) => {
                self.filter = q;
                self.page = 0;
            }
            SqlEvent::SortColumn(col) => {
                self.sort_col = match self.sort_col {
                    Some((c, asc)) if c == col => Some((col, !asc)),
                    _ => Some((col, true)),
                };
            }
            SqlEvent::PagePrev => {
                self.page = self.page.saturating_sub(1);
            }
            SqlEvent::PageNext => {
                self.page += 1;
            }
            SqlEvent::EditorAction(action) => {
                self.editor.perform(action);
            }
            SqlEvent::ApplyPreset(sql) => {
                self.editor = text_editor::Content::with_text(sql);
                self.run_current_query();
            }
            SqlEvent::RunQuery => {
                self.run_current_query();
            }
            SqlEvent::ToggleChart => {
                self.show_chart = !self.show_chart;
                self.rebuild_chart();
            }
            SqlEvent::ChartKindSelected(kind) => {
                self.chart_kind = kind;
                self.rebuild_chart();
            }
            SqlEvent::ReloadFromServer => {
                self.status = "Reloading bot data sheet from server...".into();
            }
        }
    }

    fn run_current_query(&mut self) {
        let sql = self.editor.text();
        let res = execute_local_sql(&sql, &self.tables);
        match &res {
            Ok(tbl) => {
                self.status = format!("{} rows  ·  {} columns", tbl.rows.len(), tbl.columns.len());
                self.page = 0;
                self.sort_col = None;
            }
            Err(err) => {
                self.status = format!("SQL error: {err}");
            }
        }
        self.query_result = Some(res);
        self.rebuild_chart();
    }

    fn active_table(&self) -> Option<&DataTable> {
        if let Some(Ok(tbl)) = &self.query_result {
            return Some(tbl);
        }
        self.tables.get(self.selected_table)
    }

    fn rebuild_chart(&mut self) {
        let Some(tbl) = self.active_table() else {
            self.chart_cache = None;
            return;
        };
        let labels: Vec<String> = tbl
            .rows
            .iter()
            .take(24)
            .enumerate()
            .map(|(i, r)| {
                r.first()
                    .cloned()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("#{}", i + 1))
            })
            .collect();
        let mut series = Vec::new();
        for (c_idx, col_name) in tbl.columns.iter().enumerate().skip(1) {
            let mut parsed = Vec::with_capacity(labels.len());
            let mut numeric_hits = 0usize;
            for r in tbl.rows.iter().take(24) {
                let raw = r.get(c_idx).map(String::as_str).unwrap_or("");
                let cleaned = raw.trim().trim_start_matches('$').replace(',', "");
                if let Ok(v) = cleaned.parse::<f64>() {
                    parsed.push(v);
                    numeric_hits += 1;
                } else {
                    parsed.push(0.0);
                }
            }
            if numeric_hits > 0 {
                series.push(ChartSeries {
                    name: col_name.clone(),
                    values: parsed,
                });
            }
            if series.len() >= 4 {
                break;
            }
        }
        if series.is_empty() {
            self.chart_cache = None;
            return;
        }
        self.chart_cache = Some(ChartSpec {
            title: if series.len() == 1 {
                let mut name = series[0].name.clone();
                if let Some(initial) = name.get_mut(..1) {
                    initial.make_ascii_uppercase();
                }
                format!("{name} by {}", tbl.columns[0])
            } else {
                tbl.name.trim_start_matches("query:").to_owned()
            },
            kind: self.chart_kind,
            labels,
            series,
            unit: String::new(),
            highlight: None,
        });
    }

    pub fn view(&self, p: SkinPalette) -> Element<'_, SqlEvent> {
        // Left table list
        let mut table_nav = Column::new().spacing(14);
        table_nav = table_nav.push(
            row![
                text("Tables")
                    .size(15)
                    .font(crate::SEMIBOLD)
                    .color(p.ink)
                    .width(Fill),
                button(text("Reload").size(12))
                    .style(p.subtle_button_style())
                    .on_press(SqlEvent::ReloadFromServer),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        );
        for (idx, tbl) in self.tables.iter().enumerate() {
            let active = idx == self.selected_table;
            table_nav = table_nav.push(
                button(
                    column![
                        text(&tbl.name)
                            .size(13)
                            .color(if active { p.ink } else { p.muted }),
                        text(format!(
                            "{} rows · {} cols",
                            tbl.rows.len(),
                            tbl.columns.len()
                        ))
                        .size(11)
                        .color(p.tertiary),
                    ]
                    .spacing(5),
                )
                .width(Fill)
                .padding([11, 10])
                .style(p.nav_button_style(active))
                .on_press(SqlEvent::SelectTable(idx)),
            );
        }

        let left_pane = container(scrollable(table_nav).height(Fill))
            .width(Length::Fixed(202.0))
            .height(Fill)
            .padding(14)
            .style(p.card_style());

        // Top SQL editor bar
        let sql_toolbar = row![
            button(text("Run query").size(13).font(crate::SEMIBOLD))
                .padding([8, 16])
                .style(p.primary_button_style())
                .on_press(SqlEvent::RunQuery),
            button(text("All rows").size(11.5))
                .style(p.subtle_button_style())
                .on_press(SqlEvent::ApplyPreset("SELECT * FROM bot_metrics LIMIT 50;")),
            button(text("COUNT(*)").size(11.5))
                .style(p.subtle_button_style())
                .on_press(SqlEvent::ApplyPreset("SELECT COUNT(*) FROM bot_metrics;")),
            button(
                text(if self.show_chart {
                    "Hide chart"
                } else {
                    "Show chart"
                })
                .size(12)
            )
            .style(p.subtle_button_style())
            .on_press(SqlEvent::ToggleChart),
            pick_list(
                &ChartKind::ALL[..],
                Some(self.chart_kind),
                SqlEvent::ChartKindSelected
            )
            .text_size(12)
            .style(p.pick_list_style()),
            space().width(Fill),
            text(&self.status).size(12).color(p.muted),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let editor_box = text_editor(&self.editor)
            .style(p.editor_style())
            .padding(14)
            .font(Font::MONOSPACE)
            .size(13)
            .height(Length::Fixed(84.0))
            .on_action(SqlEvent::EditorAction);

        // Grid view
        let grid_el: Element<'_, SqlEvent> = match &self.query_result {
            Some(Err(err)) => container(text(format!("SQL Error: {err}")).size(13).color(p.danger))
                .padding(12)
                .width(Fill)
                .style(p.card_style())
                .into(),
            _ => self.render_grid(p),
        };

        let mut right_col = column![sql_toolbar, editor_box].spacing(14).width(Fill);
        if self.show_chart
            && let Some(spec) = &self.chart_cache
        {
            right_col = right_col.push(chart_widget(spec, p, 210.0));
        }
        right_col = right_col.push(grid_el);

        row![left_pane, container(right_col).width(Fill).height(Fill)]
            .spacing(18)
            .height(Fill)
            .into()
    }

    fn render_grid(&self, p: SkinPalette) -> Element<'_, SqlEvent> {
        let Some(tbl) = self.active_table() else {
            return container(text("No table selected.").size(13).color(p.muted))
                .padding(14)
                .width(Fill)
                .style(p.card_style())
                .into();
        };
        let needle = self.filter.trim().to_ascii_lowercase();
        let mut filtered: Vec<&Vec<String>> = tbl
            .rows
            .iter()
            .filter(|r| {
                needle.is_empty()
                    || r.iter()
                        .any(|cell| cell.to_ascii_lowercase().contains(&needle))
            })
            .collect();
        if let Some((col_idx, asc)) = self.sort_col {
            filtered.sort_by(|a, b| {
                let sa = a.get(col_idx).map(String::as_str).unwrap_or("");
                let sb = b.get(col_idx).map(String::as_str).unwrap_or("");
                let ord = match (
                    sa.trim_start_matches('$').parse::<f64>(),
                    sb.trim_start_matches('$').parse::<f64>(),
                ) {
                    (Ok(na), Ok(nb)) => na.total_cmp(&nb),
                    _ => sa.cmp(sb),
                };
                if asc { ord } else { ord.reverse() }
            });
        }
        let total = filtered.len();
        let max_page = total.saturating_sub(1) / self.page_size.max(1);
        let page = self.page.min(max_page);
        let start = page * self.page_size;
        let end = (start + self.page_size).min(total);

        let controls = row![
            text_input("Filter rows…", &self.filter)
                .on_input(SqlEvent::FilterChanged)
                .size(12.5)
                .padding([6, 10])
                .style(p.input_style())
                .width(Length::Fixed(220.0)),
            space().width(Fill),
            text(format!(
                "{}–{} of {}   ·   Page {} of {}",
                if total == 0 { 0 } else { start + 1 },
                end,
                total,
                page + 1,
                max_page + 1
            ))
            .size(11.5)
            .color(p.muted),
            button(text("Previous").size(11.5))
                .style(p.subtle_button_style())
                .on_press_maybe((page > 0).then_some(SqlEvent::PagePrev)),
            button(text("Next").size(11.5))
                .style(p.subtle_button_style())
                .on_press_maybe((page < max_page).then_some(SqlEvent::PageNext)),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let mut hdr = Row::new().spacing(4).width(Fill);
        for (c_idx, col) in tbl.columns.iter().enumerate() {
            let arrow = match self.sort_col {
                Some((c, true)) if c == c_idx => " ▲",
                Some((c, false)) if c == c_idx => " ▼",
                _ => "",
            };
            hdr = hdr.push(
                button(text(format!("{col}{arrow}")).size(12).color(p.accent_text))
                    .width(Length::FillPortion(1))
                    .padding([6, 10])
                    .style(p.nav_button_style(false))
                    .on_press(SqlEvent::SortColumn(c_idx)),
            );
        }

        let mut body = Column::new().spacing(2).width(Fill);
        for (r_idx, r) in filtered[start..end].iter().enumerate() {
            let mut row_w = Row::new().spacing(4).width(Fill);
            for c_idx in 0..tbl.columns.len() {
                let cell = r.get(c_idx).map(String::as_str).unwrap_or("");
                row_w = row_w.push(
                    container(text(cell).size(13).color(p.ink))
                        .width(Length::FillPortion(1))
                        .padding([5, 8]),
                );
            }
            let bg = if r_idx % 2 == 0 { p.card } else { p.inset };
            body = body.push(
                container(row_w)
                    .width(Fill)
                    .style(move |_| container::Style {
                        background: Some(Background::Color(bg)),
                        border: Border {
                            color: p.border,
                            width: 0.0,
                            radius: 3.0.into(),
                        },
                        ..Default::default()
                    }),
            );
        }

        container(
            column![
                controls,
                container(hdr).width(Fill).style(move |_| container::Style {
                    background: Some(Background::Color(p.raised)),
                    border: Border {
                        color: p.border,
                        width: 0.0,
                        radius: 4.0.into(),
                    },
                    ..Default::default()
                }),
                scrollable(body).height(Fill),
            ]
            .spacing(8)
            .height(Fill),
        )
        .padding(10)
        .width(Fill)
        .height(Fill)
        .style(p.card_style())
        .into()
    }
}

/// Pure-Rust local SQL evaluator supporting `SHOW TABLES`, `SELECT ... FROM ... [WHERE ...] [ORDER BY ...] [LIMIT n]`, `COUNT(*)`.
pub fn execute_local_sql(sql: &str, tables: &[DataTable]) -> Result<DataTable, String> {
    let normalized = sql
        .trim()
        .trim_end_matches(';')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let clean = normalized.as_str();
    if clean.is_empty() {
        return Err("Empty SQL query".into());
    }
    let upper = clean.to_ascii_uppercase();
    if upper == "SHOW TABLES" {
        return Ok(DataTable {
            name: "SHOW TABLES".into(),
            columns: vec!["table_name".into(), "rows".into(), "columns".into()],
            rows: tables
                .iter()
                .map(|t| {
                    vec![
                        t.name.clone(),
                        t.rows.len().to_string(),
                        t.columns.len().to_string(),
                    ]
                })
                .collect(),
        });
    }
    if !upper.starts_with("SELECT ") {
        return Err("Only SELECT and SHOW TABLES are supported in the local sheet preview".into());
    }
    let from_pos = upper
        .find(" FROM ")
        .ok_or_else(|| "Missing FROM clause".to_owned())?;
    let select_part = clean[7..from_pos].trim();
    let after_from = clean[from_pos + 6..].trim();
    let after_from_upper = after_from.to_ascii_uppercase();

    let where_pos = after_from_upper.find(" WHERE ");
    let order_pos = after_from_upper.find(" ORDER BY ");
    let limit_pos = after_from_upper.find(" LIMIT ");

    let table_end = [where_pos, order_pos, limit_pos]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(after_from.len());
    let table_name = after_from[..table_end].trim().trim_matches('"');
    let source = tables
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case(table_name))
        .ok_or_else(|| format!("No such table: `{table_name}`"))?;

    let mut rows: Vec<Vec<String>> = source.rows.clone();

    // WHERE col op val
    if let Some(wp) = where_pos {
        let w_end = [order_pos, limit_pos]
            .into_iter()
            .flatten()
            .filter(|&p| p > wp)
            .min()
            .unwrap_or(after_from.len());
        let clause = after_from[wp + 7..w_end].trim();
        if let Some((col, op, val)) = parse_where(clause)
            && let Some(c_idx) = source
                .columns
                .iter()
                .position(|c| c.eq_ignore_ascii_case(col))
        {
            let target = val.trim().trim_matches('\'').trim_matches('"');
            rows.retain(|r| {
                let cell = r.get(c_idx).map(String::as_str).unwrap_or("");
                match op {
                    "=" => cell.eq_ignore_ascii_case(target),
                    "!=" => !cell.eq_ignore_ascii_case(target),
                    ">" | ">=" | "<" | "<=" => {
                        let a = cell.trim_start_matches('$').parse::<f64>().ok();
                        let b = target.trim_start_matches('$').parse::<f64>().ok();
                        match (a, b) {
                            (Some(x), Some(y)) => match op {
                                ">" => x > y,
                                ">=" => x >= y,
                                "<" => x < y,
                                _ => x <= y,
                            },
                            _ => false,
                        }
                    }
                    "LIKE" => cell
                        .to_ascii_lowercase()
                        .contains(&target.replace('%', "").to_ascii_lowercase()),
                    _ => true,
                }
            });
        }
    }

    // ORDER BY col [ASC|DESC]
    if let Some(op) = order_pos {
        let o_end = limit_pos.filter(|&p| p > op).unwrap_or(after_from.len());
        let parts: Vec<&str> = after_from[op + 10..o_end].split_whitespace().collect();
        if let Some(col_name) = parts.first()
            && let Some(c_idx) = source
                .columns
                .iter()
                .position(|c| c.eq_ignore_ascii_case(col_name))
        {
            let desc = parts
                .get(1)
                .is_some_and(|dir| dir.eq_ignore_ascii_case("DESC"));
            rows.sort_by(|a, b| {
                let sa = a.get(c_idx).map(String::as_str).unwrap_or("");
                let sb = b.get(c_idx).map(String::as_str).unwrap_or("");
                let ord = match (
                    sa.trim_start_matches('$').parse::<f64>(),
                    sb.trim_start_matches('$').parse::<f64>(),
                ) {
                    (Ok(x), Ok(y)) => x.total_cmp(&y),
                    _ => sa.cmp(sb),
                };
                if desc { ord.reverse() } else { ord }
            });
        }
    }

    // COUNT(*)
    if select_part.eq_ignore_ascii_case("COUNT(*)") {
        return Ok(DataTable {
            name: format!("count({table_name})"),
            columns: vec!["count".into()],
            rows: vec![vec![rows.len().to_string()]],
        });
    }

    // LIMIT n
    if let Some(lp) = limit_pos {
        let n_str = after_from[lp + 7..].trim();
        if let Ok(limit) = n_str.parse::<usize>() {
            rows.truncate(limit);
        }
    }

    // Projection
    if select_part == "*" {
        return Ok(DataTable {
            name: format!("query:{table_name}"),
            columns: source.columns.clone(),
            rows,
        });
    }
    let req_cols: Vec<&str> = select_part.split(',').map(str::trim).collect();
    let mut col_indices = Vec::new();
    let mut out_cols = Vec::new();
    for rc in req_cols {
        let idx = source
            .columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(rc))
            .ok_or_else(|| format!("Unknown column `{rc}` in `{table_name}`"))?;
        col_indices.push(idx);
        out_cols.push(source.columns[idx].clone());
    }
    let out_rows = rows
        .into_iter()
        .map(|r| {
            col_indices
                .iter()
                .map(|&i| r.get(i).cloned().unwrap_or_default())
                .collect()
        })
        .collect();
    Ok(DataTable {
        name: format!("query:{table_name}"),
        columns: out_cols,
        rows: out_rows,
    })
}

fn parse_where(clause: &str) -> Option<(&str, &str, &str)> {
    for op in ["!=", ">=", "<=", "=", ">", "<"] {
        if let Some((l, r)) = clause.split_once(op) {
            return Some((l.trim(), op, r.trim()));
        }
    }
    let upper = clause.to_ascii_uppercase();
    if let Some(pos) = upper.find(" LIKE ") {
        return Some((clause[..pos].trim(), "LIKE", clause[pos + 6..].trim()));
    }
    None
}

fn sample_tables() -> Vec<DataTable> {
    vec![
        DataTable {
            name: "bot_metrics".into(),
            columns: vec![
                "day".into(),
                "turns".into(),
                "cost_usd".into(),
                "latency_ms".into(),
                "errors".into(),
            ],
            rows: vec![
                vec![
                    "Mon".into(),
                    "42".into(),
                    "1.85".into(),
                    "1120".into(),
                    "0".into(),
                ],
                vec![
                    "Tue".into(),
                    "58".into(),
                    "2.64".into(),
                    "980".into(),
                    "1".into(),
                ],
                vec![
                    "Wed".into(),
                    "51".into(),
                    "2.19".into(),
                    "1045".into(),
                    "0".into(),
                ],
                vec![
                    "Thu".into(),
                    "76".into(),
                    "3.92".into(),
                    "1290".into(),
                    "0".into(),
                ],
                vec![
                    "Fri".into(),
                    "64".into(),
                    "3.15".into(),
                    "1010".into(),
                    "0".into(),
                ],
                vec![
                    "Sat".into(),
                    "29".into(),
                    "1.22".into(),
                    "890".into(),
                    "0".into(),
                ],
                vec![
                    "Sun".into(),
                    "37".into(),
                    "1.58".into(),
                    "940".into(),
                    "0".into(),
                ],
            ],
        },
        DataTable {
            name: "routines_log".into(),
            columns: vec![
                "routine".into(),
                "bot".into(),
                "runs".into(),
                "avg_sec".into(),
                "status".into(),
            ],
            rows: vec![
                vec![
                    "Morning Brief".into(),
                    "Drift".into(),
                    "14".into(),
                    "2.3".into(),
                    "ok".into(),
                ],
                vec![
                    "PR Watch".into(),
                    "Anvil".into(),
                    "28".into(),
                    "4.1".into(),
                    "ok".into(),
                ],
                vec![
                    "Nightly Backup".into(),
                    "Quarry".into(),
                    "7".into(),
                    "1.2".into(),
                    "ok".into(),
                ],
            ],
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executes_select_where_order_limit_and_count() {
        let tables = sample_tables();
        let res = execute_local_sql(
            "SELECT day, turns FROM bot_metrics WHERE turns >= 50 ORDER BY turns DESC LIMIT 2;",
            &tables,
        )
        .expect("query ok");
        assert_eq!(res.columns, vec!["day", "turns"]);
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.rows[0][0], "Thu");

        let cnt =
            execute_local_sql("SELECT COUNT(*) FROM bot_metrics;", &tables).expect("count ok");
        assert_eq!(cnt.rows[0][0], "7");
    }
}
