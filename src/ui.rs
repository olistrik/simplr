//! Rendering. The timeline is a grid of 15-minute rows, two lines each, with
//! entries drawn as blocks over them; overlapping entries get side-by-side
//! lanes. Entry edges snap to the nearest line, and the grid only stretches
//! where an entry wouldn't otherwise get two lines (see `TimeScale`).

use chrono::{Datelike, Duration, Local, NaiveDate, NaiveDateTime, Timelike};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{App, Focus, Hit, Role, Selection, monday_of};
use crate::gitlab::{self, MergeRequest};
use crate::simplicate::Hour;
use crate::tools::{Change, Proposal};

const SLOT: i64 = 15;
/// Terminal lines per 15-minute slot, and the fewest an entry gets, so even the
/// shortest has room for its header and the start of its note.
const ROW_LINES: usize = 2;
const PALETTE: [Color; 8] = [
    Color::Rgb(122, 162, 247),
    Color::Rgb(158, 206, 106),
    Color::Rgb(224, 175, 104),
    Color::Rgb(187, 154, 247),
    Color::Rgb(125, 207, 255),
    Color::Rgb(247, 118, 142),
    Color::Rgb(115, 218, 202),
    Color::Rgb(255, 158, 100),
];
const SPINNER: [&str; 4] = ["◐", "◓", "◑", "◒"];

fn service_color(name: &str) -> Color {
    let h = name.bytes().fold(5381u32, |h, b| h.wrapping_mul(33) ^ b as u32);
    PALETTE[h as usize % PALETTE.len()]
}

fn hit(app: &App, area: Rect, h: Hit) {
    app.hits.borrow_mut().push((area, h));
}

fn pane(app: &App, area: Rect) {
    app.panes.borrow_mut().push(area);
}

/// Row `i` of `area`.
fn row_of(area: Rect, i: usize) -> Rect {
    Rect {
        y: area.y + i as u16,
        height: 1,
        ..area
    }
}

/// The selected cells' text, a line per row, trailing blanks dropped.
pub fn selected_text(buf: &Buffer, sel: &Selection) -> String {
    let (a, b) = sel.ordered();
    let mut lines = Vec::new();
    for y in a.y..=b.y {
        let line: String = (sel.area.x..sel.area.right())
            .filter(|&x| sel.contains(Position::new(x, y)))
            .map(|x| buf[(x, y)].symbol())
            .collect();
        lines.push(line.trim_end().to_string());
    }
    lines.join("\n")
}

pub fn draw(f: &mut Frame, app: &App) {
    app.hits.borrow_mut().clear();
    app.panes.borrow_mut().clear();
    draw_panes(f, app);
    if let Some(sel) = &app.selection {
        let buf = f.buffer_mut();
        let area = sel.area.intersection(buf.area);
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                if sel.contains(Position::new(x, y)) {
                    buf[(x, y)].modifier.insert(Modifier::REVERSED);
                }
            }
        }
    }
}

/// The timeline's width, in columns, for a `split` of `width`.
pub fn timeline_width(width: u16, split: f64) -> u16 {
    (width as f64 * split).round() as u16
}

fn draw_panes(f: &mut Frame, app: &App) {
    let [week, body, status] =
        Layout::vertical([Constraint::Length(2), Constraint::Min(5), Constraint::Length(1)]).areas(f.area());
    app.body_area.set(body);
    let [timeline, chat] = Layout::horizontal([
        Constraint::Length(timeline_width(body.width, app.split)),
        Constraint::Min(0),
    ])
    .areas(body);
    draw_week(f, app, week);
    draw_timeline(f, app, timeline);
    // Tickets get up to 10 rows and MRs up to 8, each never more than about a
    // third (a quarter for MRs) of the column.
    let ticket_h = if app.has_plane() {
        (app.pane_tickets().len().clamp(1, 10) as u16 + 2)
            .min(chat.height / 3)
            .max(3)
    } else {
        0
    };
    let mr_h = if app.has_gitlab() {
        let n = app.mrs.as_ref().and_then(|r| r.as_ref().ok()).map_or(1, Vec::len);
        (n.clamp(1, 8) as u16 + 2).min(chat.height / 4).max(3)
    } else {
        0
    };
    let [tickets, mrs, chat] = Layout::vertical([
        Constraint::Length(ticket_h),
        Constraint::Length(mr_h),
        Constraint::Min(5),
    ])
    .areas(chat);
    if app.has_plane() {
        draw_tickets(f, app, tickets);
    }
    if app.has_gitlab() {
        draw_mrs(f, app, mrs);
    }
    draw_chat(f, app, chat);
    draw_status(f, app, status);
}

