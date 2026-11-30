//! The tools Claude gets, and parsing of `propose` and ticket arguments.

use anyhow::{Context, Result, bail};
use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
use serde_json::{Value, json};
use std::collections::HashMap;

use crate::plane::{NewTicket, Project, TicketEdit};
use crate::simplicate::{Assignment, Hour, HourChanges, NewHour, assignment_for};

pub fn definitions() -> Value {
    let date = json!({ "type": "string", "description": "YYYY-MM-DD" });
    let time = json!({ "type": "string", "description": "HH:MM, 24h local time" });
    let priority = json!({ "type": "string", "enum": ["urgent", "high", "medium", "low", "none"] });
    let cycle = json!({ "type": "string", "description": "Cycle (sprint) in the ticket's project: its name, \"current\", \"next\", or \"none\" to take the ticket out of its cycle" });
    json!([
        {
            "name": "get_hours",
            "description": "The user's registered hours for a date range (inclusive, at most 31 days). Returns entries with ids you can update or delete.",
            "inputSchema": {
                "type": "object",
                "properties": { "date_from": date, "date_to": date },
                "required": ["date_from", "date_to"],
            },
        },
        {
            "name": "known_targets",
            "description": "Project / service / hour type combinations the user booked on in the last 60 days, most used first, with their ids. Use these ids for new entries whenever one fits.",
            "inputSchema": { "type": "object", "properties": {} },
        },
        {
            "name": "my_assignments",
            "description": "The user's planned assignments (in Dutch: opdrachten) overlapping a date range: what they're scheduled on, with planned vs spent hours and the ids to book on. New entries that match an assignment active on their date are linked to it automatically.",
            "inputSchema": {
                "type": "object",
                "properties": { "date_from": date, "date_to": date },
                "required": ["date_from", "date_to"],
            },
        },
        {
            "name": "find_tickets",
            "description": "Search the user's Plane tickets (work items) by key or words in the title, e.g. \"subit frontend\". Searches the locally synced tickets: the most recently updated ones plus any the user has booked hours on. Defaults to open tickets assigned to the user; an empty query lists them.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "mine": { "type": "boolean", "description": "Only tickets assigned to the user (default true)" },
                    "include_done": { "type": "boolean", "description": "Include completed/cancelled (default false)" },
                    "search_all": { "type": "boolean", "description": "Search every ticket in Plane (any state, anyone's, however old) instead of the synced ones; mine/include_done are ignored. Gives only key and title; use get_ticket for the rest. Needs a query." },
                },
            },
        },
        {
            "name": "get_ticket",
            "description": "Any one Plane ticket by key (e.g. VIT-342), whatever its state or age: title, state, project and description. Long descriptions come in pages: if `next_offset` is in the result, call again with it as `offset` to read on.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": { "type": "string" },
                    "offset": { "type": "integer", "description": "Character to continue the description from (default 0)" }
                },
                "required": ["key"],
            },
        },
        {
            "name": "update_ticket",
            "description": "Change a Plane ticket right away (not a proposal): rename it, move it to another state, (un)assign people, set its priority, move it to a cycle, add it to or remove it from modules. Only what's given changes. An unknown state name fails with the project's list of states.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": { "type": "string", "description": "e.g. VIT-342" },
                    "title": { "type": "string", "description": "New title" },
                    "state": { "type": "string", "description": "State name in the ticket's project, e.g. \"In Progress\"" },
                    "assign": { "type": "array", "items": { "type": "string" }, "description": "Member names to add; \"me\" is the user" },
                    "unassign": { "type": "array", "items": { "type": "string" }, "description": "Member names to remove; \"me\" is the user" },
                    "priority": priority,
                    "cycle": cycle,
                    "add_modules": { "type": "array", "items": { "type": "string" }, "description": "Names of modules in the ticket's project to put it in" },
                    "remove_modules": { "type": "array", "items": { "type": "string" }, "description": "Names of modules to take it out of" },
                },
                "required": ["key"],
            },
        },
        {
            "name": "create_ticket",
            "description": "Create a Plane ticket right away (not a proposal) and get its key. To split a ticket, create the parts with `parent` set to it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "project": { "type": "string", "description": "Project identifier (the key prefix, e.g. VIT); may be left out with a parent" },
                    "parent": { "type": "string", "description": "Key of the ticket this is a sub-ticket of" },
                    "description": { "type": "string", "description": "Plain text; one paragraph per line" },
                    "state": { "type": "string", "description": "State name; the project's default if left out" },
                    "assignees": { "type": "array", "items": { "type": "string" }, "description": "Member names; \"me\" is the user" },
                    "priority": priority,
                    "cycle": cycle,
                    "add_modules": { "type": "array", "items": { "type": "string" }, "description": "Names of modules in the project to put it in" },
                },
                "required": ["title"],
            },
        },
        {
            "name": "list_cycles",
            "description": "A Plane project's cycles (sprints): name, status (draft, upcoming, current, completed), dates, and the synced tickets in each. Defaults to open tickets; to see the cycle of one ticket, use get_ticket.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project identifier (the key prefix, e.g. VIT)" },
                    "include_done": { "type": "boolean", "description": "Include completed/cancelled tickets (default false)" },
                },
                "required": ["project"],
            },
        },
        {
            "name": "list_modules",
            "description": "A Plane project's modules (feature or theme groupings; a ticket can be in several): name, status, dates, and the synced tickets in each. Defaults to open tickets. Takes about a second per module.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project identifier (the key prefix, e.g. VIT)" },
                    "include_done": { "type": "boolean", "description": "Include completed/cancelled tickets (default false)" },
                },
                "required": ["project"],
            },
        },
        {
            "name": "find_mrs",
            "description": "The user's GitLab merge requests (authored, assigned or reviewing), most recently updated first. By default the open ones, as shown in the MRs pane; `state` also reaches merged and closed ones (up to 50 per role, fetched from GitLab). Words in the query must all appear in the reference, title or branch; an empty query lists them all. For an MR that isn't the user's, use get_mr.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "state": { "type": "string", "enum": ["opened", "merged", "closed", "all"], "description": "Default opened" },
                },
            },
        },
        {
            "name": "get_mr",
            "description": "Any one GitLab merge request, whatever its state or author: title, branch, state, merge status and description. Give it as vitaal/backend!42 or its URL.",
            "inputSchema": {
                "type": "object",
                "properties": { "mr": { "type": "string", "description": "e.g. vitaal/backend!42, or a merge request URL" } },
                "required": ["mr"],
            },
        },
        {
            "name": "update_mr",
            "description": "Rename one of the user's open GitLab merge requests right away (not a proposal). A draft stays a draft (\"Draft: \" is added if left out); this can't mark one ready.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mr": { "type": "string", "description": "e.g. vitaal/backend!42, as find_mrs lists it" },
                    "title": { "type": "string", "description": "New title" },
                },
                "required": ["mr", "title"],
            },
        },
        {
            "name": "search_projects",
            "description": "Search Simplicate projects by (part of) their name.",
            "inputSchema": {
                "type": "object",
                "properties": { "term": { "type": "string" } },
                "required": ["term"],
            },
        },
        {
            "name": "project_services",
            "description": "A project's services (in Dutch: diensten), each with the hour types bookable on it.",
            "inputSchema": {
                "type": "object",
                "properties": { "project_id": { "type": "string" } },
                "required": ["project_id"],
            },
        },
        {
            "name": "propose",
            "description": "Propose changes to the user's hours. They're shown on the timeline as a draft; the user applies or discards them. Replaces any earlier pending proposal. Moving an entry to another project/service/type is a delete plus a create.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "summary": { "type": "string", "description": "One short line describing the proposal" },
                    "changes": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "action": { "type": "string", "enum": ["create", "update", "delete"] },
                                "id": { "type": "string", "description": "update/delete: the entry id" },
                                "date": date,
                                "start": time,
                                "end": time,
                                "assignment_id": { "type": "string", "description": "create: book on this assignment; project/service/type ids may then be left out" },
                                "project_id": { "type": "string", "description": "create: copied exactly, including the `project:` prefix" },
                                "projectservice_id": { "type": "string", "description": "create: copied exactly as known_targets or my_assignments give it" },
                                "type_id": { "type": "string", "description": "create: hour type id, copied exactly, including the `hourstype:` prefix" },
                                "service_name": { "type": "string", "description": "create: service name, shown on the timeline" },
                                "note": { "type": "string" },
                            },
                            "required": ["action"],
                        },
                    },
                },
                "required": ["summary", "changes"],
            },
        },
        {
            "name": "remember",
            "description": "Append a rule to the user's registration rules (rules.md) after they correct a convention. Keep it one general sentence.",
            "inputSchema": {
                "type": "object",
                "properties": { "rule": { "type": "string" } },
                "required": ["rule"],
            },
        },
    ])
}

