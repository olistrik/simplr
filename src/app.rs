//! App state and the event loop: terminal input, Claude events, tool calls
//! coming in over the MCP bridge, and Simplicate API results all arrive as
//! `AppEvent`s on one channel, so state is only ever touched here.

use anyhow::{Result, anyhow};
use chrono::{Datelike, Duration, Local, NaiveDate};
use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    MouseButton, MouseEvent, MouseEventKind,
};
use futures::StreamExt;
use ratatui::layout::{Position, Rect};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

use crate::claude::{Claude, ClaudeEvent};
use crate::gitlab::{self, GitLab, MergeRequest};
use crate::plane::{Plane, Ticket};
use crate::plane_cache::{self, PlaneCache, PlaneData, Synced};
use crate::simplicate::{Assignment, Hour, Simplicate};
use crate::tools::{self, Change, Proposal, TicketJob};
use crate::{config, ui};

pub enum AppEvent {
    Term(Event),
    /// Tagged with the session that sent it; see `App::session`.
    Claude(u64, ClaudeEvent),
    Hours {
        from: NaiveDate,
        to: NaiveDate,
        result: Result<Vec<Hour>>,
    },
    Targets(Result<(Vec<Target>, Vec<Assignment>, Vec<Tracked>)>),
    /// Tracked tickets that weren't among the recent ones, fetched one by one.
    MoreTickets(Vec<Ticket>),
    /// Claude changed or created a ticket; `what` says what, for the chat.
    TicketChanged {
        ticket: Ticket,
        what: String,
    },
    /// Plane data from disk, shown while the sync runs.
    PlaneCached(PlaneData),
    PlaneSynced(Result<Synced>),
    MergeRequests(Result<Vec<MergeRequest>>),
    /// Claude renamed an MR; `what` says how, for the chat.
    MrChanged {
        mr: MergeRequest,
        what: String,
    },
    ToolCall {
        name: String,
        args: Value,
        reply: oneshot::Sender<Result<String>>,
    },
    Applied {
        dates: Vec<NaiveDate>,
        result: Result<String>,
    },
    /// Which days of `from..=to` are submitted for approval.
    Submissions {
        from: NaiveDate,
        to: NaiveDate,
        result: Result<Vec<NaiveDate>>,
    },
    /// `/submit yes` finished for the week starting `monday`.
    WeekSubmitted {
        monday: NaiveDate,
        result: Result<()>,
    },
    Tick,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Focus {
    Timeline,
    Chat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
    Tool,
    Info,
    Error,
}

/// What clicking a spot does.
#[derive(Debug, Clone)]
pub enum Hit {
    Focus(Focus),
    Day(NaiveDate),
    /// An index into `App::timed`.
    Entry(usize),
    /// Text to put in the chat input, e.g. a ticket key; with Ctrl held,
    /// the page to open in the browser instead.
    Insert {
        text: String,
        url: String,
    },
}

/// A mouse drag, in screen cells, kept inside the pane it started in.
#[derive(Debug, Clone)]
pub struct Selection {
    pub area: Rect,
    pub start: Position,
    pub end: Position,
    /// The button is up; the text gets copied after the next draw.
    pub done: bool,
    pub copied: bool,
}

impl Selection {
    /// Start and end in reading order.
    pub fn ordered(&self) -> (Position, Position) {
        let key = |p: Position| (p.y, p.x);
        if key(self.start) <= key(self.end) {
            (self.start, self.end)
        } else {
            (self.end, self.start)
        }
    }

    pub fn contains(&self, p: Position) -> bool {
        let (a, b) = self.ordered();
        self.area.contains(p) && (a.y, a.x) <= (p.y, p.x) && (p.y, p.x) <= (b.y, b.x)
    }
}

pub struct ChatMsg {
    pub role: Role,
    pub text: String,
}

/// A project / service / hour type combination Oli has booked on.
#[derive(Debug, Clone)]
pub struct Target {
    pub project_id: String,
    pub project: String,
    pub projectservice_id: String,
    pub service: String,
    pub type_id: String,
    pub hour_type: String,
    pub count: usize,
    pub last_used: NaiveDate,
}

pub struct App {
    api: Arc<Simplicate>,
    plane: Option<Arc<Plane>>,
    /// `None` without Plane, or when the cache can't be opened (another
    /// simplr has it); tickets are then only kept in memory.
    plane_cache: Option<Arc<PlaneCache>>,
    gitlab: Option<Arc<GitLab>>,
    tx: mpsc::UnboundedSender<AppEvent>,
    pub model: String,
    system_prompt: String,
    socket: PathBuf,
    claude: Option<Claude>,

    pub today: NaiveDate,
    pub day: NaiveDate,
    /// Registered hours per date; a date is present once it's been fetched.
    pub hours: BTreeMap<NaiveDate, Vec<Hour>>,
    pub loading: usize,
    pub selected: usize,
    pub focus: Focus,

    pub chat: Vec<ChatMsg>,
    /// Lines scrolled up from the bottom of the chat.
    pub chat_scroll: u16,
    /// Where the chat messages were last drawn and how far up they could
    /// scroll then; set by `ui::draw`, for the mouse and to stop at the top.
    pub chat_area: Cell<Rect>,
    pub chat_max_scroll: Cell<u16>,
    /// Rows scrolled down in the tickets pane; its area and how far it could
    /// scroll are set by `ui::draw`, like the chat's.
    pub tickets_scroll: usize,
    pub tickets_area: Cell<Rect>,
    pub tickets_max_scroll: Cell<usize>,
    /// The same for the MRs pane.
    pub mrs_scroll: usize,
    pub mrs_area: Cell<Rect>,
    pub mrs_max_scroll: Cell<usize>,
    /// Lines scrolled down in the timeline. The wheel moves it; `ui::draw`
    /// clamps it and jumps to the anchor (a draft, the selected entry or now)
    /// when the day, selection or draft changes and it's off-screen.
    pub timeline_scroll: Cell<usize>,
    /// Day, selected index and first draft start, as of the last draw.
    pub timeline_anchor: Cell<Option<(NaiveDate, usize, Option<i64>)>>,
    pub timeline_area: Cell<Rect>,
    pub timeline_max_scroll: Cell<usize>,
    /// What a click lands on, as drawn last frame; later entries win.
    pub hits: RefCell<Vec<(Rect, Hit)>>,
    /// Each pane's inner area, as drawn last frame; a drag selects within one.
    pub panes: RefCell<Vec<Rect>>,
    pub selection: Option<Selection>,
    /// The timeline's share of the width; dragging the border between it
    /// and the right column changes it, and it's kept across runs.
    pub split: f64,
    /// Where the timeline and right column were last drawn, together.
    pub body_area: Cell<Rect>,
    /// The split border is being dragged.
    pub resizing: bool,
    pub input: String,
    /// Cursor position in `input`, in chars.
    pub cursor: usize,
    pub busy: bool,
    pub claude_model: Option<String>,
    /// Claude's guess at the next prompt, shown as the placeholder; Right accepts it.
    pub suggestion: Option<String>,
    /// Counts `claude` processes started; events from older ones are dropped.
    session: u64,
    /// A `/model` switch waiting for the CLI's answer.
    pending_model: Option<String>,
    /// What all sessions cost together; `cost_before` is what the ones
    /// `/clear` ended cost (each session reports its own running total).
    pub cost_usd: f64,
    cost_before: f64,
    /// What every run of simplr has cost, kept on disk.
    pub cost_total: f64,
    new_assistant_msg: bool,
    /// Things that happened outside the chat that Claude should hear about next turn.
    pending_notes: Vec<String>,