fn draw_tickets(f: &mut Frame, app: &App, area: Rect) {
    let all = app.pane_tickets();
    let h = area.height.saturating_sub(2) as usize;
    let max_scroll = all.len().saturating_sub(h);
    app.tickets_max_scroll.set(max_scroll);
    let skip = app.tickets_scroll.min(max_scroll);
    let rows = &all[skip..(skip + h).min(all.len())];
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(if area.width > 60 {
            " Tickets · ● assigned · hours in last 60 days "
        } else {
            " Tickets "
        });
    // How far down the list the pane shows: the last row in view, of all of them.
    if !all.is_empty() {
        block = block.title_bottom(Line::from(format!(" {} / {} ", skip + rows.len(), all.len())).right_aligned());
    }
    let inner = block.inner(area);
    f.render_widget(block, area);
    pane(app, inner);
    app.tickets_area.set(inner);
    for (i, (t, _)) in rows.iter().enumerate() {
        let url = app.ticket_url(&t.key);
        hit(
            app,
            row_of(inner, i),
            Hit::Insert {
                text: t.key.clone(),
                url,
            },
        );
    }

    let lines: Vec<Line> = match &app.plane_data {
        None => vec![Line::from(" loading from Plane...".dark_gray())],
        Some(Err(e)) => vec![Line::from(Span::styled(
            format!(" {e}"),
            Style::default().fg(Color::Red),
        ))],
        Some(Ok(_)) if all.is_empty() => vec![Line::from(" nothing open".dark_gray())],
        Some(Ok(_)) => {
            let key_w = all.iter().map(|(t, _)| t.key.width()).max().unwrap_or(7);
            let full_state_w = all.iter().map(|(t, _)| t.state.width()).max().unwrap_or(8).min(16);
            // When the pane is narrow, the state shrinks to a colored mark so titles stay readable.
            let fixed = 1 + 2 + key_w + 1 + 6 + 1;
            let compact = (inner.width as usize) < fixed + full_state_w + 1 + 30;
            let state_w = if compact { 1 } else { full_state_w };
            rows.iter()
                .map(|(t, tracked)| {
                    let state_color = match t.state_group.as_str() {
                        "started" => Color::Yellow,
                        "triage" => Color::Magenta,
                        "unstarted" => Color::Gray,
                        _ => Color::DarkGray,
                    };
                    let hours = tracked
                        .map(|tr| format!("{:.2}h", tr.minutes as f64 / 60.0))
                        .unwrap_or_default();
                    let mine = if app.is_mine(t) { "●" } else { " " };
                    let used = fixed + state_w + 1;
                    let title_w = (inner.width as usize).saturating_sub(used);
                    Line::from(vec![
                        Span::styled(format!(" {mine} "), Style::default().fg(Color::Cyan)),
                        Span::styled(format!("{:<key_w$} ", t.key), Style::default().bold()),
                        Span::styled(format!("{hours:>6} "), Style::default().fg(Color::Green)),
                        Span::styled(
                            if compact {
                                "▪ ".to_string()
                            } else {
                                fit(&t.state, state_w) + " "
                            },
                            Style::default().fg(state_color),
                        ),
                        Span::raw(fit(&t.title, title_w)),
                    ])
                })
                .collect()
        }
    };
    f.render_widget(Paragraph::new(lines), inner);
}

/// A short word for GitLab's `detailed_merge_status`, and its color.
fn merge_status(mr: &MergeRequest) -> (String, Color) {
    if mr.draft {
        return ("draft".into(), Color::DarkGray);
    }
    match mr.merge_status.as_str() {
        "mergeable" => ("ready".into(), Color::Green),
        "conflict" | "broken_status" => ("conflict".into(), Color::Red),
        "need_rebase" => ("rebase".into(), Color::Red),
        "requested_changes" => ("changes".into(), Color::Red),
        "ci_must_pass" | "ci_still_running" => ("pipeline".into(), Color::Yellow),
        "not_approved" | "approvals_syncing" => ("approval".into(), Color::Yellow),
        "discussions_not_resolved" => ("threads".into(), Color::Yellow),
        "checking" | "unchecked" | "preparing" => ("checking".into(), Color::DarkGray),
        other => (other.replace('_', " "), Color::DarkGray),
    }
}

