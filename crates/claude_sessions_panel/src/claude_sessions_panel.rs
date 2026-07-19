//! A dock panel that lists running Claude Code sessions with live usage.
//!
//! All data is read from the local Claude Code state on disk and refreshed on a
//! timer: session descriptors in `~/.claude/sessions/<pid>.json`, per-project
//! usage in `~/.claude.json`, and the account rate-limit meter in the same file.

use anyhow::Result;
use gpui::{
    Action, Anchor, AsyncWindowContext, ClipboardItem, DismissEvent, Entity, EventEmitter,
    FocusHandle, Focusable, MouseButton, MouseDownEvent, Point, Render, Subscription, Task,
    WeakEntity, actions, anchored, deferred,
};
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use ui::{ContextMenu, prelude::*};
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

actions!(
    claude_sessions_panel,
    [
        /// Toggles focus on the Claude Sessions panel.
        ToggleFocus
    ]
);

const CLAUDE_SESSIONS_PANEL_KEY: &str = "ClaudeSessionsPanel";
const REFRESH_INTERVAL: Duration = Duration::from_secs(2);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<ClaudeSessionsPanel>(window, cx);
        });
    })
    .detach();
}

/// The raw descriptor written by Claude Code for each running session.
#[derive(Debug, Clone, Deserialize)]
struct SessionFile {
    pid: u32,
    #[serde(rename = "sessionId")]
    session_id: String,
    cwd: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    status: String,
}

/// A session enriched with liveness and per-project usage, ready to render.
#[derive(Debug, Clone)]
struct SessionRow {
    pid: u32,
    session_id: String,
    cwd: String,
    name: String,
    status: String,
    alive: bool,
    model: Option<String>,
    cost: f64,
    total_tokens: u64,
    /// Whether this session is the one the project's usage figures describe.
    is_current_session: bool,
    transcript_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
struct AccountMeter {
    five_hour: Option<f64>,
    seven_day: Option<f64>,
}

#[derive(Default)]
struct ProjectUsage {
    model: Option<String>,
    cost: f64,
    total_tokens: u64,
    last_session_id: Option<String>,
}

pub struct ClaudeSessionsPanel {
    focus_handle: FocusHandle,
    position: DockPosition,
    sessions: Vec<SessionRow>,
    meter: AccountMeter,
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    _refresh_task: Task<()>,
}

impl ClaudeSessionsPanel {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> Result<Entity<Self>> {
        workspace.update_in(&mut cx, |_workspace, window, cx| cx.new(|cx| Self::new(window, cx)))
    }

    fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let executor = cx.background_executor().clone();
        let refresh_task = cx.spawn(async move |this, cx| {
            loop {
                let (sessions, meter) = executor.spawn(async { load_state() }).await;
                let updated = this.update(cx, |this, cx| {
                    this.sessions = sessions;
                    this.meter = meter;
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
                executor.timer(REFRESH_INTERVAL).await;
            }
        });

        Self {
            focus_handle: cx.focus_handle(),
            position: DockPosition::Right,
            sessions: Vec::new(),
            meter: AccountMeter::default(),
            context_menu: None,
            _refresh_task: refresh_task,
        }
    }

    fn deploy_context_menu(
        &mut self,
        session: SessionRow,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cwd = session.cwd.clone();
        let session_id = session.session_id.clone();
        let pid = session.pid;
        let transcript = session.transcript_path.clone();

        let context_menu = ContextMenu::build(window, cx, move |menu, _window, _cx| {
            let mut menu = menu
                .entry("Open cwd", None, move |_, cx| cx.reveal_path(Path::new(&cwd)))
                .entry("Copy Session ID", None, move |_, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(session_id.clone()))
                });
            if let Some(path) = transcript {
                menu = menu.entry("Open Transcript", None, move |_, cx| {
                    cx.open_with_system(&path)
                });
            }
            menu.separator()
                .entry("Kill Process", None, move |_, _| kill_process(pid))
        });

        window.focus(&context_menu.focus_handle(cx), cx);
        let subscription = cx.subscribe(&context_menu, |this, _, _: &DismissEvent, cx| {
            this.context_menu.take();
            cx.notify();
        });
        self.context_menu = Some((context_menu, position, subscription));
        cx.notify();
    }

