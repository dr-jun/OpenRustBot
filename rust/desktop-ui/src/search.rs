use super::{client::BackendClient, theme::SkinPalette};
use iced::widget::{
    Column, button, column, container, rich_text, scrollable, span, text, text_input,
};
use iced::{Element, Fill, Task};
use serde::Deserialize;
use std::time::Duration;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hit {
    thread_id: String,
    message_id: String,
    name: String,
    from: Option<String>,
    task: Option<String>,
    snippet: String,
    match_start: usize,
    match_length: usize,
    on_active_path: bool,
}

impl Hit {
    fn parts(&self) -> (&str, &str, &str) {
        let boundary = |offset: usize| {
            let mut pos = 0;
            for (byte, ch) in self.snippet.char_indices() {
                if pos == offset {
                    return Some(byte);
                }
                pos += ch.len_utf16();
            }
            (pos == offset).then_some(self.snippet.len())
        };
        let end = self
            .match_start
            .checked_add(self.match_length)
            .and_then(boundary);
        match (boundary(self.match_start), end) {
            (Some(a), Some(b)) => (&self.snippet[..a], &self.snippet[a..b], &self.snippet[b..]),
            _ => (&self.snippet, "", ""),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ContextMessage {
    id: String,
    role: String,
    text: Option<String>,
    tool: Option<Tool>,
    kind: String,
}

#[derive(Debug, Clone, Deserialize)]
struct Tool {
    name: String,
}

#[derive(Debug, Clone)]
pub enum Event {
    Query(String),
    Due(u64),
    Found(u64, Result<Vec<Hit>, String>),
    Open(Hit),
    Loaded(u64, Result<Vec<ContextMessage>, String>),
    Back,
}

#[derive(Default)]
pub struct Search {
    query: String,
    generation: u64,
    hits: Option<Result<Vec<Hit>, String>>,
    preview: Option<Preview>,
    preview_generation: u64,
}

struct Preview {
    hit: Hit,
    context: Option<Result<Vec<ContextMessage>, String>>,
}

fn normalized(query: &str) -> &str {
    query.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'))
}

impl Search {
    pub fn active(&self) -> bool {
        normalized(&self.query).encode_utf16().count() >= 2
    }

    pub fn update(&mut self, event: Event, client: BackendClient) -> Task<Event> {
        match event {
            Event::Query(query) => {
                let changed = normalized(&self.query) != normalized(&query);
                self.query = query;
                if changed {
                    self.generation += 1;
                    self.hits = None;
                    self.preview = None;
                    if self.active() {
                        let generation = self.generation;
                        return Task::perform(
                            async { tokio::time::sleep(Duration::from_millis(250)).await },
                            move |_| Event::Due(generation),
                        );
                    }
                }
            }
            Event::Due(g) if g == self.generation && self.active() => {
                let query = normalized(&self.query).to_owned();
                return Task::perform(async move { client.search(&query).await }, move |r| {
                    Event::Found(g, r)
                });
            }
            Event::Found(g, result) if g == self.generation => self.hits = Some(result),
            Event::Open(hit) => {
                let thread = hit.thread_id.clone();
                let message = hit.message_id.clone();
                self.preview_generation += 1;
                let generation = self.preview_generation;
                self.preview = Some(Preview { hit, context: None });
                return Task::perform(
                    async move { client.context(&thread, &message).await },
                    move |r| Event::Loaded(generation, r),
                );
            }
            Event::Loaded(g, result)
                if g == self.preview_generation
                    && let Some(preview) = &mut self.preview =>
            {
                preview.context = Some(result.and_then(|rows| {
                    if rows.iter().any(|row| row.id == preview.hit.message_id) {
                        Ok(rows)
                    } else {
                        Err("Selected message not found.".into())
                    }
                }));
            }
            Event::Back => self.preview = None,
            _ => {}
        }
        Task::none()
    }

    pub fn input(&self, p: SkinPalette) -> Element<'_, Event> {
        text_input("Search messages", &self.query)
            .on_input(Event::Query)
            .size(13)
            .padding([2, 2])
            .style(p.borderless_input_style())
            .into()
    }

    pub fn results(&self, palette: SkinPalette) -> Element<'_, Event> {
        if let Some(preview) = &self.preview {
            let mut rows = Column::new().spacing(8);
            match &preview.context {
                None => rows = rows.push(text("Loading messages…")),
                Some(Err(err)) => rows = rows.push(text(err).color(palette.danger)),
                Some(Ok(context)) => {
                    for msg in context {
                        let body = msg
                            .text
                            .as_deref()
                            .or_else(|| msg.tool.as_ref().map(|t| t.name.as_str()))
                            .unwrap_or(&msg.kind);
                        let selected = msg.id == preview.hit.message_id;
                        let role = if selected {
                            format!("Match · {}", msg.role)
                        } else {
                            msg.role.clone()
                        };
                        rows = rows.push(column![
                            text(role).size(12).color(palette.accent_text),
                            text(body).size(13.5).color(palette.ink)
                        ]);
                    }
                }
            }
            return column![
                button(text("← Back").size(12))
                    .style(palette.ghost_button_style())
                    .on_press(Event::Back),
                text(&preview.hit.name).size(13).color(palette.muted),
                scrollable(rows).height(Fill)
            ]
            .spacing(8)
            .into();
        }
        let Some(result) = &self.hits else {
            return text("Searching…").size(12.5).color(palette.muted).into();
        };
        let hits = match result {
            Ok(hits) if hits.is_empty() => {
                return text("No matching messages.")
                    .size(12.5)
                    .color(palette.muted)
                    .into();
            }
            Ok(hits) => hits,
            Err(err) => return text(err).color(palette.danger).into(),
        };
        let mut rows = Column::new().spacing(6);
        for hit in hits {
            let (before, matched, after) = hit.parts();
            let mut header = hit.from.as_deref().unwrap_or(&hit.name).to_string();
            if let Some(task) = &hit.task {
                header.push_str(&format!(" · {task}"));
            }
            if !hit.on_active_path {
                header.push_str(" · Another branch");
            }
            let snippet = rich_text([
                span::<(), _>(before),
                span(matched).color(palette.accent),
                span(after),
            ])
            .size(13);
            rows = rows.push(
                button(column![text(header).size(12), snippet].spacing(5))
                    .padding(10)
                    .style(palette.nav_button_style(false))
                    .on_press(Event::Open(hit.clone()))
                    .width(Fill),
            );
        }
        let suffix = if hits.len() == 40 { "+" } else { "" };
        column![
            text(format!("Matches · {}{suffix}", hits.len())),
            scrollable(container(rows).width(Fill)).height(Fill)
        ]
        .spacing(6)
        .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hit(snippet: &str, start: usize, length: usize) -> Hit {
        serde_json::from_value(
            json!({"name":"Probe","threadId":"t","messageId":"m","snippet":snippet,
            "matchStart":start,"matchLength":length,"onActivePath":true}),
        )
        .unwrap()
    }

    #[test]
    fn highlights_utf16_positions_without_splitting_unicode() {
        assert_eq!(hit("🚇 서울역", 4, 2).parts(), ("🚇 서", "울역", ""));
        assert_eq!(hit("x🚇y", 1, 2).parts(), ("x", "🚇", "y"));
        assert_eq!(hit("x🚇y", 2, 1).parts(), ("x🚇y", "", ""));
        assert_eq!(hit("abc", usize::MAX, 1).parts(), ("abc", "", ""));
    }

    #[test]
    fn slice2_recorded_highlights() {
        let cases: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../tests/data/f04-highlights.json")).unwrap();
        assert_eq!(cases.len(), 3);
        for case in cases {
            let recorded = &case["observed"]["hits"][0];
            let h = hit(
                recorded["snippet"].as_str().unwrap(),
                recorded["matchStart"].as_u64().unwrap() as usize,
                recorded["matchLength"].as_u64().unwrap() as usize,
            );
            assert_eq!(
                h.parts().1,
                recorded["highlight"].as_str().unwrap(),
                "{}",
                case["id"]
            );
        }
    }

    #[test]
    fn trimmed_query_and_late_results_follow_current_input() {
        let mut search = Search::default();
        let client = BackendClient::new("http://127.0.0.1:1");
        let _ = search.update(Event::Query("  서 ".into()), client.clone());
        assert!(!search.active());
        let _ = search.update(Event::Query("🚇".into()), client.clone());
        assert!(search.active());
        let first = search.generation;
        let _ = search.update(Event::Query("🚇 ".into()), client.clone());
        assert_eq!(first, search.generation);
        let _ = search.update(Event::Query("\u{feff}울역\u{feff}".into()), client.clone());
        assert_eq!(normalized(&search.query), "울역");
        let _ = search.update(Event::Found(first, Err("obsolete".into())), client.clone());
        assert!(search.hits.is_none());
        let _ = search.update(Event::Found(search.generation, Ok(vec![])), client.clone());
        assert!(search.hits.as_ref().unwrap().as_ref().unwrap().is_empty());
        let _ = search.update(Event::Query("".into()), client);
        assert!(!search.active() && search.hits.is_none());
    }

    #[test]
    fn reopening_a_hit_ignores_old_context_and_rejects_missing_anchor() {
        let mut search = Search::default();
        let c = BackendClient::new("http://127.0.0.1:1");
        let item = hit("서울역", 1, 2);
        let _ = search.update(Event::Open(item.clone()), c.clone());
        let first = search.preview_generation;
        let _ = search.update(Event::Back, c.clone());
        let _ = search.update(Event::Open(item), c.clone());
        let _ = search.update(Event::Loaded(first, Err("obsolete".into())), c.clone());
        assert!(search.preview.as_ref().unwrap().context.is_none());
        let _ = search.update(Event::Loaded(search.preview_generation, Ok(vec![])), c);
        assert!(search.preview.unwrap().context.unwrap().is_err());
    }

    #[tokio::test]
    #[ignore = "run verify.mjs against the pinned isolated fixture"]
    async fn pinned_original_search_and_context() {
        let c = BackendClient::new(std::env::var("OMB_SEARCH_FIXTURE").unwrap());
        for (q, expected) in [
            ("울역", "울역"),
            ("🚇", "🚇"),
            ("京都", "京都"),
            ("école 10%_\\", "ÉCOLE 10%_\\"),
        ] {
            let hits = c.search(q).await.unwrap();
            let h = hits
                .iter()
                .find(|h| h.snippet.contains("NativeSearchProbe"))
                .expect(q);
            assert_eq!(h.parts().1, expected);
            let rows = c.context(&h.thread_id, &h.message_id).await.unwrap();
            assert!(rows.iter().any(|r| {
                r.id == h.message_id
                    && r.text
                        .as_deref()
                        .is_some_and(|s| s.contains("NativeSearchProbe"))
            }));
            assert!(c.context(&h.thread_id, "gone").await.is_err());
        }
        assert!(
            c.search("no_result_native_150332")
                .await
                .unwrap()
                .is_empty()
        );
    }
}
