//! OpenRustBot 100% Pure Rust Native Desktop GUI (`ADR-001`, `iced 0.14`).
//!
//! Zero Electron, zero Node.js, zero WebView, zero JavaScript.
//! Renders natively on macOS Metal (`wgpu` with `tiny-skia` fallback) and `cosmic-text`
//! HarfBuzz CJK/Korean shaping, connecting directly to the Rust Axum server over loopback
//! HTTP + continuous SSE (`GET /api/events`) while calling Wave-0 domain crates in-process.
//!
//! Covers OpenMausBot v0.1.177 (`05_ui/screens.json` S01–S34 & `11_ui/skin-tokens.json`):
//! - Chat & Multi-Thread Streaming (Markdown, tool chips, thinking, approval/question cards)
//! - Inbox & Notifications (`S09`, `S34`)
//! - Team Map & Bot Profile / SOUL.md / Approval Mode Editor (`S08`, `S11`, `S30`)
//! - Automations: Routines & Webhooks (`S10`)
//! - Data Sheet & SQL Editor + Native GPU Charts (`F29`)
//! - Live HTML / Interactive App Frame Renderer (`F17`, `F31`, `S12` — zero WebView)
//! - Remote / Local Computer & Browser Live Screen Viewer (`F18`, `F20`, `F21` — zero noVNC)
//! - Settings Suite: 13 Skins, Usage & Spend Charts, MCP Servers (`S04`–`S23`)
//! - Pairing Gate & Device Sessions (`S01`, `OM-01`) + Command Palette (`S29`)

#![forbid(unsafe_code)]

mod characters;
mod charts;
mod client;
mod html_frame;
mod markdown_view;
mod screen_viewer;
mod search;
mod sql_sheet;
mod theme;

use iced::widget::{space, tooltip};
use std::time::Duration;

const SEMIBOLD: Font = Font {
    weight: iced::font::Weight::Semibold,
    ..Font::DEFAULT
};

fn hairline<'a>(p: SkinPalette) -> Element<'a, Message> {
    container(space())
        .width(Fill)
        .height(1)
        .style(p.divider_style())
        .into()
}

fn heading<'a>(title: &'a str, subtitle: &'a str, p: SkinPalette) -> Element<'a, Message> {
    column![
        text(title).font(SEMIBOLD).size(26).color(p.ink),
        text(subtitle).size(14).color(p.muted)
    ]
    .spacing(6)
    .width(Fill)
    .into()
}
fn single_line(value: &str, limit: usize) -> String {
    let mut chars = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((idx, _)) = chars.char_indices().nth(limit) {
        chars.truncate(idx);
        chars.push('…');
    }
    chars
}

use futures_util::StreamExt;
use iced::futures::SinkExt;
use iced::widget::{
    Column, Row, button, column, container, pick_list, row, scrollable, text, text_editor,
    text_input,
};
use iced::{
    Alignment, Background, Color, Element, Fill, Font, Length, Size, Subscription, Task, Theme,
};
use serde_json::Value;

use characters::{BotStyle, RailIconKind, rail_icon_widget};
use charts::{ChartKind, ChartSpec, chart_widget};
use client::{
    BackendClient, BotSummary, ChatMessage, EditionInfo, HealthInfo, McpServerSummary,
    NotificationItem, PublishedAppSummary, RoutineSummary, SessionSummary, UsageSummary,
    WebhookSummary, classify_pairing_input_local, effective_approval_mode_local,
};
use html_frame::{
    DomNode, HtmlEvent, HtmlFrameState, embedded_chart_preview, parse_html, sample_app_html,
    view_html_frame,
};
use markdown_view::{MdBlock, parse_markdown, view_markdown};
use screen_viewer::{ScreenEvent, ScreenViewerState};
use sql_sheet::{DataTable, SqlEvent, SqlSheetState};
use theme::{SkinId, SkinPalette};

impl std::fmt::Display for SkinId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavTab {
    Chat,
    Inbox,
    TeamMap,
    Automations,
    DataSql,
    AppsHtml,
    RemoteScreen,
    Settings,
    Pairing,
}

impl NavTab {
    const ALL: [NavTab; 9] = [
        NavTab::Chat,
        NavTab::Inbox,
        NavTab::TeamMap,
        NavTab::Automations,
        NavTab::DataSql,
        NavTab::AppsHtml,
        NavTab::RemoteScreen,
        NavTab::Settings,
        NavTab::Pairing,
    ];