#[derive(Debug, Clone)]
pub enum Change {
    Create { hour: NewHour, service_name: String },
    Update { id: String, changes: HourChanges },
    Delete { id: String },
}

#[derive(Debug, Clone)]
pub struct Proposal {
    pub summary: String,
    pub changes: Vec<Change>,
}

fn str_arg<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn parse_time(s: &str) -> Result<NaiveTime> {
    NaiveTime::parse_from_str(s, "%H:%M").with_context(|| format!("bad time {s:?}, want HH:MM"))
}

/// Project and hour type ids look like `project:00d04b...` (32 hex digits);
/// Claude sometimes drops the prefix, which Simplicate then rejects. Puts it
/// back on a bare 32-hex id and leaves anything else alone. (Service ids come
/// in other shapes, so they are never touched.)
fn with_prefix(id: &str, prefix: &str) -> String {
    let id = id.trim();
    if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
        format!("{prefix}:{id}")
    } else {
        id.to_string()
    }
}

fn parse_date(s: &str) -> Result<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").with_context(|| format!("bad date {s:?}, want YYYY-MM-DD"))
}

fn span(date: NaiveDate, start: &str, end: &str) -> Result<(NaiveDateTime, i64)> {
    let (s, e) = (parse_time(start)?, parse_time(end)?);
    let minutes = (e - s).num_minutes();
    if minutes <= 0 {
        bail!("end {end} is not after start {start}");
    }
    Ok((date.and_time(s), minutes))
}

