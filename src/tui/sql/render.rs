//! Ratatui renderer for the independent SQL workspace.

use super::catalog::CatalogNodeKind;
use super::workspace::{Overlay, Pane, Workspace};
use crate::core::sql::statement::{self, Token, TokenKind};
use crate::core::util::display_cols;
use crate::tui::terminal::SizeCheck;
use ratatui::layout::{Alignment, Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const BG: Color = Color::Rgb(13, 15, 18);
const PANEL: Color = Color::Rgb(20, 23, 28);
const BORDER: Color = Color::Rgb(65, 72, 84);
const FOCUS: Color = Color::Rgb(104, 163, 255);
const TEXT: Color = Color::Rgb(224, 228, 236);
const MUTED: Color = Color::Rgb(132, 140, 154);
const WARN: Color = Color::Rgb(255, 190, 92);
const DANGER: Color = Color::Rgb(255, 112, 112);
const SELECT: Color = Color::Rgb(44, 72, 112);

#[derive(Debug, Clone, Copy)]
pub(crate) struct WorkbenchAreas {
    pub header: Rect,
    pub footer: Rect,
    pub catalog: Option<Rect>,
    pub editor: Option<Rect>,
    pub results: Option<Rect>,
}

pub(crate) fn workbench_areas(area: Rect, fullscreen: Option<Pane>) -> WorkbenchAreas {
    let shell = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(8),
        Constraint::Length(2),
    ])
    .split(area);
    let mut areas = WorkbenchAreas {
        header: shell[0],
        footer: shell[2],
        catalog: None,
        editor: None,
        results: None,
    };
    if let Some(pane) = fullscreen {
        match pane {
            Pane::Catalog => areas.catalog = Some(shell[1]),
            Pane::Editor => areas.editor = Some(shell[1]),
            Pane::Results => areas.results = Some(shell[1]),
        }
        return areas;
    }
    let horizontal = Layout::horizontal([Constraint::Percentage(29), Constraint::Percentage(71)])
        .split(shell[1]);
    let right = Layout::vertical([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(horizontal[1]);
    areas.catalog = Some(horizontal[0]);
    areas.editor = Some(right[0]);
    areas.results = Some(right[1]);
    areas
}

pub(crate) fn panel_inner(area: Rect) -> Rect {
    Block::default().borders(Borders::ALL).inner(area)
}

pub(crate) fn contains(area: Rect, column: u16, row: u16) -> bool {
    column >= area.x && column < area.right() && row >= area.y && row < area.bottom()
}

pub(crate) fn completion_area(area: Rect, workspace: &Workspace) -> Rect {
    let height = (workspace.completions.len().min(8) + 2) as u16;
    let width = 46u16.min(area.width.saturating_sub(4));
    let fallback = Rect::new(
        area.x + area.width.saturating_sub(width + 2),
        area.y + 3,
        width,
        height,
    );
    let Some(editor) = workbench_areas(area, workspace.fullscreen).editor else {
        return fallback;
    };
    let inner = panel_inner(editor);
    let buffer = workspace.buffers.active();
    let (line, column) = buffer.line_column();
    if line < workspace.editor_scroll {
        return fallback;
    }
    let line_width = buffer.lines().count().to_string().len() as u16;
    let cursor_x =
        inner.x + line_width + 3 + column.saturating_sub(workspace.editor_horizontal) as u16;
    let cursor_y = inner.y + (line - workspace.editor_scroll) as u16;
    let x = cursor_x.min(area.right().saturating_sub(width + 1));
    let y = if cursor_y.saturating_add(height + 1) < editor.bottom() {
        cursor_y + 1
    } else {
        cursor_y.saturating_sub(height)
    };
    Rect::new(x, y, width, height)
}

pub fn draw(frame: &mut Frame, workspace: &Workspace) {
    let area = frame.area();
    frame.render_widget(Block::default().style(Style::default().bg(BG)), area);
    let size = SizeCheck {
        width: area.width,
        height: area.height,
    };
    if !size.ok() {
        frame.render_widget(
            Paragraph::new(size.message())
                .alignment(Alignment::Center)
                .wrap(Wrap { trim: true }),
            area,
        );
        return;
    }
    let areas = workbench_areas(area, workspace.fullscreen);
    header(frame, workspace, areas.header);
    if let Some(area) = areas.catalog {
        catalog(frame, workspace, area);
    }
    if let Some(area) = areas.editor {
        editor(frame, workspace, area);
    }
    if let Some(area) = areas.results {
        results(frame, workspace, area);
    }
    footer(frame, workspace, areas.footer);
    if let Some(overlay) = &workspace.overlay {
        overlay_widget(frame, workspace, overlay, area);
    } else if !workspace.completions.is_empty() {
        completions(frame, workspace, area);
    }
}

fn header(frame: &mut Frame, workspace: &Workspace, area: Rect) {
    let endpoint = workspace.endpoint.as_ref();
    let kind = endpoint
        .map(|endpoint| {
            if endpoint.external {
                "EXTERNAL"
            } else {
                "MANAGED"
            }
        })
        .unwrap_or("CONNECTING");
    let access = endpoint
        .map(|endpoint| endpoint.access.label())
        .unwrap_or("WAIT");
    let label = endpoint
        .map(|endpoint| endpoint.label.as_str())
        .unwrap_or(workspace.source_key.as_str());
    let connection = if workspace.connected {
        "CONNECTED"
    } else {
        "DISCONNECTED"
    };
    let tls = endpoint
        .map(|endpoint| {
            if endpoint.tls_mode == crate::core::sql::TlsMode::Disable {
                "TLS OFF"
            } else {
                "TLS VERIFY"
            }
        })
        .unwrap_or("TLS WAIT");
    let style = if endpoint.is_some_and(|endpoint| {
        endpoint.external && endpoint.access == crate::core::sql::AccessMode::ReadWrite
    }) {
        Style::default().fg(DANGER).add_modifier(Modifier::BOLD)
    } else if access == "READ ONLY" {
        Style::default().fg(WARN).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(FOCUS).add_modifier(Modifier::BOLD)
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                " SQL WORKBENCH ",
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" {kind} · {access} "), style),
            Span::styled(
                format!(" {tls} "),
                Style::default()
                    .fg(if tls == "TLS OFF" { DANGER } else { MUTED })
                    .add_modifier(if tls == "TLS OFF" {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(format!(" {label} "), Style::default().fg(TEXT)),
            Span::styled(
                format!(" {connection} · TX {} ", workspace.transaction),
                Style::default().fg(MUTED),
            ),
        ]))
        .block(
            Block::default()
                .borders(Borders::BOTTOM)
                .border_style(Style::default().fg(BORDER)),
        ),
        area,
    );
}