    fn render_header(&self, cx: &Context<Self>) -> impl IntoElement {
        let live = self.sessions.iter().filter(|session| session.alive).count();
        v_flex()
            .p_3()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(Label::new("Claude Sessions").size(LabelSize::Large))
                    .child(
                        Label::new(format!("{live} live"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .child(self.render_meter("5-hour limit", self.meter.five_hour, cx))
            .child(self.render_meter("7-day limit", self.meter.seven_day, cx))
    }

    fn render_meter(
        &self,
        label: &'static str,
        value: Option<f64>,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let pct = value.unwrap_or(0.0).clamp(0.0, 100.0);
        let fill = if pct >= 85.0 {
            Color::Error
        } else if pct >= 60.0 {
            Color::Warning
        } else {
            Color::Success
        };
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .justify_between()
                    .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
                    .child(
                        Label::new(match value {
                            Some(_) => format!("{pct:.0}%"),
                            None => "—".to_string(),
                        })
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    ),
            )
            .child(
                div()
                    .h(px(6.))
                    .w_full()
                    .rounded_full()
                    .bg(cx.theme().colors().element_background)
                    .child(
                        div()
                            .h_full()
                            .w(relative(pct as f32 / 100.0))
                            .rounded_full()
                            .bg(fill.color(cx)),
                    ),
            )
    }

    fn render_session(&self, session: SessionRow, cx: &mut Context<Self>) -> AnyElement {
        let border = cx.theme().colors().border;
        let surface = cx.theme().colors().surface_background;
        let hover = cx.theme().colors().element_hover;
        let accent = Color::Accent.color(cx);
        let status_color = status_color(&session.status, session.alive);
        let status_text = if session.alive {
            session.status.clone()
        } else {
            "dead".to_string()
        };

        v_flex()
            .id(SharedString::from(format!("claude-session-{}", session.pid)))
            .p_2()
            .gap_1()
            .rounded_md()
            .border_1()
            .border_color(border)
            .bg(surface)
            .when(session.is_current_session, |this| this.border_color(accent))
            .hover(|this| this.bg(hover))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener({
                    let session = session.clone();
                    move |this, event: &MouseDownEvent, window, cx| {
                        this.deploy_context_menu(session.clone(), event.position, window, cx);
                    }
                }),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(
                        Icon::new(IconName::Circle)
                            .size(IconSize::XSmall)
                            .color(status_color),
                    )
                    .child(Label::new(row_name(&session)).single_line())
                    .child(div().flex_1())
                    .when_some(session.model.clone(), |this, model| {
                        this.child(
                            Label::new(pretty_model(&model))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                    }),
            )
            .child(
                Label::new(shorten_path(&session.cwd))
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .single_line(),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Label::new(status_text)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(div().flex_1())
                    .child(
                        Label::new(format!("${:.2}", session.cost))
                            .size(LabelSize::XSmall)
                            .color(Color::Success),
                    )
                    .child(
                        Label::new(format_tokens(session.total_tokens))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    ),
            )
            .into_any_element()
    }
}

impl Focusable for ClaudeSessionsPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for ClaudeSessionsPanel {}

impl Panel for ClaudeSessionsPanel {
    fn persistent_name() -> &'static str {
        "ClaudeSessionsPanel"
    }

    fn panel_key() -> &'static str {
        CLAUDE_SESSIONS_PANEL_KEY
    }

    fn position(&self, _: &Window, _: &App) -> DockPosition {
        self.position
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(position, DockPosition::Left | DockPosition::Right)
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        self.position = position;
        cx.notify();
    }

    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(360.)
    }

    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::Sparkle)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Claude Sessions")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn starts_open(&self, _: &Window, _: &App) -> bool {
        true
    }

    fn activation_priority(&self) -> u32 {
        8
    }
}

impl Render for ClaudeSessionsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sessions = self.sessions.clone();
        let is_empty = sessions.is_empty();
        v_flex()
            .key_context("ClaudeSessionsPanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().panel_background)
            .child(self.render_header(cx))
            .child(
                v_flex()
                    .id("claude-sessions-list")
                    .flex_1()
                    .overflow_y_scroll()
                    .p_2()
                    .gap_2()
                    .when(is_empty, |this| {
                        this.child(
                            div().p_4().child(
                                Label::new("No Claude sessions running").color(Color::Muted),
                            ),
                        )
                    })
                    .children(
                        sessions
                            .into_iter()
                            .map(|session| self.render_session(session, cx)),
                    ),
            )
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .anchor(Anchor::TopLeft)
                        .child(menu.clone()),
                )
                .with_priority(3)
            }))
    }
}