    pub proposal: Option<Proposal>,
    pub applying: bool,
    /// Days submitted for approval, as of the last fetch of their week.
    pub submitted: BTreeSet<NaiveDate>,
    /// The Monday `/submit` last summarized; `/submit yes` only submits that week.
    submit_offered: Option<NaiveDate>,
    submitting: bool,
    pub targets: Option<Vec<Target>>,
    pub assignments: Vec<Assignment>,
    /// Tickets Oli booked hours on in the last 60 days, most recent first.
    pub tracked: Vec<Tracked>,
    /// Keys already asked for individually, so they aren't fetched twice.
    requested_keys: std::collections::HashSet<String>,
    /// Whether tracked tickets already in the cache have been re-checked
    /// against Plane this session; re-armed on restart or a full resync, so a
    /// tracked ticket stuck on stale data (Plane's bulk listing can silently
    /// skip a changed ticket under heavy churn) gets corrected without
    /// needing to wait out its 7-day full resync.
    tracked_revalidated: bool,
    /// `None` until loaded (or forever, without a Plane key).
    pub plane_data: Option<Result<PlaneData, String>>,
    /// A Plane sync is running; `plane_data` may still be the cached copy.
    pub plane_syncing: bool,
    /// Open MRs Oli authored, is assigned to or reviews; `None` until loaded.
    pub mrs: Option<Result<Vec<MergeRequest>, String>>,
    pub mrs_loading: bool,
    pub status: String,
    pub spinner: usize,
    quit: bool,
}

const WELCOME: &str = "Tell me what you did, e.g. \"log the rest of today on VIT-339\". Tab switches panes; /clear starts over, /model switches model, /submit submits the week.";

/// A typical working day, used to guess how many days the rest of the week's
/// hours will be spread over.
const DAY_HOURS: f64 = 8.0;

/// The hours today needs for the average over `past` weeks plus this one to
/// equal `target`, given `other_days` already booked this week. What's left
/// of the week is split evenly over as many typical days as it comes closest
/// to filling (at most `days_left`, counting today), so a small surplus or
/// shortfall is shared between them rather than made into a day of its own.
/// Never negative: an overshoot can't be worked off.
fn today_for_avg(target: f64, past: &[f64], other_days: f64, days_left: u32) -> f64 {
    let week_needed = target * (past.len() + 1) as f64 - past.iter().sum::<f64>();
    let left = (week_needed - other_days).max(0.0);
    let days = (left / DAY_HOURS).round().clamp(1.0, days_left.max(1) as f64);
    left / days
}

/// How many weeks back the average weekly hours looks.
const AVG_WEEKS: i64 = 12;

pub fn monday_of(d: NaiveDate) -> NaiveDate {
    d - Duration::days(d.weekday().num_days_from_monday() as i64)
}

impl App {
    pub fn new(
        api: Simplicate,
        plane: Option<Plane>,
        gitlab: Option<GitLab>,
        model: String,
        system_prompt: String,
        socket: PathBuf,
        tx: mpsc::UnboundedSender<AppEvent>,
    ) -> Self {
        let today = Local::now().date_naive();
        let mut status = String::new();
        let plane_cache = plane.as_ref().and_then(|p| match PlaneCache::open(&p.cache_scope()) {
            Ok(c) => Some(Arc::new(c)),
            Err(e) => {
                status = format!("Plane cache unavailable, syncing in full: {e:#}");
                None
            }
        });
        Self {
            api: Arc::new(api),
            plane: plane.map(Arc::new),
            plane_cache,
            gitlab: gitlab.map(Arc::new),
            tx,
            model,
            system_prompt,
            socket,
            claude: None,
            today,
            day: today,
            hours: BTreeMap::new(),
            loading: 0,
            selected: 0,
            focus: Focus::Chat,
            chat: vec![ChatMsg {
                role: Role::Info,
                text: WELCOME.into(),
            }],
            chat_scroll: 0,
            chat_area: Cell::default(),
            chat_max_scroll: Cell::default(),
            tickets_scroll: 0,
            tickets_area: Cell::default(),
            tickets_max_scroll: Cell::default(),
            mrs_scroll: 0,
            mrs_area: Cell::default(),
            mrs_max_scroll: Cell::default(),
            timeline_scroll: Cell::default(),
            timeline_anchor: Cell::default(),
            timeline_area: Cell::default(),
            timeline_max_scroll: Cell::default(),
            hits: RefCell::default(),
            panes: RefCell::default(),
            selection: None,
            split: load_split(),
            body_area: Cell::default(),
            resizing: false,
            input: String::new(),
            cursor: 0,
            busy: false,
            claude_model: None,
            suggestion: None,
            session: 0,
            pending_model: None,
            cost_usd: 0.0,
            cost_before: 0.0,
            cost_total: read_cost_total(),
            new_assistant_msg: true,
            pending_notes: Vec::new(),
            proposal: None,
            applying: false,
            submitted: BTreeSet::new(),
            submit_offered: None,
            submitting: false,
            targets: None,
            assignments: Vec::new(),
            tracked: Vec::new(),
            requested_keys: Default::default(),
            tracked_revalidated: false,
            plane_data: None,
            plane_syncing: false,
            mrs: None,
            mrs_loading: false,
            status,
            spinner: 0,
            quit: false,
        }
    }

    pub fn day_hours(&self, day: NaiveDate) -> &[Hour] {
        self.hours.get(&day).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Timed entries of the viewed day, in start order; what `selected` indexes.
    pub fn timed(&self) -> Vec<&Hour> {
        self.day_hours(self.day).iter().filter(|h| h.is_time_defined).collect()
    }

    pub fn selected_hour(&self) -> Option<&Hour> {
        self.timed().get(self.selected).copied()
    }

    fn find_hour(&self, id: &str) -> Option<Hour> {
        self.hours.values().flatten().find(|h| h.id == id).cloned()
    }

    fn fetch(&mut self, from: NaiveDate, to: NaiveDate) {
        self.loading += 1;
        let api = self.api.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = api.hours(from, to).await;
            let _ = tx.send(AppEvent::Hours { from, to, result });
        });
    }