fn panel(title: String, focused: bool) -> Block<'static> {
    Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if focused { FOCUS } else { BORDER }))
        .style(Style::default().bg(PANEL).fg(TEXT))
}

fn catalog(frame: &mut Frame, workspace: &Workspace, area: Rect) {
    let title = if workspace.catalog.loading {
        " Connections / Catalog · loading ".into()
    } else {
        " Connections / Catalog · F6 ".into()
    };
    let block = panel(title, workspace.focus == Pane::Catalog);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let nodes = workspace.catalog.nodes();
    let mut lines = Vec::new();
    if let Some(endpoint) = &workspace.endpoint {
        lines.push(Line::styled(
            format!(
                "● {} · {} · F7 manage",
                endpoint.label,
                endpoint.access.label()
            ),
            Style::default().fg(FOCUS).add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::styled(
            endpoint.redacted_url(),
            Style::default().fg(MUTED),
        ));
    } else {
        lines.push(Line::styled(
            "○ connecting · F7 manage",
            Style::default().fg(MUTED),
        ));
    }
    if let Some(error) = &workspace.catalog.error {
        lines.push(Line::styled(error.clone(), Style::default().fg(DANGER)));
    }
    for (index, node) in nodes
        .iter()
        .enumerate()
        .skip(workspace.catalog.offset)
        .take(inner.height as usize)
    {
        let marker = if node.expandable {
            if node.expanded {
                "▾"
            } else {
                "▸"
            }
        } else {
            " "
        };
        let kind = match node.kind {
            CatalogNodeKind::Schema => "schema",
            CatalogNodeKind::Relation(kind) => match kind {
                crate::core::sql::catalog::RelationKind::Table => "table",
                crate::core::sql::catalog::RelationKind::PartitionedTable => "partition",
                crate::core::sql::catalog::RelationKind::View => "view",
                crate::core::sql::catalog::RelationKind::MaterializedView => "matview",
                crate::core::sql::catalog::RelationKind::Sequence => "sequence",
            },
            CatalogNodeKind::Column => "column",
            CatalogNodeKind::PrimaryKey => "key",
            CatalogNodeKind::ForeignKey => "key",
        };
        let style = if index == workspace.catalog.cursor {
            Style::default().bg(SELECT).fg(TEXT)
        } else {
            Style::default().fg(TEXT)
        };
        lines.push(Line::styled(
            format!(
                "{}{} {}  {}",
                "  ".repeat(node.depth),
                marker,
                node.label,
                kind
            ),
            style,
        ));
    }
    if lines.is_empty() {
        lines.push(Line::styled(
            "catalog가 준비되는 동안 editor를 사용할 수 있습니다",
            Style::default().fg(MUTED),
        ));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn editor(frame: &mut Frame, workspace: &Workspace, area: Rect) {
    let buffer = workspace.buffers.active();
    let tabs = workspace
        .buffers
        .items
        .iter()
        .enumerate()
        .map(|(index, buffer)| {
            format!(
                "{}{} {}",
                if index == workspace.buffers.active {
                    "●"
                } else {
                    "○"
                },
                if buffer.dirty { "*" } else { "" },
                buffer.title
            )
        })
        .collect::<Vec<_>>()
        .join("  ");
    let block = panel(
        format!(" SQL Editor · {tabs} "),
        workspace.focus == Pane::Editor,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let tokens = statement::tokens(&buffer.text);
    let selection = workspace.current_selection();
    let mut lines = Vec::new();
    let mut start = 0usize;
    let line_count_width = buffer.lines().count().to_string().len();
    for (line_index, text) in buffer.text.split('\n').enumerate() {
        let end = start + text.len();
        if line_index >= workspace.editor_scroll && lines.len() < inner.height as usize {
            let mut spans = vec![Span::styled(
                format!("{:>width$} │ ", line_index + 1, width = line_count_width),
                Style::default().fg(MUTED),
            )];
            spans.extend(scroll_editor_line(
                styled_line(&buffer.text, start..end, &tokens, selection.clone()),
                workspace.editor_horizontal,
            ));
            lines.push(Line::from(spans));
        }
        start = end.saturating_add(1);
    }
    if lines.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("1 │ ", Style::default().fg(MUTED)),
            Span::raw(""),
        ]));
    }
    frame.render_widget(Paragraph::new(lines), inner);

    if workspace.focus == Pane::Editor && workspace.overlay.is_none() {
        let (line, column) = buffer.line_column();
        if line >= workspace.editor_scroll {
            let y = inner.y + (line - workspace.editor_scroll) as u16;
            let x = inner.x
                + line_count_width as u16
                + 3
                + column.saturating_sub(workspace.editor_horizontal) as u16;
            if x < inner.right() && y < inner.bottom() {
                frame.set_cursor_position(Position::new(x, y));
            }
        }
    }
}