fn draw_mrs(f: &mut Frame, app: &App, area: Rect) {
    let loading = if app.mrs_loading && app.mrs.is_some() {
        format!(" {}", SPINNER[app.spinner % 4])
    } else {
        String::new()
    };
    let n = app.mrs.as_ref().and_then(|r| r.as_ref().ok()).map_or(0, Vec::len);
    let h = area.height.saturating_sub(2) as usize;
    let max_scroll = n.saturating_sub(h);
    app.mrs_max_scroll.set(max_scroll);
    let skip = app.mrs_scroll.min(max_scroll);
    let shown = skip..(skip + h).min(n);
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(if area.width > 60 {
            format!(" Merge requests · ● mine · ◆ assigned · ◇ reviewing{loading} ")
        } else {
            format!(" MRs{loading} ")
        });
    // As for tickets: the last row in view, of all of them.
    if n > 0 {
        block = block.title_bottom(Line::from(format!(" {} / {n} ", shown.end)).right_aligned());
    }
    let inner = block.inner(area);
    f.render_widget(block, area);
    pane(app, inner);
    app.mrs_area.set(inner);
    if let Some(Ok(mrs)) = &app.mrs {
        for (row, i) in shown.clone().enumerate() {
            let mr = &mrs[i];
            hit(
                app,
                row_of(inner, row),
                Hit::Insert {
                    text: mr.handle(),
                    url: mr.web_url.clone(),
                },
            );
        }
    }

    let lines: Vec<Line> = match &app.mrs {
        None => vec![Line::from(" loading from GitLab...".dark_gray())],
        Some(Err(e)) => vec![Line::from(Span::styled(
            format!(" {e}"),
            Style::default().fg(Color::Red),
        ))],
        Some(Ok(mrs)) if mrs.is_empty() => vec![Line::from(" nothing open".dark_gray())],
        Some(Ok(mrs)) => {
            let ref_w = mrs.iter().map(|m| m.reference.width()).max().unwrap_or(4);
            let proj_w = mrs.iter().map(|m| m.project.width()).max().unwrap_or(8).min(24);
            let status_w = mrs.iter().map(|m| merge_status(m).0.width()).max().unwrap_or(5);
            // Narrow: drop the project, then shrink the status to a colored mark.
            let fixed = 3 + ref_w + 1;
            let room = (inner.width as usize).saturating_sub(fixed + 30);
            let show_proj = room > proj_w + 1 + status_w;
            let compact = room < status_w + 1;
            shown
                .map(|i| {
                    let mr = &mrs[i];
                    let (status, color) = merge_status(mr);
                    let mark = match mr.role {
                        gitlab::Role::Author => "●",
                        gitlab::Role::Assignee => "◆",
                        gitlab::Role::Reviewer => "◇",
                        gitlab::Role::Other => "·",
                    };
                    let mut spans = vec![
                        Span::styled(format!(" {mark} "), Style::default().fg(Color::Cyan)),
                        Span::styled(format!("{:<ref_w$} ", mr.reference), Style::default().bold()),
                    ];
                    let mut used = fixed;
                    if show_proj {
                        spans.push(Span::styled(
                            fit_left(&mr.project, proj_w) + " ",
                            Style::default().fg(Color::DarkGray),
                        ));
                        used += proj_w + 1;
                    }
                    spans.push(Span::styled(
                        if compact {
                            "▪ ".to_string()
                        } else {
                            fit(&status, status_w) + " "
                        },
                        Style::default().fg(color),
                    ));
                    used += if compact { 2 } else { status_w + 1 };
                    spans.push(Span::raw(fit(&mr.title, (inner.width as usize).saturating_sub(used))));
                    Line::from(spans)
                })
                .collect()
        }
    };
    f.render_widget(Paragraph::new(lines), inner);
}