    /// Loads the weeks the average covers, in one request each for hours and submissions.
    fn fetch_history(&mut self) {
        let from = monday_of(self.today) - Duration::weeks(AVG_WEEKS);
        let to = monday_of(self.today) + Duration::days(6);
        self.fetch(from, to);
        let api = self.api.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = api.submitted_days(from, to).await;
            let _ = tx.send(AppEvent::Submissions { from, to, result });
        });
    }

    /// Totals of the last `AVG_WEEKS` weeks that were submitted (pending or
    /// approved), newest first, leaving out the week starting `skip`. A week
    /// counts once every day with hours in it is submitted.
    fn submitted_week_totals(&self, skip: Option<NaiveDate>) -> Vec<f64> {
        let this = monday_of(self.today);
        (0..=AVG_WEEKS)
            .map(|i| this - Duration::weeks(i))
            .filter(|mon| Some(*mon) != skip)
            .filter_map(|mon| {
                let days: Vec<NaiveDate> = (0..7)
                    .map(|i| mon + Duration::days(i))
                    .filter(|d| self.hours.get(d).is_some_and(|hs| hs.iter().any(|h| h.hours > 0.0)))
                    .collect();
                let submitted = !days.is_empty() && days.iter().all(|d| self.submitted.contains(d));
                submitted.then(|| self.week_total(mon)).flatten()
            })
            .collect()
    }

    /// Average hours per week over the submitted weeks, with how many weeks
    /// that was.
    pub fn avg_week_hours(&self) -> Option<(f64, usize)> {
        let totals = self.submitted_week_totals(None);
        (!totals.is_empty()).then(|| (totals.iter().sum::<f64>() / totals.len() as f64, totals.len()))
    }

    /// How many hours today should total for the average to land exactly on
    /// the weekly target once this week joins it, taking the week's other days
    /// as they stand now and spreading the rest over the typical days still
    /// to come. `None` until the earlier weeks are loaded.
    pub fn today_for_target_avg(&self) -> Option<f64> {
        let this = monday_of(self.today);
        let past = self.submitted_week_totals(Some(this));
        if past.is_empty() {
            return None;
        }
        let today: f64 = self.day_hours(self.today).iter().map(|h| h.hours).sum();
        let other_days = self.week_total(this)? - today;
        let days_left = 7 - self.today.weekday().num_days_from_monday();
        Some(today_for_avg(self.week_hours(), &past, other_days, days_left))
    }

    fn fetch_week(&mut self, day: NaiveDate) {
        let (mon, sun) = (monday_of(day), monday_of(day) + Duration::days(6));
        self.fetch(mon, sun);
        let api = self.api.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = api.submitted_days(mon, sun).await;
            let _ = tx.send(AppEvent::Submissions {
                from: mon,
                to: sun,
                result,
            });
        });
    }

    /// Hours registered in the week starting `monday`, if it's loaded.
    pub fn week_total(&self, monday: NaiveDate) -> Option<f64> {
        let days: Vec<&Vec<Hour>> = (0..7)
            .filter_map(|i| self.hours.get(&(monday + Duration::days(i))))
            .collect();
        (!days.is_empty()).then(|| days.iter().flat_map(|hs| hs.iter()).map(|h| h.hours).sum())
    }

    /// Whether any of `d`'s hours came back rejected. Such a day still counts
    /// as submitted in Simplicate, but needs fixing and submitting again.
    pub fn day_rejected(&self, d: NaiveDate) -> bool {
        self.hours.get(&d).is_some_and(|hs| hs.iter().any(Hour::rejected))
    }

    /// Whether every one of `d`'s hours has been approved.
    pub fn day_approved(&self, d: NaiveDate) -> bool {
        self.hours.get(&d).is_some_and(|hs| !hs.is_empty() && hs.iter().all(Hour::approved))
    }

    pub fn week_hours(&self) -> f64 {
        self.api.week_hours()
    }

    /// Whether `total` falls short of the weekly target. Hours are decimal
    /// fractions summed as floats, so 32.00h can come out as 31.9999...; what
    /// shows as the target counts as reaching it.
    pub fn under_target(&self, total: f64) -> bool {
        total + 0.005 < self.week_hours()
    }

    /// `/submit` summarizes the viewed week and offers it; `/submit yes` then
    /// submits it for approval.
    fn submit_week(&mut self, confirmed: bool) {
        let mon = monday_of(self.day);
        let sun = mon + Duration::days(6);
        let week = format!("the week of {}", mon.format("%a %-d %b"));
        if self.submitting {
            return;
        }
        if confirmed && self.submit_offered == Some(mon) {
            self.submit_offered = None;
            self.submitting = true;
            self.status = format!("Submitting {week}...");
            let api = self.api.clone();
            let tx = self.tx.clone();
            tokio::spawn(async move {
                let result = api.submit(mon, sun).await;
                let _ = tx.send(AppEvent::WeekSubmitted { monday: mon, result });
            });
            return;
        }
        let Some(total) = self.week_total(mon) else {
            self.push(Role::Info, format!("{week} is still loading; try again in a moment."));
            return;
        };
        let target = self.week_hours();
        let mut warnings = Vec::new();
        if self.under_target(total) {
            warnings.push(format!("that's under your {target:.0}h target"));
        }
        if self.proposal.is_some() {
            warnings.push("there's a proposal you haven't applied or discarded".to_string());
        }
        let days: Vec<NaiveDate> = (0..7).map(|i| mon + Duration::days(i)).collect();
        let rejected = days.iter().filter(|d| self.day_rejected(**d)).count();
        let done = days
            .iter()
            .filter(|d| self.submitted.contains(d) && !self.day_rejected(**d))
            .count();
        if rejected > 0 {
            warnings.push(format!("{rejected} of its days were rejected; this resubmits them"));
        }
        if done > 0 {
            warnings.push(format!("{done} of its days are already submitted"));
        }
        let mut text = format!("Submit {week} ({total:.2}h) for approval?");
        for w in warnings {
            text += &format!("\n  ! {w}");
        }
        text += "\nSubmitted hours are locked until they're approved or rejected. /submit yes to go ahead.";
        self.submit_offered = Some(mon);
        self.push(Role::Info, text);
    }

    fn ensure_loaded(&mut self) {
        if !self.hours.contains_key(&self.day) {
            self.fetch_week(self.day);
        }
    }

    fn fetch_lookups(&mut self) {
        self.fetch_bookings();
        self.sync_plane(false);
        self.fetch_mrs();
    }

    fn fetch_mrs(&mut self) {
        let Some(gitlab) = self.gitlab.clone() else {
            return;
        };
        if self.mrs_loading {
            return;
        }
        self.mrs_loading = true;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(AppEvent::MergeRequests(gitlab.open_merge_requests().await));
        });
    }

    pub fn has_gitlab(&self) -> bool {
        self.gitlab.is_some()
    }

    /// Fetches the Plane tickets changed since the last sync, starting from
    /// the cache on disk if nothing's loaded yet. `full` (or a cache older
    /// than a week) loads everything again instead.
    fn sync_plane(&mut self, full: bool) {
        let Some(plane) = self.plane.clone() else {
            return;
        };
        if self.plane_syncing {
            return;
        }
        self.plane_syncing = true;
        let cache = self.plane_cache.clone();
        let loaded = match &self.plane_data {
            Some(Ok(d)) if !full && !d.needs_full_sync() => Some((d.watermark.clone(), d.projects.clone())),
            _ => None,
        };
        let need_cache = self.plane_data.is_none() && !full;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let mut from = loaded;
            if need_cache
                && let Some(c) = &cache
                && let Ok(Some(d)) = c.load()
                && !d.needs_full_sync()
            {
                from = Some((d.watermark.clone(), d.projects.clone()));
                let _ = tx.send(AppEvent::PlaneCached(d));
            }
            let result = match &from {
                Some((watermark, projects)) => plane_cache::sync(&plane, watermark.as_deref(), projects).await,
                None => plane_cache::full(&plane).await.map(Synced::Full),
            };
            if let (Some(c), Ok(synced)) = (&cache, &result) {
                // A failed write only costs the next start a longer sync.
                let _ = match synced {
                    Synced::Full(d) => c.store_full(d),
                    Synced::Changes(ch) => c.store_changes(ch),
                };
            }
            let _ = tx.send(AppEvent::PlaneSynced(result));
        });
    }

    /// The last 60 days of hours (for known targets and tracked tickets) and assignments.
    fn fetch_bookings(&self) {
        let api = self.api.clone();
        let tx = self.tx.clone();
        let today = self.today;
        tokio::spawn(async move {
            let result = tokio::try_join!(api.hours(today - Duration::days(60), today), api.my_assignments())
                .map(|(hs, assignments)| (targets_from(&hs), assignments, tracked_from(&hs)));
            let _ = tx.send(AppEvent::Targets(result));
        });
    }

    /// Tracked tickets not among the recently updated ones (older, or not
    /// assigned to Oli) are fetched by key, sequentially to stay well under
    /// Plane's rate limit. A key that fails (typo in a note) is just skipped.
    ///
    /// The first call each session (or after a full resync) re-checks every
    /// tracked key, even ones already cached: Plane's bulk listing can
    /// silently skip a ticket's update under heavy churn, leaving it stuck on
    /// stale data that incremental sync will never revisit. Fetching it
    /// directly by key, like a missing ticket, is the only reliable fix.
    fn fetch_missing_tickets(&mut self) {
        let (Some(plane), Some(Ok(data))) = (self.plane.clone(), &self.plane_data) else {
            return;
        };
        // Only commits to having swept once tracked tickets are actually
        // loaded; an earlier call (before `self.tracked` is populated) would
        // otherwise burn the one-shot flag on nothing.
        let revalidate = !self.tracked_revalidated && !self.tracked.is_empty();
        let missing: Vec<String> = self
            .tracked
            .iter()
            .map(|t| t.key.clone())
            .filter(|k| (revalidate || !data.tickets.iter().any(|t| &t.key == k)) && !self.requested_keys.contains(k))
            .collect();
        if revalidate {
            self.tracked_revalidated = true;
        }
        if missing.is_empty() {
            return;
        }
        self.requested_keys.extend(missing.iter().cloned());
        let projects = data.projects.clone();
        let cache = self.plane_cache.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            // Stored and sent one by one: a revalidation sweep over a large
            // tracked list can take a while (one request at a time, to stay
            // under Plane's rate limit), and quitting partway through
            // shouldn't throw away the tickets already re-checked.
            for key in missing {
                if let Ok((t, _)) = plane.ticket_with_description(&key, &projects).await {
                    if let Some(c) = &cache {
                        let _ = c.store_tickets(std::slice::from_ref(&t));
                    }
                    let _ = tx.send(AppEvent::MoreTickets(vec![t]));
                }
            }
        });
    }

    /// The tickets pane: tracked tickets and open tickets assigned to Oli,
    /// most recently active first (booked on, or changed in Plane). Ties on
    /// the day go to the latest Plane change. Merged / won't-do tickets are
    /// left out.
    pub fn pane_tickets(&self) -> Vec<(&Ticket, Option<&Tracked>)> {
        let Some(Ok(data)) = &self.plane_data else {
            return Vec::new();
        };
        let by_key = |k: &str| data.tickets.iter().find(|t| t.key == k);
        let mut out: Vec<(&Ticket, Option<&Tracked>)> = self
            .tracked
            .iter()
            .filter_map(|tr| by_key(&tr.key).map(|t| (t, Some(tr))))
            .collect();
        for t in data.tickets.iter().filter(|t| t.assignees.contains(&data.me)) {
            if !out.iter().any(|(o, _)| o.key == t.key) {
                out.push((t, None));
            }
        }
        out.retain(|(t, _)| t.is_open());
        out.sort_by_cached_key(|(t, tr)| {
            let at = crate::plane::timestamp(&t.updated_at);
            let changed = at.map(|a| a.with_timezone(&Local).date_naive());
            let active = changed.max(tr.map(|tr| tr.last));
            std::cmp::Reverse((active, at))
        });
        out
    }

    /// Scrolls the tickets pane `rows` down (negative: up), stopping at either end.
    fn scroll_tickets(&mut self, rows: i32) {
        let max = self.tickets_max_scroll.get() as i32;
        self.tickets_scroll = (self.tickets_scroll as i32 + rows).clamp(0, max) as usize;
    }

    /// Scrolls the MRs pane `rows` down (negative: up), stopping at either end.
    fn scroll_mrs(&mut self, rows: i32) {
        let max = self.mrs_max_scroll.get() as i32;
        self.mrs_scroll = (self.mrs_scroll as i32 + rows).clamp(0, max) as usize;
    }

    /// Scrolls the timeline `lines` down (negative: up), stopping at either end.
    fn scroll_timeline(&mut self, lines: i32) {
        let max = self.timeline_max_scroll.get() as i32;
        self.timeline_scroll
            .set((self.timeline_scroll.get() as i32 + lines).clamp(0, max) as usize);
    }

    /// A ticket's page in Plane; empty without Plane (never drawn then).
    pub fn ticket_url(&self, key: &str) -> String {
        self.plane.as_ref().map(|p| p.ticket_url(key)).unwrap_or_default()
    }

    pub fn has_plane(&self) -> bool {
        self.plane.is_some()
    }

    pub fn is_mine(&self, t: &Ticket) -> bool {
        matches!(&self.plane_data, Some(Ok(d)) if t.assignees.contains(&d.me))
    }

    fn set_day(&mut self, day: NaiveDate) {
        self.day = day;
        self.selected = self.timed().len().saturating_sub(1);
        self.ensure_loaded();
    }

    fn push(&mut self, role: Role, text: impl Into<String>) {
        self.chat.push(ChatMsg {
            role,
            text: text.into(),
        });
        self.chat_scroll = 0;
    }

    /// Scrolls the chat `lines` up (negative: down), stopping at either end.
    fn scroll_chat(&mut self, lines: i32) {
        let max = self.chat_max_scroll.get() as i32;
        self.chat_scroll = (self.chat_scroll as i32 + lines).clamp(0, max) as u16;
    }

    /// A page of chat, keeping two lines of context.
    fn chat_page(&self) -> i32 {
        (self.chat_area.get().height as i32 - 2).max(1)
    }

    fn start_claude(&mut self) -> Result<()> {
        let rules = config::load_rules()?;
        let prompt = self.system_prompt.replace("{rules}", &rules);
        self.session += 1;
        self.claude = Some(Claude::spawn(
            self.session,
            &self.model,
            &prompt,
            &self.socket,
            self.tx.clone(),
        )?);
        Ok(())
    }

    fn context_block(&self) -> String {
        let now = Local::now();
        let day_total: f64 = self.day_hours(self.day).iter().map(|h| h.hours).sum();
        let mut s = format!(
            "[simplr context]\nNow: {}\nViewing: {} ({day_total:.2}h registered)\n",
            now.format("%a %Y-%m-%d %H:%M"),
            self.day.format("%a %Y-%m-%d"),
        );
        if let Some(total) = self.week_total(monday_of(self.day)) {
            s += &format!("That week: {total:.2}h of the user's {:.0}h target\n", self.week_hours());
        }
        if let Some(h) = self.selected_hour() {
            s += &format!("Selected entry: {}\n", tools::hour_json(h));
        }
        if let Some(p) = &self.proposal {
            s += &format!("Pending proposal: {} ({} changes)\n", p.summary, p.changes.len());
        }
        for n in &self.pending_notes {
            s += &format!("Since your last turn: {n}\n");
        }
        s
    }

    async fn send_chat(&mut self) {
        let text = self.input.trim().to_string();
        if text.starts_with('/') {
            self.input.clear();
            self.cursor = 0;
            self.command(&text).await;
            return;
        }
        if text.is_empty() || self.busy {
            return;
        }
        if self.claude.is_none()
            && let Err(e) = self.start_claude()
        {
            self.push(Role::Error, format!("{e:#}"));
            return;
        }
        let msg = format!("{}\n{text}", self.context_block());
        self.pending_notes.clear();
        self.suggestion = None;
        self.input.clear();
        self.cursor = 0;
        self.push(Role::User, text);
        self.busy = true;
        self.new_assistant_msg = true;
        if let Err(e) = self.claude.as_mut().unwrap().send(&msg).await {
            self.busy = false;
            self.claude = None;
            self.push(Role::Error, format!("sending to claude: {e:#}"));
        }
    }

    /// Chat commands; handled here, never sent to Claude.
    async fn command(&mut self, text: &str) {
        let (cmd, arg) = text.split_once(' ').map_or((text, ""), |(c, a)| (c, a.trim()));
        match cmd {
            // Drops the session (killing a running turn too) and starts a fresh
            // one. Hours, tickets and any pending proposal stay as they are.
            "/clear" => {
                self.claude = None;
                self.busy = false;
                self.pending_model = None;
                self.claude_model = None;
                self.cost_before = self.cost_usd;
                self.pending_notes.clear();
                self.chat = vec![ChatMsg {
                    role: Role::Info,
                    text: WELCOME.into(),
                }];
                self.chat_scroll = 0;
                if let Err(e) = self.start_claude() {
                    self.push(Role::Error, format!("{e:#}"));
                }
            }
            "/model" if arg.is_empty() => {
                let current = self.claude_model.clone().unwrap_or_else(|| self.model.clone());
                self.push(
                    Role::Info,
                    format!("Using {current}. /model <name> switches, e.g. haiku, sonnet, opus."),
                );
            }
            "/model" => {
                if self.claude.is_none()
                    && let Err(e) = self.start_claude()
                {
                    self.push(Role::Error, format!("{e:#}"));
                    return;
                }
                if let Err(e) = self.claude.as_mut().unwrap().set_model(arg).await {
                    self.claude = None;
                    self.push(Role::Error, format!("sending to claude: {e:#}"));
                    return;
                }
                self.pending_model = Some(arg.to_string());
            }
            "/submit" => self.submit_week(arg == "yes"),
            _ => self.push(
                Role::Error,
                format!("unknown command {cmd}; try /clear, /model or /submit"),
            ),
        }
    }

    fn apply_proposal(&mut self) {
        if self.applying {
            return;
        }
        let Some(p) = self.proposal.clone() else { return };
        self.applying = true;
        self.status = "Applying...".into();
        let api = self.api.clone();
        let tx = self.tx.clone();
        let dates = proposal_dates(&p, |id| self.find_hour(id));
        tokio::spawn(async move {
            let result = apply(&api, &p).await;
            let _ = tx.send(AppEvent::Applied { dates, result });
        });
    }

    fn discard_proposal(&mut self) {
        if let Some(p) = self.proposal.take() {
            self.pending_notes
                .push(format!("The user discarded the proposal \"{}\".", p.summary));
            self.status = "Proposal discarded.".into();
        }
    }

    fn propose_delete_selected(&mut self) {
        let Some(h) = self.selected_hour() else { return };
        let summary = format!(
            "Delete {} {}",
            h.start().map(|s| s.format("%H:%M").to_string()).unwrap_or_default(),
            h.projectservice.name
        );
        let id = h.id.clone();
        self.proposal = Some(Proposal {
            summary,
            changes: vec![Change::Delete { id }],
        });
    }

    pub async fn handle(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::Term(Event::Key(k)) if k.kind == KeyEventKind::Press => self.on_key(k).await,
            AppEvent::Term(Event::Mouse(m)) => self.on_mouse(m),
            AppEvent::Term(_) => {}
            AppEvent::Tick => {
                self.spinner = self.spinner.wrapping_add(1);
                self.today = Local::now().date_naive();
            }
            AppEvent::Hours { from, to, result } => {
                self.loading = self.loading.saturating_sub(1);
                match result {
                    Ok(hs) => {
                        let mut d = from;
                        while d <= to {
                            self.hours.insert(d, Vec::new());
                            d += Duration::days(1);
                        }
                        for h in hs {
                            if let Some(d) = h.date() {
                                self.hours.entry(d).or_default().push(h);
                            }
                        }
                        for v in self.hours.values_mut() {
                            v.sort_by(|a, b| a.start_date.cmp(&b.start_date));
                        }
                        let n = self.timed().len();
                        if self.selected >= n {
                            self.selected = n.saturating_sub(1);
                        }
                    }
                    Err(e) => self.status = format!("Loading hours failed: {e:#}"),
                }
            }
            AppEvent::PlaneCached(d) => {
                self.plane_data = Some(Ok(d));
                self.fetch_missing_tickets();
            }
            AppEvent::PlaneSynced(r) => {
                self.plane_syncing = false;
                match r {
                    Ok(Synced::Full(d)) => {
                        self.plane_data = Some(Ok(d));
                        self.requested_keys.clear();
                        self.tracked_revalidated = false;
                    }
                    Ok(Synced::Changes(ch)) => {
                        if let Some(Ok(d)) = &mut self.plane_data {
                            if let Some(p) = ch.projects {
                                d.projects = p;
                            }
                            d.watermark = ch.watermark;
                            d.merge(ch.tickets);
                        }
                    }
                    Err(e) => {
                        self.status = format!("Syncing Plane tickets failed: {e:#}");
                        // Keep showing what was loaded (or cached) before.
                        if !matches!(self.plane_data, Some(Ok(_))) {
                            self.plane_data = Some(Err(format!("{e:#}")));
                        }
                    }
                }
                self.fetch_missing_tickets();
            }
            AppEvent::MergeRequests(r) => {
                self.mrs_loading = false;
                match r {
                    Ok(mrs) => self.mrs = Some(Ok(mrs)),
                    Err(e) => {
                        self.status = format!("Loading GitLab MRs failed: {e:#}");
                        if !matches!(self.mrs, Some(Ok(_))) {
                            self.mrs = Some(Err(format!("{e:#}")));
                        }
                    }
                }
            }
            AppEvent::MrChanged { mr, what } => {
                self.push(Role::Info, format!("GitLab: {what}"));
                if let Some(Ok(mrs)) = &mut self.mrs
                    && let Some(m) = mrs.iter_mut().find(|m| m.id == mr.id)
                {
                    *m = mr;
                }
            }
            AppEvent::MoreTickets(ts) => {
                if let Some(Ok(d)) = &mut self.plane_data {
                    d.merge(ts);
                }
            }
            AppEvent::TicketChanged { ticket, what } => {
                self.push(Role::Info, format!("Plane: {what}"));
                if let Some(Ok(d)) = &mut self.plane_data {
                    d.merge(vec![ticket]);
                }
            }
            AppEvent::Targets(r) => match r {
                Ok((t, a, tracked)) => {
                    self.targets = Some(t);
                    self.assignments = a;
                    self.tracked = tracked;
                    self.fetch_missing_tickets();
                }
                Err(e) => self.status = format!("Loading recent targets failed: {e:#}"),
            },
            AppEvent::ToolCall { name, args, reply } => self.on_tool(&name, args, reply),
            AppEvent::Applied { dates, result } => {
                self.applying = false;
                match result {
                    Ok(summary) => {
                        let title = self.proposal.take().map(|p| p.summary).unwrap_or_default();
                        self.status = format!("Applied: {summary}");
                        self.pending_notes
                            .push(format!("The user applied the proposal \"{title}\": {summary}."));
                    }
                    Err(e) => {
                        // Part of it may have gone through; drop it and let the refetch show what stuck.
                        self.status = format!("Apply failed: {e:#}");
                        self.pending_notes.push(format!("Applying the proposal failed: {e:#}"));
                        self.proposal = None;
                    }
                }
                let mut weeks: Vec<NaiveDate> = dates.iter().map(|d| monday_of(*d)).collect();
                weeks.sort();
                weeks.dedup();
                for w in weeks {
                    self.fetch_week(w);
                }
                // Tracked tickets and assignment counters change with what was just written.
                self.fetch_bookings();
            }
            AppEvent::Submissions { from, to, result } => match result {
                Ok(days) => {
                    self.submitted.retain(|d| !(from..=to).contains(d));
                    self.submitted.extend(days);
                }
                Err(e) => self.status = format!("Loading submission status failed: {e:#}"),
            },
            AppEvent::WeekSubmitted { monday, result } => {
                self.submitting = false;
                let week = format!("the week of {}", monday.format("%a %-d %b"));
                match result {
                    Ok(()) => {
                        self.status = format!("Submitted {week}");
                        self.push(Role::Info, format!("Submitted {week} for approval."));
                        self.pending_notes.push(format!("The user submitted {week} for approval."));
                    }
                    Err(e) => self.push(Role::Error, format!("Submitting {week} failed: {e:#}")),
                }
                self.fetch_week(monday);
            }
            AppEvent::Claude(session, ev) if session == self.session => self.on_claude(ev),
            // From a session `/clear` replaced, winding down.
            AppEvent::Claude(..) => {}
        }
    }

    fn on_claude(&mut self, ev: ClaudeEvent) {
        match ev {
            ClaudeEvent::Ready { model } => self.claude_model = Some(model),
            ClaudeEvent::Suggestion(s) => self.suggestion = (!s.is_empty()).then_some(s),
            // A turn we didn't start; busy keeps Oli's next message from interleaving.
            ClaudeEvent::PeerMessage { from, text } => {
                self.push(Role::Info, format!("{from} asks: {text}"));
                self.busy = true;
                self.new_assistant_msg = true;
            }
            ClaudeEvent::MessageStart => self.new_assistant_msg = true,
            ClaudeEvent::TextDelta(t) => {
                if self.new_assistant_msg || self.chat.last().is_none_or(|m| m.role != Role::Assistant) {
                    self.push(Role::Assistant, "");
                    self.new_assistant_msg = false;
                }
                self.chat.last_mut().unwrap().text.push_str(&t);
                self.chat_scroll = 0;
            }
            ClaudeEvent::ToolUse { name } => {
                self.push(Role::Tool, name);
                self.new_assistant_msg = true;
            }
            ClaudeEvent::TurnDone { cost_usd, error } => {
                self.busy = false;
                let before = self.cost_usd;
                self.cost_usd = (self.cost_before + cost_usd).max(self.cost_usd);
                if self.cost_usd > before {
                    self.cost_total = add_to_cost_total(self.cost_usd - before);
                }
                if let Some(e) = error {
                    self.push(Role::Error, e);
                }
            }
            ClaudeEvent::ModelSet { error } => {
                let Some(model) = self.pending_model.take() else { return };
                match error {
                    None => {
                        self.push(Role::Info, format!("Switched to {model}; the conversation carries on."));
                        // Kept for the session after a /clear or a crash too.
                        self.model = model.clone();
                        self.claude_model = Some(model);
                    }
                    Some(e) => self.push(Role::Error, format!("Can't switch to {model}: {e}")),
                }
            }
            ClaudeEvent::Exited(tail) => {
                self.busy = false;
                self.pending_model = None;
                self.claude = None;
                let detail = if tail.is_empty() {
                    String::new()
                } else {
                    format!(": {tail}")
                };
                self.push(
                    Role::Error,
                    format!("claude exited{detail}. It restarts on your next message."),
                );
            }
        }
    }

    fn on_tool(&mut self, name: &str, args: Value, reply: oneshot::Sender<Result<String>>) {
        let api = self.api.clone();
        let tx = self.tx.clone();
        match name {
            "get_hours" => {
                let parse = |k: &str| {
                    args[k]
                        .as_str()
                        .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
                        .ok_or_else(|| anyhow!("{k} must be YYYY-MM-DD"))
                };
                let (from, to) = match (parse("date_from"), parse("date_to")) {
                    (Ok(f), Ok(t)) if t >= f && (t - f).num_days() <= 31 => (f, t),
                    (Ok(_), Ok(_)) => {
                        let _ = reply.send(Err(anyhow!("range must be 0-31 days, date_to >= date_from")));
                        return;
                    }
                    (Err(e), _) | (_, Err(e)) => {
                        let _ = reply.send(Err(e));
                        return;
                    }
                };
                self.loading += 1;
                tokio::spawn(async move {
                    let result = api.hours(from, to).await;
                    let text = match &result {
                        Ok(hs) => Ok(Value::Array(hs.iter().map(tools::hour_json).collect()).to_string()),
                        Err(e) => Err(anyhow!("{e:#}")),
                    };
                    let _ = reply.send(text);
                    // Keep the timeline in sync with what Claude just saw.
                    let _ = tx.send(AppEvent::Hours { from, to, result });
                });
            }
            "known_targets" => {
                let r = match &self.targets {
                    Some(t) => Ok(Value::Array(
                        t.iter()
                            .map(|t| {
                                json!({
                                    "project": t.project, "project_id": t.project_id,
                                    "service": t.service, "projectservice_id": t.projectservice_id,
                                    "hour_type": t.hour_type, "type_id": t.type_id,
                                    "times_used": t.count, "last_used": t.last_used.to_string(),
                                })
                            })
                            .collect(),
                    )
                    .to_string()),
                    None => Err(anyhow!("still loading recent bookings, try again in a moment")),
                };
                let _ = reply.send(r);
            }
            "my_assignments" => {
                let date = |k: &str| {
                    args[k]
                        .as_str()
                        .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
                };
                let r = match (date("date_from"), date("date_to"), &self.targets) {
                    (_, _, None) => Err(anyhow!("still loading assignments, try again in a moment")),
                    (Some(from), Some(to), Some(_)) => Ok(Value::Array(
                        self.assignments
                            .iter()
                            // Strict end: weekly assignments end on the Monday the next one starts.
                            .filter(|a| a.start <= to && a.end > from)
                            .map(|a| {
                                json!({
                                    "assignment_id": a.id, "name": a.name, "status": a.status,
                                    "start": a.start.to_string(), "end": a.end.to_string(),
                                    "project": a.project, "project_id": a.project_id,
                                    "service": a.service, "projectservice_id": a.projectservice_id,
                                    "hour_type": a.hour_type, "type_id": a.type_id,
                                    "hours_planned": a.hours_planned, "hours_spent": a.hours_spent,
                                })
                            })
                            .collect(),
                    )
                    .to_string()),
                    _ => Err(anyhow!("date_from and date_to must be YYYY-MM-DD")),
                };
                let _ = reply.send(r);
            }
            "search_projects" => {
                let term = args["term"].as_str().unwrap_or("").to_string();
                tokio::spawn(async move {
                    let _ = reply.send(api.search_projects(&term).await.map(|v| v.to_string()));
                });
            }
            "project_services" => {
                let id = args["project_id"].as_str().unwrap_or("").to_string();
                tokio::spawn(async move {
                    let _ = reply.send(api.project_services(&id).await.map(|v| v.to_string()));
                });
            }
            "propose" => {
                let r = tools::parse_proposal(&args, |id| self.find_hour(id), &self.assignments).map(|p| {
                    let warnings = self.overlap_warnings(&p);
                    let n = p.changes.len();
                    self.proposal = Some(p);
                    let mut msg =
                        format!("Proposed {n} change(s); the user sees them on the timeline and will apply or discard.");
                    if !warnings.is_empty() {
                        msg += &format!("\nWarnings:\n{}", warnings.join("\n"));
                    }
                    msg
                });
                let _ = reply.send(r);
            }
            "find_tickets" | "get_ticket" | "update_ticket" | "create_ticket" | "list_cycles" | "list_modules" => {
                let data = match (&self.plane, &self.plane_data) {
                    (None, _) => Err(anyhow!(
                        "Plane isn't set up: add plane_api_key=... to ~/.config/simplr/credentials"
                    )),
                    (_, None) => Err(anyhow!("still loading tickets from Plane, try again in a moment")),
                    (_, Some(Err(e))) => Err(anyhow!("loading tickets from Plane failed: {e}")),
                    (Some(_), Some(Ok(d))) => Ok(d),
                };
                let data = match data {
                    Ok(d) => d,
                    Err(e) => {
                        let _ = reply.send(Err(e));
                        return;
                    }
                };
                if name == "get_ticket" {
                    let key = args["key"].as_str().unwrap_or("").to_string();
                    let plane = self.plane.clone().unwrap();
                    let projects = data.projects.clone();
                    let offset = args["offset"].as_u64().unwrap_or(0) as usize;
                    tokio::spawn(async move {
                        let _ = reply.send(plane.ticket(&key, &projects, offset).await.map(|v| v.to_string()));
                    });
                } else if name == "list_cycles" || name == "list_modules" {
                    let modules = name == "list_modules";
                    let plane = self.plane.clone().unwrap();
                    let ident = args["project"].as_str().unwrap_or("").trim().trim_end_matches('-').to_uppercase();
                    let include_done = args["include_done"].as_bool().unwrap_or(false);
                    let project = data
                        .projects
                        .iter()
                        .find(|(_, p)| p.identifier.eq_ignore_ascii_case(&ident))
                        .map(|(id, p)| (id.clone(), p.name.clone()));
                    let Some((project_id, project_name)) = project else {
                        let mut known: Vec<&str> = data.projects.values().map(|p| p.identifier.as_str()).collect();
                        known.sort();
                        let _ = reply.send(Err(anyhow!("no Plane project {ident:?}; known: {}", known.join(", "))));
                        return;
                    };
                    let tickets: Vec<_> = data.tickets.iter().filter(|t| t.project == project_name).cloned().collect();
                    tokio::spawn(async move {
                        let brief = |ts: Vec<&crate::plane::Ticket>| {
                            json!(ts
                                .iter()
                                .filter(|t| include_done || t.is_open())
                                .map(|t| json!({ "key": t.key, "title": t.title, "state": t.state }))
                                .collect::<Vec<_>>())
                        };
                        let r = if modules {
                            list_modules(&plane, &project_id, &tickets, brief).await
                        } else {
                            plane.cycles(&project_id).await.map(|cycles| {
                                let rows: Vec<Value> = cycles
                                    .iter()
                                    .map(|c| {
                                        let mut row = c.to_json();
                                        row["synced_tickets"] = brief(tickets.iter().filter(|t| t.cycle_id == c.id).collect());
                                        row
                                    })
                                    .collect();
                                json!({ "cycles": rows }).to_string()
                            })
                        };
                        let _ = reply.send(r);
                    });
                } else if name == "update_ticket" || name == "create_ticket" {
                    let plane = self.plane.clone().unwrap();
                    let (me, projects) = (data.me.clone(), data.projects.clone());
                    let key = args["key"].as_str().unwrap_or("").trim().to_string();
                    let parsed = if name == "update_ticket" {
                        tools::parse_ticket_edit(&args).map(TicketJob::Update)
                    } else {
                        tools::parse_new_ticket(&args, &projects).map(TicketJob::Create)
                    };
                    let job = match parsed {
                        Ok(job) => job,
                        Err(e) => {
                            let _ = reply.send(Err(e));
                            return;
                        }
                    };
                    let cache = self.plane_cache.clone();
                    tokio::spawn(async move {
                        let created = matches!(job, TicketJob::Create(_));
                        let result = match &job {
                            TicketJob::Create(new) => plane.create_ticket(new, &me, &projects).await,
                            TicketJob::Update(_) if key.is_empty() => Err(anyhow!("key is required")),
                            TicketJob::Update(edit) => plane.update_ticket(&key, edit, &me, &projects).await,
                        };
                        let (ticket, said) = match result {
                            Ok(r) => r,
                            Err(e) => {
                                let _ = reply.send(Err(e));
                                return;
                            }
                        };
                        let what = match (created, said.is_empty()) {
                            (true, true) => format!("created {}: {}", ticket.key, ticket.title),
                            (true, false) => format!("created {}: {} ({said})", ticket.key, ticket.title),
                            (false, true) => format!("{} already was like that; nothing changed", ticket.key),
                            (false, false) => format!("{}: {said}", ticket.key),
                        };
                        let mut out = ticket.to_json();
                        out["done"] = json!(what);
                        let _ = reply.send(Ok(out.to_string()));
                        if created || !said.is_empty() {
                            if let Some(c) = cache {
                                let _ = c.store_tickets(std::slice::from_ref(&ticket));
                            }
                            let _ = tx.send(AppEvent::TicketChanged { ticket, what });
                        }
                    });
                } else {
                    let query = args["query"].as_str().unwrap_or("");
                    let mine = args["mine"].as_bool().unwrap_or(true);
                    let include_done = args["include_done"].as_bool().unwrap_or(false);
                    if args["search_all"].as_bool().unwrap_or(false) {
                        let plane = self.plane.clone().unwrap();
                        let query = query.to_string();
                        tokio::spawn(async move {
                            let r = plane.search_tickets(&query).await.map(|tickets| {
                                json!({ "searched": "all of Plane", "tickets": tickets }).to_string()
                            });
                            let _ = reply.send(r);
                        });
                        return;
                    }
                    let hits: Vec<Value> = data
                        .tickets
                        .iter()
                        .filter(|t| !mine || t.assignees.contains(&data.me))
                        .filter(|t| include_done || t.is_open())
                        .filter(|t| t.matches(query))
                        .take(30)
                        .map(|t| t.to_json())
                        .collect();
                    let _ = reply.send(Ok(json!({
                        "searched": format!("{} synced tickets", data.tickets.len()),
                        "tickets": hits,
                    })
                    .to_string()));
                }
            }
            "find_mrs" | "get_mr" | "update_mr" => {
                let state = args["state"].as_str().unwrap_or("opened").to_string();
                if name == "get_mr" || (name == "find_mrs" && state != "opened") {
                    let Some(gl) = self.gitlab.clone() else {
                        let _ = reply.send(Err(anyhow!(
                            "GitLab isn't set up: add gitlab_token=... to ~/.config/simplr/credentials"
                        )));
                        return;
                    };
                    let known = match &self.mrs {
                        Some(Ok(m)) => m.clone(),
                        _ => Vec::new(),
                    };
                    let query = args["query"].as_str().unwrap_or("").to_string();
                    let want = args["mr"].as_str().unwrap_or("").to_string();
                    let get = name == "get_mr";
                    tokio::spawn(async move {
                        let r = if get {
                            gl.merge_request(&want, &known).await.map(|(mr, desc)| {
                                let mut out = mr.to_json();
                                out["description"] = json!(desc);
                                out["url"] = json!(mr.web_url);
                                out.to_string()
                            })
                        } else {
                            gl.merge_requests(&state).await.map(|mrs| {
                                let hits: Vec<Value> = mrs.iter().filter(|m| m.matches(&query)).map(|m| m.to_json()).collect();
                                Value::Array(hits).to_string()
                            })
                        };
                        let _ = reply.send(r);
                    });
                    return;
                }
                let mrs = match (&self.gitlab, &self.mrs) {
                    (None, _) => Err(anyhow!(
                        "GitLab isn't set up: add gitlab_token=... to ~/.config/simplr/credentials"
                    )),
                    (_, None) => Err(anyhow!("still loading MRs from GitLab, try again in a moment")),
                    (_, Some(Err(e))) => Err(anyhow!("loading MRs from GitLab failed: {e}")),
                    (Some(_), Some(Ok(m))) => Ok(m),
                };
                let mrs = match mrs {
                    Ok(m) => m,
                    Err(e) => {
                        let _ = reply.send(Err(e));
                        return;
                    }
                };
                if name == "find_mrs" {
                    let query = args["query"].as_str().unwrap_or("");
                    let hits: Vec<Value> = mrs.iter().filter(|m| m.matches(query)).map(|m| m.to_json()).collect();
                    let _ = reply.send(Ok(Value::Array(hits).to_string()));
                    return;
                }
                let mr = match gitlab::find_mr(mrs, args["mr"].as_str().unwrap_or("")) {
                    Ok(m) => m.clone(),
                    Err(e) => {
                        let _ = reply.send(Err(e));
                        return;
                    }
                };
                let title = args["title"].as_str().unwrap_or("").to_string();
                let gl = self.gitlab.clone().unwrap();
                tokio::spawn(async move {
                    let new = match gl.rename(&mr, &title).await {
                        Ok(n) => n,
                        Err(e) => {
                            let _ = reply.send(Err(e));
                            return;
                        }
                    };
                    let what = if new.title == mr.title {
                        format!("{} already was called that; nothing changed", new.handle())
                    } else {
                        format!("{}: title {:?} -> {:?}", new.handle(), mr.title, new.title)
                    };
                    let mut out = new.to_json();
                    out["done"] = json!(what);
                    let _ = reply.send(Ok(out.to_string()));
                    if new.title != mr.title {
                        let _ = tx.send(AppEvent::MrChanged { mr: new, what });
                    }
                });
            }
            "remember" => {
                let rule = args["rule"].as_str().unwrap_or("").trim().to_string();
                let r = if rule.is_empty() {
                    Err(anyhow!("rule is empty"))
                } else {
                    config::append_rule(&rule).map(|_| {
                        self.push(Role::Info, format!("Remembered: {rule}"));
                        "Saved to rules.md.".to_string()
                    })
                };
                let _ = reply.send(r);
            }
            other => {
                let _ = reply.send(Err(anyhow!("unknown tool {other}")));
            }
        }
    }

    /// Overlaps between proposed blocks and what's registered (minus what the
    /// proposal deletes or moves), so Claude can fix them before Oli looks.
    fn overlap_warnings(&self, p: &Proposal) -> Vec<String> {
        let touched: Vec<&str> = p
            .changes
            .iter()
            .filter_map(|c| match c {
                Change::Delete { id } | Change::Update { id, .. } => Some(id.as_str()),
                Change::Create { .. } => None,
            })
            .collect();
        let blocks = ui::proposed_blocks(p, |id| self.find_hour(id));
        let mut out = Vec::new();
        for (start, minutes, label) in &blocks {
            let end = *start + Duration::minutes(*minutes);
            for h in self.day_hours(start.date()) {
                if !h.is_time_defined || touched.contains(&h.id.as_str()) {
                    continue;
                }
                let Some(hs) = h.start() else { continue };
                let he = hs + Duration::minutes(h.minutes());
                if *start < he && hs < end {
                    out.push(format!(
                        "{label} {}-{} overlaps {} ({}-{} {})",
                        start.format("%H:%M"),
                        end.format("%H:%M"),
                        h.id,
                        hs.format("%H:%M"),
                        he.format("%H:%M"),
                        h.projectservice.name
                    ));
                }
            }
        }
        out
    }

    /// Wheel over the chat, timeline, tickets or MRs scrolls them; a click acts on what's under it; a
    /// drag selects text within one pane and copies it on release.
    fn on_mouse(&mut self, m: MouseEvent) {
        let pos = Position::new(m.column, m.row);
        match m.kind {
            MouseEventKind::ScrollUp if self.chat_area.get().contains(pos) => self.scroll_chat(3),
            MouseEventKind::ScrollDown if self.chat_area.get().contains(pos) => self.scroll_chat(-3),
            MouseEventKind::ScrollUp if self.tickets_area.get().contains(pos) => self.scroll_tickets(-1),
            MouseEventKind::ScrollDown if self.tickets_area.get().contains(pos) => self.scroll_tickets(1),
            MouseEventKind::ScrollUp if self.mrs_area.get().contains(pos) => self.scroll_mrs(-1),
            MouseEventKind::ScrollDown if self.mrs_area.get().contains(pos) => self.scroll_mrs(1),
            MouseEventKind::ScrollUp if self.timeline_area.get().contains(pos) => self.scroll_timeline(-3),
            MouseEventKind::ScrollDown if self.timeline_area.get().contains(pos) => self.scroll_timeline(3),
            MouseEventKind::Down(MouseButton::Left) if self.on_split(pos) => self.resizing = true,
            MouseEventKind::Drag(MouseButton::Left) if self.resizing => {
                let body = self.body_area.get();
                if body.width > 0 {
                    let w = (pos.x.saturating_sub(body.x) + 1) as f64 / body.width as f64;
                    self.split = w.clamp(MIN_SPLIT, 1.0 - MIN_SPLIT);
                }
            }
            MouseEventKind::Up(MouseButton::Left) if self.resizing => {
                self.resizing = false;
                save_split(self.split);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let area = self.panes.borrow().iter().rev().find(|r| r.contains(pos)).copied();
                self.selection = area.map(|area| Selection {
                    area,
                    start: pos,
                    end: pos,
                    done: false,
                    copied: false,
                });
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(s) = &mut self.selection
                    && !s.done
                {
                    let a = s.area;
                    s.end = Position::new(
                        pos.x.clamp(a.x, a.right().saturating_sub(1)),
                        pos.y.clamp(a.y, a.bottom().saturating_sub(1)),
                    );
                }
            }
            MouseEventKind::Up(MouseButton::Left) => match self.selection.take() {
                Some(s) if s.start != s.end && !s.done => self.selection = Some(Selection { done: true, ..s }),
                _ => self.click(pos, m.modifiers.contains(KeyModifiers::CONTROL)),
            },
            _ => {}
        }
    }

    /// `pos` is on the two border columns where the timeline meets the right column.
    fn on_split(&self, pos: Position) -> bool {
        let body = self.body_area.get();
        let edge = body.x + ui::timeline_width(body.width, self.split);
        body.contains(pos) && (pos.x + 1 == edge || pos.x == edge)
    }

    fn click(&mut self, pos: Position, ctrl: bool) {
        let hit = self
            .hits
            .borrow()
            .iter()
            .rev()
            .find(|(r, _)| r.contains(pos))
            .map(|(_, h)| h.clone());
        match hit {
            Some(Hit::Focus(f)) => self.focus = f,
            Some(Hit::Day(d)) => self.set_day(d),
            Some(Hit::Entry(i)) => {
                self.focus = Focus::Timeline;
                self.selected = i;
            }
            Some(Hit::Insert { url, .. }) if ctrl => {
                if let Err(e) = open_url(&url) {
                    self.status = format!("Couldn't open {url}: {e:#}");
                }
            }
            Some(Hit::Insert { text, .. }) => {
                let i = self
                    .input
                    .char_indices()
                    .nth(self.cursor)
                    .map_or(self.input.len(), |(i, _)| i);
                // Pad with spaces so it doesn't run into what's around it.
                let before = self.input[..i].chars().last().is_some_and(|c| !c.is_whitespace());
                let text = format!("{}{text} ", if before { " " } else { "" });
                self.input.insert_str(i, &text);
                self.cursor += text.chars().count();
                self.focus = Focus::Chat;
            }
            None => {}
        }
    }

    async fn on_key(&mut self, k: KeyEvent) {
        self.selection = None;
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match (k.code, ctrl) {
            (KeyCode::Char('c'), true) => self.quit = true,
            (KeyCode::Char('y'), true) => self.apply_proposal(),
            (KeyCode::Char('n'), true) => self.discard_proposal(),
            (KeyCode::Tab, _) | (KeyCode::BackTab, _) => {
                self.focus = if self.focus == Focus::Chat {
                    Focus::Timeline
                } else {
                    Focus::Chat
                }
            }
            (KeyCode::PageUp, _) => self.scroll_chat(self.chat_page()),
            (KeyCode::PageDown, _) => self.scroll_chat(-self.chat_page()),
            _ if self.focus == Focus::Chat => self.on_chat_key(k).await,
            _ => self.on_timeline_key(k),
        }
    }

    async fn on_chat_key(&mut self, k: KeyEvent) {
        let len = self.input.chars().count();
        let byte = |s: &str, c: usize| s.char_indices().nth(c).map(|(i, _)| i).unwrap_or(s.len());
        match k.code {
            KeyCode::Esc => self.focus = Focus::Timeline,
            KeyCode::Enter => self.send_chat().await,
            KeyCode::Char(c) => {
                let i = byte(&self.input, self.cursor);
                self.input.insert(i, c);
                self.cursor += 1;
            }
            KeyCode::Backspace if self.cursor > 0 => {
                let i = byte(&self.input, self.cursor - 1);
                self.input.remove(i);
                self.cursor -= 1;
            }
            KeyCode::Delete if self.cursor < len => {
                let i = byte(&self.input, self.cursor);
                self.input.remove(i);
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right if self.input.is_empty() && self.suggestion.is_some() => {
                self.input = self.suggestion.clone().unwrap();
                self.cursor = self.input.chars().count();
            }
            KeyCode::Right => self.cursor = (self.cursor + 1).min(len),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = len,
            _ => {}
        }
    }

    fn on_timeline_key(&mut self, k: KeyEvent) {
        let n = self.timed().len();
        match k.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('h') | KeyCode::Left => self.set_day(self.day - Duration::days(1)),
            KeyCode::Char('l') | KeyCode::Right => self.set_day(self.day + Duration::days(1)),
            KeyCode::Char('H') | KeyCode::Char('[') => self.set_day(self.day - Duration::days(7)),
            KeyCode::Char('L') | KeyCode::Char(']') => self.set_day(self.day + Duration::days(7)),
            KeyCode::Char('t') => self.set_day(self.today),
            KeyCode::Char('j') | KeyCode::Down if n > 0 => self.selected = (self.selected + 1).min(n - 1),
            KeyCode::Char('k') | KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Char('r') => {
                self.fetch_week(self.day);
                self.fetch_lookups();
            }
            KeyCode::Char('R') => {
                self.fetch_week(self.day);
                self.fetch_bookings();
                self.sync_plane(true);
                self.fetch_mrs();
            }
            KeyCode::Char('y') => self.apply_proposal(),
            KeyCode::Char('n') => self.discard_proposal(),
            KeyCode::Char('d') => self.propose_delete_selected(),
            KeyCode::Char('i') | KeyCode::Enter => self.focus = Focus::Chat,
            _ => {}
        }
    }
}

