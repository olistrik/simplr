//! Plane REST API (`{base_url}/api/v1/...`, `X-API-Key` auth).
//!
//! Endpoint notes, as verified live by stalker against the same workspace:
//! - workspace-wide listing is `workspaces/{ws}/work-items/` (not `issues/`),
//!   ordered by `-updated_at`, cursor-paged with `{per_page}:{page}:0` cursors.
//! - a single ticket by key is `workspaces/{ws}/issues/{KEY-123}/`.
//! - work items carry their project as an id, so keys (`VIT-342`) are built
//!   from the project's `identifier` + the item's `sequence_id`.
//! - states are per project: `projects/{id}/states/`; members are
//!   workspace-wide: `members/` (a plain list).
//! - writes go to `projects/{id}/work-items/[{item}/]` (POST / PATCH). A
//!   fetched ticket lists assignees as member objects.
//! - cycles are per project: `projects/{id}/cycles/` (their `status` is always
//!   null, so it's worked out from the dates). A work item names its cycle in
//!   `cycle_id`, but that can't be written through the work item: it's changed
//!   with POST `cycles/{cycle}/cycle-issues/` (`{"issues": [item]}`, which also
//!   moves it out of another cycle) and DELETE `cycles/{cycle}/cycle-issues/{item}/`.
//! - modules work like cycles (`projects/{id}/modules/`, `module-issues/`), but a
//!   ticket can be in several, and work items don't say which: only
//!   `modules/{m}/module-issues/` lists a module's items (their `id` is the work item id).

use anyhow::{Context, Result, bail};
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Mutex as SyncMutex;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::config::PlaneConfig;

/// Plane allows one request per second per key.
const MIN_INTERVAL: Duration = Duration::from_millis(1050);

pub struct Plane {
    http: reqwest::Client,
    cfg: PlaneConfig,
    /// When the next request may go out. Every request, from any task, takes
    /// the next slot, so concurrent callers queue up instead of tripping a 429.
    next_slot: Mutex<Instant>,
    /// Looked up on the first write that needs them; they rarely change.
    states: SyncMutex<HashMap<String, Vec<State>>>,
    members: SyncMutex<Option<Vec<Member>>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub identifier: String,
    pub name: String,
}

/// A step in a project's workflow, e.g. "In Progress" (group `started`).
#[derive(Debug, Clone)]
pub struct State {
    pub id: String,
    pub name: String,
    pub group: String,
}

#[derive(Debug, Clone)]
pub struct Member {
    pub id: String,
    pub display_name: String,
    pub first_name: String,
    pub last_name: String,
    pub email: String,
}

/// A time-boxed batch of work in a project (a sprint).
#[derive(Debug, Clone)]
pub struct Cycle {
    pub id: String,
    pub name: String,
    /// `YYYY-MM-DD`; empty for a draft cycle.
    pub start: String,
    pub end: String,
    /// draft | upcoming | current | completed
    pub status: &'static str,
    pub total: u64,
}

/// Characters of a ticket description `get_ticket` returns per call.
const DESCRIPTION_PAGE: usize = 8000;

impl Cycle {
    fn from(v: &Value) -> Self {
        let day = |k: &str| s(&v[k]).get(..10).unwrap_or("").to_string();
        let start = timestamp(&s(&v["start_date"]));
        let end = timestamp(&s(&v["end_date"]));
        let now = chrono::Utc::now();
        let status = match (start, end) {
            (Some(a), Some(_)) if now < a => "upcoming",
            (Some(a), Some(b)) if a <= now && now <= b => "current",
            (Some(_), Some(_)) => "completed",
            _ => "draft",
        };
        Self {
            id: s(&v["id"]),
            name: s(&v["name"]),
            start: day("start_date"),
            end: day("end_date"),
            status,
            total: v["total_issues"].as_u64().unwrap_or(0),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name, "status": self.status,
            "start": self.start, "end": self.end, "tickets": self.total,
        })
    }
}

/// A way to group a project's tickets by theme or feature; a ticket can be in several.
#[derive(Debug, Clone)]
pub struct Module {
    pub id: String,
    pub name: String,
    /// backlog | planned | in-progress | paused | completed | cancelled
    pub status: String,
    /// `YYYY-MM-DD`; empty when not set.
    pub start: String,
    pub target: String,
    pub total: u64,
}

impl Module {
    fn from(v: &Value) -> Self {
        let day = |k: &str| s(&v[k]).get(..10).unwrap_or("").to_string();
        Self {
            id: s(&v["id"]),
            name: s(&v["name"]),
            status: s(&v["status"]),
            start: day("start_date"),
            target: day("target_date"),
            total: v["total_issues"].as_u64().unwrap_or(0),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name, "status": self.status,
            "start": self.start, "target": self.target, "tickets": self.total,
        })
    }
}

/// What to change on a ticket, as names; resolved to Plane ids on write.
/// `assign` and `unassign` take member names or "me".
#[derive(Debug, Clone, Default)]
pub struct TicketEdit {
    /// Only for updates; a new ticket's title is `NewTicket::title`.
    pub title: Option<String>,
    pub state: Option<String>,
    pub assign: Vec<String>,
    pub unassign: Vec<String>,
    pub priority: Option<String>,
    /// A cycle name, `current`, `next`, or `none` to take it out of its cycle.
    pub cycle: Option<String>,
    /// Module names to put the ticket in / take it out of.
    pub add_modules: Vec<String>,
    pub remove_modules: Vec<String>,
}