fn styled_line(
    source: &str,
    line: Range<usize>,
    tokens: &[Token],
    selection: Option<Range<usize>>,
) -> Vec<Span<'static>> {
    if line.is_empty() {
        return vec![Span::raw("")];
    }
    let mut spans = Vec::new();
    let mut token_index = tokens.partition_point(|token| token.range.end <= line.start);
    let mut run: Option<(usize, Style)> = None;
    for (offset, grapheme) in source[line.clone()].grapheme_indices(true) {
        let start = line.start + offset;
        let end = start + grapheme.len();
        while token_index < tokens.len() && tokens[token_index].range.end <= start {
            token_index += 1;
        }
        let kind = tokens
            .get(token_index)
            .filter(|token| token.range.contains(&start))
            .map(|token| token.kind);
        let mut style = match kind {
            Some(TokenKind::Keyword) => Style::default()
                .fg(Color::Rgb(128, 185, 255))
                .add_modifier(Modifier::BOLD),
            Some(TokenKind::String) => Style::default().fg(Color::Rgb(174, 215, 130)),
            Some(TokenKind::Comment) => Style::default().fg(MUTED).add_modifier(Modifier::ITALIC),
            Some(TokenKind::Number) => Style::default().fg(Color::Rgb(224, 173, 255)),
            Some(TokenKind::Identifier) | Some(TokenKind::Symbol) | None => {
                Style::default().fg(TEXT)
            }
        };
        if selection
            .as_ref()
            .is_some_and(|selection| selection.start < end && selection.end > start)
        {
            style = style.bg(SELECT);
        }
        match run {
            Some((run_start, previous)) if previous != style => {
                spans.push(Span::styled(source[run_start..start].to_string(), previous));
                run = Some((start, style));
            }
            None => run = Some((start, style)),
            _ => {}
        }
    }
    if let Some((run_start, style)) = run {
        spans.push(Span::styled(source[run_start..line.end].to_string(), style));
    }
    spans
}