/// Neither side of the split gets less than this share of the width.
const MIN_SPLIT: f64 = 0.15;
const DEFAULT_SPLIT: f64 = 0.4;

fn split_path() -> Option<PathBuf> {
    Some(dirs::cache_dir()?.join("simplr").join("split"))
}

/// The split as last dragged, or the default.
fn load_split() -> f64 {
    split_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|s| (MIN_SPLIT..=1.0 - MIN_SPLIT).contains(s))
        .unwrap_or(DEFAULT_SPLIT)
}

/// Best effort: losing it only means the default next run.
fn save_split(split: f64) {
    if let Some(p) = split_path() {
        let _ = p.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(p, format!("{split:.3}\n"));
    }
}

/// In the data dir rather than the cache: clearing caches shouldn't reset it.
fn cost_total_path() -> Option<PathBuf> {
    Some(dirs::data_dir()?.join("simplr").join("cost_usd"))
}

fn read_cost_total() -> f64 {
    cost_total_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .unwrap_or(0.0)
}

/// Adds `usd` to the total on disk and returns the new total. Rereads first
/// so two simplrs running at once both count. Best effort, like the split.
fn add_to_cost_total(usd: f64) -> f64 {
    let total = read_cost_total() + usd;
    if let Some(p) = cost_total_path() {
        let _ = p.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(p, format!("{total:.6}\n"));
    }
    total
}