fn draw_week(f: &mut Frame, app: &App, area: Rect) {
    let mon = monday_of(app.day);
    let [days, week] = Layout::horizontal([Constraint::Min(0), Constraint::Length(26)]).areas(area);
    let cols = Layout::horizontal([Constraint::Ratio(1, 7); 7]).split(days);
    pane(app, area);
    // Only the week has a target; days just show what's there.
    let week_rejected = (0..7).any(|i| app.day_rejected(mon + Duration::days(i)));
    let (week_txt, week_color) = match app.week_total(mon) {
        None => ("·".to_string(), Color::DarkGray),
        Some(t) if week_rejected => (format!("{t:.2}h ✗"), Color::Red),
        Some(t) if app.under_target(t) => (format!("{t:.2}h"), Color::Yellow),
        Some(t) => (format!("{t:.2}h"), Color::Green),
    };
    let mut total_line = vec![Span::styled(week_txt, Style::default().fg(week_color))];
    if let Some((avg, n)) = app.avg_week_hours() {
        total_line.push(Span::styled(
            format!(" · avg {avg:.1}h/{n}w"),
            Style::default().fg(Color::DarkGray),
        ));
    }
    let mut title_line = vec![Span::styled(
        format!("Week {}", mon.iso_week().week()),
        Style::default().bold(),
    )];
    // What today has to total for the average to come out on target; only
    // meaningful while looking at the current week.
    if mon == monday_of(app.today)
        && let Some(need) = app.today_for_target_avg()
    {
        title_line.push(Span::styled(
            format!(" · today → {need:.1}h"),
            Style::default().fg(Color::DarkGray),
        ));
    }
    f.render_widget(
        Paragraph::new(vec![
            Line::from(title_line),
            Line::from(total_line),
        ])
        .centered(),
        week,
    );
    for (i, col) in cols.iter().enumerate() {
        let d = mon + Duration::days(i as i64);
        let weekend = i >= 5;
        let total = app.hours.get(&d).map(|hs| hs.iter().map(|h| h.hours).sum::<f64>());
        let (hours_txt, color) = match total {
            None => ("·".to_string(), Color::DarkGray),
            Some(0.0) => ("-".to_string(), Color::DarkGray),
            Some(t) if app.day_rejected(d) => (format!("{t:.2}h ✗"), Color::Red),
            Some(t) if app.submitted.contains(&d) && app.day_approved(d) => {
                (format!("{t:.2}h ✓"), Color::Green)
            }
            Some(t) if app.submitted.contains(&d) => (format!("{t:.2}h …"), Color::Yellow),
            Some(t) => (format!("{t:.2}h"), Color::Reset),
        };
        let mut label = Style::default().bold();
        if weekend {
            label = label.fg(Color::DarkGray);
        }
        if d == app.today {
            label = label.underlined();
        }
        let mut block = Style::default();
        if d == app.day {
            block = block.bg(Color::Rgb(50, 54, 70));
        }
        let p = Paragraph::new(vec![
            Line::from(Span::styled(d.format("%a %-d").to_string(), label)),
            Line::from(Span::styled(hours_txt, Style::default().fg(color))),
        ])
        .centered()
        .style(block);
        f.render_widget(p, *col);
        hit(app, *col, Hit::Day(d));
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Normal,
    Selected,
    Deleting,
    /// The old position of an entry the proposal moves or edits.
    Old,
    Ghost,
}

struct Item {
    start: i64,
    end: i64,
    title: String,
    note: String,
    color: Color,
    kind: Kind,
    /// Its index in `App::timed`; `None` for a proposal's ghost.
    entry: Option<usize>,
}

fn minute_of_day(dt: NaiveDateTime) -> i64 {
    dt.hour() as i64 * 60 + dt.minute() as i64
}

/// Where a proposal puts blocks: (start, minutes, label) for creates and updates.
pub fn proposed_blocks(p: &Proposal, find: impl Fn(&str) -> Option<Hour>) -> Vec<(NaiveDateTime, i64, String)> {
    p.changes
        .iter()
        .filter_map(|c| match c {
            Change::Create { hour, service_name } => Some((hour.start, hour.minutes, service_name.clone())),
            Change::Update { id, changes } => {
                let h = find(id)?;
                Some((
                    changes.start.or(h.start())?,
                    changes.minutes.unwrap_or(h.minutes()),
                    h.projectservice.name.clone(),
                ))
            }
            Change::Delete { .. } => None,
        })
        .collect()
}

fn items_for(app: &App, day: NaiveDate) -> Vec<Item> {
    let find = |id: &str| app.hours.values().flatten().find(|h| h.id == id).cloned();
    let mut items = Vec::new();
    let selected = if app.day == day {
        app.selected_hour().map(|h| h.id.clone())
    } else {
        None
    };
    for (idx, h) in app.day_hours(day).iter().filter(|h| h.is_time_defined).enumerate() {
        let Some(s) = h.start() else { continue };
        let change = app.proposal.as_ref().and_then(|p| {
            p.changes
                .iter()
                .find(|c| matches!(c, Change::Delete { id } | Change::Update { id, .. } if *id == h.id))
        });
        let kind = match change {
            Some(Change::Delete { .. }) => Kind::Deleting,
            Some(_) => Kind::Old,
            None if selected.as_deref() == Some(h.id.as_str()) => Kind::Selected,
            None => Kind::Normal,
        };
        let start = minute_of_day(s);
        items.push(Item {
            start,
            end: start + h.minutes(),
            title: if h.rejected() {
                format!("{} (rejected)", h.projectservice.name)
            } else {
                h.projectservice.name.clone()
            },
            note: h.note.clone().unwrap_or_default(),
            color: service_color(&h.projectservice.name),
            kind,
            entry: Some(idx),
        });
    }
    if let Some(p) = &app.proposal {
        for c in &p.changes {
            let (start, minutes, title, note) = match c {
                Change::Create { hour, service_name } => {
                    (hour.start, hour.minutes, service_name.clone(), hour.note.clone())
                }
                Change::Update { id, changes } => {
                    let Some(h) = find(id) else { continue };
                    let Some(s) = changes.start.or(h.start()) else { continue };
                    let note = changes.note.clone().or(h.note.clone()).unwrap_or_default();
                    (
                        s,
                        changes.minutes.unwrap_or(h.minutes()),
                        h.projectservice.name.clone(),
                        note,
                    )
                }
                Change::Delete { .. } => continue,
            };
            if start.date() != day {
                continue;
            }
            let s = minute_of_day(start);
            let linked = matches!(c, Change::Create { hour, .. } if hour.assignment_id.is_some());
            items.push(Item {
                start: s,
                end: s + minutes,
                color: service_color(&title),
                // ◆ marks bookings that go through a planned assignment.
                title: if linked { format!("{title} ◆") } else { title },
                note,
                kind: Kind::Ghost,
                entry: None,
            });
        }
    }
    items.sort_by_key(|i| (i.start, i.end));
    items
}

/// Greedy lane assignment: each item goes in the first lane that's free at its start.
fn assign_lanes(items: &[Item]) -> (Vec<usize>, usize) {
    let mut lane_end: Vec<i64> = Vec::new();
    let mut lanes = Vec::with_capacity(items.len());
    for it in items {
        let l = match lane_end.iter().position(|&e| e <= it.start) {
            Some(l) => l,
            None => {
                lane_end.push(0);
                lane_end.len() - 1
            }
        };
        lane_end[l] = it.end;
        lanes.push(l);
    }
    (lanes, lane_end.len().max(1))
}

fn draw_timeline(f: &mut Frame, app: &App, area: Rect) {
    let total: f64 = app.day_hours(app.day).iter().map(|h| h.hours).sum();
    let loading = if app.loading > 0 {
        format!(" {}", SPINNER[app.spinner % 4])
    } else {
        String::new()
    };
    let mut block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" {} · {total:.2}h{loading} ", app.day.format("%A %-d %B %Y")));
    if app.focus == Focus::Timeline || app.resizing {
        block = block.border_style(Style::default().fg(Color::Cyan));
    }
    let inner = block.inner(area);
    f.render_widget(block, area);
    hit(app, area, Hit::Focus(Focus::Timeline));
    pane(app, inner);

    let mut lines: Vec<Line> = Vec::new();
    for h in app.day_hours(app.day).iter().filter(|h| !h.is_time_defined) {
        lines.push(Line::from(vec![
            Span::styled(
                " all day ",
                Style::default()
                    .fg(Color::Black)
                    .bg(service_color(&h.projectservice.name)),
            ),
            Span::raw(format!(
                " {:.2}h {} · {}",
                h.hours,
                h.project.name,
                h.note.as_deref().unwrap_or("")
            )),
        ]));
    }
    let grid_h = (inner.height as usize).saturating_sub(lines.len());
    if !app.hours.contains_key(&app.day) {
        lines.push(Line::from("  loading...".dark_gray()));
        f.render_widget(Paragraph::new(lines), inner);
        return;
    }

    let items = items_for(app, app.day);
    let (lanes, n_lanes) = assign_lanes(&items);
    let n_lanes = n_lanes.min(3);

    let now = Local::now().naive_local();
    let now_min = (app.day == app.today).then(|| minute_of_day(now));
    let first = items.iter().map(|i| i.start).min();
    let last = items.iter().map(|i| i.end).max();
    let day_start = first.unwrap_or(9 * 60).min(8 * 60) / 60 * 60;
    let day_end = last.unwrap_or(17 * 60).clamp(18 * 60, 24 * 60);
    let scale = TimeScale::new(&items, day_start);
    let n_lines = scale.line(day_end);
    let spans_of: Vec<(usize, usize)> = items.iter().map(|i| (scale.line(i.start), scale.line(i.end))).collect();

    // Hour and half-hour labels, and which lines sit in a slot stretched past ROW_LINES.
    let mut labels = vec![None; n_lines];
    let mut stretched = vec![false; n_lines];
    for g in (day_start..day_end).step_by(SLOT as usize) {
        let (a, b) = (scale.line(g), scale.line(g + SLOT).min(n_lines));
        if let Some(l) = labels.get_mut(a) {
            *l = Some(g);
        }
        if b - a > ROW_LINES {
            stretched[a..b].fill(true);
        }
    }

    // Gaps: unregistered time between the first entry and the last one (or now, today).
    let gap_end = match (last, now_min) {
        (Some(l), Some(n)) => l.max(n),
        (l, _) => l.unwrap_or(0),
    };
    let gap_lines = first.map_or(0..0, |f| scale.line(f)..scale.line(gap_end));
    let is_gap = |y: usize| {
        gap_lines.contains(&y)
            && !items
                .iter()
                .zip(&spans_of)
                .any(|(i, (a, b))| i.kind != Kind::Deleting && (*a..*b).contains(&y))
    };
    let now_line = now_min.map(|n| scale.line(n));

    // Scroll so the selected entry (or a ghost, or now) is in view when it changes.
    let ghost = items.iter().find(|i| i.kind == Kind::Ghost).map(|i| i.start);
    let anchor = ghost
        .or_else(|| items.iter().find(|i| i.kind == Kind::Selected).map(|i| i.start))
        .or(now_min)
        .unwrap_or(9 * 60);
    let anchor_line = scale.line(anchor);
    let max_scroll = n_lines.saturating_sub(grid_h);
    let mut offset = app.timeline_scroll.get().min(max_scroll);
    // Otherwise the wheel decides. Only a new day, selection or draft moves the
    // view, and only if it's out of sight; a draft going away (applied or
    // rejected) leaves it where it is.
    let key = (app.day, app.selected, ghost);
    let moved = app
        .timeline_anchor
        .replace(Some(key))
        .is_none_or(|(d, s, g)| d != app.day || s != app.selected || (ghost.is_some() && g != ghost));
    if moved && !(offset..offset + grid_h).contains(&anchor_line) {
        offset = anchor_line.saturating_sub(grid_h / 3).min(max_scroll);
    }
    app.timeline_scroll.set(offset);
    app.timeline_max_scroll.set(max_scroll);
    app.timeline_area.set(inner);

    let label_w = 7usize;
    let lanes_w = (inner.width as usize).saturating_sub(label_w);
    let lane_w = (lanes_w / n_lanes).max(1);

    for line in offset..n_lines.min(offset + grid_h) {
        let is_now = now_line == Some(line);
        let label = match labels[line] {
            Some(m) if m % 60 == 0 => format!("{:02}:00", m / 60),
            Some(m) if m % 30 == 0 => "   :30".to_string(),
            _ => String::new(),
        };
        let label_style = if is_now {
            Style::default().fg(Color::Red).bold()
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let sep = if is_now {
            "▶"
        } else if labels[line].is_some_and(|m| m % 60 == 0) {
            "┤"
        } else if stretched[line] {
            "┊"
        } else {
            "│"
        };
        let mut spans = vec![
            Span::styled(format!("{label:>6}"), label_style),
            Span::styled(sep, label_style),
        ];

        for lane in 0..n_lanes {
            let w = if lane == n_lanes - 1 {
                lanes_w - lane_w * (n_lanes - 1)
            } else {
                lane_w
            };
            let found = items
                .iter()
                .zip(&lanes)
                .zip(&spans_of)
                .filter(|((_, l), (a, b))| (**l).min(n_lanes - 1) == lane && (*a..*b).contains(&line))
                .map(|((i, _), span)| (i, span))
                .next_back();
            if let Some(i) = found.and_then(|(it, _)| it.entry) {
                let x = inner.x + (label_w + lane * lane_w) as u16;
                let y = inner.y + lines.len() as u16;
                hit(app, Rect::new(x, y, w as u16, 1), Hit::Entry(i));
            }
            match found {
                Some((it, (a, b))) => spans.push(block_cell(it, line - a, line + 1 == *b, w)),
                None if is_gap(line) => {
                    spans.push(Span::styled("░".repeat(w), Style::default().fg(Color::Rgb(70, 70, 80))))
                }
                None => spans.push(Span::raw(" ".repeat(w))),
            }
        }
        lines.push(Line::from(spans));
    }
    f.render_widget(Paragraph::new(lines), inner);
}