/// A ticket to create. `parent` (a key) makes it a sub-ticket of that one.
#[derive(Debug, Clone, Default)]
pub struct NewTicket {
    /// Plane's project id; may be left out when there's a parent.
    pub project_id: Option<String>,
    pub title: String,
    pub description: String,
    pub parent: Option<String>,
    pub fields: TicketEdit,
}

const PRIORITIES: [&str; 5] = ["urgent", "high", "medium", "low", "none"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ticket {
    /// Plane's id for the work item; stays put when a ticket changes project.
    pub id: String,
    pub key: String,
    pub title: String,
    pub state: String,
    /// backlog | unstarted | started | completed | cancelled | triage
    pub state_group: String,
    pub project: String,
    pub assignees: Vec<String>,
    pub priority: String,
    /// Plane's id of the cycle it's in; empty when it's in none.
    #[serde(default)]
    pub cycle_id: String,
    /// Full RFC 3339 timestamp, as Plane gives it.
    pub updated_at: String,
}

impl Ticket {
    pub fn is_open(&self) -> bool {
        !matches!(self.state_group.as_str(), "completed" | "cancelled")
    }

    /// Every word of `query` appears in the key or title (case-insensitive).
    pub fn matches(&self, query: &str) -> bool {
        let hay = format!("{} {}", self.key, self.title).to_lowercase();
        query.to_lowercase().split_whitespace().all(|w| hay.contains(w))
    }

    pub fn to_json(&self) -> Value {
        json!({
            "key": self.key, "title": self.title, "state": self.state,
            "project": self.project, "priority": self.priority,
            "updated_at": self.updated_at.get(..10).unwrap_or(""),
        })
    }
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

/// `state` is an object with `expand=state`, a bare id without it.
fn state_of(v: &Value) -> (String, String) {
    match &v["state"] {
        Value::Object(_) => (s(&v["state"]["name"]), s(&v["state"]["group"])),
        _ => ("?".into(), "unknown".into()),
    }
}

pub fn timestamp(s: &str) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(s).ok()
}

/// The project id of a raw work item.
pub fn project_id(v: &Value) -> &str {
    v["project"].as_str().unwrap_or("")
}

pub fn ticket_from(v: &Value, projects: &HashMap<String, Project>) -> Ticket {
    let project = projects.get(project_id(v));
    let key = match (project, v["sequence_id"].as_u64()) {
        (Some(p), Some(seq)) => format!("{}-{seq}", p.identifier),
        (_, Some(seq)) => format!("#{seq}"),
        _ => s(&v["id"]),
    };
    let (state, state_group) = state_of(v);
    let assignees = assignee_ids(v);
    Ticket {
        id: s(&v["id"]),
        key,
        title: s(&v["name"]),
        state,
        state_group,
        project: project.map(|p| p.name.clone()).unwrap_or_default(),
        assignees,
        priority: s(&v["priority"]),
        cycle_id: s(&v["cycle_id"]),
        updated_at: s(&v["updated_at"]),
    }
}

impl Plane {
    pub fn new(cfg: PlaneConfig) -> Self {
        Self {
            http: reqwest::Client::new(),
            cfg,
            next_slot: Mutex::new(Instant::now()),
            states: Default::default(),
            members: Default::default(),
        }
    }

    /// Waits for this request's slot and reserves the one after it.
    async fn wait_turn(&self, extra: Duration) {
        let at = {
            let mut slot = self.next_slot.lock().await;
            let at = (*slot + extra).max(Instant::now());
            *slot = at + MIN_INTERVAL;
            at
        };
        tokio::time::sleep_until(at).await;
    }

    async fn get(&self, path: &str) -> Result<Value> {
        self.request(reqwest::Method::GET, path, None).await
    }

    /// A 429 is retried once, writes included: Plane didn't act on it.
    async fn request(&self, method: reqwest::Method, path: &str, body: Option<&Value>) -> Result<Value> {
        let url = format!("{}/api/v1/{path}", self.cfg.base_url);
        let mut backoff = Duration::ZERO;
        let (status, text) = loop {
            self.wait_turn(backoff).await;
            let mut req = self
                .http
                .request(method.clone(), &url)
                .header("X-API-Key", &self.cfg.api_key);
            if let Some(b) = body {
                req = req.json(b);
            }
            let resp = req.send().await.with_context(|| format!("{method} plane {path}"))?;
            let status = resp.status();
            // Shouldn't happen with the pacing above, but another client on the
            // same key (stalker, say) shares the budget: wait it out once.
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS && backoff.is_zero() {
                let secs = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(2);
                backoff = Duration::from_secs(secs.clamp(1, 60));
                continue;
            }
            break (status, resp.text().await?);
        };
        if !status.is_success() {
            bail!(
                "{method} plane {path}: HTTP {status}: {}",
                text.chars().take(300).collect::<String>()
            );
        }
        // A DELETE answers 204 with no body.
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).with_context(|| format!("parsing plane {path}"))
    }

    fn ws(&self, rest: &str) -> String {
        format!("workspaces/{}/{rest}", self.cfg.workspace)
    }

    /// A ticket's page in Plane's web app. Plane cloud serves the app from
    /// `app.` and the API from `api.`; a self-hosted Plane serves both from one host.
    pub fn ticket_url(&self, key: &str) -> String {
        let web = self.cfg.base_url.replacen("://api.", "://app.", 1);
        format!("{web}/{}/browse/{key}/", self.cfg.workspace)
    }

    /// The token owner's user id.
    pub async fn me(&self) -> Result<String> {
        Ok(s(&self.get("users/me/").await?["id"]))
    }

    pub async fn projects(&self) -> Result<HashMap<String, Project>> {
        let v = self.get(&self.ws("projects/?per_page=100")).await?;
        let rows = v["results"].as_array().or(v.as_array()).cloned().unwrap_or_default();
        Ok(rows
            .iter()
            .map(|p| {
                (
                    s(&p["id"]),
                    Project {
                        identifier: s(&p["identifier"]),
                        name: s(&p["name"]),
                    },
                )
            })
            .collect())
    }

    /// What a cache of this Plane's data belongs to, without putting the key
    /// itself on disk.
    pub fn cache_scope(&self) -> String {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.cfg.api_key.hash(&mut h);
        format!("{} {} {:x}", self.cfg.base_url, self.cfg.workspace, h.finish())
    }

    /// Raw work items, most recently updated first: those updated at or after
    /// `since`, or the `max_pages * per_page` most recent without one. The flag is
    /// false when `since` wasn't reached within `max_pages`.
    pub async fn changed_tickets(
        &self,
        since: Option<&str>,
        per_page: u32,
        max_pages: u32,
    ) -> Result<(Vec<Value>, bool)> {
        let since = since.and_then(timestamp);
        let mut out = Vec::new();
        for page in 0..max_pages {
            let mut path = self.ws(&format!(
                "work-items/?per_page={per_page}&order_by=-updated_at&expand=state"
            ));
            if page > 0 {
                path += &format!("&cursor={per_page}:{page}:0");
            }
            let v = self.get(&path).await?;
            for row in v["results"].as_array().cloned().unwrap_or_default() {
                // Equal timestamps are taken again: not all of them may have been seen.
                let at = row["updated_at"].as_str().and_then(timestamp);
                if let (Some(since), Some(at)) = (since, at)
                    && at < since
                {
                    return Ok((out, true));
                }
                out.push(row);
            }
            if v["next_page_results"] != true {
                return Ok((out, true));
            }
        }
        Ok((out, since.is_none()))
    }

    /// One ticket by key, with its description (and cycle), as compact JSON for Claude.
    /// The description comes in pages of `DESCRIPTION_PAGE` characters from
    /// `offset`; when more is left, `next_offset` says where to continue.
    pub async fn ticket(&self, key: &str, projects: &HashMap<String, Project>, offset: usize) -> Result<Value> {
        let (t, desc) = self.ticket_with_description(key, projects).await?;
        let total = desc.chars().count();
        let page: String = desc.chars().skip(offset).take(DESCRIPTION_PAGE).collect();
        let mut out = t.to_json();
        out["description"] = json!(page);
        out["description_length"] = json!(total);
        if offset + DESCRIPTION_PAGE < total {
            out["next_offset"] = json!(offset + DESCRIPTION_PAGE);
        }
        if !t.cycle_id.is_empty()
            && let Some(project) = project_by_name(projects, &t.project)
            && let Ok(cycles) = self.cycles(project).await
        {
            out["cycle"] = json!(cycles.iter().find(|c| c.id == t.cycle_id).map(|c| c.name.clone()));
        }
        Ok(out)
    }

    pub async fn ticket_with_description(
        &self,
        key: &str,
        projects: &HashMap<String, Project>,
    ) -> Result<(Ticket, String)> {
        let key = key.trim().to_uppercase();
        let v = self.get(&self.ws(&format!("issues/{key}/?expand=state"))).await?;
        let mut t = ticket_from(&v, projects);
        t.key = key;
        Ok((t, s(&v["description_stripped"])))
    }

    /// Any work item in the workspace by words in its title or key, whatever
    /// its state or assignee, straight from Plane (the local sync only has
    /// recent tickets). Plane's search gives no state; `get_ticket` has it.
    pub async fn search_tickets(&self, query: &str) -> Result<Vec<Value>> {
        if query.trim().is_empty() {
            bail!("search_all needs a query");
        }
        let url = reqwest::Url::parse_with_params("http://x/", [("search", query.trim())])?;
        let v = self
            .get(&self.ws(&format!("work-items/search/?{}", url.query().unwrap_or(""))))
            .await?;
        Ok(v["issues"]
            .as_array()
            .into_iter()
            .flatten()
            .take(30)
            .map(|i| {
                json!({
                    "key": format!("{}-{}", s(&i["project__identifier"]), i["sequence_id"]),
                    "title": s(&i["name"]),
                })
            })
            .collect())
    }

    /// A project's cycles, oldest first.
    pub async fn cycles(&self, project_id: &str) -> Result<Vec<Cycle>> {
        let v = self
            .get(&self.ws(&format!("projects/{project_id}/cycles/?per_page=100")))
            .await?;
        let rows = v["results"].as_array().or(v.as_array()).cloned().unwrap_or_default();
        let mut cycles: Vec<Cycle> = rows.iter().map(Cycle::from).collect();
        cycles.sort_by(|a, b| a.start.cmp(&b.start));
        Ok(cycles)
    }

    /// Puts a work item in the cycle `want` names (see `pick_cycle`), or out of
    /// its cycle for `none`. `cur` is the id of the cycle it's in now. Returns
    /// the id of the cycle it ends up in and what changed, in words (empty if
    /// nothing had to).
    async fn set_cycle(&self, project_id: &str, item_id: &str, cur: &str, want: &str) -> Result<(String, String)> {
        let cycles = self.cycles(project_id).await?;
        let name_of = |id: &str| {
            cycles
                .iter()
                .find(|c| c.id == id)
                .map_or("?".to_string(), |c| c.name.clone())
        };
        if want.trim().eq_ignore_ascii_case("none") {
            if cur.is_empty() {
                return Ok((String::new(), String::new()));
            }
            let path = self.ws(&format!("projects/{project_id}/cycles/{cur}/cycle-issues/{item_id}/"));
            self.request(reqwest::Method::DELETE, &path, None).await?;
            return Ok((String::new(), format!("cycle {} -> none", name_of(cur))));
        }
        let cycle = pick_cycle(&cycles, want)?;
        if cycle.id == cur {
            return Ok((cur.to_string(), String::new()));
        }
        let path = self.ws(&format!("projects/{project_id}/cycles/{}/cycle-issues/", cycle.id));
        self.request(reqwest::Method::POST, &path, Some(&json!({ "issues": [item_id] })))
            .await?;
        let said = if cur.is_empty() {
            format!("cycle {}", cycle.name)
        } else {
            format!("cycle {} -> {}", name_of(cur), cycle.name)
        };
        Ok((cycle.id, said))
    }

    /// A project's modules, by name.
    pub async fn modules(&self, project_id: &str) -> Result<Vec<Module>> {
        let v = self
            .get(&self.ws(&format!("projects/{project_id}/modules/?per_page=100")))
            .await?;
        let rows = v["results"].as_array().or(v.as_array()).cloned().unwrap_or_default();
        let mut modules: Vec<Module> = rows.iter().map(Module::from).collect();
        modules.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        Ok(modules)
    }

    /// The Plane ids of the work items in a module.
    pub async fn module_items(&self, project_id: &str, module_id: &str) -> Result<Vec<String>> {
        let path = format!("projects/{project_id}/modules/{module_id}/module-issues/?per_page=100");
        let v = self.get(&self.ws(&path)).await?;
        let rows = v["results"].as_array().or(v.as_array()).cloned().unwrap_or_default();
        Ok(rows.iter().map(|r| s(&r["id"])).filter(|i| !i.is_empty()).collect())
    }

    /// Puts a work item in the modules `add` names and takes it out of those in
    /// `remove`. Returns what changed, in words. Plane takes adding to a module
    /// the item is in already as nothing to do; removing from one it's not in fails.
    async fn set_modules(&self, project_id: &str, item_id: &str, add: &[String], remove: &[String]) -> Result<Vec<String>> {
        let modules = self.modules(project_id).await?;
        let mut said = Vec::new();
        // Resolve every name first, so a typo changes nothing.
        let add: Vec<Module> = add.iter().map(|w| pick_module(&modules, w)).collect::<Result<_>>()?;
        let remove: Vec<Module> = remove.iter().map(|w| pick_module(&modules, w)).collect::<Result<_>>()?;
        for m in add {
            let path = self.ws(&format!("projects/{project_id}/modules/{}/module-issues/", m.id));
            self.request(reqwest::Method::POST, &path, Some(&json!({ "issues": [item_id] })))
                .await?;
            said.push(format!("added to module {}", m.name));
        }
        for m in remove {
            let path = self.ws(&format!("projects/{project_id}/modules/{}/module-issues/{item_id}/", m.id));
            self.request(reqwest::Method::DELETE, &path, None).await?;
            said.push(format!("removed from module {}", m.name));
        }
        Ok(said)
    }

    async fn states(&self, project_id: &str) -> Result<Vec<State>> {
        if let Some(st) = self.states.lock().unwrap().get(project_id) {
            return Ok(st.clone());
        }
        let v = self.get(&self.ws(&format!("projects/{project_id}/states/"))).await?;
        let rows = v["results"].as_array().or(v.as_array()).cloned().unwrap_or_default();
        let states: Vec<State> = rows
            .iter()
            .map(|r| State {
                id: s(&r["id"]),
                name: s(&r["name"]),
                group: s(&r["group"]),
            })
            .collect();
        self.states
            .lock()
            .unwrap()
            .insert(project_id.to_string(), states.clone());
        Ok(states)
    }

    async fn members(&self) -> Result<Vec<Member>> {
        if let Some(m) = &*self.members.lock().unwrap() {
            return Ok(m.clone());
        }
        let v = self.get(&self.ws("members/")).await?;
        let rows = v["results"].as_array().or(v.as_array()).cloned().unwrap_or_default();
        let members: Vec<Member> = rows
            .iter()
            .map(|r| Member {
                id: s(&r["id"]),
                display_name: s(&r["display_name"]),
                first_name: s(&r["first_name"]),
                last_name: s(&r["last_name"]),
                email: s(&r["email"]),
            })
            .collect();
        *self.members.lock().unwrap() = Some(members.clone());
        Ok(members)
    }

    /// Resolves `edit` against the project's states and the members into a
    /// request body, given the ticket's current values (`cur`, raw, if any).
    /// Also returns what changes, in words, and the new state for the reply.
    /// The cycle isn't part of the body; see `set_cycle`.
    async fn edit_body(
        &self,
        project_id: &str,
        cur: Option<&Value>,
        edit: &TicketEdit,
        me: &str,
    ) -> Result<(serde_json::Map<String, Value>, Vec<String>, Option<State>)> {
        let mut body = serde_json::Map::new();
        let mut said = Vec::new();
        let mut new_state = None;
        if let Some(t) = edit.title.as_deref().map(str::trim) {
            if t.is_empty() {
                bail!("title can't be empty");
            }
            let before = cur.map(|c| s(&c["name"]));
            if before.as_deref() != Some(t) {
                said.push(match before {
                    Some(b) => format!("title {b:?} -> {t:?}"),
                    None => format!("title {t:?}"),
                });
                body.insert("name".into(), json!(t));
            }
        }
        if let Some(want) = &edit.state {
            let st = pick_state(&self.states(project_id).await?, want)?;
            let cur_state = cur.map(|c| &c["state"]);
            if cur_state.is_none_or(|c| c["id"] != st.id.as_str()) {
                said.push(match cur_state {
                    Some(c) => format!("state {} -> {}", s(&c["name"]), st.name),
                    None => format!("state {}", st.name),
                });
                body.insert("state".into(), json!(st.id));
                new_state = Some(st);
            }
        }
        if !edit.assign.is_empty() || !edit.unassign.is_empty() {
            let members = self.members().await?;
            let before: Vec<String> = cur.map(assignee_ids).unwrap_or_default();
            let mut ids = before.clone();
            for name in &edit.assign {
                let m = pick_member(&members, name, me)?;
                if !ids.contains(&m.id) {
                    ids.push(m.id.clone());
                    said.push(format!("assigned {}", m.display_name));
                }
            }
            for name in &edit.unassign {
                let m = pick_member(&members, name, me)?;
                if ids.contains(&m.id) {
                    ids.retain(|i| i != &m.id);
                    said.push(format!("unassigned {}", m.display_name));
                }
            }
            if ids != before {
                body.insert("assignees".into(), json!(ids));
            }
        }
        if let Some(p) = &edit.priority {
            let p = p.trim().to_lowercase();
            if !PRIORITIES.contains(&p.as_str()) {
                bail!("priority must be one of {}", PRIORITIES.join(", "));
            }
            let before = cur.map(|c| s(&c["priority"]));
            if before.as_deref() != Some(p.as_str()) {
                said.push(match before {
                    Some(b) => format!("priority {b} -> {p}"),
                    None => format!("priority {p}"),
                });
                body.insert("priority".into(), json!(p));
            }
        }
        Ok((body, said, new_state))
    }

    /// Changes a ticket's state, assignees, priority or cycle. Returns the
    /// ticket as it is now and what changed, in words (empty when nothing had to).
    pub async fn update_ticket(
        &self,
        key: &str,
        edit: &TicketEdit,
        me: &str,
        projects: &HashMap<String, Project>,
    ) -> Result<(Ticket, String)> {
        let key = key.trim().to_uppercase();
        let cur = self.get(&self.ws(&format!("issues/{key}/?expand=state"))).await?;
        let project = project_id(&cur).to_string();
        let (body, mut said, new_state) = self.edit_body(&project, Some(&cur), edit, me).await?;
        let mut v = if body.is_empty() {
            cur.clone()
        } else {
            let path = self.ws(&format!("projects/{project}/work-items/{}/", s(&cur["id"])));
            self.request(reqwest::Method::PATCH, &path, Some(&Value::Object(body)))
                .await?
        };
        with_state(&mut v, new_state.as_ref(), &cur["state"]);
        // The PATCH response may not carry the cycle; start from what the ticket had.
        v["cycle_id"] = cur["cycle_id"].clone();
        if let Some(want) = &edit.cycle {
            let (cycle_id, w) = self
                .set_cycle(&project, &s(&cur["id"]), &s(&cur["cycle_id"]), want)
                .await?;
            if !w.is_empty() {
                said.push(w);
                v["cycle_id"] = json!(cycle_id);
            }
        }
        if !edit.add_modules.is_empty() || !edit.remove_modules.is_empty() {
            said.extend(
                self.set_modules(&project, &s(&cur["id"]), &edit.add_modules, &edit.remove_modules)
                    .await?,
            );
        }
        let mut t = ticket_from(&v, projects);
        t.key = key;
        Ok((t, said.join(", ")))
    }

    /// Creates a ticket; returns it (with its new key) and its fields in words.
    pub async fn create_ticket(
        &self,
        new: &NewTicket,
        me: &str,
        projects: &HashMap<String, Project>,
    ) -> Result<(Ticket, String)> {
        if new.title.trim().is_empty() {
            bail!("a new ticket needs a title");
        }
        let parent = match &new.parent {
            Some(key) => Some(
                self.get(&self.ws(&format!("issues/{}/", key.trim().to_uppercase())))
                    .await?,
            ),
            None => None,
        };
        let project = match (&new.project_id, &parent) {
            (Some(id), Some(p)) if project_id(p) != id => {
                bail!("parent {} is in another project", new.parent.as_deref().unwrap_or(""))
            }
            (Some(id), _) => id.clone(),
            (None, Some(p)) => project_id(p).to_string(),
            (None, None) => bail!("a new ticket needs a project or a parent"),
        };
        let (mut body, mut said, new_state) = self.edit_body(&project, None, &new.fields, me).await?;
        body.insert("name".into(), json!(new.title.trim()));
        if !new.description.trim().is_empty() {
            body.insert("description_html".into(), json!(description_html(&new.description)));
        }
        if let Some(p) = &parent {
            body.insert("parent".into(), json!(s(&p["id"])));
        }
        let path = self.ws(&format!("projects/{project}/work-items/"));
        let mut v = self
            .request(reqwest::Method::POST, &path, Some(&Value::Object(body)))
            .await?;
        if v["project"].as_str().is_none_or(str::is_empty) {
            v["project"] = json!(project);
        }
        // Without a state asked for, Plane picks the project's default; name it.
        let default = match (&new_state, v["state"].as_str()) {
            (None, Some(id)) => self.states(&project).await?.into_iter().find(|st| st.id == id),
            _ => None,
        };
        with_state(&mut v, new_state.as_ref().or(default.as_ref()), &Value::Null);
        if let Some(want) = &new.fields.cycle {
            let (cycle_id, w) = self.set_cycle(&project, &s(&v["id"]), "", want).await?;
            if !w.is_empty() {
                said.push(w);
            }
            v["cycle_id"] = json!(cycle_id);
        }
        if !new.fields.add_modules.is_empty() {
            said.extend(self.set_modules(&project, &s(&v["id"]), &new.fields.add_modules, &[]).await?);
        }
        Ok((ticket_from(&v, projects), said.join(", ")))
    }
}