/// Opens `url` in the default browser, detached and silent so it can't
/// draw over the TUI.
fn open_url(url: &str) -> Result<()> {
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let mut child = std::process::Command::new(opener)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| anyhow!("{opener}: {e}"))?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// A ticket Oli booked hours on, found from the `[KEY]` prefix of notes.
#[derive(Debug, Clone)]
pub struct Tracked {
    pub key: String,
    pub minutes: i64,
    pub last: NaiveDate,
}

fn tracked_from(hours: &[Hour]) -> Vec<Tracked> {
    let mut map: BTreeMap<String, Tracked> = BTreeMap::new();
    for h in hours {
        let (Some(date), Some(key)) = (h.date(), h.note.as_deref().and_then(crate::plane::note_key)) else {
            continue;
        };
        let t = map.entry(key.clone()).or_insert(Tracked {
            key,
            minutes: 0,
            last: date,
        });
        t.minutes += h.minutes();
        t.last = t.last.max(date);
    }
    let mut v: Vec<Tracked> = map.into_values().collect();
    v.sort_by_key(|t| std::cmp::Reverse(t.last));
    v
}

fn targets_from(hours: &[Hour]) -> Vec<Target> {
    let mut map: BTreeMap<(String, String, String), Target> = BTreeMap::new();
    for h in hours {
        let Some(date) = h.date() else { continue };
        let key = (
            h.project.id.clone(),
            h.projectservice.id.clone(),
            h.hour_type.id.clone(),
        );
        let t = map.entry(key).or_insert_with(|| Target {
            project_id: h.project.id.clone(),
            project: h.project.name.clone(),
            projectservice_id: h.projectservice.id.clone(),
            service: h.projectservice.name.clone(),
            type_id: h.hour_type.id.clone(),
            hour_type: h.hour_type.label.clone(),
            count: 0,
            last_used: date,
        });
        t.count += 1;
        t.last_used = t.last_used.max(date);
    }
    let mut v: Vec<Target> = map.into_values().collect();
    v.sort_by_key(|t| std::cmp::Reverse(t.count));
    v
}