/// Where minutes land on the timeline. A line is SLOT / ROW_LINES minutes, and
/// an entry edge goes to the nearest line edge, so whichever entry has more of a
/// line gets it. If that leaves an entry under ROW_LINES lines, the edge rounds
/// the other way instead, and failing that the timeline stretches from there on.
struct TimeScale {
    day_start: i64,
    /// Entry edges in order: (minute, line, lines stretched so far).
    edges: Vec<(i64, usize, usize)>,
}

impl TimeScale {
    fn new(items: &[Item], day_start: i64) -> Self {
        let mut scale = TimeScale {
            day_start,
            edges: Vec::new(),
        };
        let mut minutes: Vec<i64> = items.iter().flat_map(|i| [i.start, i.end]).collect();
        minutes.sort_unstable();
        minutes.dedup();
        let mut extra = 0;
        for m in minutes {
            let need = items
                .iter()
                .filter(|i| i.end == m)
                .map(|i| scale.line(i.start) + ROW_LINES)
                .max()
                .unwrap_or(0);
            let prev = scale.edges.last().map_or(0, |e| e.1);
            let pos = scale.pos(m);
            let line = (pos.round() as usize + extra).max(need).max(prev);
            // Rounding up is free; anything past that pushes the rest down.
            extra = extra.max(line.saturating_sub(pos.ceil() as usize));
            scale.edges.push((m, line, extra));
        }
        scale
    }