/// Reads the on-disk Claude Code state. Runs on a background thread.
fn load_state() -> (Vec<SessionRow>, AccountMeter) {
    let home = paths::home_dir();

    let claude_json: Option<serde_json::Value> = std::fs::read(home.join(".claude.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());

    let meter = claude_json.as_ref().map(parse_meter).unwrap_or_default();

    let mut files: Vec<SessionFile> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(home.join(".claude/sessions")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            if let Some(session) = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<SessionFile>(&bytes).ok())
            {
                files.push(session);
            }
        }
    }

    // Confirm liveness by refreshing only the pids we care about.
    let pids: Vec<Pid> = files.iter().map(|session| Pid::from_u32(session.pid)).collect();
    let mut system = System::new();
    if !pids.is_empty() {
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&pids),
            true,
            ProcessRefreshKind::nothing(),
        );
    }

    let projects = claude_json
        .as_ref()
        .and_then(|value| value.get("projects"))
        .and_then(|value| value.as_object());

    let mut rows: Vec<SessionRow> = files
        .into_iter()
        .map(|file| {
            let alive = system.process(Pid::from_u32(file.pid)).is_some();
            let usage = projects
                .and_then(|projects| projects.get(&file.cwd))
                .map(parse_usage)
                .unwrap_or_default();
            let is_current_session = usage
                .last_session_id
                .as_deref()
                .is_some_and(|id| id == file.session_id);
            let transcript_path = transcript_path_for(home, &file.cwd, &file.session_id);
            SessionRow {
                pid: file.pid,
                session_id: file.session_id,
                cwd: file.cwd,
                name: file.name,
                status: file.status,
                alive,
                model: usage.model,
                cost: usage.cost,
                total_tokens: usage.total_tokens,
                is_current_session,
                transcript_path,
            }
        })
        .collect();

    // Live sessions first, then alphabetically by name.
    rows.sort_by(|a, b| b.alive.cmp(&a.alive).then_with(|| a.name.cmp(&b.name)));

    (rows, meter)
}

fn parse_usage(project: &serde_json::Value) -> ProjectUsage {
    let uint = |key: &str| project.get(key).and_then(|value| value.as_u64()).unwrap_or(0);
    ProjectUsage {
        model: project
            .get("lastModelUsage")
            .and_then(|value| value.as_object())
            .and_then(|models| models.keys().next().cloned()),
        cost: project.get("lastCost").and_then(|value| value.as_f64()).unwrap_or(0.0),
        total_tokens: uint("lastTotalInputTokens")
            + uint("lastTotalOutputTokens")
            + uint("lastTotalCacheReadInputTokens")
            + uint("lastTotalCacheCreationInputTokens"),
        last_session_id: project
            .get("lastSessionId")
            .and_then(|value| value.as_str())
            .map(str::to_string),
    }
}

fn parse_meter(claude_json: &serde_json::Value) -> AccountMeter {
    let utilization = claude_json
        .get("cachedUsageUtilization")
        .and_then(|value| value.get("utilization"));
    let read = |key: &str| {
        utilization
            .and_then(|util| util.get(key))
            .and_then(|window| window.get("utilization"))
            .and_then(|value| value.as_f64())
    };
    AccountMeter {
        five_hour: read("five_hour"),
        seven_day: read("seven_day"),
    }
}

/// The transcript lives at `~/.claude/projects/<encoded cwd>/<sessionId>.jsonl`,
/// where every `/` and `.` in the cwd is replaced with `-`.
fn transcript_path_for(home: &Path, cwd: &str, session_id: &str) -> Option<PathBuf> {
    let encoded: String = cwd
        .chars()
        .map(|c| if c == '/' || c == '.' { '-' } else { c })
        .collect();
    let path = home
        .join(".claude/projects")
        .join(encoded)
        .join(format!("{session_id}.jsonl"));
    path.exists().then_some(path)
}

fn kill_process(pid: u32) {
    let pid = Pid::from_u32(pid);
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing(),
    );
    if let Some(process) = system.process(pid) {
        process.kill();
    }
}

fn status_color(status: &str, alive: bool) -> Color {
    if !alive {
        return Color::Muted;
    }
    match status {
        "busy" => Color::Success,
        "idle" => Color::Info,
        "shell" => Color::Warning,
        _ => Color::Accent,
    }
}

fn row_name(session: &SessionRow) -> String {
    let name = session.name.replace('\n', " ");
    let name = name.trim();
    if name.is_empty() {
        return format!("pid {}", session.pid);
    }
    if name.chars().count() > 60 {
        let truncated: String = name.chars().take(60).collect();
        format!("{truncated}…")
    } else {
        name.to_string()
    }
}

fn shorten_path(path: &str) -> String {
    if let Some(home) = paths::home_dir().to_str() {
        if let Some(rest) = path.strip_prefix(home) {
            return format!("~{rest}");
        }
    }
    path.to_string()
}

fn pretty_model(model: &str) -> String {
    model
        .strip_prefix("claude-")
        .unwrap_or(model)
        .split('[')
        .next()
        .unwrap_or(model)
        .to_string()
}

fn format_tokens(total: u64) -> String {
    if total >= 1_000_000 {
        format!("{:.1}M tok", total as f64 / 1_000_000.0)
    } else if total >= 1_000 {
        format!("{:.1}K tok", total as f64 / 1_000.0)
    } else {
        format!("{total} tok")
    }
}