fn proposal_dates(p: &Proposal, find: impl Fn(&str) -> Option<Hour>) -> Vec<NaiveDate> {
    let mut out = Vec::new();
    for c in &p.changes {
        match c {
            Change::Create { hour, .. } => out.push(hour.start.date()),
            Change::Update { id, changes } => {
                out.extend(find(id).and_then(|h| h.date()));
                out.extend(changes.start.map(|s| s.date()));
            }
            Change::Delete { id } => out.extend(find(id).and_then(|h| h.date())),
        }
    }
    out
}

/// Deletes first, then updates, then creates, so a "move" never overlaps itself.
/// Stops at the first failure and says how far it got.
async fn apply(api: &Simplicate, p: &Proposal) -> Result<String> {
    let mut ordered: Vec<&Change> = p.changes.iter().collect();
    ordered.sort_by_key(|c| match c {
        Change::Delete { .. } => 0,
        Change::Update { .. } => 1,
        Change::Create { .. } => 2,
    });
    let (mut created, mut updated, mut deleted) = (0, 0, 0);
    for c in ordered {
        let r = match c {
            Change::Delete { id } => api.delete_hour(id).await.map(|_| deleted += 1),
            Change::Update { id, changes } => api.update_hour(id, changes).await.map(|_| updated += 1),
            Change::Create { hour, .. } => api.create_hour(hour).await.map(|_| created += 1),
        };
        if let Err(e) = r {
            return Err(anyhow!(
                "{e:#} (after {created} created, {updated} updated, {deleted} deleted)"
            ));
        }
    }
    Ok(format!("{created} created, {updated} updated, {deleted} deleted"))
}