    /// Unstretched position of a minute, in lines.
    fn pos(&self, m: i64) -> f64 {
        (m - self.day_start).max(0) as f64 * ROW_LINES as f64 / SLOT as f64
    }

    /// The line edge minute `m` falls on.
    fn line(&self, m: i64) -> usize {
        let i = self.edges.partition_point(|e| e.0 <= m);
        match i.checked_sub(1).map(|i| self.edges[i]) {
            Some((em, l, _)) if em == m => l,
            Some((_, l, extra)) => l.max(self.pos(m).round() as usize + extra),
            None => self.pos(m).round() as usize,
        }
    }
}

/// Line `line` of a block: times, length and service first, then the note.
/// The `last` line is underlined, as a thin rule before whatever comes next.
fn block_cell(it: &Item, line: usize, last: bool, w: usize) -> Span<'static> {
    let hm = |x: i64| format!("{:02}:{:02}", x / 60, x % 60);
    let marker = match it.kind {
        Kind::Ghost => "+",
        Kind::Deleting => "✗",
        Kind::Selected => "▌",
        _ => " ",
    };
    let text = if line == 0 {
        let dur = (it.end - it.start) as f64 / 60.0;
        format!("{marker}{}-{} {dur:.2}h {}", hm(it.start), hm(it.end), it.title)
    } else {
        let line = note_lines(&it.note, w.saturating_sub(1))
            .get(line - 1)
            .cloned()
            .unwrap_or_default();
        format!("{marker}{line}")
    };
    let text = fit(&text, w);
    let style = match it.kind {
        Kind::Normal => Style::default().fg(Color::Black).bg(it.color),
        Kind::Selected => Style::default()
            .fg(Color::Black)
            .bg(it.color)
            .add_modifier(Modifier::BOLD),
        Kind::Ghost => Style::default()
            .fg(it.color)
            .bg(Color::Rgb(40, 42, 54))
            .add_modifier(Modifier::ITALIC),
        Kind::Deleting => Style::default().fg(Color::Red).add_modifier(Modifier::CROSSED_OUT),
        Kind::Old => Style::default().fg(Color::DarkGray).add_modifier(Modifier::DIM),
    };
    let style = if last {
        style
            .add_modifier(Modifier::UNDERLINED)
            .underline_color(Color::Rgb(26, 27, 38))
    } else {
        style
    };
    Span::styled(text, style)
}

/// Pads or truncates to exactly `w` display columns.
fn fit(s: &str, w: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if used + cw > w {
            break;
        }
        out.push(c);
        used += cw;
    }
    out.push_str(&" ".repeat(w - used));
    out
}

/// Like `fit`, but cuts from the left behind a `…`, keeping the end of a path.
fn fit_left(s: &str, w: usize) -> String {
    if s.width() <= w {
        return fit(s, w);
    }
    let mut tail: Vec<char> = Vec::new();
    let mut used = 1;
    for c in s.chars().rev() {
        let cw = c.width().unwrap_or(0);
        if used + cw > w {
            break;
        }
        tail.push(c);
        used += cw;
    }
    fit(&format!("…{}", tail.iter().rev().collect::<String>()), w)
}