    fn label(self) -> &'static str {
        match self {
            NavTab::Chat => "Chat",
            NavTab::Inbox => "Inbox",
            NavTab::TeamMap => "Team Map",
            NavTab::Automations => "Automations",
            NavTab::DataSql => "Data & SQL",
            NavTab::AppsHtml => "Apps & HTML",
            NavTab::RemoteScreen => "Remote Screen",
            NavTab::Settings => "Settings",
            NavTab::Pairing => "Pairing",
        }
    }

    fn icon(self) -> RailIconKind {
        match self {
            NavTab::Chat => RailIconKind::Chat,
            NavTab::Inbox => RailIconKind::Inbox,
            NavTab::TeamMap => RailIconKind::Team,
            NavTab::Automations => RailIconKind::Automations,
            NavTab::DataSql => RailIconKind::DataSql,
            NavTab::AppsHtml => RailIconKind::AppsHtml,
            NavTab::RemoteScreen => RailIconKind::RemoteScreen,
            NavTab::Settings => RailIconKind::Settings,
            NavTab::Pairing => RailIconKind::Pairing,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsSection {
    Appearance,
    Spending,
    McpServers,
    BotProfile,
}

impl SettingsSection {
    const ALL: [SettingsSection; 4] = [
        SettingsSection::Appearance,
        SettingsSection::Spending,
        SettingsSection::McpServers,
        SettingsSection::BotProfile,
    ];

    fn label(self) -> &'static str {
        match self {
            SettingsSection::Appearance => "Appearance",
            SettingsSection::Spending => "Usage & Spending",
            SettingsSection::McpServers => "MCP Servers",
            SettingsSection::BotProfile => "Bot Profile & SOUL",
        }
    }
}

#[derive(Debug, Clone)]
enum SseSignal {
    Connected,
    Frame(Value),
    Disconnected(String),
}

struct RenderedMessage {
    raw: ChatMessage,
    blocks: Vec<MdBlock>,
}

pub fn main() -> iced::Result {
    iced::application(DesktopApp::boot, DesktopApp::update, DesktopApp::view)
        .title(DesktopApp::title)
        .theme(DesktopApp::theme)
        .subscription(DesktopApp::subscription)
        .antialiasing(true)
        .window_size(Size::new(1380.0, 850.0))
        .run()
}

struct DesktopApp {
    client: BackendClient,
    active_tab: NavTab,
    settings_section: SettingsSection,
    command_palette_open: bool,
    command_query: String,
    search: search::Search,
    skin: SkinId,
    bot_style: BotStyle,
    health: Option<HealthInfo>,
    edition: Option<EditionInfo>,
    bots: Vec<BotSummary>,
    selected_bot_id: Option<String>,
    selected_thread_id: Option<String>,
    messages: Vec<RenderedMessage>,
    streaming_buffer: String,
    streaming_reasoning: String,
    card_answer_input: String,
    composer: String,
    new_bot_name: String,
    new_bot_title: String,
    new_bot_mode: String,
    profile_title_input: String,
    profile_mode_input: String,
    profile_soul_editor: text_editor::Content,
    pairing_input: String,
    pairing_feedback: String,
    created_pairing_code: Option<String>,
    stop_line_flag: Option<bool>,
    all_paused: bool,
    sse_status: String,
    status_note: String,
    send_counter: u64,
    // Secondary views data
    notifications: Vec<NotificationItem>,
    routines: Vec<RoutineSummary>,
    webhooks: Vec<WebhookSummary>,
    mcp_servers: Vec<McpServerSummary>,
    sessions: Vec<SessionSummary>,
    published_apps: Vec<PublishedAppSummary>,
    usage: Option<UsageSummary>,
    spend_chart: ChartSpec,
    // Rich Native Widgets
    sql_sheet: SqlSheetState,
    html_source: String,
    html_dom: Vec<DomNode>,
    html_state: HtmlFrameState,
    html_editor_open: bool,
    html_editor: text_editor::Content,
    screen_viewer: ScreenViewerState,
}

#[derive(Debug, Clone)]
enum Message {
    Search(search::Event),
    SelectTab(NavTab),
    SelectSettingsSection(SettingsSection),
    ToggleCommandPalette,
    CommandQueryChanged(String),
    BootstrapLoaded(Result<BootstrapPayload, String>),
    Sse(SseSignal),
    SkinSelected(SkinId),
    BotStyleSelected(BotStyle),
    SelectBot(String),
    SelectThread(String),
    CreateThreadPressed,
    ThreadCreated(Result<String, String>),
    NewBotNameChanged(String),
    NewBotTitleChanged(String),
    NewBotModeChanged(String),
    CreateBotPressed,
    BotCreated(Result<BotSummary, String>),
    ProfileTitleChanged(String),
    ProfileModeChanged(String),
    ProfileSoulAction(text_editor::Action),
    SaveBotProfilePressed,
    ProfileSaved(Result<(), String>),
    MessagesLoaded(Result<Vec<ChatMessage>, String>),
    ComposerChanged(String),
    SendPressed,
    SendCompleted(Result<(u16, String), String>),
    StopTurnPressed,
    StopTurnCompleted(Result<u16, String>),
    EmergencyStopAllPressed,
    EmergencyStopCompleted(Result<u64, String>),
    TogglePauseAllPressed,
    PauseAllCompleted(Result<bool, String>),
    #[allow(dead_code)]
    CardAnswerChanged(String),
    RespondCard {
        request_id: String,
        behavior: &'static str,
        always: bool,
    },
    RespondCardOption {
        request_id: String,
        choice: String,
    },
    RespondCompleted(Result<String, String>),
    StopLineChecked(Result<bool, String>),
    MarkAllNotificationsRead,
    NotificationsLoaded(Result<Vec<NotificationItem>, String>),
    PairingInputChanged(String),
    GeneratePairingPressed,
    PairingCodeGenerated(Result<String, String>),
    RefreshPressed,
    SpendChartKindSelected(ChartKind),
    // Rich widget events
    Sql(SqlEvent),
    BotSheetLoaded(Result<Vec<DataTable>, String>),
    Html(HtmlEvent),
    ToggleHtmlEditor,
    HtmlEditorAction(text_editor::Action),
    ApplyHtmlEditor,
    SelectPublishedApp(usize),
    Screen(ScreenEvent),
    ScreenPngLoaded(Result<Vec<u8>, String>),
}

#[derive(Debug, Clone)]
struct BootstrapPayload {
    health: HealthInfo,
    edition: EditionInfo,
    bots: Vec<BotSummary>,
    notifications: Vec<NotificationItem>,
    routines: Vec<RoutineSummary>,
    webhooks: Vec<WebhookSummary>,
    mcp_servers: Vec<McpServerSummary>,
    sessions: Vec<SessionSummary>,
    published_apps: Vec<PublishedAppSummary>,
    usage: UsageSummary,
}

impl DesktopApp {
    fn new_with_url(base_url: String) -> Self {
        let html_source = sample_app_html().to_owned();
        let html_dom = parse_html(&html_source);
        let html_editor = text_editor::Content::with_text(&html_source);
        Self {
            client: BackendClient::new(base_url),
            active_tab: NavTab::Chat,
            settings_section: SettingsSection::Appearance,
            command_palette_open: false,
            command_query: String::new(),
            search: search::Search::default(),
            skin: SkinId::Midnight,
            bot_style: BotStyle::Soft,
            health: None,
            edition: None,
            bots: Vec::new(),
            selected_bot_id: None,
            selected_thread_id: None,
            messages: Vec::new(),
            streaming_buffer: String::new(),
            streaming_reasoning: String::new(),
            card_answer_input: String::new(),
            composer: String::new(),
            new_bot_name: String::new(),
            new_bot_title: String::new(),
            new_bot_mode: "ask".into(),
            profile_title_input: String::new(),
            profile_mode_input: "ask".into(),
            profile_soul_editor: text_editor::Content::new(),
            pairing_input: String::new(),
            pairing_feedback: "12-char code (e.g. 7KQ2-M9XD-H4TP)".to_string(),
            created_pairing_code: None,
            stop_line_flag: None,
            all_paused: false,
            sse_status: "connecting SSE...".to_string(),
            status_note: "Connecting…".to_string(),
            send_counter: 0,
            notifications: Vec::new(),
            routines: Vec::new(),
            webhooks: Vec::new(),
            mcp_servers: Vec::new(),
            sessions: Vec::new(),
            published_apps: Vec::new(),
            usage: None,
            spend_chart: ChartSpec::sample_spend_chart(),
            sql_sheet: SqlSheetState::default(),
            html_source,
            html_dom,
            html_state: HtmlFrameState::default(),
            html_editor_open: false,
            html_editor,
            screen_viewer: ScreenViewerState::default(),
        }
    }

    fn boot() -> (Self, Task<Message>) {
        let base_url = std::env::var("OPENMAUSBOT_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:8080".to_string());
        let app = Self::new_with_url(base_url);
        let bootstrap = Self::load_bootstrap_task(app.client.clone());
        (app, bootstrap)
    }

    fn subscription(&self) -> Subscription<Message> {
        let base_url = self.client.base_url().to_owned();
        Subscription::run_with(base_url, sse_stream).map(Message::Sse)
    }

    fn load_bootstrap_task(client: BackendClient) -> Task<Message> {
        Task::perform(
            async move {
                let health = client.health().await?;
                let edition = client.edition().await.unwrap_or(EditionInfo {
                    edition: "personal".into(),
                    features: Vec::new(),
                });
                let bots = client.list_bots().await?;
                let notifications = client.list_notifications().await.unwrap_or_default();
                let routines = client.list_routines().await.unwrap_or_default();
                let webhooks = client.list_webhooks().await.unwrap_or_default();
                let mcp_servers = client.list_mcp_servers().await.unwrap_or_default();
                let sessions = client.list_sessions().await.unwrap_or_default();
                let published_apps = client.list_published_apps().await.unwrap_or_default();
                let usage = client.usage_summary().await.unwrap_or(UsageSummary {
                    total_cost_usd: 0.0,
                    input_tokens: 0,
                    output_tokens: 0,
                    turns: 0,
                });
                Ok(BootstrapPayload {
                    health,
                    edition,
                    bots,
                    notifications,
                    routines,
                    webhooks,
                    mcp_servers,
                    sessions,
                    published_apps,
                    usage,
                })
            },
            Message::BootstrapLoaded,
        )
    }

    fn title(&self) -> String {
        match self.selected_bot() {
            Some(bot) if self.active_tab == NavTab::Chat => {
                format!("OpenRustBot — {}", bot.name)
            }
            _ => "OpenRustBot".to_string(),
        }
    }

    fn theme(&self) -> Theme {
        self.skin.iced_theme()
    }

    fn selected_bot(&self) -> Option<&BotSummary> {
        let id = self.selected_bot_id.as_deref()?;
        self.bots.iter().find(|b| b.id == id)
    }

    fn sync_profile_editor(&mut self) {
        if let Some(bot) = self.selected_bot().cloned() {
            self.profile_title_input = bot.title.unwrap_or_default();
            self.profile_mode_input = effective_approval_mode_local(bot.approval_mode.as_deref())
                .unwrap_or_else(|_| "ask".into());
            self.profile_soul_editor =
                text_editor::Content::with_text(bot.soul.as_deref().unwrap_or(""));
        }
    }

    fn active_thread_id(&self) -> Option<String> {
        self.selected_thread_id
            .clone()
            .or_else(|| self.selected_bot().and_then(|b| b.thread_id.clone()))
    }

    fn reload_messages_task(&self) -> Task<Message> {
        if let Some(tid) = self.active_thread_id() {
            let client = self.client.clone();
            Task::perform(
                async move { client.thread_messages(&tid).await },
                Message::MessagesLoaded,
            )
        } else {
            Task::none()
        }
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Search(event) => self
                .search
                .update(event, self.client.clone())
                .map(Message::Search),
            Message::SelectTab(tab) => {
                self.active_tab = tab;
                self.command_palette_open = false;
                if tab == NavTab::DataSql
                    && let Some(bot_id) = self.selected_bot_id.clone()
                {
                    let client = self.client.clone();
                    return Task::perform(
                        async move { client.load_bot_data_sheet(&bot_id).await },
                        Message::BotSheetLoaded,
                    );
                }
                Task::none()
            }
            Message::SelectSettingsSection(sec) => {
                self.settings_section = sec;
                if sec == SettingsSection::BotProfile {
                    self.sync_profile_editor();
                }
                Task::none()
            }
            Message::ToggleCommandPalette => {
                self.command_palette_open = !self.command_palette_open;
                if self.command_palette_open {
                    self.command_query.clear();
                }
                Task::none()
            }
            Message::CommandQueryChanged(q) => {
                self.command_query = q;
                Task::none()
            }
            Message::BootstrapLoaded(Ok(payload)) => {
                self.health = Some(payload.health);
                self.edition = Some(payload.edition);
                self.notifications = payload.notifications;
                self.routines = payload.routines;
                self.webhooks = payload.webhooks;
                self.mcp_servers = payload.mcp_servers;
                self.sessions = payload.sessions;
                self.published_apps = payload.published_apps;
                self.usage = Some(payload.usage);
                self.status_note = format!(
                    "Connected to {} ({} bots · {} routines · {} MCP)",
                    self.client.base_url(),
                    payload.bots.len(),
                    self.routines.len(),
                    self.mcp_servers.len(),
                );
                let first = payload
                    .bots
                    .first()
                    .map(|b| (b.id.clone(), b.thread_id.clone()));
                self.bots = payload.bots;
                if self.selected_bot_id.is_none()
                    && let Some((bot_id, thread_id)) = first
                {
                    self.selected_bot_id = Some(bot_id);
                    self.selected_thread_id = thread_id;
                    self.sync_profile_editor();
                    return self.reload_messages_task();
                }
                Task::none()
            }
            Message::BootstrapLoaded(Err(err)) => {
                self.status_note =
                    format!("Backend unreachable ({}): {err}", self.client.base_url());
                Task::none()
            }
            Message::Sse(signal) => match signal {
                SseSignal::Connected => {
                    self.sse_status = "SSE live".into();
                    Task::none()
                }
                SseSignal::Disconnected(err) => {
                    self.sse_status = format!("SSE reconnecting ({err})");
                    Task::none()
                }
                SseSignal::Frame(frame) => self.handle_sse_frame(frame),
            },
            Message::BotStyleSelected(style) => {
                self.bot_style = style;
                Task::none()
            }
            Message::SkinSelected(skin) => {
                self.skin = skin;
                let client = self.client.clone();
                let slug = skin.slug().to_owned();
                Task::perform(
                    async move {
                        let _ = client.save_skin_preference(&slug).await;
                    },
                    |()| Message::StopLineChecked(Ok(false)),
                )
            }
            Message::SelectBot(bot_id) => {
                self.selected_bot_id = Some(bot_id.clone());
                self.selected_thread_id = self
                    .bots
                    .iter()
                    .find(|b| b.id == bot_id)
                    .and_then(|b| b.thread_id.clone());
                self.streaming_buffer.clear();
                self.streaming_reasoning.clear();
                self.sync_profile_editor();
                self.active_tab = NavTab::Chat;
                self.command_palette_open = false;
                self.reload_messages_task()
            }
            Message::SelectThread(tid) => {
                self.selected_thread_id = Some(tid);
                self.streaming_buffer.clear();
                self.streaming_reasoning.clear();
                self.reload_messages_task()
            }
            Message::CreateThreadPressed => {
                let Some(bot_id) = self.selected_bot_id.clone() else {
                    return Task::none();
                };
                let client = self.client.clone();
                Task::perform(
                    async move { client.create_task(&bot_id, "New Thread").await },
                    Message::ThreadCreated,
                )
            }
            Message::ThreadCreated(Ok(tid)) => {
                self.selected_thread_id = Some(tid);
                self.messages.clear();
                self.status_note = "Created new thread".into();
                Self::load_bootstrap_task(self.client.clone())
            }
            Message::ThreadCreated(Err(err)) => {
                self.status_note = format!("New thread failed: {err}");
                Task::none()
            }
            Message::NewBotNameChanged(v) => {
                self.new_bot_name = v;
                Task::none()
            }
            Message::NewBotTitleChanged(v) => {
                self.new_bot_title = v;
                Task::none()
            }
            Message::NewBotModeChanged(v) => {
                self.new_bot_mode = v;
                Task::none()
            }
            Message::CreateBotPressed => {
                let name = if self.new_bot_name.trim().is_empty() {
                    format!("bot_{}", self.bots.len() + 1)
                } else {
                    self.new_bot_name.trim().to_owned()
                };
                let title = if self.new_bot_title.trim().is_empty() {
                    "Assistant".to_owned()
                } else {
                    self.new_bot_title.trim().to_owned()
                };
                let mode = self.new_bot_mode.clone();
                self.new_bot_name.clear();
                let client = self.client.clone();
                Task::perform(
                    async move { client.create_bot(&name, &title, &mode).await },
                    Message::BotCreated,
                )
            }
            Message::BotCreated(Ok(bot)) => {
                self.status_note = format!("Created bot {}", bot.name);
                self.selected_bot_id = Some(bot.id.clone());
                self.selected_thread_id = bot.thread_id.clone();
                self.bots.push(bot);
                self.messages.clear();
                self.sync_profile_editor();
                self.active_tab = NavTab::Chat;
                Task::none()
            }
            Message::BotCreated(Err(err)) => {
                self.status_note = format!("Create bot failed: {err}");
                Task::none()
            }
            Message::ProfileTitleChanged(v) => {
                self.profile_title_input = v;
                Task::none()
            }
            Message::ProfileModeChanged(v) => {
                self.profile_mode_input = v;
                Task::none()
            }
            Message::ProfileSoulAction(act) => {
                self.profile_soul_editor.perform(act);
                Task::none()
            }
            Message::SaveBotProfilePressed => {
                let Some(bot_id) = self.selected_bot_id.clone() else {
                    return Task::none();
                };
                let title = self.profile_title_input.clone();
                let soul = self.profile_soul_editor.text();
                let mode = self.profile_mode_input.clone();
                let client = self.client.clone();
                Task::perform(
                    async move {
                        client
                            .update_bot_profile(&bot_id, &title, &soul, &mode)
                            .await
                    },
                    Message::ProfileSaved,
                )
            }
            Message::ProfileSaved(Ok(())) => {
                self.status_note = "Saved bot profile & SOUL.md".into();
                Self::load_bootstrap_task(self.client.clone())
            }
            Message::ProfileSaved(Err(err)) => {
                self.status_note = format!("Save profile failed: {err}");
                Task::none()
            }
            Message::MessagesLoaded(Ok(msgs)) => {
                self.messages = msgs
                    .into_iter()
                    .map(|raw| {
                        let blocks = parse_markdown(&raw.text);
                        RenderedMessage { raw, blocks }
                    })
                    .collect();
                Task::none()
            }
            Message::MessagesLoaded(Err(err)) => {
                self.status_note = format!("Failed to load messages: {err}");
                Task::none()
            }
            Message::ComposerChanged(value) => {
                self.composer = value.clone();
                if value.trim().is_empty() {
                    self.stop_line_flag = None;
                    return Task::none();
                }
                let client = self.client.clone();
                Task::perform(
                    async move { client.check_stop_line(&value).await },
                    Message::StopLineChecked,
                )
            }
            Message::StopLineChecked(Ok(is_stop)) => {
                if !self.composer.trim().is_empty() {
                    self.stop_line_flag = Some(is_stop);
                }
                Task::none()
            }
            Message::StopLineChecked(Err(_)) => {
                self.stop_line_flag = None;
                Task::none()
            }
            Message::SendPressed => {
                let text_to_send = self.composer.trim().to_string();
                if text_to_send.is_empty() {
                    return Task::none();
                }
                let Some(bot_id) = self.selected_bot_id.clone() else {
                    self.status_note = "Select a bot first".to_string();
                    return Task::none();
                };
                let thread_id = self.active_thread_id();
                self.send_counter += 1;
                let send_id = format!("00000000-0000-4000-8000-{:012x}", self.send_counter);
                self.composer.clear();
                self.stop_line_flag = None;
                let client = self.client.clone();
                Task::perform(
                    async move {
                        client
                            .send_message(&bot_id, thread_id.as_deref(), &text_to_send, &send_id)
                            .await
                    },
                    Message::SendCompleted,
                )
            }
            Message::SendCompleted(Ok((status, body))) => {
                self.status_note = if status < 300 {
                    format!("Message accepted (HTTP {status})")
                } else {
                    format!(
                        "Server replied HTTP {status}: {}",
                        body.chars().take(120).collect::<String>()
                    )
                };
                self.reload_messages_task()
            }
            Message::SendCompleted(Err(err)) => {
                self.status_note = format!("Send failed: {err}");
                Task::none()
            }
            Message::StopTurnPressed => {
                let Some(bot_id) = self.selected_bot_id.clone() else {
                    return Task::none();
                };
                let tid = self.active_thread_id();
                let client = self.client.clone();
                Task::perform(
                    async move { client.interrupt_bot(&bot_id, tid.as_deref()).await },
                    Message::StopTurnCompleted,
                )
            }
            Message::StopTurnCompleted(Ok(status)) => {
                self.status_note = format!("Stop signal sent (HTTP {status})");
                self.streaming_buffer.clear();
                self.streaming_reasoning.clear();
                self.reload_messages_task()
            }
            Message::StopTurnCompleted(Err(err)) => {
                self.status_note = format!("Stop failed: {err}");
                Task::none()
            }
            Message::EmergencyStopAllPressed => {
                let client = self.client.clone();
                Task::perform(
                    async move { client.stop_all_turns().await },
                    Message::EmergencyStopCompleted,
                )
            }
            Message::EmergencyStopCompleted(Ok(n)) => {
                self.status_note = format!("Emergency stop completed ({n} turn(s) stopped)");
                self.reload_messages_task()
            }
            Message::EmergencyStopCompleted(Err(err)) => {
                self.status_note = format!("Emergency stop failed: {err}");
                Task::none()
            }
            Message::TogglePauseAllPressed => {
                let target = !self.all_paused;
                let client = self.client.clone();
                Task::perform(
                    async move { client.set_paused_all(target).await },
                    Message::PauseAllCompleted,
                )
            }
            Message::PauseAllCompleted(Ok(paused)) => {
                self.all_paused = paused;
                self.status_note = if paused {
                    "All bots paused".into()
                } else {
                    "Resumed all bots".into()
                };
                Task::none()
            }
            Message::PauseAllCompleted(Err(err)) => {
                self.status_note = format!("Pause toggle failed: {err}");
                Task::none()
            }
            Message::CardAnswerChanged(v) => {
                self.card_answer_input = v;
                Task::none()
            }
            Message::RespondCard {
                request_id,
                behavior,
                always,
            } => {
                let (Some(bot_id), Some(thread_id)) =
                    (self.selected_bot_id.clone(), self.active_thread_id())
                else {
                    return Task::none();
                };
                let msg = if behavior == "answer" && !self.card_answer_input.trim().is_empty() {
                    Some(self.card_answer_input.trim().to_owned())
                } else {
                    None
                };
                self.card_answer_input.clear();
                let client = self.client.clone();
                Task::perform(
                    async move {
                        client
                            .respond_to_card(
                                &bot_id,
                                &thread_id,
                                &request_id,
                                behavior,
                                msg.as_deref(),
                                always,
                            )
                            .await
                    },
                    Message::RespondCompleted,
                )
            }
            Message::RespondCardOption { request_id, choice } => {
                let (Some(bot_id), Some(thread_id)) =
                    (self.selected_bot_id.clone(), self.active_thread_id())
                else {
                    return Task::none();
                };
                let client = self.client.clone();
                Task::perform(
                    async move {
                        client
                            .respond_to_card(
                                &bot_id,
                                &thread_id,
                                &request_id,
                                "answer",
                                Some(&choice),
                                false,
                            )
                            .await
                    },
                    Message::RespondCompleted,
                )
            }
            Message::RespondCompleted(Ok(_)) => {
                self.status_note = "Card response delivered".into();
                self.reload_messages_task()
            }
            Message::RespondCompleted(Err(err)) => {
                self.status_note = format!("Card response failed: {err}");
                Task::none()
            }
            Message::MarkAllNotificationsRead => {
                let client = self.client.clone();
                Task::perform(
                    async move {
                        let _ = client.mark_all_notifications_read().await;
                        client.list_notifications().await
                    },
                    Message::NotificationsLoaded,
                )
            }
            Message::NotificationsLoaded(Ok(items)) => {
                self.notifications = items;
                self.status_note = "Notifications updated".into();
                Task::none()
            }
            Message::NotificationsLoaded(Err(err)) => {
                self.status_note = format!("Notifications failed: {err}");
                Task::none()
            }
            Message::PairingInputChanged(raw) => {
                self.pairing_input = raw.clone();
                self.pairing_feedback = match classify_pairing_input_local(&raw) {
                    Ok(v) => {
                        let kind = v.get("kind").and_then(|k| k.as_str()).unwrap_or("unknown");
                        match kind {
                            "empty" => "Enter 12-char pairing code".to_string(),
                            "code" => format!(
                                "Valid code: {}",
                                v.get("code").and_then(|c| c.as_str()).unwrap_or("")
                            ),
                            "credential" => "Valid QR pairing credential".to_string(),
                            "wrong" => format!(
                                "Rejected ({})",
                                v.get("problem")
                                    .and_then(|p| p.as_str())
                                    .unwrap_or("notACode")
                            ),
                            _ => kind.to_string(),
                        }
                    }
                    Err(e) => format!("Error: {e}"),
                };
                Task::none()
            }
            Message::GeneratePairingPressed => {
                let client = self.client.clone();
                Task::perform(
                    async move { client.create_pairing("Native Rust Desktop").await },
                    Message::PairingCodeGenerated,
                )
            }
            Message::PairingCodeGenerated(Ok(code)) => {
                self.created_pairing_code = Some(code.clone());
                self.status_note = format!("Generated pairing code: {code}");
                Task::none()
            }
            Message::PairingCodeGenerated(Err(err)) => {
                self.status_note = format!("Generate pairing failed: {err}");
                Task::none()
            }
            Message::RefreshPressed => Self::load_bootstrap_task(self.client.clone()),
            Message::SpendChartKindSelected(kind) => {
                self.spend_chart.kind = kind;
                Task::none()
            }
            Message::Sql(ev) => {
                let reload = matches!(ev, SqlEvent::ReloadFromServer);
                self.sql_sheet.update(ev);
                if reload && let Some(bot_id) = self.selected_bot_id.clone() {
                    let client = self.client.clone();
                    return Task::perform(
                        async move { client.load_bot_data_sheet(&bot_id).await },
                        Message::BotSheetLoaded,
                    );
                }
                Task::none()
            }
            Message::BotSheetLoaded(Ok(tables)) => {
                let count = tables.len();
                if count > 0 {
                    self.sql_sheet
                        .load_tables(tables, format!("Workspace tables · {count}"));
                } else {
                    self.sql_sheet.status = "Sample data".into();
                }
                Task::none()
            }
            Message::BotSheetLoaded(Err(err)) => {
                self.sql_sheet.status = format!("Could not refresh tables · {err}");
                Task::none()
            }
            Message::Html(ev) => {
                self.html_state.apply(&ev);
                if let HtmlEvent::Action { action, label } = ev {
                    self.status_note = format!("App Frame action triggered: {action} ({label})");
                }
                Task::none()
            }
            Message::ToggleHtmlEditor => {
                self.html_editor_open = !self.html_editor_open;
                Task::none()
            }
            Message::HtmlEditorAction(act) => {
                self.html_editor.perform(act);
                Task::none()
            }
            Message::ApplyHtmlEditor => {
                self.html_source = self.html_editor.text();
                self.html_dom = parse_html(&self.html_source);
                self.status_note = "Re-rendered pure-Rust HTML App Frame".into();
                Task::none()
            }
            Message::SelectPublishedApp(idx) => {
                if let Some(app) = self.published_apps.get(idx) {
                    let src = app.html.clone().unwrap_or_else(|| {
                        format!(
                            "<main><h1>{}</h1><p>Slug: <code>{}</code></p><p>Published app</p></main>",
                            app.title, app.slug
                        )
                    });
                    self.html_source = src.clone();
                    self.html_editor = text_editor::Content::with_text(&src);
                    self.html_dom = parse_html(&src);
                }
                Task::none()
            }
            Message::Screen(ev) => {
                let refresh = matches!(ev, ScreenEvent::RefreshFrame);
                self.screen_viewer.apply(&ev);
                if refresh && let Some(bot_id) = self.selected_bot_id.clone() {
                    let client = self.client.clone();
                    return Task::perform(
                        async move { client.fetch_screen_png(&bot_id).await },
                        Message::ScreenPngLoaded,
                    );
                }
                Task::none()
            }
            Message::ScreenPngLoaded(Ok(bytes)) => {
                match screen_viewer::ScreenFrame::from_png(&bytes, "Live Remote Screen") {
                    Ok(frame) => {
                        self.screen_viewer.frame = frame;
                        self.screen_viewer.last_event =
                            format!("Decoded live PNG ({} bytes)", bytes.len());
                    }
                    Err(err) => {
                        self.screen_viewer.last_event = format!("PNG decode note: {err}");
                    }
                }
                Task::none()
            }
            Message::ScreenPngLoaded(Err(err)) => {
                self.screen_viewer.last_event = format!("Live screen offline ({err})");
                Task::none()
            }
        }
    }

    fn handle_sse_frame(&mut self, frame: Value) -> Task<Message> {
        let kind = frame.get("kind").and_then(Value::as_str).unwrap_or("");
        match kind {
            "runtime" => {
                let ev = frame.get("event");
                let ev_type = ev
                    .and_then(|e| e.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let ev_thread = ev
                    .and_then(|e| e.get("threadId"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let is_active = self.active_thread_id().as_deref() == Some(ev_thread);
                if is_active {
                    match ev_type {
                        "content.delta" => {
                            let stream = ev
                                .and_then(|e| e.get("streamKind"))
                                .and_then(Value::as_str)
                                .unwrap_or("assistant_text");
                            let delta = ev
                                .and_then(|e| e.get("delta"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if stream == "reasoning_text" {
                                self.streaming_reasoning.push_str(delta);
                            } else {
                                self.streaming_buffer.push_str(delta);
                            }
                            return Task::none();
                        }
                        "turn.completed" | "item.completed" | "request.opened"
                        | "request.resolved" => {
                            if ev_type == "turn.completed" {
                                self.streaming_buffer.clear();
                                self.streaming_reasoning.clear();
                            }
                            return self.reload_messages_task();
                        }
                        _ => {}
                    }
                }
            }
            "message" | "message_patched" => {
                let tid = frame.get("threadId").and_then(Value::as_str).unwrap_or("");
                if self.active_thread_id().as_deref() == Some(tid) {
                    return self.reload_messages_task();
                }
            }
            "bot" | "bots" | "bot_removed" | "task" | "notifications" => {
                return Self::load_bootstrap_task(self.client.clone());
            }
            "theme" => {
                if let Some(slug) = frame.get("skin").and_then(Value::as_str)
                    && let Some(skin) = SkinId::from_slug(slug)
                {
                    self.skin = skin;
                }
            }
            _ => {}
        }
        Task::none()
    }

    fn view(&self) -> Element<'_, Message> {
        let p = self.skin.palette();
        let rail = self.view_icon_rail(p);
        let main_body = match self.active_tab {
            NavTab::Chat => self.view_chat(p),
            NavTab::Inbox => self.view_inbox(p),
            NavTab::TeamMap => self.view_team_map(p),
            NavTab::Automations => self.view_automations(p),
            NavTab::DataSql => self.view_data_sql(p),
            NavTab::AppsHtml => self.view_apps_html(p),
            NavTab::RemoteScreen => self.view_remote_screen(p),
            NavTab::Settings => self.view_settings(p),
            NavTab::Pairing => self.view_pairing(p),
        };

        let workspace = if self.command_palette_open {
            column![
                container(self.view_command_palette(p))
                    .padding([14, 28])
                    .width(Fill),
                main_body,
            ]
            .spacing(0)
            .width(Fill)
            .height(Fill)
        } else {
            column![main_body].width(Fill).height(Fill)
        };

        let right = container(workspace)
            .width(Fill)
            .height(Fill)
            .style(move |_| container::Style {
                background: Some(Background::Color(p.app)),
                ..Default::default()
            });

        let v_div = || {
            container(text(""))
                .width(Length::Fixed(1.0))
                .height(Fill)
                .style(p.divider_style())
        };

        if matches!(self.active_tab, NavTab::Chat | NavTab::Inbox) {
            let roster = self.view_roster(p);
            row![rail, v_div(), roster, v_div(), right]
                .width(Fill)
                .height(Fill)
                .into()
        } else {
            row![rail, v_div(), right].width(Fill).height(Fill).into()
        }
    }

    fn view_icon_rail(&self, p: SkinPalette) -> Element<'_, Message> {
        let primary_tabs = [
            NavTab::Chat,
            NavTab::Inbox,
            NavTab::TeamMap,
            NavTab::Automations,
            NavTab::DataSql,
            NavTab::AppsHtml,
            NavTab::RemoteScreen,
            NavTab::Pairing,
        ];

        let mut top_icons = Column::new()
            .spacing(7)
            .align_x(Alignment::Center)
            .push(
                button(self.bot_style.brand(36.))
                    .padding(3)
                    .style(p.rail_button_style(false))
                    .on_press(Message::SelectTab(NavTab::Chat)),
            )
            .push(container(hairline(p)).padding([9, 6]).width(40));
        let nav = |tab: NavTab| {
            let active = self.active_tab == tab;
            let icon = rail_icon_widget(
                tab.icon(),
                21.,
                if active { p.accent_border } else { p.muted },
            );
            tooltip(
                button(container(icon).center_x(40).center_y(40))
                    .padding(0)
                    .style(p.rail_button_style(active))
                    .on_press(Message::SelectTab(tab)),
                text(tab.label()).size(12).color(p.ink),
                tooltip::Position::Right,
            )
            .padding(8)
            .gap(6)
            .style(p.card_style())
        };
        for tab in primary_tabs {
            top_icons = top_icons.push(nav(tab));
        }
        container(
            column![top_icons, space().height(Fill), nav(NavTab::Settings)]
                .align_x(Alignment::Center)
                .height(Fill),
        )
        .width(62)
        .height(Fill)
        .padding([18, 10])
        .style(p.rail_style())
        .into()
    }

    fn view_roster(&self, p: SkinPalette) -> Element<'_, Message> {
        let top = row![
            text("Agents").size(20).font(SEMIBOLD).color(p.ink),
            text(self.bots.len()).size(13).color(p.tertiary),
            space().width(Fill),
            tooltip(
                button(rail_icon_widget(RailIconKind::Plus, 17., p.ink))
                    .padding(7)
                    .style(p.subtle_button_style())
                    .on_press(Message::SelectTab(NavTab::TeamMap)),
                text("Manage team").size(12).color(p.ink),
                tooltip::Position::Bottom
            )
            .style(p.card_style())
        ]
        .spacing(9)
        .align_y(Alignment::Center);
        let find = container(
            row![
                rail_icon_widget(RailIconKind::Search, 15., p.tertiary),
                self.search.input(p).map(Message::Search)
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        )
        .padding([8, 12])
        .width(Fill)
        .style(p.inset_style());

        let mut agents = Column::new().spacing(5).width(Fill);
        for bot in &self.bots {
            let active =
                self.selected_bot_id.as_deref() == Some(&bot.id) && self.active_tab == NavTab::Chat;
            let info = bot
                .description
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Start a conversation");
            let role = bot
                .title
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Assistant");
            let summary = row![
                self.bot_style.bot(&bot.name, &bot.id, 45., bot.unread),
                column![
                    row![
                        text(single_line(&bot.name, 16))
                            .font(SEMIBOLD)
                            .size(15)
                            .color(p.ink)
                            .width(Fill),
                        text(if bot.busy {
                            "Working".to_owned()
                        } else {
                            single_line(role, 17)
                        })
                        .size(11.5)
                        .color(if bot.busy {
                            p.success
                        } else if active {
                            p.accent_text
                        } else {
                            p.tertiary
                        }),
                    ]
                    .spacing(5)
                    .align_y(Alignment::Center),
                    text(single_line(info, 42))
                        .size(12)
                        .color(p.muted)
                        .wrapping(iced::advanced::text::Wrapping::None)
                        .width(Fill)
                        .height(17),
                ]
                .spacing(5)
                .width(Fill)
            ]
            .spacing(12)
            .align_y(Alignment::Center);
            agents = agents.push(
                button(summary)
                    .width(Fill)
                    .padding([13, 11])
                    .clip(true)
                    .style(p.pinned_bot_style(active))
                    .on_press(Message::SelectBot(bot.id.clone())),
            );
        }
        let content: Element<'_, Message> = if self.search.active() {
            self.search.results(p).map(Message::Search)
        } else {
            scrollable(agents).height(Fill).into()
        };
        let connected = self.sse_status == "SSE live";
        let footer = row![
            column![
                text("OpenRustBot").size(14).font(SEMIBOLD).color(p.ink),
                row![
                    text("●")
                        .size(9)
                        .color(if connected { p.success } else { p.warning }),
                    text(if connected {
                        "Connected"
                    } else {
                        "Connecting…"
                    })
                    .size(12)
                    .color(p.muted)
                ]
                .spacing(6)
                .align_y(Alignment::Center)
            ]
            .spacing(4)
            .width(Fill),
            button(text("Commands").size(12))
                .padding([7, 11])
                .style(p.subtle_button_style())
                .on_press(Message::ToggleCommandPalette),
        ]
        .align_y(Alignment::Center);
        container(
            column![
                container(top).padding([0, 5]),
                find,
                container(content).height(Fill),
                hairline(p),
                container(footer).padding([0, 6])
            ]
            .spacing(16)
            .height(Fill),
        )
        .width(332)
        .padding([22, 15])
        .height(Fill)
        .style(p.panel_style())
        .into()
    }

    fn view_command_palette(&self, p: SkinPalette) -> Element<'_, Message> {
        let q = self.command_query.trim().to_ascii_lowercase();
        let mut results = Row::new().spacing(6);
        for tab in NavTab::ALL {
            if q.is_empty() || tab.label().to_ascii_lowercase().contains(&q) {
                results = results.push(
                    button(text(tab.label()).size(12))
                        .style(p.subtle_button_style())
                        .on_press(Message::SelectTab(tab)),
                );
            }
        }
        for bot in &self.bots {
            if q.is_empty() || bot.name.to_ascii_lowercase().contains(&q) {
                results = results.push(
                    button(text(format!("Bot: {}", bot.name)).size(12))
                        .style(p.primary_button_style())
                        .on_press(Message::SelectBot(bot.id.clone())),
                );
            }
        }
        container(
            column![
                row![
                    text("Command Palette").size(13).color(p.accent_text),
                    text_input("Jump to screen or bot...", &self.command_query)
                        .on_input(Message::CommandQueryChanged)
                        .size(13)
                        .width(Fill),
                    button(text("Close").size(11.5))
                        .style(p.subtle_button_style())
                        .on_press(Message::ToggleCommandPalette),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
                scrollable(results),
            ]
            .spacing(8),
        )
        .padding(10)
        .width(Fill)
        .style(p.card_style())
        .into()
    }

    fn view_chat(&self, p: SkinPalette) -> Element<'_, Message> {
        let bot = self.selected_bot();
        let bot_name = bot.map(|b| b.name.as_str()).unwrap_or("Assistant");
        let bot_id = bot.map(|b| b.id.as_str()).unwrap_or("assistant");

        // Optional compact thread pills on left only when multiple threads exist
        let mut left_slot = Row::new().spacing(4).align_y(Alignment::Center);
        if let Some(b) = bot
            && b.tasks.len() > 1
        {
            for t in b.tasks.iter().take(3) {
                let active = self.active_thread_id().as_deref() == Some(t.thread_id.as_str());
                let label = if t.title.trim().is_empty() {
                    format!("#{}", t.thread_id.chars().take(4).collect::<String>())
                } else {
                    t.title.chars().take(14).collect()
                };
                left_slot = left_slot.push(
                    button(text(label).size(11.5))
                        .padding([4, 10])
                        .style(p.pill_button_style(active))
                        .on_press(Message::SelectThread(t.thread_id.clone())),
                );
            }
        }

        let role = bot
            .and_then(|b| b.title.as_deref())
            .filter(|s| !s.is_empty())
            .unwrap_or("Assistant");
        let mut controls = row![
            button(
                row![
                    rail_icon_widget(RailIconKind::Plus, 14., p.ink),
                    text("New thread").size(12.5)
                ]
                .spacing(7)
                .align_y(Alignment::Center)
            )
            .padding([8, 12])
            .style(p.subtle_button_style())
            .on_press(Message::CreateThreadPressed)
        ]
        .spacing(9)
        .align_y(Alignment::Center);
        if bot.is_some_and(|b| b.busy || b.tasks.iter().any(|t| t.busy))
            || !self.streaming_buffer.is_empty()
            || !self.streaming_reasoning.is_empty()
        {
            controls = controls.push(
                button(text("Stop").size(12.5))
                    .padding([8, 12])
                    .style(p.danger_button_style())
                    .on_press(Message::StopTurnPressed),
            );
        }
        controls = controls.push(
            button(rail_icon_widget(RailIconKind::Settings, 19., p.muted))
                .padding(7)
                .style(p.ghost_button_style())
                .on_press(Message::SelectTab(NavTab::Settings)),
        );
        let header = container(
            row![
                self.bot_style.bot(bot_name, bot_id, 43., false),
                column![
                    text(single_line(bot_name, 28))
                        .size(18)
                        .font(SEMIBOLD)
                        .color(p.ink),
                    text(single_line(role, 40)).size(12.5).color(p.muted)
                ]
                .spacing(2),
                container(left_slot).width(Fill),
                controls
            ]
            .spacing(13)
            .align_y(Alignment::Center),
        )
        .padding([15, 26])
        .width(Fill);

        let mut timeline = Column::new().spacing(0).width(Fill);
        let mut previous_bot = false;
        if self.messages.is_empty() && self.streaming_buffer.is_empty() {
            timeline = timeline.push(
                container(
                    column![
                        self.bot_style.bot(bot_name, bot_id, 64.0, false),
                        text(format!("Say hi to {bot_name}"))
                            .size(20)
                            .font(Font {
                                weight: iced::font::Weight::Semibold,
                                ..Font::DEFAULT
                            })
                            .color(p.ink),
                        text("What would you like to work on?")
                            .size(13)
                            .color(p.muted),
                    ]
                    .spacing(10)
                    .align_x(Alignment::Center),
                )
                .padding([56, 28])
                .center_x(Fill)
                .width(Fill),
            );
        } else {
            for item in &self.messages {
                let is_bot =
                    item.raw.role == "bot" && item.raw.tool.is_none() && item.raw.card.is_none();
                let grouped = previous_bot && is_bot;
                timeline = timeline.push(
                    container(self.view_message_card(item, p, grouped))
                        .padding(iced::Padding::ZERO.top(if grouped { 6. } else { 15. })),
                );
                if item.raw.tool.is_none() && item.raw.card.is_none() {
                    previous_bot = is_bot;
                }
            }
        }

        if !self.streaming_reasoning.is_empty() {
            timeline = timeline.push(
                row![
                    space().width(42),
                    container(text(&self.streaming_reasoning).size(12).color(p.tertiary))
                        .padding([8, 14])
                        .max_width(580.0)
                        .style(p.floating_pill_style()),
                ]
                .width(Fill),
            );
        }
        if !self.streaming_buffer.is_empty() {
            timeline = timeline.push(
                row![
                    container(if previous_bot {
                        Element::from(space().width(30))
                    } else {
                        self.bot_style.bot(bot_name, bot_id, 30., false)
                    })
                    .padding(iced::Padding::ZERO.top(5.)),
                    container(
                        text(format!("{}▌", self.streaming_buffer))
                            .size(14)
                            .color(p.ink),
                    )
                    .padding([12, 16])
                    .max_width(658.0)
                    .style(p.bot_bubble_style()),
                ]
                .spacing(10)
                .align_y(Alignment::Start),
            );
        }

        let centered_timeline = container(
            container(timeline)
                .max_width(806.0)
                .width(Fill)
                .padding([7, 22]),
        )
        .center_x(Fill)
        .width(Fill);

        let composer_placeholder = format!("Message {bot_name}…");
        let plus_btn = tooltip(
            button(rail_icon_widget(RailIconKind::Plus, 18., p.muted))
                .padding(8)
                .style(p.circle_icon_button_style())
                .on_press(Message::CreateThreadPressed),
            text("New thread").color(p.ink).size(12),
            tooltip::Position::Top,
        )
        .style(p.card_style());
        let send_btn = button(rail_icon_widget(RailIconKind::Send, 19., p.accent_ink))
            .padding(9)
            .style(p.primary_button_style())
            .on_press(Message::SendPressed);

        let mut composer_row = row![
            plus_btn,
            text_input(&composer_placeholder, &self.composer)
                .on_input(Message::ComposerChanged)
                .on_submit(Message::SendPressed)
                .size(14.5)
                .padding([6, 6])
                .style(p.borderless_input_style())
                .width(Fill),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        if self.stop_line_flag == Some(true) {
            composer_row = composer_row.push(
                container(text("Stop").size(11).color(p.warning))
                    .padding([3, 8])
                    .style(p.badge_style(p.warning)),
            );
        }
        composer_row = composer_row.push(send_btn);

        let composer_dock = container(composer_row)
            .padding([9, 10])
            .max_width(806.0)
            .width(Fill)
            .style(p.composer_dock_style());

        let composer_wrap =
            container(composer_dock)
                .center_x(Fill)
                .width(Fill)
                .padding(iced::Padding {
                    top: 10.0,
                    right: 28.0,
                    bottom: 22.0,
                    left: 28.0,
                });

        column![
            header,
            hairline(p),
            scrollable(centered_timeline).height(Fill),
            composer_wrap,
        ]
        .spacing(0)
        .height(Fill)
        .into()
    }

    fn view_message_card<'a>(
        &'a self,
        item: &'a RenderedMessage,
        p: SkinPalette,
        grouped: bool,
    ) -> Element<'a, Message> {
        let msg = &item.raw;

        // Ultra-quiet single-line tool trace pill (does not distract from dialogue)
        if let Some(tool) = &msg.tool {
            let status_color = match tool.ok {
                Some(true) => p.success,
                Some(false) => p.danger,
                None => p.warning,
            };
            let status_txt = match tool.ok {
                Some(true) => "✓",
                Some(false) => "✕",
                None => "…",
            };
            let detail = tool
                .summary
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| tool.output.as_deref().filter(|s| !s.trim().is_empty()))
                .unwrap_or("");
            let short_detail = single_line(detail, 66);
            let mut pill_row = row![
                if tool.ok == Some(true) {
                    rail_icon_widget(RailIconKind::Check, 14., status_color)
                } else {
                    text(status_txt).size(12).color(status_color).into()
                },
                text(single_line(&tool.name, 32)).size(12.5).color(p.muted),
            ]
            .spacing(7)
            .align_y(Alignment::Center);
            if !short_detail.is_empty() {
                pill_row = pill_row
                    .push(text("·").size(11).color(p.tertiary))
                    .push(text(short_detail).size(12).color(p.tertiary));
            }
            return row![
                space().width(42),
                container(pill_row)
                    .padding([6, 13])
                    .style(p.floating_pill_style()),
            ]
            .width(Fill)
            .into();
        }

        // Inline approval and decision card (`F14`)
        if let Some(card) = &msg.card {
            let req_id = card.request_id.clone().unwrap_or_default();
            let answered = !card.answered.is_null() && card.answered != Value::Bool(false);
            let mut col = column![
                text(card.title.as_deref().unwrap_or("Confirm action"))
                    .size(14.5)
                    .font(Font {
                        weight: iced::font::Weight::Semibold,
                        ..Font::DEFAULT
                    })
                    .color(p.ink),
                text(card.summary.as_deref().unwrap_or(&msg.text))
                    .size(13)
                    .color(p.muted),
            ]
            .spacing(8);
            if answered || card.dismissed {
                col = col.push(
                    text(if card.dismissed {
                        "Dismissed"
                    } else {
                        "Confirmed"
                    })
                    .size(12)
                    .color(p.success),
                );
            } else if !req_id.is_empty() {
                let mut actions = Row::new().spacing(8).align_y(Alignment::Center);
                if !card.options.is_empty()
                    && card.options.iter().any(|o| o != "Allow" && o != "Deny")
                {
                    for (idx, opt) in card.options.iter().enumerate() {
                        let btn = button(text(opt).size(12.5).font(Font {
                            weight: if idx == 0 {
                                iced::font::Weight::Semibold
                            } else {
                                iced::font::Weight::Normal
                            },
                            ..Font::DEFAULT
                        }))
                        .padding([8, 16])
                        .on_press(Message::RespondCardOption {
                            request_id: req_id.clone(),
                            choice: opt.clone(),
                        });
                        actions = actions.push(if idx == 0 {
                            btn.style(p.primary_button_style())
                        } else {
                            btn.style(p.pill_button_style(true))
                        });
                    }
                } else {
                    actions = actions
                        .push(
                            button(text("Allow").size(12.5).font(Font {
                                weight: iced::font::Weight::Semibold,
                                ..Font::DEFAULT
                            }))
                            .padding([8, 18])
                            .style(p.primary_button_style())
                            .on_press(Message::RespondCard {
                                request_id: req_id.clone(),
                                behavior: "allow",
                                always: false,
                            }),
                        )
                        .push(
                            button(text("Always allow").size(12.5))
                                .padding([8, 14])
                                .style(p.pill_button_style(true))
                                .on_press(Message::RespondCard {
                                    request_id: req_id.clone(),
                                    behavior: "allow",
                                    always: true,
                                }),
                        )
                        .push(
                            button(text("Not now").size(12.5))
                                .padding([8, 14])
                                .style(p.pill_button_style(false))
                                .on_press(Message::RespondCard {
                                    request_id: req_id,
                                    behavior: "deny",
                                    always: false,
                                }),
                        );
                }
                col = col.push(container(actions.wrap()).padding(iced::Padding::new(0.0).top(4.0)));
            }
            return row![
                space().width(42),
                container(col)
                    .padding([15, 18])
                    .max_width(658.0)
                    .width(Fill)
                    .style(p.card_style()),
            ]
            .width(Fill)
            .into();
        }

        // Warm reply surface with one short corner.
        let is_user = msg.role == "user";
        if is_user {
            let body = view_markdown(&item.blocks, p, Some(p.bubble_user_ink));
            let bubble = container(body)
                .padding([10, 16])
                .max_width(575.0)
                .style(p.user_bubble_style());
            return row![container(text("")).width(Fill), bubble]
                .width(Fill)
                .into();
        }

        // Left-aligned warm matte charcoal bot bubble with cute GPU character avatar
        let bot = self.selected_bot();
        let bot_name = bot.map(|b| b.name.as_str()).unwrap_or("Assistant");
        let bot_id = bot.map(|b| b.id.as_str()).unwrap_or("assistant");
        let body = view_markdown(&item.blocks, p, None);
        let bubble = container(body)
            .padding([12, 16])
            .max_width(658.0)
            .style(p.bot_bubble_style());

        let mut msg_row = row![
            container(if grouped {
                Element::from(space().width(32))
            } else {
                self.bot_style.bot(bot_name, bot_id, 32., false)
            })
            .padding(iced::Padding::ZERO.top(4.)),
            bubble,
        ]
        .spacing(10)
        .align_y(Alignment::Start);

        if let Some(react) = &msg.reaction {
            msg_row = msg_row.push(text(react).size(13).color(p.muted));
        }

        msg_row.width(Fill).into()
    }

    fn view_inbox(&self, p: SkinPalette) -> Element<'_, Message> {
        let mut list = Column::new().spacing(8).width(Fill);
        if self.notifications.is_empty() {
            list = list.push(
                container(
                    text("No notifications yet — all clear.")
                        .size(13.5)
                        .color(p.muted),
                )
                .padding(16)
                .width(Fill)
                .style(p.card_style()),
            );
        } else {
            for n in &self.notifications {
                let badge = if n.read { "Read" } else { "Unread" };
                let badge_col = if n.read { p.tertiary } else { p.accent };
                let mut row_top = row![
                    container(text(badge).size(10.5).color(p.ink))
                        .padding([2, 7])
                        .style(p.badge_style(badge_col)),
                    text(&n.title).size(14).color(p.ink),
                ]
                .spacing(8)
                .align_y(Alignment::Center);
                if let Some(bot_id) = &n.bot_id {
                    row_top = row_top.push(
                        button(text("Open Chat").size(11.5))
                            .style(p.subtle_button_style())
                            .on_press(Message::SelectBot(bot_id.clone())),
                    );
                }
                list = list.push(
                    container(column![row_top, text(&n.body).size(13).color(p.muted)].spacing(6))
                        .padding(12)
                        .width(Fill)
                        .style(p.card_style()),
                );
            }
        }
        column![
            row![
                text("Inbox & Notifications").size(19).color(p.ink),
                button(text("Mark All Read").size(12))
                    .style(p.subtle_button_style())
                    .on_press(Message::MarkAllNotificationsRead),
            ]
            .spacing(12)
            .align_y(Alignment::Center),
            scrollable(list).height(Fill),
        ]
        .spacing(12)
        .height(Fill)
        .into()
    }

    fn view_team_map(&self, p: SkinPalette) -> Element<'_, Message> {
        let create_bar = container(
            row![
                text_input("Agent name", &self.new_bot_name)
                    .on_input(Message::NewBotNameChanged)
                    .size(14)
                    .padding([10, 14])
                    .style(p.input_style())
                    .width(Length::FillPortion(2)),
                text_input("Role or specialty", &self.new_bot_title)
                    .on_input(Message::NewBotTitleChanged)
                    .size(14)
                    .padding([10, 14])
                    .style(p.input_style())
                    .width(Length::FillPortion(3)),
                text("Access").size(13).color(p.muted),
                pick_list(["ask", "full"], Some(self.new_bot_mode.as_str()), |v| {
                    Message::NewBotModeChanged(v.into())
                })
                .text_size(14)
                .padding([10, 14])
                .style(p.pick_list_style()),
                button(
                    row![
                        rail_icon_widget(RailIconKind::Plus, 15., p.accent_ink),
                        text("Add agent").size(14).font(SEMIBOLD)
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center)
                )
                .padding([10, 18])
                .style(p.primary_button_style())
                .on_press(Message::CreateBotPressed)
            ]
            .spacing(12)
            .align_y(Alignment::Center),
        )
        .width(Fill)
        .padding(16)
        .style(p.card_style());
        let mut cards = Column::new().spacing(16).width(Fill);
        for pair in self.bots.chunks(2) {
            let mut line = Row::new().spacing(16).width(Fill);
            for bot in pair {
                let mode = effective_approval_mode_local(bot.approval_mode.as_deref())
                    .unwrap_or_else(|_| "ask".into());
                let detail = bot
                    .description
                    .as_deref()
                    .filter(|d| !d.is_empty())
                    .unwrap_or("Start a conversation");
                let card = column![
                    row![
                        self.bot_style.bot(&bot.name, &bot.id, 74., bot.unread),
                        column![
                            text(&bot.name).size(20).font(SEMIBOLD).color(p.ink),
                            text(bot.title.as_deref().unwrap_or("Assistant"))
                                .size(14)
                                .color(p.muted)
                        ]
                        .spacing(5)
                        .width(Fill),
                        text(if bot.busy {
                            "Working"
                        } else if mode == "full" {
                            "Full access"
                        } else {
                            "Ask first"
                        })
                        .size(12)
                        .color(if bot.busy {
                            p.success
                        } else {
                            p.tertiary
                        })
                    ]
                    .spacing(15)
                    .align_y(Alignment::Center),
                    hairline(p),
                    row![
                        text(detail).size(13).color(p.muted).width(Fill),
                        rail_icon_widget(RailIconKind::Chevron, 13., p.muted)
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center)
                ]
                .spacing(15);
                line = line.push(
                    button(card)
                        .width(Length::FillPortion(1))
                        .padding([20, 24])
                        .style(p.skin_card_style(false))
                        .on_press(Message::SelectBot(bot.id.clone())),
                );
            }
            if pair.len() == 1 {
                line = line.push(space().width(Length::FillPortion(1)));
            }
            cards = cards.push(line);
        }
        container(
            column![
                heading(
                    "Team Map",
                    "Choose an agent to open a conversation, or add someone new.",
                    p
                ),
                create_bar,
                scrollable(cards).height(Fill)
            ]
            .spacing(24)
            .max_width(1060.)
            .height(Fill),
        )
        .padding([36, 32])
        .center_x(Fill)
        .height(Fill)
        .into()
    }

    fn view_automations(&self, p: SkinPalette) -> Element<'_, Message> {
        let mut r_col = Column::new().spacing(6).width(Fill);
        if self.routines.is_empty() {
            r_col = r_col.push(
                text("No scheduled routines configured.")
                    .size(13)
                    .color(p.muted),
            );
        } else {
            for r in &self.routines {
                r_col = r_col.push(
                    container(
                        row![
                            text(&r.name).size(13.5).color(p.ink).width(Fill),
                            text(r.schedule.as_deref().unwrap_or("manual"))
                                .size(12)
                                .color(p.muted),
                            container(text(if r.enabled { "Enabled" } else { "Paused" }).size(11))
                                .padding([2, 8])
                                .style(p.badge_style(if r.enabled {
                                    p.success
                                } else {
                                    p.warning
                                })),
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                    )
                    .padding(10)
                    .width(Fill)
                    .style(p.inset_style()),
                );
            }
        }

        let mut w_col = Column::new().spacing(6).width(Fill);
        if self.webhooks.is_empty() {
            w_col = w_col.push(text("No webhooks configured.").size(13).color(p.muted));
        } else {
            for w in &self.webhooks {
                w_col = w_col.push(
                    container(
                        row![
                            text(&w.name).size(13.5).color(p.ink).width(Fill),
                            text(&w.id)
                                .size(11.5)
                                .font(Font::MONOSPACE)
                                .color(p.tertiary),
                            container(text(if w.enabled { "Active" } else { "Off" }).size(11))
                                .padding([2, 8])
                                .style(p.badge_style(if w.enabled {
                                    p.success
                                } else {
                                    p.tertiary
                                })),
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                    )
                    .padding(10)
                    .width(Fill)
                    .style(p.inset_style()),
                );
            }
        }

        column![
            text("Automations — Routines & Webhooks")
                .size(19)
                .color(p.ink),
            container(column![text("Routines").size(15).color(p.accent_text), r_col].spacing(8))
                .padding(14)
                .width(Fill)
                .style(p.card_style()),
            container(column![text("Webhooks").size(15).color(p.accent_text), w_col].spacing(8))
                .padding(14)
                .width(Fill)
                .style(p.card_style()),
        ]
        .spacing(12)
        .height(Fill)
        .into()
    }

    fn view_data_sql(&self, p: SkinPalette) -> Element<'_, Message> {
        container(
            column![
                heading(
                    "Data & SQL",
                    "Explore your tables, run a query and chart the results.",
                    p
                ),
                self.sql_sheet.view(p).map(Message::Sql),
            ]
            .spacing(22)
            .max_width(1150.)
            .height(Fill),
        )
        .padding([34, 32])
        .center_x(Fill)
        .height(Fill)
        .into()
    }

    fn view_apps_html(&self, p: SkinPalette) -> Element<'_, Message> {
        let mut apps_bar = Row::new().spacing(8).align_y(Alignment::Center);
        apps_bar = apps_bar.push(
            button(
                text(if self.html_editor_open {
                    "Hide source"
                } else {
                    "View source"
                })
                .size(12),
            )
            .padding([6, 12])
            .style(p.subtle_button_style())
            .on_press(Message::ToggleHtmlEditor),
        );
        for (idx, app) in self.published_apps.iter().enumerate() {
            apps_bar = apps_bar.push(
                button(text(&app.title).size(12))
                    .padding([6, 12])
                    .style(p.subtle_button_style())
                    .on_press(Message::SelectPublishedApp(idx)),
            );
        }
        if let Some(last) = &self.html_state.last_action {
            apps_bar = apps_bar.push(text(format!("Event: {last}")).size(12).color(p.success));
        }

        let mut col = column![
            row![
                heading(
                    "Apps & HTML",
                    "Open an app or edit its HTML to preview changes.",
                    p
                ),
                apps_bar.wrap()
            ]
            .spacing(14)
            .align_y(Alignment::Center)
        ]
        .spacing(22)
        .height(Fill);

        if self.html_editor_open {
            col = col.push(
                container(
                    column![
                        text_editor(&self.html_editor)
                            .style(p.editor_style())
                            .font(Font::MONOSPACE)
                            .size(12.5)
                            .height(Length::Fixed(140.0))
                            .on_action(Message::HtmlEditorAction),
                        button(text("Update preview").size(12.5))
                            .padding([7, 14])
                            .style(p.primary_button_style())
                            .on_press(Message::ApplyHtmlEditor),
                    ]
                    .spacing(8),
                )
                .padding(14)
                .width(Fill)
                .style(p.inset_style()),
            );
        }

        let mut preview =
            column![view_html_frame(&self.html_dom, &self.html_state, p).map(Message::Html)]
                .spacing(20)
                .width(Fill);
        if self.html_source == sample_app_html() {
            preview = preview.push(embedded_chart_preview(&self.spend_chart, p).map(Message::Html));
        }
        col = col.push(
            scrollable(
                container(preview)
                    .padding(24)
                    .width(Fill)
                    .style(p.card_style()),
            )
            .height(Fill),
        );
        container(col.max_width(1060.))
            .padding([36, 32])
            .center_x(Fill)
            .height(Fill)
            .into()
    }

    fn view_remote_screen(&self, p: SkinPalette) -> Element<'_, Message> {
        column![
            text("Remote Screen").size(19).color(p.ink),
            self.screen_viewer.view(p).map(Message::Screen),
        ]
        .spacing(10)
        .height(Fill)
        .into()
    }

    fn view_settings(&self, p: SkinPalette) -> Element<'_, Message> {
        let mut sub_nav = Row::new().spacing(6);
        for sec in SettingsSection::ALL {
            sub_nav = sub_nav.push(
                button(text(sec.label()).size(12.5))
                    .padding([6, 14])
                    .style(p.pill_button_style(self.settings_section == sec))
                    .on_press(Message::SelectSettingsSection(sec)),
            );
        }

        let body: Element<'_, Message> = match self.settings_section {
            SettingsSection::Appearance => {
                let mut rows = Column::new().spacing(14).width(Fill);
                let choose = |style: BotStyle, label: &'static str| {
                    button(
                        row![style.bot("Anvil", "", 27., false), text(label).size(13.)]
                            .spacing(8)
                            .align_y(Alignment::Center),
                    )
                    .padding([6, 14])
                    .style(p.pinned_bot_style(self.bot_style == style))
                    .on_press(Message::BotStyleSelected(style))
                };
                let active = container(
                    row![
                        self.bot_style.brand(48.),
                        column![
                            text(self.skin.label()).size(18).font(SEMIBOLD).color(p.ink),
                            text(if self.skin.is_dark() {
                                "Current theme  ·  Dark"
                            } else {
                                "Current theme  ·  Light"
                            })
                            .size(13)
                            .color(p.muted)
                        ]
                        .spacing(4)
                        .width(Fill),
                        text("Bot style").size(13).color(p.muted),
                        choose(BotStyle::Soft, "Soft"),
                        choose(BotStyle::Swift, "Swift")
                    ]
                    .spacing(14)
                    .align_y(Alignment::Center),
                )
                .padding([16, 20])
                .width(Fill)
                .style(p.card_style());
                rows = rows.push(active);
                let choices: Vec<_> = SkinId::ALL
                    .into_iter()
                    .filter(|s| *s != self.skin)
                    .collect();
                for group in choices.chunks(4) {
                    let mut line = Row::new().width(Fill).spacing(14);
                    for &skin in group {
                        let sp = skin.palette();
                        let strip = |color: Color, w: f32, h: f32| {
                            container(space())
                                .width(w)
                                .height(h)
                                .style(move |_| container::Style {
                                    background: Some(color.into()),
                                    border: iced::border::rounded(7),
                                    ..Default::default()
                                })
                        };
                        let preview = container(
                            row![
                                container(
                                    column![
                                        strip(sp.accent, 13., 13.),
                                        strip(sp.tertiary, 13., 3.),
                                        strip(sp.tertiary, 13., 3.)
                                    ]
                                    .spacing(7)
                                    .align_x(Alignment::Center)
                                )
                                .padding(10)
                                .style(sp.panel_style()),
                                column![
                                    row![strip(sp.accent, 13., 13.), strip(sp.muted, 54., 6.)]
                                        .spacing(7)
                                        .align_y(Alignment::Center),
                                    row![space().width(Fill), strip(sp.bubble_user, 48., 11.)],
                                    row![
                                        strip(sp.tertiary, 38., 5.),
                                        space().width(Fill),
                                        strip(sp.accent, 10., 10.)
                                    ]
                                    .align_y(Alignment::Center)
                                ]
                                .spacing(8)
                                .width(Fill)
                            ]
                            .spacing(14)
                            .align_y(Alignment::Center),
                        )
                        .padding([12, 15])
                        .width(Fill)
                        .style(move |_| container::Style {
                            background: Some(sp.app.into()),
                            border: iced::border::rounded(10),
                            ..Default::default()
                        });
                        line = line.push(
                            button(
                                column![
                                    preview,
                                    row![
                                        text(skin.label()).size(14.).font(SEMIBOLD).width(Fill),
                                        text(if skin.is_dark() { "Dark" } else { "Light" })
                                            .size(12.)
                                            .color(p.tertiary)
                                    ]
                                    .align_y(Alignment::Center)
                                ]
                                .spacing(10),
                            )
                            .padding(12)
                            .width(Length::FillPortion(1))
                            .style(p.skin_card_style(false))
                            .on_press(Message::SkinSelected(skin)),
                        );
                    }
                    rows = rows.push(line);
                }
                scrollable(rows).height(Fill).into()
            }
            SettingsSection::Spending => {
                let summary = self.usage.as_ref();
                let kpis = row![
                    kpi_card(
                        "Total Spend",
                        &format!("${:.4}", summary.map_or(0.0, |u| u.total_cost_usd)),
                        p
                    ),
                    kpi_card(
                        "Input Tokens",
                        &format!("{}", summary.map_or(0, |u| u.input_tokens)),
                        p
                    ),
                    kpi_card(
                        "Output Tokens",
                        &format!("{}", summary.map_or(0, |u| u.output_tokens)),
                        p
                    ),
                    kpi_card("Turns", &format!("{}", summary.map_or(0, |u| u.turns)), p),
                ]
                .spacing(10)
                .width(Fill);

                column![
                    kpis,
                    row![
                        text("Chart Mode:").size(13).color(p.muted),
                        pick_list(
                            &ChartKind::ALL[..],
                            Some(self.spend_chart.kind),
                            Message::SpendChartKindSelected
                        )
                        .text_size(12.5),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                    chart_widget(&self.spend_chart, p, 280.0),
                ]
                .spacing(12)
                .into()
            }
            SettingsSection::McpServers => {
                let mut col = Column::new().spacing(8).width(Fill);
                if self.mcp_servers.is_empty() {
                    col = col.push(
                        container(
                            text("No custom MCP servers registered yet.")
                                .size(13)
                                .color(p.muted),
                        )
                        .padding(14)
                        .width(Fill)
                        .style(p.card_style()),
                    );
                } else {
                    for s in &self.mcp_servers {
                        col = col.push(
                            container(
                                row![
                                    text(&s.name).size(14).color(p.ink).width(Fill),
                                    text(&s.transport).size(12).color(p.muted),
                                    container(
                                        text(if s.enabled { "Enabled" } else { "Disabled" })
                                            .size(11)
                                    )
                                    .padding([2, 8])
                                    .style(p.badge_style(
                                        if s.enabled { p.success } else { p.tertiary }
                                    )),
                                ]
                                .spacing(8),
                            )
                            .padding(12)
                            .width(Fill)
                            .style(p.card_style()),
                        );
                    }
                }
                scrollable(col).height(Fill).into()
            }
            SettingsSection::BotProfile => {
                let name = self
                    .selected_bot()
                    .map(|b| b.name.as_str())
                    .unwrap_or("(no bot selected)");
                container(
                    column![
                        text(format!("Editing Bot: {name}"))
                            .size(15)
                            .color(p.accent_text),
                        row![
                            text("Title")
                                .size(12.5)
                                .color(p.muted)
                                .width(Length::Fixed(100.0)),
                            text_input("Bot title", &self.profile_title_input)
                                .on_input(Message::ProfileTitleChanged)
                                .size(13)
                                .width(Fill),
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                        row![
                            text("Approval")
                                .size(12.5)
                                .color(p.muted)
                                .width(Length::Fixed(100.0)),
                            text_input("ask | edits | auto | full", &self.profile_mode_input)
                                .on_input(Message::ProfileModeChanged)
                                .size(13)
                                .width(Length::Fixed(200.0)),
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                        text("SOUL.md / System Instructions")
                            .size(12.5)
                            .color(p.muted),
                        container(
                            text_editor(&self.profile_soul_editor)
                                .font(Font::MONOSPACE)
                                .size(13)
                                .height(Length::Fixed(220.0))
                                .on_action(Message::ProfileSoulAction),
                        )
                        .padding(6)
                        .style(p.inset_style()),
                        button(text("Save Bot Profile").size(13))
                            .style(p.primary_button_style())
                            .on_press(Message::SaveBotProfilePressed),
                    ]
                    .spacing(10),
                )
                .padding(14)
                .width(Fill)
                .style(p.card_style())
                .into()
            }
        };

        container(
            column![
                row![
                    heading(
                        "Settings",
                        "Manage your workspace, tools and agent profiles.",
                        p
                    ),
                    row![
                        button(text("Refresh").size(12))
                            .padding([6, 12])
                            .style(p.subtle_button_style())
                            .on_press(Message::RefreshPressed),
                        button(
                            text(if self.all_paused {
                                "Resume All"
                            } else {
                                "Pause All"
                            })
                            .size(12)
                        )
                        .padding([6, 12])
                        .style(p.subtle_button_style())
                        .on_press(Message::TogglePauseAllPressed),
                        button(text("Stop All").size(12))
                            .padding([6, 12])
                            .style(p.danger_button_style())
                            .on_press(Message::EmergencyStopAllPressed),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                ]
                .align_y(Alignment::Center),
                sub_nav,
                hairline(p),
                body,
            ]
            .spacing(20)
            .max_width(1060.0)
            .height(Fill),
        )
        .padding([36, 32])
        .center_x(Fill)
        .width(Fill)
        .height(Fill)
        .into()
    }

    fn view_pairing(&self, p: SkinPalette) -> Element<'_, Message> {
        let mut sessions_col = Column::new().spacing(6).width(Fill);
        if self.sessions.is_empty() {
            sessions_col = sessions_col.push(
                text("No paired remote sessions active.")
                    .size(13)
                    .color(p.muted),
            );
        } else {
            for s in &self.sessions {
                sessions_col = sessions_col.push(
                    container(
                        row![
                            text(&s.label).size(13.5).color(p.ink).width(Fill),
                            text(s.scopes.join(", ")).size(12).color(p.accent_text),
                            text(&s.id).size(11).font(Font::MONOSPACE).color(p.tertiary),
                        ]
                        .spacing(8),
                    )
                    .padding(10)
                    .width(Fill)
                    .style(p.inset_style()),
                );
            }
        }

        column![
            text("Pairing Gate & Device Sessions").size(19).color(p.ink),
            container(
                column![
                    text("In-Process Pairing Code Validation (pairing-code-rs)")
                        .size(14)
                        .color(p.accent_text),
                    text_input("7KQ2-M9XD-H4TP", &self.pairing_input)
                        .on_input(Message::PairingInputChanged)
                        .size(14),
                    text(&self.pairing_feedback).size(13).color(p.ink),
                    row![
                        button(text("Generate New Pairing Code").size(13))
                            .style(p.primary_button_style())
                            .on_press(Message::GeneratePairingPressed),
                        text(
                            self.created_pairing_code
                                .as_deref()
                                .map(|c| format!("Active code: {c}"))
                                .unwrap_or_default()
                        )
                        .size(14)
                        .font(Font::MONOSPACE)
                        .color(p.success),
                    ]
                    .spacing(12)
                    .align_y(Alignment::Center),
                ]
                .spacing(10),
            )
            .padding(14)
            .width(Fill)
            .style(p.card_style()),
            container(
                column![
                    text(format!("Paired Sessions ({})", self.sessions.len()))
                        .size(14)
                        .color(p.accent_text),
                    sessions_col,
                ]
                .spacing(8),
            )
            .padding(14)
            .width(Fill)
            .style(p.card_style()),
        ]
        .spacing(12)
        .height(Fill)
        .into()
    }
}