pub async fn run(api: Simplicate, plane: Option<Plane>, gitlab: Option<GitLab>, model: String) -> Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let runtime_dir = dirs::runtime_dir().unwrap_or_else(std::env::temp_dir);
    let socket = runtime_dir.join(format!("simplr-{}.sock", std::process::id()));
    crate::bridge::listen(&socket, tx.clone())?;

    let mut app = App::new(
        api,
        plane,
        gitlab,
        model,
        include_str!("prompt.md").to_string(),
        socket.clone(),
        tx.clone(),
    );
    app.ensure_loaded();
    app.fetch_history();
    app.fetch_lookups();
    if let Err(e) = app.start_claude() {
        app.push(Role::Error, format!("{e:#}"));
    }

let term_tx = tx.clone();
    tokio::spawn(async move {
        let mut events = EventStream::new();
        while let Some(Ok(ev)) = events.next().await {
            if term_tx.send(AppEvent::Term(ev)).is_err() {
                break;
            }
        }
    });
    let tick_tx = tx.clone();
    tokio::spawn(async move {
        let mut iv = tokio::time::interval(std::time::Duration::from_millis(250));
        loop {
            iv.tick().await;
            if tick_tx.send(AppEvent::Tick).is_err() {
                break;
            }
        }
    });

    let mut terminal = ratatui::init();
    // For the wheel over the chat; most terminals still select text with Shift held.
    let _ = crossterm::execute!(std::io::stdout(), EnableMouseCapture);
    let result = async {
        while !app.quit {
            let frame = terminal.draw(|f| ui::draw(f, &app))?;
            if let Some(s) = &mut app.selection
                && s.done
                && !s.copied
            {
                s.copied = true;
                let text = ui::selected_text(frame.buffer, s);
                app.status = match copy_to_clipboard(&text) {
                    Ok(()) => format!("Copied {} characters.", text.chars().count()),
                    Err(e) => format!("Copying failed: {e}"),
                };
            }
            let Some(ev) = rx.recv().await else { break };
            app.handle(ev).await;
            // Drain whatever else is queued before redrawing (streaming deltas come in bursts).
            while let Ok(ev) = rx.try_recv() {
                app.handle(ev).await;
            }
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let _ = crossterm::execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    let _ = std::fs::remove_file(&socket);
    result
}

/// Asks the terminal to put `text` on the clipboard (OSC 52; Alacritty,
/// kitty, WezTerm, foot and tmux with `set-clipboard on` all do this).
fn copy_to_clipboard(text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut out = std::io::stdout();
    write!(out, "\x1b]52;c;{}\x07", base64(text.as_bytes()))?;
    out.flush()
}

fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Headless one-shot: sends `text` as if typed in the chat, runs the turn
/// (tool calls included) and prints the transcript and any proposal. For
/// debugging the Claude side without a terminal UI.
pub async fn ask(
    api: Simplicate,
    plane: Option<Plane>,
    gitlab: Option<GitLab>,
    model: String,
    text: String,
) -> Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let runtime_dir = dirs::runtime_dir().unwrap_or_else(std::env::temp_dir);
    let socket = runtime_dir.join(format!("simplr-{}.sock", std::process::id()));
    crate::bridge::listen(&socket, tx.clone())?;

    let mut app = App::new(
        api,
        plane,
        gitlab,
        model,
        include_str!("prompt.md").to_string(),
        socket.clone(),
        tx.clone(),
    );
    app.ensure_loaded();
    app.fetch_lookups();
    // Let the week and targets load first so tools see the same state the TUI would.
    while app.loading > 0
        || app.targets.is_none()
        || app.plane_syncing
        || (app.plane.is_some() && app.plane_data.is_none())
    {
        let Some(ev) = rx.recv().await else { break };
        app.handle(ev).await;
    }
    app.input = text;
    app.send_chat().await;
    while app.busy {
        let Some(ev) = rx.recv().await else { break };
        app.handle(ev).await;
    }
    let _ = std::fs::remove_file(&socket);

    for m in &app.chat[1..] {
        let tag = match m.role {
            Role::User => "you",
            Role::Assistant => "claude",
            Role::Tool => "tool",
            Role::Info => "info",
            Role::Error => "error",
        };
        println!("[{tag}] {}", m.text.trim());
    }
    if let Some(p) = &app.proposal {
        println!("\nPROPOSAL: {}", p.summary);
        for c in &p.changes {
            println!("  {c:?}");
        }
    }
    println!("\ncost ${:.4}", app.cost_usd);
    Ok(())
}