/// Wraps a note to `w` columns, indenting each paragraph's continuation lines.
fn note_lines(note: &str, w: usize) -> Vec<String> {
    const INDENT: &str = "  ";
    let mut out = Vec::new();
    for para in note.split('\n') {
        let Some(head) = wrap(para, w).into_iter().next() else {
            continue;
        };
        // `wrap` keeps a prefix of its input, minus the space it broke on.
        let rest = para[head.len()..].strip_prefix(' ').unwrap_or(&para[head.len()..]);
        out.push(head);
        if !rest.is_empty() {
            let narrow = w.saturating_sub(INDENT.len()).max(1);
            out.extend(wrap(rest, narrow).into_iter().map(|l| format!("{INDENT}{l}")));
        }
    }
    out
}

/// Greedy word wrap by display width; long words are hard-split.
fn wrap(s: &str, w: usize) -> Vec<String> {
    if w == 0 {
        return vec![];
    }
    let mut out = Vec::new();
    for para in s.split('\n') {
        let mut line = String::new();
        for word in para.split(' ') {
            let mut word = word.to_string();
            while word.width() > w {
                if !line.is_empty() {
                    out.push(std::mem::take(&mut line));
                }
                let mut head = String::new();
                let mut rest = String::new();
                for c in word.chars() {
                    if head.width() + c.width().unwrap_or(0) <= w && rest.is_empty() {
                        head.push(c);
                    } else {
                        rest.push(c);
                    }
                }
                out.push(head);
                word = rest;
            }
            let need = if line.is_empty() {
                word.width()
            } else {
                line.width() + 1 + word.width()
            };
            if need > w {
                out.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(&word);
        }
        out.push(line);
    }
    out
}

fn draw_chat(f: &mut Frame, app: &App, area: Rect) {
    let busy = if app.busy {
        format!(" {}", SPINNER[app.spinner % 4])
    } else {
        String::new()
    };
    // `init` only arrives with the first message, so until then show the configured model.
    let model = app.claude_model.as_deref().unwrap_or(&app.model);
    let mut block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" Claude · {model}{busy} "));
    if app.focus == Focus::Chat {
        block = block.border_style(Style::default().fg(Color::Cyan));
    }
    let inner = block.inner(area);
    f.render_widget(block, area);
    hit(app, area, Hit::Focus(Focus::Chat));

    let [msgs_area, input_area] = Layout::vertical([Constraint::Min(1), Constraint::Length(3)]).areas(inner);
    let w = msgs_area.width as usize;

    let mut lines: Vec<Line> = Vec::new();
    for m in &app.chat {
        let (prefix, style) = match m.role {
            Role::User => ("› ", Style::default().fg(Color::Cyan).bold()),
            Role::Assistant => ("", Style::default()),
            Role::Tool => ("  · ", Style::default().fg(Color::DarkGray)),
            Role::Info => ("", Style::default().fg(Color::DarkGray).italic()),
            Role::Error => ("! ", Style::default().fg(Color::Red)),
        };
        if m.role == Role::Assistant && m.text.trim().is_empty() {
            continue;
        }
        if m.role != Role::Tool && !lines.is_empty() {
            lines.push(Line::raw(""));
        }
        let pw = prefix.width();
        for (i, l) in wrap(m.text.trim(), w.saturating_sub(pw)).into_iter().enumerate() {
            let p = if i == 0 { prefix.to_string() } else { " ".repeat(pw) };
            lines.push(Line::from(Span::styled(format!("{p}{l}"), style)));
        }
    }
    let h = msgs_area.height as usize;
    let max_scroll = lines.len().saturating_sub(h);
    app.chat_area.set(msgs_area);
    pane(app, msgs_area);
    app.chat_max_scroll.set(max_scroll.min(u16::MAX as usize) as u16);
    let up = (app.chat_scroll as usize).min(max_scroll);
    let scroll = max_scroll - up;
    f.render_widget(Paragraph::new(lines).scroll((scroll as u16, 0)), msgs_area);
    if up > 0 && msgs_area.height > 0 {
        let last = Rect {
            y: msgs_area.bottom() - 1,
            height: 1,
            ..msgs_area
        };
        f.render_widget(
            Paragraph::new(Line::from(
                format!(" ↓ {up} more · PgDn ").fg(Color::Black).bg(Color::DarkGray),
            ))
            .right_aligned(),
            last,
        );
    }

    // Input: a top rule, then the text, scrolled horizontally to keep the cursor visible.
    let input_block = Block::default()
        .borders(Borders::TOP)
        .border_style(Style::default().fg(Color::DarkGray));
    let input_inner = input_block.inner(input_area);
    f.render_widget(input_block, input_area);
    pane(app, input_inner);
    let avail = (input_inner.width as usize).saturating_sub(2).max(1);
    let chars: Vec<char> = app.input.chars().collect();
    let start = app.cursor.saturating_sub(avail - 1);
    let visible: String = chars[start..].iter().take(avail).collect();
    let placeholder = app.input.is_empty() && app.focus == Focus::Chat;
    let text = if placeholder {
        let hint = app.suggestion.as_deref().unwrap_or("what did you work on?");
        Line::from(vec!["› ".cyan(), Span::styled(fit(hint, avail), Style::default().fg(Color::DarkGray))])
    } else {
        Line::from(vec!["› ".cyan(), Span::raw(visible)])
    };
    f.render_widget(Paragraph::new(text), input_inner);
    if app.focus == Focus::Chat {
        let x = input_inner.x + 2 + (app.cursor - start) as u16;
        f.set_cursor_position(Position::new(
            x.min(input_inner.right().saturating_sub(1)),
            input_inner.y,
        ));
    }
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    pane(app, area);
    let hints = match app.focus {
        Focus::Timeline => {
            "h/l day · [/] week · t today · j/k select · d delete · r refresh · R full reload · Tab chat · q quit"
        }
        Focus::Chat => {
            "Enter send · Esc timeline · PgUp/PgDn or wheel scroll · /clear · /model · /submit · Ctrl-C quit"
        }
    };
    let line = if let Some(p) = &app.proposal {
        let (mut c, mut u, mut d) = (0, 0, 0);
        for ch in &p.changes {
            match ch {
                Change::Create { .. } => c += 1,
                Change::Update { .. } => u += 1,
                Change::Delete { .. } => d += 1,
            }
        }
        let keys = if app.focus == Focus::Chat {
            "Ctrl-Y apply · Ctrl-N discard"
        } else {
            "y apply · n discard"
        };
        let state = if app.applying { "applying..." } else { keys };
        Line::from(vec![
            Span::styled(" PROPOSAL ", Style::default().fg(Color::Black).bg(Color::Yellow).bold()),
            Span::styled(
                format!(" {} (+{c} ~{u} -{d})  ", p.summary),
                Style::default().fg(Color::Yellow),
            ),
            Span::styled(state, Style::default().fg(Color::Yellow).bold()),
        ])
    } else if !app.status.is_empty() {
        Line::from(vec![
            Span::raw(format!(" {}  ", app.status)),
            Span::styled(hints, Style::default().fg(Color::DarkGray)),
        ])
    } else {
        Line::from(Span::styled(format!(" {hints}"), Style::default().fg(Color::DarkGray)))
    };
    let cost = match (app.cost_usd, app.cost_total) {
        (_, 0.0) => String::new(),
        (0.0, total) => format!("${total:.2} total "),
        (now, total) => format!("${now:.3} · ${total:.2} total "),
    };
    let [left, right] = Layout::horizontal([Constraint::Min(1), Constraint::Length(cost.width() as u16)]).areas(area);
    f.render_widget(Paragraph::new(line), left);
    f.render_widget(Paragraph::new(cost).style(Style::default().fg(Color::DarkGray)), right);
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Datelike;

    #[test]
    fn wrap_respects_width() {
        let lines = wrap("[VIT-338] Fix PR issues raised by Max. Replace gemini", 12);
        assert!(lines.iter().all(|l| l.width() <= 12), "{lines:?}");
        assert_eq!(lines.join(" "), "[VIT-338] Fix PR issues raised by Max. Replace gemini");
    }

    #[test]
    fn note_continuations_are_indented() {
        assert_eq!(
            note_lines("[NT] Answer emails and Slack", 12),
            vec!["[NT] Answer", "  emails and", "  Slack"]
        );
        assert_eq!(note_lines("short", 12), vec!["short"]);
    }

    #[test]
    fn fit_pads_and_truncates() {
        assert_eq!(fit("abc", 5), "abc  ");
        assert_eq!(fit("abcdef", 4), "abcd");
        assert_eq!(fit_left("ab", 4), "ab  ");
        assert_eq!(fit_left("vitaal/backend", 8), "…backend");
    }

    #[test]
    fn lanes_split_overlaps() {
        let it = |s, e| Item {
            start: s,
            end: e,
            title: String::new(),
            note: String::new(),
            color: Color::Reset,
            kind: Kind::Normal,
            entry: None,
        };
        let (lanes, n) = assign_lanes(&[it(540, 600), it(570, 630), it(600, 660)]);
        assert_eq!(lanes, vec![0, 1, 0]);
        assert_eq!(n, 2);
    }

    #[test]
    fn edges_snap_and_stretch_only_when_needed() {
        let it = |s, e| Item {
            start: s,
            end: e,
            title: String::new(),
            note: String::new(),
            color: Color::Reset,
            kind: Kind::Normal,
            entry: None,
        };
        let lines = |items: &[Item], ms: &[i64]| {
            let l = TimeScale::new(items, 540);
            ms.iter().map(|&m| l.line(m)).collect::<Vec<_>>()
        };
        // 09:40 is a third into line 5; the later entry has less of it, so it goes to line 5.
        assert_eq!(lines(&[it(540, 580), it(580, 600)], &[540, 580, 600]), vec![0, 5, 8]);
        // 09:10 would leave the first entry one line, so it rounds the other way.
        assert_eq!(lines(&[it(540, 550), it(550, 600)], &[540, 550, 600]), vec![0, 2, 8]);
        // Three 5-minute entries can't fit in 15 minutes: stretch, then carry on.
        assert_eq!(
            lines(&[it(540, 545), it(545, 550), it(550, 555)], &[540, 545, 550, 555, 570]),
            vec![0, 2, 4, 6, 8]
        );
    }

    #[test]
    fn week_starts_monday() {
        let thu = NaiveDate::from_ymd_opt(2026, 10, 8).unwrap();
        assert_eq!(monday_of(thu), NaiveDate::from_ymd_opt(2026, 10, 5).unwrap());
        assert_eq!(monday_of(thu).weekday(), chrono::Weekday::Mon);
    }
}