fn scroll_editor_line(mut spans: Vec<Span<'static>>, mut offset: usize) -> Vec<Span<'static>> {
    if offset == 0 {
        return spans;
    }
    let mut discarded = 0;
    for span in &mut spans {
        let mut start = span.content.len();
        let mut padding = 0;
        for (index, grapheme) in span.content.grapheme_indices(true) {
            let width = UnicodeWidthStr::width(grapheme);
            if offset < width {
                padding = width - offset;
                start = index + grapheme.len();
                offset = 0;
                break;
            }
            offset -= width;
            if offset == 0 {
                start = index + grapheme.len();
                break;
            }
        }
        if offset > 0 {
            discarded += 1;
            continue;
        }
        if start == span.content.len() && padding == 0 {
            discarded += 1;
        } else {
            let text = span.content.to_mut();
            text.replace_range(..start, "");
            for _ in 0..padding {
                text.insert(0, ' ');
            }
        }
        break;
    }
    drop(spans.drain(..discarded));
    spans
}

fn results(frame: &mut Frame, workspace: &Workspace, area: Rect) {
    let title = if workspace.results.running {
        format!(" Results · running {} ", spinner(workspace.tick))
    } else if workspace.results.tabs.is_empty() {
        " Results ".into()
    } else {
        format!(
            " Results · {}/{} ",
            workspace.results.active + 1,
            workspace.results.tabs.len()
        )
    };
    let block = panel(title, workspace.focus == Pane::Results);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let Some(tab) = workspace.results.active() else {
        frame.render_widget(
            Paragraph::new("F9 current/selection · F5 whole buffer")
                .style(Style::default().fg(MUTED)),
            inner,
        );
        return;
    };
    if let Some(error) = &tab.error {
        let detail = format!(
            "{}{}\n{}{}",
            error
                .sqlstate
                .as_ref()
                .map(|state| format!("[{state}] "))
                .unwrap_or_default(),
            error.message,
            error.detail.as_deref().unwrap_or(""),
            error
                .hint
                .as_ref()
                .map(|hint| format!("\nHint: {hint}"))
                .unwrap_or_default()
        );
        frame.render_widget(
            Paragraph::new(detail)
                .style(Style::default().fg(DANGER))
                .wrap(Wrap { trim: false }),
            inner,
        );
        return;
    }
    if tab.columns.is_empty() {
        frame.render_widget(
            Paragraph::new(format!(
                "command complete · {} rows · {} ms",
                tab.affected_rows.unwrap_or(0),
                tab.elapsed_ms.unwrap_or(0)
            )),
            inner,
        );
        return;
    }
    let cell_width = 18usize;
    let visible_columns = ((inner.width as usize + 2) / (cell_width + 3)).max(1);
    let start_column = workspace.results.column_offset;
    let end_column = (start_column + visible_columns).min(tab.columns.len());
    let columns = start_column..end_column;
    let mut lines = Vec::new();
    lines.push(Line::styled(
        columns
            .clone()
            .map(|index| fit(&tab.columns[index], cell_width))
            .collect::<Vec<_>>()
            .join(" │ "),
        Style::default().fg(FOCUS).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::styled(
        columns
            .clone()
            .map(|_| "─".repeat(cell_width))
            .collect::<Vec<_>>()
            .join("─┼─"),
        Style::default().fg(BORDER),
    ));
    let viewport = inner.height.saturating_sub(3) as usize;
    for (row_index, row) in tab
        .rows
        .iter()
        .enumerate()
        .skip(workspace.results.row_offset)
        .take(viewport)
    {
        let mut spans = Vec::new();
        for column in columns.clone() {
            if column > start_column {
                spans.push(Span::styled(" │ ", Style::default().fg(BORDER)));
            }
            let value = row
                .get(column)
                .and_then(|cell| cell.as_deref())
                .map(|value| fit(value, cell_width))
                .unwrap_or_else(|| fit("NULL", cell_width));
            let style = if row_index == workspace.results.row && column == workspace.results.column
            {
                Style::default().bg(SELECT).fg(TEXT)
            } else if row.get(column).is_some_and(Option::is_none) {
                Style::default().fg(MUTED).add_modifier(Modifier::ITALIC)
            } else {
                Style::default().fg(TEXT)
            };
            spans.push(Span::styled(value, style));
        }
        lines.push(Line::from(spans));
    }
    if tab.truncated {
        lines.push(Line::styled(
            "preview truncated · Ctrl+E streams full export",
            Style::default().fg(WARN),
        ));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn footer(frame: &mut Frame, workspace: &Workspace, area: Rect) {
    let hints = match workspace.focus {
        Pane::Catalog => "Click/scroll browse  Enter insert  r refresh  F10 fullscreen",
        Pane::Editor => "F9 run  F5 all  F4 format  Tab accept completion  Ctrl+N/W buffer",
        Pane::Results => "Click/scroll navigate  [ ] result  Enter detail  y copy  Ctrl+E export",
    };
    let rows = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).split(area);
    frame.render_widget(
        Paragraph::new(workspace.status.as_str()).style(Style::default().fg(
            if workspace.status.contains("실패") {
                DANGER
            } else {
                MUTED
            },
        )),
        rows[0],
    );
    frame.render_widget(
        Paragraph::new(format!("{hints}  ·  Esc close  ·  F8 history"))
            .style(Style::default().fg(MUTED)),
        rows[1],
    );
}

fn overlay_widget(frame: &mut Frame, workspace: &Workspace, overlay: &Overlay, area: Rect) {
    let rect = centered(
        area,
        70,
        match overlay {
            Overlay::History { .. } | Overlay::Connections { .. } => 70,
            Overlay::ProfileForm(_) => 86,
            Overlay::Message { .. } => 50,
            _ => 24,
        },
    );
    frame.render_widget(Clear, rect);
    let (title, body, danger): (String, String, bool) = match overlay {
        Overlay::Search(value) => (" Search ".into(), format!("/{value}"), false),
        Overlay::Goto(value) => (" Go to line ".into(), value.clone(), false),
        Overlay::Export(value) => (
            " Export full result ".into(),
            format!("Path: {value}\nThe query is streamed again; choose .csv, .json, or .jsonl."),
            false,
        ),
        Overlay::Password(value) => (
            " PostgreSQL password ".into(),
            format!(
                "{}\nEnter connect · Esc cancel",
                "•".repeat(value.chars().count())
            ),
            false,
        ),
        Overlay::ProfileTestPassword { input, .. } => (
            " Test connection password ".into(),
            format!(
                "{}\nEnter test · Esc back",
                "•".repeat(input.chars().count())
            ),
            false,
        ),
        Overlay::Message { title, body } => (format!(" {title} "), body.clone(), true),
        Overlay::History { cursor } => {
            let lines = workspace
                .history
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    format!(
                        "{} {}  {}  {} ms  {}",
                        if index == *cursor { "›" } else { " " },
                        entry.executed_at.format("%m-%d %H:%M:%S"),
                        entry.profile_label,
                        entry.elapsed_ms,
                        entry
                            .query_text
                            .as_deref()
                            .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
                            .unwrap_or_else(|| "(text disabled)".into())
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            (" Query history · Enter opens buffer ".into(), lines, false)
        }
        Overlay::Connections { cursor } => {
            let body = if workspace.profiles.is_empty() {
                "저장된 외부 connection이 없습니다.\n\nn 새 connection · Esc 닫기".into()
            } else {
                workspace
                    .profiles
                    .iter()
                    .enumerate()
                    .map(|(index, profile)| {
                        format!(
                            "{} {:<20} {}:{}/{}  {}  {}  secret:{}",
                            if index == *cursor { "›" } else { " " },
                            profile.name,
                            profile.host,
                            profile.port,
                            profile.database,
                            profile.tls_mode.as_str(),
                            profile.access_mode.label(),
                            if profile.credential_ref.is_some() {
                                "vault"
                            } else {
                                "prompt"
                            }
                        )
                    })
                    .chain(std::iter::once(
                        "\nEnter open · n new · e edit · t test · x delete · Esc close".into(),
                    ))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            (" SQL Connections · F7 ".into(), body, false)
        }
        Overlay::ProfileForm(form) => {
            let values = [
                ("Name", form.name.clone()),
                ("Host", form.host.clone()),
                ("Port", form.port.clone()),
                ("Database", form.database.clone()),
                ("Username", form.username.clone()),
                ("TLS", form.tls_mode.as_str().into()),
                ("Default access", form.access_mode.label().into()),
                ("Root CA", form.root_ca_path.clone()),
                (
                    "Store password",
                    if form.store_password { "yes" } else { "no" }.into(),
                ),
                (
                    "Password",
                    if form.password.is_empty() {
                        if form.existing_secret {
                            "(unchanged vault secret)".into()
                        } else {
                            "(prompt when opened)".into()
                        }
                    } else {
                        "•".repeat(form.password.chars().count())
                    },
                ),
                (
                    "History text",
                    if form.history_text { "yes" } else { "no" }.into(),
                ),
                ("Preview rows", form.preview_rows.clone()),
            ];
            let mut body = values
                .into_iter()
                .enumerate()
                .map(|(index, (label, value))| {
                    format!(
                        "{} {:<16} {}",
                        if index == form.focus { "›" } else { " " },
                        label,
                        value
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            body.push_str("\n\nTab field · Space toggle · Ctrl+S test and save · Esc back");
            if form.tls_mode == crate::core::sql::TlsMode::Disable {
                body.push_str(
                    "\nWARNING: TLS is disabled; credentials and queries may be exposed.",
                );
            }
            (
                if form.editing.is_some() {
                    " Edit SQL Connection ".into()
                } else {
                    " New SQL Connection ".into()
                },
                body,
                form.tls_mode == crate::core::sql::TlsMode::Disable,
            )
        }
        Overlay::ConfirmForgetProfile { cursor } => (
            " Delete SQL Connection ".into(),
            format!(
                "Delete {} and its stored password? y / n",
                workspace
                    .profiles
                    .get(*cursor)
                    .map(|profile| profile.name.as_str())
                    .unwrap_or("this connection")
            ),
            true,
        ),
        Overlay::ConfirmReconnect => (
            " Reconnect ".into(),
            "The open transaction will be lost. Start a new session? y / n".into(),
            true,
        ),
        Overlay::ConfirmCloseBuffer => (
            " Unsaved buffer ".into(),
            "Discard this buffer? y / n".into(),
            true,
        ),
        Overlay::ConfirmExitTransaction => (
            " Open transaction ".into(),
            "Rollback the open transaction and close workspace? y / n".into(),
            true,
        ),
    };
    frame.render_widget(
        Paragraph::new(body)
            .block(panel(title, true))
            .style(Style::default().fg(if danger { WARN } else { TEXT }))
            .wrap(Wrap { trim: false }),
        rect,
    );
}

fn completions(frame: &mut Frame, workspace: &Workspace, area: Rect) {
    let rect = completion_area(area, workspace);
    frame.render_widget(Clear, rect);
    let lines = workspace
        .completions
        .iter()
        .enumerate()
        .take(8)
        .map(|(index, item)| {
            Line::styled(
                format!("{}  {:?}", item.label, item.kind),
                if index == workspace.completion_index {
                    Style::default().bg(SELECT).fg(TEXT)
                } else {
                    Style::default().fg(TEXT)
                },
            )
        })
        .collect::<Vec<_>>();
    frame.render_widget(
        Paragraph::new(lines).block(panel(
            " Autocomplete · ↑↓ choose · Tab/Enter insert ".into(),
            true,
        )),
        rect,
    );
}

fn centered(area: Rect, width_percent: u16, height_percent: u16) -> Rect {
    let vertical = Layout::vertical([
        Constraint::Percentage((100 - height_percent) / 2),
        Constraint::Percentage(height_percent),
        Constraint::Percentage((100 - height_percent) / 2),
    ])
    .split(area);
    Layout::horizontal([
        Constraint::Percentage((100 - width_percent) / 2),
        Constraint::Percentage(width_percent),
        Constraint::Percentage((100 - width_percent) / 2),
    ])
    .split(vertical[1])[1]
}

fn fit(value: &str, width: usize) -> String {
    let value = value.replace('\n', "↵").replace('\r', "");
    if display_cols(&value) <= width {
        return format!("{value:<width$}");
    }
    let mut output = String::new();
    for ch in value.chars() {
        if display_cols(&output) + unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0) + 1
            > width
        {
            break;
        }
        output.push(ch);
    }
    output.push('…');
    output
}

fn spinner(tick: usize) -> &'static str {
    ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"][tick % 10]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workbench_areas_match_rendered_panes_and_fullscreen() {
        let area = Rect::new(0, 0, 120, 40);
        let normal = workbench_areas(area, None);
        assert!(normal.catalog.is_some());
        assert!(normal.editor.is_some());
        assert!(normal.results.is_some());
        assert!(contains(normal.editor.unwrap(), 80, 10));

        let fullscreen = workbench_areas(area, Some(Pane::Results));
        assert!(fullscreen.catalog.is_none());
        assert!(fullscreen.editor.is_none());
        assert_eq!(fullscreen.results, Some(Rect::new(0, 2, 120, 36)));
    }

    #[test]
    fn editor_renders_and_scrolls_whole_graphemes_by_cell_width() {
        let text = "e\u{301}👨‍👩‍👧‍👦한a";
        let tokens = statement::tokens(text);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(12, 1)).unwrap();
        let spans = styled_line(text, 0..text.len(), &tokens, None);
        terminal
            .draw(|frame| {
                let area = frame.area();
                frame.render_widget(Paragraph::new(Line::from(spans)), area);
            })
            .unwrap();
        let screen = terminal.backend().buffer();
        assert_eq!(screen.cell((0, 0)).unwrap().symbol(), "e\u{301}");
        assert_eq!(screen.cell((1, 0)).unwrap().symbol(), "👨‍👩‍👧‍👦");
        assert_eq!(screen.cell((3, 0)).unwrap().symbol(), "한");
        assert_eq!(screen.cell((5, 0)).unwrap().symbol(), "a");

        let spans = scroll_editor_line(styled_line(text, 0..text.len(), &tokens, None), 2);
        terminal
            .draw(|frame| {
                let area = frame.area();
                frame.render_widget(Paragraph::new(Line::from(spans)), area);
            })
            .unwrap();
        let screen = terminal.backend().buffer();
        assert_eq!(screen.cell((0, 0)).unwrap().symbol(), " ");
        assert_eq!(screen.cell((1, 0)).unwrap().symbol(), "한");
        assert_eq!(screen.cell((3, 0)).unwrap().symbol(), "a");
    }
}