/// Loads real data and renders a single frame as text, without a terminal or
/// Claude. For checking layout changes.
pub async fn preview(
    api: Simplicate,
    plane: Option<Plane>,
    gitlab: Option<GitLab>,
    model: String,
    width: u16,
    height: u16,
) -> Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let socket = std::env::temp_dir().join("simplr-preview.sock");
    let mut app = App::new(api, plane, gitlab, model, String::new(), socket, tx);
    app.ensure_loaded();
    app.fetch_lookups();
    let settled = |a: &App| {
        a.loading == 0
            && a.targets.is_some()
            && !a.plane_syncing
            && !a.mrs_loading
            && (a.plane.is_none()
                || matches!(a.plane_data, Some(Err(_)))
                || {
                    // Wait for the one-by-one fetch of older tracked tickets too.
                    matches!(&a.plane_data, Some(Ok(d)) if a.requested_keys.iter().all(|k| d.tickets.iter().any(|t| &t.key == k)) || a.requested_keys.is_empty() && a.plane_data.is_some())
                })
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while !settled(&app) {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(ev)) => app.handle(ev).await,
            _ => break,
        }
    }
    // Let a last MoreTickets batch land.
    while let Ok(Some(ev)) = tokio::time::timeout(std::time::Duration::from_millis(1500), rx.recv()).await {
        app.handle(ev).await;
    }
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))?;
    term.draw(|f| ui::draw(f, &app))?;
    let buf = term.backend().buffer();
    for y in 0..height {
        let line: String = (0..width).map(|x| buf[(x, y)].symbol().to_string()).collect();
        println!("{}", line.trim_end());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_pads() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64("VIT-342 ✓".as_bytes()), "VklULTM0MiDinJM=");
    }

    #[test]
    fn today_makes_up_the_average() {
        // Two weeks, 2h short in all: this week needs 34h. On the last day,
        // with 24h in, today takes all of what's left.
        assert_eq!(today_for_avg(32.0, &[30.0, 32.0], 24.0, 4), 10.0);
        // At the start of the week it's shared over four days.
        assert_eq!(today_for_avg(32.0, &[30.0, 32.0], 0.0, 7), 8.5);
        assert_eq!(today_for_avg(32.0, &[30.0, 32.0], 17.0, 5), 8.5);
        // Ahead of target: a shorter day brings the average back down.
        assert_eq!(today_for_avg(32.0, &[36.0], 24.0, 4), 4.0);
        assert_eq!(today_for_avg(32.0, &[40.0], 30.0, 4), 0.0);
        // Never more days than the week has left.
        assert_eq!(today_for_avg(32.0, &[32.0], 0.0, 2), 16.0);
    }

    #[test]
    fn selections_run_in_reading_order() {
        let s = Selection {
            area: Rect::new(10, 0, 10, 5),
            start: Position::new(15, 3),
            end: Position::new(12, 1),
            done: false,
            copied: false,
        };
        assert!(s.contains(Position::new(12, 1)));
        assert!(!s.contains(Position::new(11, 1)));
        assert!(s.contains(Position::new(19, 2)), "middle rows span the pane");
        assert!(s.contains(Position::new(10, 3)));
        assert!(!s.contains(Position::new(16, 3)));
        assert!(!s.contains(Position::new(5, 2)), "outside the pane");
    }
}

/// `list_modules`: a project's modules with the synced tickets in each. Plane
/// only says which items are in a module one module at a time.
async fn list_modules(
    plane: &crate::plane::Plane,
    project_id: &str,
    tickets: &[crate::plane::Ticket],
    brief: impl Fn(Vec<&crate::plane::Ticket>) -> Value,
) -> Result<String> {
    let mut rows = Vec::new();
    for m in plane.modules(project_id).await? {
        let items = if m.total > 0 {
            plane.module_items(project_id, &m.id).await?
        } else {
            Vec::new()
        };
        let mut row = m.to_json();
        row["synced_tickets"] = brief(tickets.iter().filter(|t| items.contains(&t.id)).collect());
        row["tickets_not_synced"] = json!(items.len().saturating_sub(tickets.iter().filter(|t| items.contains(&t.id)).count()));
        rows.push(row);
    }
    Ok(json!({ "modules": rows }).to_string())
}