/// The id of the project called `name`.
fn project_by_name<'a>(projects: &'a HashMap<String, Project>, name: &str) -> Option<&'a str> {
    projects.iter().find(|(_, p)| p.name == name).map(|(id, _)| id.as_str())
}

/// Write responses may give the state as a bare id; puts the name and group
/// back so `ticket_from` can read them.
fn with_state(v: &mut Value, new: Option<&State>, before: &Value) {
    if v["state"].is_object() {
        return;
    }
    v["state"] = match new {
        Some(st) => json!({ "id": st.id, "name": st.name, "group": st.group }),
        None => before.clone(),
    };
}

/// Listings give ids; detail endpoints may give member objects.
fn assignee_ids(v: &Value) -> Vec<String> {
    v["assignees"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a.as_str().or_else(|| a["id"].as_str()).map(str::to_string))
        .collect()
}

/// Plain text as Plane's description HTML: a paragraph per line.
fn description_html(text: &str) -> String {
    text.lines()
        .map(|l| {
            let esc = l.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
            format!("<p>{esc}</p>")
        })
        .collect()
}

/// A state by name (case-insensitive), or the only one whose name contains `want`.
pub fn pick_state(states: &[State], want: &str) -> Result<State> {
    let w = want.trim().to_lowercase();
    if let Some(st) = states.iter().find(|st| st.name.to_lowercase() == w) {
        return Ok(st.clone());
    }
    let hits: Vec<&State> = states.iter().filter(|st| st.name.to_lowercase().contains(&w)).collect();
    match hits.as_slice() {
        [one] => Ok((*one).clone()),
        _ => bail!(
            "no single state matches {want:?}; this project has: {}",
            states.iter().map(|st| st.name.as_str()).collect::<Vec<_>>().join(", ")
        ),
    }
}