/// Parses `propose` args. `existing` resolves update/delete ids so partial
/// updates (only `end`, say) can be filled in from the current entry.
pub fn parse_proposal(
    args: &Value,
    existing: impl Fn(&str) -> Option<Hour>,
    assignments: &[Assignment],
) -> Result<Proposal> {
    let summary = str_arg(args, "summary").unwrap_or("Proposal").to_string();
    let mut changes = Vec::new();
    for (i, c) in args["changes"]
        .as_array()
        .context("changes must be an array")?
        .iter()
        .enumerate()
    {
        let ctx = || format!("change {}", i + 1);
        let change = match str_arg(c, "action") {
            Some("create") => {
                let need = |k: &str| {
                    str_arg(c, k)
                        .map(str::to_string)
                        .with_context(|| format!("{}: create needs {k}", ctx()))
                };
                let date = parse_date(&need("date")?)?;
                let (start, minutes) = span(date, &need("start")?, &need("end")?).with_context(ctx)?;
                let (project_id, projectservice_id, type_id, assignment_id, service_name) =
                    match str_arg(c, "assignment_id") {
                        Some(aid) => {
                            let a = assignments
                                .iter()
                                .find(|a| a.id == aid)
                                .with_context(|| format!("{}: {aid} is not one of the user's assignments", ctx()))?;
                            if !a.covers(date) {
                                bail!(
                                    "{}: assignment {aid} runs {} to {}, not on {date}",
                                    ctx(),
                                    a.start,
                                    a.end
                                );
                            }
                            (
                                a.project_id.clone(),
                                a.projectservice_id.clone(),
                                a.type_id.clone(),
                                Some(a.id.clone()),
                                a.service.clone(),
                            )
                        }
                        None => {
                            let p = with_prefix(&need("project_id")?, "project");
                            let s = need("projectservice_id")?;
                            let t = with_prefix(&need("type_id")?, "hourstype");
                            // Book through the matching assignment, as picking it in Simplicate would.
                            let aid = assignment_for(assignments, &p, &s, &t, date).map(|a| a.id.clone());
                            let name = str_arg(c, "service_name").unwrap_or("?").to_string();
                            (p, s, t, aid, name)
                        }
                    };
                Change::Create {
                    hour: NewHour {
                        project_id,
                        projectservice_id,
                        type_id,
                        start,
                        minutes,
                        note: str_arg(c, "note").unwrap_or("").to_string(),
                        assignment_id,
                    },
                    service_name,
                }
            }
            Some("update") => {
                let id = str_arg(c, "id").with_context(|| format!("{}: update needs id", ctx()))?;
                let cur = existing(id)
                    .with_context(|| format!("{}: no entry {id} in the loaded week(s); call get_hours first", ctx()))?;
                let cur_start = cur.start().context("entry has no start")?;
                let date = match str_arg(c, "date") {
                    Some(d) => parse_date(d)?,
                    None => cur_start.date(),
                };
                let start_s = str_arg(c, "start")
                    .map(str::to_string)
                    .unwrap_or_else(|| cur_start.format("%H:%M").to_string());
                let end_s = str_arg(c, "end").map(str::to_string).unwrap_or_else(|| {
                    (cur_start + chrono::Duration::minutes(cur.minutes()))
                        .format("%H:%M")
                        .to_string()
                });
                let (start, minutes) = span(date, &start_s, &end_s).with_context(ctx)?;
                let changes = HourChanges {
                    start: (start != cur_start).then_some(start),
                    minutes: (minutes != cur.minutes()).then_some(minutes),
                    note: str_arg(c, "note")
                        .filter(|n| Some(*n) != cur.note.as_deref())
                        .map(str::to_string),
                };
                if changes.start.is_none() && changes.minutes.is_none() && changes.note.is_none() {
                    continue; // no-op update
                }
                Change::Update {
                    id: id.to_string(),
                    changes,
                }
            }
            Some("delete") => {
                let id = str_arg(c, "id").with_context(|| format!("{}: delete needs id", ctx()))?;
                existing(id).with_context(|| format!("{}: no entry {id} in the loaded week(s)", ctx()))?;
                Change::Delete { id: id.to_string() }
            }
            other => bail!("{}: unknown action {other:?}", ctx()),
        };
        changes.push(change);
    }
    if changes.is_empty() {
        bail!("proposal has no changes");
    }
    Ok(Proposal { summary, changes })
}