fn kpi_card<'a>(label: &'a str, value: &str, p: SkinPalette) -> Element<'a, Message> {
    container(
        column![
            text(label).size(11.5).color(p.muted),
            text(value.to_owned()).size(18).color(p.ink),
        ]
        .spacing(4),
    )
    .padding(12)
    .width(Length::FillPortion(1))
    .style(p.card_style())
    .into()
}

/// Continuous auto-reconnecting SSE subscription (`GET /api/events`).
#[allow(clippy::ptr_arg)]
fn sse_stream(
    base_url: &String,
) -> std::pin::Pin<Box<dyn iced::futures::Stream<Item = SseSignal> + Send>> {
    let url = base_url.clone();
    Box::pin(iced::stream::channel(
        64,
        move |mut output: iced::futures::channel::mpsc::Sender<SseSignal>| async move {
            let client = BackendClient::new(url);
            loop {
                match client.open_sse_response().await {
                    Ok(resp) => {
                        let _ = output.send(SseSignal::Connected).await;
                        let mut stream = resp.bytes_stream();
                        let mut buf = String::new();
                        while let Some(chunk) = stream.next().await {
                            match chunk {
                                Ok(bytes) => {
                                    buf.push_str(&String::from_utf8_lossy(&bytes));
                                    while let Some(idx) = buf.find("\n\n") {
                                        let block = buf[..idx].to_owned();
                                        buf = buf[idx + 2..].to_owned();
                                        let data: String = block
                                            .lines()
                                            .filter_map(|line| line.strip_prefix("data:"))
                                            .map(str::trim)
                                            .collect::<Vec<_>>()
                                            .join("\n");
                                        if !data.is_empty()
                                            && let Ok(val) = serde_json::from_str::<Value>(&data)
                                        {
                                            let _ = output.send(SseSignal::Frame(val)).await;
                                        }
                                    }
                                }
                                Err(err) => {
                                    let _ =
                                        output.send(SseSignal::Disconnected(err.to_string())).await;
                                    break;
                                }
                            }
                        }
                    }
                    Err(err) => {
                        let _ = output.send(SseSignal::Disconnected(err)).await;
                    }
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_13_skins_have_valid_palettes_and_slug_roundtrip() {
        assert_eq!(SkinId::ALL.len(), 13);
        for skin in SkinId::ALL {
            let p = skin.palette();
            assert_eq!(SkinId::from_slug(skin.slug()), Some(skin));
            assert!(p.ink.a > 0.0);
            assert!(p.app.a > 0.0);
            assert!(p.accent.a > 0.0);
            let _theme = skin.iced_theme();
        }
    }

    #[test]
    fn in_process_wave0_pairing_and_approval_work_without_js() {
        let valid = classify_pairing_input_local("7KQ2-M9XD-H4TP").expect("pairing ok");
        assert_eq!(valid["kind"], "code");
        let wrong = classify_pairing_input_local("bad").expect("pairing check");
        assert_eq!(wrong["kind"], "wrong");
        assert_eq!(effective_approval_mode_local(None).unwrap(), "full");
        assert_eq!(effective_approval_mode_local(Some("ask")).unwrap(), "ask");
        assert_eq!(effective_approval_mode_local(Some("full")).unwrap(), "full");
    }

    #[test]
    fn desktop_app_switches_tabs_and_updates_rich_widgets() {
        let mut app = DesktopApp::new_with_url("http://127.0.0.1:8080".into());
        assert_eq!(app.active_tab, NavTab::Chat);
        assert_eq!(app.bot_style, BotStyle::Soft);
        let _ = app.update(Message::BotStyleSelected(BotStyle::Swift));
        assert_eq!(app.bot_style, BotStyle::Swift);
        assert_eq!(app.skin, SkinId::Midnight);
        let _ = app.update(Message::SelectTab(NavTab::DataSql));
        assert_eq!(app.active_tab, NavTab::DataSql);
        assert!(app.sql_sheet.show_chart);
        let _ = app.update(Message::Sql(SqlEvent::ToggleChart));
        assert!(!app.sql_sheet.show_chart);
        let _ = app.update(Message::Sql(SqlEvent::ToggleChart));
        assert!(app.sql_sheet.show_chart);
        let _ = app.update(Message::SelectTab(NavTab::AppsHtml));
        assert_eq!(app.active_tab, NavTab::AppsHtml);
        assert!(!app.html_dom.is_empty());
        let _ = app.update(Message::SelectTab(NavTab::RemoteScreen));
        assert_eq!(app.active_tab, NavTab::RemoteScreen);
    }
}