/// A cycle by `current` (the one running now), `next` (the soonest upcoming),
/// its name (case-insensitive), or the only one whose name contains `want`.
/// `cycles` is oldest first.
pub fn pick_cycle(cycles: &[Cycle], want: &str) -> Result<Cycle> {
    let w = want.trim().to_lowercase();
    let by_status = |status: &str| cycles.iter().find(|c| c.status == status);
    let hit = match w.as_str() {
        "current" => by_status("current"),
        "next" => by_status("upcoming"),
        _ => None,
    };
    if let Some(c) = hit {
        return Ok(c.clone());
    }
    if let Some(c) = cycles.iter().find(|c| c.name.to_lowercase() == w) {
        return Ok(c.clone());
    }
    let hits: Vec<&Cycle> = cycles.iter().filter(|c| c.name.to_lowercase().contains(&w)).collect();
    match hits.as_slice() {
        [one] => Ok((*one).clone()),
        _ => bail!(
            "no single cycle matches {want:?}; this project has: {}",
            cycles
                .iter()
                .map(|c| format!("{} ({})", c.name, c.status))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// A module by name (case-insensitive), or the only one whose name contains `want`.
pub fn pick_module(modules: &[Module], want: &str) -> Result<Module> {
    let w = want.trim().to_lowercase();
    if let Some(m) = modules.iter().find(|m| m.name.to_lowercase() == w) {
        return Ok(m.clone());
    }
    let hits: Vec<&Module> = modules.iter().filter(|m| m.name.to_lowercase().contains(&w)).collect();
    match hits.as_slice() {
        [one] => Ok((*one).clone()),
        _ => bail!(
            "no single module matches {want:?}; this project has: {}",
            modules.iter().map(|m| m.name.as_str()).collect::<Vec<_>>().join(", ")
        ),
    }
}

/// A member by "me", display name, full name, first name or email (any
/// case); failing that, the only one whose name contains `want`.
pub fn pick_member<'a>(members: &'a [Member], want: &str, me: &str) -> Result<&'a Member> {
    let w = want.trim().to_lowercase();
    if w == "me" {
        return members
            .iter()
            .find(|m| m.id == me)
            .context("you're not among the workspace members");
    }
    let full = |m: &Member| format!("{} {}", m.first_name, m.last_name).to_lowercase();
    let exact: Vec<&Member> = members
        .iter()
        .filter(|m| {
            [
                m.display_name.to_lowercase(),
                full(m),
                m.first_name.to_lowercase(),
                m.email.to_lowercase(),
            ]
            .contains(&w)
        })
        .collect();
    let hits = if exact.is_empty() {
        members
            .iter()
            .filter(|m| m.display_name.to_lowercase().contains(&w) || full(m).contains(&w))
            .collect()
    } else {
        exact
    };
    match hits.as_slice() {
        [one] => Ok(one),
        [] => bail!("no workspace member matches {want:?}"),
        many => bail!(
            "{want:?} matches several members: {}",
            many.iter()
                .map(|m| format!("{} ({} {})", m.display_name, m.first_name, m.last_name))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The ticket key a note starts with: `[VIT-342] ...` -> `VIT-342`. Tolerates
/// stray spaces (`[VIT- 334]`) and lowercase; `[NT]` and friends give `None`.
pub fn note_key(note: &str) -> Option<String> {
    let inner = note.trim_start().strip_prefix('[')?.split(']').next()?;
    let compact: String = inner
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_uppercase();
    let (prefix, num) = compact.split_once('-')?;
    let ok = !prefix.is_empty()
        && prefix.chars().all(|c| c.is_ascii_alphabetic())
        && !num.is_empty()
        && num.chars().all(|c| c.is_ascii_digit());
    ok.then_some(compact)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_requests_are_spaced_a_second_apart() {
        let plane = std::sync::Arc::new(Plane::new(PlaneConfig {
            base_url: String::new(),
            workspace: String::new(),
            api_key: String::new(),
        }));
        let start = Instant::now();
        let turns: Vec<_> = (0..3)
            .map(|_| {
                let p = plane.clone();
                tokio::spawn(async move {
                    p.wait_turn(Duration::ZERO).await;
                    start.elapsed()
                })
            })
            .collect();
        let mut times = Vec::new();
        for t in turns {
            times.push(t.await.unwrap());
        }
        times.sort();
        assert!(times[0] < Duration::from_millis(100), "{times:?}");
        assert!(times[1] >= MIN_INTERVAL && times[2] >= MIN_INTERVAL * 2, "{times:?}");
    }

    #[test]
    fn ticket_urls_point_at_the_web_app() {
        let plane = |base_url: &str| {
            Plane::new(PlaneConfig {
                base_url: base_url.into(),
                workspace: "researchable".into(),
                api_key: String::new(),
            })
        };
        assert_eq!(
            plane("https://api.plane.so").ticket_url("VIT-347"),
            "https://app.plane.so/researchable/browse/VIT-347/"
        );
        assert_eq!(
            plane("https://plane.example.com").ticket_url("VIT-347"),
            "https://plane.example.com/researchable/browse/VIT-347/"
        );
    }

    #[test]
    fn keys_from_notes() {
        assert_eq!(
            note_key("[VIT-342] Port over the plane sync jobs"),
            Some("VIT-342".into())
        );
        assert_eq!(note_key("[VIT- 334] Get lara added"), Some("VIT-334".into()));
        assert_eq!(note_key("[abl-510] lower"), Some("ABL-510".into()));
        assert_eq!(note_key("[NT] Emails"), None);
        assert_eq!(note_key("no prefix VIT-1"), None);
    }

    #[test]
    fn builds_keys_and_states() {
        let projects = HashMap::from([(
            "p1".to_string(),
            Project {
                identifier: "VIT".into(),
                name: "VITAAL".into(),
            },
        )]);
        let t = ticket_from(
            &json!({
                "id": "u", "name": "Port plane sync jobs", "sequence_id": 342, "project": "p1",
                "state": { "name": "In Progress", "group": "started" }, "assignees": ["me"],
                "priority": "high", "updated_at": "2026-10-06T14:00:00Z", "cycle_id": "c1",
            }),
            &projects,
        );
        assert_eq!(t.key, "VIT-342");
        assert!(t.is_open());
        assert!(t.matches("vit-342"));
        assert!(t.matches("plane SYNC"));
        assert!(!t.matches("airflow"));
        assert_eq!(t.id, "u");
        assert_eq!(t.cycle_id, "c1");
        assert_eq!(t.to_json()["updated_at"], "2026-10-06");
    }

    fn st(name: &str) -> State {
        State {
            id: name.to_lowercase(),
            name: name.into(),
            group: String::new(),
        }
    }

    fn member(id: &str, display: &str, first: &str, last: &str) -> Member {
        Member {
            id: id.into(),
            display_name: display.into(),
            first_name: first.into(),
            last_name: last.into(),
            email: format!("{display}@researchable.nl"),
        }
    }

    #[test]
    fn picks_states_by_name_or_unique_part() {
        let states = [
            st("Not started"),
            st("In Progress"),
            st("Review Requested"),
            st("Reviewed"),
        ];
        assert_eq!(pick_state(&states, "in progress").unwrap().name, "In Progress");
        assert_eq!(pick_state(&states, "requested").unwrap().name, "Review Requested");
        assert_eq!(pick_state(&states, "Reviewed").unwrap().name, "Reviewed");
        let err = pick_state(&states, "review").unwrap_err().to_string();
        assert!(err.contains("Not started, In Progress"), "{err}");
    }

    #[test]
    fn picks_members() {
        let ms = [
            member("o", "o.h.p.strik", "Oli", "Strik"),
            member("m", "m.smeets", "Maarten", "Smeets"),
            member("m2", "m.jansen", "Maarten", "Jansen"),
        ];
        assert_eq!(pick_member(&ms, "me", "o").unwrap().id, "o");
        assert_eq!(pick_member(&ms, "Oli", "o").unwrap().id, "o");
        assert_eq!(pick_member(&ms, "maarten smeets", "o").unwrap().id, "m");
        assert_eq!(pick_member(&ms, "jansen", "o").unwrap().id, "m2");
        assert_eq!(pick_member(&ms, "m.smeets@researchable.nl", "o").unwrap().id, "m");
        assert!(pick_member(&ms, "maarten", "o").is_err());
        assert!(pick_member(&ms, "nobody", "o").is_err());
        assert!(pick_member(&ms, "me", "x").is_err());
    }

    #[test]
    fn descriptions_become_escaped_paragraphs() {
        assert_eq!(description_html("a < b\nc & d"), "<p>a &lt; b</p><p>c &amp; d</p>");
    }

    fn cycle(name: &str, start: &str, end: &str) -> Cycle {
        Cycle::from(&json!({
            "id": name.to_lowercase(), "name": name, "start_date": start, "end_date": end,
        }))
    }

    #[test]
    fn cycle_status_follows_the_dates() {
        assert_eq!(cycle("a", "2020-01-01T00:00:00Z", "2020-01-14T00:00:00Z").status, "completed");
        assert_eq!(cycle("b", "2020-01-01T00:00:00Z", "2999-01-01T00:00:00Z").status, "current");
        assert_eq!(cycle("c", "2998-01-01T00:00:00Z", "2999-01-01T00:00:00Z").status, "upcoming");
        assert_eq!(cycle("d", "", "").status, "draft");
    }

    #[test]
    fn picks_modules_by_name_or_unique_part() {
        let m = |name: &str| Module::from(&json!({ "id": name, "name": name }));
        let modules = [m("Surgeon workflow"), m("Surgeon portal"), m("Billing")];
        assert_eq!(pick_module(&modules, "billing").unwrap().name, "Billing");
        assert_eq!(pick_module(&modules, "workflow").unwrap().name, "Surgeon workflow");
        let err = pick_module(&modules, "surgeon").unwrap_err().to_string();
        assert!(err.contains("Surgeon workflow, Surgeon portal, Billing"), "{err}");
    }

    #[test]
    fn picks_cycles_by_keyword_or_name() {
        let cycles = [
            cycle("Sprint 1", "2020-01-01T00:00:00Z", "2020-01-14T00:00:00Z"),
            cycle("Sprint 2", "2020-01-01T00:00:00Z", "2999-01-01T00:00:00Z"),
            cycle("Sprint 3", "2998-01-01T00:00:00Z", "2999-01-01T00:00:00Z"),
            cycle("Hardening", "2998-06-01T00:00:00Z", "2999-06-01T00:00:00Z"),
        ];
        assert_eq!(pick_cycle(&cycles, "current").unwrap().name, "Sprint 2");
        assert_eq!(pick_cycle(&cycles, "next").unwrap().name, "Sprint 3");
        assert_eq!(pick_cycle(&cycles, "sprint 1").unwrap().name, "Sprint 1");
        assert_eq!(pick_cycle(&cycles, "harden").unwrap().name, "Hardening");
        let err = pick_cycle(&cycles, "sprint").unwrap_err().to_string();
        assert!(err.contains("Sprint 1 (completed), Sprint 2 (current)"), "{err}");
    }
}