/// Compact JSON for an entry, as Claude sees it.
pub fn hour_json(h: &Hour) -> Value {
    let start = h.start();
    let fmt = |dt: Option<NaiveDateTime>| dt.map(|d| d.format("%H:%M").to_string());
    json!({
        "id": h.id,
        "date": h.date().map(|d| d.to_string()),
        "start": if h.is_time_defined { fmt(start) } else { None },
        "end": if h.is_time_defined { fmt(start.map(|s| s + chrono::Duration::minutes(h.minutes()))) } else { None },
        "minutes": h.minutes(),
        "project": h.project.name,
        "service": h.projectservice.name,
        "hour_type": h.hour_type.label,
        "note": h.note,
        "locked": h.locked,
        "rejected": h.rejected(),
    })
}

fn str_list(v: &Value, key: &str) -> Vec<String> {
    v[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// A Plane write Claude asked for.
pub enum TicketJob {
    Update(TicketEdit),
    Create(NewTicket),
}

/// Parses `update_ticket` args (the fields; the key is read separately).
pub fn parse_ticket_edit(args: &Value) -> Result<TicketEdit> {
    let edit = TicketEdit {
        title: str_arg(args, "title").map(str::to_string),
        state: str_arg(args, "state").map(str::to_string),
        assign: str_list(args, "assign"),
        unassign: str_list(args, "unassign"),
        priority: str_arg(args, "priority").map(str::to_string),
        cycle: str_arg(args, "cycle").map(str::to_string),
        add_modules: str_list(args, "add_modules"),
        remove_modules: str_list(args, "remove_modules"),
    };
    if edit.title.is_none()
        && edit.state.is_none()
        && edit.assign.is_empty()
        && edit.unassign.is_empty()
        && edit.priority.is_none()
        && edit.cycle.is_none()
        && edit.add_modules.is_empty()
        && edit.remove_modules.is_empty()
    {
        bail!("nothing to change: give title, state, assign, unassign, priority, cycle, add_modules or remove_modules");
    }
    Ok(edit)
}

/// Parses `create_ticket` args; `project` is a key prefix like `VIT`.
pub fn parse_new_ticket(args: &Value, projects: &HashMap<String, Project>) -> Result<NewTicket> {
    let project_id = match str_arg(args, "project") {
        Some(ident) => {
            let ident = ident.trim().trim_end_matches('-').to_uppercase();
            let id = projects
                .iter()
                .find(|(_, p)| p.identifier.eq_ignore_ascii_case(&ident))
                .map(|(id, _)| id.clone());
            Some(id.with_context(|| {
                let mut known: Vec<&str> = projects.values().map(|p| p.identifier.as_str()).collect();
                known.sort();
                format!("no Plane project {ident}; known: {}", known.join(", "))
            })?)
        }
        None => None,
    };
    Ok(NewTicket {
        project_id,
        title: str_arg(args, "title").context("title is required")?.to_string(),
        description: str_arg(args, "description").unwrap_or("").to_string(),
        parent: str_arg(args, "parent").map(str::to_string),
        fields: TicketEdit {
            title: None,
            state: str_arg(args, "state").map(str::to_string),
            assign: str_list(args, "assignees"),
            unassign: Vec::new(),
            priority: str_arg(args, "priority").map(str::to_string),
            cycle: str_arg(args, "cycle").map(str::to_string),
            add_modules: str_list(args, "add_modules"),
            remove_modules: Vec::new(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_dropped_id_prefixes() {
        let hex = "00d04b49abc7c2c04c13c77ab857ae53";
        assert_eq!(with_prefix(hex, "project"), format!("project:{hex}"));
        assert_eq!(with_prefix(&format!(" project:{hex} "), "project"), format!("project:{hex}"));
        let uuid = "01a01f6d-a5ed-73a2-9685-19349d5fe73e";
        assert_eq!(with_prefix(uuid, "project"), uuid);
    }
}
